//! Probes on this machine: each checked on its own clock, off the event loop,
//! with only changes recorded and told to `hooks.on_probe`. See "Probes" in
//! docs/design.md.

use super::*;
use std::io::Read;
use yard_core::model::ProbeView;
use yard_core::probe::{Change, Check, ProbeDef, Status};
use yard_core::summary::{hour_start, HourBucket, CHANGES, CHANGE_SECS, HOURS};

/// Where a probe stands, kept in `probes.json` so that a daemon that
/// restarts neither says again that a probe is down nor forgets it was.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeState {
    pub status: Status,
    pub since: f64,
    pub reason: String,
    pub fails: u32,
    /// When the failures in a row began: what "down since" means.
    pub failing_since: Option<f64>,
    pub checked: Option<f64>,
    pub ms: Option<f64>,
    #[serde(skip)]
    busy: bool,
    #[serde(skip)]
    next: f64,
    #[serde(skip)]
    last_emit: f64,
}

fn state_file() -> PathBuf {
    paths::state_dir().join("probes.json")
}

/// Every change, one JSON line each.
pub fn changes_file() -> PathBuf {
    paths::state_dir().join("probes.jsonl")
}

/// Each probe's last day of checks, hour by hour.
fn hours_file() -> PathBuf {
    paths::state_dir().join("probe-hours.json")
}

impl Daemon {
    pub(super) fn load_probes(&mut self) {
        self.prstate = load_json(&state_file()).unwrap_or_default();
        let t = now();
        self.phours = load_json(&hours_file()).unwrap_or_default();
        self.trim_hours(t);
        self.phours_saved = hour_start(t);
        // The newest changes, as many as the summary shows, read backwards.
        let mut recent: Vec<Change> = Vec::new();
        let mut seen = 0usize;
        crate::runlog::for_each_line_rev(&changes_file(), |l| {
            if seen >= CHANGES * 4 || recent.len() >= CHANGES {
                return false;
            }
            seen += 1;
            if let Ok(c) = serde_json::from_str::<Change>(l) {
                if c.at < t - CHANGE_SECS {
                    return false;
                }
                recent.push(c);
            }
            true
        });
        recent.reverse();
        self.pchanges = recent;
    }

    /// Drops the hours older than a day, and those of probes that are gone.
    fn trim_hours(&mut self, t: f64) {
        let oldest = hour_start(t) - (HOURS - 1) as f64 * 3600.0;
        for b in self.phours.values_mut() {
            b.retain(|h| h.at >= oldest);
        }
        self.phours.retain(|_, b| !b.is_empty());
    }

    /// Writes the hours down, so a restart keeps them.
    pub(super) fn save_probe_hours(&mut self) {
        self.trim_hours(now());
        save_json(&hours_file(), &self.phours);
    }

    /// Counts a check in its probe's clock hour. Once an hour, when a new one
    /// begins, the hours are written down.
    fn count_check(&mut self, id: &str, t: f64, status: Status, ms: Option<f64>) {
        let hour = hour_start(t);
        let buckets = self.phours.entry(id.to_string()).or_default();
        if buckets.last().is_none_or(|b| b.at < hour) {
            if let Some(b) = buckets.last_mut() {
                b.close();
            }
            buckets.push(HourBucket { at: hour, ..Default::default() });
        }
        if let Some(b) = buckets.last_mut() {
            b.add(status, ms);
        }
        if hour > self.phours_saved {
            self.phours_saved = hour;
            self.save_probe_hours();
        }
    }

    /// Takes the probes as the files now say. One whose check changed starts
    /// over; one that is gone is forgotten.
    pub(super) fn reload_probes(&mut self, defs: Vec<ProbeDef>) {
        for d in &defs {
            if self.probes.iter().find(|o| o.id == d.id).is_some_and(|o| o.check != d.check) {
                self.prstate.remove(&d.id);
            }
        }
        let before = self.prstate.len();
        self.prstate.retain(|k, _| defs.iter().any(|d| &d.id == k));
        self.phours.retain(|k, _| defs.iter().any(|d| &d.id == k));
        if self.prstate.len() != before {
            save_json(&state_file(), &self.prstate);
        }
        self.probes = defs;
    }

    pub(super) fn probe_next(&self, id: &str) -> Option<f64> {
        let st = self.prstate.get(id);
        if st.is_some_and(|s| s.busy) {
            return None;
        }
        Some(st.map_or(0.0, |s| s.next))
    }

    /// Starts every check whose time has come.
    pub(super) fn tick_probes(&mut self, t: f64) {
        for def in &self.probes {
            let st = self.prstate.entry(def.id.clone()).or_default();
            if st.busy || t < st.next {
                continue;
            }
            st.busy = true;
            st.next = t + def.every;
            let needs_env = !matches!(def.check, Check::Tcp { .. });
            let needs_shell = matches!(def.check, Check::Cmd { .. });
            let (def, tx) = (def.clone(), self.tx.clone());
            let shell = if needs_shell { self.shell.clone() } else { vec![] };
            let env = if needs_env { self.base_env.clone() } else { BTreeMap::new() };
            std::thread::spawn(move || {
                let r = run_check(&def, &shell, &env);
                let _ = tx.send(Msg::ProbeChecked(def.id, def.check, r));
                let _ = tx.send(Msg::Wake);
            });
        }
    }

    /// What one check found: `Ok` with how long it took in milliseconds, or
    /// why it failed.
    pub(super) fn probe_checked(&mut self, id: &str, check: &Check, r: Result<f64, String>) {
        // The answer to a check that was edited meanwhile says nothing of the
        // new one, which is on its way already.
        let Some(def) = self.probes.iter().find(|p| p.id == id && p.check == *check).cloned() else { return };
        let t = now();
        let since = self.prstate.get(id).and_then(|s| s.failing_since).unwrap_or(t);
        let upstream = def.after.as_deref().map_or(Upstream::Clear, |a| self.upstream(a, since));
        if upstream == Upstream::Unsure && r.is_err() {
            // Look at what it depends on now rather than at its next turn.
            if let Some(a) = def.after.as_deref().and_then(|a| self.prstate.get_mut(a)) {
                a.next = a.next.min(t);
            }
        }
        let st = self.prstate.entry(id.to_string()).or_default();
        st.busy = false;
        st.checked = Some(t);
        let was = st.status;
        let was_fails = st.fails;
        let was_reason = st.reason.clone();
        let mut change = None;
        match r {
            Ok(ms) => {
                st.ms = Some(ms);
                st.fails = 0;
                st.failing_since = None;
                if st.status == Status::Down {
                    change = Some(Change {
                        at: t,
                        probe: def.id.clone(),
                        label: def.label.clone(),
                        status: Status::Up,
                        from: Some(was),
                        reason: std::mem::take(&mut st.reason),
                        down_secs: Some(t - st.since),
                    });
                }
                if st.status != Status::Up {
                    st.status = Status::Up;
                    st.since = t;
                }
                st.reason.clear();
            }
            Err(why) => {
                st.ms = None;
                st.fails += 1;
                let first = *st.failing_since.get_or_insert(t);
                st.reason = why.clone();
                if st.fails >= def.fails && st.status != Status::Down {
                    if upstream == Upstream::Behind {
                        if st.status != Status::Held {
                            st.status = Status::Held;
                            st.since = first;
                        }
                    } else if upstream == Upstream::Unsure {
                        // Its fate waits on the check that was just asked for.
                    } else {
                        st.status = Status::Down;
                        st.since = first;
                        change = Some(Change {
                            at: t,
                            probe: def.id.clone(),
                            label: def.label.clone(),
                            status: Status::Down,
                            from: Some(was),
                            reason: why,
                            down_secs: None,
                        });
                    }
                }
            }
        }
        let moved = st.status != was;
        let state_changed = moved || st.fails != was_fails || st.reason != was_reason;
        let should_emit = state_changed || self.board_visible || t - st.last_emit >= 60.0;
        if should_emit {
            st.last_emit = t;
        }
        let (status, ms) = (st.status, st.ms);
        if moved || change.is_some() {
            save_json(&state_file(), &self.prstate);
        }
        self.count_check(id, t, status, ms);
        if let Some(c) = change {
            eprintln!("switchyard: probe {id} {}{}", if c.status == Status::Down { "down: " } else { "up" }, c.reason);
            append_change(&c);
            self.probe_hook(&def, &c);
            self.pchanges.push(c);
            let over = self.pchanges.len().saturating_sub(CHANGES);
            self.pchanges.drain(..over);
        }
        if should_emit {
            self.dirty = true;
        }
    }

    /// Whether failures since `since` are the news of `after`, the probe
    /// depended on: behind it while it is down, held or failing at all (the
    /// checks of a proxy and the apps behind it finish in any order, so an app
    /// can reach its count while the proxy is one failure short of down);
    /// unsure while it has not been checked since then.
    fn upstream(&self, after: &str, since: f64) -> Upstream {
        let Some(a) = self.prstate.get(after) else { return Upstream::Clear };
        if matches!(a.status, Status::Down | Status::Held) || a.fails > 0 {
            Upstream::Behind
        } else if a.checked.is_none_or(|c| c < since) {
            Upstream::Unsure
        } else {
            Upstream::Clear
        }
    }

    /// Runs `hooks.on_probe` for a change, as `run_hook` does for a run.
    fn probe_hook(&self, def: &ProbeDef, c: &Change) {
        let Some(cmd) = self.cfg.hooks.on_probe.clone().filter(|c| !c.trim().is_empty()) else { return };
        let status = if c.status == Status::Down { "down" } else { "up" };
        let since = self.prstate.get(&def.id).map(|s| s.since).unwrap_or(c.at);
        let mut env = self.base_env.clone();
        for (k, v) in [
            ("YARD_PROBE", def.id.clone()),
            ("YARD_LABEL", def.label.clone()),
            ("YARD_STATUS", status.to_string()),
            ("YARD_REASON", c.reason.clone()),
            ("YARD_KIND", def.check.kind().to_string()),
            ("YARD_TARGET", def.check.target().to_string()),
            ("YARD_SINCE", format!("{:.0}", if c.status == Status::Down { since } else { c.at - c.down_secs.unwrap_or(0.0) })),
            ("YARD_DOWN_SECS", c.down_secs.map(|d| format!("{d:.0}")).unwrap_or_default()),
            ("YARD_TAGS", def.tags.join(" ")),
        ] {
            env.insert(k.to_string(), v);
        }
        let hook = Hook {
            name: "on_probe",
            shell: self.shell.clone(),
            cmd,
            env,
            dir: paths::home(),
            log: paths::state_dir().join("hooks.log"),
            head: format!("===== {} · probe {} {status} =====\n", local_time(now()), def.id),
            limit: Duration::from_secs(60),
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let problem = run_hook_command(&hook);
            let _ = tx.send(Msg::Hook("on_probe", problem));
            let _ = tx.send(Msg::Wake);
        });
    }

    pub(super) fn probe_views(&self) -> Vec<ProbeView> {
        let mut out: Vec<ProbeView> = self
            .probes
            .iter()
            .map(|d| {
                let st = self.prstate.get(&d.id).cloned().unwrap_or_default();
                ProbeView {
                    id: d.id.clone(),
                    label: d.label.clone(),
                    kind: d.check.kind().into(),
                    target: d.check.target().into(),
                    status: st.status,
                    since: st.since,
                    reason: st.reason,
                    fails: st.fails,
                    fails_down: d.fails,
                    checked: st.checked,
                    ms: st.ms,
                    next: st.next,
                    every: d.every,
                    after: d.after.clone(),
                    tags: d.tags.clone(),
                }
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }
}

/// What a failing probe's `after` says about its failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Upstream {
    /// Up, and checked since these failures began: they are this probe's.
    Clear,
    /// Down, held or failing: they are that one's news.
    Behind,
    /// Not checked since they began: wait for its check.
    Unsure,
}

fn append_change(c: &Change) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(paths::state_dir());
    let line = serde_json::to_string(c).unwrap_or_default();
    let written = std::fs::OpenOptions::new().create(true).append(true).open(changes_file()).and_then(|mut f| writeln!(f, "{line}"));
    if let Err(e) = written {
        eprintln!("switchyard: could not record a probe change: {e}");
    }
}

/// Runs one check; `Ok` with the milliseconds it took.
pub fn run_check(def: &ProbeDef, shell: &[String], env: &BTreeMap<String, String>) -> Result<f64, String> {
    let start = Instant::now();
    let limit = Duration::from_secs_f64(def.timeout);
    match &def.check {
        Check::Tcp { addr } => tcp(addr, limit),
        Check::Ping { host } => ping(host, limit, env),
        Check::Http { url, keyword, cert_days } => http(url, keyword.as_deref(), *cert_days, limit, env),
        Check::Cmd { cmd } => {
            let mut c = crate::spec::shell_command(shell, cmd);
            c.envs(env).current_dir(paths::home());
            let (code, out, err) = limited(c, limit)?;
            if code == Some(0) {
                Ok(())
            } else {
                let said = last_line(&out).or_else(|| last_line(&err));
                Err(said.unwrap_or_else(|| code.map(|c| format!("exit {c}")).unwrap_or_else(|| "killed".into())))
            }
        }
    }
    .map(|()| start.elapsed().as_secs_f64() * 1000.0)
}

fn last_line(text: &str) -> Option<String> {
    text.lines().rev().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(200).collect())
}

fn tcp(addr: &str, limit: Duration) -> Result<(), String> {
    use std::net::ToSocketAddrs;
    let to = addr.to_socket_addrs().map_err(|e| format!("{addr}: {e}"))?.next().ok_or_else(|| format!("{addr}: no address"))?;
    std::net::TcpStream::connect_timeout(&to, limit).map(|_| ()).map_err(|e| format!("{addr}: {e}"))
}

fn ping(host: &str, limit: Duration, env: &BTreeMap<String, String>) -> Result<(), String> {
    let secs = limit.as_secs().max(1).to_string();
    let mut c = Command::new("ping");
    if cfg!(windows) {
        c.args(["-n", "1", "-w", &limit.as_millis().max(1000).to_string(), host]);
    } else if cfg!(target_os = "macos") {
        c.args(["-c", "1", "-t", &secs, host]);
    } else {
        c.args(["-c", "1", "-W", &secs, host]);
    }
    c.envs(env);
    match limited(c, limit + Duration::from_secs(2))? {
        (Some(0), _, _) => Ok(()),
        (_, _, err) => Err(last_line(&err).filter(|l| !l.is_empty()).unwrap_or_else(|| format!("no reply from {host}"))),
    }
}

/// What the line with the status starts with, among all `curl -v` says.
const STATUS: &str = "yard-status ";

fn http(url: &str, keyword: Option<&str>, cert_days: Option<u32>, limit: Duration, env: &BTreeMap<String, String>) -> Result<(), String> {
    let mut c = Command::new("curl");
    let sink = if keyword.is_some() {
        "-"
    } else if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    };
    let max_time = format!("{:.0}", limit.as_secs_f64().max(1.0));
    c.arg("-sS");
    if cert_days.is_some() {
        c.arg("-v");
    }
    // The status goes beside the page, not after it: a long page is cut.
    c.args(["--max-time", &max_time, "-o", sink, "-w", &format!("%{{stderr}}\n{STATUS}%{{http_code}}\n"), url]);
    c.envs(env);
    let (code, out, err) = limited(c, limit + Duration::from_secs(2))?;
    if code != Some(0) {
        let said = err.lines().rev().find(|l| l.starts_with("curl:")).map(|l| l.trim_start_matches("curl: ").to_string());
        return Err(said.unwrap_or_else(|| "curl failed".into()));
    }
    // A curl before 7.63 knows no `%{stderr}` and says it after the page.
    let said = |text: &str| text.lines().rev().find_map(|l| l.strip_prefix(STATUS)?.trim().parse::<u32>().ok());
    let status = said(&err).or_else(|| said(&out)).unwrap_or(0);
    if !(200..400).contains(&status) {
        return Err(format!("HTTP {status}"));
    }
    if let Some(k) = keyword {
        if !out.contains(k) {
            return Err(format!("no \"{k}\" in the page"));
        }
    }
    if let Some(days) = cert_days {
        let Some(end) = yard_core::probe::cert_expiry(&err) else {
            return Err("could not read the certificate's end".into());
        };
        let left = (end - now()) / 86400.0;
        if left < days as f64 {
            return Err(format!("the certificate ends in {} days", left.floor().max(0.0)));
        }
    }
    Ok(())
}

/// Runs `c` for at most `limit`: its exit code (none when it was killed),
/// stdout and stderr.
fn limited(mut c: Command, limit: Duration) -> Result<(Option<i32>, String, String), String> {
    let name = c.get_program().to_string_lossy().to_string();
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = c.spawn().map_err(|e| format!("could not run {name}: {e}"))?;
    let out = Heard::of(child.stdout.take());
    let err = Heard::of(child.stderr.take());
    // Everything it started, for something that would outlive its answer.
    #[cfg(unix)]
    let group = child.id() as i32;
    let end_group = || {
        #[cfg(unix)]
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    };
    let start = Instant::now();
    let mut backoff = Duration::from_millis(1);
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code(),
            Ok(None) if start.elapsed() < limit => {
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(50));
            }
            _ => {
                end_group();
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer in {}", manifest::span_text(limit.as_secs_f64())));
            }
        }
    };
    // Something it left in the background may hold its output open for good:
    // the answer is what came by then, and the check goes on.
    let until = Instant::now() + LEFTOVER;
    if !(out.ended(until) && err.ended(until)) {
        end_group();
        let until = Instant::now() + LEFTOVER;
        let _ = out.ended(until) && err.ended(until);
    }
    Ok((code, out.text(), err.text()))
}

/// How long a check's output may stay open after its command ended.
const LEFTOVER: Duration = Duration::from_millis(500);

/// What a check says on one of its pipes, read as it comes so that it can be
/// used without waiting for the end.
struct Heard {
    said: Arc<Mutex<Vec<u8>>>,
    end: Receiver<()>,
}

impl Heard {
    fn of(from: Option<impl Read + Send + 'static>) -> Heard {
        let said = Arc::new(Mutex::new(vec![]));
        let (tx, end) = channel();
        let to = said.clone();
        if let Some(mut from) = from {
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    let Ok(mut s) = to.lock() else { break };
                    // Past 8 MB it is read and dropped, so that the command
                    // never blocks on a full pipe.
                    let room = (8usize << 20).saturating_sub(s.len());
                    s.extend_from_slice(&buf[..n.min(room)]);
                }
                let _ = tx.send(());
            });
        }
        Heard { said, end }
    }

    /// Whether the pipe closed by then.
    fn ended(&self, until: Instant) -> bool {
        !matches!(self.end.recv_timeout(until.saturating_duration_since(Instant::now())), Err(std::sync::mpsc::RecvTimeoutError::Timeout))
    }

    fn text(&self) -> String {
        self.said.lock().map(|s| String::from_utf8_lossy(&s).to_string()).unwrap_or_default()
    }
}
