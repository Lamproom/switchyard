//! Runs inside a task's systemd unit: `yard __build <spec>` executes the
//! steps, `yard __launch <spec>` the long-running command.

use crate::spec::RunSpec;
use anyhow::{Context, Result};
use regex::RegexSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Instant;
use yard_core::manifest::RetryOn;
use yard_core::model::duration;
use yard_core::protocol::{request, Request};

/// Reads the spec and takes on the phase's environment, which the steps
/// inherit.
fn load(path: &str, phase: &str) -> Result<RunSpec> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let spec: RunSpec = serde_json::from_str(&text)?;
    #[cfg(windows)]
    crate::supervise::job::enter(&crate::spec::unit_name(&spec.task, spec.run, spec.tries, phase));
    // A run that began under a daemon from before these files has a spec that
    // does not mention one; its launch under this daemon comes with it.
    let env_file = crate::spec::env_file(spec.run, phase);
    if spec.env_file || Path::new(path).with_file_name(env_file.file_name().unwrap_or_default()).exists() {
        match crate::spec::take_env(Path::new(path), spec.run, phase) {
            Ok(env) => env.iter().filter(|(k, v)| crate::spec::env_ok(k, v)).for_each(|(k, v)| std::env::set_var(k, v)),
            Err(e) => {
                let mut log = open_log(&spec)?;
                writeln!(log, "switchyard: could not read the run's environment: {e}")?;
                finish(&spec, path, phase, 126, false, None);
                return Err(e).context("reading the run's environment");
            }
        }
    }
    Ok(spec)
}

pub(crate) fn open_log(spec: &RunSpec) -> Result<File> {
    if let Some(d) = spec.log.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    Ok(OpenOptions::new().create(true).append(true).open(&spec.log)?)
}

#[cfg(unix)]
pub(crate) fn code_of(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    match status.code() {
        Some(c) => c,
        None => 128 + status.signal().unwrap_or(0),
    }
}

#[cfg(not(unix))]
pub(crate) fn code_of(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// True when this unit's cgroup has seen an out-of-memory kill.
#[cfg(target_os = "linux")]
fn oom_killed() -> bool {
    let Ok(cg) = std::fs::read_to_string("/proc/self/cgroup") else { return false };
    let Some(path) = cg.lines().find_map(|l| l.strip_prefix("0::")) else { return false };
    crate::sys::cgroup_oom(Path::new(&format!("/sys/fs/cgroup{}", path.trim())))
}

/// Elsewhere the supervisor knows (it enforced the cap itself).
#[cfg(not(target_os = "linux"))]
fn oom_killed() -> bool {
    false
}

/// Hands the result over: in the exit file and to the daemon. `down` is a
/// place that could not be reached, and whether the run may go elsewhere
/// (nothing of it ran).
/// The end line's note when the kernel took a process: the command itself
/// (it died by a signal) or only something it ran.
pub(crate) fn out_of_memory(code: i32, oom: bool) -> &'static str {
    match (oom, code >= 128) {
        (false, _) => "",
        (true, true) => " · out of memory",
        (true, false) => " · a process in it ran out of memory",
    }
}

pub(crate) fn finish(spec: &RunSpec, path: &str, phase: &str, code: i32, oom: bool, down: Option<(&str, bool)>) -> i32 {
    // Beside the spec, wherever that is: the environment may not be known.
    let exit = Path::new(path).with_file_name(format!("{}.{phase}.exit", spec.run));
    let mut text = format!("{code} {}\n", oom as u8);
    if let Some((why, again)) = down {
        text.push_str(&format!("{} {}\n", if again { "down" } else { "lost" }, why.replace('\n', " ")));
    }
    let written = std::fs::write(exit, text).is_ok();
    let (down, again) = (down.map(|(w, _)| w.to_string()), down.is_some_and(|d| d.1));
    let told = request(&Request::Finished { run: spec.run, phase: phase.into(), code, oom, down, again }).is_ok();
    // The result is handed over, so the unit itself ended well: systemd drops
    // it at once, and keeps only one whose runner was killed.
    if written || told {
        0
    } else {
        code
    }
}

/// Out of memory, the kernel takes a step before the runner: one kill may not
/// free enough at once, and the next would be whatever is left in the unit.
#[cfg(target_os = "linux")]
fn killed_first(c: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let own = std::fs::read_to_string("/proc/self/oom_score_adj").ok().and_then(|t| t.trim().parse::<i32>().ok()).unwrap_or(0);
    let score = (own + 300).min(1000).to_string();
    unsafe {
        c.pre_exec(move || {
            // Only calls that are safe between fork and exec. Raising one's own
            // score is always allowed; if not, nothing is lost.
            let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if fd >= 0 {
                libc::write(fd, score.as_ptr() as *const _, score.len());
                libc::close(fd);
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn killed_first(_c: &mut std::process::Command) {}

/// Runs a program with its arguments as they are. On Windows PATHEXT applies,
/// so `npm` finds npm.cmd as it would at a prompt.
fn run_program(argv: &[String], out: File, err: File) -> std::io::Result<ExitStatus> {
    let Some((prog, args)) = argv.split_first() else {
        return Err(std::io::Error::other("nothing to run"));
    };
    let start = |program: &std::ffi::OsStr, args: &[String], out: File, err: File| {
        let mut c = std::process::Command::new(program);
        killed_first(&mut c);
        c.args(args).stdin(Stdio::null()).stdout(out).stderr(err).status()
    };
    #[cfg(windows)]
    {
        let found = crate::supervise::which(prog).map(|p| p.into_os_string()).unwrap_or_else(|| prog.into());
        start(&found, args, out, err)
    }
    #[cfg(unix)]
    {
        let out_dup = out.try_clone()?;
        let err_dup = err.try_clone()?;
        match start(prog.as_ref(), args, out_dup, err_dup) {
            // A script with no #! line: a shell would read it itself.
            Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
                let script = crate::supervise::which(prog).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| prog.clone());
                let args: Vec<String> = std::iter::once(script).chain(args.iter().cloned()).collect();
                start("sh".as_ref(), &args, out, err)
            }
            r => r,
        }
    }
}

/// The name of a step's container: one per try, so a try whose container is
/// still being removed does not block the next. Only Unix runs containers.
#[cfg(unix)]
fn container_name(owner: &str, task: &str, run: u64, step: usize, attempt: u32) -> String {
    format!("yard-{owner}-{}-{run}-{step}-{attempt}", yard_core::manifest::unit_safe(task))
}

/// Runs one step in a container of the task's image: the task's directory
/// mounted where it is and the working directory, this user's ids, the
/// variables the spec names. The container is removed when it ends; one left
/// by a runner that was killed is removed by the daemon (it has the run's
/// label). Docker passes on the stop signal, so a stopped run stops its
/// container too.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn in_container(
    spec: &RunSpec,
    c: &crate::spec::ContainerSpec,
    step: usize,
    attempt: u32,
    argv: Option<&[String]>,
    cmd: &str,
    out: File,
    err: File,
) -> std::io::Result<ExitStatus> {
    let dir = std::env::current_dir()?.to_string_lossy().to_string();
    let mut d = std::process::Command::new("docker");
    d.args(["run", "--rm", "--init", "--name", &container_name(&c.owner, &spec.task, spec.run, step, attempt)]);
    for (k, v) in [("owner", c.owner.clone()), ("run", spec.run.to_string()), ("task", spec.task.clone())] {
        d.args(["--label", &format!("yard.{k}={v}")]);
    }
    d.args(["-v", &format!("{dir}:{dir}"), "-w", &dir]);
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    if uid != 0 {
        // No passwd entry for this uid in the image: a home it can write.
        d.args(["--user", &format!("{uid}:{gid}"), "-e", "HOME=/tmp"]);
    }
    if let Some(m) = c.mem {
        d.args(["--memory", &m.to_string()]);
    }
    for name in &c.env {
        // Docker reads the value from its own environment: none goes on the
        // command line, where others could read it.
        if std::env::var_os(name).is_some() {
            d.args(["-e", name]);
        }
    }
    d.arg(&c.image);
    match argv {
        Some(a) => d.args(a),
        None => d.args(["sh", "-c", cmd]),
    };
    d.stdin(Stdio::null()).stdout(out).stderr(err).status()
}

/// Docker's containers are Linux ones, and a Windows path is no Linux path.
#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
fn in_container(
    _spec: &RunSpec,
    _c: &crate::spec::ContainerSpec,
    _step: usize,
    _attempt: u32,
    _argv: Option<&[String]>,
    _cmd: &str,
    _out: File,
    _err: File,
) -> std::io::Result<ExitStatus> {
    Err(std::io::Error::other("a task with image runs on Linux or macOS"))
}

fn send_progress(conn: &mut Option<(yard_core::transport::Stream, BufReader<yard_core::transport::Stream>)>, req: &Request) {
    let Ok(line) = serde_json::to_string(req) else { return };
    for _ in 0..2 {
        if conn.is_none() {
            let Ok(w) = yard_core::protocol::connect() else { return };
            let _ = w.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let _ = w.set_write_timeout(Some(std::time::Duration::from_secs(10)));
            let Ok(r) = w.try_clone() else { return };
            *conn = Some((w, BufReader::new(r)));
        }
        if let Some((w, r)) = conn.as_mut() {
            let ok = w.write_all(line.as_bytes()).and_then(|()| w.write_all(b"\n")).and_then(|()| w.flush()).is_ok();
            let mut reply = String::new();
            if ok && r.read_line(&mut reply).is_ok_and(|n| n > 0) {
                return;
            }
            *conn = None;
        }
    }
}

pub fn build(path: &str) -> Result<i32> {
    let spec = load(path, "build")?;
    if let Some(r) = spec.remote.clone() {
        return crate::remote::run(&spec, &r, path);
    }
    let mut log = open_log(&spec)?;
    let mut daemon_conn = None;
    let started = Instant::now();
    let total = spec.steps.len();
    for (i, step) in spec.steps.iter().enumerate() {
        let n = i + 1;
        let attempts = match &spec.retry {
            Some(r) if r.step.is_none() || r.step == Some(n) => r.attempts.max(1),
            _ => 1,
        };
        let mut code = 0;
        for attempt in 1..=attempts {
            let suffix = if attempt > 1 { format!(" (try {attempt} of {attempts})") } else { String::new() };
            writeln!(log, "===== step {n}/{total}: {}{suffix} =====", step.name)?;
            log.flush()?;
            send_progress(&mut daemon_conn, &Request::Progress { run: spec.run, index: n, total, name: step.name.clone(), attempt });
            let out = log.try_clone()?;
            let err = log.try_clone()?;
            let status = match (&spec.container, &step.argv) {
                (Some(c), argv) => in_container(&spec, c, n, attempt, argv.as_deref(), &step.cmd, out, err),
                (None, Some(argv)) => run_program(argv, out, err),
                (None, None) => {
                    let mut c = spec.shell_command(&step.cmd);
                    killed_first(&mut c);
                    c.stdin(Stdio::null()).stdout(out).stderr(err).status()
                }
            };
            code = match status {
                Ok(s) => code_of(s),
                Err(e) => {
                    let what = match (&spec.container, &step.argv) {
                        (Some(_), _) => "docker",
                        (None, Some(a)) => a.first().map(String::as_str).unwrap_or("the shell"),
                        (None, None) => "the shell",
                    };
                    writeln!(log, "switchyard: could not start {what}: {e}")?;
                    // As a shell has it: not found, or found and not runnable.
                    if e.kind() == std::io::ErrorKind::NotFound {
                        127
                    } else {
                        126
                    }
                }
            };
            if code == 0 {
                break;
            }
            let retryable = match &spec.retry {
                Some(r) => r.on == RetryOn::Failure || code >= 128,
                None => false,
            };
            if attempt < attempts && retryable {
                writeln!(log, "===== step {n}/{total} crashed (exit {code}), trying again =====")?;
                continue;
            }
            break;
        }
        if code != 0 {
            let oom = oom_killed();
            let why = out_of_memory(code, oom);
            writeln!(log, "===== exit {code} · step {n} of {total} · stopped{why} =====")?;
            log.flush()?;
            return Ok(finish(&spec, path, "build", code, oom, None));
        }
    }
    writeln!(log, "===== build ok · {} =====", duration(started.elapsed().as_secs_f64()))?;
    log.flush()?;
    Ok(finish(&spec, path, "build", 0, false, None))
}

struct WatchRule {
    re: regex::Regex,
    title: String,
    urgency: String,
    throttle: u64,
    last: Option<Instant>,
}

pub fn launch(path: &str) -> Result<i32> {
    let spec = load(path, "launch")?;
    let mut log = open_log(&spec)?;
    let cmd = spec.run_cmd.clone().unwrap_or_default();
    writeln!(log, "===== run: {cmd} =====")?;
    log.flush()?;
    let mut patterns: Vec<String> = Vec::new();
    let mut rules: Vec<WatchRule> = Vec::new();
    for w in &spec.watch {
        match regex::Regex::new(&w.pattern) {
            Ok(re) => {
                patterns.push(w.pattern.clone());
                rules.push(WatchRule { re, title: w.title.clone(), urgency: w.urgency.clone(), throttle: w.throttle, last: None });
            }
            Err(e) => {
                let _ = writeln!(log, "switchyard: bad watch pattern {:?}: {e}", w.pattern);
            }
        }
    }
    let rule_set = if patterns.is_empty() {
        None
    } else {
        match RegexSet::new(&patterns) {
            Ok(rs) => Some(rs),
            Err(e) => {
                let _ = writeln!(log, "switchyard: watch regex set fell back to individual rules: {e}");
                None
            }
        }
    };
    // Always pipe stdout/stderr so background children hold EOF like before.
    let mut child = spec
        .shell_command(&cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting the shell")?;
    // Merge stdout and stderr line by line, the way a terminal shows them.
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let pump = |r: Box<dyn std::io::Read + Send>, tx: std::sync::mpsc::Sender<Vec<u8>>| {
        std::thread::spawn(move || {
            let mut reader = BufReader::new(r);
            loop {
                let mut buf = Vec::new();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(buf).is_err() {
                            break;
                        }
                    }
                }
            }
        })
    };
    let out = pump(Box::new(child.stdout.take().expect("piped stdout")), tx.clone());
    let err = pump(Box::new(child.stderr.take().expect("piped stderr")), tx);
    let code = {
        let mut bw = BufWriter::with_capacity(16 * 1024, &mut log);
        let check_watch = |buf: &[u8], rules: &mut [WatchRule], rule_set: Option<&RegexSet>| {
            // Skip ANSI stripping and regex matching when every rule is still throttled.
            if rules.iter().all(|r| r.last.is_some_and(|t| t.elapsed().as_secs() < r.throttle)) {
                return;
            }
            let raw = String::from_utf8_lossy(buf);
            let line = yard_core::errors::strip_ansi_cow(raw.trim_end());
            if let Some(rs) = rule_set {
                for idx in rs.matches(&line) {
                    let r = &mut rules[idx];
                    if r.last.is_some_and(|t| t.elapsed().as_secs() < r.throttle) {
                        continue;
                    }
                    r.last = Some(Instant::now());
                    crate::sys::notify(&format!("{} {}", spec.label, r.title), &line, &r.urgency);
                }
            } else {
                for r in rules.iter_mut() {
                    if r.last.is_some_and(|t| t.elapsed().as_secs() < r.throttle) || !r.re.is_match(&line) {
                        continue;
                    }
                    r.last = Some(Instant::now());
                    crate::sys::notify(&format!("{} {}", spec.label, r.title), &line, &r.urgency);
                }
            }
        };
        while let Ok(first) = rx.recv() {
            bw.write_all(&first)?;
            if !first.ends_with(b"\n") {
                bw.write_all(b"\n")?;
            }
            if !rules.is_empty() {
                check_watch(&first, &mut rules, rule_set.as_ref());
            }
            // Drain already-queued lines before flushing to reduce write/flush syscalls.
            let mut drained = 0usize;
            while drained < 256 {
                let Ok(buf) = rx.try_recv() else { break };
                bw.write_all(&buf)?;
                if !buf.ends_with(b"\n") {
                    bw.write_all(b"\n")?;
                }
                if !rules.is_empty() {
                    check_watch(&buf, &mut rules, rule_set.as_ref());
                }
                drained += 1;
            }
            bw.flush()?;
        }
        drop(bw);
        let _ = out.join();
        let _ = err.join();
        match child.wait() {
            Ok(s) => code_of(s),
            Err(_) => 1,
        }
    };
    writeln!(log, "===== run ended · exit {code} =====")?;
    log.flush()?;
    let oom = code != 0 && oom_killed();
    Ok(finish(&spec, path, "launch", code, oom, None))
}
