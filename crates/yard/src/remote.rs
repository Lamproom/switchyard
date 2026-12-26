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
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use yard_core::config::ServeConfig;
use yard_core::manifest::shell_quote;
use yard_core::protocol::{request, Request};

/// How long a short command may take.
const SHORT: Duration = Duration::from_secs(60);
/// How long a runner keeps asking after a container Docker cannot tell it
/// about.
const LOST_AFTER: Duration = Duration::from_secs(600);

/// What the daemon's commands to a peer run with (its links' `ssh`): a
/// task's environment, `path_prepend` and `env_passthrough` included, so a
/// wrapper named there is found as a step would find it. The daemon's own
/// PATH is its service manager's. The runner already runs with it, so there
/// it is never set.
static PLACE_ENV: std::sync::RwLock<Option<BTreeMap<String, String>>> = std::sync::RwLock::new(None);

/// Sets the environment those commands run with in this process.
pub fn set_env(env: BTreeMap<String, String>) {
    if let Ok(mut e) = PLACE_ENV.write() {
        *e = Some(env);
    }
}

fn place_env(c: &mut Command) {
    if let Some(env) = PLACE_ENV.read().ok().and_then(|e| e.clone()) {
        c.envs(env);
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
            for line in BufReader::new(e).lines() {
                let Ok(line) = line else { break };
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
        std::thread::sleep(Duration::from_millis(100));
    };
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
fn end_group(child: &mut std::process::Child, hard: bool) {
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

/// Whether anything is left in the command's process group.
fn group_alive(child: &std::process::Child) -> bool {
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
    let ps = format!("{d} ps -q --filter label=yard.owner={o}");
    let stats = format!("{d} stats --no-stream --format '{{{{.Name}}}} {{{{.CPUPerc}}}} {{{{.MemUsage}}}}'");
    let script = format!(
        "ids=$({ps}) || exit 1; if [ -n \"$ids\" ]; then {stats} $ids 2>/dev/null || {{ ids=$({ps}) || exit 1; [ -z \"$ids\" ] || {stats} $ids 2>/dev/null || true; }}; fi; echo ---; {}",
        list_containers(&d, owner)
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
}

/// The paths of one run.
struct Paths {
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

    if !state.container {
        let _ = std::fs::write(Path::new(&p.run).join("run"), spec.run.to_string());
        writeln!(log, "===== image =====")?;
        log.flush()?;
        progress(2, "image");
        let tag = match image(r, &sv, &p, &log, &stop) {
            Ok(t) => t,
            Err(Stop::Code(c)) => return end(&mut log, c, false, 2),
            Err(Stop::Stopped) => return end(&mut log, 143, false, 2),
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
                state.container = true;
                save(&state);
            }
            Err(Stop::Code(c)) => return end(&mut log, c, false, 3),
            Err(Stop::Stopped) => return end(&mut log, 143, false, 3),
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

fn image(r: &RemoteSpec, s: &Served, p: &Paths, log: &File, stop: &Path) -> Result<String, Stop> {
    let tag = &s.tag;
    if !tag.starts_with("yard/") || !tag.chars().all(|c| c.is_ascii_alphanumeric() || "/:._-".contains(c)) {
        let _ = writeln!(&mut &*log, "switchyard: bad image tag {tag}");
        return Err(Stop::Code(1));
    }
    let d = quoted(&s.docker);
    let repo = tag.split(':').next().unwrap_or_default();
    let script = format!(
        "if {d} image inspect {tag} >/dev/null 2>&1; then echo '{tag} is there'; \
         else echo 'building {tag}'; {d} build -t {tag} -f {file} {src} || exit $?; \
         {d} images {repo} --format '{{{{.Tag}}}}' | tail -n +4 | while read -r t; do {d} rmi \"{repo}:$t\" >/dev/null 2>&1; done; fi; true",
        file = shell_quote(&format!("{}/{}", p.src, r.image.replace('\\', "/"))),
        src = shell_quote(&p.src),
    );
    let ran = call(sh(&script), None, Some(log), false, Some(stop), None);
    match ran.code {
        _ if ran.stopped => Err(Stop::Stopped),
        0 => Ok(tag.clone()),
        c => Err(Stop::Code(c)),
    }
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
    let mut last: Option<chrono::DateTime<chrono::FixedOffset>> = state.since.as_deref().and_then(|s| stamped(s)).map(|x| x.0);
    let mut lost: Option<Instant> = None;
    let mut stopping = false;
    loop {
        let since = state.since.as_deref().map(|s| format!("--since {} ", shell_quote(s))).unwrap_or_default();
        // One stream on the place, so its stdout and stderr stay in the order
        // they were written.
        let script = format!("{d} logs -f --timestamps {since}{} 2>&1", p.container);
        let mut c = sh(&script);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let resumed = state.since.is_some();
        let (tx, rx) = std::sync::mpsc::channel::<(bool, String)>();
        let mut child = c.spawn().map_err(|e| format!("could not start ssh: {e}"))?;
        let pumps: Vec<_> =
            [child.stdout.take().map(|o| Box::new(o) as Box<dyn Read + Send>), child.stderr.take().map(|e| Box::new(e) as _)]
                .into_iter()
                .flatten()
                .map(|r| {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(r);
                        loop {
                            let mut buf = vec![];
                            match reader.read_until(b'\n', &mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']).to_string();
                                    if tx.send((true, line)).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    })
                })
                .collect();
        drop(tx);
        let mut saved = Instant::now();
        let mut said: Option<String> = None;
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok((_, line)) => match stamped(&line) {
                    Some((t, ts, rest)) => {
                        if resumed && last.is_some_and(|l| t <= l) {
                            continue;
                        }
                        writeln!(log, "{rest}").map_err(|e| e.to_string())?;
                        last = Some(t);
                        state.since = Some(ts.to_string());
                        lost = None;
                    }
                    // Said by ssh or docker, not the container.
                    None => {
                        if said.is_none() && !line.trim().is_empty() {
                            said = Some(line.trim().to_string());
                        }
                        writeln!(log, "{line}").map_err(|e| e.to_string())?;
                    }
                },
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
            let _ = log.flush();
            if saved.elapsed() > Duration::from_secs(5) {
                save(state);
                saved = Instant::now();
            }
            if !stopping && stop.exists() {
                stopping = true;
                writeln!(log, "switchyard: stopping {}", p.container).map_err(|e| e.to_string())?;
                let script = format!("{d} stop -t 10 {} >/dev/null", p.container);
                let _ = call(sh(&script), None, Some(log), false, None, Some(SHORT));
            }
        }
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
                "#!/bin/sh\ncase \"$1 $2\" in\n  'ps -q') echo abc ;;\n  'ps -a') echo 'yard-17 running' ;;\n  stats*) echo x >> '{c}'; [ \"$(wc -l < '{c}')\" -gt \"$FAILS\" ] && echo 'yard-17 150.00% 1GiB / 4GiB' && exit 0; echo EOF >&2; exit 1 ;;\nesac\n",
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
}
