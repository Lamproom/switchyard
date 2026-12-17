//! Probes on this machine: each checked on its own clock, off the event loop,
//! with only changes recorded and told to `hooks.on_probe`. See "Probes" in
//! docs/design.md.

use super::*;
use std::io::Read;
use yard_core::model::ProbeView;
use yard_core::probe::{Change, Check, ProbeDef, Status};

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
}

fn state_file() -> PathBuf {
    paths::state_dir().join("probes.json")
}

/// Every change, one JSON line each.
pub fn changes_file() -> PathBuf {
    paths::state_dir().join("probes.jsonl")
}

impl Daemon {
    pub(super) fn load_probes(&mut self) {
        self.prstate = load_json(&state_file()).unwrap_or_default();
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
        if self.prstate.len() != before {
            save_json(&state_file(), &self.prstate);
        }
        self.probes = defs;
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
            let (def, tx, shell, env) = (def.clone(), self.tx.clone(), self.shell.clone(), self.base_env.clone());
            std::thread::spawn(move || {
                let r = run_check(&def, &shell, &env);
                let _ = tx.send(Msg::ProbeChecked(def.id.clone(), r));
                let _ = tx.send(Msg::Wake);
            });
        }
    }

    /// What one check found: `Ok` with how long it took in milliseconds, or
    /// why it failed.
    pub(super) fn probe_checked(&mut self, id: &str, r: Result<f64, String>) {
        let Some(def) = self.probes.iter().find(|p| p.id == id).cloned() else { return };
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
                            reason: why,
                            down_secs: None,
                        });
                    }
                }
            }
        }
        let moved = st.status != was;
        if moved || change.is_some() {
            save_json(&state_file(), &self.prstate);
        }
        if let Some(c) = change {
            eprintln!("switchyard: probe {id} {}{}", if c.status == Status::Down { "down: " } else { "up" }, c.reason);
            append_change(&c);
            self.probe_hook(&def, &c);
        }
        self.dirty = true;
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

fn http(url: &str, keyword: Option<&str>, cert_days: Option<u32>, limit: Duration, env: &BTreeMap<String, String>) -> Result<(), String> {
    let mut c = Command::new("curl");
    let sink = if keyword.is_some() {
        "-"
    } else if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    };
    c.args(["-sS", "-v", "--max-time", &format!("{:.0}", limit.as_secs_f64().max(1.0)), "-o", sink, "-w", "\n%{http_code}", url]);
    c.envs(env);
    let (code, out, err) = limited(c, limit + Duration::from_secs(2))?;
    if code != Some(0) {
        let said = err.lines().rev().find(|l| l.starts_with("curl:")).map(|l| l.trim_start_matches("curl: ").to_string());
        return Err(said.unwrap_or_else(|| "curl failed".into()));
    }
    let status: u32 = out.lines().last().and_then(|l| l.trim().parse().ok()).unwrap_or(0);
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
    let read = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(r) = r {
                let mut buf = vec![];
                let _ = r.take(1 << 20).read_to_end(&mut buf);
                s = String::from_utf8_lossy(&buf).to_string();
            }
            s
        })
    };
    let out = read(child.stdout.take().map(|o| Box::new(o) as Box<dyn Read + Send>));
    let err = read(child.stderr.take().map(|e| Box::new(e) as Box<dyn Read + Send>));
    let start = Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code(),
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                let _ = (out.join(), err.join());
                return Err(format!("no answer in {}", manifest::span_text(limit.as_secs_f64())));
            }
        }
    };
    Ok((code, out.join().unwrap_or_default(), err.join().unwrap_or_default()))
}
