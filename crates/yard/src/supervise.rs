//! How task phases run. One trait, three backends:
//!
//! - **systemd** (Linux with a user manager): transient units, cgroup limits
//!   enforced by the kernel, usage read from the unit's cgroup.
//! - **process** (macOS, Linux without systemd): a session of its own per
//!   phase, background priority, usage summed over the process tree, and a
//!   memory cap enforced by the daemon (the tree is killed when it passes it).
//! - **job** (Windows): a named Job Object with a hard memory limit and idle
//!   priority class; usage from job accounting.
//!
//! Every backend leaves tasks running if the daemon exits, and can pick them
//! up again from the [`Handle`] saved in the runs file.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Handle {
    /// Unit or job name.
    pub name: String,
    /// Root process (process and job backends).
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub mem_cap: Option<u64>,
    /// When that process started, in the kernel's own terms, and in which
    /// boot: a number alone may be another process by the time it is read
    /// back (process backend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
}

impl Handle {
    /// The run a unit or job is of: "switchyard-<task>-<run>-<phase>".
    #[cfg(unix)]
    fn run(&self) -> Option<&str> {
        self.name.rsplit('-').nth(1)
    }
}

#[allow(dead_code)]
pub struct Spawn<'a> {
    pub name: String,
    pub description: String,
    pub dir: &'a Path,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub mem: Option<u64>,
    pub idle: bool,
    pub nice: i32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub alive: bool,
    pub mem: Option<u64>,
    pub cpu: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Ended {
    /// Nothing more is known; use the exit file or assume a failure.
    Unknown,
    Code(i32),
    /// Killed for passing its memory cap.
    Oom,
}

pub trait Supervisor {
    fn name(&self) -> &'static str;
    fn spawn(&mut self, s: &Spawn) -> Result<Handle, String>;
    /// Liveness and resource use, called about once a second per run.
    fn poll(&mut self, h: &Handle) -> Usage;
    fn stop(&mut self, h: &Handle);
    /// Why a run vanished without writing its exit file.
    fn post_mortem(&mut self, h: &Handle) -> Ended;
    /// The run is over; drop anything kept for it. `failed`: its unit may not
    /// have ended cleanly.
    fn forget(&mut self, h: &Handle, failed: bool);
    /// Checks whether a phase whose record was persisted before `spawn`
    /// actually launched. Updates `h` when needed (e.g., rediscovering the PID
    /// on the process backend) and returns true when the phase is running or
    /// left supervisor state behind.
    fn recover_launch(&mut self, h: &mut Handle, spec: &Path, phase: &str) -> bool;
}

/// Finds a live runner process spawned for `spec` and `phase`.
#[cfg(any(unix, windows))]
fn find_runner_pid(spec: &Path, phase: &str) -> Option<u32> {
    let Ok(mut sys) = sysinfo::System::new() else { return None };
    let kind = sysinfo::ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always);
    sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, kind);
    let me = std::process::id();
    let flag = format!("__{phase}");
    let spec_os = spec.as_os_str();
    sys.processes().iter().find_map(|(pid, p)| {
        if pid.as_u32() == me {
            return None;
        }
        let cmd = p.cmd();
        (cmd.iter().any(|a| a == flag.as_str()) && cmd.iter().any(|a| a == spec_os)).then(|| pid.as_u32())
    })
}

/// Picks the backend: `SWITCHYARD_BACKEND` if set, else the platform's best.
pub fn pick() -> Box<dyn Supervisor> {
    let want = std::env::var("SWITCHYARD_BACKEND").unwrap_or_default();
    #[cfg(target_os = "linux")]
    {
        if want != "process" && systemd::available() {
            return Box::new(systemd::Systemd::default());
        }
    }
    #[cfg(unix)]
    {
        let _ = &want;
        Box::new(process::Process::new())
    }
    #[cfg(windows)]
    {
        let _ = &want;
        Box::new(job::Job::new())
    }
}

/// Finds a program on PATH (with PATHEXT on Windows).
pub fn which(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return p.exists().then(|| p.to_path_buf());
    }
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
            .split(';')
            .map(|e| e.to_lowercase())
            .chain(std::iter::once(String::new()))
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        for e in &exts {
            let c = dir.join(format!("{name}{e}"));
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

/// The shell steps run in, when the config does not say.
pub fn default_shell() -> Vec<String> {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    if cfg!(windows) {
        if which("pwsh").is_some() {
            v(&["pwsh", "-NoLogo", "-NoProfile", "-Command"])
        } else if which("powershell").is_some() {
            v(&["powershell", "-NoLogo", "-NoProfile", "-Command"])
        } else {
            v(&["cmd", "/C"])
        }
    } else if which("bash").is_some() {
        v(&["bash", "-c"])
    } else {
        v(&["sh", "-c"])
    }
}

// ---------------------------------------------------------------- systemd

#[cfg(target_os = "linux")]
pub mod systemd {
    use super::*;
    use crate::sys;
    use std::collections::HashMap;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// What a unit's processes get between SIGTERM and SIGKILL.
    const STOP_SECS: u64 = 10;

    pub fn available() -> bool {
        super::which("systemd-run").is_some()
            && Command::new("systemctl")
                .args(sys::scope_args())
                .arg("show-environment")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    }

    #[derive(Default)]
    struct State {
        cgroup: Option<PathBuf>,
        tries: u32,
        cpu_prev: Option<(u64, Instant)>,
        /// The kernel killed something in it for passing the cap.
        oom: bool,
    }

    #[derive(Default)]
    pub struct Systemd {
        state: HashMap<String, State>,
    }

    impl Supervisor for Systemd {
        fn name(&self) -> &'static str {
            "systemd"
        }

        fn spawn(&mut self, s: &Spawn) -> Result<Handle, String> {
            let mut c = Command::new("systemd-run");
            // No --collect: a failed unit has to stay until `post_mortem` has
            // read why. The runner exits 0 once it has handed its result over,
            // so only a unit whose runner was killed fails, and `forget`
            // clears that one.
            c.args(sys::scope_args()).arg("--quiet");
            c.arg(format!("--unit={}", s.name));
            // systemd refuses a description with a newline or an escape in it.
            c.arg(format!("--description={}", s.description.replace(char::is_control, " ")));
            c.arg(format!("--working-directory={}", s.dir.display()));
            c.args(["-p", "KillMode=control-group", "-p", &format!("TimeoutStopSec={STOP_SECS}")]);
            // An out-of-memory kill takes the compiler or the test, not the
            // runner, which then reports what happened. systemd's default would
            // stop the whole unit first.
            c.args(["-p", "OOMPolicy=continue"]);
            if let Some(m) = s.mem {
                c.args(["-p", &format!("MemoryMax={}", yard_core::size::systemd(m)), "-p", "MemorySwapMax=0"]);
            }
            if s.idle {
                c.args(["-p", "CPUWeight=idle", "-p", &format!("Nice={}", s.nice)]);
            }
            c.arg("--").arg(&s.program).args(&s.args);
            c.stdin(std::process::Stdio::null());
            // Tie the transient systemd-run helper to this daemon so a SIGKILL
            // cannot leave an orphan that starts the unit after adopt() ran.
            let parent = unsafe { libc::getpid() };
            unsafe {
                std::os::unix::process::CommandExt::pre_exec(&mut c, move || {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    if libc::getppid() != parent {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
            match c.output() {
                Ok(o) if o.status.success() => {
                    self.state.insert(s.name.clone(), State::default());
                    Ok(Handle { name: s.name.clone(), mem_cap: s.mem, ..Default::default() })
                }
                Ok(o) => Err(format!("systemd-run failed: {}", String::from_utf8_lossy(&o.stderr).trim())),
                Err(e) => Err(format!("could not run systemd-run: {e}")),
            }
        }

        fn poll(&mut self, h: &Handle) -> Usage {
            let st = self.state.entry(h.name.clone()).or_default();
            if st.cgroup.is_none() && st.tries < 4 {
                st.tries += 1;
                // Probe the standard slice path directly before falling back to `systemctl show`.
                st.cgroup = direct_cgroup_path(&h.name).or_else(|| sys::cgroup_path(&h.name));
            }
            let Some(cg) = st.cgroup.clone() else { return Usage::default() };
            if !sys::cgroup_alive(&cg) {
                return Usage::default();
            }
            let mem = sys::read_u64(&cg.join("memory.current"));
            if !st.oom {
                st.oom = sys::cgroup_oom(&cg);
            }
            let mut cpu = None;
            if let Some(u) = sys::cpu_usage_usec(&cg) {
                let now = Instant::now();
                if let Some((pu, pt)) = st.cpu_prev {
                    let wall = now.duration_since(pt).as_micros().max(1) as f64;
                    cpu = Some((u.saturating_sub(pu) as f64 / wall * 100.0) as f32);
                }
                st.cpu_prev = Some((u, now));
            }
            Usage { alive: true, mem, cpu }
        }

        fn stop(&mut self, h: &Handle) {
            let mut c = Command::new("systemctl");
            c.args(sys::scope_args()).args(["stop", "--no-block", &h.name]);
            let _ = sys::spawn_detached(c);
        }

        fn post_mortem(&mut self, h: &Handle) -> Ended {
            let props = sys::unit_properties(&h.name, &["ActiveState", "Result", "OOMKills", "ExecMainCode", "ExecMainStatus"]);
            let state = props.get("ActiveState").map(String::as_str).unwrap_or("");
            if matches!(state, "active" | "activating" | "reloading") {
                // Still there: the cgroup lookup was wrong; try again.
                if let Some(st) = self.state.get_mut(&h.name) {
                    st.cgroup = None;
                    st.tries = 0;
                }
                return Ended::Code(-1);
            }
            // With OOMPolicy=continue a runner that was taken too ends as
            // "signal"; newer systemd counts the kills.
            let kills = props.get("OOMKills").and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
            if kills > 0 || props.get("Result").is_some_and(|r| r == "oom-kill") || self.state.get(&h.name).is_some_and(|s| s.oom) {
                return Ended::Oom;
            }
            let status = props.get("ExecMainStatus").and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
            match props.get("ExecMainCode").map(String::as_str) {
                _ if status == 0 => Ended::Unknown,
                // CLD_KILLED and CLD_DUMPED: the status is a signal.
                Some("2" | "3") => Ended::Code(128 + status),
                _ => Ended::Code(status),
            }
        }

        fn forget(&mut self, h: &Handle, failed: bool) {
            self.state.remove(&h.name);
            if failed {
                queue_reset(h.name.clone(), Duration::ZERO);
            }
            // A good phase that left something ignoring SIGTERM ends as failed
            // too, once systemd has waited out TimeoutStopSec and killed it.
            queue_reset(h.name.clone(), Duration::from_secs(STOP_SECS + 5));
        }

        fn recover_launch(&mut self, h: &mut Handle, _spec: &Path, _phase: &str) -> bool {
            if self.poll(h).alive {
                return true;
            }
            let props = sys::unit_properties(&h.name, &["LoadState", "ActiveState", "InvocationID"]);
            let load = props.get("LoadState").map(String::as_str).unwrap_or("");
            let active = props.get("ActiveState").map(String::as_str).unwrap_or("");
            let inv = props.get("InvocationID").map(String::as_str).unwrap_or("");
            load == "loaded" || !inv.is_empty() || matches!(active, "active" | "activating" | "reloading" | "deactivating" | "failed")
        }
    }

    fn direct_cgroup_path(unit: &str) -> Option<PathBuf> {
        static BASE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
        let base = BASE.get_or_init(|| {
            if sys::system_scope() {
                return Some(PathBuf::from("/sys/fs/cgroup/system.slice"));
            }
            let cg = std::fs::read_to_string("/proc/self/cgroup").ok()?;
            let rel = cg.lines().find_map(|l| l.strip_prefix("0::"))?.trim();
            // e.g. /user.slice/user-1000.slice/user@1000.service/app.slice/...
            let idx = rel.find("/user@")?;
            let after_user = &rel[idx + 1..];
            let slash = after_user.find('/')?;
            let slice_root = &rel[..idx + 1 + slash];
            Some(PathBuf::from("/sys/fs/cgroup").join(slice_root.trim_start_matches('/')).join("app.slice"))
        });
        let full = unit.strip_suffix(".service").map_or_else(|| format!("{unit}.service"), |_| unit.to_string());
        let p = base.as_ref()?.join(full);
        p.is_dir().then_some(p)
    }

    /// Single background thread batching `systemctl reset-failed` calls so
    /// bursts of short `yard exec` runs spawn zero per-run sleeping threads.
    fn queue_reset(unit: String, delay: Duration) {
        use std::sync::{Arc, Condvar, Mutex, OnceLock};
        type Queue = Arc<(Mutex<Vec<(Instant, String)>>, Condvar)>;
        static Q: OnceLock<Queue> = OnceLock::new();
        let q = Q.get_or_init(|| {
            let q = Arc::new((Mutex::new(Vec::<(Instant, String)>::new()), Condvar::new()));
            let worker_q = Arc::clone(&q);
            let _ = std::thread::Builder::new().name("yard-reset".into()).spawn(move || loop {
                let (mu, cv) = &*worker_q;
                let due_units: Vec<String> = {
                    let mut g = mu.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        let now_i = Instant::now();
                        if g.is_empty() {
                            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                            continue;
                        }
                        let earliest = g.iter().map(|(at, _)| *at).min().unwrap();
                        if earliest > now_i {
                            let (ng, _) = cv.wait_timeout(g, earliest - now_i).unwrap_or_else(|e| e.into_inner());
                            g = ng;
                            continue;
                        }
                        let mut ready = Vec::new();
                        let mut keep = Vec::new();
                        for (at, u) in g.drain(..) {
                            if at <= now_i {
                                ready.push(u);
                            } else {
                                keep.push((at, u));
                            }
                        }
                        *g = keep;
                        ready.sort();
                        ready.dedup();
                        break ready;
                    }
                };
                if !due_units.is_empty() {
                    let mut c = Command::new("systemctl");
                    c.args(sys::scope_args()).arg("reset-failed").args(&due_units);
                    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
                    let _ = c.status();
                }
            });
            q
        });
        let (mu, cv) = &**q;
        if let Ok(mut g) = mu.lock() {
            g.push((Instant::now() + delay, unit));
            cv.notify_one();
        }
    }
}

// ---------------------------------------------------------------- process

/// Sums memory and CPU over a process and all its descendants.
struct Tree {
    sys: Option<sysinfo::System>,
}

impl Tree {
    fn new() -> Tree {
        Tree { sys: sysinfo::System::new().ok() }
    }

    #[cfg(unix)]
    fn refresh(&mut self) {
        if let Some(s) = self.sys.as_mut() {
            s.refresh_processes_specifics(
                sysinfo::ProcessesToUpdate::All,
                true,
                sysinfo::ProcessRefreshKind::nothing().with_memory().with_cpu(),
            );
        }
    }

    #[cfg(windows)]
    fn refresh_pids(&mut self, pids: &[sysinfo::Pid]) {
        if let Some(s) = self.sys.as_mut() {
            s.refresh_processes_specifics(
                sysinfo::ProcessesToUpdate::Some(pids),
                true,
                sysinfo::ProcessRefreshKind::nothing().with_memory(),
            );
        }
    }

    #[allow(dead_code)]
    fn memory_of(&self, pid: u32) -> Option<u64> {
        self.sys.as_ref()?.process(sysinfo::Pid::from_u32(pid)).map(|p| p.memory())
    }

    /// The process and its descendants that exist.
    #[allow(dead_code)]
    fn members(&self, root: u32) -> Vec<u32> {
        use sysinfo::Pid;
        let Some(sys) = self.sys.as_ref() else { return vec![] };
        let procs = sys.processes();
        let mut children: BTreeMap<Pid, Vec<Pid>> = BTreeMap::new();
        for (pid, p) in procs {
            if let Some(parent) = p.parent() {
                children.entry(parent).or_default().push(*pid);
            }
        }
        let mut out = vec![];
        let mut stack = vec![Pid::from_u32(root)];
        while let Some(pid) = stack.pop() {
            if procs.contains_key(&pid) {
                out.push(pid.as_u32());
            }
            if let Some(c) = children.get(&pid) {
                stack.extend(c.iter().copied());
            }
        }
        out
    }

    #[allow(dead_code)]
    fn usage(&self, root: u32) -> (u64, f32, usize) {
        let Some(sys) = self.sys.as_ref() else { return (0, 0.0, 0) };
        let members = self.members(root);
        let (mut mem, mut cpu) = (0u64, 0f32);
        for p in members.iter().filter_map(|pid| sys.process(sysinfo::Pid::from_u32(*pid))) {
            mem += p.memory();
            cpu += p.cpu_usage();
        }
        (mem, cpu, members.len())
    }
}

/// Who a process is, beyond its number.
#[cfg(unix)]
pub mod who {
    /// When `pid` started: clock ticks since boot on Linux, microseconds on
    /// macOS. None when there is no such process.
    #[cfg(target_os = "linux")]
    pub fn started(pid: u32) -> Option<u64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name may hold anything; what follows its closing bracket does not.
        stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
    }

    #[cfg(target_os = "macos")]
    pub fn started(pid: u32) -> Option<u64> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut _, size) };
        (n == size).then_some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn started(_pid: u32) -> Option<u64> {
        None
    }

    /// Names this boot; another boot's process numbers mean nothing in it.
    #[cfg(target_os = "linux")]
    pub fn boot() -> Option<String> {
        static BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        BOOT.get_or_init(|| std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok().map(|s| s.trim().to_string())).clone()
    }

    #[cfg(target_os = "macos")]
    pub fn boot() -> Option<String> {
        static BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        BOOT.get_or_init(|| {
            let mut buf = [0u8; 64];
            let mut len = buf.len();
            let r = unsafe {
                libc::sysctlbyname(c"kern.bootsessionuuid".as_ptr(), buf.as_mut_ptr() as *mut _, &mut len, std::ptr::null_mut(), 0)
            };
            (r == 0).then(|| String::from_utf8_lossy(&buf[..len]).trim_end_matches('\0').to_string())
        })
        .clone()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn boot() -> Option<String> {
        None
    }
}

#[cfg(unix)]
pub mod process {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct State {
        oom: bool,
        /// Started by this daemon, or found to be what the handle says: its
        /// group stays ours when the process that led it is gone.
        ours: bool,
    }

    pub struct Process {
        tree: Tree,
        last_refresh: Option<Instant>,
        state: HashMap<String, State>,
    }

    impl Process {
        pub fn new() -> Process {
            Process { tree: Tree::new(), last_refresh: None, state: HashMap::new() }
        }

        /// The process group of a handle, when it lives and is still the one
        /// the handle was made for.
        fn group(&mut self, h: &Handle) -> Option<u32> {
            let pid = h.pid.filter(|p| group_alive(*p))?;
            if h.boot.is_some() && h.boot != who::boot() {
                return None;
            }
            let known = self.state.get(&h.name).is_some_and(|s| s.ours);
            let ours = match (who::started(pid), h.started) {
                (Some(now), Some(then)) => now == then,
                // The leader is gone: a group's number is not given out again
                // while the group lives, so what we knew still holds.
                (None, _) => known,
                // From a daemon that did not note when it started.
                (Some(_), None) => known || is_runner(pid),
            };
            if ours {
                self.state.entry(h.name.clone()).or_default().ours = true;
            }
            ours.then_some(pid)
        }
    }

    fn group_alive(pgid: u32) -> bool {
        let r = unsafe { libc::kill(-(pgid as i32), 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    fn signal_group(pgid: u32, sig: i32) {
        unsafe {
            libc::kill(-(pgid as i32), sig);
        }
    }

    /// A process and when it started, so a signal never reaches a later one.
    #[derive(Clone, Copy, PartialEq)]
    struct Proc {
        pid: u32,
        started: Option<u64>,
    }

    impl Proc {
        fn of(pid: u32) -> Proc {
            Proc { pid, started: who::started(pid) }
        }
        fn alive(&self) -> bool {
            self.started.is_some() && who::started(self.pid) == self.started
        }
        fn signal(&self, sig: i32) {
            if self.alive() {
                unsafe {
                    libc::kill(self.pid as i32, sig);
                }
            }
        }
    }

    fn is_runner(pid: u32) -> bool {
        let Ok(mut sys) = sysinfo::System::new() else { return false };
        let id = sysinfo::Pid::from_u32(pid);
        let kind = sysinfo::ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::Always);
        sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::Some(&[id]), true, kind);
        sys.process(id).is_some_and(|p| p.cmd().iter().any(|a| a == "__build" || a == "__launch"))
    }

    /// Everything a run started that a signal to its group would miss:
    /// descendants in a session of their own, and processes cut loose from
    /// the tree that still carry the run's environment.
    fn strays(root: u32, run: Option<&str>) -> Vec<Proc> {
        let Ok(mut sys) = sysinfo::System::new() else { return vec![] };
        let kind = sysinfo::ProcessRefreshKind::nothing().with_environ(sysinfo::UpdateKind::Always);
        sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, kind);
        let tree = Tree { sys: Some(sys) };
        let mut pids = tree.members(root);
        if let Some(run) = run {
            let mark = format!("YARD_RUN={run}");
            let procs = tree.sys.as_ref().map(|s| s.processes());
            pids.extend(procs.into_iter().flatten().filter(|(_, p)| p.environ().iter().any(|v| *v == *mark)).map(|(pid, _)| pid.as_u32()));
        }
        pids.sort();
        pids.dedup();
        pids.into_iter().filter(|p| *p != std::process::id() && *p > 1).map(Proc::of).collect()
    }

    /// Ends a group and its strays: asked first, killed after `patience`.
    fn end(pid: u32, strays: &[Proc], patience: Duration) {
        signal_group(pid, libc::SIGTERM);
        strays.iter().for_each(|p| p.signal(libc::SIGTERM));
        let start = Instant::now();
        while start.elapsed() < patience {
            if !group_alive(pid) && !strays.iter().any(Proc::alive) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if group_alive(pid) {
            signal_group(pid, libc::SIGKILL);
        }
        strays.iter().for_each(|p| p.signal(libc::SIGKILL));
    }

    impl Supervisor for Process {
        fn name(&self) -> &'static str {
            "process"
        }

        fn spawn(&mut self, s: &Spawn) -> Result<Handle, String> {
            // macOS: run the phase in the background QoS band, which throttles
            // CPU and I/O the way CPUWeight=idle does on Linux.
            let taskpolicy = Path::new("/usr/sbin/taskpolicy");
            let mut c = if s.idle && cfg!(target_os = "macos") && taskpolicy.exists() {
                let mut c = Command::new(taskpolicy);
                c.arg("-b").arg(&s.program);
                c
            } else {
                Command::new(&s.program)
            };
            c.args(&s.args).current_dir(s.dir);
            let mut handle = Handle { name: s.name.clone(), mem_cap: s.mem, ..Default::default() };
            // What `strays` knows the run's processes by. The daemon may have
            // been started inside another run; its variable stops here.
            match handle.run() {
                Some(run) => c.env("YARD_RUN", run),
                None => c.env_remove("YARD_RUN"),
            };
            c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            let nice = if s.idle { s.nice } else { 0 };
            unsafe {
                c.pre_exec(move || {
                    libc::setsid();
                    if nice > 0 {
                        libc::setpriority(libc::PRIO_PROCESS, 0, nice);
                    }
                    Ok(())
                });
            }
            let mut child = c.spawn().map_err(|e| format!("could not start {}: {e}", s.program.display()))?;
            let pid = child.id();
            // Not reaped yet, so the number is still its own.
            handle.pid = Some(pid);
            handle.started = who::started(pid);
            handle.boot = who::boot();
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            self.state.insert(s.name.clone(), State { ours: true, ..Default::default() });
            Ok(handle)
        }

        fn poll(&mut self, h: &Handle) -> Usage {
            let Some(pid) = self.group(h) else { return Usage::default() };
            // One process table refresh per tick, shared by every run.
            if self.last_refresh.is_none_or(|t| t.elapsed().as_millis() > 500) {
                self.tree.refresh();
                self.last_refresh = Some(Instant::now());
            }
            let (mem, cpu, n) = self.tree.usage(pid);
            if let Some(cap) = h.mem_cap {
                if mem > cap {
                    // The soft cap: the kernel will not do it here, so we do.
                    self.state.entry(h.name.clone()).or_default().oom = true;
                    let members: Vec<Proc> = self.tree.members(pid).into_iter().map(Proc::of).collect();
                    signal_group(pid, libc::SIGKILL);
                    members.iter().for_each(|p| p.signal(libc::SIGKILL));
                }
            }
            Usage { alive: true, mem: (n > 0).then_some(mem), cpu: (n > 0).then_some(cpu) }
        }

        fn stop(&mut self, h: &Handle) {
            let Some(pid) = self.group(h) else { return };
            let run = h.run().map(String::from);
            std::thread::spawn(move || {
                // Found before anything is signalled: a parent that dies takes
                // the trail to its children with it.
                let strays = strays(pid, run.as_deref());
                end(pid, &strays, Duration::from_secs(10));
            });
        }

        fn post_mortem(&mut self, h: &Handle) -> Ended {
            if self.state.get(&h.name).is_some_and(|s| s.oom) {
                Ended::Oom
            } else {
                Ended::Unknown
            }
        }

        fn forget(&mut self, h: &Handle, _failed: bool) {
            let group = self.group(h);
            self.state.remove(&h.name);
            // What a step left in the background goes with the phase, as in a
            // systemd unit. The runner reports before it exits: let it.
            let Some(pid) = group else { return };
            let leader = Proc { pid, started: h.started.or_else(|| who::started(pid)) };
            std::thread::spawn(move || {
                let start = Instant::now();
                while leader.alive() && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if group_alive(pid) {
                    end(pid, &[], Duration::from_secs(5));
                }
            });
        }

        fn recover_launch(&mut self, h: &mut Handle, spec: &Path, phase: &str) -> bool {
            if self.poll(h).alive {
                return true;
            }
            if let Some(pid) = find_runner_pid(spec, phase) {
                h.pid = Some(pid);
                h.started = who::started(pid);
                h.boot = who::boot();
                self.state.entry(h.name.clone()).or_default().ours = true;
                return true;
            }
            false
        }
    }
}

// ---------------------------------------------------------------- job

#[cfg(windows)]
pub mod job {
    use super::*;
    use std::collections::HashMap;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::Foundation::{CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE};
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, IDLE_PRIORITY_CLASS};

    const JOB_OBJECT_QUERY: u32 = 0x0004;
    const JOB_OBJECT_TERMINATE: u32 = 0x0008;

    struct State {
        job: HANDLE,
        cpu_prev: Option<(i64, std::time::Instant)>,
        /// When its processes were last read, and which there were.
        read: Option<(std::time::Instant, Vec<u32>)>,
    }

    pub struct Job {
        state: HashMap<String, State>,
        tree: Tree,
    }

    impl Job {
        pub fn new() -> Job {
            Job { state: HashMap::new(), tree: Tree::new() }
        }

        fn job_handle(&mut self, name: &str) -> Option<HANDLE> {
            if let Some(s) = self.state.get(name) {
                return Some(s.job);
            }
            // Adopted after a daemon restart: reopen the job by name.
            let wide = wide(&job_name(name));
            let h = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, 0, wide.as_ptr()) };
            if h.is_null() {
                return None;
            }
            self.state.insert(name.to_string(), State { job: h, cpu_prev: None, read: None });
            Some(h)
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn job_name(name: &str) -> String {
        format!("Local\\{name}")
    }

    /// Waits to be in the job, as the runner. The daemon puts it there just
    /// after starting it, and what the runner starts before that is in no job:
    /// out of its caps, and left running by a stop.
    pub fn enter(name: &str) {
        let wide = wide(&job_name(name));
        let job = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY, 0, wide.as_ptr()) };
        if job.is_null() {
            return;
        }
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(5) {
            let mut inside = 0;
            let asked = unsafe { IsProcessInJob(GetCurrentProcess(), job, &mut inside) };
            if asked == 0 || inside != 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        unsafe { CloseHandle(job) };
    }

    fn accounting(job: HANDLE) -> Option<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut _,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(info)
    }

    fn pids(job: HANDLE) -> Vec<u32> {
        // Room for 256 processes is plenty for one task.
        #[repr(C)]
        struct List {
            assigned: u32,
            in_list: u32,
            ids: [usize; 256],
        }
        let mut l: List = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                &mut l as *mut _ as *mut _,
                std::mem::size_of::<List>() as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return vec![];
        }
        l.ids[..(l.in_list as usize).min(256)].iter().map(|p| *p as u32).collect()
    }

    impl Supervisor for Job {
        fn name(&self) -> &'static str {
            "job"
        }

        fn spawn(&mut self, s: &Spawn) -> Result<Handle, String> {
            let wide_name = wide(&job_name(&s.name));
            let job = unsafe { CreateJobObjectW(std::ptr::null(), wide_name.as_ptr()) };
            if job.is_null() {
                return Err(format!("could not create a job object: {}", std::io::Error::last_os_error()));
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            if let Some(m) = s.mem {
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                limits.JobMemoryLimit = m as usize;
            }
            if s.idle {
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
                limits.BasicLimitInformation.PriorityClass = IDLE_PRIORITY_CLASS;
            }
            if limits.BasicLimitInformation.LimitFlags != 0 {
                unsafe {
                    SetInformationJobObject(
                        job,
                        JobObjectExtendedLimitInformation,
                        &limits as *const _ as *const _,
                        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    );
                }
            }
            let mut flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
            if s.idle {
                flags |= IDLE_PRIORITY_CLASS;
            }
            let mut c = Command::new(&s.program);
            c.args(&s.args).current_dir(s.dir).creation_flags(flags);
            c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            let mut child = match c.spawn() {
                Ok(c) => c,
                Err(e) => {
                    unsafe { CloseHandle(job) };
                    return Err(format!("could not start {}: {e}", s.program.display()));
                }
            };
            if unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) } == 0 {
                let e = std::io::Error::last_os_error();
                let _ = child.kill();
                let _ = child.wait();
                unsafe { CloseHandle(job) };
                return Err(format!("could not put the run in its job object: {e}"));
            }
            // Windows forgets a job's name when the last handle closes, also
            // while processes are still in the job, and then a daemon that
            // starts again could not reopen it. So the runner gets a handle of
            // its own, from here: were it left to open one, a daemon that goes
            // at once would take the name with it first.
            let mut theirs: HANDLE = std::ptr::null_mut();
            unsafe {
                DuplicateHandle(GetCurrentProcess(), job, child.as_raw_handle() as HANDLE, &mut theirs, 0, 0, DUPLICATE_SAME_ACCESS);
            }
            let pid = child.id();
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            self.state.insert(s.name.clone(), State { job, cpu_prev: None, read: None });
            Ok(Handle { name: s.name.clone(), pid: Some(pid), mem_cap: s.mem, ..Default::default() })
        }

        fn poll(&mut self, h: &Handle) -> Usage {
            let Some(job) = self.job_handle(&h.name) else { return Usage::default() };
            let Some(acct) = accounting(job) else { return Usage::default() };
            if acct.ActiveProcesses == 0 {
                return Usage::default();
            }
            let busy = acct.TotalUserTime + acct.TotalKernelTime; // 100 ns units
            let now = std::time::Instant::now();
            let st = self.state.get_mut(&h.name).unwrap();
            let mut cpu = None;
            if let Some((prev, at)) = st.cpu_prev {
                let wall = now.duration_since(at).as_nanos().max(1) as f64 / 100.0;
                cpu = Some(((busy - prev) as f64 / wall * 100.0) as f32);
            }
            st.cpu_prev = Some((busy, now));
            let job_pids = pids(job);
            // Each job by its own clock: they are asked after one by one, and one
            // shared left every job but the first without a reading.
            if st.read.as_ref().is_none_or(|(t, _)| t.elapsed().as_millis() > 500) {
                // The ones that ended since are asked for too, which drops them.
                // No process twice: sysinfo takes the second time for its end.
                let before = st.read.take().map(|(_, p)| p).unwrap_or_default();
                let ended = before.iter().filter(|p| !job_pids.contains(p));
                let spids: Vec<sysinfo::Pid> = job_pids.iter().chain(ended).map(|&p| sysinfo::Pid::from_u32(p)).collect();
                self.tree.refresh_pids(&spids);
                st.read = Some((now, job_pids.clone()));
            }
            let mem: u64 = job_pids.into_iter().filter_map(|p| self.tree.memory_of(p)).sum();
            Usage { alive: true, mem: (mem > 0).then_some(mem), cpu }
        }

        fn stop(&mut self, h: &Handle) {
            if let Some(job) = self.job_handle(&h.name) {
                unsafe { TerminateJobObject(job, 1) };
            }
        }

        fn post_mortem(&mut self, h: &Handle) -> Ended {
            let Some(job) = self.job_handle(&h.name) else { return Ended::Unknown };
            let mut v: JOBOBJECT_LIMIT_VIOLATION_INFORMATION = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                QueryInformationJobObject(
                    job,
                    JobObjectLimitViolationInformation,
                    &mut v as *mut _ as *mut _,
                    std::mem::size_of::<JOBOBJECT_LIMIT_VIOLATION_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            if ok != 0 && v.ViolationLimitFlags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0 {
                Ended::Oom
            } else {
                Ended::Unknown
            }
        }

        fn forget(&mut self, h: &Handle, _failed: bool) {
            if let Some(s) = self.state.remove(&h.name) {
                unsafe { CloseHandle(s.job) };
            }
        }

        fn recover_launch(&mut self, h: &mut Handle, spec: &Path, phase: &str) -> bool {
            self.poll(h).alive || find_runner_pid(spec, phase).is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_programs() {
        let sh = if cfg!(windows) { "cmd" } else { "sh" };
        assert!(which(sh).is_some());
        assert!(which("definitely-not-a-program-xyz").is_none());
        assert!(!default_shell().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_jobs_memory_is_read_at_every_look() {
        let mut j = job::Job::new();
        let dir = std::env::temp_dir();
        let h = j
            .spawn(&Spawn {
                name: format!("switchyard-t-{}", std::process::id()),
                description: "test".into(),
                dir: &dir,
                program: "cmd".into(),
                args: vec!["/c".into(), "ping -n 12 127.0.0.1".into()],
                mem: None,
                idle: false,
                nice: 0,
            })
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1000));
        let mut seen = vec![];
        for _ in 0..3 {
            let u = j.poll(&h);
            seen.push((u.alive, u.mem));
            std::thread::sleep(std::time::Duration::from_millis(600));
        }
        j.stop(&h);
        assert!(seen.iter().all(|(alive, mem)| *alive && mem.is_some()), "{seen:?}");
    }

    #[cfg(unix)]
    fn spawn(p: &mut process::Process, name: &str, script: &str) -> Handle {
        let dir = std::env::temp_dir();
        p.spawn(&Spawn {
            name: name.into(),
            description: "test".into(),
            dir: &dir,
            program: "sh".into(),
            args: vec!["-c".into(), script.into()],
            mem: None,
            idle: true,
            nice: 19,
        })
        .unwrap()
    }

    #[cfg(unix)]
    fn pause(ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    #[cfg(unix)]
    #[test]
    fn process_backend_runs_and_stops() {
        let mut p = process::Process::new();
        let h = spawn(&mut p, "yard-test", "sleep 30");
        pause(300);
        assert!(p.poll(&h).alive);
        p.stop(&h);
        pause(1000);
        assert!(!p.poll(&h).alive);
        assert_eq!(p.post_mortem(&h), Ended::Unknown);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn another_process_with_the_same_number_is_not_ours() {
        let h = spawn(&mut process::Process::new(), "switchyard-t-91-build", "exec sleep 30");
        pause(200);
        assert!(h.started.is_some() && h.boot.is_some());
        let alive = |h: &Handle| process::Process::new().poll(h).alive;
        assert!(alive(&h), "a daemon that comes later finds it");
        let reused = Handle { started: h.started.map(|s| s + 1), ..h.clone() };
        let rebooted = Handle { boot: Some("another boot".into()), ..h.clone() };
        // As an older daemon saved it: only a runner of ours will do.
        let old = Handle { started: None, boot: None, ..h.clone() };
        for (what, not) in [("reused", reused), ("rebooted", rebooted), ("old", old)] {
            assert!(!alive(&not), "{what}");
            process::Process::new().stop(&not);
            pause(400);
            assert!(alive(&h), "{what}: stopping it hit the wrong process");
        }
        process::Process::new().stop(&h);
        pause(1500);
        assert!(!alive(&h));
    }

    #[cfg(unix)]
    fn pid_from(path: &Path) -> i32 {
        for _ in 0..50 {
            if let Some(p) = std::fs::read_to_string(path).ok().and_then(|t| t.trim().parse().ok()) {
                return p;
            }
            pause(100);
        }
        panic!("{} never came", path.display());
    }

    #[cfg(unix)]
    fn gone(pid: i32) -> bool {
        (0..50).any(|_| {
            pause(100);
            unsafe { libc::kill(pid, 0) != 0 }
        })
    }

    /// A child left in the background ends with its phase.
    #[cfg(unix)]
    #[test]
    fn process_backend_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("yard-left-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("bg");
        let mut p = process::Process::new();
        let h = spawn(&mut p, "switchyard-t-92-build", &format!("sleep 60 & echo $! > '{}'", f.display()));
        let bg = pid_from(&f);
        assert!(p.poll(&h).alive, "the group lives on in the background child");
        p.forget(&h, false);
        assert!(gone(bg), "the background child outlived the phase");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stopping reaches a child that left for a session of its own, and one
    /// that cut itself loose from the tree as well.
    #[cfg(target_os = "linux")]
    #[test]
    fn process_backend_stops_children_in_other_sessions() {
        if which("setsid").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("yard-setsid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (kept, loose) = (dir.join("kept"), dir.join("loose"));
        let mut p = process::Process::new();
        let run = 930_000 + std::process::id() as u64;
        let h = spawn(
            &mut p,
            &format!("switchyard-t-{run}-build"),
            &format!(
                "setsid sh -c 'echo $$ > {}; exec sleep 60' & (setsid sh -c 'echo $$ > {}; exec sleep 60' &) ; wait",
                kept.display(),
                loose.display()
            ),
        );
        let (kept, loose) = (pid_from(&kept), pid_from(&loose));
        p.stop(&h);
        assert!(gone(kept), "the child in its own session outlived the stop");
        assert!(gone(loose), "the child cut loose outlived the stop");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
