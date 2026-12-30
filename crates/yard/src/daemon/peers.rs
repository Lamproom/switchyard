//! Links to other machines' daemons: one SSH session to `yard link` on each
//! peer, kept open, carrying its snapshots and the runs it finishes. The
//! runs are copied into `peers/<name>/runs.jsonl`, so its History can be read
//! here while it is away, and its tasks and probes into
//! `peers/<name>/copy.json`, so a board shows them while it is. A log is read
//! over the same link. See "Links" in docs/design.md.

use super::*;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use yard_core::config::PeerConfig;
use yard_core::summary::MachineSummary;

/// Waits before dialing a peer again: from the first to the longest.
const RETRY: (f64, f64) = (10.0, 300.0);
/// How long the summary waits for peers to send their lists.
const SUMMARY_WAIT: Duration = Duration::from_secs(3);
/// How often a peer's lists are written down, at most.
const LISTS_SAVE: f64 = 600.0;

/// What a link thread tells the event loop.
pub enum PeerEvent {
    Snapshot(Box<Snapshot>),
    RhSnapshot(Box<serde_json::Value>),
    /// Records it copied, how many the copy now holds, and whether they are
    /// the first copy (all its History so far: hooks hear none of them).
    Runs(Vec<RunRecord>, usize, bool),
    Down(String),
}

/// What is kept of a peer's last snapshot, here and in `copy.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
struct Copy {
    summary: Option<MachineSummary>,
    /// As a board here shows them: `<peer>.<id>`, see [`TaskView::for_peer`].
    tasks: Vec<TaskView>,
    probes: Vec<ProbeView>,
    /// Its Roundhouse compact lamp view (`View`), when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    health: Option<serde_json::Value>,
}

impl Copy {
    /// What of a snapshot is kept: none of what moves with every check or
    /// every second, so an unchanged peer changes nothing here.
    fn of(snap: &Snapshot, name: &str) -> Copy {
        Copy {
            summary: Some(MachineSummary::of(snap, name)),
            tasks: snap.tasks.iter().filter(|t| !yard_core::grid::is_exec(t)).map(|t| t.for_peer(name)).collect(),
            probes: snap.probes.iter().map(ProbeView::steady).collect(),
            health: snap.health.clone(),
        }
    }

    fn load(name: &str) -> Copy {
        std::fs::read_to_string(copy_file(name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    fn save(&self, name: &str) {
        let path = copy_file(name);
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(text) = serde_json::to_string(self) {
            let _ = crate::history::write_cache(&path, &text);
        }
    }
}

/// Coalesces peer cache writes per peer onto the shared worker pool so the
/// event loop never blocks and two threads never race on the same `.tmp` file.
#[derive(Default)]
struct CopyQueue {
    busy: bool,
    pending: HashMap<String, Copy>,
}

#[derive(Clone, Default)]
pub struct CopySaver(Arc<Mutex<CopyQueue>>);

impl CopySaver {
    fn save(&self, name: &str, copy: Copy, workers: &WorkerPool) {
        let start = {
            let Ok(mut q) = self.0.lock() else { return };
            q.pending.insert(name.to_string(), copy);
            if q.busy {
                false
            } else {
                q.busy = true;
                true
            }
        };
        if start {
            let queue = self.0.clone();
            workers.spawn(move || loop {
                let batch = {
                    let Ok(mut q) = queue.lock() else { return };
                    if q.pending.is_empty() {
                        q.busy = false;
                        return;
                    }
                    std::mem::take(&mut q.pending)
                };
                for (name, copy) in batch {
                    copy.save(&name);
                }
            });
        }
    }
}

/// The far end's stdin, and who waits for each answer it has not given yet,
/// in the order asked (`None`: the link's own `runs`). Requests and answers
/// keep their order on a link, so the next answer is the oldest waiter's.
#[derive(Default)]
struct Wire {
    stdin: Option<ChildStdin>,
    waiting: VecDeque<Option<Sender<Reply>>>,
    rh_sent: bool,
}

impl Wire {
    /// Sends one request; false when the link is gone.
    fn ask(&mut self, req: &Request, waiter: Option<Sender<Reply>>) -> bool {
        let Some(stdin) = self.stdin.as_mut() else { return false };
        let line = serde_json::to_string(req).unwrap_or_default();
        let ok = stdin.write_all(line.as_bytes()).and_then(|()| stdin.write_all(b"\n")).and_then(|()| stdin.flush()).is_ok();
        if ok && !matches!(req, Request::Subscribe { .. }) {
            self.waiting.push_back(waiter);
        }
        ok
    }
}

/// One peer: its config, how its link stands, and what it last said.
pub struct Peer {
    pub cfg: PeerConfig,
    state: &'static str,
    since: f64,
    reason: String,
    copy: Copy,
    /// What it offers as a place: its served lane, from its last snapshot.
    serve: Option<yard_core::model::PlaceView>,
    runs: usize,
    wire: Arc<Mutex<Wire>>,
    /// Which dial this is; events from an older one are dropped.
    gen: u64,
    next_try: f64,
    wait: f64,
    child: Arc<Mutex<Option<Child>>>,
    /// The last summary it sent of itself, with its lists, and when that was
    /// written down.
    lists: Arc<Mutex<(Option<MachineSummary>, f64)>>,
    /// Local clients watching this peer's live Roundhouse snapshots.
    rh_watchers: Vec<(u64, Stream)>,
    /// Desired remote `rh_watch` state, updated on the event loop so async
    /// worker writes can never reorder rapid `true`/`false` transitions.
    rh_wanted: Arc<AtomicBool>,
}

fn sync_rh_watch(wire: Arc<Mutex<Wire>>, wanted: Arc<AtomicBool>, on: bool, workers: &WorkerPool) {
    wanted.store(on, Ordering::SeqCst);
    workers.spawn(move || {
        if let Ok(mut w) = wire.lock() {
            let want = wanted.load(Ordering::SeqCst);
            if w.rh_sent != want {
                let (tx, _rx) = channel();
                if w.ask(&Request::RhWatch { on: want }, Some(tx)) {
                    w.rh_sent = want;
                }
            }
        }
    });
}

/// What the summary needs of a peer to ask it for its lists.
pub struct SummaryAsk {
    name: String,
    /// Its summary as its last snapshot showed it, grey while it is away.
    seen: MachineSummary,
    /// Its link, while it is up.
    wire: Option<Arc<Mutex<Wire>>>,
    lists: Arc<Mutex<(Option<MachineSummary>, f64)>>,
}

impl Peer {
    fn new(cfg: PeerConfig, t: f64) -> Peer {
        let copy = Copy::load(&cfg.name);
        let lists: Option<MachineSummary> = std::fs::read_to_string(lists_file(&cfg.name)).ok().and_then(|t| serde_json::from_str(&t).ok());
        Peer {
            lists: Arc::new(Mutex::new((lists, t))),
            cfg,
            state: "connecting",
            since: t,
            reason: String::new(),
            copy,
            serve: None,
            runs: 0,
            wire: Arc::new(Mutex::new(Wire::default())),
            gen: 0,
            next_try: t,
            wait: RETRY.0,
            child: Arc::new(Mutex::new(None)),
            rh_watchers: vec![],
            rh_wanted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// What it offers as a place, while its link is up.
    pub fn serve(&self) -> Option<&yard_core::model::PlaceView> {
        self.serve.as_ref().filter(|_| self.state == "up")
    }

    /// How its link stands ("connecting", "up", "down") and why.
    pub fn state(&self) -> (&'static str, &str) {
        (self.state, &self.reason)
    }

    pub fn state_since(&self) -> f64 {
        self.since
    }

    pub fn is_live(&self) -> bool {
        self.child.lock().map(|c| c.is_some()).unwrap_or(false)
    }

    pub fn next_try(&self) -> f64 {
        self.next_try
    }

    /// Ends its link, within `GOODBYE`: first by closing its stdin.
    fn hang_up(&self) {
        // Not waited for: a thread that writes to a link that hangs holds
        // this, and lets go once the link is dead.
        let close = || {
            if let Ok(mut w) = self.wire.try_lock() {
                *w = Wire::default();
            }
        };
        close();
        let child = self.child.lock().ok().and_then(|mut c| c.take());
        if let Some(mut c) = child {
            finish(&mut c);
        }
        close();
    }
}

/// How long a link's command has to end once its stdin is closed.
const GOODBYE: Duration = Duration::from_secs(2);
/// How much of that it has before it is asked again, by SIGTERM: a link that
/// is up ends with its stdin, one whose `ssh` still dials or hangs does not.
const ASK_AGAIN: Duration = Duration::from_millis(800);

/// Waits for a link's command whose stdin was closed to end, and for all it
/// started: `ssh` is often under a wrapper, which may have an agent with the
/// key in it to put away. What is still there after `GOODBYE` is killed, since
/// one left behind keeps the link open.
///
/// The SIGTERM goes to the command alone, and once. `broker` passes it on to
/// the wrapper, and a shell that gets it twice, or whose `ssh-agent -k` gets
/// it, leaves the agent behind.
fn finish(child: &mut Child) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    let mut asked = false;
    while start.elapsed() < GOODBYE {
        let ended = child.try_wait().ok().flatten();
        if ended.is_some() && !crate::remote::group_alive(child) {
            return ended;
        }
        if start.elapsed() >= ASK_AGAIN {
            if ended.is_some() {
                // The wrapper is through; an `ssh` it left need not be.
                crate::remote::end_group(child, false);
            } else if !std::mem::replace(&mut asked, true) {
                crate::remote::ask_to_end(child);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    crate::remote::end_group(child, true);
    let _ = child.kill();
    child.wait().ok()
}

/// Where a peer's copied History is kept.
pub fn mirror_file(name: &str) -> PathBuf {
    paths::state_dir().join("peers").join(name).join("runs.jsonl")
}

/// Where its last tasks and probes are kept.
fn copy_file(name: &str) -> PathBuf {
    paths::state_dir().join("peers").join(name).join("copy.json")
}

/// Where the last summary it sent of itself, with its lists, is kept.
fn lists_file(name: &str) -> PathBuf {
    paths::state_dir().join("peers").join(name).join("summary.json")
}

/// Asks each peer whose link is up for its own summary, all at once, and
/// gives each its lists: fresh, or the last it sent when it does not answer
/// in time (or runs a yard from before 0.8.0, which has none).
pub fn ask_summaries(asks: Vec<SummaryAsk>) -> Vec<MachineSummary> {
    let asked: Vec<_> = asks
        .into_iter()
        .map(|a| {
            let rx = a.wire.as_ref().and_then(|w| {
                let (tx, rx) = channel();
                w.lock().is_ok_and(|mut w| w.ask(&Request::Summary { here: true }, Some(tx))).then_some(rx)
            });
            (a, rx)
        })
        .collect();
    let until = Instant::now() + SUMMARY_WAIT;
    asked
        .into_iter()
        .map(|(a, rx)| {
            let mut m = a.seen;
            let fresh = rx
                .and_then(|rx| rx.recv_timeout(until.saturating_duration_since(Instant::now())).ok())
                .and_then(|r| r.summary)
                .and_then(|s| s.machines.into_iter().next());
            let to_save = if let Ok(mut l) = a.lists.lock() {
                let save = if let Some(f) = fresh {
                    let t = now();
                    let s = if t - l.1 >= LISTS_SAVE || l.0.is_none() {
                        l.1 = t;
                        serde_json::to_string(&f).ok()
                    } else {
                        None
                    };
                    l.0 = Some(f);
                    s
                } else {
                    None
                };
                if let Some(k) = l.0.as_ref() {
                    m.take_lists(k);
                }
                save
            } else {
                None
            };
            if let Some(text) = to_save {
                let path = lists_file(&a.name);
                if let Some(d) = path.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                let _ = crate::history::write_cache(&path, &text);
            }
            m
        })
        .collect()
}

fn count_lines(path: &Path) -> usize {
    let Ok(f) = std::fs::File::open(path) else { return 0 };
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut lines = 0usize;
    let mut last_byte = None;
    loop {
        let Ok(buf) = reader.fill_buf() else { return lines };
        let n = buf.len();
        if n == 0 {
            break;
        }
        lines += buf.iter().filter(|&&b| b == b'\n').count();
        last_byte = Some(buf[n - 1]);
        reader.consume(n);
    }
    if last_byte.is_some_and(|b| b != b'\n') {
        lines += 1;
    }
    lines
}

fn mirror_count(name: &str) -> usize {
    count_lines(&mirror_file(name))
}

/// How far back each ask goes past the last record copied. A record is not
/// always written in the order runs ended: a watched timer's is, up to half a
/// minute late, at its unit's own exit time.
const LATE_SECS: f64 = 600.0;
/// The most of a copy read to see where it leaves off.
const CURSOR_LINES: usize = 5000;

/// A record, told apart from the others: two timers may share an exit second,
/// and so a run id.
type Seen = HashMap<(u64, String), f64>;

fn seen_key(r: &RunRecord) -> (u64, String) {
    (r.run, r.task.clone())
}

/// Where the copy leaves off: the last record's end, and what it has from the
/// `LATE_SECS` before it (asked for again, those are dropped).
fn mirror_cursor(name: &str) -> (f64, Seen) {
    let mut last = 0.0f64;
    let mut seen = Seen::new();
    let mut lines = 0;
    crate::runlog::for_each_line_rev(&mirror_file(name), |l| {
        lines += 1;
        if let Ok(r) = serde_json::from_str::<RunRecord>(l) {
            last = last.max(r.ended);
            // Records before the window, with room for one out of order.
            if r.ended < last - 2.0 * LATE_SECS {
                return false;
            }
            seen.insert(seen_key(&r), r.ended);
        }
        lines < CURSOR_LINES
    });
    seen.retain(|_, ended| *ended >= last - LATE_SECS);
    (last, seen)
}

impl Daemon {
    /// Takes the peers as the config now says: a changed one is dialed
    /// again, a removed one hung up on.
    pub(super) fn reload_peers(&mut self) {
        self.machine = crate::sys::machine_name(&self.cfg);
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
            std::thread::spawn(move || p.hang_up());
        }
    }

    /// Dials each peer whose link is down and whose wait is over.
    pub(super) fn tick_peers(&mut self, t: f64) {
        for p in &mut self.peers {
            let live = p.child.lock().map(|c| c.is_some()).unwrap_or(false);
            if live || t < p.next_try {
                continue;
            }
            self.peer_gen += 1;
            p.gen = self.peer_gen;
            p.next_try = f64::MAX;
            let (cfg, gen, tx, child, wire) = (p.cfg.clone(), p.gen, self.tx.clone(), p.child.clone(), p.wire.clone());
            std::thread::spawn(move || {
                let why = link(&cfg, gen, &tx, &child, &wire);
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
                let c = Copy::of(&snap, name);
                let came_up = p.state != "up";
                if came_up {
                    p.state = "up";
                    p.since = t;
                    p.reason.clear();
                    p.wait = RETRY.0;
                    self.dirty = true;
                }
                if came_up && !p.rh_watchers.is_empty() {
                    sync_rh_watch(p.wire.clone(), p.rh_wanted.clone(), true, &self.workers);
                }
                // Its clock moves every time; what it says need not.
                let same = copy_same(&p.copy, &c);
                if !same {
                    self.copy_saver.save(name, c.clone(), &self.workers);
                }
                p.copy = c;
                self.dirty |= !same;
                self.dirty |= p.serve != snap.serve;
                p.serve = snap.serve.clone();
            }
            PeerEvent::RhSnapshot(snap) => {
                if p.rh_watchers.is_empty() {
                    return;
                }
                let line = format!("{}\n", serde_json::to_string(&Event::RhSnapshot { snap: *snap }).unwrap_or_default());
                let had = p.rh_watchers.len();
                p.rh_watchers.retain_mut(|(_, s)| s.write_all(line.as_bytes()).and_then(|()| s.flush()).is_ok());
                if had > 0 && p.rh_watchers.is_empty() && p.state == "up" {
                    sync_rh_watch(p.wire.clone(), p.rh_wanted.clone(), false, &self.workers);
                }
            }
            PeerEvent::Runs(recs, count, first) => {
                p.runs = count;
                self.dirty = true;
                if p.cfg.hooks && !first && !recs.is_empty() {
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

    /// Each peer as the summary shows it, and how to ask it for its lists.
    pub(super) fn summary_asks(&self) -> Vec<SummaryAsk> {
        self.peers
            .iter()
            .map(|p| {
                let name = p.cfg.name.clone();
                let mut seen = p.copy.summary.clone().unwrap_or_default();
                seen.name = name.clone();
                if p.state != "up" {
                    seen.lamp = "grey".into();
                    seen.unreachable_since = Some(p.since);
                }
                let wire = (p.state == "up").then(|| p.wire.clone());
                SummaryAsk { name, seen, wire, lists: p.lists.clone() }
            })
            .collect()
    }

    pub(super) fn peer_views(&self) -> Vec<PeerView> {
        self.peers
            .iter()
            .map(|p| {
                let unreachable = (p.state == "down").then_some(p.since);
                PeerView {
                    name: p.cfg.name.clone(),
                    host: p.cfg.host.clone(),
                    state: p.state.into(),
                    since: p.since,
                    reason: p.reason.clone(),
                    attended: p.cfg.attended.is_some(),
                    summary: p.copy.summary.clone(),
                    runs: p.runs,
                    tasks: p.copy.tasks.iter().map(|t| TaskView { unreachable, ..t.clone() }).collect(),
                    probes: p.copy.probes.clone(),
                    health: p.copy.health.clone(),
                }
            })
            .collect()
    }

    /// What a `peers` subscription tells of each peer.
    pub(super) fn peer_briefs(&self) -> Vec<PeerBrief> {
        self.peers
            .iter()
            .map(|p| PeerBrief {
                name: p.cfg.name.clone(),
                host: p.cfg.host.clone(),
                state: p.state.into(),
                reason: p.reason.clone(),
                health: p.copy.health.clone(),
            })
            .collect()
    }

    /// Hangs up on every peer at once, as the daemon stops.
    pub(super) fn close_peers(&self) {
        std::thread::scope(|s| {
            for p in &self.peers {
                s.spawn(|| p.hang_up());
            }
        });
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
fn link(cfg: &PeerConfig, gen: u64, tx: &Sender<Msg>, slot: &Arc<Mutex<Option<Child>>>, wire: &Arc<Mutex<Wire>>) -> String {
    let mut runs_count = mirror_count(&cfg.name);
    if runs_count > 0 {
        let _ = tx.send(Msg::Peer(cfg.name.clone(), gen, PeerEvent::Runs(vec![], runs_count, true)));
    }
    let mut command = link_command(&cfg.ssh, &cfg.host, &cfg.yard, false);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return format!("could not run {}: {e}", cfg.ssh.first().map(String::as_str).unwrap_or("ssh")),
    };
    let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        return "no pipes to ssh".into();
    };
    if let Ok(mut w) = wire.lock() {
        *w = Wire { stdin: Some(stdin), waiting: VecDeque::new(), rh_sent: false };
    }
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
    let ask = |req: &Request| -> bool { wire.lock().is_ok_and(|mut w| w.ask(req, None)) };
    let runs_from = |after: f64| Request::Runs { after: (after - LATE_SECS).max(0.0), limit: None };
    let mut ok = ask(&Request::Subscribe { kind: SubKind::Snapshot });
    ok = ok && ask(&runs_from(after));
    let mut rev = None;
    let mut refused = None;
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if !ok {
            break;
        }
        if line.starts_with("{\"event\"") {
            match Event::decode(line) {
                Event::Snapshot(snap) => {
                    // A run finished there: copy it.
                    if rev.is_some_and(|r| r != snap.history_rev) {
                        ok = ask(&runs_from(after));
                    }
                    rev = Some(snap.history_rev);
                    let _ = tx.send(Msg::Peer(cfg.name.clone(), gen, PeerEvent::Snapshot(snap)));
                    let _ = tx.send(Msg::Wake);
                }
                Event::RhSnapshot { snap } => {
                    let _ = tx.send(Msg::Peer(cfg.name.clone(), gen, PeerEvent::RhSnapshot(Box::new(snap))));
                }
                _ => {}
            }
            continue;
        }
        // Someone here asked for this one (a log): it is theirs, readable or
        // not, or every answer after it would go to the wrong one.
        let waiter = wire.lock().ok().and_then(|mut w| w.waiting.pop_front()).flatten();
        let reply = serde_json::from_str::<Reply>(line)
            .unwrap_or_else(|e| Reply::err(format!("{} answered something this yard cannot read ({e})", cfg.name)));
        if let Some(w) = waiter {
            let _ = w.send(reply);
            continue;
        }
        if let Some(runs) = reply.runs {
            let new: Vec<RunRecord> = runs.into_iter().filter(|r| !seen.contains_key(&seen_key(r))).collect();
            if new.is_empty() {
                first = false;
                continue;
            }
            let count = append_mirror(&cfg.name, &new, &mut runs_count);
            after = new.iter().map(|r| r.ended).fold(after, f64::max);
            seen.extend(new.iter().map(|r| (seen_key(r), r.ended)));
            seen.retain(|_, ended| *ended >= after - LATE_SECS);
            // A full answer may have more behind it, still part of the first
            // copy when this one was.
            let full = new.len() >= crate::runlog::RUNS_MAX / 2;
            if full {
                ok = ask(&runs_from(after));
            }
            let _ = tx.send(Msg::Peer(cfg.name.clone(), gen, PeerEvent::Runs(new, count, first)));
            first = first && full;
            let _ = tx.send(Msg::Wake);
        } else if let Some(e) = reply.error.filter(|_| !reply.ok) {
            refused = Some(e);
        }
    }
    // Whoever still waits hears that the link went.
    if let Ok(mut w) = wire.lock() {
        *w = Wire::default();
    }
    let code = slot.lock().ok().and_then(|mut s| s.take()).and_then(|mut c| finish(&mut c));
    let said = said.lock().map(|s| s.clone()).unwrap_or_default();
    match (refused, said.is_empty(), code.and_then(|c| c.code())) {
        (Some(e), _, _) => e,
        (None, false, _) => said,
        (None, true, Some(c)) => format!("the link ended (exit {c})"),
        (None, true, None) => "the link was closed".into(),
    }
}

/// Adds records to a peer's copy, trimmed as this machine's own History is;
/// how many it then holds. Tracks the line count incrementally and only
/// recounts when trimming rewrites the file.
fn append_mirror(name: &str, recs: &[RunRecord], count: &mut usize) -> usize {
    let path = mirror_file(name);
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let mut added = 0usize;
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let mut bw = std::io::BufWriter::with_capacity(32 * 1024, f);
        for r in recs {
            if let Ok(line) = serde_json::to_string(r) {
                if bw.write_all(line.as_bytes()).is_ok() && bw.write_all(b"\n").is_ok() {
                    added += 1;
                }
            }
        }
        let _ = bw.flush();
    }
    *count += added;
    if crate::runlog::keep_small(&path) {
        *count = count_lines(&path);
    }
    *count
}

/// A peer's task named here (`rime.daily-report`): which peer, and the
/// request as that peer knows it.
fn for_peer(peers: &[Peer], req: &Request) -> Option<(PeerConfig, Request)> {
    let id = match req {
        Request::Run { id, .. } | Request::RunAt { id, .. } | Request::Stop { id, .. } | Request::Log { id, .. } => id,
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
        Request::Ack { id: Some(id), .. } | Request::Log { id, .. } => *id = theirs(id),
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
            Request::Run { id, .. }
            | Request::RunAt { id, .. }
            | Request::Stop { id, .. }
            | Request::Ack { id: Some(id), .. }
            | Request::Log { id, .. } => id,
            _ => return false,
        };
        if self.def(id_here).is_some() || self.rt.contains_key(id_here) || self.watched(id_here) {
            return false;
        }
        let Some((cfg, theirs)) = for_peer(&self.peers, req) else { return false };
        if let Request::Log { .. } = theirs {
            // Read over the link that is open anyway.
            let Some(p) = self.peers.iter().find(|p| p.cfg.name == cfg.name) else { return false };
            if p.state != "up" {
                let at = yard_core::schedule::next_label(p.since, now());
                write_reply(stream, Reply::err(format!("{} is unreachable since {at}: its log is there", cfg.name)));
                return true;
            }
            let (wire, name) = (p.wire.clone(), cfg.name.clone());
            let Ok(mut stream) = stream.try_clone() else { return true };
            std::thread::spawn(move || {
                let (tx, rx) = channel();
                let sent = wire.lock().is_ok_and(|mut w| w.ask(&theirs, Some(tx)));
                let reply = match rx.recv_timeout(LOG_WAIT) {
                    _ if !sent => Reply::err(format!("{name}: the link is down")),
                    Ok(r) if !r.ok && r.error.as_deref().is_some_and(|e| e.contains("unknown variant")) => {
                        Reply::err(format!("{name} runs an older yard that does not send logs: update it there"))
                    }
                    Ok(r) => r,
                    Err(RecvTimeoutError::Timeout) => Reply::err(format!("{name} did not send the log in time")),
                    Err(RecvTimeoutError::Disconnected) => Reply::err(format!("{name}: the link went down")),
                };
                write_reply(&mut stream, reply);
            });
            return true;
        }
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

fn opt_health_eq(a: Option<&serde_json::Value>, b: Option<&serde_json::Value>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => roundhouse::value_eq_ignore_clock(x, y),
        (None, None) => true,
        _ => false,
    }
}

/// Compares two peer copies while ignoring moving clock timestamps (`summary.now`
/// and `health.now`) so unchanged peers do not rewrite `copy.json`.
fn copy_same(a: &Copy, b: &Copy) -> bool {
    if a.tasks != b.tasks || a.probes != b.probes || !opt_health_eq(a.health.as_ref(), b.health.as_ref()) {
        return false;
    }
    match (&a.summary, &b.summary) {
        (Some(sa), Some(sb)) => {
            sa.name == sb.name
                && sa.lamp == sb.lamp
                && sa.tasks == sb.tasks
                && sa.failing == sb.failing
                && sa.overdue == sb.overdue
                && sa.running == sb.running
                && sa.next == sb.next
                && sa.probes == sb.probes
                && sa.probes_down == sb.probes_down
                && sa.problems == sb.problems
                && sa.problem_list == sb.problem_list
                && sa.unreachable_since == sb.unreachable_since
                && sa.jobs == sb.jobs
                && sa.probe_list == sb.probe_list
                && sa.probe_changes == sb.probe_changes
                && opt_health_eq(sa.health.as_ref(), sb.health.as_ref())
        }
        (None, None) => true,
        _ => false,
    }
}

/// How long an attended request may take, ssh and all.
const ATTENDED_WAIT: Duration = Duration::from_secs(30);
/// How long a log read over an open link may take.
const LOG_WAIT: Duration = Duration::from_secs(20);
/// How long a read-only Roundhouse call over an open link may take.
const RH_CALL_WAIT: Duration = Duration::from_secs(10);

impl Daemon {
    /// Forwards a read-only Roundhouse command to a peer over its open link.
    pub(super) fn peer_rh_call(&self, peer: &str, req: serde_json::Value, mut stream: Stream) {
        let Some(p) = self.peers.iter().find(|p| p.cfg.name == peer) else {
            write_reply(&mut stream, Reply::err(format!("no peer named \"{peer}\"")));
            return;
        };
        if p.state != "up" {
            write_reply(&mut stream, Reply::err(format!("{peer} is unreachable")));
            return;
        }
        let (wire, name) = (p.wire.clone(), p.cfg.name.clone());
        std::thread::spawn(move || {
            let (tx, rx) = channel();
            let sent = wire.lock().is_ok_and(|mut w| w.ask(&Request::RhCall { req }, Some(tx)));
            let reply = match rx.recv_timeout(RH_CALL_WAIT) {
                _ if !sent => Reply::err(format!("{name}: the link is down")),
                Ok(r) => r,
                Err(RecvTimeoutError::Timeout) => Reply::err(format!("{name} did not answer roundhouse request in time")),
                Err(RecvTimeoutError::Disconnected) => Reply::err(format!("{name}: the link went down")),
            };
            write_reply(&mut stream, reply);
        });
    }

    /// Registers a client to receive live Roundhouse snapshots from `peer`,
    /// turning on the remote watch on the 0 -> 1 transition.
    pub(super) fn peer_rh_watch(&mut self, peer: &str, conn: u64, mut stream: Stream) {
        let Some(p) = self.peers.iter_mut().find(|p| p.cfg.name == peer) else {
            write_reply(&mut stream, Reply::err(format!("no peer named \"{peer}\"")));
            return;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        write_reply(&mut stream, Reply::ok());
        let was_empty = p.rh_watchers.is_empty();
        p.rh_watchers.push((conn, stream));
        if was_empty && p.state == "up" {
            sync_rh_watch(p.wire.clone(), p.rh_wanted.clone(), true, &self.workers);
        } else if was_empty {
            p.rh_wanted.store(true, Ordering::SeqCst);
        }
    }

    /// Removes a closed client from every peer's Roundhouse watch list and
    /// stops the remote watch on the 1 -> 0 transition.
    pub(super) fn unwatch_peer_rh(&mut self, conn: u64) {
        for p in &mut self.peers {
            let had = !p.rh_watchers.is_empty();
            p.rh_watchers.retain(|(c, _)| *c != conn);
            if had && p.rh_watchers.is_empty() && p.state == "up" {
                sync_rh_watch(p.wire.clone(), p.rh_wanted.clone(), false, &self.workers);
            } else if had && p.rh_watchers.is_empty() {
                p.rh_wanted.store(false, Ordering::SeqCst);
            }
        }
    }
}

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

#[cfg(test)]
mod rh_tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn a_link_puts_its_agent_away_before_it_is_killed() {
        use std::os::unix::process::CommandExt;
        let done = std::env::temp_dir().join(format!("yard-goodbye-{}", std::process::id()));
        let start = |script: String| {
            let _ = std::fs::remove_file(&done);
            let mut c = std::process::Command::new("sh").args(["-c", &script]).stdout(Stdio::piped()).process_group(0).spawn().unwrap();
            std::io::Read::read_exact(c.stdout.as_mut().unwrap(), &mut [0u8; 3]).unwrap();
            c
        };
        // The command passes SIGTERM on, as `broker` does, and the wrapper it
        // started notes each one it gets: a second would cut its trap short.
        let wrapper =
            format!("trap 'echo >> \"{}\"; end=1' TERM; echo up; while [ -z \"$end\" ]; do sleep 0.05; done; sleep 0.3", done.display());
        let mut c = start(format!("({wrapper}) & w=$!; trap 'kill $w' TERM; wait; wait"));
        finish(&mut c);
        assert_eq!(std::fs::read_to_string(&done).unwrap(), "\n");
        assert!(!crate::remote::group_alive(&c));
        // What the wrapper leaves is ended too, and one that will not go.
        for left in ["sleep 60 & echo up", "trap '' TERM; echo up; while :; do sleep 0.05; done"] {
            let mut c = start(left.into());
            finish(&mut c);
            std::thread::sleep(Duration::from_millis(50));
            assert!(!crate::remote::group_alive(&c), "{left}");
        }
        let _ = std::fs::remove_file(&done);
    }

    #[test]
    fn copy_same_ignores_moving_clocks() {
        let a = Copy {
            summary: Some(MachineSummary {
                name: "rime".into(),
                now: 1.0,
                health: Some(json!({"now": 1.0, "lamp": {"level": "calm"}})),
                ..Default::default()
            }),
            health: Some(json!({"now": 1.0, "lamp": {"level": "calm"}})),
            ..Default::default()
        };
        let b = Copy {
            summary: Some(MachineSummary {
                name: "rime".into(),
                now: 9.0,
                health: Some(json!({"now": 9.0, "lamp": {"level": "calm"}})),
                ..Default::default()
            }),
            health: Some(json!({"now": 9.0, "lamp": {"level": "calm"}})),
            ..Default::default()
        };
        assert!(copy_same(&a, &b));
        let mut c = b;
        c.health = Some(json!({"now": 9.0, "lamp": {"level": "act"}}));
        assert!(!copy_same(&a, &c));
    }

    #[test]
    fn watch_refcount_tracks_transitions() {
        let cfg = PeerConfig {
            name: "rime".into(),
            ssh: vec!["ssh".into()],
            host: "h".into(),
            yard: "yard".into(),
            attended: None,
            hooks: false,
        };
        let p = Peer::new(cfg, 0.0);
        assert!(p.rh_watchers.is_empty());
    }
}
