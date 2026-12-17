//! Places: execs that run in Docker on another machine, reached over SSH.
//!
//! The daemon asks a place whether it is there and what it has ([`probe`])
//! and how busy its jobs are ([`poll`]). The runner, inside the run's own unit
//! as for any build here, does the run itself ([`run`]): the tree goes over
//! with rsync (or tar), the image is built there when its tag is missing, the
//! container runs detached, its log streams back into the run's log, and its
//! outputs come back. A daemon that restarts meanwhile finds the runner going
//! as it finds any unit; a runner started again for the same run finds the
//! container by name and follows it from where its log left off.
//!
//! Every command on a place is one `ssh` call with a short POSIX shell line,
//! so a place needs only a shell, Docker, and rsync or tar.

use crate::spec::{RemoteSpec, RunSpec};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use yard_core::config::PlaceConfig;
use yard_core::manifest::shell_quote;
use yard_core::protocol::{request, Request};

/// How long a short command on a place may take.
const SHORT: Duration = Duration::from_secs(60);
/// How long a runner keeps trying to reach a place that went away while its
/// container runs there.
const LOST_AFTER: Duration = Duration::from_secs(600);

/// What a place's commands run with when the daemon starts them (probes,
/// polls, removals): a task's environment, `path_prepend` and
/// `env_passthrough` included, so a wrapper named in a place's `ssh` is found
/// as a step would find it. The daemon's own PATH is its service manager's.
/// The runner already runs with it, so there it is never set.
static PLACE_ENV: std::sync::RwLock<Option<BTreeMap<String, String>>> = std::sync::RwLock::new(None);

/// Sets the environment place commands run with in this process.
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

/// `script` run by the place's shell, through its `ssh` command.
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

/// A stderr line as a place's reason. A place's `ssh` command run through
/// broker fails with one JSON line (`{"error":"no_grant","names":
/// ["YARD_SSH_KEY"],"ask_human":...}`); that reads "no_grant: YARD_SSH_KEY"
/// on the board. Any other line is kept as it is.
fn plain(line: &str) -> String {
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
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        if !stopped && stop.is_some_and(|p| p.exists()) {
            stopped = true;
            let _ = child.kill();
        }
        if !timed_out && limit.is_some_and(|l| start.elapsed() > l) {
            timed_out = true;
            let _ = child.kill();
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let code = status.map(crate::runner::code_of).unwrap_or(1);
    Ran {
        code,
        out: out.and_then(|t| t.join().ok()).unwrap_or_default(),
        said: err.and_then(|t| t.join().ok()).flatten(),
        stopped,
        timed_out,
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

/// What a place said when it was reached.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Probe {
    pub cpus: f32,
    pub mem: u64,
    /// Its user, which containers run as.
    pub uid: Option<u32>,
    pub rsync: bool,
    pub containers: Vec<(String, String)>,
}

/// How busy a place's jobs are: cores and memory per run, from `docker stats`,
/// and every container this daemon has there, with its state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Load {
    pub runs: BTreeMap<u64, (f32, u64)>,
    pub containers: Vec<(String, String)>,
}

/// The containers a daemon started on a place: `yard-<run>` and its state.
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

/// Reaches a place: whether its `ssh` and Docker answer, and what it has.
pub fn probe(p: &PlaceConfig, owner: &str) -> Result<Probe, String> {
    let d = quoted(&p.docker);
    let script = format!(
        "{d} info --format '{{{{.NCPU}}}} {{{{.MemTotal}}}}' && id -u && {{ command -v rsync || echo none; }} && echo --- && {}",
        list_containers(&d, owner)
    );
    let out = ask(ssh(&p.ssh, &p.host, &script))?;
    let (head, rest) = out.split_once("---").unwrap_or((&out, ""));
    let mut lines = head.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut info = lines.next().unwrap_or_default().split_whitespace();
    let cpus = info.next().and_then(|n| n.parse::<f32>().ok()).ok_or_else(|| format!("docker info said: {}", out.trim()))?;
    let mem = info.next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    let uid = lines.next().and_then(|u| u.parse().ok());
    let rsync = lines.next().is_some_and(|r| r != "none");
    Ok(Probe { cpus, mem, uid, rsync, containers: parse_containers(rest) })
}

/// How busy this daemon's jobs on a place are.
pub fn poll(p: &PlaceConfig, owner: &str) -> Result<Load, String> {
    let d = quoted(&p.docker);
    let o = shell_quote(owner);
    let script = format!(
        "ids=$({d} ps -q --filter label=yard.owner={o}) || exit 1; if [ -n \"$ids\" ]; then {d} stats --no-stream --format '{{{{.Name}}}} {{{{.CPUPerc}}}} {{{{.MemUsage}}}}' $ids || exit 1; fi; echo ---; {}",
        list_containers(&d, owner)
    );
    let out = ask(ssh(&p.ssh, &p.host, &script))?;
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
pub fn remove(p: &PlaceConfig, names: &[String]) {
    let script = format!("{} rm -f {} >/dev/null 2>&1; true", quoted(&p.docker), quoted(names));
    let _ = call(ssh(&p.ssh, &p.host, &script), None, None, false, None, Some(SHORT));
}

/// Marks the containers of one daemon (this machine, this state folder), so
/// another daemon using the same place never takes them for its own.
pub fn owner() -> String {
    let host = sysinfo::System::host_name().unwrap_or_else(|_| "host".into());
    let host: String = host.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>().to_lowercase();
    format!("{host}-{:08x}", fnv(yard_core::paths::state_dir().to_string_lossy().as_bytes()) as u32)
}

fn fnv(bytes: &[u8]) -> u64 {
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
    /// The place could not be reached: nothing ran, the run may go elsewhere.
    Down(String),
    /// It failed with this code.
    Code(i32),
    /// Stopped from the board or the CLI.
    Stopped,
}

/// The paths of one run on a place.
struct Paths {
    run: String,
    src: String,
    container: String,
    /// The tree of the last run from the same directory, for rsync to link to.
    last: String,
    /// The repository's kept folders (`[remote].caches`), one under it each.
    cache: String,
}

impl Paths {
    fn new(r: &RemoteSpec, run: u64) -> Paths {
        let w = r.work.trim_end_matches('/');
        let key = format!("{:016x}", fnv(r.root.to_string_lossy().as_bytes()));
        Paths {
            run: format!("{w}/runs/{run}"),
            src: format!("{w}/runs/{run}/src"),
            container: format!("yard-{run}"),
            last: format!("{w}/last/{key}"),
            cache: format!("{w}/cache/{}", r.cache_key),
        }
    }

    /// Each cache: its folder on the place, and where it is mounted in the
    /// container.
    fn caches(&self, r: &RemoteSpec) -> Vec<(String, String)> {
        r.caches
            .iter()
            .map(|c| {
                let c = c.replace('\\', "/").trim_matches('/').trim_start_matches("./").to_string();
                (format!("{}/{}", self.cache, slug(&c.replace('/', "__"))), format!("/src/{c}"))
            })
            .collect()
    }
}

/// A folder of `[remote].also`: where it is here, its name under a run's
/// `also` folder on the place, and where it is mounted in the container.
struct Also {
    path: String,
    here: PathBuf,
    name: String,
    inside: String,
}

impl Paths {
    fn also(&self, r: &RemoteSpec) -> Vec<Also> {
        r.also
            .iter()
            .filter_map(|a| {
                let inside = yard_core::manifest::also_inside(a)?;
                // A worktree kept elsewhere (under the repo, in /tmp) has no
                // siblings: the folder is then where it is from the main checkout.
                let here = also_here(&r.root, a);
                Some(Also { path: a.clone(), here, name: slug(inside.trim_start_matches('/').replace('/', "__").as_str()), inside })
            })
            .collect()
    }
}

/// Where a folder of `[remote].also` is on this machine: beside the repo, or
/// for a worktree kept away from its siblings, beside its main checkout.
fn also_here(root: &Path, also: &str) -> PathBuf {
    let here = root.join(also);
    if here.exists() {
        return here;
    }
    main_root(root).map(|m| m.join(also)).filter(|m| m.exists()).unwrap_or(here)
}

/// `path` with `.` and `..` worked out by name, as the container sees it.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Top folders a job may name by absolute path on a place too: the image has
/// its own.
const SYSTEM_DIRS: &[&str] = &["usr", "bin", "sbin", "lib", "lib32", "lib64", "libexec", "etc", "dev", "proc", "sys"];

/// Why a job's command would not work on a place, if it names a path that
/// does not go there: an absolute path into a folder of this machine (a
/// binary or data copied to /tmp, or the repo itself by its path here, which
/// is `/src` there), or a relative one that climbs out of the repo anywhere
/// but into an `also` folder. A program or argument is read whole, and the
/// value of `--flag=path`; a script (`sh -c '...'`) is read for absolute
/// paths only. A path whose top folder this machine lacks (`/^re/` in awk)
/// is no path; on Windows a drive or UNC path (`C:\...`) is always this
/// machine's. A path inside one of `mapped`, the local folders of the
/// volumes the job asks for, passes: the job finds that data on the place's
/// volume, and a tool may map such a path onto it (`YARD_VOLUME_<NAME>`).
pub fn stranded(argv: &[String], dir: &Path, root: &Path, also: &[String], mapped: &[PathBuf]) -> Option<String> {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| lexical(p));
    let (dir, root) = (real(dir), real(root));
    let mapped: Vec<PathBuf> = mapped.iter().flat_map(|m| [lexical(m), real(m)]).collect();
    let alsos: Vec<PathBuf> = also.iter().flat_map(|a| [lexical(&root.join(a)), real(&also_here(&root, a))]).collect();
    let check = |c: &str, script: bool| -> Option<String> {
        // On Windows `/usr` has no drive and is not absolute, and `C:\...`
        // does not start with `/`: both are this machine's paths.
        let unix = c.strip_prefix('/');
        if unix.is_some() || Path::new(c).is_absolute() {
            if let Some(rest) = unix {
                let top = rest.split('/').next().unwrap_or_default();
                if top.is_empty() || SYSTEM_DIRS.contains(&top) || !Path::new("/").join(top).is_dir() {
                    return None;
                }
            }
            // Its canonical form too, when it exists: on Windows the repo is
            // canonical (`\\?\C:\...`, long names) and the path may not be.
            let p = lexical(Path::new(c));
            let ps = [real(&p), p];
            if ps.iter().any(|p| mapped.iter().any(|m| p.starts_with(m))) {
                return None;
            }
            if let Some(inside) = ps.iter().find_map(|p| p.strip_prefix(&root).ok()) {
                let rel = inside.to_string_lossy().replace('\\', "/");
                return Some(format!(
                    "{c} names the repo by its path on this machine, where a place has it at /src: give it relative to the repo{}",
                    if rel.is_empty() { String::new() } else { format!(" ({rel})") }
                ));
            }
            return Some(format!("{c} is on this machine only"));
        }
        if script || !(c == ".." || c.starts_with("../") || (cfg!(windows) && c.starts_with("..\\"))) {
            return None;
        }
        let p = lexical(&dir.join(c));
        if p.starts_with(&root) || alsos.iter().any(|a| p.starts_with(a)) {
            return None;
        }
        Some(format!("{c} leads out of the repo, to {}, which is on this machine only", p.display()))
    };
    for a in argv {
        if a.contains(char::is_whitespace) {
            let split = |ch: char| ch.is_whitespace() || ";|&()<>'\"`=,".contains(ch);
            if let Some(why) = a.split(split).find_map(|t| check(t, true)) {
                return Some(why);
            }
            continue;
        }
        let value = a.strip_prefix('-').and_then(|f| f.split_once('=')).map(|(_, v)| v);
        if let Some(why) = check(a, false).or_else(|| value.and_then(|v| check(v, false))) {
            return Some(why);
        }
    }
    None
}

/// The files of a folder of `[remote].also`, relative to it: as git sees its
/// repository (tracked, and untracked but not ignored) when it is in one,
/// else every file in it.
fn also_files(dir: &Path) -> Result<Vec<String>, String> {
    let dir = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let top = Command::new("git").arg("-C").arg(&dir).args(["rev-parse", "--show-toplevel"]).stderr(Stdio::null()).output();
    if let Some(top) = top.ok().filter(|o| o.status.success()) {
        let top = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
        let top = std::fs::canonicalize(&top).unwrap_or(top);
        if let Ok(prefix) = dir.strip_prefix(&top) {
            let prefix = prefix.to_string_lossy().replace('\\', "/");
            let files = tree_files(&top)?;
            if prefix.is_empty() {
                return Ok(files);
            }
            let lead = format!("{prefix}/");
            return Ok(files.into_iter().filter_map(|f| f.strip_prefix(&lead).map(String::from)).collect());
        }
    }
    let mut out = vec![];
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for e in std::fs::read_dir(dir.join(&rel)).map_err(|e| format!("{}: {e}", dir.join(&rel).display()))?.flatten() {
            let r = rel.join(e.file_name());
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(r),
                Ok(_) => out.push(r.to_string_lossy().replace('\\', "/")),
                Err(_) => {}
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Letters, digits and `._-`, the rest as `-`.
fn slug(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect()
}

/// The name of a repository's folder of caches on a place: its main
/// checkout's folder name and a hash of its git folder, so a clone and its
/// worktrees share one and two clones of the same name don't.
pub fn cache_key(root: &Path) -> String {
    let common = git_common(root);
    let name = if common.file_name().is_some_and(|n| n == ".git") { common.parent() } else { Some(common.as_path()) }
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().trim_end_matches(".git").to_lowercase())
        .unwrap_or_default();
    let name = slug(&name);
    let name = name.trim_matches(['.', '-']);
    format!("{}-{:08x}", if name.is_empty() { "repo" } else { name }, fnv(common.to_string_lossy().as_bytes()) as u32)
}

/// The main checkout of the repository `root` is in, a worktree's included:
/// the folder that holds its shared `.git`. None for a bare one.
pub fn main_root(root: &Path) -> Option<PathBuf> {
    let common = git_common(root);
    if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

/// The git folder a repository's checkouts share, canonical.
fn git_common(root: &Path) -> PathBuf {
    let dotgit = root.join(".git");
    let common = if dotgit.is_dir() {
        dotgit
    } else {
        // A worktree: `.git` names its folder in the main one, whose
        // `commondir` leads back to the shared git folder.
        let gitdir = std::fs::read_to_string(&dotgit)
            .ok()
            .and_then(|t| t.lines().find_map(|l| l.strip_prefix("gitdir:").map(|g| root.join(g.trim()))));
        match gitdir {
            Some(g) => match std::fs::read_to_string(g.join("commondir")) {
                Ok(c) => g.join(c.trim()),
                Err(_) => g,
            },
            None => dotgit,
        }
    };
    std::fs::canonicalize(&common).unwrap_or(common)
}

/// Runs the exec on its place: sync, image, container, output.
pub fn run(spec: &RunSpec, r: &RemoteSpec, path: &str) -> Result<i32> {
    let mut log = crate::runner::open_log(spec)?;
    let stop = Path::new(path).with_file_name(format!("{}.stop", spec.run));
    let state_file = spec.scratch.join("remote.json");
    let mut state: State = std::fs::read_to_string(&state_file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let step = spec.steps.first().cloned();
    let name = step.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| "command".into());
    let argv = step.and_then(|s| s.argv).unwrap_or_default();
    let total = if r.outputs.is_empty() { 3 } else { 4 };
    let p = Paths::new(r, spec.run);
    let started = Instant::now();
    let progress = |index: usize, name: &str| {
        let _ = request(&Request::Progress { run: spec.run, index, total, name: name.into(), attempt: 1 });
    };
    let save = |state: &State| {
        let _ = std::fs::write(&state_file, serde_json::to_string(state).unwrap_or_default());
    };
    let end = |log: &mut File, code: i32, oom: bool, step: usize| -> Result<i32> {
        if code == 0 {
            writeln!(log, "===== build ok · {} =====", yard_core::model::duration(started.elapsed().as_secs_f64()))?;
        } else {
            let why = crate::runner::out_of_memory(code, oom);
            writeln!(log, "===== exit {code} · step {step} of {total} · stopped{why} =====")?;
        }
        log.flush()?;
        Ok(crate::runner::finish(spec, path, "build", code, oom, None))
    };
    let down = |log: &mut File, why: &str, again: bool| -> Result<i32> {
        writeln!(log, "switchyard: {} {}: {why}", r.place, if again { "down" } else { "lost" })?;
        log.flush()?;
        Ok(crate::runner::finish(spec, path, "build", if again { 0 } else { 1 }, false, Some((why, again))))
    };

    if !state.container {
        writeln!(log, "===== sync =====")?;
        log.flush()?;
        progress(1, "sync");
        match sync_up(r, &p, &log, &stop) {
            Ok(()) => {}
            Err(Stop::Down(why)) => return down(&mut log, &why, true),
            Err(Stop::Code(c)) => return end(&mut log, c, false, 1),
            Err(Stop::Stopped) => return end(&mut log, 143, false, 1),
        }
        writeln!(log, "===== image =====")?;
        log.flush()?;
        progress(2, "image");
        let tag = match image(r, &p, &log, &stop) {
            Ok(t) => t,
            Err(Stop::Down(why)) => return down(&mut log, &why, true),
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
        match start(spec, r, &p, &tag, &argv, &log) {
            Ok(()) => {
                state.container = true;
                save(&state);
            }
            Err(Stop::Down(why)) => return down(&mut log, &why, true),
            Err(Stop::Code(c)) => return end(&mut log, c, false, 3),
            Err(Stop::Stopped) => return end(&mut log, 143, false, 3),
        }
    } else {
        progress(3, &name);
        writeln!(log, "switchyard: following {} on {} again", p.container, r.place)?;
    }

    let followed = follow(r, &p, &mut log, &stop, &mut state, &|s: &State| save(s));
    let (mut code, killed, outs) = match followed {
        Ok(x) => x,
        Err(why) => return down(&mut log, &why, false),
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
    let mut last = 3;
    if !r.outputs.is_empty() {
        writeln!(log, "===== output =====")?;
        log.flush()?;
        progress(4, "output");
        last = 4;
        if let Err(why) = sync_back(r, &p, &outs, &log) {
            writeln!(log, "switchyard: could not bring the output back: {why}")?;
            if code == 0 {
                code = 1;
            }
        }
    }
    let script = format!("{} rm -f {} >/dev/null 2>&1; touch {} 2>/dev/null; true", quoted(&r.docker), p.container, shell_quote(&p.run));
    let _ = call(ssh(&r.ssh, &r.host, &script), None, None, false, None, Some(SHORT));
    let _ = std::fs::remove_file(&state_file);
    end(&mut log, code, oom, if code == 0 { last } else { 3 })
}

/// The files that make the tree: tracked ones and untracked ones git does
/// not ignore, as they are on disk now.
fn tree_files(root: &Path) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let mut files: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .map(|f| String::from_utf8_lossy(f).to_string())
        // Deleted but not staged, and submodules: nothing to send.
        .filter(|f| root.join(f).symlink_metadata().is_ok_and(|m| !m.is_dir()))
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// rsync's exit codes for a connection that failed rather than a transfer.
fn rsync_unreachable(code: i32) -> bool {
    matches!(code, 10 | 12 | 14 | 30 | 35 | 255)
}

/// The `-e` for rsync: the place's `ssh`, quoted the way rsync splits it.
fn rsync_shell(ssh: &[String]) -> String {
    ssh.iter()
        .map(|a| if a.is_empty() || a.contains([' ', '\'', '"']) { format!("'{}'", a.replace('\'', "")) } else { a.clone() })
        .collect::<Vec<_>>()
        .join(" ")
}

fn sync_up(r: &RemoteSpec, p: &Paths, log: &File, stop: &Path) -> Result<(), Stop> {
    let failed = |e: String| {
        let _ = writeln!(&mut &*log, "switchyard: {e}");
        Stop::Code(1)
    };
    let files = tree_files(&r.root).map_err(failed)?;
    let also = p.also(r);
    let mut also_files_of = vec![];
    for a in &also {
        also_files_of.push(also_files(&a.here).map_err(failed)?);
    }
    let d = quoted(&r.docker);
    let also_dirs: String = also.iter().map(|a| format!(" {}", shell_quote(&format!("{}/also/{}", p.run, a.name)))).collect();
    let also_links: String = also
        .iter()
        .map(|a| format!(" if [ -d {} ]; then echo 'also {}'; fi;", shell_quote(&format!("{}/also/{}", p.last, a.name)), a.name))
        .collect();
    // Runs a day old whose container is gone go, so the place does not fill up.
    let prep = format!(
        "mkdir -p {src} {w}/last{also_dirs} || exit 1; for d in {w}/runs/*/; do n=$(basename \"$d\"); [ \"$n\" = {run} ] && continue; \
         [ -n \"$(find \"$d\" -maxdepth 0 -mtime +0 2>/dev/null)\" ] || continue; \
         {d} inspect --type container \"yard-$n\" >/dev/null 2>&1 || rm -rf \"$d\" 2>/dev/null; done; \
         if [ -d {last}/src ]; then echo link; fi;{also_links} true",
        src = shell_quote(&p.src),
        w = shell_quote(r.work.trim_end_matches('/')),
        run = p.run.rsplit('/').next().unwrap_or_default(),
        last = shell_quote(&p.last),
    );
    let ran = call(ssh(&r.ssh, &r.host, &prep), None, Some(log), true, Some(stop), Some(SHORT));
    if ran.stopped {
        return Err(Stop::Stopped);
    }
    if ran.code != 0 || ran.timed_out {
        return Err(Stop::Down(ran.why()));
    }
    let said = ran.stdout();
    let linked = |line: &str| said.lines().any(|l| l.trim() == line);
    let link = linked("link").then(|| format!("{}/src", p.last));
    send(r, &r.root, &files, &p.src, link, "", log, stop)?;
    for (a, files) in also.iter().zip(&also_files_of) {
        let link = linked(&format!("also {}", a.name)).then(|| format!("{}/also/{}", p.last, a.name));
        let what = format!(" of {}", a.path);
        send(r, &a.here, files, &format!("{}/also/{}", p.run, a.name), link, &what, log, stop)?;
    }
    Ok(())
}

/// Sends `files`, relative to `from`, into the folder `to` on the place:
/// rsync hard-linking against `link` when there is one, or a tar.
#[allow(clippy::too_many_arguments)]
fn send(
    r: &RemoteSpec,
    from: &Path,
    files: &[String],
    to: &str,
    link: Option<String>,
    what: &str,
    log: &File,
    stop: &Path,
) -> Result<(), Stop> {
    let list: Vec<u8> = files.iter().flat_map(|f| f.bytes().chain(std::iter::once(0))).collect();
    let t = Instant::now();
    let ran = if r.rsync {
        let mut c = Command::new("rsync");
        c.args(["-a", "--delete", "--from0", "--files-from=-", "--stats"]);
        if let Some(l) = link {
            c.arg(format!("--link-dest={l}"));
        }
        c.arg("-e").arg(rsync_shell(&r.ssh));
        c.arg(format!("{}/", from.to_string_lossy()));
        c.arg(format!("{}:{}/", r.host, to));
        let ran = call(c, Some(list), Some(log), true, Some(stop), None);
        let stats = ran.stdout();
        let sent =
            stats.lines().find(|l| l.starts_with("Number of regular files transferred")).map(|l| l.rsplit(':').next().unwrap_or("").trim());
        if ran.code == 0 {
            let _ = writeln!(
                &mut &*log,
                "{} files{what}, {} sent to {} in {:.1}s",
                files.len(),
                sent.unwrap_or("?"),
                r.place,
                t.elapsed().as_secs_f64()
            );
        }
        if rsync_unreachable(ran.code) {
            return Err(Stop::Down(ran.why()));
        }
        ran
    } else {
        let ran = tar_up(r, from, to, &list, log, stop);
        if ran.code == 0 {
            let _ = writeln!(&mut &*log, "{} files{what} sent to {} as a tar in {:.1}s", files.len(), r.place, t.elapsed().as_secs_f64());
        } else if ran.code == 255 {
            return Err(Stop::Down(ran.why()));
        }
        ran
    };
    if ran.stopped {
        return Err(Stop::Stopped);
    }
    if ran.code != 0 {
        return Err(Stop::Code(ran.code));
    }
    Ok(())
}

fn tar_up(r: &RemoteSpec, from: &Path, to: &str, list: &[u8], log: &File, stop: &Path) -> Ran {
    let mut tar = Command::new("tar");
    tar.arg("-C").arg(from).args(["-cf", "-", "--null", "-T", "-"]);
    tar.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(log.try_clone().map(Stdio::from).unwrap_or(Stdio::null()));
    let mut child = match tar.spawn() {
        Ok(c) => c,
        Err(e) => return Ran { code: 127, said: Some(format!("could not start tar: {e}")), ..Default::default() },
    };
    if let Some(mut sin) = child.stdin.take() {
        let data = list.to_vec();
        std::thread::spawn(move || {
            let _ = sin.write_all(&data);
        });
    }
    let script = format!("mkdir -p {s} && tar -xf - -C {s}", s = shell_quote(to));
    let mut c = ssh(&r.ssh, &r.host, &script);
    if let Some(out) = child.stdout.take() {
        c.stdin(Stdio::from(out));
    }
    // `call` would replace stdin; this one is the tar's.
    let ran = call_with_stdin(c, Some(log), stop);
    let _ = child.wait();
    ran
}

/// As [`call`], keeping the stdin the command was given.
fn call_with_stdin(mut c: Command, log: Option<&File>, stop: &Path) -> Ran {
    c.stdout(log.and_then(|l| l.try_clone().ok()).map(Stdio::from).unwrap_or(Stdio::null()));
    c.stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return Ran { code: 127, said: Some(format!("could not start ssh: {e}")), ..Default::default() },
    };
    let err = child.stderr.take().map(|e| {
        let mut log = log.and_then(|l| l.try_clone().ok());
        std::thread::spawn(move || {
            let mut first = None;
            for line in BufReader::new(e).lines().map_while(Result::ok) {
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
    let mut stopped = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        if !stopped && stop.exists() {
            stopped = true;
            let _ = child.kill();
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    Ran {
        code: status.map(crate::runner::code_of).unwrap_or(1),
        said: err.and_then(|t| t.join().ok()).flatten(),
        stopped,
        ..Default::default()
    }
}

/// The image tag for this tree: its Dockerfile and the files it copies.
fn image_tag(r: &RemoteSpec, files: &[String]) -> String {
    let text = std::fs::read_to_string(r.root.join(&r.image)).unwrap_or_default();
    let mut h = fnv(text.as_bytes());
    let sources = copied(&text);
    for f in files {
        let wanted = sources.iter().any(|s| s.is_empty() || f == s || f.starts_with(&format!("{s}/")));
        if wanted {
            let body = std::fs::read(r.root.join(f)).unwrap_or_default();
            h = fnv(&[h.to_le_bytes().as_slice(), f.as_bytes(), &[0], &body].concat());
        }
    }
    let repo: String = r
        .repo
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' })
        .collect::<String>()
        .trim_matches(['.', '_', '-'])
        .to_string();
    format!("yard/{}:{h:016x}", if repo.is_empty() { "repo" } else { &repo })
}

/// What a Dockerfile's COPY and ADD lines take from the context, as paths
/// relative to it ("" for all of it). A wildcard counts from the folder it
/// is in.
fn copied(dockerfile: &str) -> Vec<String> {
    let mut out = vec![];
    let joined = dockerfile.replace("\\\r\n", " ").replace("\\\n", " ");
    for line in joined.lines() {
        let line = line.trim();
        let mut words = line.split_whitespace();
        let Some(inst) = words.next() else { continue };
        if !inst.eq_ignore_ascii_case("copy") && !inst.eq_ignore_ascii_case("add") {
            continue;
        }
        let rest: Vec<&str> = words.collect();
        if rest.iter().any(|w| w.starts_with("--from")) {
            continue;
        }
        let args: Vec<String> = if rest.first().is_some_and(|w| w.starts_with('[')) {
            serde_json::from_str(&rest.join(" ")).unwrap_or_default()
        } else {
            rest.iter().filter(|w| !w.starts_with("--")).map(|w| w.to_string()).collect()
        };
        for src in args.iter().take(args.len().saturating_sub(1)) {
            let src = src.trim_start_matches("./");
            let cut = src.find(['*', '?', '[']).map(|i| src[..i].rsplit_once('/').map(|(d, _)| d).unwrap_or("")).unwrap_or(src);
            out.push(cut.trim_end_matches('/').trim_start_matches('.').to_string());
        }
    }
    out
}

fn image(r: &RemoteSpec, p: &Paths, log: &File, stop: &Path) -> Result<String, Stop> {
    let files = tree_files(&r.root).unwrap_or_default();
    let tag = image_tag(r, &files);
    let d = quoted(&r.docker);
    let repo = tag.split(':').next().unwrap_or_default();
    let script = format!(
        "ln -sfn ../runs/{run} {last}; if {d} image inspect {tag} >/dev/null 2>&1; then echo '{tag} is there'; \
         else echo 'building {tag}'; {d} build -t {tag} -f {file} {src} || exit $?; \
         {d} images {repo} --format '{{{{.Tag}}}}' | tail -n +4 | while read -r t; do {d} rmi \"{repo}:$t\" >/dev/null 2>&1; done; fi; true",
        run = p.run.rsplit('/').next().unwrap_or_default(),
        last = shell_quote(&p.last),
        file = shell_quote(&format!("{}/{}", p.src, r.image.replace('\\', "/"))),
        src = shell_quote(&p.src),
    );
    let ran = call(ssh(&r.ssh, &r.host, &script), None, Some(log), false, Some(stop), None);
    match ran.code {
        _ if ran.stopped => Err(Stop::Stopped),
        0 => Ok(tag),
        255 => Err(Stop::Down(ran.why())),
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

fn start(spec: &RunSpec, r: &RemoteSpec, p: &Paths, tag: &str, argv: &[String], log: &File) -> Result<(), Stop> {
    let d = quoted(&r.docker);
    let mut pre = String::new();
    let mut args: Vec<String> = vec!["run", "-d", "--init", "--name", &p.container].into_iter().map(String::from).collect();
    for (k, v) in [("yard.run", spec.run.to_string()), ("yard.task", spec.task.clone()), ("yard.owner", r.owner.clone())] {
        args.extend(["--label".into(), format!("{k}={v}")]);
    }
    if let Some(uid) = r.uid {
        args.extend(["--user".into(), uid.to_string()]);
    }
    let mem = r.mem.max(6 << 20).to_string();
    args.extend(["--memory".into(), mem.clone(), "--memory-swap".into(), mem, "--cpu-shares".into(), "2".into()]);
    if r.gpu {
        args.extend(["--gpus".into(), "all".into()]);
    }
    let wd = if r.rel.is_empty() { "/src".to_string() } else { format!("/src/{}", r.rel) };
    args.extend(["-v".into(), format!("{}:/src", p.src), "-w".into(), wd]);
    // Caches: made by the place user (so the job may write them) before the
    // run, mounted over the tree, and touched so an old one can be told apart.
    let caches = p.caches(r);
    if !caches.is_empty() {
        let dirs: Vec<String> = caches.iter().flat_map(|(there, inside)| [there.clone(), format!("{}{}", p.src, &inside[4..])]).collect();
        pre.push_str(&format!("mkdir -p {} || exit $?; touch {}; ", quoted(&dirs), shell_quote(&p.cache)));
    }
    for (there, inside) in &caches {
        args.extend(["-v".into(), format!("{there}:{inside}")]);
    }
    for a in p.also(r) {
        args.extend(["-v".into(), format!("{}/also/{}:{}:ro", p.run, a.name, a.inside)]);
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
    let env_path = format!("{}/env", p.run);
    args.extend(["--env-file".into(), env_path.clone(), tag.to_string()]);
    args.extend(argv.iter().cloned());
    let env: String = container_env(r, std::env::vars()).into_iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    let script = format!(
        "umask 077 && cat > {e} || exit 1; {pre}{d} inspect --type container {c} >/dev/null 2>&1 || {d} {args} >/dev/null; rc=$?; rm -f {e}; exit $rc",
        e = shell_quote(&env_path),
        c = p.container,
        args = quoted(&args),
    );
    let ran = call(ssh(&r.ssh, &r.host, &script), Some(env.into_bytes()), Some(log), false, None, Some(SHORT));
    match ran.code {
        0 => Ok(()),
        255 => Err(Stop::Down(ran.why())),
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
/// dropped connections; then its exit code, whether it was killed for
/// memory, and which outputs it left. Err when the place stayed out of reach.
fn follow(
    r: &RemoteSpec,
    p: &Paths,
    log: &mut File,
    stop: &Path,
    state: &mut State,
    save: &dyn Fn(&State),
) -> Result<(i32, bool, Vec<String>), String> {
    let d = quoted(&r.docker);
    let mut last: Option<chrono::DateTime<chrono::FixedOffset>> = state.since.as_deref().and_then(|s| stamped(s)).map(|x| x.0);
    let mut lost: Option<Instant> = None;
    let mut stopping = false;
    loop {
        let since = state.since.as_deref().map(|s| format!("--since {} ", shell_quote(s))).unwrap_or_default();
        // One stream on the place, so its stdout and stderr stay in the order
        // they were written.
        let script = format!("{d} logs -f --timestamps {since}{} 2>&1", p.container);
        let mut c = ssh(&r.ssh, &r.host, &script);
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
                writeln!(log, "switchyard: stopping {} on {}", p.container, r.place).map_err(|e| e.to_string())?;
                let script = format!("{d} stop -t 10 {} >/dev/null", p.container);
                let _ = call(ssh(&r.ssh, &r.host, &script), None, Some(log), false, None, Some(SHORT));
            }
        }
        for t in pumps {
            let _ = t.join();
        }
        let _ = child.wait();
        save(state);
        // Over, or only the connection? Ask, and see what it left.
        let outs: String = r.outputs.iter().map(|o| shell_quote(o)).collect::<Vec<_>>().join(" ");
        let cd = shell_quote(&if r.rel.is_empty() { p.src.clone() } else { format!("{}/{}", p.src, r.rel) });
        let script = format!(
            "{d} inspect --type container -f '{{{{.State.Status}}}} {{{{.State.ExitCode}}}} {{{{.State.OOMKilled}}}}' {c} || exit $?; \
             cd {cd} 2>/dev/null && for o in {outs}; do if [ -e \"$o\" ]; then echo \"out $o\"; fi; done; exit 0",
            c = p.container,
        );
        let ran = call(ssh(&r.ssh, &r.host, &script), None, None, true, None, Some(SHORT));
        let text = ran.stdout();
        let mut words = text.lines().next().unwrap_or_default().split_whitespace();
        let status = words.next().unwrap_or_default().to_string();
        let code = words.next().and_then(|c| c.parse::<i32>().ok());
        let oom = words.next() == Some("true");
        if ran.code == 0 && !status.is_empty() {
            if matches!(status.as_str(), "running" | "restarting" | "created" | "paused") {
                // The connection dropped: follow on from the last line.
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            let outs = text.lines().filter_map(|l| l.strip_prefix("out ")).map(String::from).collect();
            return Ok((code.unwrap_or(1), oom, outs));
        }
        let why = ran.why();
        if why.contains("No such container") || said.as_deref().is_some_and(|s| s.contains("No such container")) {
            writeln!(log, "switchyard: {} is gone from {}", p.container, r.place).map_err(|e| e.to_string())?;
            return Ok((1, false, vec![]));
        }
        let since = *lost.get_or_insert_with(Instant::now);
        if since.elapsed() > LOST_AFTER {
            return Err(why);
        }
        writeln!(log, "switchyard: lost {} ({why}), trying again", r.place).map_err(|e| e.to_string())?;
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn sync_back(r: &RemoteSpec, p: &Paths, outs: &[String], log: &File) -> Result<(), String> {
    if outs.is_empty() {
        let _ = writeln!(&mut &*log, "nothing to bring back: {} not there", r.outputs.join(", "));
        return Ok(());
    }
    let here: PathBuf = if r.rel.is_empty() { r.root.clone() } else { r.root.join(&r.rel) };
    let there = if r.rel.is_empty() { p.src.clone() } else { format!("{}/{}", p.src, r.rel) };
    let ran = if r.rsync {
        let mut c = Command::new("rsync");
        c.args(["-a", "-r", "--from0", "--files-from=-"]);
        c.arg("-e").arg(rsync_shell(&r.ssh));
        c.arg(format!("{}:{there}/", r.host));
        c.arg(format!("{}/", here.to_string_lossy()));
        let list: Vec<u8> = outs.iter().flat_map(|f| f.bytes().chain(std::iter::once(0))).collect();
        call(c, Some(list), Some(log), false, None, None)
    } else {
        let script = format!("cd {} && tar -cf - -- {}", shell_quote(&there), quoted(outs));
        let mut c = ssh(&r.ssh, &r.host, &script);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("could not start ssh: {e}"))?;
        let mut tar = Command::new("tar");
        tar.arg("-xf").arg("-").arg("-C").arg(&here);
        if let Some(out) = child.stdout.take() {
            tar.stdin(Stdio::from(out));
        }
        let ran = call_with_stdin(tar, Some(log), Path::new(""));
        let status = child.wait().map(crate::runner::code_of).unwrap_or(1);
        if status != 0 {
            let mut said = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut said);
            }
            return Err(said.lines().next().map(plain).unwrap_or_else(|| format!("exit {status}")));
        }
        ran
    };
    if ran.code != 0 {
        return Err(ran.why());
    }
    let _ = writeln!(&mut &*log, "{} brought back into {}", outs.join(", "), yard_core::paths::tilde(&here));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn what_a_dockerfile_copies() {
        let f = "FROM alpine\nCOPY requirements.txt /app/\nCOPY --from=build /out /out\nADD [\"tools/a b\", \"/t\"]\nCOPY --chown=1 src/*.py \\\n  lib/ /app/\nRUN make\n";
        assert_eq!(copied(f), ["requirements.txt", "tools/a b", "src", "lib"]);
        assert_eq!(copied("FROM x\nCOPY . /src\n"), [""]);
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
    fn a_place_command_runs_with_the_task_environment() {
        // Other tests share this process: keep their PATH, with one more entry.
        let path = format!("/wrappers:{}", std::env::var("PATH").unwrap_or_default());
        set_env(BTreeMap::from([("PATH".to_string(), path.clone())]));
        let c = ssh(&["broker".into(), "exec".into()], "yard@host", "true");
        let got = c.get_envs().find(|(k, _)| *k == "PATH").and_then(|(_, v)| v);
        assert_eq!(got, Some(std::ffi::OsStr::new(&path)));
    }

    #[test]
    fn rsync_gets_the_ssh_command_as_it_splits_it() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(rsync_shell(&v(&["vault", "exec", "--reason", "a b", "--", "ssh"])), "vault exec --reason 'a b' -- ssh");
    }

    #[test]
    fn a_clone_and_its_worktrees_share_their_caches() {
        let d = std::env::temp_dir().join(format!("yard-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let main = d.join("My Game");
        std::fs::create_dir_all(main.join(".git/worktrees/wt")).unwrap();
        std::fs::write(main.join(".git/worktrees/wt/commondir"), "../..\n").unwrap();
        let wt = d.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", main.join(".git/worktrees/wt").display())).unwrap();
        let key = cache_key(&main);
        assert!(key.starts_with("my-game-"), "{key}");
        assert_eq!(cache_key(&wt), key);
        let other = d.join("other/My Game");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        assert_ne!(cache_key(&other), key);

        let r = RemoteSpec {
            work: "/w/".into(),
            caches: vec!["target".into(), "./game/.godot/".into()],
            cache_key: key.clone(),
            ..Default::default()
        };
        let p = Paths::new(&r, 7);
        assert_eq!(
            p.caches(&r),
            [(format!("/w/cache/{key}/target"), "/src/target".into()), (format!("/w/cache/{key}/game__.godot"), "/src/game/.godot".into())]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_sibling_folder_goes_where_its_path_leads_from_src() {
        let d = std::env::temp_dir().join(format!("yard-also-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // Outside git: every file in it.
        std::fs::create_dir_all(d.join("db/database/maps")).unwrap();
        std::fs::write(d.join("db/database/maps/a.json"), "{}").unwrap();
        std::fs::write(d.join("db/database/top.json"), "{}").unwrap();
        assert_eq!(also_files(&d.join("db/database")).unwrap(), ["maps/a.json", "top.json"]);
        // In a repository: what git would send, relative to the folder.
        // The pre-push hook runs this suite under wine, which has no git.
        if Command::new("git").arg("--version").output().is_err() {
            eprintln!("skipped the rest: no git to run");
            let _ = std::fs::remove_dir_all(&d);
            return;
        }
        let git = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(d.join("db")).args(args).output().unwrap().status.success());
        git(&["init", "-q"]);
        std::fs::write(d.join("db/.gitignore"), "*.tmp\n").unwrap();
        std::fs::write(d.join("db/database/skip.tmp"), "x").unwrap();
        std::fs::write(d.join("db/README"), "x").unwrap();
        assert_eq!(also_files(&d.join("db/database")).unwrap(), ["maps/a.json", "top.json"]);

        let r = RemoteSpec { root: d.join("game"), also: vec!["../db/database".into(), "data".into()], ..Default::default() };
        let p = Paths::new(&r, 3);
        let also = p.also(&r);
        assert_eq!(also.len(), 1);
        assert_eq!((also[0].name.as_str(), also[0].inside.as_str()), ("db__database", "/db/database"));
        assert_eq!(also[0].here, d.join("game/../db/database"));
        // A worktree away from its siblings finds them from the main checkout.
        std::fs::create_dir_all(d.join("game/.git/worktrees/w")).unwrap();
        std::fs::write(d.join("game/.git/worktrees/w/commondir"), "../..\n").unwrap();
        let wt = d.join("away/w");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", d.join("game/.git/worktrees/w").display())).unwrap();
        let r = RemoteSpec { root: wt, also: vec!["../db/database".into()], ..Default::default() };
        let also = Paths::new(&r, 4).also(&r);
        assert_eq!(std::fs::canonicalize(&also[0].here).unwrap(), std::fs::canonicalize(d.join("db/database")).unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_command_naming_paths_a_place_lacks_is_stranded() {
        let d = std::env::temp_dir().join(format!("yard-stranded-{}", std::process::id()));
        std::fs::create_dir_all(d.join("game/src")).unwrap();
        std::fs::create_dir_all(d.join("db/database")).unwrap();
        let root = d.join("game");
        let also = vec!["../db/database".to_string()];
        let v = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let st = |args: &[&str], dir: &Path| stranded(&v(args), dir, &root, &also, &[]);
        // What goes along: the tree, its also folders, the image's own folders.
        assert_eq!(st(&["cargo", "test", "--", "--test-threads", "4"], &root), None);
        assert_eq!(st(&["target/release/game", "--content", "../db/database", "--out", "out/x"], &root), None);
        assert_eq!(st(&["../game/run.sh", "--content=../../db/database/maps"], &root.join("src")), None);
        assert_eq!(st(&["/usr/bin/env", "sh", "-c", "make > /dev/null 2>&1; awk '/^x/' f"], &root), None);
        assert_eq!(st(&["sh", "-c", "../db/database/x; cd .. && ls"], &root), None);
        // What does not: a copy in /tmp, the repo by its path here, a sibling.
        let tmp = std::env::temp_dir().join("game-a54b9a39").display().to_string();
        assert!(st(&[&tmp, "bot"], &root).unwrap().starts_with(&format!("{tmp} is on this machine only")));
        let flag = format!("--content={tmp}");
        assert!(st(&["game", &flag], &root).unwrap().contains("on this machine only"));
        let script = format!("game bot --out sweep-out/a > {tmp}/log");
        assert!(st(&["sh", "-c", &script], &root).unwrap().contains("on this machine only"));
        let inside = root.join("src").display().to_string();
        let real = std::fs::canonicalize(&root).unwrap().join("src").display().to_string();
        let why = st(&[&real], &root).or_else(|| st(&[&inside], &root)).unwrap();
        assert!(why.contains("at /src: give it relative to the repo (src)"), "{why}");
        assert!(st(&["game", "--content", "../other/db"], &root).unwrap().contains("leads out of the repo"));
        // A volume's folder here passes: the job maps it onto the volume.
        let rig = d.join("rime/enemies/rig/a.blend").display().to_string();
        assert!(st(&["blender", "--", &rig], &root).is_some());
        assert_eq!(stranded(&v(&["blender", "--", &rig]), &root, &root, &also, &[d.join("rime/enemies")]), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_tag_changes_with_what_the_image_copies_only() {
        let d = std::env::temp_dir().join(format!("yard-tag-{}", std::process::id()));
        std::fs::create_dir_all(d.join("docker")).unwrap();
        std::fs::write(d.join("docker/Dockerfile"), "FROM alpine\nCOPY req.txt /r\n").unwrap();
        std::fs::write(d.join("req.txt"), "a").unwrap();
        std::fs::write(d.join("main.c"), "x").unwrap();
        let r = RemoteSpec { root: d.clone(), image: "docker/Dockerfile".into(), repo: "My Repo".into(), ..Default::default() };
        let files = vec!["main.c".to_string(), "req.txt".to_string()];
        let t1 = image_tag(&r, &files);
        assert!(t1.starts_with("yard/my-repo:"), "{t1}");
        std::fs::write(d.join("main.c"), "y").unwrap();
        assert_eq!(image_tag(&r, &files), t1);
        std::fs::write(d.join("req.txt"), "b").unwrap();
        assert_ne!(image_tag(&r, &files), t1);
        let _ = std::fs::remove_dir_all(&d);
    }
}
