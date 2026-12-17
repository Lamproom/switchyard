//! Links to other machines' daemons: one SSH session to `yard link` on each
//! peer, kept open, carrying its snapshots and the runs it finishes. The
//! runs are copied into `peers/<name>/runs.jsonl`, so its History can be read
//! here while it is away. See "Links" in docs/design.md.

use super::*;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Mutex};
use yard_core::config::PeerConfig;
use yard_core::summary::MachineSummary;

/// Waits before dialing a peer again: from the first to the longest.
const RETRY: (f64, f64) = (10.0, 300.0);

/// What a link thread tells the event loop.
pub enum PeerEvent {
    Snapshot(Box<Snapshot>),
    /// Records it copied, how many the copy now holds, and whether they are
    /// the first copy (all its History so far: hooks hear none of them).
    Runs(Vec<RunRecord>, usize, bool),
    Down(String),
}

/// One peer: its config, how its link stands, and what it last said.
pub struct Peer {
    pub cfg: PeerConfig,
    state: &'static str,
    since: f64,
    reason: String,
    summary: Option<MachineSummary>,
    runs: usize,
    /// Which dial this is; events from an older one are dropped.
    gen: u64,
    next_try: f64,
    wait: f64,
    child: Arc<Mutex<Option<Child>>>,
}

impl Peer {
    fn new(cfg: PeerConfig, t: f64) -> Peer {
        let runs = mirror_count(&cfg.name);
        Peer {
            cfg,
            state: "connecting",
            since: t,
            reason: String::new(),
            summary: None,
            runs,
            gen: 0,
            next_try: t,
            wait: RETRY.0,
            child: Arc::new(Mutex::new(None)),
        }
    }

    fn hang_up(&self) {
        if let Ok(mut c) = self.child.lock() {
            if let Some(mut ch) = c.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
    }
}

/// Where a peer's copied History is kept.
pub fn mirror_file(name: &str) -> PathBuf {
    paths::state_dir().join("peers").join(name).join("runs.jsonl")
}

fn mirror_count(name: &str) -> usize {
    std::fs::read_to_string(mirror_file(name)).map(|t| t.lines().count()).unwrap_or(0)
}

/// Where the copy leaves off: the last record's end, and the run ids that
/// ended then (asked for again, they are dropped).
fn mirror_cursor(name: &str) -> (f64, Vec<u64>) {
    let Ok(text) = std::fs::read_to_string(mirror_file(name)) else { return (0.0, vec![]) };
    let recs: Vec<RunRecord> = text.lines().rev().take(200).filter_map(|l| serde_json::from_str(l).ok()).collect();
    let last = recs.iter().map(|r| r.ended).fold(0.0, f64::max);
    (last, recs.iter().filter(|r| r.ended == last).map(|r| r.run).collect())
}

impl Daemon {
    /// Takes the peers as the config now says: a changed one is dialed
    /// again, a removed one hung up on.
    pub(super) fn reload_peers(&mut self) {
        let (usable, why) = self.cfg.usable_peers();
        let file = paths::tilde(&paths::config_file());
        self.problems.extend(why.into_iter().map(|message| Problem { file: file.clone(), message }));
        let t = now();
        let mut old = std::mem::take(&mut self.peers);
        for cfg in usable {
            match old.iter().position(|p| p.cfg == cfg) {
                Some(i) => self.peers.push(old.remove(i)),
                None => self.peers.push(Peer::new(cfg, t)),
            }
        }
        for p in old {
            p.hang_up();
        }
    }

    /// Dials each peer whose link is down and whose wait is over.
    pub(super) fn tick_peers(&mut self, t: f64) {
        for p in &mut self.peers {
            let live = p.child.lock().map(|c| c.is_some()).unwrap_or(false);
            if live || t < p.next_try {
                continue;
            }
            p.gen += 1;
            p.next_try = f64::MAX;
            let (cfg, gen, tx, child) = (p.cfg.clone(), p.gen, self.tx.clone(), p.child.clone());
            std::thread::spawn(move || {
                let why = link(&cfg, gen, &tx, &child);
                let _ = tx.send(Msg::Peer(cfg.name.clone(), gen, PeerEvent::Down(why)));
                let _ = tx.send(Msg::Wake);
            });
        }
    }

    pub(super) fn peer_event(&mut self, name: &str, gen: u64, ev: PeerEvent) {
        let t = now();
        let Some(p) = self.peers.iter_mut().find(|p| p.cfg.name == name && p.gen == gen) else { return };
        match ev {
            PeerEvent::Snapshot(snap) => {
                let mut s = MachineSummary::of(&snap, name);
                if p.state != "up" {
                    p.state = "up";
                    p.since = t;
                    p.reason.clear();
                    p.wait = RETRY.0;
                    self.dirty = true;
                }
                // Its clock moves every time; what it says need not.
                let same = p.summary.as_ref().is_some_and(|o| {
                    s.now = o.now;
                    *o == s
                });
                s.now = snap.now;
                p.summary = Some(s);
                self.dirty |= !same;
            }
            PeerEvent::Runs(recs, count, first) => {
                p.runs = count;
                self.dirty = true;
                if p.cfg.hooks && !first {
                    // A link that was down brings what happened meanwhile at
                    // once: each task's latest run is what its hooks need.
                    let mut latest: BTreeMap<String, RunRecord> = BTreeMap::new();
                    for r in recs {
                        latest.insert(r.task.clone(), r);
                    }
                    let name = name.to_string();
                    for mut r in latest.into_values() {
                        r.task = format!("{name}.{}", r.task);
                        // That log is on the peer.
                        r.log = None;
                        self.run_hook(&r, &[], &paths::home(), Some(&name));
                    }
                }
            }
            PeerEvent::Down(why) => {
                if let Ok(mut c) = p.child.lock() {
                    *c = None;
                }
                if p.state != "down" {
                    eprintln!("switchyard: peer {name} unreachable: {why}");
                    p.state = "down";
                    p.since = t;
                }
                p.reason = why;
                p.next_try = t + p.wait;
                p.wait = (p.wait * 2.0).min(RETRY.1);
                self.dirty = true;
            }
        }
    }

    pub(super) fn peer_views(&self) -> Vec<PeerView> {
        self.peers
            .iter()
            .map(|p| PeerView {
                name: p.cfg.name.clone(),
                host: p.cfg.host.clone(),
                state: p.state.into(),
                since: p.since,
                reason: p.reason.clone(),
                attended: p.cfg.attended.is_some(),
                summary: p.summary.clone(),
                runs: p.runs,
            })
            .collect()
    }

    /// Hangs up on every peer, as the daemon stops.
    pub(super) fn close_peers(&mut self) {
        for p in &self.peers {
            p.hang_up();
        }
    }
}

/// The command that opens a link: its `ssh`, the host, and `yard link`
/// (which a forced command replaces anyway).
pub fn link_command(ssh: &[String], host: &str, yard: &str, attended: bool) -> Command {
    let script = format!("{} link{}", shell_words(yard), if attended { " --attended" } else { "" });
    let mut c = crate::remote::ssh(ssh, host, &script);
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

/// A `yard` path as the far shell reads it: as written when it is plain.
fn shell_words(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c)) {
        s.to_string()
    } else {
        yard_core::manifest::shell_quote(s)
    }
}

/// Holds one link open until it drops; returns why it did.
fn link(cfg: &PeerConfig, gen: u64, tx: &Sender<Msg>, slot: &Arc<Mutex<Option<Child>>>) -> String {
    let mut child = match link_command(&cfg.ssh, &cfg.host, &cfg.yard, false).spawn() {
        Ok(c) => c,
        Err(e) => return format!("could not run {}: {e}", cfg.ssh.first().map(String::as_str).unwrap_or("ssh")),
    };
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        return "no pipes to ssh".into();
    };
    // ssh's own complaints, the last line kept as the reason.
    let said = Arc::new(Mutex::new(String::new()));
    {
        let said = said.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(stderr).lines().map_while(Result::ok) {
                let l = l.trim().to_string();
                if !l.is_empty() {
                    if let Ok(mut s) = said.lock() {
                        *s = l;
                    }
                }
            }
        });
    }
    if let Ok(mut s) = slot.lock() {
        *s = Some(child);
    }
    let (mut after, mut seen) = mirror_cursor(&cfg.name);
    let mut first = after == 0.0;
    let ask = |stdin: &mut ChildStdin, req: &Request| -> bool {
        let line = serde_json::to_string(req).unwrap_or_default();
        stdin.write_all(line.as_bytes()).and_then(|()| stdin.write_all(b"\n")).and_then(|()| stdin.flush()).is_ok()
    };
    let mut ok = ask(&mut stdin, &Request::Subscribe { kind: SubKind::Snapshot });
    ok = ok && ask(&mut stdin, &Request::Runs { after, limit: None });
    let mut rev = None;
    let mut refused = None;
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        if !ok {
            break;
        }
        if line.starts_with("{\"event\"") {
            if let Event::Snapshot(snap) = Event::decode(&line) {
                // A run finished there: copy it.
                if rev.is_some_and(|r| r != snap.history_rev) {
                    ok = ask(&mut stdin, &Request::Runs { after, limit: None });
                }
                rev = Some(snap.history_rev);
                let _ = tx.send(Msg::Peer(cfg.name.clone(), gen, PeerEvent::Snapshot(snap)));
                let _ = tx.send(Msg::Wake);
            }
            continue;
        }
        let Ok(reply) = serde_json::from_str::<Reply>(&line) else { continue };
        if let Some(runs) = reply.runs {
            let new: Vec<RunRecord> = runs.into_iter().filter(|r| !(r.ended == after && seen.contains(&r.run))).collect();
            if new.is_empty() {
                first = false;
                continue;
            }
            let count = append_mirror(&cfg.name, &new);
            let last = new.iter().map(|r| r.ended).fold(after, f64::max);
            if last > after {
                seen.clear();
            }
            after = last;
            seen.extend(new.iter().filter(|r| r.ended == after).map(|r| r.run));
            // A full answer may have more behind it, still part of the first
            // copy when this one was.
            let full = new.len() >= crate::runlog::RUNS_MAX / 2;
            if full {
                ok = ask(&mut stdin, &Request::Runs { after, limit: None });
            }
            let _ = tx.send(Msg::Peer(cfg.name.clone(), gen, PeerEvent::Runs(new, count, first)));
            first = first && full;
            let _ = tx.send(Msg::Wake);
        } else if let Some(e) = reply.error.filter(|_| !reply.ok) {
            refused = Some(e);
        }
    }
    drop(stdin);
    let code = slot.lock().ok().and_then(|mut s| s.take()).and_then(|mut c| {
        let _ = c.kill();
        c.wait().ok()
    });
    let said = said.lock().map(|s| s.clone()).unwrap_or_default();
    match (refused, said.is_empty(), code.and_then(|c| c.code())) {
        (Some(e), _, _) => e,
        (None, false, _) => said,
        (None, true, Some(c)) => format!("the link ended (exit {c})"),
        (None, true, None) => "the link was closed".into(),
    }
}

/// Adds records to a peer's copy, trimmed as this machine's own History is;
/// how many it then holds.
fn append_mirror(name: &str, recs: &[RunRecord]) -> usize {
    let path = mirror_file(name);
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        for r in recs {
            if let Ok(line) = serde_json::to_string(r) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
    crate::runlog::keep_small(&path);
    mirror_count(name)
}

/// A peer's task named here (`rime.daily-report`): which peer, and the
/// request as that peer knows it.
fn for_peer(peers: &[Peer], req: &Request) -> Option<(PeerConfig, Request)> {
    let id = match req {
        Request::Run { id, .. } | Request::RunAt { id, .. } | Request::Stop { id, .. } => id,
        Request::Ack { id: Some(id), .. } => id,
        _ => return None,
    };
    let p = peers.iter().find(|p| id.strip_prefix(&p.cfg.name).is_some_and(|rest| rest.starts_with('.')))?;
    let theirs = |s: &str| s.strip_prefix(&format!("{}.", p.cfg.name)).unwrap_or(s).to_string();
    let mut req = req.clone();
    match &mut req {
        Request::Run { id, confirm, .. } | Request::RunAt { id, confirm, .. } | Request::Stop { id, confirm } => {
            *id = theirs(id);
            *confirm = confirm.as_deref().map(theirs);
        }
        Request::Ack { id: Some(id), .. } => *id = theirs(id),
        _ => {}
    }
    Some((p.cfg.clone(), req))
}

impl Daemon {
    /// Sends a request about a peer's task over its attended link and hands
    /// the answer back; false when the request is not about a peer's task. A
    /// task of this machine's own keeps its id, dots and all.
    pub(super) fn send_to_peer(&self, req: &Request, stream: &mut Stream) -> bool {
        let id_here = match req {
            Request::Run { id, .. } | Request::RunAt { id, .. } | Request::Stop { id, .. } | Request::Ack { id: Some(id), .. } => id,
            _ => return false,
        };
        if self.def(id_here).is_some() || self.rt.contains_key(id_here) {
            return false;
        }
        let Some((cfg, theirs)) = for_peer(&self.peers, req) else { return false };
        let Some(attended) = cfg.attended.clone() else {
            write_reply(
                stream,
                Reply::err(format!(
                    "{} is only read from here: give its [[peer]] an attended command to run, stop or acknowledge its tasks",
                    cfg.name
                )),
            );
            return true;
        };
        let Ok(mut stream) = stream.try_clone() else { return true };
        std::thread::spawn(move || {
            let reply = attended_request(&cfg, &attended, &theirs).unwrap_or_else(|why| Reply::err(format!("{}: {why}", cfg.name)));
            write_reply(&mut stream, reply);
        });
        true
    }
}

/// How long an attended request may take, ssh and all.
const ATTENDED_WAIT: Duration = Duration::from_secs(30);

/// One request over a fresh attended link: dial, ask, read the one answer,
/// hang up.
fn attended_request(cfg: &PeerConfig, attended: &[String], req: &Request) -> Result<Reply, String> {
    let mut child = link_command(attended, &cfg.host, &cfg.yard, true)
        .spawn()
        .map_err(|e| format!("could not run {}: {e}", attended.first().map(String::as_str).unwrap_or("ssh")))?;
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        return Err("no pipes to ssh".into());
    };
    let err = std::thread::spawn(move || BufReader::new(stderr).lines().map_while(Result::ok).collect::<Vec<String>>());
    let (tx, rx) = channel::<Option<String>>();
    std::thread::spawn(move || {
        let line = BufReader::new(stdout).lines().map_while(Result::ok).find(|l| !l.trim().is_empty());
        let _ = tx.send(line);
    });
    let line = serde_json::to_string(req).unwrap_or_default();
    let _ = stdin.write_all(line.as_bytes()).and_then(|()| stdin.write_all(b"\n")).and_then(|()| stdin.flush());
    let got = rx.recv_timeout(ATTENDED_WAIT);
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let said = err.join().unwrap_or_default();
    match got {
        Ok(Some(l)) => serde_json::from_str::<Reply>(&l).map_err(|e| format!("answered something else ({e})")),
        Ok(None) | Err(_) => {
            let lines: Vec<&str> = said.iter().map(String::as_str).collect();
            if let Some(names) = yard_core::errors::broker_no_grant(&lines) {
                return Err(format!("needs a grant for {}: broker grant {} (or approve the request)", names.join(", "), names.join(" ")));
            }
            Err(said.last().cloned().filter(|l| !l.is_empty()).unwrap_or_else(|| "the attended link gave no answer".into()))
        }
    }
}
