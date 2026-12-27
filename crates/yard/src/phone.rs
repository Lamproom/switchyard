//! `yard serve` and `yard pair`: the read-only HTTPS/HTTP viewer server for
//! the Android app, sitting beside `yard daemon` as a normal local client.

use anyhow::{bail, Context, Result};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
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
    let t = std::fs::read_to_string(token_file()).ok()?;
    let t = t.trim();
    (t.len() >= 32).then(|| t.to_string())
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

/// Strips volatile resource meters so structural snapshot comparisons ignore 1 Hz noise.
fn structural_key(snap: &Snapshot) -> String {
    let mut s = snap.clone();
    s.now = 0.0;
    s.mainline.mem_available = 0;
    s.mainline.current_mem = None;
    for t in &mut s.tasks {
        t.mem = None;
        t.cpu = None;
        t.mem_history.clear();
    }
    for p in &mut s.places {
        p.cores_used = 0.0;
        p.mem_used = 0;
        p.job_mem.clear();
        p.job_cores.clear();
    }
    for p in &mut s.probes {
        p.checked = None;
        p.ms = None;
        p.next = 0.0;
    }
    serde_json::to_string(&s).unwrap_or_default()
}

struct Current {
    version: u64,
    structural: String,
    built_at: Instant,
    machine: String,
    daemon_ok: bool,
    snap: Arc<Snapshot>,
    screen_json: Arc<String>,
    glance_json: Arc<String>,
}

struct Server {
    demo: bool,
    token_override: Option<String>,
    current: Mutex<Current>,
    changed: Condvar,
}

impl Server {
    fn from_snapshot(snap: Snapshot, demo: bool, version: u64, palette: WirePalette) -> Server {
        let structural = structural_key(&snap);
        let machine = if snap.machine.is_empty() { "local".into() } else { snap.machine.clone() };
        let screen = wire::build_screen(&snap, version, demo, palette);
        let glance = wire::build_glance(&snap, version);
        let screen_json = Arc::new(serde_json::to_string(&screen).unwrap_or_else(|_| "{}".into()));
        let glance_json = Arc::new(serde_json::to_string(&glance).unwrap_or_else(|_| "{}".into()));
        Server {
            demo,
            token_override: None,
            current: Mutex::new(Current {
                version,
                structural,
                built_at: Instant::now(),
                machine,
                daemon_ok: true,
                snap: Arc::new(snap),
                screen_json,
                glance_json,
            }),
            changed: Condvar::new(),
        }
    }

    fn expected_token(&self) -> Option<String> {
        self.token_override.clone().or_else(current_token)
    }

    fn set_daemon_ok(&self, ok: bool) {
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if cur.daemon_ok != ok {
            cur.daemon_ok = ok;
            self.changed.notify_all();
        }
    }

    fn ingest(&self, snap: Snapshot) {
        let key = structural_key(&snap);
        let active = snap.tasks.iter().any(|t| t.phase.active()) || !snap.mainline.queue.is_empty();
        let now_s = model::now();
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = cur.built_at.elapsed();
        let structural_changed = key != cur.structural;
        let telemetry_due = active && elapsed >= TELEMETRY_INTERVAL;
        let heartbeat_due = elapsed >= HEARTBEAT_INTERVAL;
        if !structural_changed && !telemetry_due && !heartbeat_due && cur.version > 0 {
            cur.daemon_ok = true;
            return;
        }
        let version = (cur.version + 1).max(now_s.max(0.0) as u64);
        let palette = WirePalette::active();
        let machine = if snap.machine.is_empty() { cur.machine.clone() } else { snap.machine.clone() };
        let screen = wire::build_screen(&snap, version, self.demo, palette);
        let glance = wire::build_glance(&snap, version);
        let Ok(screen_s) = serde_json::to_string(&screen) else { return };
        let Ok(glance_s) = serde_json::to_string(&glance) else { return };
        cur.version = version;
        cur.structural = key;
        cur.built_at = Instant::now();
        cur.machine = machine;
        cur.daemon_ok = true;
        cur.snap = Arc::new(snap);
        cur.screen_json = Arc::new(screen_s);
        cur.glance_json = Arc::new(glance_s);
        drop(cur);
        self.changed.notify_all();
    }

    fn screen_after(&self, after: Option<u64>, wait: Duration) -> Arc<String> {
        let deadline = Instant::now() + wait;
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(after) = after {
            while cur.version == after {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                cur = self.changed.wait_timeout(cur, left).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        cur.screen_json.clone()
    }

    fn glance(&self) -> Arc<String> {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).glance_json.clone()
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
        let initial = protocol::request(&Request::Snapshot).ok().and_then(|r| r.snapshot.map(|s| *s)).unwrap_or_else(|| Snapshot {
            machine: crate::sys::machine_name(&cfg),
            now: model::now(),
            ..Default::default()
        });
        let version = model::now().max(0.0) as u64;
        let s = Arc::new(Server::from_snapshot(initial, false, version, WirePalette::active()));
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

fn follow_daemon(server: Arc<Server>) {
    loop {
        if let Ok(events) = protocol::subscribe(SubKind::Snapshot) {
            for ev in events {
                match ev {
                    Ok(Event::Snapshot(snap)) => server.ingest(*snap),
                    Ok(_) => {}
                    Err(_) => break,
                }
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
}

impl Body {
    fn as_str(&self) -> &str {
        match self {
            Body::Owned(s) => s,
            Body::Shared(s) => s,
        }
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

struct Until<'a, R: Read> {
    inner: &'a mut R,
    at: Instant,
}

impl<R: Read> Read for Until<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if Instant::now() > self.at {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.inner.read(buf)
    }
}

fn head_line(r: &mut impl BufRead, line: &mut String) -> Result<usize> {
    line.clear();
    let n = r.read_line(line)?;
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
}

fn read_request(r: &mut impl Read) -> Result<HttpReq> {
    let mut r = BufReader::new(Until { inner: r, at: Instant::now() + ARRIVE });
    let mut head = r.by_ref().take(MAX_HEAD);
    let mut line = String::new();
    head_line(&mut head, &mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut auth = None;
    for _ in 0..100 {
        if head_line(&mut head, &mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            }
        }
    }
    Ok(HttpReq { method, path, query, auth })
}

fn respond(w: &mut impl Write, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    write!(
        w,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    w.flush()
}

fn err_json(status: u16, msg: &str) -> (u16, Body) {
    (status, Body::Owned(json!({ "error": msg }).to_string()))
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| v)
}

fn query_u64(query: &str, key: &str) -> Option<u64> {
    query_param(query, key).and_then(|v| v.parse().ok())
}

fn route(server: &Server, req: &HttpReq, wait: Duration) -> (u16, Body) {
    let bearer = req.auth.as_deref().and_then(|a| a.strip_prefix("Bearer ")).unwrap_or("");
    if !server.expected_token().is_some_and(|t| same_bytes(bearer.trim(), &t)) {
        return err_json(401, "This phone is not paired. Run `yard pair` on the host.");
    }
    if req.method != "GET" {
        return err_json(405, "This viewer server is read-only (GET only).");
    }
    let path = req.path.trim_end_matches('/');
    match path {
        "/v1/hello" => (200, Body::Owned(server.hello())),
        "/v1/screen" => (200, Body::Shared(server.screen_after(query_u64(&req.query, "after"), wait))),
        "/v1/glance" => (200, Body::Shared(server.glance())),
        "/v1/history" => history_route(server, &req.query),
        "/v1/inspection" => inspection_route(server),
        p if p.starts_with("/v1/log/") => log_route(server, &p["/v1/log/".len()..], &req.query),
        _ => err_json(404, "Nothing lives there."),
    }
}

fn history_route(server: &Server, query: &str) -> (u16, Body) {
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
        return (200, Body::Owned(serde_json::to_string(&h).unwrap_or_else(|_| "{}".into())));
    }
    let limit = if task.is_none() && limit.is_none() { Some(DEFAULT_HISTORY_LIMIT) } else { limit };
    match protocol::request(&Request::History { id: task, limit }) {
        Ok(r) if r.ok => match r.history {
            Some(h) => (200, Body::Owned(serde_json::to_string(&h).unwrap_or_else(|_| "{}".into()))),
            None => err_json(503, "The daemon returned no history."),
        },
        Ok(r) => err_json(503, r.error.as_deref().unwrap_or("History request failed.")),
        Err(e) => err_json(503, &format!("Could not reach daemon: {e}")),
    }
}

fn log_route(server: &Server, raw_id: &str, query: &str) -> (u16, Body) {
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
        return (200, Body::Owned(serde_json::to_string(&reply).unwrap_or_else(|_| "{}".into())));
    }
    let (phase, err_text) = server.task_meta(&id);
    match protocol::request(&Request::Log { id: id.clone(), run, from }) {
        Ok(r) if r.ok => {
            let chunk = r.log.unwrap_or_default();
            let reply = wire::build_log_reply(&id, run, chunk, phase, err_text.as_deref());
            (200, Body::Owned(serde_json::to_string(&reply).unwrap_or_else(|_| "{}".into())))
        }
        Ok(r) => {
            let msg = r.error.unwrap_or_else(|| "Log unavailable.".into());
            // Ephemeral `exec.*` jobs leave `Snapshot.tasks` as soon as they finish; fall back to their latest History copy.
            if run.is_none() && msg.contains("no task named") {
                if let Some(rec) = latest_history_record(&id) {
                    if let Ok(hr) = protocol::request(&Request::Log { id: id.clone(), run: Some(rec.run), from }) {
                        if hr.ok {
                            let chunk = hr.log.unwrap_or_default();
                            let hphase = phase_of_outcome(rec.outcome);
                            let herr = rec.error.map(|e| e.text).or(rec.message);
                            let reply = wire::build_log_reply(&id, Some(rec.run), chunk, hphase, herr.as_deref());
                            return (200, Body::Owned(serde_json::to_string(&reply).unwrap_or_else(|_| "{}".into())));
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

fn latest_history_record(id: &str) -> Option<yard_core::history::RunRecord> {
    let r = protocol::request(&Request::History { id: Some(id.to_string()), limit: Some(1) }).ok()?;
    if !r.ok {
        return None;
    }
    r.history?.records.into_iter().max_by(|a, b| a.ended.total_cmp(&b.ended))
}

fn inspection_route(server: &Server) -> (u16, Body) {
    if server.demo {
        return (200, Body::Owned(json!({ "configured": false }).to_string()));
    }
    match protocol::request(&Request::Inspection) {
        Ok(r) if r.ok => match r.inspection {
            Some(ins) => (200, Body::Owned(serde_json::to_string(&ins).unwrap_or_else(|_| "{}".into()))),
            None => (200, Body::Owned(json!({ "configured": false }).to_string())),
        },
        Ok(r) => {
            let msg = r.error.unwrap_or_default();
            if msg.contains("Inspection is off") {
                (200, Body::Owned(json!({ "configured": false }).to_string()))
            } else {
                err_json(503, &msg)
            }
        }
        Err(e) => err_json(503, &format!("Could not reach daemon: {e}")),
    }
}

fn handle(server: &Server, tcp: TcpStream, tls: Option<Arc<rustls::ServerConfig>>) {
    let peer = tcp.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(15)));
    let mut stream: Box<dyn Stream> = match tls {
        Some(cfg) => match rustls::ServerConnection::new(cfg) {
            Ok(conn) => Box::new(rustls::StreamOwned::new(conn, tcp)),
            Err(_) => return,
        },
        None => Box::new(tcp),
    };
    let req = match read_request(&mut stream) {
        Ok(r) if !r.method.is_empty() => r,
        _ => return,
    };
    let (status, body) = route(server, &req, LONG_POLL);
    let _ = respond(&mut stream, status, body.as_str());
    eprintln!("{peer} {} {} {status}", shown(&req.method), shown(&req.path));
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
        HttpReq { method: method.into(), path: path.into(), query: query.into(), auth: token.map(|t| format!("Bearer {t}")) }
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

        let (st, body) = route(&s, &req("GET", "/v1/hello", "", Some(&tok)), Duration::ZERO);
        assert_eq!(st, 200);
        let hello: serde_json::Value = serde_json::from_str(body.as_str()).unwrap();
        assert_eq!((hello["wire"].as_u64(), hello["version"].as_u64(), hello["machine"].as_str()), (Some(1), Some(7), Some("desk")));

        let (st, body) = route(&s, &req("GET", "/v1/screen", "after=7", Some(&tok)), Duration::from_millis(5));
        assert_eq!(st, 200);
        let screen: wire::Screen = serde_json::from_str(body.as_str()).unwrap();
        assert_eq!(screen.version, 7);
        assert_eq!(screen.depots.len(), 3);

        let (st, body) = route(&s, &req("GET", "/v1/glance", "", Some(&tok)), Duration::ZERO);
        assert_eq!(st, 200);
        let glance: wire::Glance = serde_json::from_str(body.as_str()).unwrap();
        assert_eq!(glance.active_count, 2);

        let (st, body) = route(&s, &req("GET", "/v1/history", "task=atlas-deploy", Some(&tok)), Duration::ZERO);
        assert_eq!(st, 200);
        let hist: protocol::HistoryData = serde_json::from_str(body.as_str()).unwrap();
        assert!(hist.records.iter().all(|r| r.task == "atlas-deploy"));

        let (st, body) = route(&s, &req("GET", "/v1/log/atlas-deploy", "", Some(&tok)), Duration::ZERO);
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
    fn structural_key_ignores_live_memory_and_cpu() {
        let mut a = wire::demo::snapshot();
        let mut b = a.clone();
        b.now += 5.0;
        b.mainline.mem_available -= 1024;
        b.tasks[0].mem = Some(999);
        b.tasks[0].cpu = Some(3.5);
        assert_eq!(structural_key(&a), structural_key(&b));
        a.tasks[0].phase = Phase::Failed;
        assert_ne!(structural_key(&a), structural_key(&b));
    }
}
