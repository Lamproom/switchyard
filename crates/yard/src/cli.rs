//! The command-line side of `yard`.

use crate::sys;
use anyhow::{anyhow, bail, Result};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use yard_core::config::Config;
use yard_core::manifest::Confirm;
use yard_core::model::{ago, clock, duration, Phase, Snapshot, TargetView, TaskView};
use yard_core::paths;
use yard_core::press::RunArgs;
use yard_core::protocol::{request, AckPhase, BarLine, Reply, Request, RunEvent, RunView, SubKind};

pub enum BoardCmd {
    Toggle,
    Show,
    Hide,
}

/// Starts the daemon if nothing answers on the socket.
fn ensure_daemon() -> Result<()> {
    if yard_core::protocol::connect().is_ok() {
        return Ok(());
    }
    // An isolated setup never starts the installed service.
    if paths::isolated() || !crate::setup::start_service() {
        // A daemon started here would belong to the task's own unit, and end
        // with it.
        if std::env::var_os("YARD_TASK").is_some() {
            bail!("the daemon is not running, and a task is no place to start it from");
        }
        let me = std::env::current_exe()?;
        let mut c = Command::new(me);
        c.arg("daemon");
        let _ = std::fs::create_dir_all(paths::state_dir());
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(paths::state_dir().join("daemon.log")) {
            if let Ok(f2) = f.try_clone() {
                c.stdout(f).stderr(f2);
            }
        }
        sys::detach(&mut c);
        sys::spawn_detached_keep_output(c)?;
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        if yard_core::protocol::connect().is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    bail!("the daemon did not start; try `yard daemon` in a terminal to see why")
}

fn send(req: Request) -> Result<Reply> {
    let stream = match yard_core::protocol::connect() {
        Ok(s) => s,
        Err(_) => {
            ensure_daemon()?;
            yard_core::protocol::connect()?
        }
    };
    let r = yard_core::protocol::request_on(stream, &req)?;
    static TOLD: std::sync::Once = std::sync::Once::new();
    if let Some(m) = yard_core::protocol::mismatch(r.version.unwrap_or(0), "yard") {
        TOLD.call_once(|| eprintln!("yard: {m}"));
    }
    if !r.ok {
        bail!("{}", r.error.unwrap_or_else(|| "request failed".into()));
    }
    Ok(r)
}

fn print_reply(r: &Reply) {
    if let Some(m) = &r.message {
        println!("{m}");
    }
}

pub fn simple(req: Request) -> Result<i32> {
    let r = send(req)?;
    print_reply(&r);
    Ok(0)
}

pub fn board(cmd: BoardCmd, rest: &[String]) -> Result<i32> {
    let center = rest.iter().any(|a| a == "--center" || a == "-c");
    let req = match cmd {
        BoardCmd::Hide => Request::Hide,
        _ => {
            let (cfg, _) = Config::load();
            let anchor = bar_anchor::anchor(&cfg.board.bar_namespace, bar_anchor::BarHint::default(), center)
                .or_else(|| center.then(|| bar_anchor::Anchor { center: true, ..Default::default() }));
            match cmd {
                BoardCmd::Toggle => Request::Toggle { anchor },
                _ => Request::Show { anchor },
            }
        }
    };
    send(req)?;
    Ok(0)
}

fn snapshot() -> Result<Snapshot> {
    let r = send(Request::Snapshot)?;
    r.snapshot.map(|s| *s).ok_or_else(|| anyhow!("the daemon sent no snapshot"))
}

struct Paint {
    on: bool,
}

impl Paint {
    fn new() -> Paint {
        Paint { on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() }
    }
    fn c(&self, code: &str, s: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn phase(&self, p: Phase) -> String {
        let code = match p {
            Phase::Failed => "31",
            Phase::Building | Phase::Queued | Phase::Waiting => "33",
            Phase::Running => "36",
            Phase::Ok => "32",
            Phase::Idle => "90",
        };
        self.c(code, "●")
    }
}

fn state_text(t: &TaskView, now: f64) -> String {
    let mut text = phase_text(t, now);
    if let Some(a) = &t.approval {
        text.push_str(&format!(" · schedule is {}: yard approve {}", a.state, t.id));
    }
    match yard_core::status::overdue(t) {
        Some(o) => format!("{} ({}) · {text}", yard_core::status::missed(o), o.why),
        None => text,
    }
}

fn phase_text(t: &TaskView, now: f64) -> String {
    match t.phase {
        Phase::Building => {
            let step = t.step.as_ref().filter(|s| s.total > 0).map(|s| format!(" {}/{} {}", s.index, s.total, s.name)).unwrap_or_default();
            format!("building{step} · {}", clock(now - t.since))
        }
        Phase::Running => format!("running · {}", clock(now - t.since)),
        Phase::Queued => format!("queued #{}", t.queue_pos.map(|p| p + 1).unwrap_or(0)),
        Phase::Waiting => t.message.clone().unwrap_or_else(|| "waiting".into()),
        Phase::Failed => format!("failed · {}", t.message.clone().unwrap_or_default()),
        Phase::Ok => "ok".into(),
        Phase::Idle => match &t.last {
            Some(l) => format!("{} {}", format!("{:?}", l.outcome).to_lowercase(), ago(now - l.at)),
            None => "never run".into(),
        },
    }
}

pub fn ls(rest: &[String]) -> Result<i32> {
    let snap = snapshot()?;
    if rest.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&snap.tasks)?);
        return Ok(0);
    }
    let p = Paint::new();
    let w = snap.tasks.iter().map(|t| t.id.len()).max().unwrap_or(4).max(4);
    let mut tasks: Vec<&TaskView> = snap.tasks.iter().collect();
    tasks.sort_by(|a, b| (a.shelf, a.pin.unwrap_or(i64::MAX), &a.id).cmp(&(b.shelf, b.pin.unwrap_or(i64::MAX), &b.id)));
    for t in tasks {
        let tags = if t.tags.is_empty() { String::new() } else { p.c("90", &format!(" [{}]", t.tags.join(" "))) };
        let heavy = if t.heavy { p.c("33", " heavy") } else { String::new() };
        let next = t.next_label.as_ref().map(|n| p.c("36", &format!(" · next {n}"))).unwrap_or_default();
        let lamp = if yard_core::status::overdue(t).is_some() { p.c("33", "▲") } else { p.phase(t.phase) };
        println!("{lamp} {:w$}  {}{}{}{}", t.id, state_text(t, snap.now), next, heavy, tags, w = w);
    }
    for pr in &snap.problems {
        eprintln!("{} {}: {}", p.c("33", "!"), pr.file, pr.message);
    }
    if snap.tasks.is_empty() {
        eprintln!(
            "no tasks yet: set `scan` in {} or add files to {}",
            paths::tilde(&paths::config_file()),
            paths::tilde(&paths::overlay_dir())
        );
    }
    Ok(0)
}

pub fn run(rest: &[String]) -> Result<i32> {
    let mut id = None;
    let mut params = BTreeMap::new();
    let mut variant = None;
    let mut clean = false;
    let mut confirm = None;
    let mut at = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-p" | "--param" => {
                let kv = it.next().ok_or_else(|| anyhow!("-p needs key=value"))?;
                let (k, v) = kv.split_once('=').ok_or_else(|| anyhow!("-p needs key=value, got \"{kv}\""))?;
                params.insert(k.to_string(), v.to_string());
            }
            "--variant" | "-v" => variant = Some(it.next().ok_or_else(|| anyhow!("--variant needs a name"))?.clone()),
            "--clean" => clean = true,
            "--confirm" => confirm = Some(it.next().ok_or_else(|| anyhow!("--confirm needs the task's id"))?.clone()),
            "--at" => {
                let w = it.next().ok_or_else(|| anyhow!("--at needs a time, like 18:00, tomorrow 08:00 or in 30m"))?;
                at = Some(yard_core::schedule::when_unix(w, yard_core::model::now()).map_err(|e| anyhow!("--at: {e}"))?);
            }
            s if id.is_none() => id = Some(s.to_string()),
            s => bail!("unexpected argument \"{s}\""),
        }
    }
    let id = id.ok_or_else(|| anyhow!("usage: yard run <id> [-p k=v] [--variant name] [--clean] [--at when] [--confirm id]"))?;
    let run = RunArgs { variant, params, clean, stop: false };
    let what = if at.is_some() { "Book" } else { "Run" };
    let Some(confirm) = confirmed(&id, &run, confirm, what)? else { return Ok(1) };
    let RunArgs { variant, params, clean, .. } = run;
    match at {
        Some(at) => simple(Request::RunAt { id, at, params, variant, clean, confirm }),
        None => simple(Request::Run { id, params, variant, clean, confirm }),
    }
}

/// The confirmation a guarded run needs: `--confirm <id>`, or an answer at the
/// terminal. `Some(None)` when it needs none, `None` when the answer was no.
fn confirmed(id: &str, run: &RunArgs, given: Option<String>, what: &str) -> Result<Option<Option<String>>> {
    if let Some(c) = &given {
        if c != id {
            bail!("--confirm {c} does not name {id}: nothing ran");
        }
        return Ok(Some(given));
    }
    let snap = snapshot()?;
    let Some(v) = snap.tasks.iter().find(|t| t.id == id) else { return Ok(Some(given)) };
    let guard = yard_core::status::confirm_for(v, run);
    if guard == Confirm::None {
        return Ok(Some(given));
    }
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        bail!(
            "{id} is guarded (confirm = \"{}\"), which makes it its owner's call: they run it from the board or a terminal. Once they said yes, pass --confirm {id}",
            guard.as_str()
        );
    }
    let ask = |q: String| -> Result<String> {
        eprint!("{q} ");
        std::io::stderr().flush()?;
        let mut a = String::new();
        std::io::stdin().read_line(&mut a)?;
        Ok(a.trim().to_string())
    };
    let yes = if guard == Confirm::Type {
        ask(format!("{} is guarded. {what} it? Type {id}:", v.label))? == id
    } else {
        matches!(ask(format!("{} is guarded. {what} it? [y/N]", v.label))?.to_lowercase().as_str(), "y" | "yes")
    };
    if !yes {
        eprintln!("yard: nothing ran");
        return Ok(None);
    }
    Ok(Some(Some(id.to_string())))
}

pub fn stop(rest: &[String]) -> Result<i32> {
    let mut id = None;
    let mut confirm = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--confirm" => confirm = Some(it.next().ok_or_else(|| anyhow!("--confirm needs the task's id"))?.clone()),
            s if id.is_none() => id = Some(s.to_string()),
            s => bail!("unexpected argument \"{s}\""),
        }
    }
    let id = id.ok_or_else(|| anyhow!("usage: yard stop <id> [--confirm id]"))?;
    let run = RunArgs { stop: true, ..Default::default() };
    let Some(confirm) = confirmed(&id, &run, confirm, "Stop")? else { return Ok(1) };
    simple(Request::Stop { id, confirm })
}

/// Set by SIGINT, SIGTERM or SIGHUP (on Windows Ctrl-C, Ctrl-Break or a closing
/// console, counted as SIGINT) while `yard exec` waits: stop the run.
static INTERRUPTED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    INTERRUPTED.store(sig, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(windows)]
unsafe extern "system" fn on_console(kind: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT};
    INTERRUPTED.store(2, std::sync::atomic::Ordering::SeqCst);
    if matches!(kind, CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT) {
        // Windows ends the process once this returns: leave time to send the stop.
        std::thread::sleep(Duration::from_secs(4));
    }
    1
}

fn interrupted() -> i32 {
    INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst)
}

fn catch_interrupts() {
    #[cfg(unix)]
    unsafe {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            libc::signal(sig, on_signal as *const () as libc::sighandler_t);
        }
        // Keep SIGHUP ignored for nohup and detached callers so a terminal
        // hangup does not abort a queued or running exec with exit 129.
        let mut old: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut old) == 0 && old.sa_sigaction != libc::SIG_IGN {
            libc::signal(libc::SIGHUP, on_signal as *const () as libc::sighandler_t);
        }
    }
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console), 1);
    }
}

/// The caller's environment as the protocol can carry it. What it cannot (a
/// value that is not UTF-8, Windows' hidden "=C:" entries) is left out.
fn caller_env(vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> BTreeMap<String, String> {
    vars.filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).filter(|(k, v)| crate::spec::env_ok(k, v)).collect()
}

/// How long `yard exec` waits for a daemon that went away while it waited for
/// its run. A restart takes a second or two; an upgrade a little more.
const DAEMON_GONE: Duration = Duration::from_secs(600);

/// What a connection that follows a run brings.
enum Heard {
    Reply(Box<Reply>),
    Run(Box<RunView>),
    /// The connection ended.
    Closed,
}

/// Sends `req` and hands over everything that comes back, off-thread so an
/// interrupt is noticed while the daemon is quiet.
fn listen(req: &Request) -> Result<std::sync::mpsc::Receiver<Heard>> {
    let mut s = yard_core::protocol::connect()?;
    s.write_all((serde_json::to_string(req)? + "\n").as_bytes())?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in yard_core::transport::lines(s) {
            let Ok(line) = line else { break };
            let heard = match serde_json::from_str::<RunEvent>(&line) {
                Ok(RunEvent::Run(v)) => Heard::Run(v),
                Err(_) => match serde_json::from_str::<Reply>(&line) {
                    Ok(r) => Heard::Reply(Box::new(r)),
                    Err(_) => continue,
                },
            };
            if tx.send(heard).is_err() {
                return;
            }
        }
        let _ = tx.send(Heard::Closed);
    });
    Ok(rx)
}

/// `yard exec [--mem 4G] -- <command>`: runs a command on the main line as a
/// task of its own and behaves like running it here: its output on stdout as
/// it comes, and its exit code. Queue and memory waits are said on stderr.
/// An interrupt stops the run. A daemon that restarts meanwhile is waited for.
/// Exits 125 when Switchyard could not run it.
/// `yard exec`'s usage.
const EXEC_USAGE: &str = "\
usage: yard exec [--mem 4G] [--timeout 20m] [--on <place> | --here] [--once] [--] <command> [args...]

Runs <command> on the main line: queued behind other heavy work, capped in
memory, logged in History. Its output and exit code come back here.

  -m, --mem <size>      memory cap (default: learned from earlier runs)
  -t, --timeout <span>  kill after 90s, 20m, 2h, or `never` (default: [mainline].exec_timeout)
      --on <place>      run at that place (a [[place]] name, or `here`)
      --here            run on this machine
      --once            skip it when it already passed here on these same files
                        (the git working tree, uncommitted changes included)
  -h, --help            this help

Options go before the command; after `--` (or the first word that is not one
of these), everything is the command.
";

pub fn exec(rest: &[String]) -> Result<i32> {
    let mut mem = None;
    let mut timeout = None;
    let mut on = None;
    let mut once = false;
    let mut argv: Vec<String> = vec![];
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--" => {
                argv.extend(it.by_ref().cloned());
            }
            "--mem" | "-m" => mem = Some(it.next().ok_or_else(|| anyhow!("--mem needs a size, like 16G"))?.clone()),
            "--timeout" | "-t" => {
                timeout = Some(it.next().ok_or_else(|| anyhow!("--timeout needs a span like 90s, 20m, 2h or never"))?.clone())
            }
            "--on" => on = Some(it.next().ok_or_else(|| anyhow!("--on needs a place's name"))?.clone()),
            "--here" => on = Some(yard_core::config::HERE.to_string()),
            "--once" => once = true,
            // Asking for help never runs anything: before this, `--help` was
            // sent to a place as the command and built its image.
            "--help" | "-h" => {
                print!("{EXEC_USAGE}");
                return Ok(0);
            }
            _ => {
                argv.push(a.clone());
                argv.extend(it.by_ref().cloned());
            }
        }
    }
    if argv.is_empty() {
        print!("{EXEC_USAGE}");
        return Ok(0);
    }
    catch_interrupts();
    let cwd = std::env::current_dir()?;
    let dir = cwd.to_string_lossy().to_string();
    let tree = if once { crate::once::tree(&cwd) } else { None };
    if let Some(t) = &tree {
        if let Some(at) = crate::once::passed_at(&dir, &argv, t) {
            eprintln!(
                "yard: {} passed on these same files {} ago; not run again (--once)",
                argv.join(" "),
                yard_core::line::approx(now_secs() - at)
            );
            return Ok(0);
        }
    }
    let env = caller_env(std::env::vars_os());
    let ask = Request::Exec { dir: dir.clone(), argv: argv.clone(), env, mem, follow: true, on, timeout };
    if let Err(e) = ensure_daemon() {
        eprintln!("yard: {e:#}");
        return Ok(125);
    }
    let code = exec_follow(&ask);
    // Files that changed while it waited or ran: nobody knows which it saw.
    if let (0, Some(t)) = (code, &tree) {
        if crate::once::tree(&cwd).as_ref() == Some(t) {
            crate::once::record(&dir, &argv, t, now_secs());
        }
    }
    Ok(code)
}

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// How long an interrupted exec waits for the daemon to say which run it is.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// Hands the exec over and follows its run to the end. Everything goes by the
/// run id the daemon answers with: task ids come free again when a run ends.
fn exec_follow(ask: &Request) -> i32 {
    let mut run: Option<u64> = None;
    let mut heard: Option<std::sync::mpsc::Receiver<Heard>> = None;
    let mut lost_at: Option<Instant> = None;
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout());
    let mut err = std::io::BufWriter::with_capacity(16 * 1024, std::io::stderr());
    let mut log: Option<(PathBuf, u64)> = None;
    let mut aside = false;
    let mut said = String::new();
    let mut say = |why: &str| {
        if said != why {
            eprintln!("yard: {why}");
            said = why.to_string();
        }
    };
    loop {
        if interrupted() != 0 {
            // Asked for and not answered yet: the daemon may be about to take
            // it, and then nobody would be there to stop it.
            if let (None, Some(rx)) = (run, &heard) {
                let until = Instant::now() + ANSWER_WAIT;
                while run.is_none() {
                    match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        Ok(Heard::Reply(r)) => match r.run {
                            Some(id) => run = Some(id),
                            None => break,
                        },
                        Ok(Heard::Run(_)) => {}
                        Ok(Heard::Closed) | Err(_) => break,
                    }
                }
            }
            match run {
                Some(run) => match stop_run(run) {
                    true => eprintln!("yard: stopped run {run}"),
                    false => eprintln!("yard: could not reach the daemon to stop run {run}"),
                },
                None => eprintln!("yard: stopped"),
            }
            return 128 + interrupted();
        }
        let Some(rx) = &heard else {
            // Not sent yet, or the daemon went away. A request it did not
            // answer was not taken: it answers each before the next.
            let req = run.map(|run| Request::Follow { run });
            match listen(req.as_ref().unwrap_or(ask)) {
                Ok(rx) => heard = Some(rx),
                Err(e) => {
                    let since = *lost_at.get_or_insert_with(Instant::now);
                    say("the daemon is gone; waiting for it to come back");
                    if since.elapsed() > DAEMON_GONE {
                        eprintln!("yard: {e:#}");
                        return 125;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            continue;
        };
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Heard::Reply(r)) if !r.ok => {
                eprintln!("yard: {}", r.error.unwrap_or_else(|| "request failed".into()));
                return 125;
            }
            Ok(Heard::Reply(r)) => {
                lost_at = None;
                let Some(id) = r.run else {
                    // A daemon from before runs could be followed: what it
                    // started cannot be told from another's, so undo it.
                    if let Some(id) = r.task {
                        let _ = request(&Request::Stop { id, confirm: None });
                    }
                    eprintln!("yard: the running daemon is older than this yard; restart it");
                    return 125;
                };
                run = Some(id);
            }
            Ok(Heard::Run(v)) => {
                lost_at = None;
                if let Some(m) = v.message.as_deref().filter(|_| v.ended.is_none()) {
                    say(m);
                }
                if matches!(v.phase, Phase::Building | Phase::Running) && log.is_none() {
                    log = Some((PathBuf::from(&v.log), 0));
                }
                if let Some(end) = v.ended {
                    // Over before it was seen running: the live log, or the copy History kept.
                    let (path, pos) = log.take().unwrap_or_else(|| {
                        let live = PathBuf::from(&v.log);
                        (if live.exists() { live } else { PathBuf::from(end.log.clone().unwrap_or_default()) }, 0)
                    });
                    copy_new(&path, pos, &mut out, &mut err, &mut aside, true);
                    let _ = out.flush();
                    let _ = err.flush();
                    return match end.outcome {
                        yard_core::model::Outcome::Ok => 0,
                        yard_core::model::Outcome::Stopped | yard_core::model::Outcome::Missed => {
                            if let Some(m) = end.message {
                                eprintln!("yard: {m}");
                            }
                            130
                        }
                        yard_core::model::Outcome::Failed if end.code > 0 => {
                            // Not only the command's doing: a memory cap, a place that went away, a stall.
                            if let Some(m) = end.message.filter(|m| {
                                m.starts_with("killed")
                                    || m.starts_with("lost ")
                                    || m.starts_with("stalled")
                                    || m.starts_with("ran past")
                                    || m.contains("memory cap")
                            }) {
                                eprintln!("yard: {m}");
                            }
                            end.code
                        }
                        yard_core::model::Outcome::Failed => {
                            eprintln!("yard: {}", end.message.unwrap_or_else(|| "could not run the command".into()));
                            125
                        }
                    };
                }
            }
            Ok(Heard::Closed) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                heard = None;
                lost_at.get_or_insert_with(Instant::now);
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if let Some((path, pos)) = log.as_mut() {
            *pos = copy_new(path, *pos, &mut out, &mut err, &mut aside, false);
        }
    }
}

/// Stops a run, with a little patience for a daemon that is restarting.
fn stop_run(run: u64) -> bool {
    let start = Instant::now();
    loop {
        if request(&Request::StopRun { run }).is_ok() {
            return true;
        }
        if start.elapsed() > Duration::from_secs(5) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Copies the whole lines `path` gained past `pos` to `out` (everything, the
/// last partial line too, when `last`), leaving out the runner's own
/// "===== step 1/1: ... =====" markers so the output reads as the command's.
/// Returns the new position.
///
/// A run on a place writes how it got there (`===== sync =====`, `=====
/// image =====`) and how its output came back (`===== output =====`) into the
/// same log: those sections go to `err`, so stdout stays the command's.
fn copy_new(path: &Path, pos: u64, out: &mut impl Write, err: &mut impl Write, aside: &mut bool, last: bool) -> u64 {
    let Ok(len) = std::fs::metadata(path).map(|m| m.len()) else { return pos };
    if len == pos {
        return pos;
    }
    let Ok(mut f) = std::fs::File::open(path) else { return pos };
    let len = f.metadata().map(|m| m.len()).unwrap_or(len);
    // A log that shrank was started over.
    let from = if len < pos { 0 } else { pos };
    if len == from || f.seek(SeekFrom::Start(from)).is_err() {
        return from;
    }
    let mut buf = Vec::with_capacity((len - from) as usize);
    let _ = f.read_to_end(&mut buf);
    let take = if last { buf.len() } else { buf.iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0) };
    for line in buf[..take].split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"===== ") {
            let trimmed = trim_end_ascii(line);
            if PLACE_SECTIONS.iter().any(|s| s.as_bytes() == trimmed) {
                *aside = true;
            } else if trimmed.ends_with(b" =====") {
                *aside = false;
            }
        }
        if *aside {
            let _ = err.write_all(line);
        } else {
            let _ = out.write_all(without_marker(line));
        }
    }
    let _ = out.flush();
    let _ = err.flush();
    from + take as u64
}

fn trim_end_ascii(mut line: &[u8]) -> &[u8] {
    while let Some(b) = line.last() {
        if matches!(b, b'\n' | b'\r' | b' ' | b'\t') {
            line = &line[..line.len() - 1];
        } else {
            break;
        }
    }
    line
}

/// The markers of a run on a place that are not its command's output.
const PLACE_SECTIONS: [&str; 3] = ["===== sync =====", "===== image =====", "===== output ====="];

/// `line` without the runner's own "===== step 1/1: ... =====" marker: the
/// whole line when it is one, or the end of a line it was written onto (a
/// command whose output had no final newline).
fn without_marker(line: &[u8]) -> &[u8] {
    let trimmed = trim_end_ascii(line);
    if !trimmed.ends_with(b" =====") {
        return line;
    }
    const PREFIXES: &[&[u8]] = &["===== switchyard · ".as_bytes(), b"===== step ", b"===== exit ", "===== build ok · ".as_bytes()];
    for p in PREFIXES {
        if let Some(i) = line.windows(p.len()).position(|w| w == *p) {
            return &line[..i];
        }
    }
    line
}

/// `yard places [--json]`: each place with its state, jobs, cores and memory.
/// `yard summary`: the JSON `[summary]` serves, read from the daemon here.
/// Exits 1 while the lamp is red.
pub fn summary(rest: &[String]) -> Result<i32> {
    if let Some(a) = rest.first() {
        return Err(anyhow!("yard summary takes no arguments (got {a})"));
    }
    let r = request(&Request::Summary { here: false })?;
    let Some(sum) = r.summary else {
        return Err(anyhow!("{}", r.error.unwrap_or_else(|| "the daemon sent no summary".into())));
    };
    print!("{}", crate::daemon::summary_text(&sum));
    let red = sum.machines.first().is_some_and(|m| m.lamp == "red");
    Ok(if red { 1 } else { 0 })
}

/// `yard probes`: each probe, its state, since when and why, then each
/// peer's as its link last showed them. Exits 1 while one here is down, so a
/// script can ask.
pub fn probes(rest: &[String]) -> Result<i32> {
    use yard_core::probe::Status;
    let snap = snapshot()?;
    let down = snap.probes.iter().any(|p| p.status == Status::Down);
    if rest.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&snap.probes)?);
        return Ok(i32::from(down));
    }
    let theirs: Vec<&yard_core::model::PeerView> = snap.peers.iter().filter(|p| !p.probes.is_empty()).collect();
    if snap.probes.is_empty() && theirs.is_empty() {
        eprintln!("no probes: add a [probe.<id>] table to a file in {}", paths::tilde(&paths::overlay_dir()));
        return Ok(0);
    }
    let p = Paint::new();
    let w = snap.probes.iter().chain(theirs.iter().flat_map(|pe| &pe.probes)).map(|pr| pr.id.len()).max().unwrap_or(4);
    let show = |pr: &yard_core::model::ProbeView| {
        let for_ = yard_core::model::ago(snap.now - pr.since);
        let (lamp, detail) = match pr.status {
            Status::Up => (p.c("32", "●"), format!("up since {for_}{}", pr.ms.map(|m| format!(" · {m:.0} ms")).unwrap_or_default())),
            Status::Down => (p.c("31", "●"), p.c("31", &format!("down since {for_}: {}", pr.reason))),
            Status::Held => {
                (p.c("33", "●"), format!("failing since {for_}, held behind {}: {}", pr.after.as_deref().unwrap_or("?"), pr.reason))
            }
            Status::Unknown => (p.c("90", "●"), "not checked yet".into()),
        };
        let failing = if pr.status == Status::Up && pr.fails > 0 {
            p.c("33", &format!(" ({} of {} failures: {})", pr.fails, pr.fails_down, pr.reason))
        } else {
            String::new()
        };
        println!("{lamp} {:w$}  {detail}{failing}  {}", pr.id, p.c("90", &format!("{} {}", pr.kind, pr.target)), w = w);
    };
    snap.probes.iter().for_each(show);
    for pe in theirs {
        if !snap.probes.is_empty() || snap.peers.len() > 1 {
            println!();
        }
        println!("{}  {}", p.c("1", &pe.name), p.c("90", &yard_core::grid::link_words(pe, snap.now)));
        pe.probes.iter().for_each(show);
    }
    Ok(i32::from(down))
}

/// `yard peers`: each other machine this one links to, how its link stands
/// and what its own lamp says. Exits 1 while one is unreachable.
pub fn peers(rest: &[String]) -> Result<i32> {
    let snap = snapshot()?;
    let down = snap.peers.iter().any(|p| p.state == "down");
    if rest.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&snap.peers)?);
        return Ok(i32::from(down));
    }
    if snap.peers.is_empty() {
        eprintln!("no peers: add a [[peer]] table to {}", paths::tilde(&paths::config_file()));
        return Ok(0);
    }
    let p = Paint::new();
    let w = snap.peers.iter().map(|pe| pe.name.len()).max().unwrap_or(4);
    for pe in &snap.peers {
        let for_ = yard_core::model::ago(snap.now - pe.since);
        let (lamp, link) = match pe.state.as_str() {
            "up" => (p.c("32", "●"), format!("linked since {for_}")),
            "down" => (p.c("31", "●"), p.c("31", &format!("unreachable since {for_}: {}", pe.reason))),
            _ => (p.c("90", "●"), "connecting".into()),
        };
        let theirs = pe
            .summary
            .as_ref()
            .map(|s| {
                let mut parts = vec![s.lamp.clone(), format!("{} tasks", s.tasks)];
                if !s.failing.is_empty() {
                    parts.push(format!("{} failing", s.failing.len()));
                }
                if s.probes.total > 0 {
                    parts.push(format!("probes {} up, {} down", s.probes.up, s.probes.down));
                }
                parts.join(" · ")
            })
            .unwrap_or_default();
        let act = if pe.attended { "" } else { ", read only" };
        println!("{lamp} {:w$}  {link}  {theirs}  {}", pe.name, p.c("90", &format!("{}, {} runs copied{act}", pe.host, pe.runs)), w = w);
    }
    Ok(i32::from(down))
}

pub fn places(rest: &[String]) -> Result<i32> {
    let snap = snapshot()?;
    if rest.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&snap.places)?);
        return Ok(0);
    }
    if snap.places.is_empty() {
        eprintln!("no places: add a [[place]] table to {}", paths::tilde(&paths::config_file()));
        return Ok(0);
    }
    let p = Paint::new();
    let w = snap.places.iter().map(|pl| pl.name.len()).max().unwrap_or(4);
    for pl in &snap.places {
        let lamp = match pl.state.as_str() {
            "up" => p.c("32", "●"),
            "down" => p.c("31", "●"),
            _ => p.c("90", "●"),
        };
        let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
        let detail = match (pl.state.as_str(), &pl.reason) {
            ("down", Some(r)) => {
                let left = pl.until.map(|u| format!(", tried again in {}s", (u - snap.now).max(0.0).round())).unwrap_or_default();
                p.c("31", &format!("{r}{left}"))
            }
            ("up", _) => format!(
                "{}/{} jobs · {:.1}/{:.0} cores · {:.1}/{:.0} GB used, {:.0} asked",
                pl.jobs.len(),
                pl.max_jobs,
                pl.cores_used,
                pl.cores.unwrap_or(0.0),
                gb(pl.mem_used),
                gb(pl.mem.unwrap_or(0)),
                gb(pl.mem_asked)
            ),
            ("unknown", Some(r)) => format!("not reached since: {r}"),
            ("unknown", None) => "not reached yet (it is, when a job wants it)".into(),
            _ => pl.state.clone(),
        };
        println!("{lamp} {:w$}  {:8} {detail}  {}", pl.name, pl.state, p.c("90", &pl.host), w = w);
        let jw = pl.jobs.iter().map(|j| j.len()).max().unwrap_or(0);
        for j in &pl.jobs {
            match pl.job_mem.get(j) {
                Some(m) => {
                    let cores = pl.job_cores.get(j).map(|c| format!(" · {c:.1} cores")).unwrap_or_default();
                    let h = yard_core::size::human;
                    let mem = format!("{} asked · {} used, {} peak", h(m.asked), h(m.used), h(m.peak));
                    // Near its cap: the next one may be killed.
                    let mem = if m.asked > 0 && m.peak >= m.asked / 10 * 9 { p.c("33", &mem) } else { mem };
                    println!("    {j:jw$}  {mem}{cores}");
                }
                None => println!("    {j}"),
            }
        }
    }
    Ok(0)
}

pub fn mark(rest: &[String]) -> Result<i32> {
    let mut id = None;
    let mut commit = None;
    let mut failed = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--commit" | "-c" => commit = Some(it.next().ok_or_else(|| anyhow!("--commit needs a commit"))?.clone()),
            "--failed" => failed = Some(it.next().ok_or_else(|| anyhow!("--failed needs a reason, like \"deck offline\""))?.clone()),
            s if id.is_none() => id = Some(s.to_string()),
            s => bail!("unexpected argument \"{s}\""),
        }
    }
    let id = id.ok_or_else(|| anyhow!("usage: yard mark <id> [--commit sha] [--failed reason]"))?;
    simple(Request::Mark { id, commit, failed })
}

/// One repo's row in `yard where`.
#[derive(serde::Serialize)]
struct WhereRepo {
    repo: String,
    dir: String,
    head: String,
    targets: Vec<WhereTarget>,
}

#[derive(serde::Serialize)]
struct WhereTarget {
    name: String,
    task: String,
    state: &'static str,
    #[serde(flatten)]
    view: TargetView,
}

/// Every task with a `target`, grouped by repo: what each place has.
fn where_rows(tasks: &[TaskView]) -> Vec<WhereRepo> {
    let mut rows: Vec<WhereRepo> = vec![];
    for t in tasks {
        let Some(v) = &t.target else { continue };
        let i = match rows.iter().position(|r| r.dir == t.dir) {
            Some(i) => i,
            None => {
                let repo = Path::new(&t.dir).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| t.dir.clone());
                let head = t.git.as_ref().map(|g| g.head.clone()).unwrap_or_default();
                rows.push(WhereRepo { repo, dir: t.dir.clone(), head, targets: vec![] });
                rows.len() - 1
            }
        };
        rows[i].targets.push(WhereTarget { name: v.name.clone(), task: t.id.clone(), state: v.state(), view: v.clone() });
    }
    rows.sort_by(|a, b| a.repo.cmp(&b.repo));
    for r in &mut rows {
        r.targets.sort_by(|a, b| a.name.cmp(&b.name));
    }
    rows
}

pub fn where_(rest: &[String]) -> Result<i32> {
    let snap = snapshot()?;
    let mut rows = where_rows(&snap.tasks);
    // Counted fresh here: the daemon reads git only while the board is open.
    std::thread::scope(|s| {
        for r in &mut rows {
            s.spawn(move || {
                let dir = Path::new(&r.dir);
                if let Some(h) = sys::git_head_fast(dir).map(|g| g.sha).or_else(|| sys::short_sha(dir, "HEAD")) {
                    r.head = h;
                }
                for t in &mut r.targets {
                    if let Some(sha) = &t.view.sha {
                        t.view.behind = sys::commits_since(dir, sha);
                        t.state = t.view.state();
                    }
                }
            });
        }
    });
    if rest.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(0);
    }
    if rows.is_empty() {
        eprintln!("no task names a target yet: add `target = \"web\"` (or deck, steam...) to the tasks that deliver a repo");
        return Ok(0);
    }
    let p = Paint::new();
    let mut names: Vec<String> = rows.iter().flat_map(|r| r.targets.iter().map(|t| t.name.clone())).collect();
    names.sort();
    names.dedup();
    // Each cell as (plain text, colour) so the columns line up under colour codes.
    let cell = |t: &WhereTarget| -> (String, &'static str) {
        let v = &t.view;
        let when = |at: Option<f64>| at.map(|a| ago(snap.now - a)).unwrap_or_default();
        match t.state {
            "failed" => (format!("failed: {} ({})", v.failed.clone().unwrap_or_default(), when(v.failed_at)), "31"),
            "never" => ("never".into(), "90"),
            "unknown" => (format!("{} (not in this repo)", v.commit()), "90"),
            "behind" => (format!("{} behind ({}, {})", v.behind.unwrap_or(0), v.commit(), when(v.at)), "33"),
            "head+dirty" => (format!("head+dirty ({} uncommitted, {})", v.dirty, when(v.at)), "33"),
            _ => (format!("at head ({})", when(v.at)), "32"),
        }
    };
    let mut table: Vec<Vec<(String, &'static str)>> = vec![];
    let mut header = vec![("repo".to_string(), "90"), ("head".to_string(), "90")];
    header.extend(names.iter().map(|n| (n.clone(), "90")));
    table.push(header);
    for r in &rows {
        let mut line = vec![(r.repo.clone(), ""), (r.head.clone(), "")];
        for n in &names {
            line.push(r.targets.iter().find(|t| &t.name == n).map(cell).unwrap_or_else(|| ("-".into(), "90")));
        }
        table.push(line);
    }
    let widths: Vec<usize> = (0..table[0].len()).map(|c| table.iter().map(|l| l[c].0.chars().count()).max().unwrap_or(0)).collect();
    for line in &table {
        let out: Vec<String> = line
            .iter()
            .zip(&widths)
            .map(|((text, code), w)| {
                let padded = format!("{text:w$}", w = *w);
                if code.is_empty() {
                    padded
                } else {
                    p.c(code, &padded)
                }
            })
            .collect();
        println!("{}", out.join("  ").trim_end());
    }
    Ok(0)
}

pub fn ack(rest: &[String]) -> Result<i32> {
    simple(Request::Ack { phase: AckPhase::All, id: rest.first().cloned() })
}

/// `yard approve [id]`: lets a repo's schedule run, or lists those that wait.
pub fn approve(rest: &[String]) -> Result<i32> {
    let snap = snapshot()?;
    let p = Paint::new();
    if let Some(id) = rest.first() {
        if let Some(a) = snap.tasks.iter().find(|t| t.id == *id).and_then(|t| t.approval.as_ref()) {
            a.what.iter().for_each(|l| println!("  {l}"));
        }
        return simple(Request::Approve { id: id.clone() });
    }
    let waiting: Vec<(&TaskView, &yard_core::model::Approval)> =
        snap.tasks.iter().filter_map(|t| Some((t, t.approval.as_ref()?))).collect();
    if waiting.is_empty() {
        println!("no schedule waits for approval");
    }
    for (t, a) in waiting {
        println!("{}  {} ({}, {})", p.c("1", &t.id), t.schedule.as_deref().unwrap_or_default(), a.state, a.file);
        a.what.iter().for_each(|l| println!("  {l}"));
    }
    Ok(0)
}

/// `yard status [--json]`
pub fn status(rest: &[String]) -> Result<i32> {
    let a = match send(Request::Status) {
        Ok(r) if r.aggregate.is_some() => r.aggregate.unwrap(),
        _ => snapshot()?.aggregate,
    };
    if rest.iter().any(|a| a == "--json") {
        let mut v = serde_json::to_value(&a)?;
        v["class"] = a.class().into();
        v["tooltip"] = a.tooltip().into();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    println!("{}: {}", a.class(), a.tooltip().replace('\n', "; "));
    Ok(0)
}

fn read_tail_lines(path: &Path, n: usize) -> std::io::Result<(Vec<u8>, u64)> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if n == 0 || len == 0 {
        return Ok((Vec::new(), len));
    }
    const BLOCK: u64 = 64 * 1024;
    let mut pos = len;
    let mut newlines = 0usize;
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut skip_trailing_nl = true;
    while pos > 0 {
        let start = pos.saturating_sub(BLOCK);
        let to_read = (pos - start) as usize;
        f.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; to_read];
        f.read_exact(&mut buf)?;
        let scan_end = if skip_trailing_nl && buf.ends_with(b"\n") {
            skip_trailing_nl = false;
            buf.len() - 1
        } else {
            skip_trailing_nl = false;
            buf.len()
        };
        let mut found = None;
        for i in (0..scan_end).rev() {
            if buf[i] == b'\n' {
                newlines += 1;
                if newlines == n {
                    found = Some(i + 1);
                    break;
                }
            }
        }
        if let Some(off) = found {
            let mut out = Vec::with_capacity((len - (start + off as u64)) as usize);
            out.extend_from_slice(&buf[off..]);
            for c in chunks.into_iter().rev() {
                out.extend_from_slice(&c);
            }
            return Ok((out, len));
        }
        chunks.push(buf);
        pos = start;
    }
    let mut out = Vec::with_capacity(len as usize);
    for c in chunks.into_iter().rev() {
        out.extend_from_slice(&c);
    }
    Ok((out, len))
}

pub fn log(rest: &[String]) -> Result<i32> {
    let mut id = None;
    let mut follow = false;
    let mut n: Option<usize> = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-f" | "--follow" => follow = true,
            "-n" => n = it.next().and_then(|v| v.parse().ok()),
            s => id = Some(s.to_string()),
        }
    }
    let id = id.ok_or_else(|| anyhow!("usage: yard log <id> [-f] [-n N]"))?;
    let snap = snapshot()?;
    if !snap.tasks.iter().any(|t| t.id == id) && snap.peers.iter().any(|p| p.tasks.iter().any(|t| t.id == id)) {
        return peer_log(&id, follow, n);
    }
    let t = snap.tasks.iter().find(|t| t.id == id).ok_or_else(|| anyhow!("no task named \"{id}\""))?;
    let mut path = PathBuf::from(&t.log);
    let mut out = std::io::stdout().lock();
    let (mut f, mut pos) = match n {
        Some(n) => {
            let (tail, len) = read_tail_lines(&path, n).map_err(|_| anyhow!("{} has no log yet ({})", t.label, paths::tilde(&path)))?;
            out.write_all(&tail)?;
            if !follow && !tail.is_empty() && !tail.ends_with(b"\n") {
                out.write_all(b"\n")?;
            }
            out.flush()?;
            if !follow {
                return Ok(0);
            }
            (std::fs::File::open(&path)?, len)
        }
        None => {
            let mut f = std::fs::File::open(&path).map_err(|_| anyhow!("{} has no log yet ({})", t.label, paths::tilde(&path)))?;
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes)?;
            out.write_all(&bytes)?;
            if !follow && !bytes.is_empty() && !bytes.ends_with(b"\n") {
                out.write_all(b"\n")?;
            }
            out.flush()?;
            if !follow {
                return Ok(0);
            }
            let pos = f.stream_position()?;
            (f, pos)
        }
    };
    use yard_core::logtail::{another_run, head};
    let mut was = head(&mut f);
    let (mut quiet, mut rev) = (0u32, 0);
    loop {
        std::thread::sleep(Duration::from_millis(400));
        quiet += 1;
        if quiet % 5 == 0 && id.starts_with("exec.") {
            path = next_exec_log(&id, &path, &mut rev).filter(|p| p.is_file()).unwrap_or(path);
        }
        // Gone for the moment between two runs.
        let Ok(mut new) = std::fs::File::open(&path) else { continue };
        let Ok(m) = new.metadata() else { continue };
        let is = head(&mut new);
        let another = m.len() < pos || !same_file(&f, &m) || another_run(was, is);
        if m.len() == pos && !another {
            continue;
        }
        quiet = 0;
        // The end of the last run comes first, unless its file is the one
        // that was written over.
        if !another_run(was, head(&mut f)) {
            f.seek(SeekFrom::Start(pos))?;
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)?;
            pos += buf.len() as u64;
            out.write_all(&buf)?;
        }
        if another {
            (f, pos) = (new, 0);
            writeln!(out, "----- new run -----")?;
        }
        was = is;
        out.flush()?;
    }
}

/// Where the log of an exec's latest run is: each has one of its own. An exec
/// is a task only while it runs; one that has ended is looked for in History,
/// each time that has changed since `rev`. None while that is the run `now` is
/// the log of.
fn next_exec_log(id: &str, now: &Path, rev: &mut u64) -> Option<PathBuf> {
    // Asked of a daemon that runs: following a log starts none.
    let snap = request(&Request::Snapshot).ok()?.snapshot?;
    if let Some(t) = snap.tasks.into_iter().find(|t| t.id == id) {
        return Some(t.log.into());
    }
    if std::mem::replace(rev, snap.history_rev) == snap.history_rev {
        return None;
    }
    let r = request(&Request::History { id: Some(id.to_string()), limit: Some(1) }).ok()?;
    let last = r.history?.records.into_iter().next()?;
    // The names of a log and of its copy in History both end in the run. The
    // copy of a long log has lost its start, so its text does not say.
    let read = now.file_stem()?.to_string_lossy().rsplit('.').next() == Some(last.run.to_string().as_str());
    last.log.filter(|_| !read).map(PathBuf::from)
}

/// Whether `f` is still the file `now` was read from its path. The length
/// alone does not say: a new run's log can be past the old one's by the next
/// look.
#[cfg(unix)]
fn same_file(f: &std::fs::File, now: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    f.metadata().is_ok_and(|m| (m.dev(), m.ino()) == (now.dev(), now.ino()))
}

/// Windows tells a file's identity to nightly Rust only.
#[cfg(not(unix))]
fn same_file(_f: &std::fs::File, _now: &std::fs::Metadata) -> bool {
    true
}

/// `yard log <peer>.<id>`: the log on the peer, read over its link.
fn peer_log(id: &str, follow: bool, n: Option<usize>) -> Result<i32> {
    let ask = |from: Option<u64>| -> Result<yard_core::logtail::LogChunk> {
        let r = request(&Request::Log { id: id.to_string(), run: None, from })?;
        match (r.ok, r.log) {
            (true, Some(c)) => Ok(c),
            _ => Err(anyhow!("{}", r.error.unwrap_or_else(|| "no log came back".into()))),
        }
    };
    let c = ask(None)?;
    let mut out = std::io::stdout().lock();
    out.write_all(last_lines(c.text.as_bytes(), n))?;
    if !follow && !c.text.is_empty() && !c.text.ends_with('\n') {
        out.write_all(b"\n")?;
    }
    out.flush()?;
    if !follow {
        return Ok(0);
    }
    let (mut at, mut head) = (c.end, c.head);
    loop {
        std::thread::sleep(Duration::from_millis(1000));
        let mut c = ask(Some(at))?;
        let another = yard_core::logtail::another_run(head, c.head);
        if another && c.from > 0 {
            // From the middle of a new run's log, which is past where the
            // old one ended: from its start instead.
            c = ask(Some(0))?;
        }
        if another || c.from < at {
            writeln!(out, "----- new run -----")?;
        }
        (at, head) = (c.end, c.head);
        out.write_all(c.text.as_bytes())?;
        out.flush()?;
    }
}

/// The last `n` lines of a log (all of it without `n`), as they are.
fn last_lines(bytes: &[u8], n: Option<usize>) -> &[u8] {
    let Some(n) = n else { return bytes };
    if n == 0 {
        return &bytes[bytes.len()..];
    }
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut seen = 0usize;
    for i in (0..body.len()).rev() {
        if body[i] == b'\n' {
            seen += 1;
            if seen == n {
                return &bytes[i + 1..];
            }
        }
    }
    bytes
}

/// The waybar module. Reconnects forever, so the bar never shows a dead module.
pub fn bar() -> Result<i32> {
    let (cfg, _) = Config::load();
    let offline = serde_json::to_string(&BarLine {
        text: cfg.bar.icon.clone(),
        class: "offline".into(),
        tooltip: "Switchyard daemon is not running".into(),
        alt: "offline".into(),
    })?;
    let mut out = std::io::stdout().lock();
    let mut last = String::new();
    let mut tried_start = false;
    loop {
        match yard_core::protocol::subscribe_raw(SubKind::Bar) {
            Ok(lines) => {
                for line in lines {
                    let Ok(line) = line else { break };
                    if line != last {
                        writeln!(out, "{line}")?;
                        out.flush()?;
                        last = line;
                    }
                }
            }
            Err(_) => {
                if !tried_start {
                    tried_start = true;
                    let _ = ensure_daemon();
                    continue;
                }
            }
        }
        if last != offline {
            writeln!(out, "{offline}")?;
            out.flush()?;
            last = offline.clone();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// How one line of `yard doctor` came out.
#[derive(Clone, Copy, PartialEq)]
enum Found {
    Ok,
    /// Works without it, or only a guess: no failure.
    Warn,
    Fail,
}

impl Found {
    fn word(self) -> &'static str {
        match self {
            Found::Ok => "ok",
            Found::Warn => "warn",
            Found::Fail => "fail",
        }
    }
}

struct Checks {
    json: bool,
    all: Vec<serde_json::Value>,
    failed: bool,
}

impl Checks {
    fn add(&mut self, found: Found, what: &str, hint: &str) {
        self.failed |= found == Found::Fail;
        if self.json {
            let hint = (found != Found::Ok).then_some(hint);
            self.all.push(serde_json::json!({ "level": found.word(), "check": what, "hint": hint }));
            return;
        }
        let color = match found {
            Found::Ok => "32",
            Found::Warn => "33",
            Found::Fail => "31",
        };
        let word = Paint::new().c(color, &format!("{:<4}", found.word()));
        match found {
            Found::Ok => println!("{word} {what}"),
            _ => println!("{word} {what}: {hint}"),
        }
    }

    /// Something Switchyard does not work without.
    fn must(&mut self, ok: bool, what: &str, hint: &str) {
        self.add(if ok { Found::Ok } else { Found::Fail }, what, hint);
    }

    /// Something it does with less without.
    fn may(&mut self, ok: bool, what: &str, hint: &str) {
        self.add(if ok { Found::Ok } else { Found::Warn }, what, hint);
    }

    fn note(&self, text: &str) {
        if !self.json {
            println!("     {text}");
        }
    }
}

/// `yard doctor [--json]`: 1 when something is broken, a manifest that does
/// not read included.
pub fn doctor(rest: &[String]) -> Result<i32> {
    let mut c = Checks { json: rest.iter().any(|a| a == "--json"), all: vec![], failed: false };
    let (cfg, problems) = Config::load();
    c.must(
        problems.is_empty(),
        &format!("config {}", paths::tilde(&paths::config_file())),
        &problems.iter().map(|p| p.message.clone()).collect::<Vec<_>>().join("; "),
    );
    let which = |b: &str| crate::supervise::which(b).is_some();
    let backend = crate::supervise::pick();
    c.must(true, &format!("task backend: {}", backend.name()), "");
    #[cfg(target_os = "linux")]
    if backend.name() != "systemd" {
        c.note("(no systemd user manager: memory caps are enforced by the daemon, not the kernel)");
    }
    let shell = if cfg.shell.is_empty() { crate::supervise::default_shell() } else { cfg.shell.clone() };
    c.must(which(&shell[0]), &format!("shell: {}", shell.join(" ")), "no such program: set `shell` in the config");
    #[cfg(target_os = "linux")]
    c.may(which("notify-send"), "notify-send", "install libnotify for failure notifications");
    c.may(which("git"), "git", "repo badges need git");
    // A machine that only runs its peers' jobs has no board.
    #[cfg(target_os = "linux")]
    let headless = sys::system_scope();
    #[cfg(not(target_os = "linux"))]
    let headless = false;
    if !headless {
        let board_name = if cfg!(target_os = "linux") { "yard-board" } else { "yard-tray" };
        let board = sys::sibling_binary(board_name);
        c.must(board.exists() || which(board_name), board_name, "install the board next to yard");
    }
    if cfg!(target_os = "linux") {
        doctor_bar(&mut c, &cfg);
    }
    let daemon = request(&Request::Ping);
    c.must(daemon.is_ok(), "daemon", "run `yard setup`, or `yard daemon` in a terminal");
    if let Ok(r) = &daemon {
        let mismatch = yard_core::protocol::mismatch(r.version.unwrap_or(0), "yard");
        c.must(
            mismatch.is_none(),
            &format!("{}, this yard {}", r.message.as_deref().unwrap_or("daemon"), env!("CARGO_PKG_VERSION")),
            &mismatch.clone().unwrap_or_default(),
        );
        let snap = snapshot()?;
        c.may(!snap.tasks.is_empty(), &format!("{} tasks", snap.tasks.len()), "add `scan` paths or manifests");
        for p in &snap.problems {
            // A schedule that waits for a yes is nothing broken.
            let asks = p.message.contains("yard approve");
            c.add(if asks { Found::Warn } else { Found::Fail }, &p.file, &p.message);
        }
    }
    let (phone_ok, phone_msg) = crate::phone::check_doctor(&cfg);
    c.must(phone_ok, &format!("phone: {phone_msg}"), "check [phone] cert and key");
    c.note(&format!("scanning {} directories, {} script dirs", cfg.scan_dirs().len(), cfg.scripts.len()));
    if c.json {
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "ok": !c.failed, "checks": c.all }))?);
    }
    Ok(if c.failed { 1 } else { 0 })
}

/// Where the board opens. Hyprland and Roadbed say where the bar is; elsewhere it is
/// Gantry's own word, or a guess, and is called one.
fn doctor_bar(c: &mut Checks, cfg: &Config) {
    let Some(wm) = bar_anchor::compositor() else {
        c.may(false, "compositor IPC", "not under Hyprland, roadbed, niri or sway: the board opens centered");
        return;
    };
    c.may(true, &format!("{wm} IPC"), "");
    let found = bar_anchor::anchor(&cfg.board.bar_namespace, bar_anchor::BarHint::default(), false);
    let edge = found.as_ref().map(|a| a.edge.as_str()).unwrap_or_default();
    #[cfg(unix)]
    let gantry = bar_anchor::gantry::running();
    #[cfg(not(unix))]
    let gantry = false;
    if gantry {
        c.may(found.is_some(), &format!("bar: Gantry, {edge} edge"), "the board opens centered");
    } else if matches!(wm, "Hyprland" | "roadbed") {
        let what = format!("bar \"{}\", {edge} edge", cfg.board.bar_namespace);
        c.may(found.is_some(), &what, "not found: set board.bar_namespace to your bar's layer namespace");
    } else {
        let hint = format!("{wm} does not say where a bar is, so the board assumes the {edge} edge unless a click says otherwise");
        c.may(false, "bar position", &hint);
    }
}

/// `yard restart`: a fresh daemon. What runs goes on and is picked up again.
pub fn restart() -> Result<i32> {
    let old = request(&Request::Ping).is_ok();
    if crate::setup::restart_service() {
        println!("restarted");
    } else {
        if old {
            let _ = request(&Request::Shutdown);
            let until = Instant::now() + Duration::from_secs(10);
            // Until its process is gone: it takes connections to the end,
            // though it answers none by then.
            while yard_core::protocol::connect().is_ok() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        ensure_daemon()?;
        println!("{}", if old { "restarted" } else { "started" });
    }
    Ok(0)
}

/// Writes a starting `.yard.toml` from what the directory contains.
pub fn add(rest: &[String]) -> Result<i32> {
    let dir = match rest.first() {
        Some(d) => paths::expand(d),
        None => std::env::current_dir()?,
    };
    let dir = dir.canonicalize()?;
    let target = dir.join(".yard.toml");
    if target.exists() {
        bail!("{} already exists", paths::tilde(&target));
    }
    let id: String = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "task".into())
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_".contains(c) { c } else { '-' })
        .collect();
    let text = scaffold(&dir, &id);
    std::fs::write(&target, &text)?;
    println!("wrote {}\n", paths::tilde(&target));
    print!("{text}");
    let (cfg, _) = Config::load();
    if !cfg.scan_dirs().iter().any(|d| d == &dir) {
        println!(
            "\nnote: {} is not covered by `scan` in {}, so the daemon will not see this file yet.",
            paths::tilde(&dir),
            paths::tilde(&paths::config_file())
        );
    }
    let _ = request(&Request::Reload);
    Ok(0)
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

pub fn scaffold(dir: &Path, id: &str) -> String {
    let mut out =
        String::from("# Switchyard tasks for this repo. Reference: https://github.com/Lamproom/switchyard/blob/main/docs/design.md\n\n");
    let godot = dir.join("project.godot");
    if godot.exists() {
        let proj = read(&godot);
        let scene = proj
            .lines()
            .find_map(|l| l.trim().strip_prefix("run/main_scene="))
            .map(|s| s.trim_matches('"').to_string())
            .unwrap_or_else(|| "res://Main.tscn".into());
        let csharp =
            std::fs::read_dir(dir).map(|rd| rd.flatten().any(|e| e.path().extension().is_some_and(|x| x == "csproj"))).unwrap_or(false);
        let mut steps = vec![];
        if csharp {
            steps.push("\"dotnet build\"".to_string());
        }
        steps.push("{ name = \"import\", cmd = \"godot --headless --import\" }".into());
        out.push_str(&format!(
            "[task.{id}]\ntags = [\"games\"]\nheavy = true\nsteps = [{}]\nrun = \"godot --path . {scene}\"\nerrors = [{}\"godot\"]\n\n[task.{id}.retry]\nstep = {}\non = \"signal\"\nattempts = 3\n\n[[task.{id}.watch]]\nmatch = '^(USER )?(SCRIPT )?ERROR:'\ntitle = \"runtime error\"\nurgency = \"critical\"\n",
            steps.join(", "),
            if csharp { "\"csharp\", " } else { "" },
            steps.len()
        ));
        return out;
    }
    if dir.join("Cargo.toml").exists() {
        let bin = read(&dir.join("Cargo.toml")).contains("[[bin]]") || dir.join("src/main.rs").exists();
        out.push_str(&format!("[task.{id}]\nheavy = true\nsteps = [\"cargo build\"]\n"));
        if bin {
            out.push_str("run = \"cargo run -q\"\n");
        }
        out.push_str(&format!("errors = [\"rust\"]\n\n[task.{id}-test]\nlabel = \"{id} tests\"\nheavy = true\nsteps = [\"cargo test\"]\nerrors = [\"rust\"]\n"));
        return out;
    }
    let pkg = dir.join("package.json");
    if pkg.exists() {
        let v: serde_json::Value = serde_json::from_str(&read(&pkg)).unwrap_or_default();
        let runner = if dir.join("bun.lockb").exists() || dir.join("bun.lock").exists() {
            "bun run"
        } else if dir.join("pnpm-lock.yaml").exists() {
            "pnpm run"
        } else if dir.join("yarn.lock").exists() {
            "yarn"
        } else {
            "npm run"
        };
        let scripts: Vec<String> = v.get("scripts").and_then(|s| s.as_object()).map(|o| o.keys().cloned().collect()).unwrap_or_default();
        if scripts.is_empty() {
            out.push_str(&format!("[task.{id}]\nsteps = [\"{runner} build\"]\n"));
        }
        for s in scripts.iter().take(8) {
            let safe: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
            let long = matches!(s.as_str(), "dev" | "start" | "serve" | "watch" | "preview");
            let key = if long { "run" } else { "steps" };
            let val = if long { format!("\"{runner} {s}\"") } else { format!("[\"{runner} {s}\"]") };
            out.push_str(&format!("[task.{id}-{safe}]\nlabel = \"{id} {s}\"\n{key} = {val}\nerrors = [\"typescript\", \"generic\"]\n\n"));
        }
        return out;
    }
    if dir.join("Makefile").exists() || dir.join("makefile").exists() {
        let mk = read(&dir.join("Makefile"));
        let targets: Vec<&str> = mk
            .lines()
            .filter_map(|l| {
                let (t, _) = l.split_once(':')?;
                (!t.is_empty() && !t.starts_with(['.', '\t', '#', ' ']) && !t.contains(['$', '=', '%', ' '])).then_some(t)
            })
            .take(6)
            .collect();
        for t in if targets.is_empty() { vec!["all"] } else { targets } {
            out.push_str(&format!("[task.{id}-{t}]\nlabel = \"{id} {t}\"\nsteps = [\"make {t}\"]\n\n"));
        }
        return out;
    }
    out.push_str(&format!("[task.{id}]\nsteps = [\"./build.sh\"]\n# run = \"./run.sh\"\n"));
    out
}

/// `yard history [id] [--json]`: the episode feed in the terminal.
pub fn history(rest: &[String]) -> Result<i32> {
    let json = rest.iter().any(|a| a == "--json");
    let id = rest.iter().find(|a| !a.starts_with("--")).cloned();
    let r = send(Request::History { id: id.clone(), limit: None })?;
    let h = r.history.ok_or_else(|| anyhow!("the daemon sent no history"))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&h)?);
        return Ok(0);
    }
    let p = Paint::new();
    if h.records.is_empty() {
        println!("no runs recorded yet{}", id.map(|i| format!(" for {i}")).unwrap_or_default());
        return Ok(0);
    }
    use yard_core::history::Lamp;
    for day in h.days.iter().take(7) {
        println!("{}", p.c("1", &day.label.to_lowercase()));
        for e in &day.episodes {
            let lamp = match e.lamp {
                Lamp::Go => p.c("32", "●"),
                Lamp::Stop => p.c("31", "●"),
                Lamp::Fix => format!("{}{}", p.c("31", "●"), p.c("32", "●")),
                Lamp::Caution => p.c("33", "●"),
                Lamp::Missed => p.c("35", "▲"),
                Lamp::Frost => p.c("36", "●"),
            };
            let chip = e.chip.as_ref().map(|(t, k)| {
                let code = match k.as_str() {
                    "bad" => "31",
                    "ok" => "32",
                    _ => "33",
                };
                format!(" {}", p.c(code, &format!("({t})")))
            });
            let who = if id.is_some() { String::new() } else { format!("{:14} ", e.who) };
            println!("  {lamp:<2} {who}{}{} {}", e.what, chip.unwrap_or_default(), p.c("90", &format!("· {} · {}", e.sub, e.when)));
        }
    }
    let w = &h.week;
    let mut parts = vec![format!("{} building", duration(w.building_secs)), format!("{} on the main line", duration(w.waiting_secs))];
    if let Some((t, n)) = &w.flakiest {
        parts.push(format!("flakiest: {t} ({n} retries)"));
    }
    if let Some((t, g)) = &w.slower {
        parts.push(format!("{t} +{:.0}% slower", g * 100.0));
    }
    println!("\n{} {}", p.c("1", "this week"), parts.join(" · "));
    Ok(0)
}

fn sparkline(values: &[u32]) -> String {
    let max = values.iter().copied().max().unwrap_or(0).max(1) as f64;
    let bars = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    values.iter().map(|v| if *v == 0 { ' ' } else { bars[((*v as f64 / max) * 7.0).round() as usize] }).collect()
}

fn lamp_dot(p: &Paint, lamp: yard_core::inspect::Lamp) -> String {
    use yard_core::inspect::Lamp;
    match lamp {
        Lamp::Act => p.c("31", "●"),
        Lamp::Tidy => p.c("33", "●"),
        Lamp::Clear => p.c("32", "●"),
        Lamp::Quiet => p.c("90", "●"),
    }
}

/// `yard inspect`: the Inspection tab in the terminal.
pub fn inspect(rest: &[String]) -> Result<i32> {
    use yard_core::inspect::{ActionKind, InspectionData, Severity};
    let mut json = false;
    let mut tags: Vec<String> = vec![];
    let mut which: Option<String> = None;
    let mut action: Option<ActionKind> = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json = true,
            "--refresh" => {
                let r = send(Request::InspectRefresh)?;
                print_reply(&r);
                return Ok(0);
            }
            "--tag" | "-t" => tags.push(it.next().ok_or_else(|| anyhow!("--tag needs a tag"))?.clone()),
            "--remove-worktrees" => action = Some(ActionKind::RemoveWorktrees),
            "--delete-branches" => action = Some(ActionKind::DeleteBranches),
            s if s.starts_with('-') => bail!("unknown option \"{s}\""),
            s if which.is_none() => which = Some(s.to_string()),
            s => bail!("unexpected argument \"{s}\""),
        }
    }
    let fetch = |which: &Option<String>| -> Result<InspectionData> {
        let req = match which {
            Some(w) => Request::Inspect { dir: w.clone() },
            None => Request::Inspection,
        };
        let r = send(req)?;
        r.inspection.map(|b| *b).ok_or_else(|| anyhow!("the daemon sent no inspection"))
    };
    // The first read after the daemon starts takes a few seconds.
    let start = Instant::now();
    let mut d = fetch(&which)?;
    while d.repos.is_empty() && d.scanning && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(400));
        d = fetch(&which)?;
    }
    if let Some(kind) = action {
        let Some(repo) = d.repos.first().filter(|_| which.is_some()) else { bail!("name one repo to act on") };
        let r = send(Request::InspectAct { dir: repo.dir.clone(), action: kind })?;
        print_reply(&r);
        return Ok(0);
    }
    d.repos.retain(|r| tags.iter().all(|t| r.tags.iter().any(|g| g.eq_ignore_ascii_case(t))));
    if json {
        println!("{}", serde_json::to_string_pretty(&d)?);
        return Ok(0);
    }
    let p = Paint::new();
    let now = yard_core::model::now();
    if which.is_some() {
        for r in &d.repos {
            println!("{} {}  {}", lamp_dot(&p, r.lamp), p.c("1", &r.name), p.c("90", &r.dir));
            println!("  {}", r.sub);
            if !r.tags.is_empty() {
                println!("  {}", p.c("35", &r.tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" ")));
            }
            for f in &r.findings {
                let code = match f.severity {
                    Severity::Act => "31",
                    Severity::Tidy => "33",
                    _ => "90",
                };
                println!("  {} {}", p.c(code, &format!("{:<5}", f.severity.as_str())), f.text);
            }
            for w in &r.status.worktrees {
                let state = format!(
                    "{}{}{}",
                    w.branch.as_deref().unwrap_or("detached"),
                    if w.merged { ", merged" } else { "" },
                    if w.dirty > 0 { format!(", {} uncommitted", w.dirty) } else { ", clean".into() }
                );
                println!("  {} {} ({state})", p.c("90", "worktree"), w.path);
            }
            if let Some(sig) = &r.signals {
                if !sig.hotspots.is_empty() {
                    println!("\n  {}", p.c("1", "hotspots · changes · fixes"));
                    for h in &sig.hotspots {
                        println!("  {:>5} {:>5}  {}", h.changes, p.c("33", &format!("{:>5}", h.fixes)), h.file);
                    }
                }
                let vals: Vec<u32> = sig.months.iter().map(|m| m.commits).collect();
                let first = sig.months.first().map(|m| m.label.as_str()).unwrap_or("");
                println!(
                    "\n  {} {}  {}",
                    p.c("1", "rhythm"),
                    sparkline(&vals),
                    p.c("90", &format!("since {first}, {} in the window", sig.commits))
                );
                let humans: Vec<_> = sig.authors.iter().filter(|a| !a.bot).collect();
                if humans.len() > 1 || sig.authors.iter().any(|a| !a.me && r.mine) {
                    let total: u32 = sig.authors.iter().map(|a| a.commits).sum::<u32>().max(1);
                    println!("\n  {}", p.c("1", "people"));
                    for a in sig.authors.iter().take(8) {
                        let mark = if a.bot && !a.name.ends_with("[bot]") {
                            " [bot]"
                        } else if a.me {
                            " (you)"
                        } else {
                            ""
                        };
                        println!(
                            "  {:>5}  {:>3}%  {}{}  {}",
                            a.commits,
                            a.commits * 100 / total,
                            a.name,
                            mark,
                            p.c("90", &format!("{} in 6 months, last {}", a.recent, ago(now - a.last)))
                        );
                    }
                }
                if !sig.firefights.is_empty() {
                    println!("\n  {} {}", p.c("1", "firefighting"), sig.firefights.len());
                    for f in sig.firefights.iter().take(5) {
                        println!("  {}", p.c("90", f));
                    }
                }
                if !sig.output.is_empty() {
                    let parts: Vec<String> = sig.output.iter().map(|o| format!("{} {}", o.dir, yard_core::size::human(o.bytes))).collect();
                    println!("\n  {} {}", p.c("1", "build output"), parts.join(" · "));
                }
            }
            for a in &r.actions {
                let flag = match a.kind {
                    ActionKind::RemoveWorktrees => "--remove-worktrees",
                    ActionKind::DeleteBranches => "--delete-branches",
                };
                println!("\n  {} yard inspect {} {flag}", p.c("36", &a.label), r.name);
            }
        }
        return Ok(0);
    }
    let mut group = None;
    for r in &d.repos {
        if group.as_ref() != Some(&r.group) {
            group = Some(r.group.clone());
            if !r.group.is_empty() {
                println!("{}", p.c("1", &r.group));
            }
        }
        println!("  {} {:<30} {}  {}", lamp_dot(&p, r.lamp), r.name, r.headline, p.c("90", &format!("· {}", r.sub)));
    }
    let act = d.repos.iter().filter(|r| r.lamp == yard_core::inspect::Lamp::Act).count();
    let tidy = d.repos.iter().filter(|r| r.lamp == yard_core::inspect::Lamp::Tidy).count();
    let more = if d.scanning { " · still reading history" } else { "" };
    println!("\n{} repos · {act} to act on · {tidy} to tidy{more}", d.repos.len());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn an_environment_that_is_not_text_is_left_out() {
        use std::os::unix::ffi::OsStringExt;
        let v = |k: &str, b: &[u8]| (k.into(), std::ffi::OsString::from_vec(b.to_vec()));
        let env = caller_env([v("A", b"1"), v("BAD", b"\xff"), v("BASH_FUNC_f%%", b"() { :; }")].into_iter());
        assert_eq!(env.keys().collect::<Vec<_>>(), ["A", "BASH_FUNC_f%%"]);
    }

    #[test]
    fn a_place_says_how_it_got_there_on_stderr() {
        let path = std::env::temp_dir().join(format!("yard-sections-{}.log", std::process::id()));
        let log = "===== switchyard · r · make test · now =====\n===== sync =====\n12 files\n===== image =====\nyard/r:1 is there\n\
                   ===== step 3/4: make test =====\nok 1\n===== output =====\nwork brought back\n===== build ok · 3s =====\n";
        std::fs::write(&path, log).unwrap();
        let (mut out, mut err, mut aside) = (vec![], vec![], false);
        copy_new(&path, 0, &mut out, &mut err, &mut aside, true);
        assert_eq!(String::from_utf8(out).unwrap(), "ok 1\n");
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "===== sync =====\n12 files\n===== image =====\nyard/r:1 is there\n===== output =====\nwork brought back\n"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_log_is_bytes_not_text() {
        assert_eq!(last_lines(b"a\n\xff\xfe\nc\n", Some(2)), b"\xff\xfe\nc\n");
        assert_eq!(last_lines(b"a\nb", Some(1)), b"b");
        assert_eq!(last_lines(b"a\nb\n", Some(9)), b"a\nb\n");
        assert_eq!(last_lines(b"a\nb\n", Some(0)), b"");
        assert_eq!(last_lines(b"a\xff", None), b"a\xff");
    }

    #[test]
    fn scaffolds_godot_and_cargo() {
        let d = std::env::temp_dir().join(format!("yard-scaffold-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        std::fs::write(d.join("project.godot"), "[application]\nrun/main_scene=\"res://Boot.tscn\"\n").unwrap();
        std::fs::write(d.join("Game.csproj"), "").unwrap();
        let s = scaffold(&d, "game");
        assert!(s.contains("res://Boot.tscn"));
        assert!(s.contains("dotnet build"));
        let mut p = vec![];
        let tasks = yard_core::manifest::parse_manifest(&s, &d.join(".yard.toml"), yard_core::manifest::Origin::Repo, &d, &mut p);
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(tasks[0].retry.as_ref().unwrap().step, Some(2));
        let _ = std::fs::remove_dir_all(&d);
        let d = std::env::temp_dir().join(format!("yard-scaffold-c-{}", std::process::id()));
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        std::fs::write(d.join("src/main.rs"), "").unwrap();
        let s = scaffold(&d, "x");
        let tasks = yard_core::manifest::parse_manifest(&s, &d.join(".yard.toml"), yard_core::manifest::Origin::Repo, &d, &mut p);
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(tasks.len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sparkline_scales() {
        assert_eq!(sparkline(&[0, 1, 8]), " ▂█");
    }

    #[test]
    fn durations_render() {
        assert_eq!(duration(65.0), "1m 5s");
    }
}
