//! The served lane: execs other machines send, run here in Docker.
//!
//! The daemon asks Docker what it has ([`probe`]) and how busy its jobs are
//! ([`poll`]). The runner, inside the run's own unit as for any build here,
//! does the run itself ([`run`]): the tree is already in its stage (the link
//! put it there), the image is built when its tag is missing, the container
//! runs detached, its log streams into the run's log, and the stage keeps
//! what it left until the machine that sent it collects it. A daemon that
//! restarts meanwhile finds the runner going as it finds any unit; a runner
//! started again for the same run finds the container by name and follows it
//! from where its log left off. On the machine that sends it, the runner is
//! [`crate::dispatch::run`].
//!
//! Docker is asked with short POSIX shell lines, here.

use crate::spec::{RemoteSpec, RunSpec, Served};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use yard_core::config::ServeConfig;
use yard_core::manifest::shell_quote;
use yard_core::protocol::{request, Request};

/// How long a short command may take.
const SHORT: Duration = Duration::from_secs(60);
/// How many image tags of a repository are kept when pruning after a build
/// (the tag just built and any tag another live run is starting with are
/// always kept as well).
const KEEP_IMAGES: usize = 6;
/// How long a runner keeps asking after a container Docker cannot tell it
/// about.
const LOST_AFTER: Duration = Duration::from_secs(600);

/// What the daemon's commands to a peer run with (its links' `ssh`): a
/// task's environment, `path_prepend` and `env_passthrough` included, so a
/// wrapper named there is found as a step would find it. The daemon's own
/// PATH is its service manager's. The runner already runs with it, so there
/// it is never set.
static PLACE_ENV: std::sync::RwLock<Option<std::sync::Arc<BTreeMap<String, String>>>> = std::sync::RwLock::new(None);

/// Sets the environment those commands run with in this process.
pub fn set_env(env: BTreeMap<String, String>) {
    if let Ok(mut e) = PLACE_ENV.write() {
        *e = Some(std::sync::Arc::new(env));
    }
}

fn place_env(c: &mut Command) {
    if let Some(env) = PLACE_ENV.read().ok().and_then(|e| e.clone()) {
        c.envs(env.iter());
    }
}

/// `script` run on `host` through an `ssh` command (a link to a peer).
pub fn ssh(ssh: &[String], host: &str, script: &str) -> Command {
    let prog = ssh.first().cloned().unwrap_or_else(|| "ssh".into());
    #[cfg(windows)]
    let prog = crate::supervise::which(&prog).map(|p| p.to_string_lossy().to_string()).unwrap_or(prog);
    let mut c = Command::new(prog);
    place_env(&mut c);
    c.args(ssh.iter().skip(1)).arg(host).arg(script).stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// `script` run by this machine's POSIX shell.
fn sh(script: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(script).stdin(Stdio::null());
    c
}

/// A stderr line as a place's reason. A peer's attended command run through
/// broker fails with one JSON line (`{"error":"no_grant","names":
/// ["YARD_SSH_KEY"],"ask_human":...}`); that reads "no_grant: YARD_SSH_KEY"
/// on the board. Any other line is kept as it is.
pub fn plain(line: &str) -> String {
    let Ok(serde_json::Value::Object(o)) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return line.to_string();
    };
    let Some(code) = o.get("error").and_then(|v| v.as_str()) else { return line.to_string() };
    let mut out = code.to_string();
    let names: Vec<&str> =
        o.get("names").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|n| n.as_str()).collect()).unwrap_or_default();
    if !names.is_empty() {
        out = format!("{out}: {}", names.join(", "));
    }
    if let Some(m) = o.get("message").and_then(|v| v.as_str()).filter(|m| !m.is_empty()) {
        out = format!("{out}: {m}");
    }
    out
}

/// Words for a POSIX shell.
fn quoted(args: &[String]) -> String {
    args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

/// What became of a command.
#[derive(Debug, Default)]
struct Ran {
    code: i32,
    out: Vec<u8>,
    /// The first line it said on stderr.
    said: Option<String>,
    stopped: bool,
    timed_out: bool,
}

impl Ran {
    fn why(&self) -> String {
        match &self.said {
            Some(s) => plain(s),
            None if self.timed_out => "no answer".into(),
            None => format!("exit {}", self.code),
        }
    }
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.out).to_string()
    }
}

/// Runs `c`: `input` on its stdin, stderr into `log` (and its first line
/// kept), stdout kept or into `log`. Ends it when `stop` appears or `limit`
/// passes.
fn call(mut c: Command, input: Option<Vec<u8>>, log: Option<&File>, keep: bool, stop: Option<&Path>, limit: Option<Duration>) -> Ran {
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    c.stdout(match (keep, log) {
        (true, _) => Stdio::piped(),
        (false, Some(l)) => l.try_clone().map(Stdio::from).unwrap_or(Stdio::null()),
        (false, None) => Stdio::null(),
    });
    c.stderr(Stdio::piped());
    // Its own process group, so a stop reaches what the shell started (a
    // `docker build` under `sh -c`), not the shell alone.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            let prog = c.get_program().to_string_lossy().to_string();
            return Ran { code: 127, said: Some(format!("could not start {prog}: {e}")), ..Default::default() };
        }
    };
    if let (Some(data), Some(mut sin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = sin.write_all(&data);
        });
    }
    let out = child.stdout.take().map(|mut o| {
        std::thread::spawn(move || {
            let mut buf = vec![];
            let _ = o.read_to_end(&mut buf);
            buf
        })
    });
    let err = child.stderr.take().map(|e| {
        let mut log = log.and_then(|l| l.try_clone().ok());
        std::thread::spawn(move || {
            let mut first = None;
            // As bytes: a compiler's Latin-1 message must not end the reading,
            // and with it the build that then finds its pipe closed.
            let mut e = BufReader::new(e);
            let mut buf = vec![];
            while e.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
                let line = String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']).to_string();
                buf.clear();
                if let Some(l) = log.as_mut() {
                    let _ = writeln!(l, "{line}");
                }
                if first.is_none() && !line.trim().is_empty() {
                    first = Some(line.trim().to_string());
                }
            }
            first
        })
    });
    let start = Instant::now();
    let (mut stopped, mut timed_out) = (false, false);
    let mut asked: Option<Instant> = None;
    let mut backoff = Duration::from_millis(5);
    #[cfg(target_os = "linux")]
    let pidfd = {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::c_int, 0) as libc::c_int };
        (fd >= 0).then_some(fd)
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        if !stopped && stop.is_some_and(|p| p.exists()) {
            stopped = true;
        }
        if !timed_out && limit.is_some_and(|l| start.elapsed() > l) {
            timed_out = true;
        }
        if stopped || timed_out {
            match asked {
                None => {
                    asked = Some(Instant::now());
                    end_group(&mut child, false);
                }
                Some(t) if t.elapsed() > GRACE => end_group(&mut child, true),
                Some(_) => {}
            }
        }
        let wait_ms = if stop.is_some() || limit.is_some() { 50 } else { 200 };
        #[cfg(target_os = "linux")]
        {
            if let Some(fd) = pidfd {
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                let _ = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                continue;
            }
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_millis(wait_ms.max(5) as u64));
    };
    #[cfg(target_os = "linux")]
    if let Some(fd) = pidfd {
        unsafe {
            libc::close(fd);
        }
    }
    // What of its group outlived it gets the rest of its grace, then SIGKILL.
    if let Some(t) = asked {
        while group_alive(&child) && t.elapsed() < GRACE {
            std::thread::sleep(Duration::from_millis(100));
        }
        if group_alive(&child) {
            end_group(&mut child, true);
        }
    }
    let code = status.map(crate::runner::code_of).unwrap_or(1);
    Ran {
        code,
        out: out.and_then(|t| t.join().ok()).unwrap_or_default(),
        said: err.and_then(|t| t.join().ok()).flatten(),
        stopped,
        timed_out,
    }
}

/// How long a stopped command's group has to end after SIGTERM before SIGKILL.
const GRACE: Duration = Duration::from_secs(10);

/// Ends a command and everything in its process group. The first ask is
/// SIGTERM, which the Docker CLI takes as "cancel the build" (BuildKit then
/// stops the build too); `hard` is SIGKILL. Elsewhere the command alone is
/// killed.
pub fn end_group(child: &mut std::process::Child, hard: bool) {
    #[cfg(unix)]
    {
        let sig = if hard { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: signals the group the child leads (process_group(0)).
        unsafe {
            libc::kill(-(child.id() as i32), sig);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = hard;
        let _ = child.kill();
    }
}

/// Asks a command alone, and nothing it started, to end.
pub fn ask_to_end(child: &mut std::process::Child) {
    #[cfg(unix)]
    // SAFETY: a plain signal to a child that has not been waited for.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    // There is no softer way elsewhere.
    #[cfg(not(unix))]
    let _ = child.kill();
}

/// Whether anything is left in the command's process group.
pub fn group_alive(child: &std::process::Child) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks the group exists.
        unsafe { libc::kill(-(child.id() as i32), 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = child;
        false
    }
}

/// Runs a short command on a place for its output: Err with the first thing
/// it said on stderr when it failed.
fn ask(c: Command) -> Result<String, String> {
    let r = call(c, None, None, true, None, Some(SHORT));
    if r.code == 0 && !r.timed_out {
        Ok(r.stdout())
    } else {
        Err(r.why())
    }
}

// ------------------------------------------------------------- the daemon

/// What Docker said when it was reached.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Probe {
    pub cpus: f32,
    pub mem: u64,
    pub containers: Vec<(String, String)>,
}

/// How busy the served lane's jobs are: cores and memory per run, from
/// `docker stats`, and every container this daemon has, with its state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Load {
    pub runs: BTreeMap<u64, (f32, u64)>,
    pub containers: Vec<(String, String)>,
}

/// The containers this daemon started: `yard-<run>` and its state.
fn list_containers(docker: &str, owner: &str) -> String {
    format!("{docker} ps -a --filter label=yard.owner={} --format '{{{{.Names}}}} {{{{.State}}}}'", shell_quote(owner))
}

fn parse_containers(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let (name, state) = l.trim().split_once(' ')?;
            name.starts_with("yard-").then(|| (name.to_string(), state.trim().to_string()))
        })
        .collect()
}

/// The run a container is of.
pub fn run_of(container: &str) -> Option<u64> {
    container.strip_prefix("yard-")?.parse().ok()
}

/// Whether Docker answers, and what it has.
pub fn probe(p: &ServeConfig, owner: &str) -> Result<Probe, String> {
    let d = quoted(&p.docker);
    let script = format!("{d} info --format '{{{{.NCPU}}}} {{{{.MemTotal}}}}' && echo --- && {}", list_containers(&d, owner));
    let out = ask(sh(&script))?;
    let (head, rest) = out.split_once("---").unwrap_or((&out, ""));
    let mut info = head.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().split_whitespace();
    let cpus = info.next().and_then(|n| n.parse::<f32>().ok()).ok_or_else(|| format!("docker info said: {}", out.trim()))?;
    let mem = info.next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    Ok(Probe { cpus, mem, containers: parse_containers(rest) })
}

/// How busy this daemon's served jobs are. Only `docker ps` failing fails the
/// poll: `docker stats --no-stream` says just "EOF" and exits 1 when one of
/// the containers it was given stops during the call (Docker 27.5, a sync or
/// image container of a second or two), so it is asked again with the
/// containers then running, and a second miss leaves this poll without load
/// numbers instead of marking the place down.
pub fn poll(p: &ServeConfig, owner: &str) -> Result<Load, String> {
    let d = quoted(&p.docker);
    let o = shell_quote(owner);
    let ps_all = format!("{d} ps -a --filter label=yard.owner={o} --format '{{{{.ID}}}} {{{{.Names}}}} {{{{.State}}}}'");
    let stats = format!("{d} stats --no-stream --format '{{{{.Name}}}} {{{{.CPUPerc}}}} {{{{.MemUsage}}}}'");
    // Single `docker ps -a` lists all containers and extracts running IDs for `stats`.
    let script = format!(
        "all=$({ps_all}) || exit 1; \
         ids=$(printf '%s\\n' \"$all\" | awk '$3 == \"running\" {{print $1}}'); \
         if [ -n \"$ids\" ]; then {stats} $ids 2>/dev/null || {{ \
           ids=$({d} ps -q --filter label=yard.owner={o}) || exit 1; \
           [ -z \"$ids\" ] || {stats} $ids 2>/dev/null || true; \
         }}; fi; \
         echo ---; \
         printf '%s\\n' \"$all\" | awk 'NF >= 3 {{print $2, $3}}'",
    );
    let out = ask(sh(&script))?;
    let (stats, rest) = out.split_once("---").unwrap_or((&out, ""));
    Ok(Load { runs: parse_stats(stats), containers: parse_containers(rest) })
}

/// `docker stats` lines: "yard-17 150.3% 1.2GiB / 4GiB".
fn parse_stats(text: &str) -> BTreeMap<u64, (f32, u64)> {
    let mut out = BTreeMap::new();
    for l in text.lines() {
        let mut w = l.split_whitespace();
        let (Some(run), Some(cpu), Some(mem)) = (w.next().and_then(run_of), w.next(), w.next()) else { continue };
        let cpu = cpu.trim_end_matches('%').parse::<f32>().unwrap_or(0.0) / 100.0;
        out.insert(run, (cpu, yard_core::size::parse_size(mem).unwrap_or(0)));
    }
    out
}

/// Removes containers nobody follows any more (their runner is gone).
pub fn remove(p: &ServeConfig, names: &[String]) {
    let script = format!("{} rm -f {} >/dev/null 2>&1; true", quoted(&p.docker), quoted(names));
    let _ = call(sh(&script), None, None, false, None, Some(SHORT));
}

/// Marks the containers of one daemon (this machine, this state folder), so
/// another daemon using the same Docker never takes them for its own.
pub fn owner() -> String {
    let host = sysinfo::System::host_name().unwrap_or_else(|_| "host".into());
    let host: String = host.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>().to_lowercase();
    format!("{host}-{:08x}", fnv(yard_core::paths::state_dir().to_string_lossy().as_bytes()) as u32)
}

pub fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

// ------------------------------------------------------------- the runner

/// What the runner has done so far, in the run's scratch folder, for a runner
/// that picks the run up again.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// The container was started.
    container: bool,
    /// The timestamp of the last log line copied.
    since: Option<String>,
}

/// Why a stage did not go on.
enum Stop {
    /// It failed with this code.
    Code(i32),
    /// Stopped from the board or the CLI.
    Stopped,
    /// Docker does not answer: nothing ran.
    Down(String),
}

/// Whether Docker itself answers, with what it says when it does not. Asked
/// when something failed that may only have failed for that.
fn docker_up(d: &str) -> Result<(), Stop> {
    ask(sh(&format!("{d} info --format '{{{{.ServerVersion}}}}'"))).map(|_| ()).map_err(|e| Stop::Down(plain(&e)))
}

/// The paths of one run.
struct Paths {
    work: String,
    run: String,
    src: String,
    container: String,
    /// The repository's kept folders (`[remote].caches`), one under it each.
    cache: String,
}

impl Paths {
    fn new(r: &RemoteSpec, s: &Served, run: u64) -> Paths {
        let w = s.work.trim_end_matches('/');
        Paths {
            work: w.to_string(),
            run: format!("{w}/runs/{}", s.stage),
            src: format!("{w}/runs/{}/src", s.stage),
            container: format!("yard-{run}"),
            cache: format!("{w}/cache/{}", r.cache_key),
        }
    }

    /// Each cache: its folder here, and where it is mounted in the container.
    fn caches(&self, r: &RemoteSpec) -> Vec<(String, String)> {
        r.caches
            .iter()
            .map(|c| {
                let c = c.replace('\\', "/").trim_matches('/').trim_start_matches("./").to_string();
                (format!("{}/{}", self.cache, slug(&c.replace('/', "__"))), format!("/src/{c}"))
            })
            .collect()
    }

    /// Each `[remote].also` folder: its name under the stage's `also`, and
    /// where it is mounted in the container.
    fn also(&self, r: &RemoteSpec) -> Vec<(String, String)> {
        r.also.iter().filter_map(|a| also_name(a)).collect()
    }
}

/// A folder of `[remote].also`: its name in a stage's `also` folder, and
/// where it is mounted in the container. None for one the manifest may not
/// name.
pub fn also_name(also: &str) -> Option<(String, String)> {
    let inside = yard_core::manifest::also_inside(also)?;
    Some((slug(inside.trim_start_matches('/').replace('/', "__").as_str()), inside))
}

/// Letters, digits and `._-`, the rest as `-`.
pub fn slug(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect()
}

/// Runs an exec another machine sent: image, container, and the stage
/// keeps what it left. A spec that names a peer is the sending side's.
pub fn run(spec: &RunSpec, r: &RemoteSpec, path: &str) -> Result<i32> {
    let Some(sv) = r.served.clone() else { return crate::dispatch::run(spec, r, path) };
    let mut log = crate::runner::open_log(spec)?;
    let stop = Path::new(path).with_file_name(format!("{}.stop", spec.run));
    let state_file = spec.scratch.join("remote.json");
    let mut state: State = std::fs::read_to_string(&state_file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let step = spec.steps.first().cloned();
    let name = step.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| "command".into());
    let argv = step.and_then(|s| s.argv).unwrap_or_default();
    // Numbered as the sender has them: its sync is step 1, its output 4.
    let total = if r.outputs.is_empty() { 3 } else { 4 };
    let p = Paths::new(r, &sv, spec.run);
    let started = Instant::now();
    let progress = |index: usize, name: &str| {
        let _ = request(&Request::Progress { run: spec.run, index, total, name: name.into(), attempt: 1 });
    };
    let save = |state: &State| {
        let _ = std::fs::write(&state_file, serde_json::to_string(state).unwrap_or_default());
    };
    let end = |log: &mut File, code: i32, oom: bool, step: usize| -> Result<i32> {
        // Held for the sender to collect.
        let _ = std::fs::write(Path::new(&p.run).join("held"), code.to_string());
        if code == 0 {
            writeln!(log, "===== build ok · {} =====", yard_core::model::duration(started.elapsed().as_secs_f64()))?;
        } else {
            let why = crate::runner::out_of_memory(code, oom);
            writeln!(log, "===== exit {code} · step {step} of {total} · stopped{why} =====")?;
        }
        log.flush()?;
        Ok(crate::runner::finish(spec, path, "build", code, oom, None))
    };
    // Nothing ran: this machine is a place that is down, and the sender takes
    // the job to its next one.
    let down = |log: &mut File, why: &str| -> Result<i32> {
        writeln!(log, "switchyard: Docker here is down: {why}")?;
        log.flush()?;
        Ok(crate::runner::finish(spec, path, "build", 0, false, Some((why, true))))
    };

    if !state.container {
        let Some((repo, _)) = split_tag(&sv.tag) else {
            writeln!(log, "switchyard: bad image tag {}", sv.tag)?;
            log.flush()?;
            return end(&mut log, 1, false, 2);
        };
        let _ = std::fs::write(Path::new(&p.run).join("run"), spec.run.to_string());
        // Held until the container is created so a concurrent build's prune
        // cannot remove this run's tag between inspect/build and `docker run`.
        let pin = ImagePin::acquire(Path::new(&p.work), Path::new(&p.run), repo, &sv.tag);
        writeln!(log, "===== image =====")?;
        log.flush()?;
        progress(2, "image");
        let tag = match image(r, &sv, &p, &log, &stop) {
            Ok(t) => t,
            Err(Stop::Code(c)) => return end(&mut log, c, false, 2),
            Err(Stop::Stopped) => return end(&mut log, 143, false, 2),
            Err(Stop::Down(why)) => return down(&mut log, &why),
        };
        if !r.caches.is_empty() {
            writeln!(log, "{} kept in {}", r.caches.join(", "), p.cache)?;
        }
        writeln!(log, "===== step 3/{total}: {name} =====")?;
        log.flush()?;
        progress(3, &name);
        if stop.exists() {
            return end(&mut log, 143, false, 3);
        }
        match start(spec, r, &sv, &p, &tag, &argv, &log) {
            Ok(()) => {
                drop(pin);
                state.container = true;
                save(&state);
            }
            Err(Stop::Code(c)) => return end(&mut log, c, false, 3),
            Err(Stop::Stopped) => return end(&mut log, 143, false, 3),
            Err(Stop::Down(why)) => return down(&mut log, &why),
        }
    } else {
        progress(3, &name);
        writeln!(log, "switchyard: following {} again", p.container)?;
    }

    let followed = follow(&sv, &p, &mut log, &stop, &mut state, &|s: &State| save(s));
    let (code, killed) = match followed {
        Ok(x) => x,
        Err(why) => {
            writeln!(log, "switchyard: lost {}: {why}", p.container)?;
            log.flush()?;
            let _ = std::fs::remove_file(&state_file);
            return end(&mut log, 1, false, 3);
        }
    };
    log.flush()?;
    // Docker says so for any process the kernel took; the command may have
    // lived on without it.
    let oom = killed && code != 0;
    let cap = yard_core::size::human(r.mem);
    if killed && code >= 128 {
        writeln!(log, "switchyard: the container passed its {cap} memory cap and was killed")?;
    } else if killed {
        writeln!(log, "switchyard: a process in the container passed the {cap} memory cap and was killed")?;
    }
    let script = format!("{} rm -f {} >/dev/null 2>&1; true", quoted(&sv.docker), p.container);
    let _ = call(sh(&script), None, None, false, None, Some(SHORT));
    let _ = std::fs::remove_file(&state_file);
    end(&mut log, code, oom, 3)
}

/// Validates a `yard/<repo>:<tag>` reference and returns `(repo, tag)`.
fn split_tag(tag: &str) -> Option<(&str, &str)> {
    if !tag.starts_with("yard/") || !tag.chars().all(|c| c.is_ascii_alphanumeric() || "/:._-".contains(c)) {
        return None;
    }
    let (repo, suffix) = tag.split_once(':')?;
    if repo.len() <= "yard/".len() || suffix.is_empty() || suffix.contains(':') || suffix == "<none>" {
        return None;
    }
    Some((repo, suffix))
}

/// Serializes image pinning and pruning for one repository across runners.
struct RepoLock(File);

impl RepoLock {
    fn acquire(work: &Path, repo: &str) -> Option<RepoLock> {
        let dir = work.join("images");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{}.lock", slug(repo)));
        let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).ok()?;
        f.lock().ok()?;
        Some(RepoLock(f))
    }
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Marks a stage's image tag as in use by a live runner until its container is
/// created (or the runner exits).
struct ImagePin {
    lock: Option<File>,
    tag_path: PathBuf,
    lock_path: PathBuf,
}

impl ImagePin {
    fn acquire(work: &Path, run_dir: &Path, repo: &str, tag: &str) -> ImagePin {
        let _repo_lock = RepoLock::acquire(work, repo);
        let tag_path = run_dir.join("image");
        let lock_path = run_dir.join("image.lock");
        let _ = std::fs::create_dir_all(run_dir);
        let _ = std::fs::write(&tag_path, tag);
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .ok()
            .and_then(|f| f.lock().ok().map(|()| f));
        ImagePin { lock, tag_path, lock_path }
    }
}

impl Drop for ImagePin {
    fn drop(&mut self) {
        if let Some(f) = self.lock.take() {
            let _ = f.unlock();
        }
        let _ = std::fs::remove_file(&self.lock_path);
        let _ = std::fs::remove_file(&self.tag_path);
    }
}

/// Tag suffixes of `repo` currently pinned by other live runners.
fn active_pinned_tags(work: &Path, repo: &str) -> std::collections::HashSet<String> {
    let mut pinned = std::collections::HashSet::new();
    let Ok(entries) = std::fs::read_dir(work.join("runs")) else { return pinned };
    for entry in entries.flatten() {
        let dir = entry.path();
        let tag_path = dir.join("image");
        let lock_path = dir.join("image.lock");
        if !tag_path.is_file() || !lock_path.is_file() {
            continue;
        }
        let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&lock_path) else { continue };
        match f.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {
                if let Ok(text) = std::fs::read_to_string(&tag_path) {
                    if let Some((r, suffix)) = split_tag(text.trim()) {
                        if r == repo {
                            pinned.insert(suffix.to_string());
                        }
                    }
                }
            }
            Ok(()) => {
                // Stale pin from a runner that exited without dropping it.
                let _ = f.unlock();
            }
            Err(_) => {}
        }
    }
    pinned
}

/// Chooses excess tags to remove from `listed` (Docker's newest-first order).
/// The newest `keep` distinct tags are kept, and `current` and `pinned` are
/// never pruned even when they sort past `keep` (e.g. a build served from cache).
fn tags_to_prune(listed: &[String], current: &str, pinned: &std::collections::HashSet<String>, keep: usize) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut unique = vec![];
    for raw in listed {
        let t = raw.trim();
        if !t.is_empty() && t != "<none>" && seen.insert(t.to_string()) {
            unique.push(t.to_string());
        }
    }
    unique.into_iter().skip(keep).filter(|t| t != current && !pinned.contains(t)).collect()
}

/// Removes excess tags of `repo`, preserving `current` and any tag pinned by
/// another live runner.
fn prune_images(work: &Path, docker: &[String], repo: &str, current: &str) {
    let Some(_lock) = RepoLock::acquire(work, repo) else { return };
    let pinned = active_pinned_tags(work, repo);
    let d = quoted(docker);
    let Ok(out) = ask(sh(&format!("{d} images {} --format '{{{{.Tag}}}}'", shell_quote(repo)))) else { return };
    let listed: Vec<String> = out.lines().map(String::from).collect();
    let remove = tags_to_prune(&listed, current, &pinned, KEEP_IMAGES);
    if remove.is_empty() {
        return;
    }
    let refs: Vec<String> = remove.iter().map(|t| format!("{repo}:{t}")).collect();
    let script = format!("for t in {}; do {d} rmi \"$t\" >/dev/null 2>&1; done; true", quoted(&refs));
    let _ = call(sh(&script), None, None, false, None, Some(SHORT));
}

fn image(r: &RemoteSpec, s: &Served, p: &Paths, log: &File, stop: &Path) -> Result<String, Stop> {
    let tag = &s.tag;
    let Some((repo, suffix)) = split_tag(tag) else {
        let _ = writeln!(&mut &*log, "switchyard: bad image tag {tag}");
        return Err(Stop::Code(1));
    };
    let d = quoted(&s.docker);
    let inspect = call(sh(&format!("{d} image inspect {tag} >/dev/null 2>&1")), None, None, false, Some(stop), Some(SHORT));
    if inspect.stopped {
        return Err(Stop::Stopped);
    }
    if inspect.code == 0 {
        let _ = writeln!(&mut &*log, "{tag} is there");
        return Ok(tag.clone());
    }
    docker_up(&d)?;
    let _ = writeln!(&mut &*log, "building {tag}");
    let _ = (&mut &*log).flush();
    let build_script = format!(
        "{d} build -t {tag} -f {file} {src}",
        file = shell_quote(&format!("{}/{}", p.src, r.image.replace('\\', "/"))),
        src = shell_quote(&p.src),
    );
    let ran = call(sh(&build_script), None, Some(log), false, Some(stop), None);
    if ran.stopped {
        return Err(Stop::Stopped);
    }
    if ran.code != 0 {
        docker_up(&d)?;
        return Err(Stop::Code(ran.code));
    }
    if stop.exists() {
        return Err(Stop::Stopped);
    }
    prune_images(Path::new(&p.work), &s.docker, repo, suffix);
    Ok(tag.clone())
}

/// `nfs://host/path?opts` as Docker's local driver mounts it.
fn nfs(src: &str) -> Option<(String, String)> {
    let rest = src.strip_prefix("nfs://")?;
    let (rest, opts) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = rest.split_once('/')?;
    let mut o = format!("addr={host},ro");
    for opt in opts.split('&').filter(|o| !o.is_empty()) {
        o.push(',');
        o.push_str(opt);
    }
    Some((o, format!(":/{path}")))
}

/// The environment the container gets: the variables `[remote].env` names,
/// `YARD_*` but the local paths, and where each volume is.
fn container_env(r: &RemoteSpec, vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in vars {
        let ours = k.starts_with("YARD_") && !matches!(k.as_str(), "YARD_SCRATCH" | "YARD_LOG");
        if ours || r.env.contains(&k) {
            env.insert(k, v);
        }
    }
    env.entry("HOME".into()).or_insert_with(|| "/tmp".into());
    env.insert("YARD_PLACE".into(), r.place.clone());
    for (name, _) in &r.volumes {
        env.insert(format!("YARD_VOLUME_{}", name.to_uppercase()), format!("/volumes/{name}"));
    }
    // An env file holds one line per variable.
    env.into_iter().filter(|(_, v)| !v.contains(['\n', '\r'])).collect()
}

#[allow(clippy::too_many_arguments)]
fn start(spec: &RunSpec, r: &RemoteSpec, s: &Served, p: &Paths, tag: &str, argv: &[String], log: &File) -> Result<(), Stop> {
    let d = quoted(&s.docker);
    let mut pre = String::new();
    let mut args: Vec<String> = vec!["run", "-d", "--init", "--name", &p.container].into_iter().map(String::from).collect();
    for (k, v) in [("yard.run", spec.run.to_string()), ("yard.task", spec.task.clone()), ("yard.owner", r.owner.clone())] {
        args.extend(["--label".into(), format!("{k}={v}")]);
    }
    if let Some(uid) = s.uid {
        args.extend(["--user".into(), uid.to_string()]);
    }
    // Nothing in it gains privileges it did not start with (setuid).
    args.extend(["--security-opt".into(), "no-new-privileges".into()]);
    let mem = r.mem.max(6 << 20).to_string();
    args.extend(["--memory".into(), mem.clone(), "--memory-swap".into(), mem, "--cpu-shares".into(), "2".into()]);
    if r.gpu {
        args.extend(["--gpus".into(), "all".into()]);
    }
    let wd = if r.rel.is_empty() { "/src".to_string() } else { format!("/src/{}", r.rel) };
    args.extend(["-v".into(), format!("{}:/src", p.src), "-w".into(), wd]);
    // Caches: made for the containers' user before the run, mounted over the
    // tree, and touched so an old one can be told apart.
    let caches = p.caches(r);
    if !caches.is_empty() {
        let theirs: Vec<String> = caches.iter().map(|(there, _)| there.clone()).collect();
        let dirs: Vec<String> = caches.iter().flat_map(|(there, inside)| [there.clone(), format!("{}{}", p.src, &inside[4..])]).collect();
        pre.push_str(&format!("mkdir -p {} || exit $?; touch {}; ", quoted(&dirs), shell_quote(&p.cache)));
        if let Some(uid) = s.uid {
            pre.push_str(&format!("chown {uid} {} 2>/dev/null; ", quoted(&theirs)));
        }
    }
    for (there, inside) in &caches {
        args.extend(["-v".into(), format!("{there}:{inside}")]);
    }
    for (name, inside) in p.also(r) {
        args.extend(["-v".into(), format!("{}/also/{name}:{inside}:ro", p.run)]);
    }
    for (name, src) in &r.volumes {
        match nfs(src) {
            Some((opts, device)) => {
                let vol = format!("yard-{name}-{:08x}", fnv(src.as_bytes()) as u32);
                pre.push_str(&format!(
                    "{{ {d} volume inspect {vol} >/dev/null 2>&1 || {d} volume create --driver local --opt type=nfs --opt {o} --opt {dev} {vol} >/dev/null; }} || exit $?; ",
                    o = shell_quote(&format!("o={opts}")),
                    dev = shell_quote(&format!("device={device}")),
                ));
                args.extend(["--mount".into(), format!("type=volume,src={vol},dst=/volumes/{name},readonly")]);
            }
            None => args.extend(["-v".into(), format!("{src}:/volumes/{name}:ro")]),
        }
    }
    // The variables go in a file only this user reads, gone once the
    // container is made, so they are on no command line.
    let env_path = format!("{}/env", p.run);
    let env: String = container_env(r, std::env::vars()).into_iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    if let Err(e) = crate::spec::write_private(Path::new(&env_path), &env) {
        let _ = writeln!(&mut &*log, "switchyard: {env_path}: {e}");
        return Err(Stop::Code(1));
    }
    args.extend(["--env-file".into(), env_path.clone(), tag.to_string()]);
    args.extend(argv.iter().cloned());
    let script = format!(
        "{pre}{d} inspect --type container {c} >/dev/null 2>&1 || {d} {args} >/dev/null; rc=$?; rm -f {e}; exit $rc",
        e = shell_quote(&env_path),
        c = p.container,
        args = quoted(&args),
    );
    let ran = call(sh(&script), None, Some(log), false, None, Some(SHORT));
    match ran.code {
        0 => Ok(()),
        c => Err(Stop::Code(c)),
    }
}

/// How much of a line Docker keeps as one entry of its log.
const DOCKER_ENTRY: usize = 16 * 1024;

/// Takes the timestamps out of the middle of a long line: Docker keeps one in
/// pieces of `DOCKER_ENTRY` and stamps each, with no newline between them.
fn unsplit(line: &mut Vec<u8>) {
    if line.len() <= DOCKER_ENTRY {
        return;
    }
    let Some(mut at) = stamp_len(line) else { return };
    while let Some((next, n)) = next_stamp(line, at) {
        line.drain(next..next + n);
        at = next;
    }
}

/// How long the timestamp `b` starts with is, and the space after it.
fn stamp_len(b: &[u8]) -> Option<usize> {
    let end = b.iter().take(40).position(|c| *c == b' ')?;
    stamped(std::str::from_utf8(&b[..end]).ok()?).map(|_| end + 1)
}

/// Where the piece of a long line that starts at `at` ends, by the timestamp
/// of the next one, and how long that is. A piece is `DOCKER_ENTRY` bytes as
/// the command wrote them, but Docker keeps each that is not UTF-8 (such as
/// half a character, where it cut one in two) as a U+FFFD of three bytes. One
/// the command wrote itself looks the same, so each may count or not.
fn next_stamp(line: &[u8], at: usize) -> Option<(usize, usize)> {
    const MARK: &[u8] = "\u{fffd}".as_bytes();
    let mut to = at + DOCKER_ENTRY;
    let mut marks = line.get(at..to)?.windows(MARK.len()).filter(|w| *w == MARK).count();
    let mut longer = 0;
    loop {
        if let Some(n) = line.get(to..).and_then(stamp_len) {
            return Some((to, n));
        }
        longer += 1;
        to += 2;
        let piece = line.get(at..to)?;
        marks += usize::from(piece.ends_with(MARK)) + usize::from(piece[..piece.len() - 1].ends_with(MARK));
        if longer > marks {
            return None;
        }
    }
}

/// A docker log line's timestamp and the rest.
fn stamped(line: &str) -> Option<(chrono::DateTime<chrono::FixedOffset>, &str, &str)> {
    let (ts, rest) = line.split_once(' ').unwrap_or((line, ""));
    let t = chrono::DateTime::parse_from_rfc3339(ts).ok()?;
    Some((t, ts, rest))
}

/// Streams the container's log into the run's log until it ends, through
/// `docker logs` ending early; then its exit code and whether it was killed
/// for memory. Err when Docker could not say for `LOST_AFTER`.
fn follow(s: &Served, p: &Paths, log: &mut File, stop: &Path, state: &mut State, save: &dyn Fn(&State)) -> Result<(i32, bool), String> {
    let d = quoted(&s.docker);
    let mut last;
    let mut lost: Option<Instant> = None;
    let mut stopping = false;
    loop {
        // Re-derive `last` on each reconnect because the fast path only updates `state.since`.
        last = state.since.as_deref().and_then(|s| stamped(s)).map(|x| x.0);
        let since = state.since.as_deref().map(|s| format!("--since {} ", shell_quote(s))).unwrap_or_default();
        // One merged stream on the place, so stdout and stderr stay in write order.
        let script = format!("{d} logs -f --timestamps {since}{} 2>&1", p.container);
        let mut c = sh(&script);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut resumed = state.since.is_some();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let mut child = c.spawn().map_err(|e| format!("could not start ssh: {e}"))?;
        let pumps: Vec<_> =
            [child.stdout.take().map(|o| Box::new(o) as Box<dyn Read + Send>), child.stderr.take().map(|e| Box::new(e) as _)]
                .into_iter()
                .flatten()
                .map(|r| {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        let mut reader = BufReader::with_capacity(64 * 1024, r);
                        let mut buf = Vec::with_capacity(1024);
                        loop {
                            buf.clear();
                            match reader.read_until(b'\n', &mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    unsplit(&mut buf);
                                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']).to_string();
                                    if tx.send(line).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    })
                })
                .collect();
        drop(tx);
        let mut bw = std::io::BufWriter::with_capacity(16 * 1024, &mut *log);
        let mut saved = Instant::now();
        let mut check_at = Instant::now();
        let mut said: Option<String> = None;
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => {
                    if !resumed && last.is_some() {
                        // Fast path once past resumed overlap: split off RFC3339 prefix without re-parsing old lines.
                        match line.split_once(' ') {
                            Some((ts, rest))
                                if ts.len() >= 20 && ts.as_bytes().get(4) == Some(&b'-') && ts.as_bytes().get(10) == Some(&b'T') =>
                            {
                                writeln!(bw, "{rest}").map_err(|e| e.to_string())?;
                                state.since = Some(ts.to_string());
                                lost = None;
                            }
                            _ => match stamped(&line) {
                                Some((t, ts, rest)) => {
                                    writeln!(bw, "{rest}").map_err(|e| e.to_string())?;
                                    last = Some(t);
                                    state.since = Some(ts.to_string());
                                    lost = None;
                                }
                                None => {
                                    if said.is_none() && !line.trim().is_empty() {
                                        said = Some(line.trim().to_string());
                                    }
                                    writeln!(bw, "{line}").map_err(|e| e.to_string())?;
                                }
                            },
                        }
                    } else {
                        match stamped(&line) {
                            Some((t, ts, rest)) => {
                                if resumed && last.is_some_and(|l| t <= l) {
                                    continue;
                                }
                                resumed = false;
                                writeln!(bw, "{rest}").map_err(|e| e.to_string())?;
                                last = Some(t);
                                state.since = Some(ts.to_string());
                                lost = None;
                            }
                            // Said by ssh or docker, not the container.
                            None => {
                                if said.is_none() && !line.trim().is_empty() {
                                    said = Some(line.trim().to_string());
                                }
                                writeln!(bw, "{line}").map_err(|e| e.to_string())?;
                            }
                        }
                    }
                    if check_at.elapsed() < Duration::from_millis(200) {
                        continue;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
            check_at = Instant::now();
            let _ = bw.flush();
            if saved.elapsed() > Duration::from_secs(5) {
                save(state);
                saved = Instant::now();
            }
            if !stopping && stop.exists() {
                stopping = true;
                writeln!(bw, "switchyard: stopping {}", p.container).map_err(|e| e.to_string())?;
                let _ = bw.flush();
                drop(bw);
                let script = format!("{d} stop -t 10 {} >/dev/null", p.container);
                let _ = call(sh(&script), None, Some(log), false, None, Some(SHORT));
                bw = std::io::BufWriter::with_capacity(16 * 1024, &mut *log);
            }
        }
        let _ = bw.flush();
        drop(bw);
        for t in pumps {
            let _ = t.join();
        }
        let _ = child.wait();
        save(state);
        // Over, or only `docker logs`? Ask.
        let script = format!(
            "{d} inspect --type container -f '{{{{.State.Status}}}} {{{{.State.ExitCode}}}} {{{{.State.OOMKilled}}}}' {}",
            p.container
        );
        let ran = call(sh(&script), None, None, true, None, Some(SHORT));
        let text = ran.stdout();
        let mut words = text.lines().next().unwrap_or_default().split_whitespace();
        let status = words.next().unwrap_or_default().to_string();
        let code = words.next().and_then(|c| c.parse::<i32>().ok());
        let oom = words.next() == Some("true");
        if ran.code == 0 && !status.is_empty() {
            if matches!(status.as_str(), "running" | "restarting" | "created" | "paused") {
                // `docker logs` ended early: follow on from the last line.
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            return Ok((code.unwrap_or(1), oom));
        }
        let why = ran.why();
        if why.contains("No such container") || said.as_deref().is_some_and(|s| s.contains("No such container")) {
            writeln!(log, "switchyard: {} is gone", p.container).map_err(|e| e.to_string())?;
            return Ok((1, false));
        }
        let since = *lost.get_or_insert_with(Instant::now);
        if since.elapsed() > LOST_AFTER {
            return Err(why);
        }
        writeln!(log, "switchyard: Docker could not say ({why}), trying again").map_err(|e| e.to_string())?;
        std::thread::sleep(Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A container that stops while `docker stats` reads it made the poll
    /// fail with "EOF", and two in a row marked hoarfrost down (2026-12-26).
    #[cfg(unix)]
    #[test]
    fn poll_survives_stats_failing_on_a_stopping_container() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("yard-poll-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("docker");
        let calls = dir.join("stats-calls");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n  'ps -q') echo abc ;;\n  'ps -a') echo 'abc yard-17 running' ;;\n  stats*) echo x >> '{c}'; [ \"$(wc -l < '{c}')\" -gt \"$FAILS\" ] && echo 'yard-17 150.00% 1GiB / 4GiB' && exit 0; echo EOF >&2; exit 1 ;;\nesac\n",
                c = calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = |fails: u32| ServeConfig {
            work: "/w".into(),
            docker: vec!["env".into(), format!("FAILS={fails}"), fake.display().to_string()],
            uid: None,
            cores: None,
            mem: None,
            max_jobs: 3,
            gpu: None,
            volumes: Default::default(),
        };
        // Fails once: asked again, load read.
        let _ = std::fs::remove_file(&calls);
        let load = poll(&cfg(1), "me").expect("one failed stats is not a failed poll");
        assert_eq!(load.runs.get(&17).map(|r| r.0), Some(1.5));
        assert_eq!(load.containers, vec![("yard-17".to_string(), "running".to_string())]);
        // Fails twice: no load numbers this poll, still up.
        let _ = std::fs::remove_file(&calls);
        let load = poll(&cfg(2), "me").expect("stats failing twice is still not a failed poll");
        assert!(load.runs.is_empty());
        assert_eq!(load.containers.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broker_errors_read_plainly() {
        let s = r#"{"error":"no_grant","names":["YARD_SSH_KEY"],"ask_human":"broker grant YARD_SSH_KEY --for 1h"}"#;
        assert_eq!(plain(s), "no_grant: YARD_SSH_KEY");
        assert_eq!(plain(r#"{"error":"denied","names":["A","B"],"message":"turned down"}"#), "denied: A, B: turned down");
        assert_eq!(plain(r#"{"error":"no_vault"}"#), "no_vault");
        assert_eq!(plain("ssh: connect to host frost port 22: No route to host"), "ssh: connect to host frost port 22: No route to host");
        assert_eq!(plain(r#"{"ok":false}"#), r#"{"ok":false}"#);
        let r = Ran { code: 77, said: Some(s.into()), ..Default::default() };
        assert_eq!(r.why(), "no_grant: YARD_SSH_KEY");
    }

    #[test]
    fn stats_and_containers_read() {
        let s = parse_stats("yard-17 150.30% 1.5GiB / 4GiB\nother 1% 1MiB / 2MiB\nyard-x 2% 1B / 1B\n");
        assert_eq!(s.len(), 1);
        let (cpu, mem) = s[&17];
        assert!((cpu - 1.503).abs() < 0.001 && mem == 3 << 29, "{cpu} {mem}");
        assert_eq!(parse_containers("yard-17 running\nyard-18 exited\nweb up\n").len(), 2);
        assert_eq!(run_of("yard-17"), Some(17));
    }

    #[test]
    fn nfs_volumes_and_the_container_env() {
        assert_eq!(nfs("nfs://10.0.0.3/mnt/roms?nfsvers=4.1"), Some(("addr=10.0.0.3,ro,nfsvers=4.1".into(), ":/mnt/roms".into())));
        assert_eq!(nfs("/mnt/roms"), None);
        let r = RemoteSpec {
            place: "frost".into(),
            env: vec!["WANTED".into()],
            volumes: vec![("roms".into(), "/r".into())],
            ..Default::default()
        };
        let vars = [("WANTED", "1"), ("SECRET", "x"), ("YARD_RUN", "7"), ("YARD_LOG", "/home/me/l"), ("MULTI", "a\nb")];
        let env = container_env(&r, vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["HOME", "WANTED", "YARD_PLACE", "YARD_RUN", "YARD_VOLUME_ROMS"]);
    }

    #[test]
    fn a_peer_command_runs_with_the_task_environment() {
        // Other tests share this process: keep their PATH, with one more entry.
        let path = format!("/wrappers:{}", std::env::var("PATH").unwrap_or_default());
        set_env(BTreeMap::from([("PATH".to_string(), path.clone())]));
        let c = ssh(&["broker".into(), "exec".into()], "yard@host", "true");
        let got = c.get_envs().find(|(k, _)| *k == "PATH").and_then(|(_, v)| v);
        assert_eq!(got, Some(std::ffi::OsStr::new(&path)));
    }

    #[test]
    fn caches_and_also_folders_have_their_places_in_a_stage() {
        let r = RemoteSpec {
            caches: vec!["target".into(), "./game/.godot/".into()],
            cache_key: "my-game-1234".into(),
            also: vec!["../db/database".into(), "data".into()],
            ..Default::default()
        };
        let s = Served { work: "/w/".into(), stage: "s1".into(), ..Default::default() };
        let p = Paths::new(&r, &s, 7);
        assert_eq!((p.src.as_str(), p.container.as_str()), ("/w/runs/s1/src", "yard-7"));
        assert_eq!(
            p.caches(&r),
            [
                ("/w/cache/my-game-1234/target".into(), "/src/target".into()),
                ("/w/cache/my-game-1234/game__.godot".into(), "/src/game/.godot".into())
            ]
        );
        assert_eq!(p.also(&r), [("db__database".to_string(), "/db/database".to_string())]);
    }

    #[cfg(unix)]
    #[test]
    fn stopping_call_cancels_the_whole_process_group() {
        let dir = std::env::temp_dir().join(format!("yard-call-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("child.pid");
        let stop = dir.join("run.stop");
        let pidfile_t = pidfile.clone();
        let stop_t = stop.clone();
        let trigger = std::thread::spawn(move || {
            let start = Instant::now();
            let pid = loop {
                if let Ok(text) = std::fs::read_to_string(&pidfile_t) {
                    if let Ok(p) = text.trim().parse::<i32>() {
                        break p;
                    }
                }
                assert!(start.elapsed() < Duration::from_secs(5), "child pid never appeared");
                std::thread::sleep(Duration::from_millis(20));
            };
            std::fs::write(&stop_t, "").unwrap();
            pid
        });
        let start = Instant::now();
        let script = format!("sleep 30 & echo $! > {}; wait", shell_quote(&pidfile.to_string_lossy()));
        let ran = call(sh(&script), None, None, false, Some(&stop), None);
        let elapsed = start.elapsed();
        let pid = trigger.join().unwrap();
        let alive = unsafe { libc::kill(pid, 0) == 0 };
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ran.stopped, "{ran:?}");
        assert!(elapsed < Duration::from_secs(10), "stop took {elapsed:?}");
        assert!(!alive, "child process {pid} survived stop");
    }

    #[test]
    fn a_line_docker_kept_in_pieces_is_whole_again() {
        let ts = "2026-12-30T13:21:22.327164407Z ";
        let digits: String = (0..40_009).map(|i| char::from(b'0' + (i % 10) as u8)).collect();
        // Cut in the middle of a character, one that Docker marks from the
        // start, and one with marks of its own.
        let accents = format!("a{}", "\u{e9}".repeat(20_000));
        let latin = [&b"caf\xe9 "[..], digits.as_bytes()].concat();
        let marks = format!("{}{accents}", "\u{fffd}".repeat(7));
        for text in [digits.as_bytes(), accents.as_bytes(), &latin, marks.as_bytes()] {
            // Each byte that is not UTF-8 is a mark in its log.
            let kept: Vec<String> = text
                .chunks(DOCKER_ENTRY)
                .map(|p| p.utf8_chunks().map(|c| format!("{}{}", c.valid(), "\u{fffd}".repeat(c.invalid().len()))).collect())
                .collect();
            let mut line: Vec<u8> = kept.iter().flat_map(|p| format!("{ts}{p}").into_bytes()).collect();
            unsplit(&mut line);
            assert!(line == format!("{ts}{}", kept.concat()).into_bytes());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_byte_that_is_not_utf8_does_not_end_the_build() {
        let log = std::env::temp_dir().join(format!("yard-latin1-{}", std::process::id()));
        let f = File::create(&log).unwrap();
        let script = r#"printf 'caf\351\n' >&2; i=0; while [ $i -lt 20000 ]; do echo "step $i" >&2; i=$((i+1)); done"#;
        let ran = call(sh(script), None, Some(&f), false, None, None);
        let text = std::fs::read(&log).unwrap();
        let _ = std::fs::remove_file(&log);
        assert_eq!(ran.code, 0);
        assert!(text.ends_with(b"step 19999\n"));
    }

    #[test]
    fn prune_keeps_current_and_pinned_tags() {
        let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let pin = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<std::collections::HashSet<_>>();

        // Current sorts 4th, sibling-pinned sorts 5th, excess is 6th: only 6th is pruned.
        let listed = s(&["new1", "new2", "new3", "cached-cur", "sibling", "old"]);
        assert_eq!(tags_to_prune(&listed, "cached-cur", &pin(&["sibling"]), 3), s(&["old"]));

        // Current sorts last, no pins: keeps newest three plus current.
        let listed = s(&["new1", "new2", "new3", "new4", "cached-cur"]);
        assert_eq!(tags_to_prune(&listed, "cached-cur", &pin(&[]), 3), s(&["new4"]));

        // More than keep pinned tags: all pinned and current stay, unpinned removed.
        let listed = s(&["p1", "p2", "p3", "unpinned", "cur"]);
        assert_eq!(tags_to_prune(&listed, "cur", &pin(&["p1", "p2", "p3"]), 3), s(&["unpinned"]));

        // `<none>` and duplicates are ignored.
        let listed = s(&["<none>", "a", "a", "b", "c", "old", "d"]);
        assert_eq!(tags_to_prune(&listed, "d", &pin(&[]), 3), s(&["old"]));

        // At or under keep: nothing pruned.
        let listed = s(&["a", "b", "c"]);
        assert!(tags_to_prune(&listed, "c", &pin(&[]), 3).is_empty());

        // split_tag validation.
        assert_eq!(split_tag("yard/app:abc123"), Some(("yard/app", "abc123")));
        assert!(split_tag("other/app:abc").is_none());
        assert!(split_tag("yard/app").is_none());
        assert!(split_tag("yard/:abc").is_none());
        assert!(split_tag("yard/app:<none>").is_none());
        assert!(split_tag("yard/app:a:b").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn image_never_prunes_just_built_or_pinned_tag() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("yard-image-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let run_dir = dir.join("runs/stage-a");
        let sibling_dir = dir.join("runs/stage-b");
        std::fs::create_dir_all(run_dir.join("src")).unwrap();
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let fake = dir.join("docker");
        let removed = dir.join("removed.log");
        let present = dir.join("present");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  image)\n    grep -qx \"$3\" '{p}' 2>/dev/null ;;\n  info)\n    [ ! -e '{p}.down' ] || {{ echo 'Cannot connect to the Docker daemon' >&2; exit 1; }} ;;\n  build)\n    echo \"$3\" >> '{p}'\n    echo built ;;\n  images)\n    printf 'new1\\nnew2\\nnew3\\nnew4\\nnew5\\nnew6\\ncached-cur\\nsibling\\nold\\n' ;;\n  rmi)\n    echo \"$2\" >> '{r}' ;;\n  *)\n    exit 1 ;;\nesac\n",
                p = present.display(),
                r = removed.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let r = RemoteSpec { image: "Dockerfile".into(), ..Default::default() };
        let s = Served {
            work: dir.to_string_lossy().into(),
            stage: "stage-a".into(),
            tag: "yard/pd:cached-cur".into(),
            docker: vec![fake.to_string_lossy().into()],
            ..Default::default()
        };
        let p = Paths::new(&r, &s, 1);
        let log = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(dir.join("run.log")).unwrap();
        let stop = dir.join("run.stop");

        let cur_pin = ImagePin::acquire(&dir, &run_dir, "yard/pd", "yard/pd:cached-cur");
        let sib_pin = ImagePin::acquire(&dir, &sibling_dir, "yard/pd", "yard/pd:sibling");

        // Docker that does not answer is a place that is down, not a job whose
        // image failed.
        let dead = dir.join("present.down");
        std::fs::write(&dead, "").unwrap();
        assert!(matches!(image(&r, &s, &p, &log, &stop), Err(Stop::Down(why)) if why.contains("Cannot connect")));
        std::fs::remove_file(&dead).unwrap();

        let tag = image(&r, &s, &p, &log, &stop).ok().unwrap();
        assert_eq!(tag, "yard/pd:cached-cur");
        let rmi = std::fs::read_to_string(&removed).unwrap_or_default();
        assert_eq!(rmi.lines().collect::<Vec<_>>(), vec!["yard/pd:old"]);

        // Once the sibling drops its pin, a subsequent prune removes its tag.
        drop(sib_pin);
        let _ = std::fs::remove_file(&removed);
        prune_images(&dir, &s.docker, "yard/pd", "cached-cur");
        let rmi = std::fs::read_to_string(&removed).unwrap_or_default();
        assert_eq!(rmi.lines().collect::<Vec<_>>(), vec!["yard/pd:sibling", "yard/pd:old"]);

        drop(cur_pin);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
