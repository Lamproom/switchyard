//! `yard serve` and `yard pair`: the read-only HTTPS/HTTP viewer server for
//! the Android app, sitting beside `yard daemon` as a normal local client.

use anyhow::{bail, Context, Result};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::json;
use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use yard_core::config::Config;
use yard_core::model::{Phase, Snapshot};
use yard_core::protocol::{self, Event, Request, SubKind};
use yard_core::wire::{self, WirePalette};
use yard_core::{model, paths};

/// How long a phone's `?after=N` long-poll waits before returning the current screen.
const LONG_POLL: Duration = Duration::from_secs(25);
/// Maximum size of the HTTP request head.
const MAX_HEAD: u64 = 16 << 10;
/// Maximum time for a request head to arrive.
const ARRIVE: Duration = Duration::from_secs(20);
/// Maximum concurrent client connections.
const MAX_OPEN: usize = 48;
/// Minimum interval between telemetry-only refreshes while jobs are active.
const TELEMETRY_INTERVAL: Duration = Duration::from_secs(3);
/// Maximum interval between idle heartbeat refreshes.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
/// Reconnect delay after the local daemon socket closes.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
/// Default and max history record limit when querying `/v1/history`.
const DEFAULT_HISTORY_LIMIT: usize = 150;
const MAX_HISTORY_LIMIT: usize = 800;

/// Bearer token shared with paired phones, kept beside `config.toml` (mode 0600).
pub fn token_file() -> PathBuf {
    paths::config_dir().join("phone.token")
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    // Keep ring (matches Waybill) to avoid aws-lc-rs CMake cross-compile deps on musl/Windows/macOS.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    provider.secure_random.fill(&mut buf).map_err(|_| anyhow::anyhow!("the system random number generator failed"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Returns the phone token, creating it if missing (or rotating it when `fresh`).
pub fn token(fresh: bool) -> Result<String> {
    let path = token_file();
    if !fresh {
        if let Some(t) = current_token() {
            protect(&path)?;
            return Ok(t);
        }
    }
    let t = random_hex(32)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("token.new");
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(&tmp).with_context(|| format!("could not write {}", tmp.display()))?;
    writeln!(f, "{t}")?;
    drop(f);
    std::fs::rename(&tmp, &path).with_context(|| format!("could not write {}", path.display()))?;
    Ok(t)
}

fn current_token() -> Option<String> {
    type TokenCache = Option<(std::time::SystemTime, u64, u64, Option<String>)>;
    static CACHE: std::sync::OnceLock<Mutex<TokenCache>> = std::sync::OnceLock::new();
    // Open the file on every check so `chmod 000` revokes immediately.
    let mut f = std::fs::File::open(token_file()).ok()?;
    let m = f.metadata().ok()?;
    let modified = m.modified().unwrap_or(std::time::UNIX_EPOCH);
    let len = m.len();
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        m.ino()
    };
    #[cfg(not(unix))]
    let ino = 0;
    let meta = (modified, len, ino);
    let mu = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = mu.lock() {
        if let Some((cm, cl, ci, ref tok)) = *g {
            if (cm, cl, ci) == meta {
                return tok.clone();
            }
        }
    }
    let mut text = String::new();
    let tok = f.read_to_string(&mut text).ok().and_then(|_| {
        let t = text.trim();
        (t.len() >= 32).then(|| t.to_string())
    });
    if let Ok(mut g) = mu.lock() {
        *g = Some((meta.0, meta.1, meta.2, tok.clone()));
    }
    tok
}

fn protect(path: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("could not protect {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn lan_ip() -> Option<std::net::IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// Base URL placed in pairing links: `[phone].url`, or derived from `[phone].listen`.
pub fn url(cfg: &Config) -> String {
    if !cfg.phone.url.trim().is_empty() {
        return cfg.phone.url.trim().trim_end_matches('/').to_string();
    }
    let scheme = if cfg.phone.cert.trim().is_empty() { "http" } else { "https" };
    let port = cfg.phone.listen.rsplit(':').next().unwrap_or("8447");
    let host = lan_ip().map(|ip| ip.to_string()).unwrap_or_else(|| "localhost".into());
    format!("{scheme}://{host}:{port}")
}

fn pct_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn pct_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn pair_link(base_url: &str, tok: &str, name: &str) -> String {
    format!("switchyard://pair?url={}&token={tok}&name={}", pct_encode(base_url), pct_encode(name))
}

/// Constant-time token equality check.
fn same_bytes(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn tls_config(cfg: &Config) -> Result<Option<Arc<rustls::ServerConfig>>> {
    let (cert, key) = (cfg.phone.cert.trim(), cfg.phone.key.trim());
    if cert.is_empty() && key.is_empty() {
        return Ok(None);
    }
    if cert.is_empty() || key.is_empty() {
        bail!("[phone] cert and key must both be set");
    }
    let (cert, key) = (paths::expand(cert), paths::expand(key));
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&cert)
        .with_context(|| format!("could not read {}", cert.display()))?
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("{} is not a PEM certificate", cert.display()))?;
    let key = PrivateKeyDer::from_pem_file(&key).with_context(|| format!("could not read the key in {}", key.display()))?;
    // Keep ring (matches Waybill) to avoid aws-lc-rs CMake cross-compile deps on musl/Windows/macOS.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("the [phone] certificate and key do not match")?;
    Ok(Some(Arc::new(tls)))
}

/// Used by `yard doctor` to report phone server readiness.
pub fn check_doctor(cfg: &Config) -> (bool, String) {
    if let Err(e) = tls_config(cfg) {
        return (false, format!("{e:#}"));
    }
    let tls = if cfg.phone.cert.trim().is_empty() { "HTTP" } else { "HTTPS" };
    match current_token() {
        Some(_) => (true, format!("paired ({tls}, {})", url(cfg))),
        None => (true, format!("not paired yet ({tls}, run `yard pair` when ready)")),
    }
}

/// `yard pair [--url URL] [--new]`
pub fn pair(rest: &[String]) -> Result<i32> {
    let mut fresh = false;
    let mut url_override: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--new" => fresh = true,
            "--url" => {
                i += 1;
                let v = rest.get(i).context("--url needs a value")?;
                url_override = Some(v.trim_end_matches('/').to_string());
            }
            other if other.starts_with("--url=") => {
                url_override = Some(other["--url=".len()..].trim_end_matches('/').to_string());
            }
            "--help" | "-h" => {
                println!("usage: yard pair [--url URL] [--new]");
                return Ok(0);
            }
            other => bail!("unknown flag: {other}"),
        }
        i += 1;
    }
    let (cfg, problems) = Config::load();
    if !problems.is_empty() {
        bail!("{} did not load: {}", paths::tilde(&paths::config_file()), problems[0].message);
    }
    let base = url_override.unwrap_or_else(|| url(&cfg));
    let tok = token(fresh)?;
    let name = crate::sys::machine_name(&cfg);
    let link = pair_link(&base, &tok, &name);
    if fresh {
        eprintln!("rotated phone token; previously paired phones must re-pair");
    }
    if base.starts_with("http://") {
        eprintln!("warning: {base} is plain HTTP; set [phone] cert and key for HTTPS");
    }
    println!("{link}");
    let qr = std::process::Command::new("qrencode").args(["-t", "ANSIUTF8", &link]).status();
    if !qr.is_ok_and(|s| s.success()) {
        eprintln!("(install qrencode to print a QR code)");
    }
    Ok(0)
}

fn hash_f64<H: Hasher>(h: &mut H, v: f64) {
    v.to_bits().hash(h);
}

/// What the phone shows of a machine's health: the level, which reasons and the
/// battery. A reason's wording carries a reading ("CPU is at 91°C") that moves
/// every few seconds, so it goes out with the next version, not as one.
fn hash_health<H: Hasher>(h: &mut H, v: Option<&serde_json::Value>) {
    let Some(v) = v else {
        return 0u8.hash(h);
    };
    let lamp = v.get("lamp");
    lamp.and_then(|l| l.get("level")).and_then(|x| x.as_str()).hash(h);
    for r in lamp.and_then(|l| l.get("reasons")).and_then(|x| x.as_array()).into_iter().flatten() {
        r.get("key").and_then(|k| k.as_str()).or_else(|| wire::reason_text(r)).hash(h);
    }
    let battery = v.get("battery");
    battery.and_then(|b| b.get("percent")).and_then(|x| x.as_u64()).hash(h);
    battery.and_then(|b| b.get("charging")).and_then(|x| x.as_bool()).hash(h);
}

/// Zero-allocation structural hash ignoring volatile 1 Hz telemetry meters and clocks.
fn hash_task_view<H: Hasher>(h: &mut H, t: &yard_core::model::TaskView) {
    t.id.hash(h);
    t.label.hash(h);
    t.description.hash(h);
    t.tags.hash(h);
    t.pin.hash(h);
    t.heavy.hash(h);
    t.confirm.as_str().hash(h);
    t.stop_confirm.as_str().hash(h);
    t.shelf.hash(h);
    t.stale.hash(h);
    t.phase.hash(h);
    hash_f64(h, t.since);
    if let Some(s) = &t.step {
        s.index.hash(h);
        s.total.hash(h);
        s.name.hash(h);
        s.attempt.hash(h);
    } else {
        0u8.hash(h);
    }
    t.message.hash(h);
    if let Some(e) = &t.error {
        e.index.hash(h);
        e.text.hash(h);
        e.file.hash(h);
        e.line.hash(h);
        e.col.hash(h);
        e.matcher.hash(h);
    } else {
        0u8.hash(h);
    }
    if let Some(l) = &t.last {
        std::mem::discriminant(&l.outcome).hash(h);
        hash_f64(h, l.at);
        hash_f64(h, l.duration);
        l.message.hash(h);
    } else {
        0u8.hash(h);
    }
    t.typical.map(f64::to_bits).hash(h);
    t.queue_pos.hash(h);
    t.schedule.hash(h);
    t.next_run.map(f64::to_bits).hash(h);
    t.next_label.hash(h);
    t.overdue.as_ref().map(|o| (o.at.to_bits(), o.runs, &o.label, &o.why)).hash(h);
    t.approval.as_ref().map(|a| (&a.state, &a.file, &a.what)).hash(h);
    t.watched.hash(h);
    t.target.as_ref().map(|tg| (&tg.name, &tg.sha, tg.dirty, tg.at.map(f64::to_bits), tg.behind, &tg.failed)).hash(h);
    t.repo_targets.len().hash(h);
    for tg in &t.repo_targets {
        (&tg.name, &tg.sha, tg.dirty, tg.behind, &tg.failed).hash(h);
    }
    t.place.hash(h);
    t.machine.hash(h);
    t.unreachable.map(f64::to_bits).hash(h);
    t.git.as_ref().map(|g| (&g.branch, g.dirty, g.ahead, g.behind, &g.head)).hash(h);
}

fn structural_hash(snap: &Snapshot) -> u64 {
    let mut h = DefaultHasher::new();
    snap.version.hash(&mut h);
    snap.machine.hash(&mut h);
    snap.has_editor.hash(&mut h);
    snap.has_terminal.hash(&mut h);
    snap.history_rev.hash(&mut h);
    snap.battery.is_some().hash(&mut h);
    if let Some(b) = snap.battery {
        b.percent.hash(&mut h);
        b.charging.hash(&mut h);
    }
    snap.tasks.len().hash(&mut h);
    for t in &snap.tasks {
        hash_task_view(&mut h, t);
    }
    snap.mainline.current.hash(&mut h);
    snap.mainline.beside.hash(&mut h);
    snap.mainline.queue.hash(&mut h);
    snap.mainline.cap.hash(&mut h);
    snap.mainline.waiting_memory.hash(&mut h);
    snap.mainline.recent.len().hash(&mut h);
    for r in &snap.mainline.recent {
        (&r.task, &r.place, r.ended.to_bits(), r.code).hash(&mut h);
        std::mem::discriminant(&r.outcome).hash(&mut h);
    }
    snap.mainline.waits.len().hash(&mut h);
    for (k, w) in &snap.mainline.waits {
        k.hash(h_ref(&mut h));
        w.lanes.hash(&mut h);
        w.why.hash(&mut h);
    }
    snap.problems.len().hash(&mut h);
    for p in &snap.problems {
        (&p.file, &p.message).hash(&mut h);
    }
    snap.places.len().hash(&mut h);
    for p in &snap.places {
        (&p.name, &p.state, p.since.to_bits(), &p.reason, &p.jobs, p.max_jobs, p.full, p.cores.map(f32::to_bits), p.mem, p.mem_asked)
            .hash(&mut h);
    }
    snap.probes.len().hash(&mut h);
    for p in &snap.probes {
        (&p.id, &p.label, &p.kind, &p.after, p.fails_down, std::mem::discriminant(&p.status), p.since.to_bits(), &p.reason, p.fails)
            .hash(&mut h);
    }
    snap.peers.len().hash(&mut h);
    for p in &snap.peers {
        (&p.name, &p.state, p.since.to_bits(), &p.reason, p.runs, p.tasks.len(), p.probes.len()).hash(&mut h);
        if let Some(s) = &p.summary {
            (&s.lamp, s.tasks, s.failing.len(), s.overdue.len(), s.running.len(), s.problems).hash(&mut h);
        }
        for t in &p.tasks {
            hash_task_view(&mut h, t);
        }
        for pr in &p.probes {
            (&pr.id, &pr.label, &pr.kind, &pr.after, pr.fails_down, std::mem::discriminant(&pr.status), pr.since.to_bits(), &pr.reason)
                .hash(&mut h);
        }
        hash_health(&mut h, p.health.as_ref());
        hash_health(&mut h, p.summary.as_ref().and_then(|s| s.health.as_ref()));
    }
    if let Some(sv) = &snap.serve {
        (&sv.name, &sv.state, &sv.jobs, sv.max_jobs, sv.full).hash(&mut h);
    }
    hash_health(&mut h, snap.health.as_ref());
    snap.inspection.as_ref().map(|i| (i.rev, i.act, i.tidy, i.repos)).hash(&mut h);
    snap.tabs.len().hash(&mut h);
    for t in &snap.tabs {
        (&t.name, &t.tags).hash(&mut h);
    }
    h.finish()
}

fn h_ref<H>(h: &mut H) -> &mut H {
    h
}

fn cached_wire_palette() -> WirePalette {
    static PALETTE: std::sync::OnceLock<Mutex<(bool, Option<(std::time::SystemTime, u64)>, WirePalette)>> = std::sync::OnceLock::new();
    let key =
        bar_anchor::palette::theme_json_path().and_then(|p| std::fs::metadata(p).ok()).and_then(|m| Some((m.modified().ok()?, m.len())));
    let mu = PALETTE.get_or_init(|| Mutex::new((false, None, WirePalette::nord())));
    if let Ok(g) = mu.lock() {
        if g.0 && g.1 == key {
            return g.2.clone();
        }
    }
    let pal = WirePalette::active();
    if let Ok(mut g) = mu.lock() {
        *g = (true, key, pal.clone());
    }
    pal
}

fn gzip_bytes(data: &[u8]) -> Option<Arc<Vec<u8>>> {
    if data.len() < 512 {
        return None;
    }
    let mut enc = flate2::write::GzEncoder::new(Vec::with_capacity(data.len() / 4), flate2::Compression::fast());
    enc.write_all(data).ok()?;
    Some(Arc::new(enc.finish().ok()?))
}

struct CachedPayload {
    key: (u64, u64),
    json: Arc<String>,
    gz: Option<Arc<Vec<u8>>>,
}

struct Current {
    version: u64,
    structural: u64,
    built_at: Instant,
    machine: String,
    daemon_ok: bool,
    /// There is a word on the daemon since a phone last woke the follower: a
    /// snapshot, or that it is away.
    heard: bool,
    snap: Arc<Snapshot>,
    built_ver: u64,
    screen_json: Arc<String>,
    screen_gz: Option<Arc<Vec<u8>>>,
    glance_json: Arc<String>,
    glance_gz: Option<Arc<Vec<u8>>>,
}

struct Server {
    demo: bool,
    token_override: Option<String>,
    daemon_epoch: std::sync::atomic::AtomicU64,
    current: Mutex<Current>,
    changed: Condvar,
    /// When a phone last asked for something.
    asked_at: Mutex<Instant>,
    wanted: Condvar,
    inspection_cache: Mutex<Option<CachedPayload>>,
    history_cache: Mutex<Option<CachedPayload>>,
}

impl Server {
    fn from_snapshot(snap: Snapshot, demo: bool, version: u64, palette: WirePalette) -> Server {
        let structural = structural_hash(&snap);
        let machine = if snap.machine.is_empty() { "local".into() } else { snap.machine.clone() };
        let (screen, glance) = wire::build_screen_and_glance(&snap, version, demo, palette);
        let screen_json = Arc::new(serde_json::to_string(&screen).unwrap_or_else(|_| "{}".into()));
        let glance_json = Arc::new(serde_json::to_string(&glance).unwrap_or_else(|_| "{}".into()));
        Server {
            demo,
            token_override: None,
            daemon_epoch: std::sync::atomic::AtomicU64::new(1),
            current: Mutex::new(Current {
                version,
                structural,
                built_at: Instant::now(),
                machine,
                daemon_ok: true,
                heard: demo,
                snap: Arc::new(snap),
                built_ver: version,
                screen_json,
                screen_gz: None,
                glance_json,
                glance_gz: None,
            }),
            changed: Condvar::new(),
            asked_at: Mutex::new(Instant::now()),
            wanted: Condvar::new(),
            inspection_cache: Mutex::new(None),
            history_cache: Mutex::new(None),
        }
    }

    fn bump_daemon_epoch(&self) {
        self.daemon_epoch.fetch_add(1, Ordering::Release);
    }

    fn epoch(&self) -> u64 {
        self.daemon_epoch.load(Ordering::Acquire)
    }

    fn expected_token(&self) -> Option<String> {
        self.token_override.clone().or_else(current_token)
    }

    /// The daemon went or came back. The screen says which, so it is a new one.
    fn set_daemon_ok(&self, ok: bool) {
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        cur.heard = true;
        if cur.daemon_ok != ok {
            cur.daemon_ok = ok;
            cur.version = (cur.version + 1).max(model::now().max(0.0) as u64);
        }
        self.changed.notify_all();
    }

    /// A phone asks: the daemon is followed from now, if it was not, and the
    /// first word from it waited for.
    fn asked(&self) {
        if self.demo {
            return;
        }
        *self.asked_at.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.wanted.notify_all();
        let until = Instant::now() + FIRST_WORD;
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        while !cur.heard {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            cur = self.changed.wait_timeout(cur, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Whether no phone has asked for a while.
    fn quiet(&self) -> bool {
        self.asked_at.lock().unwrap_or_else(|e| e.into_inner()).elapsed() > QUIET
    }

    /// Blocks until a phone asks. What is here is old by then, whichever way
    /// the daemon was, so that phone waits for the first word.
    fn wait_for_a_phone(&self) {
        let mut at = self.asked_at.lock().unwrap_or_else(|e| e.into_inner());
        while at.elapsed() > QUIET {
            self.current.lock().unwrap_or_else(|e| e.into_inner()).heard = false;
            at = self.wanted.wait(at).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn ingest(&self, snap: Snapshot) {
        let key = structural_hash(&snap);
        let active = snap.tasks.iter().any(|t| t.phase.active()) || !snap.mainline.queue.is_empty();
        let now_s = model::now();
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let first = !std::mem::replace(&mut cur.heard, true);
        if first {
            self.changed.notify_all();
        }
        let elapsed = cur.built_at.elapsed();
        // Back from being away is a change of its own.
        let structural_changed = key != cur.structural || !cur.daemon_ok;
        let telemetry_due = active && elapsed >= TELEMETRY_INTERVAL;
        let heartbeat_due = elapsed >= HEARTBEAT_INTERVAL;
        if !structural_changed && !telemetry_due && !heartbeat_due && cur.version > 0 {
            // No version of its own, but what the next one is built from.
            cur.daemon_ok = true;
            cur.snap = Arc::new(snap);
            return;
        }
        let version = (cur.version + 1).max(now_s.max(0.0) as u64);
        let machine = if snap.machine.is_empty() { cur.machine.clone() } else { snap.machine.clone() };
        cur.version = version;
        cur.structural = key;
        cur.built_at = Instant::now();
        cur.machine = machine;
        cur.daemon_ok = true;
        cur.snap = Arc::new(snap);
        // Leave `built_ver` behind so screen/glance JSON is built lazily on demand.
        drop(cur);
        self.changed.notify_all();
    }

    /// How long until the next heartbeat; none while there is nothing to say,
    /// or the daemon was not heard since a quiet time.
    fn until_beat(&self, cur: &Current) -> Option<Duration> {
        (cur.heard && cur.daemon_ok && cur.version > 0 && !self.demo).then(|| HEARTBEAT_INTERVAL.saturating_sub(cur.built_at.elapsed()))
    }

    /// An idle daemon pushes nothing, yet "ok 5 min ago" moves on: the same
    /// state again, as of now, when it is time.
    fn beat(&self, cur: &mut Current) {
        if self.until_beat(cur) != Some(Duration::ZERO) {
            return;
        }
        let now = model::now();
        Arc::make_mut(&mut cur.snap).now = now;
        cur.version = (cur.version + 1).max(now.max(0.0) as u64);
        cur.built_at = Instant::now();
        self.changed.notify_all();
    }

    fn revs(&self) -> (u64, u64, Option<u64>) {
        let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        (self.epoch(), cur.snap.history_rev, cur.snap.inspection.as_ref().map(|i| i.rev))
    }

    fn ensure_built(&self, want_screen: bool, want_gz: bool) -> (u64, Body) {
        let (need_build, snap, away) = {
            let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
            let ver = cur.version;
            if cur.built_ver == ver {
                let json = if want_screen { cur.screen_json.clone() } else { cur.glance_json.clone() };
                if want_gz && json.len() >= 512 {
                    let cached = if want_screen { cur.screen_gz.clone() } else { cur.glance_gz.clone() };
                    if let Some(gz) = cached {
                        return (ver, Body::Gzip(gz));
                    }
                    drop(cur);
                    if let Some(gz) = gzip_bytes(json.as_bytes()) {
                        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
                        if cur.built_ver == ver && cur.version == ver {
                            if want_screen {
                                cur.screen_gz = Some(gz.clone());
                            } else {
                                cur.glance_gz = Some(gz.clone());
                            }
                        }
                        return (ver, Body::Gzip(gz));
                    }
                }
                return (ver, Body::Shared(json));
            }
            (ver, cur.snap.clone(), !cur.daemon_ok)
        };
        let palette = cached_wire_palette();
        let (mut screen, mut glance) = wire::build_screen_and_glance(&snap, need_build, self.demo, palette);
        if away {
            wire::mark_away(&mut screen, &mut glance);
        }
        let screen_json = Arc::new(serde_json::to_string(&screen).unwrap_or_else(|_| "{}".into()));
        let glance_json = Arc::new(serde_json::to_string(&glance).unwrap_or_else(|_| "{}".into()));
        let mut out_gz = None;
        if want_gz {
            let src = if want_screen { &screen_json } else { &glance_json };
            out_gz = gzip_bytes(src.as_bytes());
        }
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if cur.version == need_build {
            cur.built_ver = need_build;
            cur.screen_json = screen_json.clone();
            cur.glance_json = glance_json.clone();
            cur.screen_gz = if want_screen { out_gz.clone() } else { None };
            cur.glance_gz = if !want_screen { out_gz.clone() } else { None };
        }
        drop(cur);
        if let Some(gz) = out_gz {
            (need_build, Body::Gzip(gz))
        } else {
            let json = if want_screen { screen_json } else { glance_json };
            (need_build, Body::Shared(json))
        }
    }

    fn screen_after(&self, after: Option<u64>, wait: Duration, if_none_match: Option<&str>, want_gz: bool) -> (u16, Body, Option<String>) {
        let deadline = Instant::now() + wait;
        let ver = {
            let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(after) = after {
                while cur.version == after {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    self.beat(&mut cur);
                    if cur.version != after {
                        break;
                    }
                    let left = self.until_beat(&cur).map_or(left, |b| left.min(b));
                    cur = self.changed.wait_timeout(cur, left).unwrap_or_else(|e| e.into_inner()).0;
                }
            }
            self.beat(&mut cur);
            cur.version
        };
        let tag = format!("\"v{ver}\"");
        if etag_matches(if_none_match, &tag) {
            return (304, Body::Owned(String::new()), Some(tag));
        }
        let (built_ver, body) = self.ensure_built(true, want_gz);
        (200, body, Some(format!("\"v{built_ver}\"")))
    }

    fn glance(&self, if_none_match: Option<&str>, want_gz: bool) -> (u16, Body, Option<String>) {
        let ver = {
            let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
            self.beat(&mut cur);
            cur.version
        };
        let tag = format!("\"v{ver}\"");
        if etag_matches(if_none_match, &tag) {
            return (304, Body::Owned(String::new()), Some(tag));
        }
        let (built_ver, body) = self.ensure_built(false, want_gz);
        (200, body, Some(format!("\"v{built_ver}\"")))
    }

    fn hello(&self) -> String {
        let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "wire": wire::VERSION,
            "version": cur.version,
            "machine": cur.machine,
            "read_only": self.demo,
            "daemon_ok": cur.daemon_ok,
        })
        .to_string()
    }

    fn task_meta(&self, id: &str) -> (Phase, Option<String>) {
        let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let task = cur.snap.tasks.iter().find(|t| t.id == id).or_else(|| cur.snap.peers.iter().flat_map(|p| &p.tasks).find(|t| t.id == id));
        match task {
            Some(t) => {
                let err = t.error.as_ref().map(|e| e.text.clone()).or_else(|| yard_core::status::failure(t));
                (t.phase, err)
            }
            None => (Phase::Idle, None),
        }
    }
}

/// `yard serve [--listen ADDR] [--demo]`
pub fn serve(rest: &[String]) -> Result<i32> {
    #[cfg(unix)]
    ignore_sigpipe();
    let mut demo = false;
    let mut listen_override: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--demo" => demo = true,
            "--listen" => {
                i += 1;
                listen_override = Some(rest.get(i).context("--listen needs an address")?.clone());
            }
            other if other.starts_with("--listen=") => {
                listen_override = Some(other["--listen=".len()..].to_string());
            }
            "--help" | "-h" => {
                println!("usage: yard serve [--listen ADDR] [--demo]");
                return Ok(0);
            }
            other => bail!("unknown flag: {other}"),
        }
        i += 1;
    }

    let (cfg, problems) = Config::load();
    if !problems.is_empty() && !demo {
        bail!("{} did not load, so nothing is served: {}", paths::tilde(&paths::config_file()), problems[0].message);
    }
    let tls = tls_config(&cfg)?;
    let listen = listen_override.unwrap_or_else(|| cfg.phone.listen.clone());
    token(false)?;

    let server = if demo {
        Arc::new(Server::from_snapshot(wire::demo::snapshot(), true, 1, WirePalette::nord()))
    } else {
        let initial = protocol::request(&Request::Snapshot).ok().and_then(|r| r.snapshot.map(|s| *s));
        let away = initial.is_none();
        let initial =
            initial.unwrap_or_else(|| Snapshot { machine: crate::sys::machine_name(&cfg), now: model::now(), ..Default::default() });
        let version = model::now().max(0.0) as u64;
        let s = Arc::new(Server::from_snapshot(initial, false, version, WirePalette::active()));
        if away {
            s.set_daemon_ok(false);
        }
        let follower = s.clone();
        std::thread::Builder::new().name("yard-phone-sub".into()).spawn(move || follow_daemon(follower))?;
        s
    };

    let listener = TcpListener::bind(&listen).with_context(|| format!("could not listen on {listen}"))?;
    eprintln!(
        "yard serve: {} on {listen}{}; pair a phone with `yard pair`",
        if tls.is_some() { "HTTPS" } else { "HTTP" },
        if demo { " (demo)" } else { "" },
    );

    let open = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        let Ok(tcp) = conn else { continue };
        if open.load(Ordering::Relaxed) >= MAX_OPEN {
            continue;
        }
        let seat = Seat::take(&open);
        let server = server.clone();
        let tls = tls.clone();
        std::thread::spawn(move || {
            let _seat = seat;
            handle(&server, tcp, tls);
        });
    }
    Ok(0)
}

/// How long after the last request the daemon is still followed.
const QUIET: Duration = Duration::from_secs(180);
/// How long the first request after a quiet time waits for the daemon.
const FIRST_WORD: Duration = Duration::from_secs(3);

fn follow_daemon(server: Arc<Server>) {
    loop {
        // Each snapshot is the whole state, read and hashed: nothing to do
        // while no phone looks.
        server.wait_for_a_phone();
        if let Ok(events) = protocol::subscribe(SubKind::Snapshot) {
            server.bump_daemon_epoch();
            let mut quiet = false;
            for ev in events {
                match ev {
                    Ok(Event::Snapshot(snap)) => server.ingest(*snap),
                    Ok(_) => {}
                    Err(_) => break,
                }
                quiet = server.quiet();
                if quiet {
                    break;
                }
            }
            if quiet {
                continue;
            }
        }
        server.set_daemon_ok(false);
        std::thread::sleep(RECONNECT_DELAY);
    }
}

struct Seat(Arc<AtomicUsize>);

impl Seat {
    fn take(open: &Arc<AtomicUsize>) -> Seat {
        open.fetch_add(1, Ordering::Relaxed);
        Seat(open.clone())
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(unix)]
fn ignore_sigpipe() {
    // SAFETY: ignoring SIGPIPE before spawning worker threads keeps dropped mobile sockets from killing the server.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

enum Body {
    Owned(String),
    Shared(Arc<String>),
    Gzip(Arc<Vec<u8>>),
}

impl Body {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Body::Owned(s) => s.as_bytes(),
            Body::Shared(s) => s.as_bytes(),
            Body::Gzip(b) => b.as_slice(),
        }
    }

    fn is_gzip(&self) -> bool {
        matches!(self, Body::Gzip(_))
    }

    #[cfg(test)]
    fn as_str(&self) -> &str {
        match self {
            Body::Owned(s) => s,
            Body::Shared(s) => s,
            Body::Gzip(_) => panic!("unexpected gzip body"),
        }
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// When the bytes now arriving must have arrived. Kept outside the socket, as
/// TLS sits between it and the code that reads requests.
type Deadline = Rc<Cell<Option<Instant>>>;

/// The socket under TLS, so a handshake counts too: with only a timeout per
/// read, a client that sends a byte now and then holds its seat for hours.
struct UntilStream {
    tcp: TcpStream,
    deadline: Deadline,
}

impl Read for UntilStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = match self.deadline.get() {
            Some(at) => at.saturating_duration_since(Instant::now()),
            None => ARRIVE,
        };
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.tcp.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let n = self.tcp.read(buf)?;
        if n > 0 && self.deadline.get().is_none() {
            self.deadline.set(Some(Instant::now() + ARRIVE));
        }
        Ok(n)
    }
}

impl Write for UntilStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.flush()
    }
}

fn head_line(r: &mut impl BufRead, line: &mut String, budget: &mut usize) -> Result<usize> {
    line.clear();
    let n = r.by_ref().take(*budget as u64).read_line(line)?;
    *budget = budget.saturating_sub(n);
    if n > 0 && !line.ends_with('\n') {
        bail!("request head is too long or truncated");
    }
    Ok(n)
}

struct HttpReq {
    method: String,
    path: String,
    query: String,
    auth: Option<String>,
    if_none_match: Option<String>,
    accept_gzip: bool,
    close: bool,
}

fn read_request(r: &mut impl BufRead) -> Result<HttpReq> {
    let mut budget = MAX_HEAD as usize;
    let mut line = String::new();
    // Wait for the request line with the connection's idle timeout; start ARRIVE once bytes begin.
    head_line(r, &mut line, &mut budget)?;
    let deadline = Instant::now() + ARRIVE;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut auth = None;
    let mut if_none_match = None;
    let mut accept_gzip = false;
    let mut close = false;
    for _ in 0..100 {
        if Instant::now() > deadline {
            bail!("request head timed out");
        }
        if head_line(r, &mut line, &mut budget)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("if-none-match") {
                if_none_match = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("accept-encoding") {
                accept_gzip = v.to_ascii_lowercase().contains("gzip");
            } else if k.eq_ignore_ascii_case("connection") && v.to_ascii_lowercase().contains("close") {
                close = true;
            }
        }
    }
    Ok(HttpReq { method, path, query, auth, if_none_match, accept_gzip, close })
}

fn respond(w: &mut impl Write, status: u16, body: &Body, etag: Option<&str>, keep_alive: bool) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut bw = BufWriter::with_capacity(16 * 1024, w);
    if status == 304 {
        if let Some(tag) = etag {
            write!(bw, "HTTP/1.1 304 Not Modified\r\nETag: {tag}\r\nCache-Control: no-store\r\nConnection: {conn}\r\n\r\n")?;
        } else {
            write!(bw, "HTTP/1.1 304 Not Modified\r\nCache-Control: no-store\r\nConnection: {conn}\r\n\r\n")?;
        }
        return bw.flush();
    }
    let bytes = body.as_bytes();
    let enc = if body.is_gzip() { "Content-Encoding: gzip\r\nVary: Accept-Encoding\r\n" } else { "" };
    if let Some(tag) = etag {
        write!(
            bw,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{enc}Content-Length: {}\r\nETag: {tag}\r\nCache-Control: no-store\r\nConnection: {conn}\r\n\r\n",
            bytes.len()
        )?;
    } else {
        write!(
            bw,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{enc}Content-Length: {}\r\nCache-Control: no-store\r\nConnection: {conn}\r\n\r\n",
            bytes.len()
        )?;
    }
    bw.write_all(bytes)?;
    bw.flush()
}

fn err_json(status: u16, msg: &str) -> (u16, Body, Option<String>) {
    (status, Body::Owned(json!({ "error": msg }).to_string()), None)
}

fn etag_matches(header: Option<&str>, etag: &str) -> bool {
    header.is_some_and(|h| h.split(',').any(|t| t.trim() == etag || t.trim() == "*"))
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| v)
}

fn query_u64(query: &str, key: &str) -> Option<u64> {
    query_param(query, key).and_then(|v| v.parse().ok())
}

fn route(server: &Server, req: &HttpReq, wait: Duration) -> (u16, Body, Option<String>) {
    let bearer = req.auth.as_deref().and_then(|a| a.strip_prefix("Bearer ")).unwrap_or("");
    if !server.expected_token().is_some_and(|t| same_bytes(bearer.trim(), &t)) {
        return err_json(401, "This phone is not paired. Run `yard pair` on the host.");
    }
    if req.method != "GET" {
        return err_json(405, "This viewer server is read-only (GET only).");
    }
    let path = req.path.trim_end_matches('/');
    server.asked();
    match path {
        "/v1/hello" => (200, Body::Owned(server.hello()), None),
        "/v1/screen" => server.screen_after(query_u64(&req.query, "after"), wait, req.if_none_match.as_deref(), req.accept_gzip),
        "/v1/glance" => server.glance(req.if_none_match.as_deref(), req.accept_gzip),
        "/v1/history" => history_route(server, &req.query, req.accept_gzip),
        "/v1/inspection" => inspection_route(server, req.accept_gzip),
        p if p.starts_with("/v1/log/") => log_route(server, &p["/v1/log/".len()..], &req.query, req.accept_gzip),
        _ => err_json(404, "Nothing lives there."),
    }
}

fn maybe_gz_owned(json: String, want_gz: bool) -> Body {
    if want_gz {
        if let Some(gz) = gzip_bytes(json.as_bytes()) {
            return Body::Gzip(gz);
        }
    }
    Body::Owned(json)
}

fn history_route(server: &Server, query: &str, want_gz: bool) -> (u16, Body, Option<String>) {
    let task = query_param(query, "task").and_then(pct_decode).filter(|s| !s.is_empty());
    let limit = query_u64(query, "limit").map(|n| (n as usize).clamp(1, MAX_HISTORY_LIMIT));
    if server.demo {
        let mut h = wire::demo::history_data();
        if let Some(id) = task {
            h.records.retain(|r| r.task == id);
            h.days = yard_core::history::episodes(&h.records, wire::demo::NOW);
        }
        if let Some(l) = limit {
            if h.records.len() > l {
                let keep = h.records.len() - l;
                h.records.drain(..keep);
            }
        }
        return (200, maybe_gz_owned(serde_json::to_string(&h).unwrap_or_else(|_| "{}".into()), want_gz), None);
    }
    let is_default = task.is_none() && matches!(limit, None | Some(DEFAULT_HISTORY_LIMIT));
    let (epoch, hist_rev, _) = server.revs();
    let cache_key = (epoch, hist_rev);
    if is_default {
        if let Ok(g) = server.history_cache.lock() {
            if let Some(ref c) = *g {
                if c.key == cache_key {
                    if want_gz && c.json.len() >= 512 {
                        if let Some(ref gz) = c.gz {
                            return (200, Body::Gzip(gz.clone()), None);
                        }
                        let json = c.json.clone();
                        drop(g);
                        if let Some(gz) = gzip_bytes(json.as_bytes()) {
                            if let Ok(mut g) = server.history_cache.lock() {
                                if let Some(ref mut c) = *g {
                                    if c.key == cache_key {
                                        c.gz = Some(gz.clone());
                                    }
                                }
                            }
                            return (200, Body::Gzip(gz), None);
                        }
                        return (200, Body::Shared(json), None);
                    }
                    return (200, Body::Shared(c.json.clone()), None);
                }
            }
        }
    }
    let limit = if is_default { Some(DEFAULT_HISTORY_LIMIT) } else { limit };
    match protocol::request(&Request::History { id: task, limit }) {
        Ok(r) if r.ok => match r.history {
            Some(h) => {
                let json = Arc::new(serde_json::to_string(&h).unwrap_or_else(|_| "{}".into()));
                let gz = if want_gz { gzip_bytes(json.as_bytes()) } else { None };
                if is_default {
                    if let Ok(mut g) = server.history_cache.lock() {
                        *g = Some(CachedPayload { key: cache_key, json: json.clone(), gz: gz.clone() });
                    }
                }
                if let Some(gz) = gz {
                    (200, Body::Gzip(gz), None)
                } else {
                    (200, Body::Shared(json), None)
                }
            }
            None => err_json(503, "The daemon returned no history."),
        },
        Ok(r) => err_json(503, r.error.as_deref().unwrap_or("History request failed.")),
        Err(e) => err_json(503, &format!("Could not reach daemon: {e}")),
    }
}

fn log_route(server: &Server, raw_id: &str, query: &str, want_gz: bool) -> (u16, Body, Option<String>) {
    let Some(id) = pct_decode(raw_id).filter(|s| !s.is_empty()) else {
        return err_json(400, "Invalid task id.");
    };
    let run = query_u64(query, "run");
    let from = query_u64(query, "from");
    if server.demo {
        let reply = wire::demo::log(&id);
        let reply = if let Some(f) = from.filter(|f| *f >= reply.end) {
            wire::LogReply { from: f, end: reply.end, text: String::new(), ..reply }
        } else {
            reply
        };
        return (200, maybe_gz_owned(serde_json::to_string(&reply).unwrap_or_else(|_| "{}".into()), want_gz), None);
    }
    let (phase, err_text) = match run.and_then(|r| history_record(&id, Some(r))) {
        Some(rec) => record_meta(rec),
        None => server.task_meta(&id),
    };
    match protocol::request(&Request::Log { id: id.clone(), run, from }) {
        Ok(r) if r.ok => {
            let chunk = r.log.unwrap_or_default();
            let reply = wire::build_log_reply(&id, run, chunk, phase, err_text.as_deref());
            (200, maybe_gz_owned(serde_json::to_string(&reply).unwrap_or_else(|_| "{}".into()), want_gz), None)
        }
        Ok(r) => {
            let msg = r.error.unwrap_or_else(|| "Log unavailable.".into());
            // Ephemeral or removed tasks (including peer execs) fall back to their latest History copy.
            if run.is_none() && msg.contains("no task named") {
                if let Some(rec) = history_record(&id, None) {
                    if let Ok(hr) = protocol::request(&Request::Log { id: id.clone(), run: Some(rec.run), from }) {
                        if hr.ok {
                            let chunk = hr.log.unwrap_or_default();
                            let run = rec.run;
                            let (hphase, herr) = record_meta(rec);
                            let reply = wire::build_log_reply(&id, Some(run), chunk, hphase, herr.as_deref());
                            return (200, maybe_gz_owned(serde_json::to_string(&reply).unwrap_or_else(|_| "{}".into()), want_gz), None);
                        }
                    }
                }
            }
            let code = if msg.contains("no task named") { 404 } else { 503 };
            err_json(code, &msg)
        }
        Err(e) => err_json(503, &format!("Could not reach daemon: {e}")),
    }
}

fn phase_of_outcome(outcome: yard_core::model::Outcome) -> Phase {
    match outcome {
        yard_core::model::Outcome::Failed => Phase::Failed,
        yard_core::model::Outcome::Ok => Phase::Ok,
        _ => Phase::Idle,
    }
}

/// A finished run's own phase and error, whatever its task does now.
fn record_meta(rec: yard_core::history::RunRecord) -> (Phase, Option<String>) {
    let phase = phase_of_outcome(rec.outcome);
    let why = if phase == Phase::Failed { rec.error.map(|e| e.text).or(rec.message) } else { None };
    (phase, why)
}

/// The History record of a task's run, or of its latest one.
fn history_record(id: &str, run: Option<u64>) -> Option<yard_core::history::RunRecord> {
    let limit = if run.is_some() { MAX_HISTORY_LIMIT } else { 1 };
    let r = protocol::request(&Request::History { id: Some(id.to_string()), limit: Some(limit) }).ok()?;
    if !r.ok {
        return None;
    }
    let mut records = r.history?.records.into_iter();
    match run {
        Some(run) => records.find(|r| r.run == run),
        None => records.max_by(|a, b| a.ended.total_cmp(&b.ended)),
    }
}

fn inspection_route(server: &Server, want_gz: bool) -> (u16, Body, Option<String>) {
    if server.demo {
        return (200, Body::Owned(json!({ "configured": false }).to_string()), None);
    }
    let (epoch, _, insp_rev) = server.revs();
    if let Some(rev) = insp_rev {
        let key = (epoch, rev);
        if let Ok(g) = server.inspection_cache.lock() {
            if let Some(ref c) = *g {
                if c.key == key {
                    if want_gz && c.json.len() >= 512 {
                        if let Some(ref gz) = c.gz {
                            return (200, Body::Gzip(gz.clone()), None);
                        }
                        let json = c.json.clone();
                        drop(g);
                        if let Some(gz) = gzip_bytes(json.as_bytes()) {
                            if let Ok(mut g) = server.inspection_cache.lock() {
                                if let Some(ref mut c) = *g {
                                    if c.key == key {
                                        c.gz = Some(gz.clone());
                                    }
                                }
                            }
                            return (200, Body::Gzip(gz), None);
                        }
                        return (200, Body::Shared(json), None);
                    }
                    return (200, Body::Shared(c.json.clone()), None);
                }
            }
        }
    }
    match protocol::request(&Request::Inspection) {
        Ok(r) if r.ok => match r.inspection {
            Some(ins) => {
                let json = Arc::new(serde_json::to_string(&ins).unwrap_or_else(|_| "{}".into()));
                let gz = if want_gz { gzip_bytes(json.as_bytes()) } else { None };
                if let Some(rev) = insp_rev {
                    if let Ok(mut g) = server.inspection_cache.lock() {
                        *g = Some(CachedPayload { key: (epoch, rev), json: json.clone(), gz: gz.clone() });
                    }
                }
                if let Some(gz) = gz {
                    (200, Body::Gzip(gz), None)
                } else {
                    (200, Body::Shared(json), None)
                }
            }
            None => (200, Body::Owned(json!({ "configured": false }).to_string()), None),
        },
        Ok(r) => {
            let msg = r.error.unwrap_or_default();
            if msg.contains("Inspection is off") {
                (200, Body::Owned(json!({ "configured": false }).to_string()), None)
            } else {
                err_json(503, &msg)
            }
        }
        Err(e) => err_json(503, &format!("Could not reach daemon: {e}")),
    }
}

fn handle(server: &Server, tcp: TcpStream, tls: Option<Arc<rustls::ServerConfig>>) {
    let peer = tcp.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(15)));
    let deadline: Deadline = Rc::new(Cell::new(Some(Instant::now() + ARRIVE)));
    let tcp = UntilStream { tcp, deadline: deadline.clone() };
    let stream: Box<dyn Stream> = match tls {
        Some(cfg) => match rustls::ServerConnection::new(cfg) {
            Ok(conn) => Box::new(rustls::StreamOwned::new(conn, tcp)),
            Err(_) => return,
        },
        None => Box::new(tcp),
    };
    let mut reader = BufReader::with_capacity(8 * 1024, stream);
    loop {
        let req = match read_request(&mut reader) {
            Ok(r) if !r.method.is_empty() => r,
            _ => return,
        };
        let (status, body, etag) = route(server, &req, LONG_POLL);
        // Drop unauthenticated or malformed clients immediately instead of holding a seat.
        let keep_alive = !req.close && !matches!(status, 400 | 401 | 405);
        if respond(reader.get_mut(), status, &body, etag.as_deref(), keep_alive).is_err() {
            return;
        }
        eprintln!("{peer} {} {} {status}", shown(&req.method), shown(&req.path));
        if !keep_alive {
            return;
        }
        // The next request may take its time to start, but not to arrive.
        deadline.set((!reader.buffer().is_empty()).then(|| Instant::now() + ARRIVE));
    }
}

fn shown(s: &str) -> String {
    let short: String = s.chars().take(80).collect();
    let dots = if short.len() < s.len() { "..." } else { "" };
    format!("{}{dots}", short.escape_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_server() -> Server {
        let mut s = Server::from_snapshot(wire::demo::snapshot(), true, 7, WirePalette::nord());
        s.token_override = Some("a".repeat(64));
        s
    }

    fn req(method: &str, path: &str, query: &str, token: Option<&str>) -> HttpReq {
        HttpReq {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            auth: token.map(|t| format!("Bearer {t}")),
            if_none_match: None,
            accept_gzip: false,
            close: true,
        }
    }

    #[test]
    fn a_daemon_that_goes_is_a_new_screen_that_says_so() {
        let s = test_server();
        let tok = "a".repeat(64);
        s.set_daemon_ok(false);
        let (st, body, _) = route(&s, &req("GET", "/v1/screen", "after=7", Some(&tok)), Duration::ZERO);
        let screen: wire::Screen = serde_json::from_str(body.as_str()).unwrap();
        assert_eq!((st, screen.away, screen.lamp.state.as_str()), (200, true, "offline"));
        assert!(screen.version > 7 && !screen.notices.is_empty());
        let (_, body, _) = route(&s, &req("GET", "/v1/glance", "", Some(&tok)), Duration::ZERO);
        assert!(serde_json::from_str::<wire::Glance>(body.as_str()).unwrap().away);
        // Back, with nothing changed meanwhile: a new screen again.
        s.ingest(wire::demo::snapshot());
        let (_, body, _) = route(&s, &req("GET", "/v1/screen", "", Some(&tok)), Duration::ZERO);
        let back: wire::Screen = serde_json::from_str(body.as_str()).unwrap();
        assert!(!back.away && back.version > screen.version);
    }

    #[test]
    fn auth_and_read_only_guards() {
        let s = test_server();
        let tok = "a".repeat(64);
        assert_eq!(route(&s, &req("GET", "/v1/hello", "", None), Duration::ZERO).0, 401);
        assert_eq!(route(&s, &req("GET", "/v1/hello", "", Some("wrong")), Duration::ZERO).0, 401);
        assert_eq!(route(&s, &req("POST", "/v1/hello", "", Some(&tok)), Duration::ZERO).0, 405);
        assert_eq!(route(&s, &req("GET", "/v1/missing", "", Some(&tok)), Duration::ZERO).0, 404);
    }

    #[test]
    fn routes_serve_demo_payloads() {
        let s = test_server();
        let tok = "a".repeat(64);

        let (st, body, _) = route(&s, &req("GET", "/v1/hello", "", Some(&tok)), Duration::ZERO);
        assert_eq!(st, 200);
        let hello: serde_json::Value = serde_json::from_str(body.as_str()).unwrap();
        assert_eq!((hello["wire"].as_u64(), hello["version"].as_u64(), hello["machine"].as_str()), (Some(1), Some(7), Some("desk")));

        let (st, body, etag) = route(&s, &req("GET", "/v1/screen", "after=7", Some(&tok)), Duration::from_millis(5));
        assert_eq!(st, 200);
        assert_eq!(etag.as_deref(), Some("\"v7\""));
        let screen: wire::Screen = serde_json::from_str(body.as_str()).unwrap();
        assert_eq!(screen.version, 7);
        assert_eq!(screen.depots.len(), 3);

        let mut cond = req("GET", "/v1/screen", "after=7", Some(&tok));
        cond.if_none_match = Some("\"v7\"".into());
        assert_eq!(route(&s, &cond, Duration::from_millis(5)).0, 304);

        let (st, body, _) = route(&s, &req("GET", "/v1/glance", "", Some(&tok)), Duration::ZERO);
        assert_eq!(st, 200);
        let glance: wire::Glance = serde_json::from_str(body.as_str()).unwrap();
        assert_eq!(glance.active_count, 2);

        let (st, body, _) = route(&s, &req("GET", "/v1/history", "task=atlas-deploy", Some(&tok)), Duration::ZERO);
        assert_eq!(st, 200);
        let hist: protocol::HistoryData = serde_json::from_str(body.as_str()).unwrap();
        assert!(hist.records.iter().all(|r| r.task == "atlas-deploy"));

        let (st, body, _) = route(&s, &req("GET", "/v1/log/atlas-deploy", "", Some(&tok)), Duration::ZERO);
        assert_eq!(st, 200);
        let log: wire::LogReply = serde_json::from_str(body.as_str()).unwrap();
        assert!(log.error_line.is_some());
    }

    #[test]
    fn phase_of_outcome_maps_finished_exec_states() {
        use yard_core::model::Outcome;
        assert_eq!(phase_of_outcome(Outcome::Failed), Phase::Failed);
        assert_eq!(phase_of_outcome(Outcome::Ok), Phase::Ok);
        assert_eq!(phase_of_outcome(Outcome::Stopped), Phase::Idle);
    }

    #[test]
    fn pair_link_encodes_url_and_name() {
        let link = pair_link("https://broker.frosty.house:8447", "abcd", "frostyarch");
        assert_eq!(link, "switchyard://pair?url=https%3A%2F%2Fbroker.frosty.house%3A8447&token=abcd&name=frostyarch");
    }

    #[test]
    fn structural_hash_ignores_live_memory_and_cpu() {
        let mut a = wire::demo::snapshot();
        let mut b = a.clone();
        b.now += 5.0;
        b.mainline.mem_available -= 1024;
        b.tasks[0].mem = Some(999);
        b.tasks[0].cpu = Some(3.5);
        assert_eq!(structural_hash(&a), structural_hash(&b));
        a.tasks[0].phase = Phase::Failed;
        assert_ne!(structural_hash(&a), structural_hash(&b));
    }

    #[test]
    fn a_machines_health_says_why_and_a_moving_reading_is_no_new_screen() {
        let health = |level: &str, key: &str, text: &str| {
            let mut s = wire::demo::snapshot();
            s.health = Some(json!({"lamp": {"level": level, "reasons": [{"level": level, "key": key, "text": text}]}}));
            s
        };
        let a = health("heads-up", "cpu.temp", "CPU is at 91°C (limit 95°C)");
        assert_eq!(structural_hash(&a), structural_hash(&health("heads-up", "cpu.temp", "CPU is at 92°C (limit 95°C)")));
        assert_ne!(structural_hash(&a), structural_hash(&health("heads-up", "fs:/", "/ is nearly full")));
        let screen = serde_json::to_string(&wire::build_screen(&a, 1, false, WirePalette::nord())).unwrap();
        assert!(screen.contains("CPU is at 91°C (limit 95°C)"), "{screen}");
    }

    #[test]
    fn the_first_phone_after_a_quiet_time_hears_that_the_daemon_is_back() {
        let mut s = test_server();
        s.demo = false;
        s.set_daemon_ok(false);
        *s.asked_at.lock().unwrap() = Instant::now().checked_sub(QUIET * 2).unwrap();
        let s = Arc::new(s);
        let follower = s.clone();
        let t = std::thread::spawn(move || {
            follower.wait_for_a_phone();
            std::thread::sleep(Duration::from_millis(100));
            follower.ingest(wire::demo::snapshot());
        });
        while s.current.lock().unwrap().heard {
            std::thread::yield_now();
        }
        let (_, body, _) = route(&s, &req("GET", "/v1/glance", "", Some(&"a".repeat(64))), Duration::ZERO);
        assert!(!serde_json::from_str::<wire::Glance>(body.as_str()).unwrap().away);
        t.join().unwrap();
    }

    #[test]
    fn screen_gzip_and_peer_task_hash() {
        let s = test_server();
        let tok = "a".repeat(64);
        let mut gz_req = req("GET", "/v1/screen", "", Some(&tok));
        gz_req.accept_gzip = true;
        let (st, body, etag) = route(&s, &gz_req, Duration::ZERO);
        assert_eq!(st, 200);
        assert_eq!(etag.as_deref(), Some("\"v7\""));
        assert!(body.is_gzip());
        let mut dec = flate2::read::GzDecoder::new(body.as_bytes());
        let mut text = String::new();
        dec.read_to_string(&mut text).unwrap();
        let screen: wire::Screen = serde_json::from_str(&text).unwrap();
        assert_eq!(screen.version, 7);

        let mut a = wire::demo::snapshot();
        let mut ptask = a.tasks[0].clone();
        ptask.id = "peer.t1".into();
        ptask.machine = Some("peer".into());
        a.peers.push(yard_core::model::PeerView { name: "peer".into(), state: "up".into(), tasks: vec![ptask], ..Default::default() });
        let mut b = a.clone();
        b.peers[0].tasks[0].queue_pos = Some(3);
        assert_ne!(structural_hash(&a), structural_hash(&b));
    }
}
