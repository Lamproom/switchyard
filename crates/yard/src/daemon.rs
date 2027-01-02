//! The daemon: one event loop that owns every task's state.

mod peers;
mod places;
mod probes;
mod roundhouse;
mod serve;
mod summary;
#[cfg(unix)]
pub use roundhouse::socket_path as roundhouse_socket;
pub use summary::summary_text;

use crate::approvals::Approvals;
use crate::history::{BadState, Delivered, Due, Failure, History, Later, MemFrom, Missed, Saver};
use crate::spec::{env_file, env_ok, exit_file, spec_file, stop_file, unit_name, write_private, ContainerSpec, RunSpec};
use crate::supervise::{self, Ended, Handle, Spawn, Supervisor};
use crate::sys;
use crate::timers::{self, TimerState};
use anyhow::Result;
pub use peers::link_command;
pub use places::ExecFrom;
use places::{Pick, PlaceState, Room};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use yard_core::config::{Config, TimerConfig, HERE};
use yard_core::errors::{failing_section, find_first_error, ErrorHit};
use yard_core::history::{GitRef, RunRecord, RunShot, StepTime, Trigger};
use yard_core::inspect::{InspectionData, Signals, Status};
use yard_core::manifest::{self, Confirm, LastGood, NotifyMode, Rerun, Step, TaskDef};
use yard_core::model::*;
use yard_core::paths;
use yard_core::protocol::*;
use yard_core::size::human;
use yard_core::transport::{Listener, Stream};
use yard_core::Problem;

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// A scheduled run this late (the daemon was down, the machine asleep) is
/// skipped unless the task has `catch_up`.
const LATE_SECS: f64 = 120.0;
/// A slot this far back is a clock that was set, not a run anyone missed.
const CLOCK_JUMP_SECS: f64 = 366.0 * 86400.0;
/// CPU samples (about one a second) averaged into a build's load, so a
/// moment's burst or lull does not decide whether the main line shares.
const CPU_WINDOW: usize = 20;
/// How long a build that has never run before is watched before the main
/// line judges how busy it is: long enough to see a compiler past its
/// single-threaded start.
const SETTLE_SECS: f64 = 120.0;
/// A clean build shorter than this may end between two samples. It then goes
/// on record at these figures: without a record it would ask for the default
/// memory and close the line to every job beside it, each time it ran.
const BRIEF_SECS: f64 = 5.0;
const BRIEF_CORES: f32 = 1.0;
const BRIEF_MEM: u64 = 256 << 20;
/// The same for a command on a place, whose Docker is asked every 5 seconds
/// and whose answer comes with the next summary: 439 of 477 clean commands
/// under 10 seconds ended unmeasured there (2026-12). Longer than a brief one
/// here, so it goes on record at more.
const BRIEF_PLACE_SECS: f64 = 15.0;
const BRIEF_PLACE_MEM: u64 = 1 << 30;
/// What the line counts an exec at that was never seen before, whose cap is
/// the default. Of 700 such jobs in four days of 2026-12 half stayed under
/// 0.7 GB and nine in ten under 2.6 GB, and they waited 45 hours for 16 GB
/// each. The cap stays the default, and `min_free` is there for the rest.
const UNSEEN_MEM: u64 = 4 << 30;
/// How long a `peers` subscription goes without a line.
const PEERS_REPEAT: Duration = Duration::from_secs(30);
/// Under this many cores a build is doing nothing: a test waiting on a
/// socket, a lock or a child that never comes. Its runner's own polling
/// and a container's idle bookkeeping stay well below it.
const STALL_CORES: f32 = 0.02;
/// The most one look at a build counts towards its quiet time, so a
/// machine that slept, or a daemon that was busy, adds no quiet it did not
/// see.
const STALL_STEP_SECS: f64 = 5.0;

/// How long a queued exec waits for its caller to come back (it reconnects
/// when the daemon restarts) before it is dropped.
const CALLER_GRACE: Duration = Duration::from_secs(10);
/// Ended runs kept in memory for their followers; older ones are read from
/// the history.
const KEEP_ENDED: usize = 200;

/// Ticks between two looks for what execs left that nobody will read.
const EXPIRE_EVERY: Duration = Duration::from_secs(6 * 3600);
const CONFIG_DEBOUNCE: Duration = Duration::from_millis(250);
const CONFIG_SETTLE: Duration = Duration::from_millis(300);
const CONFIG_POLL: Duration = Duration::from_secs(3);
/// The longest that one change after another puts off a look at the files:
/// something writes in a watched `scripts` folder all day.
const CONFIG_LIMIT: Duration = Duration::from_secs(5);
/// How often the files are looked at while inotify watches them, for what it
/// does not tell: a change from another machine on a network mount, a new repo
/// deep under a glob.
const CONFIG_LOOK: Duration = Duration::from_secs(60);
const IDLE_MAX_SLEEP: Duration = Duration::from_secs(60);
const BATTERY_EVERY: Duration = Duration::from_secs(60);
const HISTORY_SAVE_DELAY: Duration = Duration::from_secs(10);
const WORKER_THREADS: usize = 6;

const INSPECTION_OFF: &str = "Inspection is off. Add an [inspection] table with roots to config.toml.";

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
    crate::watch::wake_on_signal();
}

/// Bounded worker pool for short-lived blocking disk/git requests.
struct WorkerPool {
    tx: Sender<Box<dyn FnOnce() + Send>>,
}

impl WorkerPool {
    fn new(threads: usize) -> WorkerPool {
        let (tx, rx) = channel::<Box<dyn FnOnce() + Send>>();
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        for i in 0..threads {
            let rx = rx.clone();
            let _ = std::thread::Builder::new().name(format!("yard-work-{i}")).spawn(move || loop {
                let job = {
                    let Ok(guard) = rx.lock() else { break };
                    guard.recv()
                };
                match job {
                    Ok(job) => {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                    Err(_) => break,
                }
            });
        }
        WorkerPool { tx }
    }

    fn spawn(&self, f: impl FnOnce() + Send + 'static) {
        let _ = self.tx.send(Box::new(f));
    }
}

enum Msg {
    Client {
        req: Request,
        stream: Stream,
        /// Which connection asked, numbered as they come.
        conn: u64,
        /// The repository an `exec` came from, worked out off the event loop.
        from: Option<Box<ExecFrom>>,
    },
    /// A connection that followed a run closed.
    Closed(u64),
    ConfigChanged,
    Git(Vec<(PathBuf, Option<GitInfo>)>),
    /// The commit a run starts on, read before anything of it runs.
    Begin(u64, Option<GitRef>),
    /// The installed programs, for the Shelf.
    Tools(Vec<ShelfItem>),
    /// `yard mark`, with the commit it names.
    Mark {
        id: String,
        failed: Option<String>,
        git: Result<Option<GitRef>, String>,
        stream: Stream,
    },
    /// A watched timer's finished run, with its journal.
    Journal(Box<TimerRun>),
    /// Targets: commits each task's delivered one is behind its repo's head,
    /// from the refresh numbered first (a forced refresh can overtake an
    /// earlier one, whose older counts are then dropped).
    Behind(u64, Vec<(String, Option<u32>)>),
    /// Inspection: every repo's status from one sweep.
    InspectStatus(Vec<(PathBuf, Option<Status>)>),
    /// Inspection: one repo's history, read because its HEAD moved.
    InspectSignals(PathBuf, Signals),
    InspectHistoryDone,
    /// Inspection: an action finished in this repo; read it again.
    InspectActed(PathBuf),
    /// Every watched timer, as just read.
    Timers(Vec<TimerState>),
    /// A hook ran (`on_finish`, `on_missed`): `None` when it passed, else
    /// why not.
    Hook(&'static str, Option<String>),
    /// A run's picture was added to Lineside's shelf.
    ShotAdded(u64, RunShot),
    /// A failure notification returned its desktop notification ID.
    Notified {
        task: String,
        gen: u64,
        id: u32,
    },
    /// A place was reached, or why not.
    PlaceChecked(String, Result<crate::remote::Probe, String>),
    /// A probe was checked: the milliseconds it took, or why it failed.
    /// By the check it was, which its probe may not have any more.
    ProbeChecked(String, yard_core::probe::Check, Result<f64, String>),
    /// From a peer's link thread: its name, which dial, and what it said.
    Peer(String, u64, peers::PeerEvent),
    /// Local Roundhouse compact lamp view update (`None` when unreachable).
    #[cfg(unix)]
    Health(Option<serde_json::Value>),
    /// How busy a place's jobs are, or why it could not be asked.
    PlaceLoad(String, Result<crate::remote::Load, String>),
    Wake,
}

/// A watched timer's run that finished (log written and archived off-thread).
struct TimerRun {
    timer: TimerConfig,
    state: TimerState,
    outcome: Outcome,
    message: String,
    exited: f64,
    error: Option<ErrorHit>,
    archived_log: Option<String>,
}

struct SubInner {
    latest: Option<Arc<Vec<u8>>>,
    control: VecDeque<(Arc<Vec<u8>>, Option<SyncSender<bool>>)>,
    closed: bool,
}

struct SubSlot {
    inner: Mutex<SubInner>,
    cv: Condvar,
    dead: AtomicBool,
}

impl SubSlot {
    fn new() -> Arc<SubSlot> {
        Arc::new(SubSlot {
            inner: Mutex::new(SubInner { latest: None, control: VecDeque::new(), closed: false }),
            cv: Condvar::new(),
            dead: AtomicBool::new(false),
        })
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    fn push_latest(&self, frame: Arc<Vec<u8>>) -> bool {
        if self.is_dead() {
            return false;
        }
        let Ok(mut g) = self.inner.lock() else { return false };
        if g.closed {
            return false;
        }
        g.latest = Some(frame);
        self.cv.notify_one();
        true
    }

    fn close(&self) {
        self.dead.store(true, Ordering::Release);
        if let Ok(mut g) = self.inner.lock() {
            g.closed = true;
            g.latest = None;
            while let Some((_, a)) = g.control.pop_front() {
                if let Some(tx) = a {
                    let _ = tx.send(false);
                }
            }
        }
        self.cv.notify_all();
    }

    fn push_control(&self, frame: Arc<Vec<u8>>, ack: Option<SyncSender<bool>>) -> bool {
        if self.is_dead() {
            if let Some(tx) = ack {
                let _ = tx.send(false);
            }
            return false;
        }
        let Ok(mut g) = self.inner.lock() else {
            if let Some(tx) = ack {
                let _ = tx.send(false);
            }
            return false;
        };
        if g.closed {
            if let Some(tx) = ack {
                let _ = tx.send(false);
            }
            return false;
        }
        g.control.push_back((frame, ack));
        self.cv.notify_one();
        true
    }
}

struct Sub {
    kind: SubKind,
    slot: Arc<SubSlot>,
    last: Option<String>,
}

fn spawn_sub_writer(slot: Arc<SubSlot>, mut stream: Stream) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
    let _ = std::thread::Builder::new().name("yard-sub".into()).spawn(move || loop {
        enum Work {
            Control(Arc<Vec<u8>>, Option<SyncSender<bool>>),
            Latest(Arc<Vec<u8>>),
        }
        let work = {
            let Ok(mut g) = slot.inner.lock() else { break };
            loop {
                if let Some((frame, ack)) = g.control.pop_front() {
                    break Work::Control(frame, ack);
                }
                if let Some(frame) = g.latest.take() {
                    break Work::Latest(frame);
                }
                if g.closed {
                    return;
                }
                let Ok(ng) = slot.cv.wait(g) else { return };
                g = ng;
            }
        };
        let (frame, ack) = match work {
            Work::Control(f, a) => (f, a),
            Work::Latest(f) => (f, None),
        };
        let ok = stream.write_all(&frame).is_ok();
        if let Some(tx) = ack {
            let _ = tx.send(ok);
        }
        if !ok {
            slot.dead.store(true, Ordering::Release);
            if let Ok(mut g) = slot.inner.lock() {
                g.closed = true;
                g.latest = None;
                while let Some((_, a)) = g.control.pop_front() {
                    if let Some(tx) = a {
                        let _ = tx.send(false);
                    }
                }
            }
            return;
        }
    });
}

/// A connection that follows one run.
struct Follower {
    conn: u64,
    run: u64,
    stream: Stream,
    last: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum RunPhase {
    Build,
    Launch,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Pending {
    params: BTreeMap<String, String>,
    variant: Option<String>,
    clean: bool,
    /// Started by the task's schedule rather than by hand.
    scheduled: bool,
    /// The run id an exec was given when it was asked for.
    run: Option<u64>,
    /// Its caller follows it: without one it has no reason to start.
    followed: bool,
    /// The booking it keeps, which stays until the run is on its way.
    booked: Option<f64>,
    /// The place the main line gave it; none for here.
    place: Option<String>,
    /// Places it went to that could not be reached, and why.
    tried: Vec<String>,
    /// An exec from outside any repository: there is no commit to look for.
    #[serde(skip)]
    no_repo: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunRec {
    id: u64,
    /// [`RunSpec::tries`].
    #[serde(default)]
    tries: usize,
    task: String,
    phase: RunPhase,
    #[serde(default)]
    handle: Handle,
    /// Older run files named the unit here.
    #[serde(default, skip_serializing)]
    unit: String,
    started: f64,
    run_cmd: Option<String>,
    heavy: bool,
    build_secs: f64,
    had_steps: bool,
    #[serde(default)]
    stopping: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restart: Option<Pending>,
    /// On disk only: what the record of the run needs when it ends...
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    meta: Option<RunMeta>,
    /// ...and its task, which no manifest may have by then.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    def: Option<TaskDef>,
    #[serde(skip)]
    gone_since: Option<Instant>,
    /// Asked for and on its way: its commit is being read, no unit yet. What
    /// to ask for again should the daemon go before there is one.
    #[serde(skip)]
    starting: Option<Pending>,
    /// Written to `active.json` right before `sup.spawn` so a daemon killed
    /// mid-launch can tell whether the phase started (adopt it) or never
    /// launched (requeue from this `Pending`).
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "lenient")]
    launching: Option<Pending>,
    /// The place it runs on; none for here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<String>,
    /// When its runner was asked to stop it on its place.
    #[serde(skip)]
    stop_asked: Option<Instant>,
    /// It ran past its task's `timeout` and was killed: it fails, saying so.
    #[serde(default)]
    timed_out: bool,
}

/// `queue.json`: the main line's queue, for the daemon that comes next.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct QueueFile {
    queue: Vec<QueueRec>,
    /// Execs that left the queue without a run, which the history has no
    /// record of: their callers may still ask.
    #[serde(deserialize_with = "lenient")]
    cancelled: Option<Vec<RunView>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct QueueRec {
    task: String,
    #[serde(default)]
    pending: Pending,
    #[serde(default)]
    requested: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    def: Option<TaskDef>,
}

/// Reads what another version wrote: a value of a shape this one does not
/// know counts as none, and does not take the rest of the file with it.
fn lenient<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(d: D) -> Result<Option<T>, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).ok())
}

#[derive(Debug, Default)]
struct TaskRt {
    phase: Phase,
    since: f64,
    step: Option<StepInfo>,
    message: Option<String>,
    error: Option<ErrorHit>,
    run: Option<u64>,
    pending: Option<Pending>,
    mem: Option<u64>,
    cpu: Option<f32>,
    mem_hist: VecDeque<u64>,
    /// The last `CPU_WINDOW` CPU readings of the run in flight, in cores.
    cpu_hist: VecDeque<f32>,
    cpu_prev: Option<(u64, Instant)>,
    /// Seconds the build in flight has gone with no new output and no CPU,
    /// seconds with no new output regardless of CPU, when it was last looked
    /// at with its log's length then, and the active stall duration reported.
    quiet: f64,
    log_quiet: f64,
    quiet_seen: Option<(Instant, u64)>,
    /// It was called stalled, and its message says so.
    stalled: bool,
    stalled_for: f64,
    capture_offset: u64,
    /// When the current run was asked for (it may queue first).
    requested: Option<f64>,
    meta: Option<RunMeta>,
    /// Unix seconds when the schedule fires next.
    next_due: Option<f64>,
    /// The schedule text `next_due` was worked out for.
    planned: Option<String>,
    /// When the run was asked for that a slot found still going: the slots it
    /// keeps finding so are one gap.
    overlapped: Option<f64>,
    /// The place its run is on.
    place: Option<String>,
    /// Where its run went and why, for whoever follows it.
    note: Option<String>,
    /// What to say instead of its exit code when it fails (a place lost).
    why: Option<String>,
}

/// What the history needs to know about the run in flight.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct RunMeta {
    run: u64,
    requested: f64,
    started: f64,
    launch_started: Option<f64>,
    build_secs: f64,
    cur: Option<(usize, String, f64, u32)>,
    /// How many steps there are, once the runner said.
    total: usize,
    steps: Vec<StepTime>,
    peak: Option<u64>,
    /// The most cores the build has used, averaged over `CPU_WINDOW`.
    busiest: Option<f32>,
    mem_cap: Option<u64>,
    /// How `mem_cap` came about, when it was not asked for outright.
    mem_from: Option<String>,
    params: BTreeMap<String, String>,
    variant: Option<String>,
    git: Option<GitRef>,
    scheduled: bool,
    booked: Option<f64>,
    place: Option<String>,
    /// What a run that could not reach its place needs to queue again.
    followed: bool,
    tried: Vec<String>,
}

impl RunMeta {
    fn close_step(&mut self, t: f64) {
        if let Some((_, name, at, attempts)) = self.cur.take() {
            self.steps.push(StepTime { name, secs: (t - at).max(0.0), attempts });
        }
    }
}

impl TaskRt {
    fn set(&mut self, phase: Phase) {
        self.phase = phase;
        self.since = now();
    }
    fn clear_live(&mut self) {
        self.run = None;
        self.place = None;
        self.step = None;
        self.mem = None;
        self.cpu = None;
        self.cpu_prev = None;
        self.cpu_hist.clear();
        self.quiet = 0.0;
        self.log_quiet = 0.0;
        self.quiet_seen = None;
        self.stalled_for = 0.0;
        if std::mem::take(&mut self.stalled) {
            self.message = None;
        }
    }
}

pub struct Daemon {
    tx: Sender<Msg>,
    sup: Box<dyn Supervisor>,
    /// Where this daemon's own program is, asked while it surely still is
    /// there: an upgrade may replace the file under it.
    exe: PathBuf,
    shell: Vec<String>,
    cfg: Config,
    tasks: Vec<Arc<TaskDef>>,
    task_idx: HashMap<String, usize>,
    problems: Vec<Problem>,
    fp: manifest::Fingerprint,
    /// A change seen on a look, and when: loaded once it has stood for
    /// [`CONFIG_SETTLE`], so a file is not read while it is being written.
    settling: Option<(manifest::Fingerprint, Instant)>,
    /// What each file said when it last parsed.
    good: LastGood,
    /// Every file was read as it is: a task that is not known is gone.
    clean: bool,
    approvals: Approvals,
    /// Repo tasks whose schedule waits for approval, and why.
    unapproved: HashMap<String, &'static str>,
    rt: HashMap<String, TaskRt>,
    runs: BTreeMap<u64, RunRec>,
    runs_dirty: bool,
    next_run: u64,
    queue: VecDeque<String>,
    /// The queue file is behind.
    queue_dirty: bool,
    /// Heavy builds on the main line now, oldest first.
    mainline: Vec<String>,
    /// Main line runs that ended in the last hour, for the boards' timeline.
    line_runs: VecDeque<LineRun>,
    history: History,
    /// `state.json` is behind: written within seconds, or at once when what
    /// changed is someone's doing (a booking, a star) or a result.
    history_dirty: bool,
    history_urgent: bool,
    saver: Saver,
    notifier: Notifier,
    notify_gen: HashMap<String, u64>,
    next_notify_gen: u64,
    /// A `state.json` that could not be read at start.
    bad_state: Option<BadState>,
    subs: Vec<Sub>,
    followers: Vec<Follower>,
    /// Queued execs whose caller is gone, and since when.
    lost: HashMap<u64, Instant>,
    /// Runs that ended lately, newest last.
    ended: VecDeque<RunView>,
    board_visible: bool,
    pending_board: Option<(Event, Instant)>,
    board_spawned: Option<Instant>,
    git: HashMap<PathBuf, GitInfo>,
    /// Per task with a target: commits its delivered one is behind.
    behind: HashMap<String, Option<u32>>,
    /// Numbers each git refresh; `behind_from` is the newest one applied.
    git_gen: u64,
    behind_from: u64,
    git_at: Option<Instant>,
    git_busy: bool,
    /// The Shelf's programs, and when they were listed.
    shelf: Option<(Vec<ShelfItem>, Instant)>,
    ticks: u64,
    dirty: bool,
    dirty_sample: bool,
    snap_cache: Option<(Instant, Arc<Snapshot>, Arc<Vec<u8>>)>,
    history_rev: u64,
    regex_cache: HashMap<String, regex::Regex>,
    base_env: BTreeMap<String, String>,
    insp: Insp,
    /// Schedules have been planned once; catch-up only happens on that pass.
    planned: bool,
    /// The wall clock and the offset from UTC at the last tick.
    clock: (f64, i32),
    clock_checked: Instant,
    /// Watched timers from the config that are usable (valid, unique ids).
    watch: Vec<TimerConfig>,
    tstate: HashMap<String, TimerState>,
    /// Watched timers whose last run's journal is being read.
    journals: std::collections::HashSet<String>,
    timers_at: Option<Instant>,
    timers_busy: bool,
    /// Each hook's last failure, shown as a problem until one of it passes.
    hook_problems: BTreeMap<&'static str, String>,
    /// The read-only summary's listener, once `[summary]` asked for one.
    served: summary::Served,
    /// Places from the config that can be used, in the order they are filled.
    places: Vec<yard_core::config::PlaceConfig>,
    /// What is known of each: reached or not, and its jobs' load.
    pstate: HashMap<String, PlaceState>,
    /// Probes from the files in tasks.d, and where each stands.
    probes: Vec<yard_core::probe::ProbeDef>,
    prstate: BTreeMap<String, probes::ProbeState>,
    /// Each probe's last day of checks, hour by hour, and the clock hour
    /// they were last saved in.
    phours: BTreeMap<String, Vec<yard_core::summary::HourBucket>>,
    phours_saved: f64,
    /// The last probe changes, oldest first, for the summary.
    pchanges: Vec<yard_core::probe::Change>,
    /// Each task's last runs, read from History as it grows.
    recent: std::sync::Arc<std::sync::Mutex<summary::RecentRuns>>,
    /// Other machines' daemons, each with its link.
    peers: Vec<peers::Peer>,
    /// What this machine is called among them.
    machine: String,
    /// The main line's lanes on places: tasks on each, oldest first.
    lanes: BTreeMap<String, Vec<String>>,
    /// Lanes the last scheduling pass found full, for the boards.
    full: std::collections::HashSet<String>,
    /// What each lane said to each waiting job on that pass.
    waits: HashMap<String, Vec<String>>,
    /// Marks this daemon's containers on places.
    owner: String,
    /// This machine as a place: what it offers its peers' execs.
    serve: Option<yard_core::config::ServeConfig>,
    /// Served runs that ended killed for memory, for their senders to ask.
    served_oom: std::collections::HashSet<u64>,
    /// The runs that took a stage, newest last: (stage, task, run).
    served_runs: VecDeque<(String, String, u64)>,
    /// Tasks that left their manifest while they ran: gone once that run ends.
    leaving: HashSet<String>,
    /// Dials to peers so far. Never starts over, so that word from a link
    /// replaced by another is never taken for the new one's.
    peer_gen: u64,
    /// When a `peers` subscription last got a line.
    peers_said: Instant,
    /// Local Roundhouse compact lamp view, when `rh.sock` answers.
    health: Option<serde_json::Value>,
    /// Local host battery, read from Linux `/sys/class/power_supply`.
    battery: Option<yard_core::model::HostBattery>,
    battery_at: Option<Instant>,
    /// Handle updating the watched Roundhouse socket path on reload.
    rh_watch: roundhouse::RhWatch,
    /// Bounded worker pool for short-lived blocking client requests.
    workers: WorkerPool,
    /// Coalesced background saver for peer `copy.json` caches.
    copy_saver: peers::CopySaver,
    /// Filesystem watcher for config, overlays, manifests and scripts.
    cfg_watch: crate::watch::ConfigWatch,
    rearm_watch: bool,
    reload_at: Option<Instant>,
    /// The first change that has not been loaded yet.
    changed_at: Option<Instant>,
    /// When the files were last looked at.
    looked: Instant,
    next_expire: Instant,
    history_dirty_since: Option<Instant>,
    last_run_tick: Option<Instant>,
    last_tick: Instant,
}

/// The Inspection tab's state. Idle unless `[inspection]` is configured.
#[derive(Default)]
struct Insp {
    status: BTreeMap<PathBuf, Status>,
    /// History per repo dir, kept across restarts in `inspection.json`.
    cache: HashMap<String, Signals>,
    cache_dirty: bool,
    save_gen: u64,
    saved_gen: Arc<AtomicU64>,
    save_lock: Arc<Mutex<()>>,
    data: Option<InspectionData>,
    rev: u64,
    status_busy: bool,
    status_at: Option<Instant>,
    history_busy: bool,
    queue: Vec<PathBuf>,
    loaded: bool,
    last_assemble: Option<Instant>,
}

fn inspection_file() -> PathBuf {
    paths::state_dir().join("inspection.json")
}

pub fn run() -> Result<()> {
    std::fs::create_dir_all(paths::runs_dir())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(paths::runs_dir(), std::fs::Permissions::from_mode(0o700));
    }
    let listener = std::sync::Arc::new(Listener::bind()?);
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGHUP, on_signal as *const () as usize);
    }

    let (tx, rx) = channel::<Msg>();
    {
        let tx = tx.clone();
        let listener = listener.clone();
        std::thread::spawn(move || loop {
            let Ok(stream) = listener.accept() else { continue };
            no_inherit(&stream);
            let tx = tx.clone();
            let l = listener.clone();
            std::thread::spawn(move || handle_conn(stream, tx, &l));
        });
    }

    let mut d = Daemon::new(tx);
    d.load_probes();
    d.reload();
    d.adopt();
    d.seed_line();
    crate::runlog::keep_small_at(&paths::state_dir().join("hooks.log"), crate::runlog::HOOKS_MAX_BYTES, crate::runlog::HOOKS_KEEP_BYTES);
    eprintln!("switchyard: {} tasks, {} backend, {}", d.tasks.len(), d.sup.name(), yard_core::transport::endpoint().display());
    d.event_loop(rx);
    d.close_peers();
    d.save_probe_hours();
    d.begin_all();
    d.saver.save(&d.history);
    d.saver.finish();
    d.inspect_save_sync();
    d.save_runs();
    d.save_queue();
    listener.cleanup();
    Ok(())
}

/// Clears `HANDLE_FLAG_INHERIT` on a Windows client socket so child runs
/// (`yard __build`) spawned by the daemon cannot inherit it and keep the
/// connection open after the daemon exits or restarts.
#[cfg(windows)]
fn no_inherit(s: &Stream) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};
    unsafe {
        SetHandleInformation(s.as_raw_socket() as HANDLE, HANDLE_FLAG_INHERIT, 0);
    }
}

#[cfg(not(windows))]
fn no_inherit(_s: &Stream) {}

fn handle_conn(stream: Stream, tx: Sender<Msg>, listener: &Listener) {
    static CONNS: AtomicU64 = AtomicU64::new(1);
    let conn = CONNS.fetch_add(1, Ordering::Relaxed);
    let mut follows = false;
    let Ok(read_half) = stream.try_clone() else { return };
    no_inherit(&read_half);
    let mut reader = BufReader::new(read_half);
    if !listener.authorize(&mut reader) {
        return;
    }
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Request>(&line) {
            Ok(req) => {
                let sub = matches!(req, Request::Subscribe { .. });
                follows |= matches!(req, Request::Follow { .. } | Request::Exec { follow: true, .. } | Request::PeerRhWatch { .. });
                // Asks git and reads the repo's manifest, so not on the event loop.
                let from = match &req {
                    Request::Exec { dir, on, .. } => Some(Box::new(ExecFrom::of(Path::new(dir), on.as_deref() == Some(HERE)))),
                    _ => None,
                };
                let Ok(s) = stream.try_clone() else { break };
                no_inherit(&s);
                if tx.send(Msg::Client { req, stream: s, conn, from }).is_err() {
                    break;
                }
                if sub {
                    return;
                }
            }
            Err(e) => {
                let Ok(mut s) = stream.try_clone() else { break };
                no_inherit(&s);
                write_reply(&mut s, Reply::err(format!("bad request: {e}")));
            }
        }
    }
    if follows {
        let _ = tx.send(Msg::Closed(conn));
    }
}

/// Sends a reply, with the protocol version it speaks.
fn write_reply(stream: &mut Stream, r: Reply) -> bool {
    write_line(stream, &serde_json::to_string(&Reply { version: Some(VERSION), ..r }).unwrap_or_default())
}

fn write_line(stream: &mut Stream, line: &str) -> bool {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
    stream.write_all(line.as_bytes()).is_ok() && stream.write_all(b"\n").is_ok()
}

/// "2026-11-09 22:41:07" in local time.
pub fn local_time(secs: f64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(secs as i64, 0) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => t.format("%Y-%m-%d %H:%M:%S").to_string(),
        chrono::LocalResult::None => String::new(),
    }
}

/// A run's start as the first line of its log has it: that line is what tells
/// one run's log from another's, and two can start in the same second.
fn log_time(secs: f64) -> String {
    format!("{}.{:03}", local_time(secs), (secs.fract() * 1000.0) as u32)
}

/// How a hook is run.
struct Hook {
    /// Its key in `[hooks]`, as problems name it.
    name: &'static str,
    shell: Vec<String>,
    cmd: String,
    env: BTreeMap<String, String>,
    dir: PathBuf,
    /// Where its output is appended, under a `head` line.
    log: PathBuf,
    head: String,
    /// How long it may take.
    limit: Duration,
}

/// Runs a hook to its end. Returns why it failed, if it did.
fn run_hook_command(h: &Hook) -> Option<String> {
    let open = || std::fs::OpenOptions::new().create(true).append(true).open(&h.log);
    let mut log = open().ok()?;
    let _ = log.write_all(h.head.as_bytes());
    let (Ok(out), Ok(err)) = (open(), open()) else { return None };
    let mut c = crate::spec::shell_command(&h.shell, &h.cmd);
    c.envs(&h.env).current_dir(&h.dir).stdin(std::process::Stdio::null()).stdout(out).stderr(err);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    // A group of its own, so that what the shell started ends with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return Some(format!("hooks.{} could not start: {e}", h.name)),
    };
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() < h.limit => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                #[cfg(windows)]
                {
                    let mut k = Command::new("taskkill");
                    k.args(["/T", "/F", "/PID", &child.id().to_string()]);
                    k.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
                    let _ = k.status();
                }
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let log = paths::tilde(&h.log);
    match status {
        Some(s) if s.success() => None,
        Some(s) => Some(format!("hooks.{} failed ({s}); see {log}", h.name)),
        None => Some(format!("hooks.{} ran past a minute and was stopped; see {log}", h.name)),
    }
}

/// Memory that has to be available before a build may start beside others:
/// what is always kept free, its own cap, and what the ones running (what they
/// may come to use, use now) may still grow by.
fn share_needs(min_free: u64, cap: u64, running: &[(u64, u64)]) -> u64 {
    running.iter().fold(min_free.saturating_add(cap), |sum, (cap, used)| sum.saturating_add(cap.saturating_sub(*used)))
}

/// What a build may come to use: see `line_mem`.
fn expected_mem(cap: u64, seen: u64, known: Option<u64>, settled: bool) -> u64 {
    let headroom = |m: u64| m.saturating_add(m / 2).min(cap);
    match known {
        Some(known) => headroom(known.max(seen)),
        None if settled && seen > 0 => headroom(seen),
        None => cap,
    }
}

/// The memory a clean build of `secs` that nobody measured goes on record at:
/// none when it ran long enough that somebody should have.
fn brief_mem(secs: f64, placed: bool) -> Option<u64> {
    match secs {
        s if s < BRIEF_SECS => Some(BRIEF_MEM),
        s if placed && s < BRIEF_PLACE_SECS => Some(BRIEF_PLACE_MEM),
        _ => None,
    }
}

/// How long the command of a run on a place took, without getting its tree
/// and image there and its output back.
fn command_secs(steps: &[StepTime]) -> f64 {
    steps.iter().filter(|s| !matches!(s.name.as_str(), "sync" | "image" | "output")).map(|s| s.secs).sum()
}

/// A finished run as the main line saw it: a task that launches something
/// after its build gives the line back when the build ends.
fn line_run(r: &RunRecord) -> LineRun {
    let ended = if r.build_secs > 0.0 { (r.started + r.build_secs).min(r.ended) } else { r.ended };
    LineRun {
        task: r.task.clone(),
        label: r.label.clone(),
        place: r.place.clone(),
        asked: r.requested,
        started: r.started,
        ended,
        outcome: r.outcome,
        code: if r.outcome == Outcome::Failed { r.code } else { 0 },
        error: (r.outcome == Outcome::Failed).then(|| r.error.as_ref().map(|e| e.text.trim().to_string()).or(r.message.clone())).flatten(),
    }
}

/// The environment every task starts from: what a desktop program needs, out
/// of the daemon's own, and the config's PATH.
fn task_env(cfg: &Config, var: impl Fn(&str) -> Option<String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let pass = [
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "LANG",
        "LC_ALL",
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
        "XDG_SESSION_DESKTOP",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "ROADBED_SOCKET",
        "NIRI_SOCKET",
        "SWAYSOCK",
        "SSH_AUTH_SOCK",
        "SWITCHYARD_CONFIG_DIR",
        "SWITCHYARD_STATE_DIR",
        // Set only when this daemon is isolated, and then so are its tasks.
        "SWITCHYARD_RUNTIME_DIR",
    ];
    for k in pass.into_iter().chain(cfg.env_passthrough.iter().map(String::as_str)) {
        if let Some(v) = var(k) {
            env.insert(k.to_string(), v);
        }
    }
    let mut path: Vec<PathBuf> = cfg.path_prepend.iter().map(|p| paths::expand(p)).collect();
    if let Some(cur) = var("PATH") {
        for p in std::env::split_paths(&cur) {
            if !p.as_os_str().is_empty() && !path.contains(&p) {
                path.push(p);
            }
        }
    }
    if let Ok(joined) = std::env::join_paths(&path) {
        env.insert("PATH".into(), joined.to_string_lossy().to_string());
    }
    env
}

/// The feed's records, and the week's figures: those go by time, whatever the
/// number of records asked for.
fn history_data(id: Option<&str>, limit: usize) -> HistoryData {
    let offset = utc_offset() as i64;
    yard_core::history::set_local_offset(offset);
    let t = now();
    let (records, week) = crate::runlog::history_feed(id, limit, t);
    HistoryData { offset, days: yard_core::history::episodes(&records, t), week, records }
}

/// Seconds east of UTC.
fn utc_offset() -> i32 {
    use chrono::Offset;
    chrono::Local::now().offset().fix().local_minus_utc()
}

impl Daemon {
    /// A systemd timer this daemon only watches.
    fn watched(&self, id: &str) -> bool {
        self.watch.iter().any(|w| w.id() == id)
    }

    /// Where a task's live log is: a task's own, or a watched timer's.
    fn log_path(&self, id: &str) -> Option<PathBuf> {
        match self.def(id) {
            Some(d) => Some(d.log.clone()),
            None => self.watched(id).then(|| timer_log(id)),
        }
    }
}

/// Where a watched timer's last run's journal is written.
fn timer_log(id: &str) -> PathBuf {
    paths::state_dir().join("timers").join(format!("{}.log", manifest::unit_safe(id)))
}

/// Where a daemon's run ids start. They name systemd units, so two daemons (an
/// isolated one beside the installed one, parallel tests started in the same
/// millisecond) must not hand out the same ones: each takes a random block of
/// a thousand within its start millisecond. They grow across restarts and fit
/// a u64 until the year 2554. (Earlier versions took the milliseconds modulo
/// 10^11; those ids are all smaller than these.)
fn first_run_id(now: f64) -> u64 {
    (now * 1000.0) as u64 * 1_000_000 + (random_u64() % 1000) * 1000
}

fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    h.finish()
}

/// `random:u30` and friends become a number; anything else is literal.
fn resolve_value(v: &str) -> String {
    let bits = match v.strip_prefix("random") {
        Some("") => Some(30),
        Some(kind) => kind.strip_prefix(":u").and_then(|n| n.parse::<u32>().ok()),
        None => None,
    };
    let Some(bits) = bits.map(|b| b.clamp(1, 63)) else { return v.to_string() };
    (random_u64() & ((1u64 << bits) - 1)).to_string()
}

fn substitute(cmd: &str, params: &BTreeMap<String, String>) -> String {
    let mut out = cmd.to_string();
    for (k, v) in params {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

fn read_tail(path: &Path, max: u64) -> String {
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max {
        let _ = f.seek(SeekFrom::Start(len - max));
    }
    let cap = len.min(max) as usize;
    let mut buf = Vec::with_capacity(cap);
    let _ = f.read_to_end(&mut buf);
    String::from_utf8(buf).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

impl Daemon {
    fn new(tx: Sender<Msg>) -> Daemon {
        let good: LastGood = load_json(&good_file()).unwrap_or_default();
        let older = paths::state_file().exists();
        let (history, bad_state) = History::load(&paths::state_file());
        let cfg_watch = crate::watch::start(tx.clone(), || Msg::ConfigChanged, || Msg::Wake);
        let now_i = Instant::now();
        Daemon {
            tx: tx.clone(),
            sup: supervise::pick(),
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("yard")),
            shell: vec![],
            cfg: Config::default(),
            tasks: vec![],
            task_idx: HashMap::new(),
            problems: vec![],
            fp: vec![],
            settling: None,
            good,
            clean: false,
            approvals: Approvals::load(&paths::state_dir(), older || bad_state.is_some()),
            unapproved: HashMap::new(),
            rt: HashMap::new(),
            runs: BTreeMap::new(),
            runs_dirty: false,
            next_run: first_run_id(now()),
            queue: VecDeque::new(),
            queue_dirty: false,
            mainline: Vec::new(),
            line_runs: VecDeque::new(),
            history,
            history_dirty: false,
            history_urgent: false,
            saver: Saver::new(paths::state_file()),
            notifier: Notifier::new(tx.clone()),
            notify_gen: HashMap::new(),
            next_notify_gen: 0,
            bad_state,
            subs: vec![],
            followers: vec![],
            lost: HashMap::new(),
            ended: VecDeque::new(),
            board_visible: false,
            pending_board: None,
            board_spawned: None,
            git: HashMap::new(),
            behind: HashMap::new(),
            git_gen: 0,
            behind_from: 0,
            git_at: None,
            git_busy: false,
            shelf: None,
            ticks: 0,
            dirty: true,
            dirty_sample: false,
            snap_cache: None,
            // Not from 0: a viewer that keeps History by this number would take
            // another daemon's, or this one's after a restart, for the same.
            history_rev: now().max(0.0) as u64,
            regex_cache: HashMap::new(),
            base_env: BTreeMap::new(),
            insp: Insp::default(),
            planned: false,
            clock: (now(), utc_offset()),
            clock_checked: now_i,
            watch: vec![],
            tstate: HashMap::new(),
            journals: Default::default(),
            timers_at: None,
            timers_busy: false,
            hook_problems: BTreeMap::new(),
            served: Default::default(),
            places: vec![],
            pstate: HashMap::new(),
            probes: vec![],
            prstate: BTreeMap::new(),
            phours: BTreeMap::new(),
            phours_saved: 0.0,
            pchanges: vec![],
            recent: Default::default(),
            peers: vec![],
            machine: String::new(),
            lanes: BTreeMap::new(),
            full: Default::default(),
            waits: HashMap::new(),
            owner: crate::remote::owner(),
            serve: None,
            served_oom: Default::default(),
            served_runs: Default::default(),
            leaving: Default::default(),
            peer_gen: 0,
            peers_said: Instant::now(),
            health: None,
            battery: None,
            battery_at: None,
            rh_watch: roundhouse::RhWatch::default(),
            workers: WorkerPool::new(WORKER_THREADS),
            copy_saver: peers::CopySaver::default(),
            cfg_watch,
            rearm_watch: false,
            reload_at: None,
            changed_at: None,
            looked: Instant::now(),
            next_expire: now_i,
            history_dirty_since: None,
            last_run_tick: None,
            last_tick: now_i,
        }
    }

    fn next_deadline(&self) -> Duration {
        let now_i = Instant::now();
        let now_t = now();
        let mut best = IDLE_MAX_SLEEP;
        let consider_instant = |best: &mut Duration, at: Instant| {
            *best = (*best).min(at.saturating_duration_since(now_i));
        };
        let consider_wall = |best: &mut Duration, at: f64| {
            if at.is_finite() {
                let s = (at - now_t).clamp(0.0, IDLE_MAX_SLEEP.as_secs_f64());
                *best = (*best).min(Duration::from_secs_f64(s));
            }
        };
        if !self.runs.is_empty() || !self.queue.is_empty() {
            consider_instant(&mut best, self.last_run_tick.map_or(now_i, |t| t + Duration::from_secs(1)));
        }
        let flash = self.cfg.ok_flash as f64;
        for r in self.rt.values() {
            if r.phase == Phase::Ok {
                consider_wall(&mut best, r.since + flash);
            }
        }
        for at in self.lost.values() {
            consider_instant(&mut best, *at + CALLER_GRACE);
        }
        for def in &self.probes {
            if let Some(next) = self.probe_next(&def.id) {
                consider_wall(&mut best, next);
            }
        }
        for p in &self.peers {
            if !p.is_live() {
                consider_wall(&mut best, p.next_try());
            }
        }
        if self.subs.iter().any(|s| s.kind == SubKind::Peers) {
            consider_instant(&mut best, self.peers_said + PEERS_REPEAT);
        }
        for def in &self.tasks {
            if def.schedule.is_some() {
                if let Some(at) = self.rt.get(&def.id).and_then(|r| r.next_due) {
                    consider_wall(&mut best, at);
                }
            }
        }
        for l in self.history.later.values() {
            if l.at <= now_t && self.last_tick.elapsed() < Duration::from_secs(1) {
                consider_instant(&mut best, self.last_tick + Duration::from_secs(1));
            } else {
                consider_wall(&mut best, l.at);
            }
        }
        if !self.watch.is_empty() && !self.timers_busy {
            let busy = self.tstate.values().any(|s| s.active);
            let every = Duration::from_secs(if busy { 2 } else { 30 });
            consider_instant(&mut best, self.timers_at.map_or(now_i, |a| a + every));
        }
        if let Some(at) = self.reload_at {
            consider_instant(&mut best, at);
        } else if self.cfg_watch.is_active() {
            consider_instant(&mut best, self.looked + CONFIG_LOOK);
        } else {
            consider_instant(&mut best, self.last_tick + CONFIG_POLL);
        }
        if self.board_visible {
            if !self.git_busy {
                consider_instant(&mut best, self.git_at.map_or(now_i, |g| g + Duration::from_secs(30)));
            }
            if self.cfg.inspection.is_some() && !self.insp.status_busy {
                if let Some(at) = self.insp.status_at {
                    consider_instant(&mut best, at + Duration::from_secs(60));
                }
            }
        }
        consider_instant(&mut best, self.next_expire);
        if let Some(at) = self.battery_at {
            consider_instant(&mut best, at + BATTERY_EVERY);
        }
        if self.history_dirty {
            consider_instant(&mut best, self.history_dirty_since.map_or(now_i, |t| t + HISTORY_SAVE_DELAY));
        }
        best
    }

    fn dispatch_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Client { req, stream, conn, from } => self.handle(req, stream, conn, from.map(|f| *f)),
            Msg::Closed(conn) => self.unfollow(conn),
            Msg::ConfigChanged => {
                self.rearm_watch = true;
                let first = *self.changed_at.get_or_insert_with(Instant::now);
                if self.reload_at.is_none() || first.elapsed() < CONFIG_LIMIT {
                    self.reload_at = Some(Instant::now() + CONFIG_DEBOUNCE);
                }
            }
            Msg::Git(r) => {
                self.git_busy = false;
                for (dir, info) in r {
                    match info {
                        Some(g) => {
                            self.git.insert(dir, g);
                        }
                        None => {
                            self.git.remove(&dir);
                        }
                    }
                }
                self.dirty = true;
            }
            Msg::Begin(run, git) => self.begin(run, git),
            Msg::Mark { id, failed, git, mut stream } => {
                let reply = self.mark(&id, failed, git);
                write_reply(&mut stream, reply);
            }
            Msg::Tools(tools) => self.shelf = Some((tools, Instant::now())),
            Msg::Journal(r) => {
                self.journals.remove(&r.timer.id());
                self.timer_finished(*r);
            }
            Msg::Behind(gen, r) => {
                if gen >= self.behind_from {
                    self.behind_from = gen;
                    self.behind = r.into_iter().collect();
                    self.dirty = true;
                }
            }
            Msg::InspectStatus(r) => self.inspect_status(r),
            Msg::InspectSignals(dir, sig) => {
                self.insp.cache.insert(dir.to_string_lossy().to_string(), sig);
                self.insp.cache_dirty = true;
                if !self.insp.history_busy || self.insp.last_assemble.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
                    self.inspect_assemble();
                }
            }
            Msg::InspectHistoryDone => {
                self.insp.history_busy = false;
                self.inspect_save();
                self.inspect_history();
                self.inspect_assemble();
            }
            Msg::Hook(name, p) => {
                let changed = match p {
                    Some(p) => self.hook_problems.insert(name, p.clone()).as_ref() != Some(&p),
                    None => self.hook_problems.remove(name).is_some(),
                };
                self.dirty |= changed;
            }
            Msg::ShotAdded(_run, _shot) => {
                self.history_rev += 1;
                self.dirty = true;
            }
            Msg::Notified { task, gen, id } => {
                if self.notify_gen.get(&task) == Some(&gen) && self.history.tasks.get(&task).is_some_and(|h| h.failed.is_some()) {
                    let h = self.history.task(&task);
                    if h.notify_id != Some(id) {
                        h.notify_id = Some(id);
                        self.history_urgent = true;
                    }
                }
            }
            Msg::Timers(states) => {
                self.timers_busy = false;
                self.apply_timers(states);
            }
            Msg::InspectActed(dir) => {
                self.insp.cache.remove(&dir.to_string_lossy().to_string());
                self.inspect_refresh(true);
            }
            Msg::PlaceChecked(name, r) => self.place_checked(&name, r),
            Msg::ProbeChecked(id, check, r) => self.probe_checked(&id, &check, r),
            Msg::Peer(name, gen, ev) => self.peer_event(&name, gen, ev),
            #[cfg(unix)]
            Msg::Health(h) => self.health_event(h),
            Msg::PlaceLoad(name, r) => self.place_load(&name, r),
            Msg::Wake => {}
        }
    }

    fn event_loop(&mut self, rx: Receiver<Msg>) {
        self.rh_watch.start(self.tx.clone());
        self.tick();
        self.flush();
        while !SHUTDOWN.load(Ordering::SeqCst) {
            let wait = self.next_deadline();
            if wait.is_zero() {
                self.tick();
                self.flush();
                continue;
            }
            match rx.recv_timeout(wait) {
                Ok(msg) => {
                    self.dispatch_msg(msg);
                    while !SHUTDOWN.load(Ordering::SeqCst) {
                        match rx.try_recv() {
                            Ok(m) => self.dispatch_msg(m),
                            Err(_) => break,
                        }
                    }
                    if self.next_deadline().is_zero() {
                        self.tick();
                    }
                    self.flush();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    self.tick();
                    self.flush();
                }
                Err(_) => break,
            }
        }
    }

    // ----------------------------------------------------------- loading

    /// Loads what changed, once it has stopped changing.
    fn reload_changed(&mut self) {
        let fp = manifest::fingerprint(&self.cfg);
        self.looked = Instant::now();
        if fp == self.fp {
            self.settling = None;
            self.changed_at = None;
            return;
        }
        // Something that saves in a `scripts` folder all day changes its time
        // each time: after a while only what is read whole has to stand still.
        let long = self.changed_at.get_or_insert(self.looked).elapsed() >= CONFIG_LIMIT;
        let whole =
            |fp: &manifest::Fingerprint| fp.iter().filter(|(p, _)| p.extension().is_some_and(|e| e == "toml")).cloned().collect::<Vec<_>>();
        match &self.settling {
            Some((was, since)) if *was == fp || (long && whole(was) == whole(&fp)) => {
                if since.elapsed() >= CONFIG_SETTLE {
                    self.reload();
                }
            }
            _ => self.settling = Some((fp, self.looked)),
        }
    }

    fn set_tasks(&mut self, tasks: Vec<TaskDef>) {
        self.tasks = tasks.into_iter().map(Arc::new).collect();
        self.rebuild_task_idx();
    }

    fn push_task(&mut self, def: TaskDef) {
        let idx = self.tasks.len();
        self.task_idx.insert(def.id.clone(), idx);
        self.tasks.push(Arc::new(def));
    }

    fn remove_task(&mut self, id: &str) {
        if let Some(idx) = self.task_idx.remove(id) {
            self.tasks.swap_remove(idx);
            if idx < self.tasks.len() {
                let moved = self.tasks[idx].id.clone();
                self.task_idx.insert(moved, idx);
            }
        }
    }

    fn rebuild_task_idx(&mut self) {
        self.task_idx.clear();
        self.task_idx.reserve(self.tasks.len());
        for (i, t) in self.tasks.iter().enumerate() {
            self.task_idx.insert(t.id.clone(), i);
        }
    }

    fn mark_history_dirty(&mut self) {
        self.history_dirty = true;
        self.history_dirty_since.get_or_insert_with(Instant::now);
    }

    fn cached_regex(&mut self, pattern: &str) -> Option<regex::Regex> {
        if let Some(re) = self.regex_cache.get(pattern) {
            return Some(re.clone());
        }
        let re = regex::Regex::new(pattern).ok()?;
        self.regex_cache.insert(pattern.to_string(), re.clone());
        Some(re)
    }

    fn reload(&mut self) {
        let (cfg, cfg_problems, known) = Config::load_good(&mut self.good);
        self.settling = None;
        self.changed_at = None;
        self.looked = Instant::now();
        self.fp = manifest::fingerprint(&cfg);
        let inspection_changed = self.cfg.inspection != cfg.inspection;
        self.cfg = cfg;
        self.regex_cache.clear();
        if inspection_changed {
            let cache = std::mem::take(&mut self.insp.cache);
            let save_gen = self.insp.save_gen;
            let saved_gen = self.insp.saved_gen.clone();
            let save_lock = self.insp.save_lock.clone();
            self.insp = Insp { cache, save_gen, saved_gen, save_lock, ..Default::default() };
            self.insp.loaded = !self.insp.cache.is_empty();
        }
        let found = manifest::discover(&self.cfg, &mut self.good);
        self.clean = known && cfg_problems.is_empty() && found.clean;
        if self.good.take_changed() {
            let _ = std::fs::create_dir_all(paths::state_dir());
            save_json(&good_file(), &self.good);
        }
        let mut tasks = found.tasks;
        let present: HashSet<String> = tasks.iter().map(|n| n.id.clone()).collect();
        // A task that disappears while it runs stays until it finishes, and
        // its schedule goes at once: nothing starts it again.
        self.leaving.clear();
        for t in &self.tasks {
            let active = self.rt.get(&t.id).is_some_and(|r| r.phase.active());
            if active && !present.contains(&t.id) {
                let exec = t.origin == manifest::Origin::Exec;
                if !exec {
                    self.leaving.insert(t.id.clone());
                }
                tasks.push(TaskDef { schedule: if exec { t.schedule.clone() } else { None }, ..(**t).clone() });
            }
        }
        self.set_tasks(tasks);
        self.problems = cfg_problems;
        self.problems.extend(found.problems);
        if let Some(i) = &self.cfg.inspection {
            let file = paths::tilde(&paths::config_file());
            self.problems.extend(i.problems().into_iter().map(|message| Problem { file: file.clone(), message }));
        }
        self.watch = self.usable_timers();
        self.reload_places();
        self.reload_probes(found.probes);
        self.reload_summary();
        self.reload_roundhouse();
        self.reload_peers();
        // A new tile starts as the last one of its name was left: red, if so.
        let watched: HashSet<String> = self.watch.iter().map(|w| w.id()).collect();
        let ids: HashSet<String> = self.tasks.iter().map(|t| t.id.clone()).chain(watched.iter().cloned()).collect();
        for id in &ids {
            if !self.rt.contains_key(id) {
                self.rest(id);
            }
        }
        self.tstate.retain(|k, _| watched.contains(k));
        self.timers_at = None;
        self.rt.retain(|k, _| ids.contains(k));
        self.queue.retain(|k| ids.contains(k));
        self.queue_dirty = true;
        // No config file says nothing about which repos there are (one is being
        // put back, say), so it does not end the first start.
        if known && (!self.approvals.upgrading() || paths::config_file().exists()) {
            self.approvals.take_over(self.tasks.iter().map(Arc::as_ref), &found.broken, &self.cfg.shell, now());
        }
        self.review();
        self.plan(!self.planned);
        self.planned = true;
        self.base_env = task_env(&self.cfg, |k| std::env::var(k).ok());
        crate::remote::set_env(self.base_env.clone());
        self.shell = if self.cfg.shell.is_empty() { supervise::default_shell() } else { self.cfg.shell.clone() };
        self.shelf = None;
        self.cfg_watch.update(&self.cfg);
        self.rearm_watch = false;
        self.reload_at = (!self.cfg_watch.is_active()).then(|| Instant::now() + CONFIG_POLL);
        self.dirty = true;
    }

    /// Which schedules wait for approval.
    fn review(&mut self) {
        let pending = |t: &Arc<TaskDef>| Some((t.id.clone(), self.approvals.pending(t, &self.cfg.shell)?));
        self.unapproved = self.tasks.iter().filter_map(pending).collect();
    }

    fn approve(&mut self, id: &str) -> Reply {
        let Some(def) = self.def_arc(id) else {
            return Reply::err(format!("no task named \"{id}\""));
        };
        if !self.unapproved.contains_key(id) {
            return Reply::err(format!("{id} has no schedule that waits for approval"));
        }
        if let Err(e) = self.approvals.approve(&def, &self.cfg.shell, now()) {
            return Reply::err(format!("could not write the approval: {e}"));
        }
        self.review();
        // What it missed meanwhile was for want of this.
        self.made_up(id);
        self.history_urgent = true;
        self.dirty = true;
        let next = self.rt(id).next_due.map(|n| format!(", next {}", yard_core::schedule::next_label(n, now()))).unwrap_or_default();
        Reply::msg(format!("approved: {id} runs {}{next}", def.schedule.as_ref().map(|s| s.text()).unwrap_or_default()))
    }

    fn def(&self, id: &str) -> Option<&TaskDef> {
        let &idx = self.task_idx.get(id)?;
        self.tasks.get(idx).map(Arc::as_ref)
    }

    fn def_arc(&self, id: &str) -> Option<Arc<TaskDef>> {
        let &idx = self.task_idx.get(id)?;
        self.tasks.get(idx).cloned()
    }

    /// What a task's durations, CPU use and last result are kept under.
    fn stats_of(&self, id: &str) -> String {
        self.def(id).map(|d| d.stats_id()).unwrap_or(id).to_string()
    }

    /// The memory a heavy job asks for, which is its cap and what the main
    /// line counts it at: its `--mem` or manifest `mem`; for an exec without
    /// one, what History learned of it (`history::learn_mem`); else
    /// `[mainline] mem`.
    fn mem_ask(&self, def: &TaskDef) -> (u64, MemFrom) {
        let default = self.cfg.mainline.mem_bytes();
        match def.mem {
            Some(m) => (m, MemFrom::Asked),
            None if def.origin == manifest::Origin::Exec => self.history.mem_ask(def.stats_id(), default),
            None => (default, MemFrom::Default),
        }
    }

    /// What the line takes `def` to need when it looks for room: what it asks
    /// for, or less for an exec nobody has seen yet.
    fn mem_need(&self, def: &TaskDef) -> u64 {
        match self.mem_ask(def) {
            (cap, MemFrom::Default) if def.origin == manifest::Origin::Exec => cap.min(UNSEEN_MEM),
            (ask, _) => ask,
        }
    }

    /// What a task is while nothing of it runs: red for a failure nobody has
    /// acknowledged, idle otherwise.
    fn rest(&mut self, id: &str) {
        let failed = self.history.tasks.get(id).and_then(|h| h.failed.clone());
        let r = self.rt(id);
        match failed {
            Some(f) => {
                r.phase = Phase::Failed;
                r.since = f.at;
                r.message = f.message;
                r.error = f.error;
            }
            None => {
                r.set(Phase::Idle);
                r.message = None;
            }
        }
    }

    /// Lights a task's lamp red. An exec has none: whoever ran it has its
    /// exit code, and it leaves the board.
    fn light(&mut self, id: &str, at: f64, message: Option<String>, error: Option<ErrorHit>) {
        let f = Failure { at, message, error };
        if self.def(id).is_some_and(|d| d.origin == manifest::Origin::Exec) {
            let r = self.rt(id);
            r.set(Phase::Failed);
            r.message = f.message;
            r.error = f.error;
            return;
        }
        self.history.task(id).failed = Some(f);
        self.history_urgent = true;
        self.rest(id);
    }

    /// A run finished, however: what its schedule missed before is made up for.
    fn made_up(&mut self, id: &str) {
        if let Some(h) = self.history.tasks.get_mut(id) {
            h.missed = None;
        }
    }

    fn notify_failure(&mut self, id: &str, title: String, body: String) {
        self.next_notify_gen += 1;
        let gen = self.next_notify_gen;
        self.notify_gen.insert(id.to_string(), gen);
        let replace = self.history.tasks.get(id).and_then(|h| h.notify_id);
        self.notifier.send(id.to_string(), gen, title, body, replace);
    }

    fn clear_failure_notification(&mut self, id: &str, persisted: Option<u32>) {
        let in_flight = self.notify_gen.remove(id).is_some();
        if in_flight || persisted.is_some() {
            self.notifier.close(id.to_string(), persisted);
        }
    }

    /// Forgets a task's failure: it passed, or someone acknowledged it. True
    /// when there was one.
    fn settle(&mut self, id: &str) -> bool {
        let (was, nid) = match self.history.tasks.get_mut(id) {
            Some(h) => (h.failed.take().is_some(), h.notify_id.take()),
            None => (false, None),
        };
        self.history_urgent |= was || nid.is_some();
        self.clear_failure_notification(id, nid);
        was
    }

    fn rt(&mut self, id: &str) -> &mut TaskRt {
        self.rt.entry(id.to_string()).or_default()
    }

    // ----------------------------------------------------------- requests

    fn handle(&mut self, req: Request, mut stream: Stream, conn: u64, from: Option<ExecFrom>) {
        if self.send_to_peer(&req, &mut stream) {
            return;
        }
        let reply = match req {
            Request::Ping => Reply::msg(format!("switchyard {}", env!("CARGO_PKG_VERSION"))),
            Request::Status => Reply { ok: true, aggregate: Some(self.bar_aggregate()), ..Default::default() },
            Request::Snapshot => {
                let (snap, _) = self.cached_snapshot(false);
                Reply { ok: true, snapshot: Some(Box::new((*snap).clone())), ..Default::default() }
            }
            Request::Summary { here } => {
                self.answer_summary(here, stream);
                return;
            }
            Request::Subscribe { kind } => {
                self.subscribe(kind, stream);
                return;
            }
            Request::Run { id, params, variant, clean, confirm } => {
                let p = Pending { params, variant, clean, ..Default::default() };
                match self.unconfirmed(&id, &p, confirm.as_deref(), self.stop_guard(&id)) {
                    Some(why) => Reply::err(why),
                    None => self.request_run(&id, p),
                }
            }
            Request::RunAt { id, at, params, variant, clean, confirm } => {
                let p = Pending { params, variant, clean, ..Default::default() };
                match self.unconfirmed(&id, &p, confirm.as_deref(), Confirm::None) {
                    Some(why) => Reply::err(why),
                    None => self.run_at(&id, Later { at, params: p.params, variant: p.variant, clean }),
                }
            }
            Request::Stop { id, confirm } => match self.stop_guard(&id) {
                Confirm::None => self.stop(&id),
                _ if confirm.as_deref() == Some(id.as_str()) => self.stop(&id),
                c => Reply::err(format!(
                    "{id} is guarded (confirm = \"{}\"), and so is stopping it: use the board or `yard stop {id}` in a terminal",
                    c.as_str()
                )),
            },
            Request::StopRun { run } => match self.task_of(run) {
                Some(id) => self.stop(&id),
                None => Reply::msg(format!("run {run} is not going")),
            },
            Request::Unqueue { run } => match self.task_of(run) {
                Some(id) if matches!(self.rt(&id).phase, Phase::Queued | Phase::Waiting) => self.stop(&id),
                Some(_) => Reply::err(format!("run {run} started")),
                None => Reply::err(format!("run {run} is not going")),
            },
            Request::Follow { run } => {
                self.follow(run, stream, conn);
                return;
            }
            Request::Ack { phase, id } => self.ack(phase, id.as_deref()),
            Request::Toggle { anchor } => self.board_event(Event::Toggle { anchor }),
            Request::Show { anchor } => self.board_event(Event::Show { anchor }),
            Request::Hide => self.board_event(Event::Hide),
            Request::BoardVisible { visible } => {
                let was = self.board_visible;
                self.board_visible = visible;
                if visible {
                    if !was {
                        let (_, frame) = self.cached_snapshot(false);
                        self.subs.retain(|s| if s.kind == SubKind::Board { s.slot.push_latest(frame.clone()) } else { !s.slot.is_dead() });
                        if !self.subs.iter().any(|s| s.kind == SubKind::Board) {
                            self.board_visible = false;
                        }
                    }
                    self.refresh_git(false);
                }
                Reply::ok()
            }
            Request::History { id, limit } => {
                // Weeks of runs to read: off the event loop, on the bounded pool.
                self.workers.spawn(move || {
                    let h = history_data(id.as_deref(), limit.unwrap_or(crate::runlog::FEED));
                    write_reply(&mut stream, Reply { ok: true, history: Some(Box::new(h)), ..Default::default() });
                });
                return;
            }
            Request::Runs { after, limit } => {
                self.workers.spawn(move || {
                    let runs = crate::runlog::read_after(after, limit.unwrap_or(crate::runlog::RUNS_MAX).min(crate::runlog::RUNS_MAX));
                    write_reply(&mut stream, Reply { ok: true, runs: Some(runs), ..Default::default() });
                });
                return;
            }
            Request::Log { id, run, from } => {
                let (live, logs) = (self.log_path(&id), self.cfg.log_dir());
                self.workers.spawn(move || {
                    // A past run's own copy, when its record is this task's.
                    // An exec is no task any more once it has ended, and who
                    // follows it has yet to read its end: its last run's.
                    let past = |r: Option<RunRecord>, none: String| r.map(|r| r.log.map(PathBuf::from)).ok_or(none);
                    let path = match (run, live) {
                        (None, Some(live)) => Ok(Some(live)),
                        (None, None) => {
                            let last = crate::runlog::read(Some(&id), 1).pop();
                            // The log itself while it is there: a long one's
                            // copy has lost its start, and reads as another.
                            let own = last.as_ref().map(|r| manifest::exec_log(&logs, &id, r.run)).filter(|p| p.is_file());
                            own.map(|p| Ok(Some(p))).unwrap_or_else(|| past(last, format!("no task named \"{id}\"")))
                        }
                        (Some(run), _) => {
                            past(crate::runlog::find(run).filter(|r| r.task == id), format!("{id} has no run {run} in History"))
                        }
                    };
                    let path = match path {
                        Ok(p) => p,
                        Err(why) => {
                            write_reply(&mut stream, Reply::err(why));
                            return;
                        }
                    };
                    let reply = match path.and_then(|p| yard_core::logtail::chunk(&p, from)) {
                        Some(c) => Reply { ok: true, log: Some(c), ..Default::default() },
                        None => Reply {
                            ok: true,
                            log: Some(Default::default()),
                            message: Some(format!("{id} has no log yet")),
                            ..Default::default()
                        },
                    };
                    write_reply(&mut stream, reply);
                });
                return;
            }
            Request::Shelf => {
                self.shelf_data(stream);
                return;
            }
            Request::Reload => {
                self.reload();
                Reply::msg(format!("{} tasks, {} problems", self.tasks.len(), self.problems.len()))
            }
            Request::Approve { id } => self.approve(&id),
            Request::Star { id, param, value, starred } => {
                self.history.star(&id, &param, &value, starred, now());
                self.history_urgent = true;
                self.dirty = true;
                Reply::ok()
            }
            Request::Shelve { id, shelved } => {
                self.history.shelved.insert(id, shelved);
                self.history_urgent = true;
                self.dirty = true;
                Reply::ok()
            }
            Request::Touch { id } => {
                self.history.record_start(&id, now());
                self.mark_history_dirty();
                self.dirty = true;
                Reply::ok()
            }
            Request::Open { what, id, file, line, tool, dir } => self.open(what, id, file, line, tool, dir),
            Request::Inspection => match self.inspection_reply(None) {
                Ok(d) => Reply { ok: true, inspection: Some(Box::new(d)), ..Default::default() },
                Err(e) => Reply::err(e),
            },
            Request::Inspect { dir } => match self.inspection_reply(Some(&dir)) {
                Ok(d) => Reply { ok: true, inspection: Some(Box::new(d)), ..Default::default() },
                Err(e) => Reply::err(e),
            },
            Request::InspectRefresh => {
                if self.cfg.inspection.is_none() {
                    Reply::err(INSPECTION_OFF)
                } else {
                    // Forget the history so every repo is read again.
                    for sig in self.insp.cache.values_mut() {
                        sig.head.clear();
                    }
                    self.inspect_refresh(true);
                    Reply::msg("Reading every repo again")
                }
            }
            Request::InspectAct { dir, action } => {
                let known = self.insp.data.as_ref().is_some_and(|d| d.repos.iter().any(|r| r.dir == dir));
                if self.cfg.inspection.is_none() || !known {
                    let r = Reply::err(if self.cfg.inspection.is_none() {
                        INSPECTION_OFF.to_string()
                    } else {
                        format!("{dir} is not a repo on the Inspection tab")
                    });
                    write_reply(&mut stream, r);
                    return;
                }
                let tx = self.tx.clone();
                self.workers.spawn(move || {
                    let path = PathBuf::from(&dir);
                    let r = match crate::inspect::act(&path, action) {
                        Ok(m) => Reply::msg(m),
                        Err(e) => Reply::err(e),
                    };
                    write_reply(&mut stream, r);
                    let _ = tx.send(Msg::InspectActed(path));
                });
                return;
            }
            Request::Progress { run, index, total, name, attempt } => {
                if let Some(rec) = self.runs.get(&run) {
                    let task = rec.task.clone();
                    let r = self.rt(&task);
                    if let Some(m) = r.meta.as_mut() {
                        let t = now();
                        m.total = total;
                        match m.cur.as_mut() {
                            Some(c) if c.0 == index => c.3 = attempt,
                            _ => {
                                m.close_step(t);
                                m.cur = Some((index, name.clone(), t, attempt));
                            }
                        }
                    }
                    r.step = Some(StepInfo { index, total, name, attempt });
                    self.dirty = true;
                    self.runs_dirty = true;
                    self.save_runs();
                }
                Reply::ok()
            }
            Request::ServeExec { job } => self.serve_exec(*job),
            Request::ServeFind { stage } => self.serve_find(&stage),
            Request::ServePoll { run, offset } => {
                self.serve_poll(run, offset, stream);
                return;
            }
            Request::Finished { run, phase: _, code, oom, down, again } => {
                self.finished(run, code, oom, down.map(|d| (d, again)));
                Reply::ok()
            }
            Request::Mark { id, commit, failed } => match self.def(&id).map(|d| d.dir.clone()) {
                None => Reply::err(format!("no task called {id}")),
                Some(dir) => {
                    // Asks git, so not on the event loop.
                    let tx = self.tx.clone();
                    std::thread::spawn(move || {
                        let git = marked_commit(&dir, commit.as_deref());
                        let _ = tx.send(Msg::Mark { id, failed, git, stream });
                    });
                    return;
                }
            },
            req @ Request::Exec { .. } => {
                let follow = matches!(req, Request::Exec { follow: true, .. });
                let r = self.exec(req, from);
                if let (true, Some(run)) = (follow && r.ok, r.run) {
                    // Once its caller knows the run, a daemon that dies knows it too.
                    if self.queue_dirty {
                        self.save_queue();
                    }
                    if write_reply(&mut stream, r) {
                        self.schedule();
                        self.follow(run, stream, conn);
                    } else {
                        self.lost_caller(run);
                    }
                    return;
                }
                r
            }
            Request::RhCall { .. } | Request::RhWatch { .. } => Reply::err("rh_call and rh_watch are link commands"),
            Request::PeerRhCall { peer, req } => {
                self.peer_rh_call(&peer, req, stream);
                return;
            }
            Request::PeerRhWatch { peer } => {
                self.peer_rh_watch(&peer, conn, stream);
                return;
            }
            Request::Shutdown => {
                SHUTDOWN.store(true, Ordering::SeqCst);
                Reply::msg("shutting down")
            }
        };
        write_reply(&mut stream, reply);
    }

    // ----------------------------------------------------------- following

    /// The task a queued or running run belongs to.
    fn task_of(&self, run: u64) -> Option<String> {
        self.rt
            .iter()
            .find(|(_, r)| r.phase.active() && (r.run == Some(run) || r.pending.as_ref().is_some_and(|p| p.run == Some(run))))
            .map(|(id, _)| id.clone())
    }

    /// A run as its follower sees it: live, or just ended.
    fn live_view(&self, run: u64) -> Option<RunView> {
        if let Some(v) = self.ended.iter().rev().find(|v| v.run == run) {
            return Some(v.clone());
        }
        let id = self.task_of(run)?;
        let r = self.rt.get(&id)?;
        let message = match r.phase {
            Phase::Queued => Some(self.queued_why(&id)),
            Phase::Waiting => r.message.clone(),
            Phase::Building => r.note.clone(),
            _ => None,
        };
        let log = self.def(&id).map(|d| d.log.to_string_lossy().to_string()).unwrap_or_default();
        Some(RunView { run, task: id, phase: r.phase, message, log, ended: None })
    }

    fn follow(&mut self, run: u64, mut stream: Stream, conn: u64) {
        let Some(view) = self.live_view(run) else {
            self.workers.spawn(move || {
                let Some(rec) = crate::runlog::find(run) else {
                    write_reply(&mut stream, Reply::err(format!("no run {run}")));
                    return;
                };
                let view = RunView {
                    run,
                    task: rec.task,
                    phase: Phase::Idle,
                    message: None,
                    log: rec.log.clone().unwrap_or_default(),
                    ended: Some(RunEnd { outcome: rec.outcome, code: rec.code, message: rec.message, log: rec.log }),
                };
                let last = serde_json::to_string(&RunEvent::Run(Box::new(view))).unwrap_or_default();
                let _ = write_line(&mut stream, &last);
            });
            return;
        };
        let over = view.ended.is_some();
        let last = serde_json::to_string(&RunEvent::Run(Box::new(view))).unwrap_or_default();
        if write_line(&mut stream, &last) && !over {
            let returned = self.lost.remove(&run).is_some();
            self.followers.push(Follower { conn, run, stream, last });
            if returned {
                self.schedule();
            }
        } else if !over {
            // Its caller went away before it was answered.
            self.lost_caller(run);
        }
    }

    /// A follower's connection closed. A run that still waits for the line
    /// gets a moment for its caller to come back.
    fn unfollow(&mut self, conn: u64) {
        let gone: Vec<u64> = self.followers.iter().filter(|f| f.conn == conn).map(|f| f.run).collect();
        self.followers.retain(|f| f.conn != conn);
        for run in gone {
            self.lost_caller(run);
        }
        self.unwatch_peer_rh(conn);
    }

    fn lost_caller(&mut self, run: u64) {
        let followed = self.rt.values().any(|r| {
            r.phase.active()
                && (r.pending.as_ref().is_some_and(|p| p.run == Some(run) && p.followed)
                    || r.meta.as_ref().is_some_and(|m| m.run == run && m.followed))
        });
        let already_stopping = self.runs.get(&run).is_some_and(|r| r.stopping || r.timed_out);
        if followed && !already_stopping && !self.followers.iter().any(|f| f.run == run) {
            self.lost.entry(run).or_insert_with(Instant::now);
        }
    }

    /// Drops queued execs and stops running execs whose caller has been gone
    /// too long.
    fn drop_orphans(&mut self) {
        let due: Vec<u64> = self.lost.iter().filter(|(_, at)| at.elapsed() >= CALLER_GRACE).map(|(r, _)| *r).collect();
        for run in due {
            self.lost.remove(&run);
            if self.followers.iter().any(|f| f.run == run) {
                continue;
            }
            let Some(id) = self.task_of(run) else { continue };
            let phase = self.rt(&id).phase;
            match phase {
                Phase::Queued | Phase::Waiting => {
                    eprintln!("switchyard: {id}: dropped from the queue, its caller is gone");
                    let _ = self.stop(&id);
                }
                Phase::Building | Phase::Running if self.runs.get(&run).is_some_and(|r| !r.stopping && !r.timed_out) => {
                    eprintln!("switchyard: {id}: stopped, its caller is gone");
                    self.rt(&id).why = Some("stopped: its caller is gone".into());
                    let _ = self.stop(&id);
                }
                _ => {}
            }
        }
    }

    /// Tells each follower what changed about its run.
    fn tell_followers(&mut self) {
        if self.followers.is_empty() {
            return;
        }
        let mut dead = vec![];
        let mut followers = std::mem::take(&mut self.followers);
        followers.retain_mut(|f| {
            // A run that left without an end (its task is gone) is over too.
            let view = self.live_view(f.run).unwrap_or_else(|| RunView {
                run: f.run,
                task: String::new(),
                phase: Phase::Idle,
                message: None,
                log: String::new(),
                ended: Some(RunEnd { outcome: Outcome::Failed, code: -1, message: Some("the run is gone".into()), log: None }),
            });
            let over = view.ended.is_some();
            let line = serde_json::to_string(&RunEvent::Run(Box::new(view))).unwrap_or_default();
            if line == f.last {
                return true;
            }
            let ok = write_line(&mut f.stream, &line);
            f.last = line;
            if !ok {
                // Not just dropped: the connection's reader holds it open, and
                // a caller that was only slow should notice and come back.
                let _ = f.stream.shutdown(std::net::Shutdown::Both);
                dead.push(f.run);
            }
            ok && !over
        });
        self.followers = followers;
        for run in dead {
            self.lost_caller(run);
        }
    }

    /// A run is over: remember how, for whoever follows it.
    fn end_run(&mut self, run: u64, task: &str, log: String, end: RunEnd) {
        self.lost.remove(&run);
        self.ended.push_back(RunView { run, task: task.to_string(), phase: Phase::Idle, message: None, log, ended: Some(end) });
        while self.ended.len() > KEEP_ENDED {
            self.ended.pop_front();
        }
    }

    fn subscribe(&mut self, kind: SubKind, stream: Stream) {
        let slot = SubSlot::new();
        let mut sub = Sub { kind, slot: slot.clone(), last: None };
        let initial = match kind {
            SubKind::Bar => {
                let line = self.bar_line_from(&self.bar_aggregate());
                sub.last = Some(line.clone());
                let mut bytes = line.into_bytes();
                bytes.push(b'\n');
                Arc::new(bytes)
            }
            SubKind::Peers => {
                sub.last = Some(self.peers_key());
                self.peers_said = Instant::now();
                self.peers_frame()
            }
            _ => self.cached_snapshot(false).1,
        };
        let (ack_tx, ack_rx) = sync_channel(1);
        slot.push_control(initial, Some(ack_tx));
        let mut pending = None;
        if kind == SubKind::Board {
            if let Some((ev, at)) = self.pending_board.take() {
                if at.elapsed() < Duration::from_secs(10) {
                    let mut bytes = serde_json::to_vec(&ev).unwrap_or_default();
                    bytes.push(b'\n');
                    slot.push_control(Arc::new(bytes), None);
                    pending = Some((ev, at));
                }
            }
        }
        spawn_sub_writer(slot.clone(), stream);
        if ack_rx.recv_timeout(Duration::from_millis(1600)).unwrap_or(false) {
            self.subs.push(sub);
        } else {
            slot.close();
            if self.pending_board.is_none() {
                self.pending_board = pending;
            }
        }
    }

    /// What has to change for a `peers` subscription to get a line.
    fn peers_key(&self) -> String {
        serde_json::to_string(&self.peer_briefs().iter().map(PeerBrief::steady).collect::<Vec<_>>()).unwrap_or_default()
    }

    fn peers_frame(&self) -> Arc<Vec<u8>> {
        let mut bytes = serde_json::to_vec(&Event::Peers { peers: self.peer_briefs() }).unwrap_or_default();
        bytes.push(b'\n');
        Arc::new(bytes)
    }

    /// Tells the `peers` subscriptions what changed, or the same again after
    /// `PEERS_REPEAT`.
    fn tell_peers(&mut self, changed: bool) {
        let again = self.peers_said.elapsed() >= PEERS_REPEAT;
        if !(changed || again) || !self.subs.iter().any(|s| s.kind == SubKind::Peers) {
            return;
        }
        let key = self.peers_key();
        let mut frame = None;
        for i in 0..self.subs.len() {
            if self.subs[i].kind != SubKind::Peers || (!again && self.subs[i].last.as_deref() == Some(key.as_str())) {
                continue;
            }
            let f = frame.get_or_insert_with(|| self.peers_frame()).clone();
            self.subs[i].last = Some(key.clone());
            self.subs[i].slot.push_latest(f);
        }
        if again {
            self.peers_said = Instant::now();
        }
    }

    fn board_event(&mut self, ev: Event) -> Reply {
        let mut bytes = serde_json::to_vec(&ev).unwrap_or_default();
        bytes.push(b'\n');
        let frame = Arc::new(bytes);
        let mut rxs = vec![];
        for s in self.subs.iter().filter(|s| s.kind == SubKind::Board) {
            let (tx, rx) = sync_channel(1);
            if s.slot.push_control(frame.clone(), Some(tx)) {
                rxs.push(rx);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(1600);
        let mut delivered = false;
        for rx in rxs {
            if rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap_or(false) {
                delivered = true;
            }
        }
        self.subs.retain(|s| !s.slot.is_dead());
        if !self.subs.iter().any(|s| s.kind == SubKind::Board) {
            self.board_visible = false;
        }
        if delivered {
            return Reply::ok();
        }
        // No board yet: start one and hand it the event when it connects.
        let ev = match ev {
            Event::Toggle { anchor } => Event::Show { anchor },
            Event::Hide => return Reply::msg("the board is not running"),
            other => other,
        };
        self.pending_board = Some((ev, Instant::now()));
        if self.board_spawned.is_none_or(|t| t.elapsed() > Duration::from_secs(8)) {
            self.board_spawned = Some(Instant::now());
            self.spawn_board();
        }
        Reply::msg("starting the board")
    }

    fn spawn_board(&self) {
        // An isolated daemon (a demo, a test) must not start the user's own
        // installed board.
        #[cfg(target_os = "linux")]
        if !paths::isolated() && !sys::system_scope() {
            let has_unit = sys::systemctl_scoped(&["cat", "switchyard-board.service"]).is_some_and(|t| !t.is_empty());
            if has_unit {
                let mut c = Command::new("systemctl");
                c.args(["--user", "start", "switchyard-board.service"]);
                let _ = sys::spawn_detached(c);
                return;
            }
        }
        // Linux has the layer-shell board; macOS and Windows the tray app's.
        let (bin, args): (&str, &[&str]) = if cfg!(target_os = "linux") { ("yard-board", &[]) } else { ("yard-tray", &[]) };
        let mut c = Command::new(sys::sibling_binary(bin));
        c.args(args);
        let log = paths::state_dir().join("board.log");
        let _ = std::fs::create_dir_all(paths::state_dir());
        sys::detach(&mut c);
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            if let Ok(f2) = f.try_clone() {
                c.stdout(f).stderr(f2);
            }
        }
        if let Ok(mut child) = c.spawn() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    /// Clears a task's failure and what it missed, or every one.
    fn ack(&mut self, phase: AckPhase, id: Option<&str>) -> Reply {
        if phase != AckPhase::All {
            return Reply::ok();
        }
        let ids: std::collections::BTreeSet<String> =
            self.rt.keys().chain(self.history.tasks.keys()).filter(|k| id.is_none_or(|i| i == k.as_str())).cloned().collect();
        let mut changed = 0;
        for id in ids {
            let lit = self.rt.get(&id).is_some_and(|r| r.phase == Phase::Failed);
            let overdue = self.history.tasks.get_mut(&id).and_then(|h| h.missed.take()).is_some();
            self.history_urgent |= overdue;
            if self.settle(&id) || lit || overdue {
                changed += 1;
                // One that runs again meanwhile goes on running.
                if lit {
                    self.rest(&id);
                }
            }
        }
        self.dirty |= changed > 0;
        Reply::msg(format!("{changed} acknowledged"))
    }

    // ----------------------------------------------------------- running

    /// Why a run someone asks for is refused: its task is guarded, and they
    /// did not say they passed the guard. A slot of its schedule, and a booking
    /// that was confirmed when it was made, do not come by here.
    /// `replaces` is the guard on what the run would stop.
    fn unconfirmed(&self, id: &str, p: &Pending, confirm: Option<&str>, replaces: Confirm) -> Option<String> {
        let guard = self.def(id)?.guard(p.variant.as_deref(), &p.params, p.clean).max(replaces);
        if let Some(c) = confirm.filter(|c| *c != id) {
            return Some(format!("{id} is not {c}, which is what was confirmed"));
        }
        (guard != Confirm::None && confirm.is_none()).then(|| {
            let how = if guard == Confirm::Hold { "hold its tile on the board" } else { "run it from the board and type its name" };
            format!(
                "{id} is guarded (confirm = \"{}\"): {how}, or use `yard run {id}` in a terminal. (A board or yard from before this could confirm: restart it.)",
                guard.as_str()
            )
        })
    }

    /// What stopping a task takes: the guard the run in flight went through.
    /// Leaving the queue or taking a booking back undoes nothing.
    fn stop_guard(&self, id: &str) -> Confirm {
        let (Some(def), Some(r)) = (self.def(id), self.rt.get(id)) else { return Confirm::None };
        Self::stop_guard_of(def, r)
    }

    fn stop_guard_of(def: &TaskDef, r: &TaskRt) -> Confirm {
        if !matches!(r.phase, Phase::Building | Phase::Running) {
            return Confirm::None;
        }
        match &r.meta {
            Some(m) => def.guard(m.variant.as_deref(), &m.params, false),
            None => def.confirm,
        }
    }

    fn request_run(&mut self, id: &str, p: Pending) -> Reply {
        self.request_run_inner(id, p, true)
    }

    fn request_run_inner(&mut self, id: &str, p: Pending, schedule_now: bool) -> Reply {
        if self.watch.iter().any(|w| w.id() == id) {
            return self.control_timer(id, "start");
        }
        let Some(def) = self.def_arc(id) else {
            return Reply::err(format!("no task named \"{id}\""));
        };
        if let Some(v) = &p.variant {
            if def.variant(v).is_none() {
                return Reply::err(format!("{} has no variant \"{v}\"", def.label));
            }
        }
        let phase = self.rt(id).phase;
        match phase {
            Phase::Queued | Phase::Waiting => return Reply::msg(format!("{} is already queued", def.label)),
            Phase::Building => return Reply::msg(format!("{} is already building", def.label)),
            Phase::Running => {
                if def.rerun == Rerun::Ignore {
                    return Reply::msg(format!("{} is already running", def.label));
                }
                let run = self.rt(id).run;
                if let Some(rec) = run.and_then(|r| self.runs.get_mut(&r)) {
                    rec.stopping = true;
                    rec.restart = Some(p);
                    self.runs_dirty = true;
                    if rec.starting.is_none() {
                        let h = rec.handle.clone();
                        self.sup.stop(&h);
                    }
                    self.dirty = true;
                    return Reply::msg(format!("restarting {}", def.label));
                }
            }
            _ => {}
        }
        let has_steps = !self.steps_for(&def, &p).is_empty();
        {
            let r = self.rt(id);
            if r.requested.is_none() {
                r.requested = Some(now());
            }
        }
        if def.heavy && has_steps {
            if !self.queue.contains(&def.id) {
                self.queue.push_back(def.id.clone());
            }
            self.queue_dirty = true;
            let r = self.rt(id);
            r.set(Phase::Queued);
            r.pending = Some(p);
            r.message = None;
            r.error = None;
            self.dirty = true;
            if schedule_now {
                self.schedule();
            }
            let phase = self.rt(id).phase;
            return match phase {
                Phase::Building => Reply::msg(format!("building {}", def.label)),
                Phase::Waiting => Reply::msg(format!("{} is waiting for memory", def.label)),
                _ => Reply::msg(format!("{} queued behind the main line", def.label)),
            };
        }
        self.start(&def, p);
        Reply::msg(format!("started {}", def.label))
    }

    /// Books a one-off run. It starts at `at` like a click would, or as soon
    /// as the daemon is back if it was down then: someone asked for it.
    fn run_at(&mut self, id: &str, l: Later) -> Reply {
        let Some(def) = self.def_arc(id) else {
            return Reply::err(format!("no task named \"{id}\""));
        };
        if let Some(v) = &l.variant {
            if def.variant(v).is_none() {
                return Reply::err(format!("{} has no variant \"{v}\"", def.label));
            }
        }
        let t = now();
        if l.at < t - 60.0 {
            return Reply::err(format!("{} is in the past", local_time(l.at)));
        }
        let when = yard_core::schedule::next_label(l.at, t);
        let replaced = self.history.later.insert(id.to_string(), l).is_some();
        self.history_urgent = true;
        self.dirty = true;
        Reply::msg(format!("{} runs once at {when}{}", def.label, if replaced { " (instead of the earlier time)" } else { "" }))
    }

    fn steps_for(&self, def: &TaskDef, p: &Pending) -> Vec<Step> {
        let variant = p.variant.as_ref().and_then(|v| def.variant(v));
        let mut steps = variant.and_then(|v| v.steps.clone()).unwrap_or_else(|| def.steps.clone());
        if p.clean {
            if let Some(c) = &def.clean {
                steps.insert(0, Step::shell("clean", c));
            }
        }
        if let Some(c) = &def.check {
            steps.push(Step::shell("check", c));
        }
        steps
    }

    /// Starts what the main line has room for. The queue is FIFO per lane:
    /// a job takes the first of its lanes with room (places in order, then
    /// here), and one that waits holds its lanes for itself, so nothing behind
    /// it takes them first. A job that only runs here passes one that waits
    /// for a place, and a quick one (see `is_quick`) passes any.
    fn schedule(&mut self) {
        self.full.clear();
        self.waits.clear();
        let mut held: std::collections::HashSet<String> = Default::default();
        let mut waiting: Option<String> = None;
        let mut mem_cache: Option<sys::MemInfo> = None;
        let mut i = 0;
        while i < self.queue.len() {
            let id = self.queue[i].clone();
            let Some(&def_idx) = self.task_idx.get(&id) else {
                self.queue.remove(i);
                self.queue_dirty = true;
                continue;
            };
            let lanes = self.tasks[def_idx].place.as_ref().map(|p| p.lanes.clone()).unwrap_or_else(|| vec![HERE.to_string()]);
            // Its caller is gone; it comes back or the run is dropped shortly.
            if self.rt.get(&id).and_then(|r| r.pending.as_ref()?.run).is_some_and(|run| self.lost.contains_key(&run)) {
                held.extend(lanes);
                i += 1;
                continue;
            }
            // A quick job passes the lanes held for jobs ahead: it is done
            // long before they would have been.
            let pass = Default::default();
            let quick = self.is_quick(&self.tasks[def_idx]);
            let ahead = if quick { &pass } else { &held };
            // Borrow TaskDef via Arc while picking a lane without deep-cloning it.
            let pick = {
                let def = self.tasks[def_idx].clone();
                self.pick_lane(&def, &lanes, ahead, &mut mem_cache)
            };
            match pick {
                Pick::Go(lane, note) => {
                    self.queue.remove(i);
                    self.queue_dirty = true;
                    let mut p = self.rt(&id).pending.take().unwrap_or_default();
                    if lane == HERE {
                        self.mainline.push(id.clone());
                        p.place = None;
                        mem_cache = None;
                    } else {
                        self.lanes.entry(lane.clone()).or_default().push(id.clone());
                        p.place = Some(lane);
                    }
                    self.rt(&id).note = note;
                    let def = self.tasks[def_idx].clone();
                    self.start(&def, p);
                }
                Pick::Wait(memory, seen, hold) => {
                    self.waits.insert(id.clone(), seen);
                    if let (Some(m), None) = (memory, &waiting) {
                        waiting = Some(id.clone());
                        let r = self.rt(&id);
                        if r.phase != Phase::Waiting {
                            r.set(Phase::Waiting);
                        }
                        r.message = Some(m);
                        self.dirty = true;
                    }
                    held.extend(hold);
                    i += 1;
                }
                Pick::Nowhere(why) => {
                    self.queue.remove(i);
                    self.queue_dirty = true;
                    self.nowhere(&id, why);
                }
            }
        }
        // Only the one held for memory says so; the rest are queued.
        let queue: Vec<String> = self.queue.iter().filter(|q| Some(*q) != waiting.as_ref()).cloned().collect();
        for id in queue {
            let r = self.rt(&id);
            if r.phase == Phase::Waiting {
                r.set(Phase::Queued);
                r.message = None;
            }
        }
    }

    /// Whether `def` may start past jobs that wait ahead of it: its usual
    /// run (or for an unseen `yard exec` variant, its slowest sibling's in the
    /// same command family) is at most `[mainline] quick` and its memory is
    /// known, so it asks for what it needs, not the default. A test suite or a
    /// lint then never waits hours behind a batch job that waits for memory.
    fn is_quick(&self, def: &TaskDef) -> bool {
        let quick = self.cfg.mainline.quick;
        if quick <= 0.0 || !self.history.typical_like(&self.stats_of(&def.id)).is_some_and(|t| t <= quick) {
            return false;
        }
        !matches!(self.mem_ask(def).1, MemFrom::Default)
    }

    /// Whether here has room for `head` now: the line's sharing rules and the
    /// free-memory check.
    fn here_room(&self, head: &TaskDef, mem: sys::MemInfo) -> Room {
        let mut min_free = self.cfg.mainline.min_free_bytes();
        if !self.mainline.is_empty() {
            if !self.can_share(head) {
                return Room::Full;
            }
            let running: Vec<(u64, u64)> = self.mainline.iter().map(|id| self.line_mem(id)).collect();
            min_free = share_needs(min_free, self.mem_need(head), &running);
        }
        if mem.available < min_free {
            if !self.mainline.is_empty() {
                // Sharing is a bonus: wait for the line as usual.
                return Room::Full;
            }
            return Room::Memory(format!("waiting for {} free ({} available)", human(min_free), human(mem.available)));
        }
        Room::Go
    }

    fn release_mainline(&mut self, task: &str) {
        self.mainline.retain(|t| t != task);
        for jobs in self.lanes.values_mut() {
            jobs.retain(|t| t != task);
        }
    }

    /// Whether `head` may start beside the builds already on the main line:
    /// there is a free place, every build there has run long enough (or
    /// often enough) to judge, and together with what `head` used last time
    /// they stay under `share_cores`. A quick job does not wait for a build
    /// too new to judge: that one counts at what it uses now, since the job is
    /// over before a wrong guess costs anyone much.
    fn can_share(&self, head: &TaskDef) -> bool {
        let cfg = &self.cfg.mainline;
        if cfg.share_cores <= 0.0 || self.mainline.len() >= cfg.max_jobs.max(1) {
            return false;
        }
        let Some(load) = self.lane_load(&self.mainline, self.is_quick(head)) else { return false };
        places::cores_fit(cfg.share_cores, load, self.history.typical_cores(&self.stats_of(&head.id)).unwrap_or(0.0))
    }

    /// What a lane's builds use together: None while one is too new to judge,
    /// unless `live`, which counts such a one at what it uses now.
    fn lane_load(&self, jobs: &[String], live: bool) -> Option<f32> {
        jobs.iter().map(|id| self.line_load(id).or_else(|| live.then(|| self.live_load(id)))).sum()
    }

    /// The cores a build uses now, averaged over `CPU_WINDOW`.
    fn live_load(&self, id: &str) -> f32 {
        let Some(r) = self.rt.get(id) else { return 0.0 };
        match r.cpu_hist.len() {
            0 => r.meta.as_ref().and_then(|m| m.busiest).unwrap_or(0.0),
            n => r.cpu_hist.iter().sum::<f32>() / n as f32,
        }
    }

    /// What a main line build may come to use, as far as anyone can tell, and
    /// what it uses now. Half again the most it has used, in this run or a
    /// recent good one, and never past its cap; the whole cap while it is too
    /// new to say. A build that outgrows this is still held to its cap, and
    /// `min_free` is there for it.
    fn line_mem(&self, id: &str) -> (u64, u64) {
        let r = self.rt.get(id);
        let meta = r.and_then(|r| r.meta.as_ref());
        let cap = meta.and_then(|m| m.mem_cap).unwrap_or(self.cfg.mainline.mem_bytes());
        let seen = meta.and_then(|m| m.peak).unwrap_or(0);
        let settled = meta.is_some_and(|m| now() - m.started >= SETTLE_SECS);
        let known = self.history.largest(&self.stats_of(id));
        let need = match self.def(id) {
            // Unseen: what it was let in at, or more once it shows more.
            Some(d) if known.is_none() && !settled => self.mem_need(d).max(seen.saturating_add(seen / 2)).min(cap),
            _ => expected_mem(cap, seen, known, settled),
        };
        (need, r.and_then(|r| r.mem).unwrap_or(0))
    }

    /// Cores a build on the main line uses, as far as anyone can tell: what
    /// its recent good builds usually used, or what it uses now (averaged over
    /// `CPU_WINDOW`) when that is more. A newcomer counts at what it uses now
    /// once it has had `SETTLE_SECS` to show it, and is None before then. Not
    /// its peak so far: a test suite that filled the cores while compiling
    /// and then ran on one held the line alone for the rest of its run.
    fn line_load(&self, id: &str) -> Option<f32> {
        let r = self.rt.get(id)?;
        let m = r.meta.as_ref()?;
        let now_load = self.live_load(id);
        // A stalled build uses what it uses: nothing. Counted at its usual
        // cores, a hung test kept a place full for 61 hours (2026-12).
        if r.stalled {
            return Some(now_load);
        }
        match self.history.typical_cores(&self.stats_of(id)) {
            Some(known) => Some(known.max(now_load)),
            None if now() - m.started >= SETTLE_SECS => Some(now_load),
            None => None,
        }
    }

    fn take_run_id(&mut self) -> u64 {
        let run = self.next_run;
        self.next_run += 1;
        run
    }

    /// Starts a task's build phase (or its run phase when it has no steps).
    fn start(&mut self, def: &TaskDef, p: Pending) {
        let at = now();
        // What the last run was stopped for (its timeout) is not this one's.
        self.rt(&def.id).why = None;
        let variant = p.variant.as_ref().and_then(|v| def.variant(v)).cloned();
        let mut params: BTreeMap<String, String> = BTreeMap::new();
        for pd in &def.params {
            let v = p
                .params
                .get(&pd.name)
                .cloned()
                .or_else(|| variant.as_ref().and_then(|v| v.params.get(&pd.name).cloned()))
                .unwrap_or_else(|| pd.default.clone());
            params.insert(pd.name.clone(), resolve_value(&v));
        }
        if let Some(v) = &variant {
            for (k, val) in &v.params {
                params.entry(k.clone()).or_insert_with(|| resolve_value(val));
            }
        }
        for (k, v) in &p.params {
            params.entry(k.clone()).or_insert_with(|| v.clone());
        }
        let steps: Vec<Step> = self.steps_for(def, &p).into_iter().map(|s| Step { cmd: substitute(&s.cmd, &params), ..s }).collect();
        let run_cmd = variant.as_ref().and_then(|v| v.run.clone()).or_else(|| def.run.clone()).map(|r| substitute(&r, &params));

        self.history.record_start(def.stats_id(), at);
        for pd in &def.params {
            if let Some(v) = params.get(&pd.name) {
                self.history.record_param(&def.id, &pd.name, v, at, pd.history);
            }
        }
        self.mark_history_dirty();

        // Fresh log: keep the previous run as .1. A run that could not reach
        // its place goes on in the log it has.
        if let Some(d) = def.log.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let again = !p.tried.is_empty() && def.log.exists();
        if def.log.exists() && !again {
            let _ = std::fs::rename(&def.log, def.log.with_extension("log.1"));
        }
        let run = p.run.unwrap_or_else(|| self.take_run_id());
        if again {
            let lane = p.place.as_deref().unwrap_or(HERE);
            let line = format!(
                "===== switchyard · trying again, {} · {} =====\n",
                if lane == HERE { "here".into() } else { format!("on {lane}") },
                local_time(at)
            );
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&def.log) {
                let _ = f.write_all(line.as_bytes());
            }
        } else {
            let mut header = format!("===== switchyard · {} · {} =====\n", def.label, log_time(at));
            if let Some(v) = &variant {
                header.push_str(&format!("variant: {}\n", v.label));
            }
            if !params.is_empty() {
                let ps: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
                header.push_str(&format!("params: {}\n", ps.join(" ")));
            }
            let _ = std::fs::write(&def.log, header);
        }
        let log_len = std::fs::metadata(&def.log).map(|m| m.len()).unwrap_or(0);

        let scratch = paths::runs_dir().join(format!("{run}.scratch"));
        let _ = std::fs::create_dir_all(&scratch);
        let spec = RunSpec {
            run,
            tries: p.tried.len(),
            task: def.id.clone(),
            label: def.label.clone(),
            steps: steps.clone(),
            run_cmd: run_cmd.clone(),
            log: def.log.clone(),
            retry: def.retry.clone(),
            watch: def.watch.clone(),
            scratch: scratch.clone(),
            shell: self.shell.clone(),
            env_file: true,
            remote: p.place.as_deref().and_then(|place| self.remote_spec(def, place)),
            container: def.image.as_ref().map(|image| ContainerSpec {
                image: image.clone(),
                env: def.env.keys().cloned().chain(["YARD_TASK", "YARD_RUN", "YARD_TRIGGER"].map(String::from)).collect(),
                mem: def.mem,
                owner: self.owner.clone(),
            }),
        };
        if p.place.is_some() && spec.remote.is_none() {
            self.release_mainline(&def.id);
            self.cleanup_run(run);
            self.fail_now(&def.id, format!("{} is not a place any more", p.place.as_deref().unwrap_or_default()));
            return;
        }
        let heavy = def.heavy && !steps.is_empty();
        let rec = RunRec {
            id: run,
            tries: spec.tries,
            task: def.id.clone(),
            phase: if steps.is_empty() { RunPhase::Launch } else { RunPhase::Build },
            handle: Handle::default(),
            unit: String::new(),
            started: at,
            run_cmd,
            heavy,
            build_secs: 0.0,
            had_steps: !steps.is_empty(),
            stopping: false,
            restart: None,
            meta: None,
            def: None,
            gone_since: None,
            starting: Some(p.clone()),
            launching: None,
            place: p.place.clone(),
            stop_asked: None,
            timed_out: false,
        };
        let (ask, from) = self.mem_ask(def);
        let mem_cap = match &spec.remote {
            Some(r) => Some(r.mem),
            None if heavy => Some(ask),
            None => def.mem,
        };
        let mem_from = if heavy || spec.remote.is_some() { from.note() } else { None };
        {
            let r = self.rt(&def.id);
            r.error = None;
            r.message = None;
            r.mem_hist.clear();
            r.cpu_hist.clear();
            r.capture_offset = log_len;
            r.pending = None;
            let requested = r.requested.take().unwrap_or(at);
            r.meta = Some(RunMeta {
                run,
                requested,
                started: at,
                launch_started: steps.is_empty().then_some(at),
                params: params.clone(),
                variant: variant.as_ref().map(|v| v.name.clone()),
                mem_cap,
                mem_from,
                scheduled: p.scheduled,
                booked: p.booked,
                place: p.place.clone(),
                followed: p.followed,
                tried: p.tried.clone(),
                ..Default::default()
            });
            r.place = p.place.clone();
        }
        if let Err(e) = write_private(&spec_file(run), &serde_json::to_string(&spec).unwrap_or_default()) {
            self.release_mainline(&def.id);
            self.cleanup_run(run);
            self.fail_now(&def.id, format!("could not write the run spec: {e}"));
            return;
        }
        self.show_phase(&def.id, &rec);
        self.runs.insert(run, rec);
        self.dirty = true;
        // What a place gets has to be known exactly; for the rest the count of
        // changes the board last read will do.
        let exact = def.target.is_some();
        let known = self.git.get(&def.dir).map(|g| g.dirty).unwrap_or(0);
        // For any task without a target, read `.git/HEAD` in-process before
        // falling back to spawning a `git` thread.
        if !exact {
            let head = sys::git_head_fast(&def.dir);
            if head.is_some() || p.no_repo {
                self.begin_inner(run, head.map(|g| GitRef { dirty: known, ..g }));
                return;
            }
        }
        let (tx, dir) = (self.tx.clone(), def.dir.clone());
        std::thread::spawn(move || {
            let git = git_head(&dir).map(|g| GitRef { dirty: if exact { changes(&dir) } else { known }, ..g });
            let _ = tx.send(Msg::Begin(run, git));
        });
    }

    /// The second half of `start`, once the commit is known.
    fn begin(&mut self, run: u64, git: Option<GitRef>) {
        if self.begin_inner(run, git) {
            self.schedule();
        }
    }

    /// Launches a prepared run without re-entering `schedule`. Returns true if
    /// the run transitioned and callers outside `schedule` should re-schedule.
    fn begin_inner(&mut self, run: u64, git: Option<GitRef>) -> bool {
        if !self.runs.get(&run).is_some_and(|r| r.starting.is_some()) {
            return false;
        }
        let Some(mut rec) = self.runs.remove(&run) else { return false };
        let pending = rec.starting.take();
        if rec.heavy {
            self.queue_dirty = true;
        }
        let Some(def) = self.def_arc(&rec.task) else {
            self.release_mainline(&rec.task);
            self.cleanup_run(run);
            return false;
        };
        if rec.stopping {
            self.release_mainline(&def.id);
            self.cleanup_run(run);
            self.stopped(&def, rec.restart.take());
            self.drop_exec(&def.id);
        } else {
            if let Some(m) = self.rt(&def.id).meta.as_mut() {
                m.git = git;
            }
            self.launch_unit(&def, rec, pending);
        }
        self.dirty = true;
        true
    }

    /// Starts what is on its way, for a daemon that is about to go.
    fn begin_all(&mut self) {
        let due: Vec<(u64, String)> = self.runs.values().filter(|r| r.starting.is_some()).map(|r| (r.id, r.task.clone())).collect();
        // Nothing more off the queue: the next daemon does that.
        let queue = std::mem::take(&mut self.queue);
        for (run, task) in due {
            let git = self.def(&task).and_then(|d| {
                let dirty = if d.target.is_some() { changes(&d.dir) } else { 0 };
                git_head(&d.dir).map(|g| GitRef { dirty, ..g })
            });
            self.begin(run, git);
        }
        self.queue = queue;
    }

    fn show_phase(&mut self, id: &str, rec: &RunRec) {
        let r = self.rt(id);
        r.run = Some(rec.id);
        match rec.phase {
            RunPhase::Build => {
                r.set(Phase::Building);
                r.step = Some(StepInfo { index: 0, total: 0, name: "starting".into(), attempt: 1 });
            }
            RunPhase::Launch => {
                r.set(Phase::Running);
                r.step = None;
            }
        }
    }

    fn launch_unit(&mut self, def: &TaskDef, mut rec: RunRec, launching: Option<Pending>) {
        let phase_name = match rec.phase {
            RunPhase::Build => "build",
            RunPhase::Launch => "launch",
        };
        if !def.dir.is_dir() {
            self.release_mainline(&def.id);
            self.cleanup_run(rec.id);
            self.fail_now(&def.id, format!("directory not found: {}", paths::tilde(&def.dir)));
            return;
        }
        let build = rec.phase == RunPhase::Build;
        // A run on a place is capped there; here its runner only follows it.
        let mem = if !build || rec.place.is_some() {
            None
        } else if rec.heavy {
            // What `start` settled on and the boards show.
            Some(self.rt.get(&def.id).and_then(|r| r.meta.as_ref()?.mem_cap).unwrap_or_else(|| self.mem_ask(def).0))
        } else {
            def.mem
        };
        let idle = build && def.idle_cpu.unwrap_or(rec.heavy && self.cfg.mainline.idle_cpu);
        let mut env = self.base_env.clone();
        for (k, v) in &def.env {
            // A manifest's value is written for a person; an exec's is its
            // caller's own, already what it means.
            let v = if def.origin == manifest::Origin::Exec { v.clone() } else { paths::expand(v).to_string_lossy().to_string() };
            env.insert(k.clone(), v);
        }
        env.insert("YARD_TASK".into(), def.id.clone());
        env.insert("YARD_RUN".into(), rec.id.to_string());
        env.insert("YARD_SCRATCH".into(), paths::runs_dir().join(format!("{}.scratch", rec.id)).to_string_lossy().to_string());
        env.insert("YARD_LOG".into(), def.log.to_string_lossy().to_string());
        // What started it, so an exec inside a scheduled run is known as one.
        env.insert("YARD_TRIGGER".into(), self.trigger_of(def).into());
        if let (Some(place), None) = (&def.place, &rec.place) {
            // A job that could have run on a place finds its volumes here.
            for v in &place.remote.volumes {
                if let Some(path) = self.cfg.here.volumes.get(v) {
                    env.insert(format!("YARD_VOLUME_{}", v.to_uppercase()), paths::expand(path).to_string_lossy().to_string());
                }
            }
        }
        env.retain(|k, v| env_ok(k, v));
        let written = write_private(&env_file(rec.id, phase_name), &serde_json::to_string(&env).unwrap_or_default());
        if let Err(e) = written {
            self.release_mainline(&def.id);
            self.cleanup_run(rec.id);
            self.fail_now(&def.id, format!("could not write the run's environment: {e}"));
            return;
        }
        let spawn = Spawn {
            name: unit_name(&def.id, rec.id, rec.tries, phase_name),
            description: format!("switchyard: {} {}", def.label, phase_name),
            dir: &def.dir,
            program: self.exe.clone(),
            args: vec![format!("__{phase_name}"), spec_file(rec.id).to_string_lossy().to_string()],
            mem,
            idle,
            nice: self.cfg.mainline.nice,
        };
        // Persist the pre-launch record in active.json and drop the run from
        // queue.json before spawning so a SIGKILL mid-launch neither loses the
        // run nor launches it a second time under the same id.
        let persisted = if let Some(p) = launching {
            rec.handle.name = spawn.name.clone();
            rec.handle.mem_cap = spawn.mem;
            rec.launching = Some(p);
            let id = rec.id;
            self.runs.insert(id, rec);
            self.save_runs();
            if self.queue_dirty {
                self.save_queue();
            }
            rec = self.runs.remove(&id).expect("just inserted pre-launch run");
            true
        } else {
            false
        };
        match self.sup.spawn(&spawn) {
            Ok(h) => {
                rec.handle = h;
                rec.launching = None;
            }
            Err(e) => {
                if persisted {
                    self.save_runs();
                }
                self.release_mainline(&def.id);
                self.cleanup_run(rec.id);
                self.fail_now(&def.id, e);
                return;
            }
        }
        self.show_phase(&def.id, &rec);
        self.runs.insert(rec.id, rec);
        self.save_runs();
        self.keep_booking(&def.id);
        self.dirty = true;
    }

    /// The run in flight is the one that was booked: the booking is kept, in
    /// the other sense of the word, and goes.
    fn keep_booking(&mut self, id: &str) {
        if let Some(at) = self.rt.get(id).and_then(|r| r.meta.as_ref()?.booked) {
            self.unbook(id, at);
        }
    }

    fn unbook(&mut self, id: &str, at: f64) {
        if self.history.later.get(id).is_some_and(|l| l.at == at) {
            self.history.later.remove(id);
            self.history_urgent = true;
            self.dirty = true;
        }
    }

    fn stop(&mut self, id: &str) -> Reply {
        if self.watch.iter().any(|w| w.id() == id) {
            return self.control_timer(id, "stop");
        }
        let Some(label) = self.def(id).map(|d| d.label.clone()) else {
            return Reply::err(format!("no task named \"{id}\""));
        };
        let phase = self.rt(id).phase;
        if !phase.active() {
            if let Some(l) = self.history.later.remove(id) {
                self.history_urgent = true;
                self.dirty = true;
                return Reply::msg(format!("cancelled {label}'s run at {}", yard_core::schedule::next_label(l.at, now())));
            }
        }
        match phase {
            Phase::Queued | Phase::Waiting => {
                self.queue.retain(|q| q != id);
                self.queue_dirty = true;
                self.rest(id);
                let r = self.rt(id);
                let pending = r.pending.take();
                // The next run was asked for when it is asked for.
                r.requested = None;
                // A booking that got as far as the queue is not booked again.
                if let Some(at) = pending.as_ref().and_then(|p| p.booked) {
                    self.unbook(id, at);
                }
                let run = pending.and_then(|p| p.run);
                if let Some(run) = run {
                    let end = RunEnd { outcome: Outcome::Stopped, code: 0, message: Some("removed from the queue".into()), log: None };
                    self.end_run(run, id, String::new(), end);
                }
                self.drop_exec(id);
                self.dirty = true;
                self.schedule();
                Reply::msg(format!("{label} removed from the queue"))
            }
            Phase::Building | Phase::Running => {
                let run = self.rt(id).run;
                if let Some(rec) = run.and_then(|r| self.runs.get_mut(&r)) {
                    rec.stopping = true;
                    self.runs_dirty = true;
                    let called_off = rec.restart.take().and_then(|p| p.booked);
                    if rec.starting.is_none() && rec.place.is_some() {
                        // Its runner stops the container and still brings the
                        // output back.
                        let _ = std::fs::write(stop_file(rec.id), "");
                        rec.stop_asked.get_or_insert_with(Instant::now);
                    } else if rec.starting.is_none() {
                        let h = rec.handle.clone();
                        self.sup.stop(&h);
                    }
                    // The restart that was to be the booked run.
                    if let Some(at) = called_off {
                        self.unbook(id, at);
                    }
                }
                Reply::msg(format!("stopping {label}"))
            }
            _ => Reply::msg(format!("{label} is not running")),
        }
    }

    fn finished(&mut self, run: u64, code: i32, oom: bool, down: Option<(String, bool)>) {
        let Some(rec) = self.runs.remove(&run) else { return };
        if self.def(&rec.task).is_some_and(|d| d.image.is_some()) {
            remove_containers(&self.owner, run);
        }
        // Killed for its timeout, it failed however its steps ended.
        let code = if rec.timed_out && code == 0 { 124 } else { code };
        self.save_runs();
        let _ = std::fs::remove_file(exit_file(run, "build"));
        self.sup.forget(&rec.handle, code != 0 || rec.stopping);
        let task = rec.task.clone();
        if oom && rec.place.as_deref() == Some(yard_core::config::SERVED) {
            if self.served_oom.len() > 1000 {
                self.served_oom.clear();
            }
            self.served_oom.insert(run);
        }
        if let (Some(place), Some((why, again))) = (rec.place.clone(), down) {
            if why.starts_with(crate::dispatch::HELD) {
                self.mark_held(&place, &why);
            } else {
                self.mark_down(&place, &why);
            }
            if again && !rec.stopping {
                self.requeue(rec, &place, &why);
                self.dirty = true;
                self.schedule();
                return;
            }
            self.rt(&task).why = Some(format!("lost {place}: {why}"));
        }
        self.scan_captures(Some(&task));
        match rec.phase {
            RunPhase::Build => self.end_build(rec, code, oom),
            RunPhase::Launch => self.end_launch(rec, code, oom),
        }
        self.drop_exec(&task);
        self.dirty = true;
        self.schedule();
    }

    /// An exec's task leaves once nothing of it is queued or running, and so
    /// does one its manifest no longer has; their History stays.
    fn drop_exec(&mut self, id: &str) {
        let passing = self.leaving.contains(id) || self.def(id).is_some_and(|d| d.origin == manifest::Origin::Exec);
        if passing && !self.rt.get(id).is_some_and(|r| r.phase.active()) {
            self.leaving.remove(id);
            self.remove_task(id);
            self.rt.remove(id);
        }
    }

    /// `yard exec`: `argv` as a heavy task of its own on the main line.
    fn exec(&mut self, req: Request, from: Option<ExecFrom>) -> Reply {
        let Request::Exec { dir, argv, env, mem, follow: followed, on, timeout } = req else { return Reply::err("not an exec") };
        let from = from.unwrap_or_else(|| ExecFrom::of(Path::new(&dir), on.as_deref() == Some(HERE)));
        if argv.is_empty() {
            return Reply::err("nothing to run");
        }
        let dir = PathBuf::from(dir);
        if !dir.is_dir() {
            return Reply::err(format!("directory not found: {}", paths::tilde(&dir)));
        }
        let mem = match mem.as_deref() {
            Some(m) => match yard_core::size::parse_size(m) {
                Some(b) => Some(b),
                None => return Reply::err(format!("--mem {m}: expected a size like 16G")),
            },
            None => None,
        };
        let (timeout, no_timeout) = match timeout.as_deref().map(str::trim) {
            None => (None, false),
            Some("never" | "0" | "off") => (None, true),
            Some(s) => match manifest::parse_span(s).filter(|v| *v > 0.0) {
                Some(secs) => (Some(secs), false),
                None => return Reply::err(format!("--timeout {s}: expected a span like 90s, 20m, 2h or never")),
            },
        };
        // Every caller gets a run of its own, with its own log and exit code,
        // even when the same command is already queued from another worktree,
        // folder or session: that one's output is not this caller's. A copy
        // takes the first number free, so History keeps one strip per copy.
        let unattended = yard_core::errors::unattended_trigger(env.get("YARD_TRIGGER").map(String::as_str));
        let place = match self.placement(&from, &dir, on.as_deref(), unattended) {
            Ok(p) => p,
            Err(e) => return Reply::err(e),
        };
        // A command that names what stays on this machine fails on a place,
        // or worse, runs and leaves its output there: say so before it waits.
        if let Some(p) = place.as_ref().filter(|p| p.lanes.iter().any(|l| l != HERE)) {
            let mapped: Vec<PathBuf> =
                p.remote.volumes.iter().filter_map(|v| self.cfg.here.volumes.get(v)).map(|l| paths::expand(l)).collect();
            if let Some(why) = crate::dispatch::stranded(&argv, &dir, &p.root, &p.remote.also, &mapped) {
                return Reply::err(format!(
                    "{why}. A place gets only the repo, its [remote] also folders and volumes, and sends back only its outputs: \
                     move it into the repo, or run it here with --here (LOWPRIO_HERE=1 for lowprio)"
                ));
            }
        }
        let no_repo = from.root.is_none();
        let repo = from.repo;
        let taken = |id: &str| self.def(id).is_some() || self.rt.get(id).is_some_and(|r| r.phase.active());
        let copy = (1..).find(|n| !taken(&manifest::exec_id(&argv, &repo, *n))).unwrap_or(1);
        let run = self.take_run_id();
        let mut def = manifest::exec_def(manifest::Exec { dir, argv, repo, copy, run, mem, env, timeout, no_timeout }, &self.cfg.log_dir());
        def.place = place;
        let id = def.id.clone();
        self.push_task(def);
        self.rt.insert(id.clone(), TaskRt { since: now(), ..Default::default() });
        let r = self.request_run_inner(&id, Pending { run: Some(run), followed, no_repo, ..Default::default() }, !followed);
        // A start that failed at once (no such directory, no unit) leaves nothing running.
        self.drop_exec(&id);
        Reply { task: Some(id), run: Some(run), ..r }
    }

    fn cleanup_run(&self, run: u64) {
        let _ = std::fs::remove_file(spec_file(run));
        let _ = std::fs::remove_file(stop_file(run));
        let _ = std::fs::remove_file(exit_file(run, "build"));
        let _ = std::fs::remove_file(exit_file(run, "launch"));
        // The runner took these; a phase that never got going left one.
        let _ = std::fs::remove_file(env_file(run, "build"));
        let _ = std::fs::remove_file(env_file(run, "launch"));
        let _ = std::fs::remove_dir_all(paths::runs_dir().join(format!("{run}.scratch")));
    }

    fn end_build(&mut self, mut rec: RunRec, code: i32, oom: bool) {
        self.release_mainline(&rec.task);
        let Some(def) = self.def_arc(&rec.task) else {
            self.cleanup_run(rec.id);
            return;
        };
        let secs = now() - rec.started;
        if let Some(m) = self.rt(&def.id).meta.as_mut() {
            m.close_step(now());
            m.build_secs = secs;
        }
        if rec.stopping {
            self.cleanup_run(rec.id);
            self.stopped(&def, rec.restart.take());
            return;
        }
        if code == 0 {
            self.history.record_duration(def.stats_id(), secs);
            let r = self.rt(&def.id);
            let sampled = (!r.cpu_hist.is_empty()).then(|| r.cpu_hist.iter().sum::<f32>() / r.cpu_hist.len() as f32);
            let (busiest, peak) = r.meta.as_ref().map(|m| (m.busiest, m.peak)).unwrap_or_default();
            let brief = match (&rec.place, &r.meta) {
                (Some(_), Some(m)) => brief_mem(command_secs(&m.steps), true),
                _ => brief_mem(secs, false),
            };
            if let Some(b) = busiest.or(sampled).or(brief.map(|_| BRIEF_CORES)) {
                self.history.record_cpu(def.stats_id(), b);
            }
            if let Some(p) = peak.or(brief) {
                self.history.record_mem(def.stats_id(), p);
            }
            if rec.run_cmd.is_some() {
                if let Some(m) = self.rt(&def.id).meta.as_mut() {
                    m.launch_started = Some(now());
                }
            }
            self.mark_history_dirty();
            if rec.run_cmd.is_some() {
                rec.phase = RunPhase::Launch;
                rec.build_secs = secs;
                rec.gone_since = None;
                let scheduled = self.rt(&def.id).meta.as_ref().is_some_and(|m| m.scheduled);
                if def.notify == NotifyMode::Always || (def.notify == NotifyMode::Auto && secs >= 20.0 && !scheduled) {
                    sys::notify(&def.label, &format!("Built in {}, launching", duration(secs)), "low");
                }
                self.rt(&def.id).clear_live();
                self.launch_unit(&def, rec, None);
            } else {
                self.cleanup_run(rec.id);
                self.succeed(&def, secs, true);
            }
        } else {
            let step = self.rt(&def.id).step.as_ref().map(|s| s.index).filter(|i| *i > 0);
            self.cleanup_run(rec.id);
            self.fail(&def, code, oom, step, secs, true);
        }
    }

    fn end_launch(&mut self, mut rec: RunRec, code: i32, oom: bool) {
        self.cleanup_run(rec.id);
        let Some(def) = self.def_arc(&rec.task) else { return };
        let secs = now() - rec.started;
        if rec.stopping {
            self.stopped(&def, rec.restart.take());
            return;
        }
        if code == 0 {
            self.succeed(&def, if rec.had_steps { rec.build_secs } else { secs }, false);
        } else {
            self.fail(&def, code, oom, None, secs, false);
        }
    }

    fn stopped(&mut self, def: &TaskDef, restart: Option<Pending>) {
        let why = self.rt(&def.id).why.take();
        self.rt(&def.id).clear_live();
        self.rest(&def.id);
        self.keep_booking(&def.id);
        self.history.task(def.stats_id()).last =
            Some(LastRun { outcome: Outcome::Stopped, at: now(), duration: 0.0, message: why.clone() });
        self.mark_history_dirty();
        self.write_record(&def.id, Outcome::Stopped, 0, why, None, None);
        if let Some(p) = restart {
            let id = def.id.clone();
            let _ = self.request_run(&id, p);
        }
    }

    fn succeed(&mut self, def: &TaskDef, secs: f64, build_only: bool) {
        // Nobody is waiting on a run they did not start.
        let scheduled = self.rt(&def.id).meta.as_ref().is_some_and(|m| m.scheduled);
        {
            let r = self.rt(&def.id);
            r.clear_live();
            r.set(Phase::Ok);
            r.message = None;
            r.error = None;
        }
        self.settle(&def.id);
        self.history.task(def.stats_id()).last = Some(LastRun { outcome: Outcome::Ok, at: now(), duration: secs, message: None });
        self.mark_history_dirty();
        self.write_record(&def.id, Outcome::Ok, 0, None, None, None);
        let notify = match def.notify {
            NotifyMode::Always => true,
            NotifyMode::Auto => build_only && secs >= 20.0 && !scheduled,
            _ => false,
        };
        if notify || def.notify_tail > 0 && def.notify != NotifyMode::Never && def.notify != NotifyMode::Failure {
            let mut body = format!("Done in {}", duration(secs));
            if def.notify_tail > 0 {
                let tail = read_tail(&def.log, 64 * 1024);
                let lines: Vec<&str> = tail.lines().filter(|l| !l.starts_with("=====")).collect();
                let start = lines.len().saturating_sub(def.notify_tail);
                body = lines[start..].join("\n");
            }
            sys::notify(&def.label, &body, "normal");
        }
    }

    fn fail_now(&mut self, id: &str, message: String) {
        let label = self.def(id).map(|d| d.label.clone()).unwrap_or_else(|| id.to_string());
        let notify = self.def(id).map(|d| d.notify != NotifyMode::Never).unwrap_or(true);
        self.rt(id).clear_live();
        // It could not be, but it was tried, and the lamp says so.
        self.keep_booking(id);
        self.light(id, now(), Some(message.clone()), None);
        let stats = self.stats_of(id);
        self.history.task(&stats).last =
            Some(LastRun { outcome: Outcome::Failed, at: now(), duration: 0.0, message: Some(message.clone()) });
        self.mark_history_dirty();
        self.dirty = true;
        self.write_record(id, Outcome::Failed, -1, Some(message.clone()), None, None);
        if notify {
            self.notify_failure(id, format!("{label} failed"), message);
        }
        self.drop_exec(id);
    }

    fn fail(&mut self, def: &TaskDef, code: i32, oom: bool, step: Option<usize>, secs: f64, build: bool) {
        let text = read_tail(&def.log, 4 * 1024 * 1024);
        let lines: Vec<&str> = text.lines().collect();
        let (offset, section) = failing_section(&lines, if build { step } else { None });
        let custom = def.error_regex.as_deref().and_then(|r| self.cached_regex(r));
        let mut hit = find_first_error(section, &def.errors, custom.as_ref());
        if let Some(h) = hit.as_mut() {
            h.index += offset;
        }
        let total = self.rt(&def.id).step.as_ref().map(|s| s.total).unwrap_or(0);
        let cap = self.rt(&def.id).meta.as_ref().and_then(|m| m.mem_cap);
        let cap_bytes = cap.unwrap_or_else(|| self.mem_ask(def).0);
        let place = self.rt(&def.id).place.clone().map(|p| format!(" on {p}")).unwrap_or_default();
        let cap = format!("{} memory cap{place}", human(cap_bytes));
        // The kernel took a process; the command died with it only when it
        // went by a signal. A command that exited on its own (a helper was
        // killed, and it went on) failed for its own reason, said first.
        let message = if let Some(why) = self.rt(&def.id).why.take() {
            why
        } else if oom && code >= 128 {
            format!("killed: hit the {cap}")
        } else if !build {
            if code >= 128 {
                format!("crashed (signal {})", code - 128)
            } else {
                format!("exited with {code}")
            }
        } else if let Some(s) = step {
            if code >= 128 {
                format!("step {s} of {total} crashed (signal {})", code - 128)
            } else {
                format!("exit {code} in step {s} of {total}")
            }
        } else {
            format!("exit {code}")
        };
        // Scheduled work may not lean on a person's broker grant: when one
        // was missing, that is the reason, whatever the exit said.
        let message = match yard_core::errors::broker_no_grant(section) {
            Some(names) if yard_core::errors::unattended_trigger(Some(self.trigger_of(def))) => {
                format!("{message}: needed a broker grant for {}, and scheduled work may not use one", names.join(", "))
            }
            _ => message,
        };
        let message = if oom && code < 128 && !message.starts_with("killed") {
            format!("{message}, after a process in it hit the {cap}")
        } else {
            message
        };
        // Whatever the kernel took, the cap was short: the next run of it
        // asks for more (`history::learn_mem`).
        let message = if oom {
            self.history.record_kill(def.stats_id(), cap_bytes);
            self.mark_history_dirty();
            match self.mem_ask(def) {
                (next, MemFrom::Raised { .. }) => format!("{message}; its next run asks for {}", human(next)),
                _ => message,
            }
        } else {
            message
        };
        let body = hit.as_ref().map(|h| h.text.clone()).unwrap_or_else(|| {
            lines
                .iter()
                .rev()
                .filter(|l| !l.starts_with("=====") && !l.trim().is_empty())
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        });
        self.rt(&def.id).clear_live();
        self.light(&def.id, now(), Some(message.clone()), hit.clone());
        self.write_record(&def.id, Outcome::Failed, code, Some(message.clone()), hit, Some(&lines));
        self.history.task(def.stats_id()).last =
            Some(LastRun { outcome: Outcome::Failed, at: now(), duration: secs, message: Some(message.clone()) });
        self.mark_history_dirty();
        if def.notify != NotifyMode::Never {
            let body = if body.is_empty() { message } else { format!("{message}\n{body}") };
            self.notify_failure(&def.id, format!("{} failed", def.label), body);
        }
    }

    /// What started a task's run, as `YARD_TRIGGER` says it: its schedule,
    /// or by hand. An exec says what its caller's run was started by.
    fn trigger_of(&self, def: &TaskDef) -> &str {
        if def.origin == manifest::Origin::Exec {
            return match def.env.get("YARD_TRIGGER").map(String::as_str) {
                Some("schedule") => "schedule",
                Some("timer") => "timer",
                _ => "manual",
            };
        }
        if self.rt.get(&def.id).and_then(|r| r.meta.as_ref()).is_some_and(|m| m.scheduled) {
            "schedule"
        } else {
            "manual"
        }
    }

    /// What a finished try at a target means for it.
    fn delivered(&mut self, id: &str, outcome: Outcome, git: Option<&GitRef>, message: Option<&String>, at: f64) {
        let h = self.history.task(id);
        match outcome {
            Outcome::Ok => {
                h.undelivered = None;
                if let Some(g) = git {
                    h.delivered = Some(Delivered { sha: g.sha.clone(), dirty: g.dirty, at });
                }
            }
            Outcome::Failed => h.undelivered = Some(Failure { at, message: message.cloned(), error: None }),
            _ => return,
        }
        self.history_urgent = true;
        self.refresh_git(true);
    }

    /// Loads the last hour of main line runs from the history, so a restarted
    /// daemon's timeline is not empty. Exec tasks are gone by now, but every
    /// one was heavy.
    fn seed_line(&mut self) {
        let t = now();
        let mut runs: Vec<LineRun> = crate::runlog::read(None, 500)
            .iter()
            .filter(|r| !r.steps.is_empty())
            .filter(|r| r.task.starts_with("exec.") || self.def(&r.task).is_some_and(|d| d.heavy))
            .map(line_run)
            .filter(|r| r.ended >= t - yard_core::line::WINDOW_SECS)
            .collect();
        runs.sort_by(|a, b| a.ended.total_cmp(&b.ended));
        self.line_runs = runs.into();
    }

    fn prune_line(&mut self, t: f64) {
        while self.line_runs.front().is_some_and(|r| r.ended < t - yard_core::line::WINDOW_SECS) {
            self.line_runs.pop_front();
        }
    }

    /// Writes the finished run to the history.
    fn write_record(
        &mut self,
        id: &str,
        outcome: Outcome,
        code: i32,
        message: Option<String>,
        error: Option<ErrorHit>,
        failed_lines: Option<&[&str]>,
    ) {
        let Some(def) = self.def_arc(id) else { return };
        let t = now();
        let Some(mut m) = self.rt(id).meta.take() else { return };
        m.close_step(t);
        let run_secs = m.launch_started.map(|s| (t - s).max(0.0)).unwrap_or(0.0);
        let build_secs = if m.build_secs > 0.0 {
            m.build_secs
        } else if m.launch_started.is_none() {
            (t - m.started).max(0.0)
        } else {
            0.0
        };
        let failed_tests = if outcome == Outcome::Failed {
            if let Some(lines) = failed_lines {
                yard_core::errors::failed_tests(lines)
            } else {
                let text = read_tail(&def.log, 4 * 1024 * 1024);
                yard_core::errors::failed_tests(&text.lines().collect::<Vec<_>>())
            }
        } else {
            vec![]
        };
        let log = match crate::runlog::archive_log_no_prune(&def.log, id, m.run) {
            Some((path, dir, dst)) => {
                self.workers.spawn(move || crate::runlog::prune_logs(&dir, &dst, crate::runlog::LOGS_PER_TASK));
                Some(path)
            }
            None => None,
        };
        if matches!(outcome, Outcome::Ok | Outcome::Failed) {
            self.made_up(id);
        }
        let rec = RunRecord {
            run: m.run,
            task: def.id.clone(),
            label: def.label.clone(),
            requested: m.requested,
            started: m.started,
            ended: t,
            outcome,
            code,
            message,
            error,
            steps: m.steps,
            queued_secs: (m.started - m.requested).max(0.0),
            build_secs,
            run_secs,
            peak_mem: m.peak,
            mem_cap: m.mem_cap,
            mem_from: m.mem_from.clone(),
            params: m.params,
            variant: m.variant,
            git: m.git,
            log,
            trigger: if m.scheduled { Trigger::Schedule } else { Trigger::Manual },
            place: m.place.clone(),
            failed_tests,
            shot: None,
        };
        if def.target.is_some() {
            self.delivered(id, outcome, rec.git.as_ref(), rec.message.as_ref(), t);
        }
        if def.heavy && !rec.steps.is_empty() {
            // A server's record lands when it stops, long after its build.
            self.line_runs.push_back(line_run(&rec));
            self.line_runs.make_contiguous().sort_by(|a, b| a.ended.total_cmp(&b.ended));
            self.prune_line(t);
        }
        crate::runlog::append(&rec);
        if def.origin != manifest::Origin::Exec {
            self.history_urgent = true;
        } else {
            self.mark_history_dirty();
        }
        self.run_hook(&rec, &def.tags, &def.dir, None);
        self.send_shot(&def, &rec);
        let end = RunEnd { outcome, code, message: rec.message, log: rec.log };
        self.end_run(rec.run, id, def.log.to_string_lossy().to_string(), end);
        self.history_rev += 1;
        self.dirty = true;
    }

    /// `yard mark`: a run of `id` that happened elsewhere (a deploy by hand,
    /// an agent's), written to the history as one and settling or lighting the
    /// lamp as one: ok at the commit in `git`, or failed with `failed` as its
    /// message.
    fn mark(&mut self, id: &str, failed: Option<String>, git: Result<Option<GitRef>, String>) -> Reply {
        let Some(def) = self.def(id).cloned() else { return Reply::err(format!("no task called {id}")) };
        if self.rt(id).phase.active() {
            return Reply::err(format!("{id} is running; it records itself"));
        }
        let git = match git {
            Ok(g) => g,
            Err(e) => return Reply::err(e),
        };
        let t = now();
        let outcome = if failed.is_some() { Outcome::Failed } else { Outcome::Ok };
        let run = self.take_run_id();
        let rec = RunRecord {
            run,
            task: def.id.clone(),
            label: def.label.clone(),
            requested: t,
            started: t,
            ended: t,
            outcome,
            code: if failed.is_some() { 1 } else { 0 },
            message: failed.clone(),
            error: None,
            steps: vec![],
            queued_secs: 0.0,
            build_secs: 0.0,
            run_secs: 0.0,
            peak_mem: None,
            mem_cap: None,
            mem_from: None,
            params: BTreeMap::new(),
            variant: None,
            git: git.clone(),
            log: None,
            trigger: Trigger::Mark,
            place: None,
            failed_tests: vec![],
            shot: None,
        };
        crate::runlog::append(&rec);
        self.run_hook(&rec, &def.tags, &def.dir, None);
        self.history_rev += 1;
        self.history.task(id).last = Some(LastRun { outcome, at: t, duration: 0.0, message: failed.clone() });
        self.made_up(id);
        if def.target.is_some() {
            self.delivered(id, outcome, git.as_ref(), failed.as_ref(), t);
        }
        match &failed {
            Some(m) => self.light(id, t, Some(m.clone()), None),
            None => {
                self.settle(id);
                let r = self.rt(id);
                r.set(Phase::Ok);
                r.message = None;
                r.error = None;
            }
        }
        self.history_urgent = true;
        self.dirty = true;
        let sha = git.map(|g| g.sha).unwrap_or_default();
        Reply::msg(match failed {
            Some(m) => format!("{id}: marked failed ({m})"),
            None => format!("{id}: marked at {sha}"),
        })
    }

    /// Runs `hooks.on_finish` for a finished run, or `hooks.on_missed` for
    /// one that did not happen, off the event loop, with `YARD_*` variables
    /// describing it. Its output goes to `hooks.log`; a failure becomes a
    /// problem on the board until a later run of the same hook passes.
    /// `peer`: the machine a copied run ended on, for `YARD_PEER`.
    fn run_hook(&self, rec: &RunRecord, tags: &[String], dir: &Path, peer: Option<&str>) {
        let (name, cmd, outcome) = match rec.outcome {
            Outcome::Ok => ("on_finish", &self.cfg.hooks.on_finish, "ok"),
            Outcome::Failed => ("on_finish", &self.cfg.hooks.on_finish, "failed"),
            Outcome::Missed => ("on_missed", &self.cfg.hooks.on_missed, "missed"),
            Outcome::Stopped => return,
        };
        let Some(cmd) = cmd.clone().filter(|c| !c.trim().is_empty()) else { return };
        let trigger = match rec.trigger {
            Trigger::Manual => "manual",
            Trigger::Schedule => "schedule",
            Trigger::Timer => "timer",
            Trigger::Mark => "mark",
        };
        let mut env = self.base_env.clone();
        for (k, v) in [
            ("YARD_TASK", rec.task.clone()),
            ("YARD_LABEL", rec.label.clone()),
            ("YARD_OUTCOME", outcome.to_string()),
            ("YARD_TRIGGER", trigger.to_string()),
            ("YARD_RUN", rec.run.to_string()),
            ("YARD_STARTED", format!("{:.0}", rec.started)),
            ("YARD_ENDED", format!("{:.0}", rec.ended)),
            ("YARD_CODE", rec.code.to_string()),
            ("YARD_MESSAGE", rec.message.clone().unwrap_or_default()),
            ("YARD_ERROR", rec.error.as_ref().map(|e| e.text.clone()).unwrap_or_default()),
            ("YARD_LOG", rec.log.clone().unwrap_or_default()),
            ("YARD_TAGS", tags.join(" ")),
            ("YARD_DIR", dir.to_string_lossy().to_string()),
            ("YARD_PEER", peer.unwrap_or_default().to_string()),
        ] {
            env.insert(k.to_string(), v);
        }
        let hook = Hook {
            name,
            shell: self.shell.clone(),
            cmd,
            env,
            dir: if dir.is_dir() { dir.to_path_buf() } else { paths::home() },
            log: paths::state_dir().join("hooks.log"),
            head: format!("===== {} · {} {} ({trigger}) =====\n", local_time(now()), rec.task, outcome),
            limit: Duration::from_secs(60),
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let problem = run_hook_command(&hook);
            let _ = tx.send(Msg::Hook(name, problem));
            let _ = tx.send(Msg::Wake);
        });
    }

    /// Sends the task's `shot` picture to Lineside when a run finishes ok or
    /// failed and the file exists on disk. Never captures the live screen.
    fn send_shot(&self, def: &TaskDef, rec: &RunRecord) {
        if !matches!(rec.outcome, Outcome::Ok | Outcome::Failed) {
            return;
        }
        let Some(raw) = &def.shot else { return };
        let resolved = paths::expand_in(&substitute(raw, &rec.params), &def.dir);
        if !resolved.is_file() {
            return;
        }
        let prog = find_in_path("lineside", self.base_env.get("PATH").map(String::as_str));
        let task = rec.task.clone();
        let label = rec.label.clone();
        let run = rec.run;
        let from = format!("yard:{task}/{run}");
        let env = self.base_env.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut cmd = Command::new(&prog);
            cmd.arg("add")
                .arg(&resolved)
                .args(["--app", &task, "--what", &label, "--from", &from, "--json"])
                .envs(&env)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) => {
                    eprintln!("switchyard: lineside add for {task} failed: {e}");
                    return;
                }
            };
            let Some(mut stdout) = child.stdout.take() else { return };
            let Some(mut stderr) = child.stderr.take() else { return };
            let out_h = std::thread::spawn(move || {
                let mut buf = String::new();
                let _ = stdout.read_to_string(&mut buf);
                buf
            });
            let err_h = std::thread::spawn(move || {
                let mut buf = String::new();
                let _ = stderr.read_to_string(&mut buf);
                buf
            });
            let deadline = Instant::now() + Duration::from_secs(30);
            let status = loop {
                match child.try_wait() {
                    Ok(Some(s)) => break Some(s),
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                    Err(e) => {
                        eprintln!("switchyard: lineside add for {task} failed: {e}");
                        return;
                    }
                }
            };
            let stdout = out_h.join().unwrap_or_default();
            let stderr = err_h.join().unwrap_or_default();
            match status {
                None => {
                    eprintln!("switchyard: lineside add for {task} timed out after 30s");
                }
                Some(s) if !s.success() => {
                    let why = stderr.trim();
                    if why.is_empty() {
                        eprintln!("switchyard: lineside add for {task} failed ({s})");
                    } else {
                        eprintln!("switchyard: lineside add for {task} failed ({s}): {why}");
                    }
                }
                Some(_) => {
                    let shot = parse_lineside_shot(&stdout, &resolved);
                    if crate::runlog::set_shot(run, &shot) {
                        let _ = tx.send(Msg::ShotAdded(run, shot));
                        let _ = tx.send(Msg::Wake);
                    }
                }
            }
        });
    }

    // ----------------------------------------------------------- the clock

    fn tick(&mut self) {
        let now_i = Instant::now();
        self.last_tick = now_i;
        self.ticks += 1;
        let t = now();
        let flash = self.cfg.ok_flash as f64;
        for r in self.rt.values_mut() {
            if r.phase == Phase::Ok && t - r.since >= flash {
                r.phase = Phase::Idle;
                self.dirty = true;
            }
        }
        let run_tick_due = self.last_run_tick.is_none_or(|last| now_i.duration_since(last) >= Duration::from_secs(1));
        if !self.runs.is_empty() && run_tick_due {
            self.last_run_tick = Some(now_i);
            let ids: Vec<u64> = self.runs.keys().copied().collect();
            let sample = self.ticks.is_multiple_of(2);
            for id in ids {
                self.watch_run(id, sample);
            }
            if sample {
                self.dirty_sample = true;
            }
            if self.ticks.is_multiple_of(10) && self.runs_dirty {
                // What was measured since, in case the daemon is killed.
                self.save_runs();
            }
            self.scan_captures(None);
        } else if !self.queue.is_empty() && run_tick_due {
            self.last_run_tick = Some(now_i);
        } else if self.runs.is_empty() && self.queue.is_empty() {
            self.last_run_tick = None;
        }
        self.mind_timeouts(t);
        self.mind_stalls();
        self.tick_probes(t);
        self.tick_peers(t);
        self.fire_due(t);
        self.mind_the_clock(t);
        // Watched timers: every 30 seconds, every 2 while one is running.
        let busy = self.tstate.values().any(|s| s.active);
        let every = Duration::from_secs(if busy { 2 } else { 30 });
        if !self.watch.is_empty() && !self.timers_busy && self.timers_at.is_none_or(|a| a.elapsed() >= every) {
            self.refresh_timers();
        }
        self.drop_orphans();
        self.tick_places();
        if !self.queue.is_empty() {
            self.schedule();
        }
        let look = match self.reload_at {
            Some(at) => now_i >= at,
            None => !self.cfg_watch.is_active() || self.looked.elapsed() >= CONFIG_LOOK,
        };
        if look {
            self.reload_at = None;
            self.reload_changed();
            if self.settling.is_some() {
                self.reload_at = Some(Instant::now() + CONFIG_SETTLE);
            } else {
                if self.rearm_watch {
                    self.rearm_watch = false;
                    self.cfg_watch.update(&self.cfg);
                }
                if !self.cfg_watch.is_active() {
                    self.reload_at = Some(Instant::now() + CONFIG_POLL);
                }
            }
        }
        if self.board_visible && self.git_at.is_none_or(|g| g.elapsed() > Duration::from_secs(30)) {
            self.refresh_git(false);
        }
        if self.board_visible
            && self.cfg.inspection.is_some()
            && self.insp.status_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(60))
        {
            self.inspect_refresh(false);
        }
        if now_i >= self.next_expire {
            self.expire();
            self.next_expire = Instant::now() + EXPIRE_EVERY;
        }
        if self.battery_at.is_none_or(|a| now_i.duration_since(a) >= BATTERY_EVERY) {
            self.battery_at = Some(now_i);
            let next = crate::sys::host_battery();
            if next != self.battery {
                self.battery = next;
                self.dirty = true;
            }
        }
        if self.history_dirty && self.history_dirty_since.is_some_and(|at| now_i.duration_since(at) >= HISTORY_SAVE_DELAY) {
            self.save_history();
        }
    }

    fn save_history(&mut self) {
        self.saver.save(&self.history);
        self.history_dirty = false;
        self.history_urgent = false;
        self.history_dirty_since = None;
    }

    /// Drops what old execs left: their entries here, their logs on a thread.
    fn expire(&mut self) {
        let t = now();
        if self.history.expire_execs(t) {
            self.mark_history_dirty();
        }
        if let Ok(mut r) = self.recent.lock() {
            r.expire(t);
        }
        let mut keep: std::collections::HashSet<PathBuf> = self.tasks.iter().map(|t| t.log.clone()).collect();
        // A task may be called exec_something; its copies are not an exec's.
        let own = self.tasks.iter().filter(|t| t.origin != manifest::Origin::Exec);
        keep.extend(own.map(|t| crate::runlog::copies_of(&t.id)));
        let logs = self.cfg.log_dir();
        let hooks = paths::state_dir().join("hooks.log");
        let probe_changes = probes::changes_file();
        std::thread::spawn(move || {
            crate::runlog::expire(&logs, &keep, std::time::SystemTime::now());
            crate::runlog::keep_small_at(&hooks, crate::runlog::HOOKS_MAX_BYTES, crate::runlog::HOOKS_KEEP_BYTES);
            crate::runlog::keep_small_at(&probe_changes, crate::runlog::HOOKS_MAX_BYTES, crate::runlog::HOOKS_KEEP_BYTES);
            crate::runlog::expire_records(t);
        });
    }

    /// Works out each scheduled task's next run, again only when its schedule
    /// changed. A task that is new here, at start above all, goes by the run
    /// last planned for it: one that has not happened is due now, and the tick
    /// decides whether it is too late for it. On the daemon's first pass a
    /// `catch_up` task whose slot came round since its last run is due too.
    /// The tick comes after running units have been adopted, so one still
    /// running is left alone.
    fn plan(&mut self, boot: bool) {
        let t = now();
        for def in self.tasks.clone() {
            let text = def.schedule.as_ref().map(|s| s.text().to_string());
            let fresh = boot || self.rt(&def.id).planned.is_none();
            if self.rt(&def.id).planned == text && !boot {
                continue;
            }
            self.rt(&def.id).planned = text.clone();
            let Some(s) = &def.schedule else {
                self.set_due(&def.id, None);
                continue;
            };
            let ran = self.history.last_used(&def.id);
            let left = self.history.tasks.get(&def.id).and_then(|h| h.due.clone()).filter(|d| fresh && Some(&d.schedule) == text.as_ref());
            let due = match left {
                Some(d) if ran.is_none_or(|r| r < d.at) && d.at <= t => Some(d.at),
                _ if boot && def.catch_up && ran.and_then(|r| s.next_unix(r)).is_some_and(|n| n <= t) => Some(t),
                _ => s.next_unix(t),
            };
            self.set_due(&def.id, due);
        }
    }

    fn set_due(&mut self, id: &str, at: Option<f64>) {
        let r = self.rt(id);
        r.next_due = at;
        let due = r.planned.clone().zip(at).map(|(schedule, at)| Due { schedule, at });
        if self.history.tasks.get(id).and_then(|h| h.due.as_ref()) != due.as_ref() {
            self.history.task(id).due = due;
            self.mark_history_dirty();
        }
    }

    /// A clock set back or ahead, or another timezone, moves every slot. Going
    /// back less than three hours changes nothing: those slots have run.
    fn mind_the_clock(&mut self, t: f64) {
        let before = self.clock.0;
        let check_off = t < before || self.clock_checked.elapsed() >= Duration::from_secs(60);
        let new_offset = if check_off {
            self.clock_checked = Instant::now();
            utc_offset()
        } else {
            self.clock.1
        };
        let old_offset = self.clock.1;
        self.clock = (t, new_offset);
        if before - t < 3.0 * 3600.0 && old_offset == new_offset {
            return;
        }
        for def in self.tasks.clone() {
            if let Some(s) = &def.schedule {
                self.set_due(&def.id, s.next_unix(t));
            }
        }
        self.dirty = true;
    }

    /// Kills the steps of every run past its task's `timeout`, or
    /// `mainline.exec_timeout` for execs without their own timeout or opt-out.
    /// It fails with that as its reason; it is not a stop, so hooks and alarms
    /// hear of it.
    fn mind_timeouts(&mut self, t: f64) {
        let exec_default = self.cfg.mainline.exec_timeout_secs();
        let over: Vec<(u64, String, f64)> = self
            .runs
            .values()
            .filter(|r| r.phase == RunPhase::Build && !r.stopping && !r.timed_out && r.starting.is_none())
            .filter_map(|r| {
                let def = self.def(&r.task)?;
                let limit = def.timeout.or_else(|| {
                    let ours =
                        def.origin == manifest::Origin::Exec && !def.no_timeout && r.place.as_deref() != Some(yard_core::config::SERVED);
                    ours.then_some(exec_default).flatten()
                })?;
                (t - r.started > limit).then(|| (r.id, r.task.clone(), limit))
            })
            .collect();
        for (run, task, limit) in over {
            self.rt(&task).why = Some(format!("ran past its {} timeout", manifest::span_text(limit)));
            let Some(rec) = self.runs.get_mut(&run) else { continue };
            rec.timed_out = true;
            self.runs_dirty = true;
            if rec.place.is_some() {
                let _ = std::fs::write(stop_file(rec.id), "");
                rec.stop_asked.get_or_insert_with(Instant::now);
            } else {
                let h = rec.handle.clone();
                self.sup.stop(&h);
            }
            eprintln!("switchyard: {task}: ran past its timeout; killed");
        }
    }

    /// Calls a heavy build stalled once it has gone `mainline.stall` with no
    /// new output and smoothed CPU below `STALL_CORES` (or missing CPU during
    /// setup steps), or `mainline.stall_silent` with no new output regardless
    /// of CPU. Stops it once `mainline.stall_stop` passes and fails saying so.
    /// A task with its own `timeout` is left to it, and a run served for
    /// another machine is that machine's to stop: it sees the same quiet.
    fn mind_stalls(&mut self) {
        let stall = self.cfg.mainline.stall_secs();
        let silent = self.cfg.mainline.stall_silent_secs();
        let stop = self.cfg.mainline.stall_stop_secs();
        if stall.is_none() && silent.is_none() {
            for r in self.rt.values_mut().filter(|r| r.stalled) {
                r.stalled = false;
                r.stalled_for = 0.0;
                r.message = None;
                self.dirty = true;
            }
            return;
        }
        let runs: Vec<(u64, String, bool)> = self
            .runs
            .values()
            .filter(|r| r.phase == RunPhase::Build && r.heavy && !r.stopping && !r.timed_out && r.starting.is_none())
            .map(|r| (r.id, r.task.clone(), r.place.as_deref() != Some(yard_core::config::SERVED)))
            .collect();
        for (run, task, ours) in runs {
            let own_limit = self.def(&task).is_some_and(|d| d.timeout.is_some());
            let r = self.rt(&task);
            let idle_hit = stall.is_some_and(|s| r.quiet >= s);
            let silent_hit = silent.is_some_and(|s| r.log_quiet >= s);
            if !idle_hit && !silent_hit {
                if std::mem::take(&mut r.stalled) {
                    r.stalled_for = 0.0;
                    r.message = None;
                    eprintln!("switchyard: {task}: busy again");
                    self.dirty = true;
                }
                continue;
            }
            let (kind, secs, stop_at) = if idle_hit {
                let kind = match r.step.as_ref().map(|s| s.name.as_str()) {
                    Some(name @ ("sync" | "image" | "output")) if r.cpu.is_none() => format!("no output in {name}"),
                    _ => "no output or CPU".to_string(),
                };
                (kind, r.quiet, stop)
            } else {
                ("no output".to_string(), r.log_quiet, stop.zip(silent).map(|(st, si)| st.max(si)))
            };
            let quiet = yard_core::status::minutes(secs);
            let said = format!("stalled: {kind} for {quiet}");
            let changed = r.message.as_deref() != Some(said.as_str());
            if changed && !r.stalled {
                eprintln!("switchyard: {task}: {said}");
            }
            let due = ours && !own_limit && stop_at.is_some_and(|s| secs >= s);
            r.stalled = true;
            r.stalled_for = secs;
            r.message = Some(said);
            if changed {
                self.dirty = true;
            }
            if !due {
                continue;
            }
            let r = self.rt(&task);
            r.why = Some(format!("stalled: {kind} for {quiet}; stopped"));
            let Some(rec) = self.runs.get_mut(&run) else { continue };
            rec.timed_out = true;
            self.runs_dirty = true;
            if rec.place.is_some() {
                let _ = std::fs::write(stop_file(rec.id), "");
                rec.stop_asked.get_or_insert_with(Instant::now);
            } else {
                let h = rec.handle.clone();
                self.sup.stop(&h);
            }
            eprintln!("switchyard: {task}: stalled for {quiet}; stopped");
        }
    }

    /// Scheduled runs from `at` on did not happen. One record in the History
    /// for the gap, however many slots it took, and the tile and the bar say
    /// so until a run finishes.
    fn miss(&mut self, id: &str, at: f64, runs: u32, why: &str) {
        let t = now();
        let label = self.def(id).map(|d| d.label.clone()).unwrap_or_else(|| id.to_string());
        let slot = yard_core::schedule::next_label(at, t);
        let message = match runs {
            1 => format!("the {slot} run did not happen: {why}"),
            n => format!("{n} runs from {slot} on did not happen: {why}"),
        };
        eprintln!("switchyard: {id}: {message}");
        let run = self.take_run_id();
        let rec = RunRecord {
            run,
            task: id.to_string(),
            label,
            requested: at,
            started: t,
            ended: t,
            outcome: Outcome::Missed,
            code: 0,
            message: Some(message),
            error: None,
            steps: vec![],
            queued_secs: 0.0,
            build_secs: 0.0,
            run_secs: 0.0,
            peak_mem: None,
            mem_cap: None,
            mem_from: None,
            params: BTreeMap::new(),
            variant: None,
            git: None,
            log: None,
            trigger: Trigger::Schedule,
            place: None,
            failed_tests: vec![],
            shot: None,
        };
        crate::runlog::append(&rec);
        if let Some(def) = self.def(id) {
            self.run_hook(&rec, &def.tags, &def.dir, None);
        }
        self.history_rev += 1;
        self.overdue(id, at, runs, why);
    }

    fn overdue(&mut self, id: &str, at: f64, runs: u32, why: &str) {
        let m = self.history.task(id).missed.get_or_insert_with(|| Missed { at, ..Default::default() });
        m.runs += runs;
        m.why = why.to_string();
        self.history_urgent = true;
        self.dirty = true;
    }

    /// Starts every scheduled task whose time has come, like a click would.
    fn fire_due(&mut self, t: f64) {
        let due: Vec<(Arc<TaskDef>, f64)> = self
            .tasks
            .iter()
            .filter_map(|d| {
                let at = self.rt.get(&d.id)?.next_due?;
                (d.schedule.is_some() && t >= at).then(|| (d.clone(), at))
            })
            .collect();
        for (def, at) in due {
            let (id, Some(s)) = (def.id.clone(), def.schedule.as_ref()) else { continue };
            let runs = s.slots(at, t);
            self.set_due(&id, s.next_unix(t));
            // On disk at once, so that a crash does not find it due again.
            self.history_urgent = true;
            self.dirty = true;
            if t - at > CLOCK_JUMP_SECS {
                continue;
            }
            if t - at > LATE_SECS && !def.catch_up && !self.unapproved.contains_key(&id) {
                self.miss(&id, at, runs, "the machine was asleep or Switchyard was not running");
                continue;
            }
            if self.unapproved.contains_key(&id) {
                let why = "its schedule is not approved";
                // One gap, until it is.
                match self.history.tasks.get(&id).is_some_and(|h| h.missed.is_some()) {
                    true => self.overdue(&id, at, runs, why),
                    false => self.miss(&id, at, runs, why),
                }
                continue;
            }
            let r = self.rt(&id);
            if r.phase.active() {
                let asked = r.requested.or(r.meta.as_ref().map(|m| m.requested));
                let same = r.overlapped.is_some() && r.overlapped == asked;
                r.overlapped = asked;
                let why = "the last run was still going";
                if same {
                    self.overdue(&id, at, runs, why);
                } else {
                    self.miss(&id, at, runs, why);
                }
                continue;
            }
            let _ = self.request_run(&id, Pending { scheduled: true, ..Default::default() });
        }
        // One-off runs. One that finds its task building or queued waits for
        // the next tick; a running one restarts, as a click would, unless a
        // click would do nothing (`rerun = "ignore"`): then it waits too.
        let due: Vec<(String, Later)> =
            self.history.later.iter().filter(|(_, l)| t >= l.at).map(|(id, l)| (id.clone(), l.clone())).collect();
        for (id, l) in due {
            let Some(def) = self.def(&id) else {
                // Its file may only be half saved.
                if self.clean {
                    self.lost_booking(&id, &l, "its task is gone");
                }
                continue;
            };
            let ignores = def.rerun == Rerun::Ignore;
            let under_way = self.runs.values().any(|r| r.task == id && (r.starting.is_some() || r.stopping));
            let phase = self.rt(&id).phase;
            if under_way || matches!(phase, Phase::Building | Phase::Queued | Phase::Waiting) || (phase == Phase::Running && ignores) {
                continue;
            }
            let p = Pending {
                params: l.params.clone(),
                variant: l.variant.clone(),
                clean: l.clean,
                scheduled: true,
                booked: Some(l.at),
                ..Default::default()
            };
            self.dirty = true;
            let r = self.request_run(&id, p);
            if let Some(e) = r.error {
                self.lost_booking(&id, &l, &e);
            } else if self.queue.contains(&id) {
                // On disk with the queue from here on.
                self.save_queue();
                self.unbook(&id, l.at);
            }
        }
    }

    /// A booking that can never be kept.
    fn lost_booking(&mut self, id: &str, l: &Later, why: &str) {
        self.unbook(id, l.at);
        self.miss(id, l.at, 1, why);
    }

    // ----------------------------------------------------------- watched timers

    /// The `[[timer]]` entries that can become tiles, with a problem for each
    /// that cannot.
    fn usable_timers(&mut self) -> Vec<TimerConfig> {
        let file = paths::tilde(&paths::config_file());
        let mut out: Vec<TimerConfig> = vec![];
        if !cfg!(target_os = "linux") && !self.cfg.timers.is_empty() {
            self.problems.push(Problem { file, message: "[[timer]] entries are watched on Linux only".into() });
            return out;
        }
        for w in &self.cfg.timers {
            let id = w.id();
            let why = if !manifest::valid_id(&id) {
                Some(format!("timer \"{}\": id \"{id}\" may only use letters, digits, '-', '_' and '.'; set `id`", w.unit))
            } else if self.tasks.iter().any(|t| t.id == id) || out.iter().any(|o| o.id() == id) {
                Some(format!("timer \"{}\": the id \"{id}\" is taken; set `id`", w.unit))
            } else {
                None
            };
            match why {
                Some(m) => self.problems.push(Problem { file: file.clone(), message: m }),
                None => out.push(w.clone()),
            }
        }
        out
    }

    fn refresh_timers(&mut self) {
        self.timers_busy = true;
        self.timers_at = Some(Instant::now());
        let watch: Vec<(String, String, Option<timers::Scope>)> = self
            .watch
            .iter()
            .map(|w| {
                let id = w.id();
                let scope = self.tstate.get(&id).and_then(|s| s.scope);
                (id, w.name().to_string(), scope)
            })
            .collect();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Timers(timers::read(&watch)));
        });
    }

    /// Folds a fresh read into the tiles. A run that finished since the last
    /// one History knows of becomes a record, with its journal as the log.
    fn apply_timers(&mut self, states: Vec<TimerState>) {
        for s in states {
            let Some(w) = self.watch.iter().find(|w| w.id() == s.id).cloned() else { continue };
            let id = s.id.clone();
            if self.tstate.get(&id) != Some(&s) {
                self.dirty = true;
            }
            self.tstate.insert(id.clone(), s.clone());
            if s.scope.is_none() {
                continue;
            }
            let r = self.rt(&id);
            if s.active {
                if r.phase != Phase::Running {
                    r.set(Phase::Running);
                    r.since = s.started.unwrap_or_else(now);
                    r.message = None;
                }
                continue;
            }
            if r.phase == Phase::Running {
                self.rest(&id);
            }
            let Some((outcome, message)) = s.outcome() else { continue };
            let exited = s.exited.unwrap_or_else(now);
            let seen = self.history.tasks.get(&id).and_then(|h| h.last.as_ref()).map(|l| l.at);
            if seen.is_some_and(|a| exited <= a + 0.5) {
                continue;
            }
            if !self.journals.insert(id.clone()) {
                continue;
            }
            // The journal can be long: read, write, scan errors, and archive off the event loop.
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let started = s.started.unwrap_or(exited);
                let journal = timers::journal(s.scope.unwrap_or(timers::Scope::User), &s.service, started, exited);
                let label = w.label.clone().unwrap_or_else(|| w.name().to_string());
                let log = timer_log(&id);
                if let Some(d) = log.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                let mut text = format!("===== switchyard · {label} · {} =====\n", local_time(started));
                text.push_str(&journal);
                let _ = std::fs::write(&log, &text);
                let error = (outcome == Outcome::Failed).then(|| find_first_error(&text.lines().collect::<Vec<_>>(), &[], None)).flatten();
                let archived_log = crate::runlog::archive_log(&log, &id, exited as u64);
                let _ = tx.send(Msg::Journal(Box::new(TimerRun { timer: w, state: s, outcome, message, exited, error, archived_log })));
            });
        }
    }

    fn timer_finished(&mut self, run: TimerRun) {
        let TimerRun { timer: w, state: s, outcome, message, exited, error, archived_log } = run;
        let id = w.id();
        let label = w.label.clone().unwrap_or_else(|| w.name().to_string());
        let started = s.started.unwrap_or(exited);
        let message = (!message.is_empty()).then_some(message);
        let t = now();
        let run = exited as u64;
        let rec = RunRecord {
            run,
            task: id.clone(),
            label: label.clone(),
            requested: started,
            started,
            ended: exited,
            outcome,
            code: if outcome == Outcome::Ok { 0 } else { s.status.max(1) },
            message: message.clone(),
            error: error.clone(),
            steps: vec![],
            queued_secs: 0.0,
            build_secs: 0.0,
            run_secs: (exited - started).max(0.0),
            peak_mem: None,
            mem_cap: None,
            mem_from: None,
            params: BTreeMap::new(),
            variant: None,
            git: None,
            log: archived_log,
            trigger: Trigger::Timer,
            place: None,
            failed_tests: vec![],
            shot: None,
        };
        crate::runlog::append(&rec);
        self.run_hook(&rec, &w.tags, &paths::home(), None);
        self.history_rev += 1;
        self.history.record_start(&id, started);
        self.history.task(&id).last =
            Some(LastRun { outcome, at: exited, duration: (exited - started).max(0.0), message: message.clone() });
        self.mark_history_dirty();
        self.dirty = true;
        match outcome {
            Outcome::Ok => {
                self.settle(&id);
                let r = self.rt(&id);
                r.set(if t - exited < 60.0 { Phase::Ok } else { Phase::Idle });
                r.message = None;
                r.error = None;
            }
            _ => {
                self.light(&id, exited, message.clone(), error.clone());
                // An old failure seen at start lights the tile; only a fresh one pops up.
                if t - exited < 300.0 {
                    let body = [message.unwrap_or_default(), error.map(|e| e.text).unwrap_or_default()].join("\n");
                    self.notify_failure(&id, format!("{label} failed"), body.trim().to_string());
                }
            }
        }
    }

    fn control_timer(&mut self, id: &str, verb: &str) -> Reply {
        let Some(s) = self.tstate.get(id).cloned() else {
            return Reply::err(format!("{id} has not been read yet; try again in a moment"));
        };
        let Some(scope) = s.scope else {
            return Reply::err(format!("{id}: no such timer"));
        };
        match timers::control(scope, verb, &s.service) {
            Ok(()) => {
                self.timers_at = None;
                Reply::msg(format!("{} {}", if verb == "start" { "started" } else { "stopping" }, s.service))
            }
            Err(e) => Reply::err(e),
        }
    }

    fn timer_view(&self, w: &TimerConfig, t: f64) -> TaskView {
        let id = w.id();
        let empty = TaskRt::default();
        let r = self.rt.get(&id).unwrap_or(&empty);
        let s = self.tstate.get(&id);
        let service = s.map(|s| s.service.clone()).unwrap_or_default();
        let user = s.and_then(|s| s.scope) != Some(timers::Scope::System);
        TaskView {
            id: id.clone(),
            label: w.label.clone().unwrap_or_else(|| w.name().to_string()),
            description: w.description.clone().or_else(|| s.map(|s| s.description.clone()).filter(|d| !d.is_empty())).unwrap_or_default(),
            tags: w.tags.clone(),
            pin: None,
            heavy: false,
            confirm: Confirm::None,
            stop_confirm: Confirm::None,
            shelf: false,
            stale: false,
            phase: r.phase,
            since: r.since,
            step: None,
            message: r.message.clone(),
            error: r.error.clone(),
            mem: None,
            cpu: None,
            mem_history: vec![],
            last: self.history.tasks.get(&id).and_then(|h| h.last.clone()),
            typical: None,
            params: vec![],
            variants: vec![],
            has_clean: false,
            has_run: false,
            log: timer_log(&id).to_string_lossy().to_string(),
            dir: paths::home().to_string_lossy().to_string(),
            git: None,
            last_used: self.history.last_used(&id),
            frecency: 0.0,
            queue_pos: None,
            command: format!("systemctl {}start {service}", if user { "--user " } else { "" }),
            schedule: Some(format!("{}.timer", w.name())),
            next_run: s.and_then(|s| s.next),
            next_label: s.and_then(|s| s.next).map(|n| yard_core::schedule::next_label(n, t)),
            overdue: None,
            approval: None,
            watched: true,
            target: None,
            repo_targets: vec![],
            place: None,
            machine: None,
            unreachable: None,
            stalled: None,
        }
    }

    fn watch_run(&mut self, id: u64, sample: bool) {
        let Some(rec) = self.runs.get(&id).filter(|r| r.starting.is_none()) else { return };
        let handle = rec.handle.clone();
        let task = rec.task.clone();
        let building = rec.phase == RunPhase::Build;
        let place = rec.place.clone();
        // A heavy build's log, to tell a quiet one from one that works.
        let log_len =
            if building && rec.heavy { self.def(&task).and_then(|d| std::fs::metadata(&d.log).ok()).map(|m| m.len()) } else { None };
        let mut usage = self.sup.poll(&handle);
        let mut peak = usage.mem;
        if let Some(p) = &place {
            // What the runner uses here is nothing; the container's is the load.
            let u = self.place_usage(p, id);
            usage.cpu = u.cpu.map(|c| c * 100.0);
            usage.mem = u.mem;
            peak = u.peak;
        }
        let place_unreachable = place.as_deref().filter(|p| *p != yard_core::config::SERVED).is_some_and(|p| {
            self.places
                .iter()
                .find(|c| c.name == p)
                .and_then(|c| self.peers.iter().find(|q| q.cfg.name == c.peer_name()))
                .is_some_and(|q| q.state().0 != "up")
        });
        if usage.alive {
            if let Some(rec) = self.runs.get_mut(&id) {
                rec.gone_since = None;
            }
            let mut mark_runs_dirty = false;
            let r = self.rt(&task);
            r.mem = usage.mem;
            if let (Some(m), Some(peak)) = (r.meta.as_mut(), peak) {
                let next_peak = m.peak.unwrap_or(0).max(peak);
                if m.peak != Some(next_peak) {
                    m.peak = Some(next_peak);
                    mark_runs_dirty = true;
                }
            }
            r.cpu = usage.cpu;
            if building {
                if let Some(c) = usage.cpu {
                    r.cpu_hist.push_back(c / 100.0);
                    while r.cpu_hist.len() > CPU_WINDOW {
                        r.cpu_hist.pop_front();
                    }
                    if r.cpu_hist.len() >= CPU_WINDOW / 2 {
                        let avg = r.cpu_hist.iter().sum::<f32>() / r.cpu_hist.len() as f32;
                        if let Some(m) = r.meta.as_mut() {
                            let next_b = m.busiest.unwrap_or(0.0).max(avg);
                            if m.busiest != Some(next_b) {
                                m.busiest = Some(next_b);
                                mark_runs_dirty = true;
                            }
                        }
                    }
                }
            }
            let seen = Instant::now();
            let avg_cpu = (!r.cpu_hist.is_empty()).then(|| r.cpu_hist.iter().sum::<f32>() / r.cpu_hist.len() as f32);
            let setup_step = r.step.as_ref().is_some_and(|s| matches!(s.name.as_str(), "sync" | "image" | "output"));
            let (dt, same_log) = match (r.quiet_seen, log_len) {
                (Some((at, len)), Some(now_len)) if len == now_len => (seen.duration_since(at).as_secs_f64().min(STALL_STEP_SECS), true),
                _ => (0.0, false),
            };
            advance_quiet(
                &mut r.quiet,
                &mut r.log_quiet,
                dt,
                same_log,
                StallTick { cpu_sample: usage.cpu, avg_cpu, setup_step, place_unreachable },
            );
            r.quiet_seen = log_len.map(|l| (seen, l));
            if sample {
                if let Some(m) = usage.mem {
                    r.mem_hist.push_back(m);
                    while r.mem_hist.len() > 60 {
                        r.mem_hist.pop_front();
                    }
                }
            }
            if mark_runs_dirty {
                self.runs_dirty = true;
            }
            return;
        }
        let Some(rec) = self.runs.get_mut(&id) else { return };
        let since = *rec.gone_since.get_or_insert_with(Instant::now);
        if since.elapsed() < Duration::from_millis(1500) {
            return;
        }
        // Gone, and the runner did not report. Find out why.
        let rec = rec.clone();
        let phase = match rec.phase {
            RunPhase::Build => "build",
            RunPhase::Launch => "launch",
        };
        if let Ok(t) = std::fs::read_to_string(exit_file(rec.id, phase)) {
            let mut lines = t.lines();
            let mut it = lines.next().unwrap_or_default().split_whitespace();
            let code = it.next().and_then(|c| c.parse().ok()).unwrap_or(1);
            let oom = it.next() == Some("1") || (place.is_none() && self.sup.post_mortem(&handle) == Ended::Oom);
            // "down <why>": its place could not be reached and nothing ran;
            // "lost <why>": it went away while the job ran there.
            let down = lines.next().and_then(|l| l.split_once(' ')).map(|(k, why)| (why.to_string(), k == "down"));
            self.finished(rec.id, code, oom, down);
            return;
        }
        match self.sup.post_mortem(&handle) {
            Ended::Code(-1) => {
                // Still running after all (systemd): look again next tick.
                if let Some(r) = self.runs.get_mut(&id) {
                    r.gone_since = None;
                }
            }
            Ended::Oom => self.finished(rec.id, 137, true, None),
            Ended::Code(c) => self.finished(rec.id, c, false, None),
            Ended::Unknown => self.finished(rec.id, if rec.stopping { 0 } else { 1 }, false, None),
        }
    }

    /// Looks for captured parameters in what running tasks logged since the
    /// last look, or in the rest of `ended`'s log, now that it is over.
    fn scan_captures(&mut self, ended: Option<&str>) {
        if ended.is_none() && !self.ticks.is_multiple_of(2) {
            return;
        }
        let most = if ended.is_some() { 8 << 20 } else { 512 * 1024 };
        let mut found: Vec<(String, String, String, usize)> = vec![];
        let mut to_scan: Vec<(String, String, Vec<(String, String, usize)>)> = vec![];
        for def in &self.tasks {
            if !def.params.iter().any(|p| p.capture.is_some()) || ended.is_some_and(|id| id != def.id) {
                continue;
            }
            let Some(r) = self.rt.get_mut(&def.id) else { continue };
            if !r.phase.active() || r.run.is_none() {
                continue;
            }
            let Ok(mut f) = std::fs::File::open(&def.log) else { continue };
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            if len < r.capture_offset {
                r.capture_offset = 0;
            }
            if len == r.capture_offset {
                continue;
            }
            let _ = f.seek(SeekFrom::Start(r.capture_offset));
            let mut buf = vec![];
            let _ = f.take(most).read_to_end(&mut buf);
            // Only consume whole lines, while there is more to come.
            let end = match ended {
                Some(_) => buf.len(),
                None => buf.iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0),
            };
            r.capture_offset += end as u64;
            if end == 0 {
                continue;
            }
            let text = String::from_utf8_lossy(&buf[..end]).into_owned();
            let caps = def.params.iter().filter_map(|p| Some((p.name.clone(), p.capture.clone()?, p.history))).collect();
            to_scan.push((def.id.clone(), text, caps));
        }
        for (id, text, caps) in to_scan {
            for (pname, pat, keep) in caps {
                let Some(re) = self.cached_regex(&pat) else { continue };
                for line in text.lines() {
                    if let Some(c) = re.captures(line) {
                        let v = c.name("value").or_else(|| c.get(1)).map(|m| m.as_str().to_string());
                        if let Some(v) = v {
                            found.push((id.clone(), pname.clone(), v, keep));
                        }
                    }
                }
            }
        }
        let t = now();
        for (id, param, v, keep) in found {
            self.history.record_param(&id, &param, &v, t, keep);
            self.mark_history_dirty();
            self.dirty = true;
        }
    }

    fn refresh_git(&mut self, force: bool) {
        if self.git_busy && !force {
            return;
        }
        self.git_busy = true;
        self.git_at = Some(Instant::now());
        let mut dirs: Vec<PathBuf> = self.tasks.iter().filter(|t| t.origin != manifest::Origin::Script).map(|t| t.dir.clone()).collect();
        dirs.sort();
        dirs.dedup();
        // Each target's delivered commit, to count how far its repo has moved on.
        let targets: Vec<(String, PathBuf, String)> = self
            .tasks
            .iter()
            .filter(|t| t.target.is_some())
            .filter_map(|t| {
                let d = self.history.tasks.get(&t.id)?.delivered.as_ref()?;
                Some((t.id.clone(), t.dir.clone(), d.sha.clone()))
            })
            .collect();
        self.git_gen += 1;
        let gen = self.git_gen;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let res: Vec<(PathBuf, Option<GitInfo>)> = dirs
                .into_iter()
                .map(|d| {
                    let g = sys::git_info(&d);
                    (d, g)
                })
                .collect();
            let behind: Vec<(String, Option<u32>)> =
                targets.into_iter().map(|(id, dir, sha)| (id, sys::commits_since(&dir, &sha))).collect();
            let _ = tx.send(Msg::Behind(gen, behind));
            let _ = tx.send(Msg::Git(res));
        });
    }

    // ----------------------------------------------------------- output

    /// What a task with a target has put there (TargetView).
    fn target_view(&self, id: &str, name: &str) -> TargetView {
        let hist = self.history.tasks.get(id);
        let delivered = hist.and_then(|h| h.delivered.clone());
        // A failure after the last good run means the place didn't get what
        // was asked for. (Before it had a place of its own, the last run said.)
        let last = hist.and_then(|h| h.last.as_ref()).filter(|l| l.outcome == Outcome::Failed);
        let failed = hist
            .and_then(|h| h.undelivered.as_ref())
            .map(|f| (f.message.clone(), f.at))
            .or_else(|| last.map(|l| (l.message.clone(), l.at)))
            .filter(|(_, at)| delivered.as_ref().is_none_or(|d| *at > d.at));
        TargetView {
            name: name.to_string(),
            sha: delivered.as_ref().map(|d| d.sha.clone()),
            dirty: delivered.as_ref().map(|d| d.dirty).unwrap_or(0),
            at: delivered.as_ref().map(|d| d.at),
            behind: self.behind.get(id).copied().flatten(),
            failed: failed.clone().map(|(m, _)| m.unwrap_or_else(|| "failed".into())),
            failed_at: failed.map(|(_, at)| at),
        }
    }

    fn cached_snapshot(&mut self, force: bool) -> (Arc<Snapshot>, Arc<Vec<u8>>) {
        let fresh = !force
            && !self.dirty
            && !self.dirty_sample
            && self.bad_state.is_none()
            && self.snap_cache.as_ref().is_some_and(|(at, _, _)| at.elapsed() < Duration::from_millis(500));
        if fresh {
            if let Some((_, snap, frame)) = &self.snap_cache {
                return (snap.clone(), frame.clone());
            }
        }
        #[derive(Serialize)]
        #[serde(tag = "event", rename_all = "snake_case")]
        enum EventRef<'a> {
            Snapshot(&'a Snapshot),
        }
        let snap = Arc::new(self.snapshot());
        let mut bytes = serde_json::to_vec(&EventRef::Snapshot(&snap)).unwrap_or_default();
        bytes.push(b'\n');
        let frame = Arc::new(bytes);
        self.snap_cache = Some((Instant::now(), snap.clone(), frame.clone()));
        (snap, frame)
    }

    fn snapshot(&self) -> Snapshot {
        let t = now();
        let stale_secs = self.cfg.shelf.stale_days as f64 * 86400.0;
        let repo_targets = group_repo_targets(&self.tasks, |id, name| self.target_view(id, name));
        let tasks: Vec<TaskView> = self
            .tasks
            .iter()
            // An exec shows only while it is queued or running.
            .filter(|def| def.origin != manifest::Origin::Exec || self.rt.get(&def.id).is_some_and(|r| r.phase.active()))
            .map(|def| {
                let empty = TaskRt::default();
                let r = self.rt.get(&def.id).unwrap_or(&empty);
                let hist = self.history.tasks.get(def.stats_id());
                let last_used = self.history.last_used(def.stats_id());
                // The sooner of the schedule and a one-off run, and whether it is the one-off.
                let once = self.history.later.get(&def.id).map(|l| (l.at, true));
                let waits = self.unapproved.get(&def.id);
                let next = match (r.next_due.filter(|_| waits.is_none()).map(|n| (n, false)), once) {
                    (Some(a), Some(b)) => Some(if b.0 < a.0 { b } else { a }),
                    (a, b) => a.or(b),
                };
                TaskView {
                    id: def.id.clone(),
                    label: def.label.clone(),
                    description: def.description.clone(),
                    tags: def.tags.clone(),
                    pin: def.pin,
                    heavy: def.heavy,
                    confirm: def.confirm,
                    stop_confirm: Self::stop_guard_of(def, r),
                    shelf: self.history.shelved.get(&def.id).copied().unwrap_or(def.shelf),
                    stale: def.pin.is_none() && def.schedule.is_none() && last_used.is_some_and(|u| t - u > stale_secs),
                    phase: r.phase,
                    since: r.since,
                    step: r.step.clone(),
                    message: r.message.clone(),
                    stalled: r.stalled.then_some(t - r.stalled_for),
                    error: r.error.clone(),
                    mem: r.mem,
                    cpu: r.cpu,
                    mem_history: r.mem_hist.iter().copied().collect(),
                    last: hist.and_then(|h| h.last.clone()),
                    typical: self.history.typical(def.stats_id()),
                    params: def
                        .params
                        .iter()
                        .map(|p| ParamView {
                            name: p.name.clone(),
                            default: p.default.clone(),
                            choices: p.choices.clone(),
                            history: hist.and_then(|h| h.params.get(&p.name).cloned()).unwrap_or_default(),
                        })
                        .collect(),
                    variants: def
                        .variants
                        .iter()
                        .map(|v| VariantView {
                            name: v.name.clone(),
                            label: v.label.clone(),
                            confirm: v.confirm.unwrap_or(def.confirm),
                            params: v.params.clone(),
                        })
                        .collect(),
                    has_clean: def.clean.is_some(),
                    has_run: def.run.is_some(),
                    log: def.log.to_string_lossy().to_string(),
                    dir: def.dir.to_string_lossy().to_string(),
                    git: self.git.get(&def.dir).cloned(),
                    last_used,
                    frecency: self.history.frecency(def.stats_id(), t),
                    queue_pos: self.queue.iter().position(|q| *q == def.id),
                    command: def.command_preview(),
                    schedule: def.schedule.as_ref().map(|s| s.text().to_string()),
                    next_run: next.map(|(n, _)| n),
                    overdue: self.history.tasks.get(&def.id).and_then(|h| h.missed.as_ref()).map(|m| Overdue {
                        at: m.at,
                        runs: m.runs,
                        label: yard_core::schedule::next_label(m.at, t),
                        why: m.why.clone(),
                    }),
                    approval: waits.map(|state| Approval {
                        state: state.to_string(),
                        file: paths::tilde(&def.source),
                        what: crate::approvals::describe(def),
                    }),
                    watched: false,
                    target: def.target.as_ref().map(|name| self.target_view(&def.id, name)),
                    repo_targets: repo_targets.get(def.dir.as_path()).cloned().unwrap_or_default(),
                    place: r.place.clone(),
                    machine: None,
                    unreachable: None,
                    next_label: next.map(|(n, once)| {
                        let l = yard_core::schedule::next_label(n, t);
                        if once {
                            format!("{l} once")
                        } else {
                            l
                        }
                    }),
                }
            })
            .collect();
        let mut tasks = tasks;
        tasks.extend(self.watch.iter().map(|w| self.timer_view(w, t)));
        let problems = self.collect_problems();
        let mem = sys::meminfo();
        // Here first, then each place's lane in order; `places` says which is where.
        let on_line: Vec<String> =
            self.mainline.iter().chain(self.lane_names().iter().flat_map(|p| self.lanes.get(p).into_iter().flatten())).cloned().collect();
        let mainline = MainlineView {
            current: on_line.first().cloned(),
            beside: on_line.iter().skip(1).cloned().collect(),
            queue: self.queue.iter().cloned().collect(),
            waiting_memory: self.queue.front().is_some_and(|h| self.rt.get(h).is_some_and(|r| r.phase == Phase::Waiting)),
            mem_available: mem.available,
            mem_total: mem.total,
            min_free: self.cfg.mainline.min_free_bytes(),
            cap: if self.mainline.is_empty() {
                self.cfg.mainline.mem_bytes()
            } else {
                self.mainline.iter().map(|id| self.line_mem(id).0).sum()
            },
            current_mem: (!self.mainline.is_empty())
                .then(|| self.mainline.iter().filter_map(|id| self.rt.get(id).and_then(|r| r.mem)).sum()),
            asked: on_line
                .iter()
                .chain(self.queue.iter())
                .filter_map(|id| {
                    let r = self.rt.get(id)?;
                    let at = r.meta.as_ref().map(|m| m.requested).or(r.requested)?;
                    Some((id.clone(), at))
                })
                .collect(),
            recent: self.line_runs.iter().filter(|r| r.ended >= t - yard_core::line::WINDOW_SECS).cloned().collect(),
            max_jobs: self.cfg.mainline.max_jobs,
            show_idle_places: self.cfg.mainline.show_idle_places,
            full: self.mainline.len() >= self.cfg.mainline.max_jobs.max(1) || (!self.queue.is_empty() && self.full.contains(HERE)),
            waits: if self.places.is_empty() && self.serve.is_none() {
                BTreeMap::new()
            } else {
                self.queue
                    .iter()
                    .filter_map(|id| {
                        let lanes = self.def(id)?.place.as_ref().map(|p| p.lanes.clone()).unwrap_or_else(|| vec![HERE.to_string()]);
                        let why = self.waits.get(id).cloned().unwrap_or_default();
                        Some((id.clone(), yard_core::model::LineWait { lanes, why }))
                    })
                    .collect()
            },
        };
        let mut aggregate = Aggregate::from_tasks(&tasks);
        self.beside_tasks(&mut aggregate, &problems);
        let tabs = if self.cfg.tabs.is_empty() {
            vec![TabView { name: "All".into(), tags: vec![] }]
        } else {
            self.cfg.tabs.iter().map(TabView::from).collect()
        };
        Snapshot {
            version: VERSION,
            tasks,
            mainline,
            aggregate,
            tabs,
            problems,
            board: BoardView::from(&self.cfg.board),
            has_editor: !self.cfg.editor.is_empty(),
            has_terminal: !self.cfg.terminal.is_empty(),
            history_rev: self.history_rev,
            inspection: self.cfg.inspection.as_ref().map(|_| self.insp.data.as_ref().map(|d| d.counts(self.insp.rev)).unwrap_or_default()),
            now: t,
            places: self.place_views(),
            probes: self.probe_views(),
            peers: self.peer_views(),
            machine: self.machine.clone(),
            serve: self.serve_view(),
            health: self.health.clone(),
            battery: self.battery,
        }
    }

    /// Minimal local snapshot containing only the fields read by `MachineSummary::of`
    /// and `MachineSummary::add_lists`, skipping `meminfo`, peers, places, serve,
    /// `line_runs`, git, params, variants, frecency, `repo_targets`, and inspection.
    pub(super) fn local_summary_snapshot(&self) -> Snapshot {
        let t = now();
        let empty = TaskRt::default();
        let mut tasks = Vec::with_capacity(self.tasks.len() + self.watch.len());
        for def in &self.tasks {
            let r = self.rt.get(&def.id).unwrap_or(&empty);
            if def.origin == manifest::Origin::Exec && !r.phase.active() {
                continue;
            }
            let hist = self.history.tasks.get(def.stats_id());
            let once = self.history.later.get(&def.id).map(|l| (l.at, true));
            let waits = self.unapproved.get(&def.id);
            let next = match (r.next_due.filter(|_| waits.is_none()).map(|n| (n, false)), once) {
                (Some(a), Some(b)) => Some(if b.0 < a.0 { b } else { a }),
                (a, b) => a.or(b),
            };
            tasks.push(TaskView {
                id: def.id.clone(),
                label: def.label.clone(),
                tags: def.tags.clone(),
                phase: r.phase,
                since: r.since,
                message: r.message.clone(),
                last: hist.and_then(|h| h.last.clone()),
                schedule: def.schedule.as_ref().map(|s| s.text().to_string()),
                next_run: next.map(|(n, _)| n),
                overdue: self.history.tasks.get(&def.id).and_then(|h| h.missed.as_ref()).map(|m| Overdue {
                    at: m.at,
                    runs: m.runs,
                    label: String::new(),
                    why: m.why.clone(),
                }),
                place: r.place.clone(),
                ..Default::default()
            });
        }
        for w in &self.watch {
            let id = w.id();
            let r = self.rt.get(&id).unwrap_or(&empty);
            let s = self.tstate.get(&id);
            tasks.push(TaskView {
                id: id.clone(),
                label: w.label.clone().unwrap_or_else(|| w.name().to_string()),
                tags: w.tags.clone(),
                phase: r.phase,
                since: r.since,
                message: r.message.clone(),
                last: self.history.tasks.get(&id).and_then(|h| h.last.clone()),
                schedule: Some(format!("{}.timer", w.name())),
                next_run: s.and_then(|s| s.next),
                watched: true,
                ..Default::default()
            });
        }
        Snapshot {
            version: VERSION,
            tasks,
            problems: self.collect_problems(),
            now: t,
            probes: self.probe_views(),
            machine: self.machine.clone(),
            health: self.health.clone(),
            battery: self.battery,
            ..Default::default()
        }
    }

    fn collect_problems(&self) -> Vec<Problem> {
        let mut problems = self.problems.clone();
        for p in self.hook_problems.values() {
            problems.push(Problem { file: paths::tilde(&paths::config_file()), message: p.clone() });
        }
        for t in &self.tasks {
            if let Some(state) = self.unapproved.get(&t.id) {
                let schedule = t.schedule.as_ref().map(|s| s.text()).unwrap_or_default();
                problems.push(Problem {
                    file: paths::tilde(&t.source),
                    message: format!(
                        "the schedule of \"{}\" ({schedule}) is {state} and does not run until `yard approve {}`: {}",
                        t.id,
                        t.id,
                        crate::approvals::describe(t).join("; ")
                    ),
                });
            }
        }
        if let Some(message) = &self.approvals.problem {
            if !self.unapproved.is_empty() {
                problems.push(Problem { file: paths::tilde(&paths::state_dir()), message: message.clone() });
            }
        }
        if let Some(b) = self.bad_state.as_ref().filter(|b| b.kept.exists()) {
            problems.push(Problem {
                file: paths::tilde(&paths::state_file()),
                message: format!("could not be read ({}): started empty and kept it as {}", b.why, paths::tilde(&b.kept)),
            });
        }
        for w in &self.watch {
            if self.tstate.get(&w.id()).is_some_and(|s| s.scope.is_none()) {
                problems.push(Problem {
                    file: paths::tilde(&paths::config_file()),
                    message: format!("timer \"{}\": no such timer in the user or system manager", w.unit),
                });
            }
        }
        problems
    }

    fn bar_aggregate(&self) -> Aggregate {
        let empty = TaskRt::default();
        let tasks = self
            .tasks
            .iter()
            .filter(|def| def.origin != manifest::Origin::Exec || self.rt.get(&def.id).is_some_and(|r| r.phase.active()))
            .map(|def| {
                let r = self.rt.get(&def.id).unwrap_or(&empty);
                let overdue =
                    matches!(r.phase, Phase::Idle | Phase::Ok) && self.history.tasks.get(&def.id).is_some_and(|h| h.missed.is_some());
                (def.label.as_str(), r.phase, overdue)
            });
        let timers = self.watch.iter().map(|w| {
            let id = w.id();
            let r = self.rt.get(&id).unwrap_or(&empty);
            let label = w.label.as_deref().unwrap_or_else(|| w.name());
            (label, r.phase, false)
        });
        let mut a = Aggregate::from_items(tasks.chain(timers));
        self.beside_tasks(&mut a, &self.collect_problems());
        a
    }

    /// Adds what is wrong here and is no task: a probe that is down, a file
    /// that cannot be read.
    fn beside_tasks(&self, a: &mut Aggregate, problems: &[Problem]) {
        let down = self.probe_views().into_iter().filter(|p| p.status == yard_core::probe::Status::Down).map(|p| p.label);
        a.add_beside(down, problems.iter().map(|p| p.file.clone()));
    }

    fn bar_line_from(&self, a: &Aggregate) -> String {
        let class = a.class().to_string();
        let count = a.count();
        let icon = &self.cfg.bar.icon;
        let text = match self.cfg.bar.format.get(&class) {
            Some(f) => f.replace("{icon}", icon).replace("{count}", &count.to_string()),
            // Said in the text too: a bar styled before there was such a class
            // would show it as quiet.
            None if class == "overdue" => match count {
                n if self.cfg.bar.show_count && n > 1 => format!("{icon} {n}!"),
                _ => format!("{icon} !"),
            },
            None => {
                if self.cfg.bar.show_count && count > 1 && matches!(a.phase, Phase::Failed | Phase::Building | Phase::Queued) {
                    format!("{icon} {count}")
                } else {
                    icon.clone()
                }
            }
        };
        let line = BarLine { text: text.trim().to_string(), class: class.clone(), tooltip: sys::escape_markup(&a.tooltip()), alt: class };
        serde_json::to_string(&line).unwrap_or_default()
    }

    fn flush(&mut self) {
        if self.queue_dirty {
            self.save_queue();
        }
        if self.history_urgent {
            self.save_history();
        } else if self.history_dirty && self.history_dirty_since.is_none() {
            self.history_dirty_since = Some(Instant::now());
        }
        self.tell_followers();
        self.subs.retain(|s| !s.slot.is_dead());
        self.tell_peers(self.dirty);
        if (!self.dirty && !self.dirty_sample) || self.subs.is_empty() {
            if self.dirty || self.dirty_sample {
                self.snap_cache = None;
            }
            self.dirty = false;
            self.dirty_sample = false;
            return;
        }
        let state_dirty = self.dirty;
        let sample_dirty = self.dirty_sample;
        self.dirty = false;
        self.dirty_sample = false;
        let wants_snapshot = (state_dirty || sample_dirty)
            && self.subs.iter().any(|s| s.kind == SubKind::Snapshot || (s.kind == SubKind::Board && self.board_visible));
        let wants_bar = state_dirty && self.subs.iter().any(|s| s.kind == SubKind::Bar);
        let (snap_frame, bar) = if wants_snapshot {
            let (snap, frame) = self.cached_snapshot(state_dirty || sample_dirty);
            let bar = if wants_bar { self.bar_line_from(&snap.aggregate) } else { String::new() };
            (Some(frame), bar)
        } else if wants_bar {
            self.snap_cache = None;
            (None, self.bar_line_from(&self.bar_aggregate()))
        } else {
            self.snap_cache = None;
            return;
        };
        let bar_frame = if wants_bar {
            let mut b = bar.as_bytes().to_vec();
            b.push(b'\n');
            Some(Arc::new(b))
        } else {
            None
        };
        for s in self.subs.iter_mut() {
            match s.kind {
                SubKind::Bar => {
                    if let Some(ref bf) = bar_frame {
                        if s.last.as_deref() != Some(bar.as_str()) {
                            s.last = Some(bar.clone());
                            s.slot.push_latest(bf.clone());
                        }
                    }
                }
                SubKind::Board if !self.board_visible => {}
                SubKind::Peers => {}
                _ => {
                    if let Some(ref sf) = snap_frame {
                        s.slot.push_latest(sf.clone());
                    }
                }
            }
        }
        self.subs.retain(|s| !s.slot.is_dead());
        if !self.subs.iter().any(|s| s.kind == SubKind::Board) {
            self.board_visible = false;
        }
    }

    /// Answers a Shelf request, off the event loop: it asks the package
    /// manager and the compositor.
    fn shelf_data(&self, mut stream: Stream) {
        // Binds are one socket round trip, so they are read on every request
        // and a compositor config reload shows on the next Shelf open. Tools
        // can mean querying every installed package, so they stay cached.
        let cached = self.shelf.as_ref().filter(|(_, at)| at.elapsed() < Duration::from_secs(600)).map(|(t, _)| t.clone());
        let (cfg, tx) = (self.cfg.shelf.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let tools = cached.unwrap_or_else(|| {
                let mut tools: Vec<ShelfItem> =
                    cfg.extra.iter().map(|t| ShelfItem { name: t.name.clone(), desc: t.desc.clone(), cmd: t.cmd.clone() }).collect();
                if cfg.tools == "pacman" {
                    for t in sys::pacman_tools() {
                        if !tools.iter().any(|x| x.name == t.name) {
                            tools.push(t);
                        }
                    }
                }
                let _ = tx.send(Msg::Tools(tools.clone()));
                tools
            });
            let binds = if cfg.binds { yard_core::hypr::binds() } else { vec![] };
            let binds = binds.into_iter().map(|(k, d)| ShelfItem { name: k, desc: d, cmd: None }).collect();
            let reply = Reply { ok: true, shelf: Some(ShelfData { tools, binds }), ..Default::default() };
            write_reply(&mut stream, reply);
        });
    }

    fn open(
        &mut self,
        what: OpenWhat,
        id: Option<String>,
        file: Option<String>,
        line: Option<u32>,
        tool: Option<String>,
        dir: Option<String>,
    ) -> Reply {
        let def = id.as_deref().and_then(|i| self.def(i)).cloned();
        let dir = match (&def, dir) {
            (Some(d), _) => d.dir.clone(),
            (None, Some(d)) => paths::expand(&d),
            (None, None) => paths::home(),
        };
        let term = self.cfg.terminal.clone();
        let spawn = |argv: Vec<String>, cwd: &Path| -> Reply {
            if argv.is_empty() {
                return Reply::err("nothing configured to open this with");
            }
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]).current_dir(cwd);
            match sys::spawn_detached(c) {
                Ok(()) => Reply::ok(),
                Err(e) => Reply::err(format!("could not start {}: {e}", argv[0])),
            }
        };
        match what {
            OpenWhat::Editor => {
                let target = match &file {
                    Some(f) => {
                        if let Some(rest) = f.strip_prefix("res://") {
                            dir.join(rest)
                        } else {
                            paths::expand_in(f, &dir)
                        }
                    }
                    None => dir.clone(),
                };
                let argv = self
                    .cfg
                    .editor
                    .iter()
                    .map(|a| {
                        a.replace("{file}", &target.to_string_lossy())
                            .replace("{line}", &line.unwrap_or(1).to_string())
                            .replace("{dir}", &dir.to_string_lossy())
                    })
                    .collect();
                spawn(argv, &dir)
            }
            OpenWhat::Terminal => {
                let mut argv = term.clone();
                while argv.last().is_some_and(|a| a == "-e" || a == "--hold" || a == "--") {
                    argv.pop();
                }
                spawn(argv, &dir)
            }
            OpenWhat::Log => {
                // A past run's own log when one is named, else the live one.
                let path = match (&file, &def) {
                    (Some(f), _) => f.clone(),
                    (None, Some(d)) => d.log.to_string_lossy().to_string(),
                    (None, None) => return Reply::err("which task?"),
                };
                let mut argv = term;
                argv.extend(["tail", "-n", "+1", "-f"].map(String::from));
                argv.push(path);
                spawn(argv, &dir)
            }
            OpenWhat::Shot => {
                let Some(path) = file.filter(|f| !f.is_empty()) else {
                    return Reply::err("no picture for this run");
                };
                let p = PathBuf::from(&path);
                if !p.is_file() {
                    return Reply::err(format!("picture is gone: {}", paths::tilde(&p)));
                }
                match sys::open_file(&p) {
                    Ok(()) => Reply::ok(),
                    Err(e) => Reply::err(format!("could not open {}: {e}", paths::tilde(&p))),
                }
            }
            OpenWhat::Tool | OpenWhat::Man => {
                let Some(name) = tool else { return Reply::err("which tool?") };
                let mut argv = term;
                if what == OpenWhat::Man {
                    argv.push("man".into());
                    argv.push(name);
                } else {
                    let cmd = self
                        .shelf
                        .as_ref()
                        .and_then(|(tools, _)| tools.iter().find(|t| t.name == name).and_then(|t| t.cmd.clone()))
                        .unwrap_or(name);
                    argv.extend(["bash".to_string(), "-lc".to_string(), cmd]);
                }
                spawn(argv, &paths::home())
            }
        }
    }

    // ----------------------------------------------------------- inspection

    fn load_inspection_cache(&mut self) {
        if !self.insp.loaded {
            self.insp.loaded = true;
            self.insp.cache =
                std::fs::read_to_string(inspection_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        }
    }

    /// Starts a status sweep over every repo, unless one is running.
    fn inspect_refresh(&mut self, force: bool) {
        let Some(cfg) = self.cfg.inspection.clone() else { return };
        if self.insp.status_busy && !force {
            return;
        }
        self.load_inspection_cache();
        self.insp.status_busy = true;
        self.insp.status_at = Some(Instant::now());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let dirs = crate::inspect::repo_dirs(&cfg);
            let res = crate::inspect::status_sweep(dirs);
            let _ = tx.send(Msg::InspectStatus(res));
        });
    }

    fn inspect_status(&mut self, res: Vec<(PathBuf, Option<Status>)>) {
        self.insp.status_busy = false;
        self.insp.status = res.into_iter().filter_map(|(d, s)| s.map(|s| (d, s))).collect();
        let keep: HashSet<String> = self.insp.status.keys().map(|d| d.to_string_lossy().to_string()).collect();
        let before = self.insp.cache.len();
        self.insp.cache.retain(|k, _| keep.contains(k));
        self.insp.cache_dirty |= before != self.insp.cache.len();
        self.inspect_history();
        self.inspect_assemble();
    }

    /// Reads history for every repo whose HEAD moved or whose read is a day
    /// old, one repo at a time on a low-priority thread.
    fn inspect_history(&mut self) {
        let Some(cfg) = self.cfg.inspection.clone() else { return };
        if self.insp.history_busy {
            return;
        }
        let t = now();
        let due: Vec<(PathBuf, String, Status)> = self
            .insp
            .status
            .iter()
            .filter_map(|(d, s)| {
                let head = s.head.clone()?;
                let fresh =
                    self.insp.cache.get(&d.to_string_lossy().to_string()).is_some_and(|c| c.head == head && t - c.computed_at < 86400.0);
                (!fresh).then(|| (d.clone(), head, s.clone()))
            })
            .collect();
        if due.is_empty() {
            return;
        }
        self.insp.queue = due.iter().map(|(d, _, _)| d.clone()).collect();
        self.insp.history_busy = true;
        self.dirty = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            crate::inspect::lower_priority();
            for (dir, head, status) in due {
                let sig = crate::inspect::history(&dir, &head, &status, &cfg, now());
                if tx.send(Msg::InspectSignals(dir, sig)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Msg::InspectHistoryDone);
        });
    }

    /// Rebuilds the rows; bumps the revision only when something changed.
    fn inspect_assemble(&mut self) {
        let Some(cfg) = self.cfg.inspection.as_ref() else { return };
        let t = now();
        let repos = self
            .insp
            .status
            .iter()
            .map(|(d, s)| {
                let sig = self.insp.cache.get(&d.to_string_lossy().to_string()).cloned();
                yard_core::inspect::evaluate(d, s.clone(), sig, cfg, t)
            })
            .collect();
        let scanning = self.insp.history_busy || self.insp.status_busy;
        let data = yard_core::inspect::assemble(repos, scanning, t);
        let changed =
            self.insp.data.as_ref().is_none_or(|old| old.repos != data.repos || old.tags != data.tags || old.scanning != data.scanning);
        if changed {
            self.insp.rev += 1;
            self.dirty = true;
        }
        self.insp.last_assemble = Some(Instant::now());
        self.insp.data = Some(data);
    }

    fn inspect_save_sync(&mut self) {
        if !self.insp.cache_dirty && self.insp.saved_gen.load(Ordering::Acquire) >= self.insp.save_gen {
            return;
        }
        self.insp.cache_dirty = false;
        self.insp.save_gen += 1;
        let gen = self.insp.save_gen;
        let path = inspection_file();
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = path.with_extension(format!("{}.{gen}.tmp", std::process::id()));
        if let Ok(text) = serde_json::to_string(&self.insp.cache) {
            if std::fs::write(&tmp, text).is_ok() {
                let _guard = self.insp.save_lock.lock().unwrap_or_else(|e| e.into_inner());
                if self.insp.saved_gen.load(Ordering::Acquire) < gen {
                    if std::fs::rename(&tmp, &path).is_ok() {
                        self.insp.saved_gen.store(gen, Ordering::Release);
                    } else {
                        let _ = std::fs::remove_file(&tmp);
                    }
                } else {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
    }

    fn inspect_save(&mut self) {
        if !self.insp.cache_dirty {
            return;
        }
        self.insp.cache_dirty = false;
        self.insp.save_gen += 1;
        let gen = self.insp.save_gen;
        let saved_gen = self.insp.saved_gen.clone();
        let save_lock = self.insp.save_lock.clone();
        let cache = self.insp.cache.clone();
        self.workers.spawn(move || {
            let path = inspection_file();
            if let Some(d) = path.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let tmp = path.with_extension(format!("{}.{gen}.tmp", std::process::id()));
            if let Ok(text) = serde_json::to_string(&cache) {
                if std::fs::write(&tmp, text).is_ok() {
                    let _guard = save_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if saved_gen.load(Ordering::Acquire) < gen {
                        if std::fs::rename(&tmp, &path).is_ok() {
                            saved_gen.store(gen, Ordering::Release);
                        } else {
                            let _ = std::fs::remove_file(&tmp);
                        }
                    } else {
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            }
        });
    }

    /// Every row, or the one repo `which` names (a directory or a name).
    fn inspection_reply(&mut self, which: Option<&str>) -> Result<InspectionData, String> {
        if self.cfg.inspection.is_none() {
            return Err(INSPECTION_OFF.into());
        }
        self.load_inspection_cache();
        if self.insp.status_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
            self.inspect_refresh(false);
        }
        let Some(mut data) = self.insp.data.clone() else {
            let mut empty = InspectionData { scanning: true, ..Default::default() };
            empty.agent_storage = yard_core::agent_storage::load_summary(&yard_core::paths::agent_storage_report());
            return Ok(empty);
        };
        data.agent_storage = yard_core::agent_storage::load_summary(&yard_core::paths::agent_storage_report());
        let Some(w) = which else { return Ok(data) };
        let raw = paths::expand(w);
        let canon = raw.canonicalize().unwrap_or(raw.clone());
        let (raw, canon) = (raw.to_string_lossy().to_string(), canon.to_string_lossy().to_string());
        let found: Vec<_> = data.repos.iter().filter(|r| r.dir == raw || r.dir == canon || r.name == w).cloned().collect();
        if found.is_empty() {
            return Err(format!("{w} is not a repo on the Inspection tab"));
        }
        let mut out = yard_core::inspect::assemble(found, data.scanning, data.scanned_at);
        out.agent_storage = data.agent_storage;
        Ok(out)
    }

    // ----------------------------------------------------------- persistence

    /// The runs going on, with all a later daemon needs to finish them.
    fn save_runs(&mut self) {
        self.runs_dirty = false;
        let recs: Vec<RunRec> = self
            .runs
            .values()
            // One without a unit yet is still the queue file's.
            .filter(|r| r.starting.is_none())
            .map(|r| RunRec {
                meta: self.rt.get(&r.task).and_then(|t| t.meta.clone()).filter(|m| m.run == r.id),
                def: self.def(&r.task).cloned().map(|d| match d.origin {
                    // Its environment was handed over when it started; it has no
                    // second phase. One on a place may be handed back, though,
                    // and then starts again here or on the next. A pre-launch
                    // record keeps its env in case adopt() has to requeue it.
                    manifest::Origin::Exec if r.place.is_none() && r.launching.is_none() => TaskDef { env: BTreeMap::new(), ..d },
                    _ => d,
                }),
                ..r.clone()
            })
            .collect();
        save_json(&active_file(), &recs);
    }

    /// The queue, execs with their environment (the file is private), so a
    /// restart only delays what waits.
    fn save_queue(&mut self) {
        self.queue_dirty = false;
        let starting = self.runs.values().filter(|r| r.heavy).filter_map(|r| {
            let pending = r.starting.clone()?;
            let requested = self.rt.get(&r.task).and_then(|t| t.meta.as_ref()).map(|m| m.requested);
            Some(QueueRec { task: r.task.clone(), pending, requested, def: self.def(&r.task).cloned() })
        });
        let waiting = self.queue.iter().filter_map(|id| {
            let r = self.rt.get(id)?;
            let pending = r.pending.clone().unwrap_or_default();
            Some(QueueRec { task: id.clone(), pending, requested: r.requested, def: self.def(id).cloned() })
        });
        let queue = starting.chain(waiting).collect();
        let cancelled = Some(self.ended.iter().filter(|v| v.log.is_empty()).cloned().collect());
        save_json(&queue_file(), &QueueFile { queue, cancelled });
    }

    /// Picks up units that kept running while the daemon was down.
    fn adopt(&mut self) {
        let recs: Vec<serde_json::Value> = load_json(&active_file()).unwrap_or_default();
        let mut unlaunched_ids: Vec<u64> = vec![];
        let mut relaunch: Vec<(String, Pending)> = vec![];
        for mut rec in recs.into_iter().filter_map(|v| serde_json::from_value::<RunRec>(v).ok()) {
            if rec.handle.name.is_empty() {
                rec.handle.name = std::mem::take(&mut rec.unit);
            }
            self.next_run = self.next_run.max(rec.id + 1);
            let (meta, def) = (rec.meta.take(), rec.def.take());
            if let Some(pending) = rec.launching.take() {
                let phase_name = match rec.phase {
                    RunPhase::Build => "build",
                    RunPhase::Launch => "launch",
                };
                // Always probe the supervisor first so the process backend
                // rediscovers pid/started/boot when the runner survived.
                let running = self.sup.recover_launch(&mut rec.handle, &spec_file(rec.id), phase_name);
                let launched = running || exit_file(rec.id, phase_name).exists() || !env_file(rec.id, phase_name).exists();
                if !launched {
                    unlaunched_ids.push(rec.id);
                    if self.def(&rec.task).is_none() {
                        let Some(def) = def else { continue };
                        self.push_task(def);
                    }
                    if rec.heavy && rec.phase == RunPhase::Build {
                        if let (true, Some(run)) = (pending.followed, pending.run) {
                            self.lost.insert(run, Instant::now());
                        }
                        if let Some(at) = pending.booked {
                            self.unbook(&rec.task, at);
                        }
                        let r = self.rt(&rec.task);
                        r.set(Phase::Queued);
                        r.requested = meta.as_ref().map(|m| m.requested).or(Some(rec.started));
                        r.pending = Some(pending);
                        if !self.queue.contains(&rec.task) {
                            self.queue.push_back(rec.task);
                        }
                    } else if pending.booked.is_none() {
                        relaunch.push((rec.task, pending));
                    }
                    continue;
                }
            }
            if self.def(&rec.task).is_none() {
                // An exec, or a manifest that is gone or does not parse just
                // now. The run goes on either way, so its task stays too.
                let Some(def) = def.or_else(|| self.def_from_spec(&rec)) else {
                    self.cleanup_run(rec.id);
                    continue;
                };
                self.push_task(def);
            }
            let since = match rec.phase {
                RunPhase::Launch => rec.started + rec.build_secs,
                RunPhase::Build => rec.started,
            };
            let r = self.rt(&rec.task);
            r.run = Some(rec.id);
            r.since = since;
            // Older daemons saved no meta: enough to record the run when it
            // ends, without its step times.
            let meta = meta.unwrap_or_else(|| RunMeta {
                run: rec.id,
                requested: rec.started,
                started: rec.started,
                launch_started: (rec.phase == RunPhase::Launch).then_some(since),
                build_secs: rec.build_secs,
                mem_cap: rec.handle.mem_cap,
                ..Default::default()
            });
            r.step = match (&meta.cur, rec.phase) {
                (Some((index, name, _, attempt)), RunPhase::Build) => {
                    Some(StepInfo { index: *index, total: meta.total, name: name.clone(), attempt: *attempt })
                }
                _ => None,
            };
            let followed = meta.followed;
            r.meta = Some(meta);
            r.phase = match rec.phase {
                RunPhase::Build => Phase::Building,
                RunPhase::Launch => Phase::Running,
            };
            r.place = rec.place.clone();
            if followed && !rec.stopping && !rec.timed_out {
                // Its caller may be on its way back across the restart.
                self.lost.insert(rec.id, Instant::now());
            }
            // The daemon may have gone between starting it and saying so.
            self.keep_booking(&rec.task);
            if rec.heavy && rec.phase == RunPhase::Build {
                let lane = match &rec.place {
                    Some(p) => self.lanes.entry(p.clone()).or_default(),
                    None => &mut self.mainline,
                };
                if !lane.contains(&rec.task) {
                    lane.push(rec.task.clone());
                }
            }
            if rec.stopping && rec.place.is_some() {
                let _ = std::fs::write(stop_file(rec.id), "");
                rec.stop_asked = Some(Instant::now());
            } else if rec.stopping {
                // The daemon may have died before this reached it.
                self.sup.stop(&rec.handle);
            }
            self.runs.insert(rec.id, rec);
        }
        let file: QueueFile = load_json(&queue_file()).unwrap_or_default();
        for q in file.queue {
            if let Some(run) = q.pending.run {
                self.next_run = self.next_run.max(run + 1);
            }
            if self.rt.get(&q.task).is_some_and(|r| r.phase.active()) {
                // It started just before the old daemon went.
                continue;
            }
            if self.def(&q.task).is_none() {
                let Some(def) = q.def else { continue };
                self.push_task(def);
            }
            if let (true, Some(run)) = (q.pending.followed, q.pending.run) {
                // Its caller is on its way back.
                self.lost.insert(run, Instant::now());
            }
            if let Some(at) = q.pending.booked {
                self.unbook(&q.task, at);
            }
            let r = self.rt(&q.task);
            r.set(Phase::Queued);
            r.requested = q.requested;
            r.pending = Some(q.pending);
            self.queue.push_back(q.task);
        }
        self.ended.extend(file.cancelled.unwrap_or_default());
        // Save queue.json before active.json and before deleting env files so
        // another SIGKILL during adopt() still sees the run safely recorded.
        self.save_queue();
        self.save_runs();
        for id in unlaunched_ids {
            self.cleanup_run(id);
        }
        for (id, p) in relaunch {
            if let Some(def) = self.def_arc(&id) {
                self.start(&def, p);
            }
        }
        self.dirty = true;
        let _ = self.tx.send(Msg::Wake);
    }

    /// A run's task as its spec tells it, for a run that a daemon from before
    /// definitions were saved left going. None when there is nothing of the
    /// run left: no spec and nothing alive.
    fn def_from_spec(&mut self, rec: &RunRec) -> Option<TaskDef> {
        let exec = rec.task.starts_with("exec.");
        let spec: Option<RunSpec> = load_json(&spec_file(rec.id));
        if spec.is_none() && !self.sup.poll(&rec.handle).alive {
            return None;
        }
        let log = self.cfg.log_dir().join(format!("{}.log", manifest::unit_safe(&rec.task)));
        let (label, log) = spec.as_ref().map(|s| (s.label.clone(), s.log.clone())).unwrap_or((rec.task.clone(), log));
        Some(TaskDef {
            mem: rec.handle.mem_cap,
            steps: spec.map(|s| s.steps).unwrap_or_default(),
            run: rec.run_cmd.clone(),
            tags: if exec { vec!["exec".into()] } else { vec![] },
            notify: if exec { NotifyMode::Never } else { NotifyMode::default() },
            origin: if exec { manifest::Origin::Exec } else { manifest::Origin::Overlay },
            ..TaskDef::adopted(&rec.task, &label, &paths::home(), log, rec.heavy)
        })
    }
}

enum NotifyOp {
    Send { task: String, gen: u64, title: String, body: String, replace: Option<u32> },
    Close { task: String, id: Option<u32> },
}

struct Notifier {
    tx: Sender<NotifyOp>,
}

impl Notifier {
    fn new(daemon_tx: Sender<Msg>) -> Self {
        let (tx, rx) = channel::<NotifyOp>();
        std::thread::spawn(move || {
            let mut active: HashMap<String, u32> = HashMap::new();
            while let Ok(op) = rx.recv() {
                match op {
                    NotifyOp::Send { task, gen, title, body, replace } => {
                        let target = active.get(&task).copied().or(replace);
                        if let Some(id) = sys::notify_replace(&title, &body, "critical", target) {
                            active.insert(task.clone(), id);
                            let _ = daemon_tx.send(Msg::Notified { task, gen, id });
                            let _ = daemon_tx.send(Msg::Wake);
                        }
                    }
                    NotifyOp::Close { task, id } => {
                        let live = active.remove(&task);
                        if let Some(n) = live {
                            sys::close_notification(n);
                        }
                        if let Some(m) = id.filter(|&m| live != Some(m)) {
                            sys::close_notification(m);
                        }
                    }
                }
            }
        });
        Notifier { tx }
    }

    fn send(&self, task: String, gen: u64, title: String, body: String, replace: Option<u32>) {
        let _ = self.tx.send(NotifyOp::Send { task, gen, title, body, replace });
    }

    fn close(&self, task: String, id: Option<u32>) {
        let _ = self.tx.send(NotifyOp::Close { task, id });
    }
}

/// Inputs for one stall-detector sample.
struct StallTick {
    cpu_sample: Option<f32>,
    avg_cpu: Option<f32>,
    setup_step: bool,
    place_unreachable: bool,
}

/// Advances `(quiet, log_quiet)` for one poll sample:
/// - Any log growth (or first look) resets both timers.
/// - `log_quiet` grows whenever the log is unchanged and either the job is on
///   a reachable host or stuck in a setup step (`sync`, `image`, `output`).
/// - `quiet` uses the smoothed CPU average over `cpu_hist` so a single brief
///   CPU tick does not wipe hours of idle time, advances during setup steps
///   with missing CPU, and freezes on transient missing CPU elsewhere.
fn advance_quiet(quiet: &mut f64, log_quiet: &mut f64, dt: f64, same_log: bool, tick: StallTick) {
    if !same_log {
        *quiet = 0.0;
        *log_quiet = 0.0;
        return;
    }
    if !tick.place_unreachable || tick.setup_step {
        *log_quiet += dt;
    }
    match tick.cpu_sample {
        Some(c) if tick.avg_cpu.unwrap_or(c / 100.0) < STALL_CORES => {
            *quiet += dt;
        }
        Some(_) => {
            *quiet = 0.0;
        }
        None if tick.setup_step => {
            *quiet += dt;
        }
        None => {}
    }
}

/// Groups each directory's task targets in O(T), sorted by target name.
fn group_repo_targets<'a>(tasks: &'a [Arc<TaskDef>], make_view: impl Fn(&str, &str) -> TargetView) -> HashMap<&'a Path, Vec<TargetView>> {
    let mut map: HashMap<&'a Path, Vec<TargetView>> = HashMap::new();
    for o in tasks {
        if let Some(name) = o.target.as_deref() {
            map.entry(o.dir.as_path()).or_default().push(make_view(&o.id, name));
        }
    }
    for v in map.values_mut() {
        v.sort_by(|a, b| a.name.cmp(&b.name));
    }
    map
}

/// Uncommitted changes in `dir`.
fn changes(dir: &Path) -> u32 {
    sys::git_info(dir).map(|g| g.dirty).unwrap_or(0)
}

/// What `yard mark` says is there: `commit`, or the head and what is
/// uncommitted on top of it.
fn marked_commit(dir: &Path, commit: Option<&str>) -> Result<Option<GitRef>, String> {
    let head = git_head(dir);
    let Some(c) = commit else {
        return Ok(head.map(|g| GitRef { dirty: changes(dir), ..g }));
    };
    let sha = sys::short_sha(dir, c).ok_or_else(|| format!("{c} is not a commit in {}", paths::tilde(dir)))?;
    Ok(head.map(|g| GitRef { sha, ..g }))
}

/// The commit and branch checked out in `dir`.
fn git_head(dir: &Path) -> Option<GitRef> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["log", "-1", "--format=%h%n%D"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text.lines();
    let sha = it.next()?.trim().to_string();
    // "HEAD -> main, origin/main" names the branch after the arrow.
    let refs = it.next().unwrap_or("");
    let branch = refs
        .split(", ")
        .find_map(|r| r.strip_prefix("HEAD -> "))
        .unwrap_or(if refs.starts_with("HEAD") { "detached" } else { "" })
        .to_string();
    Some(GitRef { sha, branch, dirty: 0 })
}

fn active_file() -> PathBuf {
    paths::runs_dir().join("active.json")
}

/// What each config file and manifest said when it last parsed. They may hold
/// secrets in their `env`, so it is private.
fn good_file() -> PathBuf {
    paths::state_dir().join("last-good.json")
}

fn queue_file() -> PathBuf {
    paths::runs_dir().join("queue.json")
}

fn save_json<T: Serialize>(path: &Path, value: &T) {
    let done = serde_json::to_string(value).map_err(std::io::Error::other).and_then(|t| write_private(path, &t));
    if let Err(e) = done {
        eprintln!("switchyard: could not write {}: {e}", path.display());
    }
}

fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("switchyard: {} does not parse: {e}", path.display());
            None
        }
    }
}

/// Removes what is left of a container task's run: a container whose runner
/// was killed (a stop past its grace, a timeout) goes on without it. Off the
/// event loop; nothing to do is the usual answer.
fn remove_containers(owner: &str, run: u64) {
    let (owner, run) = (format!("label=yard.owner={owner}"), format!("label=yard.run={run}"));
    std::thread::spawn(move || {
        let Ok(o) =
            Command::new("docker").args(["ps", "-aq", "--filter", &owner, "--filter", &run]).stderr(std::process::Stdio::null()).output()
        else {
            return;
        };
        let ids: Vec<String> = String::from_utf8_lossy(&o.stdout).split_whitespace().map(String::from).collect();
        if !ids.is_empty() {
            let _ = Command::new("docker")
                .args(["rm", "-f"])
                .args(&ids)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    });
}

fn parse_lineside_shot(stdout: &str, fallback: &Path) -> RunShot {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        if let Some(path) = v.get("path").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            return RunShot { path: path.to_string(), id: v.get("id").and_then(|x| x.as_u64()) };
        }
    }
    if let Some(line) = stdout.lines().map(str::trim).find(|l| !l.is_empty()) {
        return RunShot { path: line.to_string(), id: None };
    }
    RunShot { path: fallback.to_string_lossy().to_string(), id: None }
}

fn find_in_path(name: &str, path_var: Option<&str>) -> PathBuf {
    let exe = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Some(pv) = path_var {
        for dir in std::env::split_paths(pv) {
            let cand = dir.join(&exe);
            if cand.is_file() && is_executable_file(&cand) {
                return cand;
            }
        }
    }
    PathBuf::from(exe)
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(_path: &Path) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_random_value_is_made_random() {
        assert!(resolve_value("random").parse::<u64>().unwrap() < 1 << 30);
        assert!(resolve_value("random:u8").parse::<u64>().unwrap() < 256);
        for v in ["random-walk", "randomized", "random:seed", "7"] {
            assert_eq!(resolve_value(v), v);
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_hook_past_its_time_ends_with_all_it_started() {
        let dir = std::env::temp_dir().join(format!("yard-hook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hook = Hook {
            name: "on_finish",
            shell: vec!["sh".into(), "-c".into()],
            cmd: "sleep 60 & echo $! > pid; wait".into(),
            env: BTreeMap::new(),
            dir: dir.clone(),
            log: dir.join("hooks.log"),
            head: "head\n".into(),
            limit: Duration::from_millis(700),
        };
        assert!(run_hook_command(&hook).unwrap().contains("was stopped"));
        let pid: i32 = std::fs::read_to_string(dir.join("pid")).unwrap().trim().parse().unwrap();
        let gone = (0..30).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            unsafe { libc::kill(pid, 0) != 0 }
        });
        assert!(gone, "the hook's child outlived it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sharing_leaves_room_for_what_runs_to_grow() {
        const G: u64 = 1 << 30;
        // 16G kept free, a 8G newcomer, beside one at 2G of 16G and one at its cap.
        assert_eq!(share_needs(16 * G, 8 * G, &[(16 * G, 2 * G), (4 * G, 4 * G)]), 38 * G);
        assert_eq!(share_needs(16 * G, 8 * G, &[]), 24 * G);
        // Past its cap (a soft one, between two looks) counts as nothing left.
        assert_eq!(share_needs(0, G, &[(G, 2 * G)]), G);
        assert_eq!(share_needs(u64::MAX, G, &[(G, 0)]), u64::MAX);
    }

    #[test]
    fn a_light_build_does_not_hold_its_whole_cap() {
        const G: u64 = 1 << 30;
        assert_eq!(expected_mem(16 * G, G, None, false), 16 * G, "too new to say");
        assert_eq!(expected_mem(16 * G, G, None, true), G + G / 2);
        assert_eq!(expected_mem(16 * G, 0, None, true), 16 * G, "never measured");
        assert_eq!(expected_mem(16 * G, 0, Some(3 * G), false), 3 * G + 3 * G / 2);
        assert_eq!(expected_mem(16 * G, 5 * G, Some(3 * G), false), 5 * G + 5 * G / 2);
        assert_eq!(expected_mem(16 * G, 12 * G, Some(3 * G), true), 16 * G, "never past the cap");
    }

    #[test]
    fn a_short_run_nobody_measured_goes_on_record_with_a_guess() {
        let step = |name: &str, secs| StepTime { name: name.into(), secs, attempts: 1 };
        let steps = [step("sync", 40.0), step("image", 90.0), step("cargo test", 8.0), step("output", 3.0)];
        assert_eq!(command_secs(&steps), 8.0);
        assert_eq!(brief_mem(8.0, true), Some(BRIEF_PLACE_MEM));
        assert_eq!(brief_mem(8.0, false), None, "sampled every second here");
        assert_eq!(brief_mem(2.0, false), Some(BRIEF_MEM));
        assert_eq!(brief_mem(60.0, true), None);
    }

    #[test]
    fn run_ids_grow_past_2027_and_past_the_old_ones() {
        let ms = |secs: f64| first_run_id(secs);
        // 1800000000 is 2027-01-15, where the old ids wrapped.
        assert!(ms(1_800_000_000.0) > ms(1_799_999_999.0));
        assert!(ms(1_800_000_001.0) > ms(1_800_000_000.0));
        // The largest id the old scheme could hand out.
        assert!(ms(1_790_000_000.0) > 100_000_000_000 * 1_000_000);
        assert!(ms(4_102_444_800.0) < i64::MAX as u64);
    }

    #[test]
    fn only_an_isolated_daemons_tasks_are_isolated() {
        let cfg = Config { path_prepend: vec![], env_passthrough: vec!["MINE".into()], ..Default::default() };
        let env = task_env(&cfg, |k| (k == "HOME" || k == "MINE").then(|| "x".into()));
        assert_eq!(env.get("MINE").map(String::as_str), Some("x"));
        assert!(!env.contains_key("SWITCHYARD_RUNTIME_DIR"), "{env:?}");
        let env = task_env(&cfg, |k| (k == "SWITCHYARD_RUNTIME_DIR").then(|| "/iso".into()));
        assert_eq!(env.get("SWITCHYARD_RUNTIME_DIR").map(String::as_str), Some("/iso"));
    }

    #[test]
    fn compositor_sockets_pass_through_task_env() {
        let cfg = Config { path_prepend: vec![], env_passthrough: vec![], ..Default::default() };
        let env = task_env(&cfg, |k| match k {
            "HYPRLAND_INSTANCE_SIGNATURE" => Some("hypr".into()),
            "ROADBED_SOCKET" => Some("/run/user/1000/roadbed.wayland-1.1.sock".into()),
            "NIRI_SOCKET" => Some("/run/user/1000/niri.wayland-1.1.sock".into()),
            "SWAYSOCK" => Some("/run/user/1000/sway-ipc.1.sock".into()),
            "ROADBED_SHELL_SOCKET" => Some("/run/user/1000/roadbed-shell.sock".into()),
            _ => None,
        });
        assert_eq!(env.get("HYPRLAND_INSTANCE_SIGNATURE").map(String::as_str), Some("hypr"));
        assert_eq!(env.get("ROADBED_SOCKET").map(String::as_str), Some("/run/user/1000/roadbed.wayland-1.1.sock"));
        assert_eq!(env.get("NIRI_SOCKET").map(String::as_str), Some("/run/user/1000/niri.wayland-1.1.sock"));
        assert_eq!(env.get("SWAYSOCK").map(String::as_str), Some("/run/user/1000/sway-ipc.1.sock"));
        assert!(!env.contains_key("ROADBED_SHELL_SOCKET"), "{env:?}");
    }

    fn record(build_secs: f64) -> RunRecord {
        let json = format!(
            r#"{{"run":1,"task":"storefront","label":"storefront","requested":90,"started":100,"ended":1000,"outcome":"ok","build_secs":{build_secs}}}"#
        );
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn a_line_run_ends_when_its_build_does() {
        // Built for 30 s, then served until 1000: the line was free at 130.
        let r = line_run(&record(30.0));
        assert_eq!((r.asked, r.started, r.ended), (90.0, 100.0, 130.0));
        // A build-only record has no launch to leave out.
        assert_eq!(line_run(&record(0.0)).ended, 1000.0);
    }

    #[test]
    fn repo_targets_grouping_matches_linear_scan() {
        let mk = |id: &str, dir: &str, target: Option<&str>| TaskDef {
            target: target.map(String::from),
            ..TaskDef::adopted(id, id, Path::new(dir), PathBuf::from("/tmp/x.log"), false)
        };
        let tasks = vec![
            Arc::new(mk("a", "/r1", Some("web"))),
            Arc::new(mk("b", "/r1", Some("deck"))),
            Arc::new(mk("c", "/r1", None)),
            Arc::new(mk("d", "/r2", Some("steam"))),
            Arc::new(mk("e", "/r3", None)),
        ];
        let view = |id: &str, name: &str| TargetView { name: name.to_string(), sha: Some(id.into()), ..Default::default() };
        let grouped = group_repo_targets(&tasks, view);
        for def in &tasks {
            let mut naive: Vec<TargetView> =
                tasks.iter().filter(|o| o.dir == def.dir).filter_map(|o| o.target.as_ref().map(|n| view(&o.id, n))).collect();
            naive.sort_by(|a, b| a.name.cmp(&b.name));
            assert_eq!(grouped.get(def.dir.as_path()).cloned().unwrap_or_default(), naive);
        }
    }

    #[test]
    fn parses_lineside_add_output() {
        let fb = Path::new("/fallback/frame.png");
        assert_eq!(
            parse_lineside_shot(r#"{"id":42,"path":"/shots/2026/12/cap.png"}"#, fb),
            RunShot { path: "/shots/2026/12/cap.png".into(), id: Some(42) }
        );
        assert_eq!(parse_lineside_shot("/shots/2026/12/plain.png\n", fb), RunShot { path: "/shots/2026/12/plain.png".into(), id: None });
        assert_eq!(parse_lineside_shot("  \n", fb), RunShot { path: "/fallback/frame.png".into(), id: None });
    }

    #[test]
    fn advance_quiet_smooths_spikes_tracks_spins_and_setup_stalls() {
        let (mut quiet, mut log_quiet) = (3600.0, 3600.0);
        // Single tick at 2.3% over a low smoothed average does not wipe quiet.
        advance_quiet(
            &mut quiet,
            &mut log_quiet,
            1.0,
            true,
            StallTick { cpu_sample: Some(2.3), avg_cpu: Some(0.006), setup_step: false, place_unreachable: false },
        );
        assert_eq!((quiet, log_quiet), (3601.0, 3601.0));

        // Busy-spin silent run resets quiet but keeps advancing log_quiet.
        advance_quiet(
            &mut quiet,
            &mut log_quiet,
            5.0,
            true,
            StallTick { cpu_sample: Some(150.0), avg_cpu: Some(1.5), setup_step: false, place_unreachable: false },
        );
        assert_eq!((quiet, log_quiet), (0.0, 3606.0));

        // Transient missing CPU outside setup freezes quiet while log_quiet advances if reachable.
        quiet = 120.0;
        advance_quiet(
            &mut quiet,
            &mut log_quiet,
            2.0,
            true,
            StallTick { cpu_sample: None, avg_cpu: Some(0.0), setup_step: false, place_unreachable: false },
        );
        assert_eq!((quiet, log_quiet), (120.0, 3608.0));

        // Unreachable peer outside setup pauses log_quiet too.
        advance_quiet(
            &mut quiet,
            &mut log_quiet,
            2.0,
            true,
            StallTick { cpu_sample: None, avg_cpu: Some(0.0), setup_step: false, place_unreachable: true },
        );
        assert_eq!((quiet, log_quiet), (120.0, 3608.0));

        // Missing CPU during setup step (sync/image/output) advances both even if peer unreachable.
        advance_quiet(
            &mut quiet,
            &mut log_quiet,
            3.0,
            true,
            StallTick { cpu_sample: None, avg_cpu: None, setup_step: true, place_unreachable: true },
        );
        assert_eq!((quiet, log_quiet), (123.0, 3611.0));

        // Any log growth resets both timers.
        advance_quiet(
            &mut quiet,
            &mut log_quiet,
            1.0,
            false,
            StallTick { cpu_sample: Some(0.0), avg_cpu: Some(0.0), setup_step: false, place_unreachable: false },
        );
        assert_eq!((quiet, log_quiet), (0.0, 0.0));
    }
}
