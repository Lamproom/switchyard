//! The read-only summary over HTTP, for a house dashboard: the summary and
//! the end of a task's log, answered only to the networks `[summary].allow`
//! names. See "Summary" in docs/design.md.

use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, RwLock};
use yard_core::summary::{allowed, Details, MachineSummary, Net, RunBrief, Summary, RUNS};

/// Requests answered at once; more are turned away rather than queued.
const AT_ONCE: usize = 8;

/// The summary's listener, once it is up, and what reloads may change.
#[derive(Default)]
pub struct Served {
    listen: String,
    shared: Arc<RwLock<Shared>>,
}

#[derive(Default, Clone)]
struct Shared {
    allow: Vec<Net>,
    name: String,
}

impl Daemon {
    /// Takes `[summary]` as the config now says. The networks and the name
    /// change at once; the address only with a restart, since a listener
    /// cannot be moved.
    pub(super) fn reload_summary(&mut self) {
        let file = paths::tilde(&paths::config_file());
        let Some(cfg) = self.cfg.summary.clone().filter(|c| !c.listen.trim().is_empty()) else {
            if !self.served.listen.is_empty() {
                self.problems.push(Problem {
                    file,
                    message: format!("[summary] is gone, but {} still serves it until the daemon restarts", self.served.listen),
                });
            }
            return;
        };
        let mut allow = vec![];
        for a in &cfg.allow {
            match Net::parse(a) {
                Some(n) => allow.push(n),
                None => self.problems.push(Problem {
                    file: file.clone(),
                    message: format!("summary.allow \"{a}\" is not an address or a network like \"192.168.1.0/24\""),
                }),
            }
        }
        if let Ok(mut s) = self.served.shared.write() {
            *s = Shared { allow, name: crate::sys::machine_name(&self.cfg) };
        }
        if self.served.listen.is_empty() {
            match TcpListener::bind(cfg.listen.trim()) {
                Ok(l) => {
                    eprintln!("switchyard: summary on http://{}/summary", cfg.listen.trim());
                    self.served.listen = cfg.listen.trim().to_string();
                    let shared = self.served.shared.clone();
                    std::thread::spawn(move || serve(l, shared));
                }
                // Tried again at the next reload.
                Err(e) => self.problems.push(Problem { file, message: format!("summary: could not listen on {}: {e}", cfg.listen.trim()) }),
            }
        } else if self.served.listen != cfg.listen.trim() {
            self.problems.push(Problem {
                file,
                message: format!("summary.listen changed: it moves from {} once the daemon restarts", self.served.listen),
            });
        }
    }
}

fn serve(l: TcpListener, shared: Arc<RwLock<Shared>>) {
    static BUSY: AtomicUsize = AtomicUsize::new(0);
    for s in l.incoming() {
        let Ok(s) = s else { continue };
        if BUSY.fetch_add(1, Ordering::SeqCst) >= AT_ONCE {
            BUSY.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let shared = shared.read().map(|s| s.clone()).unwrap_or_default();
        std::thread::spawn(move || {
            answer(s, &shared);
            BUSY.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

fn answer(mut s: TcpStream, shared: &Shared) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    let reply = |s: &mut TcpStream, status: &str, kind: &str, body: &str| {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = s.write_all(head.as_bytes()).and_then(|()| s.write_all(body.as_bytes()));
    };
    const TEXT: &str = "text/plain; charset=utf-8";
    let Ok(peer) = s.peer_addr() else { return };
    if !allowed(peer.ip(), &shared.allow) {
        reply(&mut s, "403 Forbidden", TEXT, "not from here\n");
        return;
    }
    // The request line is all that matters; the headers are read and dropped.
    let mut buf = vec![];
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut first = text.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if method != "GET" {
        reply(&mut s, "405 Method Not Allowed", TEXT, "GET only\n");
        return;
    }
    if let Some(rest) = path.strip_prefix("/log/") {
        let (status, body) = log_lines(rest, query, &shared.name);
        reply(&mut s, status, TEXT, &body);
        return;
    }
    if path != "/" && path != "/summary" {
        reply(&mut s, "404 Not Found", TEXT, "the summary is at /summary, a task's log at /log/<machine>/<task>\n");
        return;
    }
    // Asked of this daemon like any client asks, so the event loop is never
    // held by a slow reader.
    match request(&Request::Summary { here: false }).ok().and_then(|r| r.summary) {
        Some(sum) => reply(&mut s, "200 OK", "application/json", &summary_text(&sum)),
        None => reply(&mut s, "503 Service Unavailable", TEXT, "the daemon did not answer\n"),
    }
}

/// How many lines `/log` answers unless asked, and at most.
const LOG_LINES: (usize, usize) = (40, 200);

/// `/log/<machine>/<task>?n=40`: the end of the task's latest log, as lines
/// of plain text, read over the link for a peer's task.
fn log_lines(rest: &str, query: &str, here: &str) -> (&'static str, String) {
    let missing = ("404 Not Found", "no such machine or task\n".to_string());
    let Some((machine, id)) = rest.split_once('/') else { return missing };
    if machine.is_empty() || !yard_core::manifest::valid_id(machine) || !yard_core::manifest::valid_id(id) {
        return missing;
    }
    let n = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("n="))
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(LOG_LINES.0)
        .clamp(1, LOG_LINES.1);
    let id = if machine == here { id.to_string() } else { format!("{machine}.{id}") };
    let r = match request(&Request::Log { id, run: None, from: None }) {
        Ok(r) => r,
        Err(_) => return ("503 Service Unavailable", "the daemon did not answer\n".into()),
    };
    match (r.ok, r.log) {
        (true, Some(c)) => {
            let mut body = yard_core::logtail::last_lines(&c.text, n).join("\n");
            if !body.is_empty() {
                body.push('\n');
            }
            ("200 OK", body)
        }
        _ => {
            let e = r.error.unwrap_or_default();
            // An unknown task here or there; any other failure is the link's.
            if e.contains("no task named") || e.is_empty() {
                missing
            } else {
                ("503 Service Unavailable", format!("{e}\n"))
            }
        }
    }
}

/// The summary as served.
pub fn summary_text(sum: &Summary) -> String {
    serde_json::to_string(sum).unwrap_or_default() + "\n"
}

/// Each task's last runs, kept as History grows: read once from the start,
/// then only what was added. A file that was trimmed begins otherwise, and
/// is read again from the start.
#[derive(Default)]
pub struct RecentRuns {
    offset: u64,
    head: Vec<u8>,
    by_task: HashMap<String, VecDeque<RunBrief>>,
}

impl RecentRuns {
    pub fn refresh(&mut self, path: &Path) {
        let Ok(mut f) = std::fs::File::open(path) else {
            *self = RecentRuns::default();
            return;
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let mut head = vec![0u8; len.min(256) as usize];
        if !head.is_empty() && f.read_exact(&mut head).is_err() {
            return;
        }
        let reset = len < self.offset || !head.starts_with(&self.head);
        if reset {
            *self = RecentRuns::default();
        }
        self.head = head;
        if len == self.offset || f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut reader = BufReader::new(f);
        let mut line = Vec::new();
        loop {
            line.clear();
            let Ok(n) = reader.read_until(b'\n', &mut line) else { break };
            if n == 0 || !line.ends_with(b"\n") {
                // EOF, or a partial line still being written: read it next time.
                break;
            }
            self.offset += n as u64;
            let Ok(r) = serde_json::from_slice::<RunRecord>(&line) else { continue };
            let Some(b) = RunBrief::of(&r) else { continue };
            let runs = self.by_task.entry(r.task).or_default();
            runs.push_back(b);
            if runs.len() > RUNS {
                runs.pop_front();
            }
        }
        if reset {
            self.expire(now());
        }
    }

    /// Evicts expired `exec.*` keys (older than `KEEP_EXEC_SECS` or beyond the
    /// newest `KEEP_EXECS`) while keeping configured tasks.
    pub fn expire(&mut self, now: f64) {
        self.by_task.retain(|k, v| !k.starts_with("exec.") || v.back().is_some_and(|b| now - b.ended <= crate::history::KEEP_EXEC_SECS));
        let mut execs: Vec<(f64, String)> = self
            .by_task
            .iter()
            .filter(|(k, _)| k.starts_with("exec."))
            .map(|(k, v)| (v.back().map(|b| b.ended).unwrap_or(0.0), k.clone()))
            .collect();
        if execs.len() > crate::history::KEEP_EXECS {
            execs.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, k) in execs.into_iter().skip(crate::history::KEEP_EXECS) {
                self.by_task.remove(&k);
            }
        }
    }

    pub fn runs(&self) -> HashMap<String, Vec<RunBrief>> {
        self.by_task.iter().map(|(k, v)| (k.clone(), v.iter().cloned().collect())).collect()
    }
}

impl Daemon {
    /// Answers `summary`, off the event loop: this machine with its lists
    /// and, unless `here`, each peer with the lists it sends of itself.
    pub(super) fn answer_summary(&mut self, here: bool, mut stream: Stream) {
        let snap = self.snapshot();
        let name = self.machine.clone();
        let mut details = Details { hours: self.phours.clone(), changes: self.pchanges.clone(), ..Default::default() };
        let recent = self.recent.clone();
        let asks = if here { vec![] } else { self.summary_asks() };
        std::thread::spawn(move || {
            if let Ok(mut r) = recent.lock() {
                r.refresh(&crate::runlog::file());
                details.runs = r.runs();
            }
            let mut own = MachineSummary::of(&snap, &name);
            own.add_lists(&snap, &details);
            let mut machines = vec![own];
            machines.extend(peers::ask_summaries(asks));
            write_reply(&mut stream, Reply { summary: Some(Box::new(Summary { version: 1, machines })), ..Reply::ok() });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brief(ended: f64) -> RunBrief {
        RunBrief { started: ended - 1.0, ended, outcome: Outcome::Ok, code: 0, error: None }
    }

    #[test]
    fn recent_runs_evicts_expired_exec_keys_and_keeps_tasks() {
        let now = 100.0 * 86400.0;
        let mut r = RecentRuns::default();
        r.by_task.insert("deploy".into(), VecDeque::from([brief(1.0)]));
        r.by_task.insert("exec.old.test".into(), VecDeque::from([brief(now - crate::history::KEEP_EXEC_SECS - 1.0)]));
        for i in 0..(crate::history::KEEP_EXECS + 5) {
            r.by_task.insert(format!("exec.r.c{i}"), VecDeque::from([brief(now - 1000.0 + i as f64)]));
        }
        r.expire(now);
        assert!(r.by_task.contains_key("deploy"));
        assert!(!r.by_task.contains_key("exec.old.test"));
        assert!(!r.by_task.contains_key("exec.r.c4"));
        assert!(r.by_task.contains_key("exec.r.c5"));
        assert_eq!(r.by_task.len(), crate::history::KEEP_EXECS + 1);
    }

    #[test]
    fn recent_runs_refresh_streams_complete_lines_only() {
        let path = std::env::temp_dir().join(format!("yard-recent-stream-{}.jsonl", std::process::id()));
        let line1 = r#"{"run":1,"task":"build","label":"build","requested":10,"started":10,"ended":12,"outcome":"ok","build_secs":2}"#
            .to_string()
            + "\n";
        let partial = r#"{"run":2,"task":"build","label":"build","requested":20,"started":20,"ended":25,"outcome":"ok""#;
        std::fs::write(&path, format!("{line1}{partial}")).unwrap();
        let mut r = RecentRuns::default();
        r.refresh(&path);
        assert_eq!(r.by_task["build"].len(), 1);
        assert_eq!(r.offset, line1.len() as u64);
        let rest = r#","build_secs":5}"#.to_string() + "\n";
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(rest.as_bytes()).unwrap();
        drop(f);
        r.refresh(&path);
        assert_eq!(r.by_task["build"].len(), 2);
        let _ = std::fs::remove_file(&path);
    }
}
