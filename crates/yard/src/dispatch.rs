//! An exec sent to a place: the runner on the machine that asks. The place
//! is a peer, reached over its attended link (one SSH session for the whole
//! run while nothing drops): the tree goes over as files the peer lacks
//! (`serve_stage`, `serve_put`), the peer takes the job (`serve_exec`) and
//! runs it in its own served lane, and this runner asks after it
//! (`serve_poll`), copying its log into the run's log here, until it ends.
//! Then what it left comes back (`serve_collect`) and the peer may let it go
//! (`serve_release`). A link that drops is dialed again; the run goes on
//! there meanwhile, and its output waits for the next link. See "A run on a
//! place" in docs/design.md; the peer's side is [`crate::remote`] and
//! [`crate::stage`].

use crate::spec::{PeerDial, RemoteSpec, RunSpec};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use yard_core::protocol::{request, Reply, Request};
use yard_core::serve::{b64, rel_ok, unb64, ChunkLine, FileEntry, LinkVerb, ServeJob, CHUNK};

/// How long a run there may be out of reach before it counts as lost here.
/// A night's sleep or a grant that lapsed is shorter; the run goes on there
/// all the same, and what it leaves waits there for a week.
const LOST_AFTER: Duration = Duration::from_secs(24 * 3600);
/// How long a stopped run waits to reach the place to say so before it ends
/// here without it.
const STOP_REACH: Duration = Duration::from_secs(30);
/// How often a run there is asked after while its log is quiet: this once it
/// has been in its phase for 2 seconds, and more often before (see [`nap`]).
const POLL: Duration = Duration::from_millis(500);

/// How long to wait before asking after a run that has been in its phase for
/// `t`: a quarter of that, so a short one is not kept waiting for its end.
fn nap(t: Duration) -> Duration {
    (t / 4).clamp(Duration::from_millis(25), POLL)
}
/// How long a place may keep a job queued, judging itself full, before a
/// job with another lane is taken back from it for that lane.
pub(crate) const HELD_AFTER: Duration = Duration::from_secs(120);
/// How the reason a run was taken back from its place starts: the daemon
/// counts that place full a while, not down.
pub(crate) const HELD: &str = "kept it queued";
/// How long an answer may take: a big tree is linked file by file.
const ANSWER: Duration = Duration::from_secs(300);
/// How long an initial `ping` handshake on a freshly dialed attended link may
/// take before the place counts as down.
const HANDSHAKE: Duration = Duration::from_secs(30);
/// How long a single write into the SSH pipe may block before the place counts
/// as wedged.
const SEND_WAIT: Duration = Duration::from_secs(60);
/// How often blocked link reads and writes check the stop file.
const STOP_POLL: Duration = Duration::from_millis(200);

/// What the runner has done so far, for a runner that picks the run up again.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    stage: Option<String>,
    /// The run there, once it took the job.
    run: Option<u64>,
    /// How much of its log is copied here.
    offset: u64,
    step: Option<usize>,
}

/// Why a stage did not go on.
enum Stop {
    /// The place could not be reached or would not take it: nothing ran, the
    /// run may go elsewhere.
    Down(String),
    /// It failed with this code.
    Code(i32),
    /// Stopped from the board or the CLI.
    Stopped,
    /// The place may have it, and could not be asked again in a day.
    Lost(String),
    /// The place kept it queued and gave it back: nothing ran, the run goes
    /// to its next lane.
    Held(String),
}

enum LinkErr {
    Stopped,
    Fail(String),
}

/// One attended link to the place's peer.
struct Link {
    child: Child,
    write_tx: Sender<(Vec<u8>, SyncSender<bool>)>,
    lines: Receiver<String>,
    said: Arc<Mutex<Vec<String>>>,
}

impl Link {
    fn dial(d: &PeerDial) -> Result<Link, String> {
        let mut cmd = crate::daemon::link_command(&d.attended, &d.host, &d.yard, true);
        // Own process group so Drop kills broker, wrapper, ssh-agent, and ssh together.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let child = cmd.spawn().map_err(|e| format!("could not run {}: {e}", d.attended.first().map(String::as_str).unwrap_or("ssh")))?;
        Link::wrap(child)
    }

    fn wrap(mut child: Child) -> Result<Link, String> {
        let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err("no pipes to ssh".into());
        };
        let (write_tx, write_rx) = channel::<(Vec<u8>, SyncSender<bool>)>();
        std::thread::spawn(move || {
            for (bytes, done) in write_rx {
                let ok = stdin.write_all(&bytes).and_then(|()| stdin.flush()).is_ok();
                let _ = done.send(ok);
                if !ok {
                    break;
                }
            }
        });
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for l in BufReader::new(stdout).lines() {
                let Ok(l) = l else { break };
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        let said = Arc::new(Mutex::new(vec![]));
        let s = said.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Ok(mut s) = s.lock() {
                    s.push(l);
                }
            }
        });
        Ok(Link { child, write_tx, lines, said })
    }

    /// Why the link is gone: what ssh or broker said ("no_grant:
    /// YARD_SSH_KEY"), else how it ended.
    fn why(&mut self) -> String {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(2) && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(50));
        let said = self.said.lock().map(|s| s.clone()).unwrap_or_default();
        match said.iter().map(|l| l.trim()).find(|l| !l.is_empty()) {
            Some(l) => crate::remote::plain(l),
            None => match self.child.try_wait() {
                Ok(Some(s)) => format!("the attended link ended (exit {})", crate::runner::code_of(s)),
                _ => "the attended link gave no answer".into(),
            },
        }
    }

    fn send_for<T: Serialize>(&mut self, v: &T, wait: Duration, stop: Option<&Path>) -> Result<(), LinkErr> {
        if stop.is_some_and(Path::exists) {
            return Err(LinkErr::Stopped);
        }
        let mut bytes = serde_json::to_vec(v).unwrap_or_default();
        bytes.push(b'\n');
        let (tx, rx) = sync_channel(1);
        if self.write_tx.send((bytes, tx)).is_err() {
            return Err(LinkErr::Fail(self.why()));
        }
        let deadline = Instant::now() + wait;
        loop {
            if stop.is_some_and(Path::exists) {
                return Err(LinkErr::Stopped);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(LinkErr::Fail("the place stopped reading".into()));
            }
            match rx.recv_timeout(rem.min(STOP_POLL)) {
                Ok(true) => return Ok(()),
                Ok(false) | Err(RecvTimeoutError::Disconnected) => return Err(LinkErr::Fail(self.why())),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// The next line it says.
    fn line(&mut self, wait: Duration, stop: Option<&Path>) -> Result<String, LinkErr> {
        let deadline = Instant::now() + wait;
        loop {
            if stop.is_some_and(Path::exists) {
                return Err(LinkErr::Stopped);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(LinkErr::Fail("the place gave no answer".into()));
            }
            match self.lines.recv_timeout(rem.min(STOP_POLL)) {
                Ok(l) if l.trim().is_empty() => continue,
                Ok(l) => return Ok(l),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(LinkErr::Fail(self.why())),
            }
        }
    }

    /// The answer to what was just asked. Err when the link failed or stopped;
    /// an answer that says no is still an answer.
    fn answer(&mut self, wait: Duration, stop: Option<&Path>) -> Result<Reply, LinkErr> {
        let l = self.line(wait, stop)?;
        let a = serde_json::from_str(&l).map_err(|e| LinkErr::Fail(format!("it answered something else ({e})")))?;
        no_daemon(a).map_err(LinkErr::Fail)
    }

    fn ask_for<T: Serialize>(&mut self, v: &T, wait: Duration, stop: Option<&Path>) -> Result<Reply, LinkErr> {
        let began = Instant::now();
        self.send_for(v, wait.min(SEND_WAIT), stop)?;
        self.answer(wait.saturating_sub(began.elapsed()), stop)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            // Kill the whole process group (broker, wrapper, ssh-agent, ssh) so
            // any blocked writer thread unblocks immediately with EPIPE.
            libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An answer from the link while the place's daemon is away (restarting):
/// Err, as if the link had dropped, so it is dialed again rather than taken
/// for the place's word on the run.
fn no_daemon(a: Reply) -> Result<Reply, String> {
    match a.error.as_deref() {
        Some(e) if !a.ok && e.starts_with(crate::link::NO_DAEMON) => Err(e.to_string()),
        _ => Ok(a),
    }
}

/// What a peer from before execs went over links says to them.
fn too_old(e: &str) -> bool {
    e.starts_with("bad request") || e.contains("may not ask that")
}

/// The link to the place, dialed again as often as it drops, for as long as
/// the run there may be out of reach.
struct Reach<'a> {
    d: &'a PeerDial,
    place: &'a str,
    link: Option<Link>,
    lost: Option<Instant>,
    wait: Duration,
    said: Option<String>,
}

impl<'a> Reach<'a> {
    fn new(d: &'a PeerDial, place: &'a str) -> Reach<'a> {
        Reach { d, place, link: None, lost: None, wait: Duration::from_secs(5), said: None }
    }

    /// Asks over the link, dialing it first when there is none.
    fn ask<T: Serialize>(&mut self, v: &T, wait: Duration) -> Result<Reply, String> {
        match self.ask_stop(v, wait, None) {
            Ok(r) => Ok(r),
            Err(LinkErr::Fail(e)) => Err(e),
            Err(LinkErr::Stopped) => Err("stopped".into()),
        }
    }

    /// Asks over the link, aborting promptly when `stop` appears.
    fn ask_stop<T: Serialize>(&mut self, v: &T, wait: Duration, stop: Option<&Path>) -> Result<Reply, LinkErr> {
        if stop.is_some_and(Path::exists) {
            return Err(LinkErr::Stopped);
        }
        if self.link.is_none() {
            self.link = Some(Link::dial(self.d).map_err(LinkErr::Fail)?);
        }
        let Some(l) = self.link.as_mut() else { return Err(LinkErr::Fail("no link".into())) };
        let r = l.ask_for(v, wait, stop);
        if r.is_err() {
            self.link = None;
        } else {
            self.lost = None;
            self.wait = Duration::from_secs(5);
        }
        r
    }

    /// The link failed: waits to try again, or says the run is lost (or,
    /// stopped, ends here without the place's word).
    fn lost(&mut self, why: String, log: &mut File, stop: &Path) -> Result<(), Stop> {
        self.link = None;
        let since = *self.lost.get_or_insert_with(Instant::now);
        if since.elapsed() > LOST_AFTER {
            return Err(Stop::Down(why));
        }
        if stop.exists() && since.elapsed() > STOP_REACH {
            let _ = writeln!(log, "switchyard: stopped here; on {} it goes on until it ends, and what it leaves waits there", self.place);
            return Err(Stop::Stopped);
        }
        if self.said.as_deref() != Some(why.as_str()) {
            let _ = writeln!(log, "switchyard: lost {} ({why}), trying again", self.place);
            let _ = log.flush();
            self.said = Some(why);
        }
        let until = Instant::now() + self.wait;
        while Instant::now() < until && !(stop.exists() && since.elapsed() > STOP_REACH) {
            std::thread::sleep(Duration::from_millis(200));
        }
        self.wait = (self.wait * 2).min(Duration::from_secs(60));
        Ok(())
    }
}

/// Runs the exec on its place: sync, image and command there, output.
pub fn run(spec: &RunSpec, r: &RemoteSpec, path: &str) -> Result<i32> {
    let Some(d) = r.peer.clone() else { anyhow::bail!("a run on a place with no peer to send it to") };
    let mut log = crate::runner::open_log(spec)?;
    let stop = Path::new(path).with_file_name(format!("{}.stop", spec.run));
    let state_file = spec.scratch.join("remote.json");
    let mut state: State = std::fs::read_to_string(&state_file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let step = spec.steps.first().cloned();
    let argv = step.and_then(|s| s.argv).unwrap_or_default();
    let total = if r.outputs.is_empty() { 3 } else { 4 };
    let started = Instant::now();
    let progress = |index: usize, name: &str| {
        let _ = request(&Request::Progress { run: spec.run, index, total, name: name.into(), attempt: 1 });
    };
    let save = |state: &State| {
        let _ = std::fs::write(&state_file, serde_json::to_string(state).unwrap_or_default());
    };
    let end = |log: &mut File, code: i32, oom: bool, step: usize| -> Result<i32> {
        let _ = std::fs::remove_file(&state_file);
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
        let _ = std::fs::remove_file(&state_file);
        if why.starts_with(HELD) {
            writeln!(log, "switchyard: {} {why}, taken back for the next lane", r.place)?;
        } else {
            writeln!(log, "switchyard: {} {}: {why}", r.place, if again { "down" } else { "lost" })?;
        }
        log.flush()?;
        Ok(crate::runner::finish(spec, path, "build", if again { 0 } else { 1 }, false, Some((why, again))))
    };
    let mut reach = Reach::new(&d, &r.place);

    let run = match state.run {
        Some(run) => {
            writeln!(log, "switchyard: following run {run} on {} again", r.place)?;
            run
        }
        None => {
            writeln!(log, "===== sync =====")?;
            log.flush()?;
            progress(1, "sync");
            match send(spec, r, &d, &argv, &mut reach, &mut log, &stop) {
                Ok((stage, run)) => {
                    state.stage = Some(stage);
                    state.run = Some(run);
                    save(&state);
                    run
                }
                Err(Stop::Down(why) | Stop::Held(why)) => return down(&mut log, &why, true),
                Err(Stop::Lost(why)) => return down(&mut log, &why, false),
                Err(Stop::Code(c)) => return end(&mut log, c, false, 1),
                Err(Stop::Stopped) => return end(&mut log, 143, false, 1),
            }
        }
    };
    let stage = state.stage.clone().unwrap_or_default();

    let (mut code, oom) = match follow(spec.run, r, run, &mut reach, &mut log, &stop, &mut state, &save, &progress) {
        Ok(x) => x,
        Err(Stop::Down(why) | Stop::Lost(why)) => return down(&mut log, &why, false),
        Err(Stop::Held(why)) => return down(&mut log, &why, true),
        Err(Stop::Code(c)) => (c, false),
        Err(Stop::Stopped) => return end(&mut log, 143, false, 3),
    };
    let mut last = 3;
    if !r.outputs.is_empty() {
        writeln!(log, "===== output =====")?;
        log.flush()?;
        progress(4, "output");
        last = 4;
        loop {
            match collect(r, &stage, &mut reach, &log) {
                Ok(Ok(())) => break,
                Ok(Err(why)) => {
                    writeln!(log, "switchyard: could not bring the output back: {why}")?;
                    if code == 0 {
                        code = 1;
                    }
                    break;
                }
                Err(why) => match reach.lost(why, &mut log, &stop) {
                    Ok(()) => continue,
                    Err(Stop::Down(why)) => return down(&mut log, &why, false),
                    Err(_) => break,
                },
            }
        }
    }
    // What it left may go now; if this does not reach it, it goes in a week.
    let _ = reach.ask(&LinkVerb::ServeRelease { stage }, Duration::from_secs(30));
    end(&mut log, code, oom, if code == 0 { last } else { 3 })
}

/// The files of the tree and its `also` folders as the place stages them, and
/// where each is here. The tree's own come first, sorted.
struct Tree {
    files: Vec<FileEntry>,
    from: Vec<PathBuf>,
}

impl Tree {
    /// Whether a file still is what it was when it was listed.
    fn as_listed(&self, i: usize) -> bool {
        let (Some(f), Some(p)) = (self.files.get(i), self.from.get(i)) else { return false };
        f.link.is_some()
            || std::fs::symlink_metadata(p)
                .is_ok_and(|m| m.len() == f.size && crate::stage::mtime_ns(&m) == f.mtime && crate::stage::mode(&m) == f.mode)
    }
}

fn entries(r: &RemoteSpec) -> Result<Tree, String> {
    let raw_files = tree_files(&r.root)?;
    let mut out = Vec::with_capacity(raw_files.len());
    let mut from = Vec::with_capacity(raw_files.len());
    let mut push_meta = |p: PathBuf, m: std::fs::Metadata, to: String| {
        let link =
            m.file_type().is_symlink().then(|| std::fs::read_link(&p).map(|t| t.to_string_lossy().replace('\\', "/")).unwrap_or_default());
        out.push(FileEntry {
            path: to,
            size: if link.is_some() { 0 } else { m.len() },
            mtime: crate::stage::mtime_ns(&m),
            mode: crate::stage::mode(&m),
            link,
        });
        from.push(p);
    };
    for (f, m) in raw_files {
        let p = r.root.join(&f);
        push_meta(p, m, format!("src/{f}"));
    }
    for (here, name, _) in alsos(&r.root, &r.also) {
        for f in also_files(&here)? {
            let p = here.join(&f);
            if let Ok(m) = std::fs::symlink_metadata(&p) {
                push_meta(p, m, format!("also/{name}/{f}"));
            }
        }
    }
    Ok(Tree { files: out, from })
}

/// Sends the tree and hands the job over: the stage it is in and the run
/// there.
#[allow(clippy::too_many_arguments)]
fn send(
    spec: &RunSpec,
    r: &RemoteSpec,
    d: &PeerDial,
    argv: &[String],
    reach: &mut Reach,
    log: &mut File,
    stop: &Path,
) -> Result<(String, u64), Stop> {
    if stop.exists() {
        return Err(Stop::Stopped);
    }
    let failed = |log: &mut File, e: String| {
        let _ = writeln!(log, "switchyard: {e}");
        Stop::Code(1)
    };
    // A file that goes or changes while the tree is sent (an editor's, another
    // agent's): sent again as it is then.
    let mut tries = 0;
    let (stage, tag) = loop {
        tries += 1;
        let files = entries(r).map_err(|e| failed(log, e))?;
        match send_tree(r, &files, tries < TREE_TRIES, reach, log, stop)? {
            Ok(sent) => break sent,
            Err(why) => {
                let _ = writeln!(log, "switchyard: {why} while the tree was sent, sending it again");
            }
        }
    };
    // The caller's variables the job gets: those `[remote].env` names, and
    // Switchyard's own (the place sets its own run's).
    let env = std::env::vars()
        .filter(|(k, _)| (k.starts_with("YARD_") && !matches!(k.as_str(), "YARD_SCRATCH" | "YARD_LOG")) || r.env.contains(k))
        .collect();
    let job = ServeJob {
        stage: stage.clone(),
        from: d.from.clone(),
        place: r.place.clone(),
        from_owner: r.owner.clone(),
        from_run: spec.run,
        repo: r.repo.clone(),
        argv: argv.to_vec(),
        env,
        mem: r.mem,
        image: r.image.replace('\\', "/"),
        tag,
        rel: r.rel.clone(),
        outputs: r.outputs.clone(),
        caches: r.caches.clone(),
        cache_key: r.cache_key.clone(),
        also: r.also.clone(),
        volumes: r.volumes.iter().map(|(v, _)| v.clone()).collect(),
        gpu: r.gpu,
    };
    let Some(link) = reach.link.as_mut() else { return Err(Stop::Down("no link".into())) };
    let began = Instant::now();
    let a = match link.send_for(&Request::ServeExec { job: Box::new(job) }, SEND_WAIT, Some(stop)) {
        Ok(()) => match link.answer(ANSWER.saturating_sub(began.elapsed()), Some(stop)) {
            Ok(a) => a,
            Err(LinkErr::Stopped) => {
                reach.link = None;
                return taken(reach, &stage, "stopped while handing over".into(), log, stop);
            }
            // It may have taken the job before the link went: to go on elsewhere
            // now would run the command twice.
            Err(LinkErr::Fail(why)) => {
                reach.link = None;
                return taken(reach, &stage, why, log, stop);
            }
        },
        // Nothing was handed over when the send itself was stopped.
        Err(LinkErr::Stopped) => {
            reach.link = None;
            return Err(Stop::Stopped);
        }
        Err(LinkErr::Fail(why)) => {
            reach.link = None;
            return taken(reach, &stage, why, log, stop);
        }
    };
    match (a.ok, a.run) {
        (true, Some(run)) => {
            let _ = writeln!(log, "{} took it as {} (run {run})", r.place, a.task.unwrap_or_default());
            Ok((stage, run))
        }
        _ => Err(Stop::Down(refused(a.error.unwrap_or_else(|| "it did not take the job".into())))),
    }
}

/// How often a tree that changes while it is sent is sent.
const TREE_TRIES: usize = 4;

/// Why a place said no, in words when it is too old to know the request.
fn refused(e: String) -> String {
    if too_old(&e) {
        format!("its Switchyard takes no execs yet ({e}): update it")
    } else {
        e
    }
}

/// Sends the tree as listed in `t`: the stage it is in there and the tag of
/// its image. The inner Err says what moved meanwhile, when it may be sent
/// again (`again`).
fn send_tree(
    r: &RemoteSpec,
    t: &Tree,
    again: bool,
    reach: &mut Reach,
    log: &mut File,
    stop: &Path,
) -> Result<Result<(String, String), String>, Stop> {
    if stop.exists() {
        return Err(Stop::Stopped);
    }
    let failed = |log: &mut File, e: String| {
        let _ = writeln!(log, "switchyard: {e}");
        Stop::Code(1)
    };
    let began = Instant::now();
    let link_err = |e: LinkErr| match e {
        LinkErr::Stopped => Stop::Stopped,
        LinkErr::Fail(w) => Stop::Down(w),
    };
    if reach.link.is_none() {
        reach.ask_stop(&Request::Ping, HANDSHAKE, Some(stop)).map_err(link_err)?;
    }
    let key = format!("{:016x}", crate::remote::fnv(format!("{}\n{}", r.owner, r.root.display()).as_bytes()));
    let a = reach.ask_stop(&LinkVerb::ServeStage { key, files: t.files.clone() }, ANSWER, Some(stop)).map_err(link_err)?;
    let (Some(stage), Some(want)) = (a.stage.clone(), a.want.clone()) else {
        return Err(Stop::Down(refused(a.error.unwrap_or_else(|| "it did not open a stage".into()))));
    };
    let Some(link) = reach.link.as_mut() else { return Err(Stop::Down("no link".into())) };
    let mut bytes = 0u64;
    let mut buf = vec![0u8; CHUNK];
    for i in &want {
        let (Some(f), Some(p)) = (t.files.get(*i), t.from.get(*i)) else { continue };
        if stop.exists() {
            return Err(Stop::Stopped);
        }
        let mut file = match File::open(p) {
            Ok(f) => f,
            Err(e) if again && e.kind() == std::io::ErrorKind::NotFound => return Ok(Err(format!("{} went", p.display()))),
            Err(e) => return Err(failed(log, format!("{}: {e}", p.display()))),
        };
        loop {
            let mut got = 0;
            while got < CHUNK {
                match file.read(&mut buf[got..]) {
                    Ok(0) => break,
                    Ok(k) => got += k,
                    Err(e) => return Err(failed(log, format!("{}: {e}", p.display()))),
                }
            }
            let end = got < CHUNK;
            bytes += got as u64;
            let put = LinkVerb::ServePut { stage: stage.clone(), path: f.path.clone(), data: b64(&buf[..got]), end };
            if let Err(e) = link.send_for(&put, SEND_WAIT, Some(stop)) {
                reach.link = None;
                return Err(link_err(e));
            }
            if end {
                break;
            }
        }
    }
    let a = match link.ask_for(&LinkVerb::ServeStaged { stage: stage.clone() }, ANSWER, Some(stop)) {
        Ok(a) => a,
        Err(e) => {
            reach.link = None;
            return Err(link_err(e));
        }
    };
    if !a.ok {
        return Err(Stop::Down(a.error.unwrap_or_else(|| "the tree did not arrive whole".into())));
    }
    // The tag names what the image is built from, which is the tree there. A
    // file that is no longer as listed may have gone in either way.
    let (mut tag, copied) = image_tag(r, t);
    let moved = copied.iter().find(|i| !t.as_listed(**i)).and_then(|i| t.files.get(*i));
    if let Some(f) = moved {
        if again {
            return Ok(Err(format!("{} changed", f.path.trim_start_matches("src/"))));
        }
        // It changes all the time: an image of its own, for this run only.
        tag = format!("{tag}-{stage}");
    }
    let _ = writeln!(
        log,
        "{} files, {} sent to {} ({}) in {:.1}s",
        t.files.len(),
        want.len(),
        r.place,
        yard_core::size::human(bytes),
        began.elapsed().as_secs_f64()
    );
    Ok(Ok((stage, tag)))
}

/// The link went before the place answered `serve_exec`: asks it, for as long
/// as a run there may be out of reach, whether it took the stage. Its run when
/// it did; Down (nothing ran) when it says it did not.
fn taken(reach: &mut Reach, stage: &str, lost: String, log: &mut File, stop: &Path) -> Result<(String, u64), Stop> {
    let mut why = lost.clone();
    loop {
        if let Err(s) = reach.lost(why, log, stop) {
            return Err(match s {
                Stop::Down(w) => Stop::Lost(w),
                s => s,
            });
        }
        match reach.ask(&Request::ServeFind { stage: stage.to_string() }, Duration::from_secs(30)) {
            Ok(a) => {
                return match a.run {
                    Some(run) => {
                        let _ = writeln!(log, "switchyard: {} had taken it (run {run})", reach.place);
                        Ok((stage.to_string(), run))
                    }
                    // Its stage goes, so a late copy of the request finds none.
                    None => {
                        // A place too old to be asked may be running in it.
                        if a.ok {
                            let _ = reach.ask(&LinkVerb::ServeRelease { stage: stage.to_string() }, Duration::from_secs(30));
                        }
                        Err(Stop::Down(lost))
                    }
                };
            }
            Err(w) => why = w,
        }
    }
}

/// Copies the log of the run there into the log here as it comes, leaving
/// out its own header and end line (this runner writes its own), until it
/// ended: its exit code, and whether it was killed for memory.
#[allow(clippy::too_many_arguments)]
fn follow(
    spec_run: u64,
    r: &RemoteSpec,
    run: u64,
    reach: &mut Reach,
    log: &mut File,
    stop: &Path,
    state: &mut State,
    save: &dyn Fn(&State),
    progress: &dyn Fn(usize, &str),
) -> Result<(i32, bool), Stop> {
    let mut partial: Vec<u8> = vec![];
    let mut asked_stop = false;
    let mut said: Option<String> = None;
    let mut saved = Instant::now();
    let mut phase = (String::new(), Instant::now());
    // Since when the place keeps it queued, and whether it was asked back.
    let mut queued: Option<Instant> = None;
    let mut asked_back = false;
    loop {
        if stop.exists() && !asked_stop {
            match reach.ask(&Request::StopRun { run }, Duration::from_secs(30)) {
                Ok(_) => {
                    asked_stop = true;
                    let _ = writeln!(log, "switchyard: stopping it on {}", r.place);
                }
                Err(why) => {
                    reach.lost(why, log, stop)?;
                    continue;
                }
            }
        }
        let a =
            match reach.ask_stop(&Request::ServePoll { run, offset: state.offset }, Duration::from_secs(60), (!asked_stop).then_some(stop))
            {
                Ok(a) => a,
                Err(LinkErr::Stopped) => continue,
                Err(LinkErr::Fail(why)) => {
                    reach.lost(why, log, stop)?;
                    continue;
                }
            };
        let Some(p) = a.served else {
            let e = a.error.unwrap_or_default();
            if asked_stop {
                return Err(Stop::Stopped);
            }
            // Its Switchyard lost it (a restart that wiped its folders): not
            // the command's own failure, and not to be run again unasked.
            return Err(Stop::Lost(format!("the run is gone from there ({e})")));
        };
        let bytes = unb64(&p.log).unwrap_or_default();
        state.offset = p.offset;
        partial.extend_from_slice(&bytes);
        let cut = partial.iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);
        let whole: Vec<u8> = partial.drain(..cut).collect();
        {
            let mut bw = std::io::BufWriter::with_capacity(16 * 1024, &mut *log);
            for (index, name) in relay(&mut bw, &whole) {
                if Some(index) != state.step {
                    state.step = Some(index);
                    progress(index, &name);
                }
            }
            let _ = bw.flush();
        }
        if p.phase != phase.0 {
            phase = (p.phase.clone(), Instant::now());
        }
        if p.phase != "building" && p.phase != "done" && p.message != said {
            if let Some(m) = &p.message {
                let _ = writeln!(log, "switchyard: on {}: {m}", r.place);
            }
            said = p.message.clone();
        }
        // A place that keeps it queued while it has another lane gives it
        // back, once: the place judged itself full after this machine judged
        // it had room. One that started it meanwhile, or that is too old to
        // be asked, keeps it.
        if p.end.is_none() && matches!(p.phase.as_str(), "queued" | "waiting") {
            let since = *queued.get_or_insert_with(Instant::now);
            if r.recall && !asked_back && !asked_stop && since.elapsed() >= HELD_AFTER {
                asked_back = true;
                let mins = (since.elapsed().as_secs_f64() / 60.0).round().max(1.0);
                let held = format!("{HELD} for {mins} min, full by its own count");
                match reach.ask(&Request::Unqueue { run }, Duration::from_secs(30)) {
                    Ok(a) if a.ok => return Err(Stop::Held(held)),
                    // A place before 0.13.1 takes the run off its queue when
                    // asked to stop it; one that started it a moment ago
                    // stops it, and it runs on the next lane all the same.
                    Ok(a) if a.error.as_deref().is_some_and(too_old) => {
                        match reach.ask(&Request::StopRun { run }, Duration::from_secs(30)) {
                            Ok(a) if a.ok => return Err(Stop::Held(held)),
                            Ok(_) => {}
                            Err(why) => {
                                reach.lost(why, log, stop)?;
                                continue;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(why) => {
                        reach.lost(why, log, stop)?;
                        continue;
                    }
                }
            }
        } else {
            queued = None;
        }
        let _ = log.flush();
        if saved.elapsed() > Duration::from_secs(5) {
            save(state);
            saved = Instant::now();
        }
        if let Some(end) = p.end {
            let mut bw = std::io::BufWriter::with_capacity(16 * 1024, &mut *log);
            let _ = relay(&mut bw, &partial);
            let _ = bw.flush();
            drop(bw);
            if !partial.is_empty() && !partial.ends_with(b"\n") {
                let _ = writeln!(log);
            }
            if end.code < 0 {
                // It never ran there: the next lane may have it.
                return Err(Stop::Held(end.message.unwrap_or_else(|| "could not start it".into())));
            }
            // Asked back, and the link went before it could say so: it never
            // ran there, or it would have a log.
            if end.stopped && asked_back && !asked_stop && state.offset == 0 {
                return Err(Stop::Held(format!("{HELD}, full by its own count")));
            }
            // Stopped there, by nobody here: this run ends the same way, not
            // as a pass or a failure of its command. Without a daemon to tell,
            // its code still says it did not finish.
            if end.stopped && !asked_stop {
                let _ = writeln!(log, "switchyard: stopped on {}", r.place);
                let _ = request(&Request::StopRun { run: spec_run });
            }
            return Ok((end.code, end.oom));
        }
        if bytes.is_empty() {
            std::thread::sleep(nap(phase.1.elapsed()));
        }
    }
}

/// Writes the lines of the run's log there into the log here, but its
/// header and end line; the steps it began, by their markers.
fn relay(log: &mut impl Write, bytes: &[u8]) -> Vec<(usize, String)> {
    let mut steps = vec![];
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let t = String::from_utf8_lossy(line);
        let t = t.trim_end();
        if t.starts_with("===== switchyard · ")
            || t.starts_with("===== build ok · ")
            || (t.starts_with("===== exit ") && t.ends_with(" ====="))
        {
            continue;
        }
        if t == "===== image =====" {
            steps.push((2, "image".to_string()));
        } else if let Some((n, name)) =
            t.strip_prefix("===== step ").and_then(|r| r.strip_suffix(" =====")).and_then(|r| r.split_once(": "))
        {
            if let Some(i) = n.split('/').next().and_then(|i| i.parse().ok()) {
                steps.push((i, name.to_string()));
            }
        }
        let _ = log.write_all(line);
    }
    steps
}

/// The output a path from the place belongs to: the widest that holds it.
fn output_of<'a>(outputs: &'a [String], path: &str) -> Option<&'a str> {
    let holds = |o: &str| path == o || path.strip_prefix(o).is_some_and(|rest| rest.starts_with('/'));
    outputs.iter().map(String::as_str).filter(|o| holds(o)).min_by_key(|o| o.len())
}

/// Whether an output that is itself a link leads to another output. What a
/// later run leaves there is written through it, so it must not lead anywhere
/// else (`out -> .git/hooks`).
fn link_stays(outputs: &[String], path: &str, target: &str) -> bool {
    if target.starts_with('/') || target.contains(['\\', ':']) {
        return false;
    }
    let mut at: Vec<&str> = path.split('/').collect();
    at.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if at.pop().is_none() {
                    return false;
                }
            }
            p => at.push(p),
        }
    }
    output_of(outputs, &at.join("/")).is_some_and(|_| at != path.split('/').collect::<Vec<_>>())
}

/// Whether the output `top` is a link a job may have left (see `link_stays`)
/// that ends up outside the other outputs all the same, by way of a link that
/// was left in one of them. Those that are such links themselves say nothing.
fn link_strays(here: &Path, outputs: &[String], top: &str) -> bool {
    let left = |o: &str| std::fs::read_link(here.join(o)).is_ok_and(|t| link_stays(outputs, o, &t.to_string_lossy().replace('\\', "/")));
    left(top)
        && !here.join(top).canonicalize().is_ok_and(|to| {
            outputs
                .iter()
                .filter(|o| output_of(outputs, o) == Some(o) && !left(o))
                .any(|o| here.join(o).canonicalize().is_ok_and(|o| to.starts_with(o)))
        })
}

/// Makes the folders above `path`, the output `top` and all below it. The way
/// to `top` may lead through a link of the user's own (`target` on another
/// disk); a link below it was left by a job, and is replaced, not followed.
fn own_dirs(here: &Path, outputs: &[String], top: &str, path: &str) -> std::io::Result<()> {
    let Some((dirs, _)) = path.rsplit_once('/') else { return Ok(()) };
    let mut at = here.join(top);
    let Some(below) = dirs.strip_prefix(top) else {
        return at.parent().map_or(Ok(()), std::fs::create_dir_all);
    };
    if link_strays(here, outputs, top) {
        std::fs::remove_file(&at)?;
    }
    std::fs::create_dir_all(&at)?;
    for part in below.split('/').filter(|p| !p.is_empty()) {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() => continue,
            Ok(_) => std::fs::remove_file(&at)?,
            Err(_) => {}
        }
        std::fs::create_dir(&at)?;
    }
    Ok(())
}

/// Brings back what the run left. Err when the link failed (to be tried
/// again); Ok(Err) when the place could not send it.
fn collect(r: &RemoteSpec, stage: &str, reach: &mut Reach, log: &File) -> Result<Result<(), String>, String> {
    let here: PathBuf = if r.rel.is_empty() { r.root.clone() } else { r.root.join(&r.rel) };
    if reach.link.is_none() {
        reach.link = Some(Link::dial(reach.d)?);
    }
    let Some(link) = reach.link.as_mut() else { return Err("no link".into()) };
    let ask = LinkVerb::ServeCollect { stage: stage.into(), rel: r.rel.clone(), outputs: r.outputs.clone() };
    if let Err(e) = link.send_for(&ask, SEND_WAIT, None) {
        reach.link = None;
        return Err(match e {
            LinkErr::Fail(w) => w,
            LinkErr::Stopped => "stopped".into(),
        });
    }
    let outputs: Vec<String> =
        r.outputs.iter().map(|o| o.replace('\\', "/").trim_start_matches("./").trim_end_matches('/').to_string()).collect();
    let mut open: Option<(String, File)> = None;
    let mut wrote = vec![];
    let mut made_dirs = std::collections::HashSet::<PathBuf>::new();
    loop {
        let line = match link.line(ANSWER, None) {
            Ok(l) => l,
            Err(e) => {
                reach.link = None;
                return Err(match e {
                    LinkErr::Fail(w) => w,
                    LinkErr::Stopped => "stopped".into(),
                });
            }
        };
        if !line.starts_with("{\"file\"") {
            let a: Reply = serde_json::from_str(&line).map_err(|e| format!("it answered something else ({e})"))?;
            let a = match no_daemon(a) {
                Ok(a) => a,
                Err(e) => {
                    reach.link = None;
                    return Err(e);
                }
            };
            if !a.ok {
                return Ok(Err(a.error.unwrap_or_default()));
            }
            if let Some(m) = a.message.filter(|m| m.starts_with(crate::stage::LEFT_OUT)) {
                let _ = writeln!(&mut &*log, "switchyard: {m}");
            }
            break;
        }
        let Ok(ChunkLine { file: c }) = serde_json::from_str::<ChunkLine>(&line) else { continue };
        let Some(top) = output_of(&outputs, &c.path).filter(|_| rel_ok(&c.path)) else {
            return Ok(Err(format!("{}: not one of the outputs asked for", c.path)));
        };
        let to = here.join(&c.path);
        if let Some(target) = c.link.as_ref().filter(|_| c.path == top) {
            if !link_stays(&outputs, &c.path, target) {
                let _ = writeln!(&mut &*log, "switchyard: {} left out: a link to {target}, which is not an output", c.path);
                continue;
            }
        }
        let r = (|| -> std::io::Result<()> {
            if let Some(parent) = to.parent() {
                if made_dirs.insert(parent.to_path_buf()) {
                    own_dirs(&here, &outputs, top, &c.path)?;
                }
            }
            if c.dir {
                return own_dirs(&here, &outputs, top, &format!("{}/", c.path));
            }
            if let Some(target) = &c.link {
                let _ = std::fs::remove_file(&to);
                // The way to a folder looked at before may lead through it.
                made_dirs.clear();
                return crate::stage::symlink(target, &to);
            }
            if open.as_ref().is_none_or(|(p, _)| *p != c.path) {
                // Never written into: it may be a link, read only, or running.
                if std::fs::symlink_metadata(&to).is_ok_and(|m| !m.is_dir()) {
                    std::fs::remove_file(&to)?;
                }
                open = Some((c.path.clone(), File::create(&to)?));
            }
            if let Some((_, f)) = open.as_mut() {
                f.write_all(&unb64(&c.data).unwrap_or_default())?;
            }
            if c.end {
                if let Some((_, f)) = open.take() {
                    set_mode(&f, c.mode);
                    let t = std::time::UNIX_EPOCH + Duration::from_nanos(c.mtime.max(0) as u64);
                    let _ = f.set_modified(t);
                }
            }
            Ok(())
        })();
        if let Err(e) = r {
            return Ok(Err(format!("{}: {e}", c.path)));
        }
        if c.end {
            let top = c.path.split('/').next().unwrap_or_default().to_string();
            if !wrote.contains(&top) {
                wrote.push(top);
            }
        }
    }
    if wrote.is_empty() {
        let _ = writeln!(&mut &*log, "nothing to bring back: {} not there", r.outputs.join(", "));
    } else {
        let _ = writeln!(&mut &*log, "{} brought back into {}", wrote.join(", "), yard_core::paths::tilde(&here));
    }
    Ok(Ok(()))
}

#[cfg(unix)]
fn set_mode(f: &File, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if mode != 0 {
        let _ = f.set_permissions(std::fs::Permissions::from_mode(mode & 0o777));
    }
}

/// Windows has no permission bits to set.
#[cfg(not(unix))]
fn set_mode(_f: &File, _mode: u32) {}

/// Each folder of `[remote].also`: where it is here, its name in the stage,
/// and where it is mounted in the container.
fn alsos(root: &Path, also: &[String]) -> Vec<(PathBuf, String, String)> {
    also.iter()
        .filter_map(|a| {
            let (name, inside) = crate::remote::also_name(a)?;
            // A worktree kept elsewhere (under the repo, in /tmp) has no
            // siblings: the folder is then where it is from the main checkout.
            Some((also_here(root, a), name, inside))
        })
        .collect()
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
                return Ok(files.into_iter().map(|(f, _)| f).collect());
            }
            let lead = format!("{prefix}/");
            return Ok(files.into_iter().filter_map(|(f, _)| f.strip_prefix(&lead).map(String::from)).collect());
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

/// The name of a repository's folder of caches on a place: its main
/// checkout's folder name and a hash of its git folder, so a clone and its
/// worktrees share one and two clones of the same name don't.
pub fn cache_key(root: &Path) -> String {
    let common = git_common(root);
    let name = if common.file_name().is_some_and(|n| n == ".git") { common.parent() } else { Some(common.as_path()) }
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().trim_end_matches(".git").to_lowercase())
        .unwrap_or_default();
    let name = crate::remote::slug(&name);
    let name = name.trim_matches(['.', '-']);
    format!("{}-{:08x}", if name.is_empty() { "repo" } else { name }, crate::remote::fnv(common.to_string_lossy().as_bytes()) as u32)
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

/// The files that make the tree: tracked ones and untracked ones git does
/// not ignore, as they are on disk now.
fn tree_files(root: &Path) -> Result<Vec<(String, std::fs::Metadata)>, String> {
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
    let mut files: Vec<(String, std::fs::Metadata)> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .filter_map(|f| {
            let name = String::from_utf8_lossy(f).to_string();
            // Deleted but not staged, and submodules: nothing to send.
            let m = root.join(&name).symlink_metadata().ok()?;
            (!m.is_dir()).then_some((name, m))
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);
    Ok(files)
}

fn fnv_update(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The image tag for this tree, from its Dockerfile and the files that one
/// copies (their names, modes and bytes), and which files of `t` those are.
fn image_tag(r: &RemoteSpec, t: &Tree) -> (String, Vec<usize>) {
    let text = std::fs::read_to_string(r.root.join(&r.image)).unwrap_or_default();
    let mut h = crate::remote::fnv(text.as_bytes());
    let sources = copied(&text);
    let mut buf = [0u8; 64 * 1024];
    let mut used = vec![];
    for (i, (entry, from)) in t.files.iter().zip(&t.from).enumerate() {
        let Some(f) = entry.path.strip_prefix("src/") else { continue };
        let wanted = sources.iter().any(|s| s.is_empty() || f == s || f.strip_prefix(s.as_str()).is_some_and(|rest| rest.starts_with('/')));
        if wanted {
            used.push(i);
            h = fnv_update(0xcbf2_9ce4_8422_2325, &h.to_le_bytes());
            h = fnv_update(h, f.as_bytes());
            h = fnv_update(h, &[0]);
            h = fnv_update(h, &entry.mode.to_le_bytes());
            if let Ok(mut file) = File::open(from) {
                loop {
                    match file.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => h = fnv_update(h, &buf[..n]),
                    }
                }
            }
        } else if f == r.image.replace('\\', "/") {
            used.push(i);
        }
    }
    // Named for the main checkout: worktrees come and go, and an image that
    // only a deleted one's name leads to is never pruned.
    let repo = main_root(&r.root)
        .filter(|_| r.root.join(".git").exists())
        .and_then(|m| m.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| r.repo.clone());
    let repo: String = repo
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' })
        .collect::<String>()
        .trim_matches(['.', '_', '-'])
        .to_string();
    (format!("yard/{}:{h:016x}", if repo.is_empty() { "repo" } else { &repo }), used)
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
            // "/" is the context's own root, as "." is.
            let src = src.trim_start_matches('/').trim_start_matches("./");
            let src = if src == "." { "" } else { src };
            let cut = src.find(['*', '?', '[']).map(|i| src[..i].rsplit_once('/').map(|(d, _)| d).unwrap_or("")).unwrap_or(src);
            out.push(cut.trim_end_matches('/').to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_whose_daemon_is_away_is_a_dropped_link() {
        // As `yard link` says it while that machine's daemon restarts.
        let away = Reply::err(format!("{}: cannot reach the Switchyard daemon", crate::link::NO_DAEMON));
        assert!(no_daemon(away).unwrap_err().contains("cannot reach"));
        // The place's own no is still its answer.
        let no = no_daemon(Reply::err("no such run")).unwrap();
        assert_eq!(no.error.as_deref(), Some("no such run"));
        assert!(no_daemon(Reply::ok()).is_ok());
    }

    #[test]
    fn what_a_dockerfile_copies() {
        let f = "FROM alpine\nCOPY requirements.txt /app/\nCOPY --from=build /out /out\nADD [\"tools/a b\", \"/t\"]\nCOPY --chown=1 src/*.py \\\n  lib/ /app/\nRUN make\n";
        assert_eq!(copied(f), ["requirements.txt", "tools/a b", "src", "lib"]);
        assert_eq!(copied("FROM x\nCOPY . /src\n"), [""]);
        // Dotfiles keep their dot: without it a change to one builds no new image.
        assert_eq!(copied("FROM x\nCOPY .cargo/config.toml ./.npmrc /src/\n"), [".cargo/config.toml", ".npmrc"]);
        assert_eq!(copied("FROM x\nCOPY / /src\n"), [""]);
    }

    #[test]
    fn a_peers_log_comes_over_without_its_header_and_end() {
        let d = std::env::temp_dir().join(format!("yard-relay-{}", std::process::id()));
        let mut f = File::create(&d).unwrap();
        let steps = relay(&mut f, b"===== switchyard \xc2\xb7 game \xc2\xb7 make (from desk) \xc2\xb7 now =====\n===== image =====\nyard/game:1 is there\n===== step 3/4: make =====\nok\n===== exit 2 \xc2\xb7 step 3 of 4 \xc2\xb7 stopped =====\n");
        drop(f);
        assert_eq!(steps, [(2, "image".to_string()), (3, "make".to_string())]);
        assert_eq!(std::fs::read_to_string(&d).unwrap(), "===== image =====\nyard/game:1 is there\n===== step 3/4: make =====\nok\n");
        let _ = std::fs::remove_file(&d);
        assert!(too_old("bad request: unknown variant `serve_stage`") && too_old("a link may not ask that"));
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

        let also = alsos(&d.join("game"), &["../db/database".into(), "data".into()]);
        assert_eq!(also.len(), 1);
        assert_eq!((also[0].1.as_str(), also[0].2.as_str()), ("db__database", "/db/database"));
        assert_eq!(also[0].0, d.join("game/../db/database"));
        // A worktree away from its siblings finds them from the main checkout.
        std::fs::create_dir_all(d.join("game/.git/worktrees/w")).unwrap();
        std::fs::write(d.join("game/.git/worktrees/w/commondir"), "../..\n").unwrap();
        let wt = d.join("away/w");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", d.join("game/.git/worktrees/w").display())).unwrap();
        let also = alsos(&wt, &["../db/database".into()]);
        assert_eq!(std::fs::canonicalize(&also[0].0).unwrap(), std::fs::canonicalize(d.join("db/database")).unwrap());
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
    fn what_comes_back_stays_in_the_outputs() {
        let outs: Vec<String> = ["out", "build/app", "latest"].map(String::from).to_vec();
        assert_eq!(output_of(&outs, "out/a/b"), Some("out"));
        assert_eq!(output_of(&outs, "build/app"), Some("build/app"));
        for p in [".git/hooks/post-checkout", "outer", "build", "build/apple"] {
            assert_eq!(output_of(&outs, p), None, "{p}");
        }
        assert!(link_stays(&outs, "latest", "out/v3") && link_stays(&outs, "latest", "./build/app"));
        for t in ["/etc", ".git/hooks", "../elsewhere", "build", "out/../.git", "latest", "."] {
            assert!(!link_stays(&outs, "latest", t), "{t}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_a_job_left_is_not_written_through_but_the_users_own_is() {
        let d = std::env::temp_dir().join(format!("yard-own-dirs-{}", std::process::id()));
        let (here, home) = (d.join("repo"), d.join("home"));
        std::fs::create_dir_all(here.join("out")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&home, here.join("out/esc")).unwrap();
        let outs: Vec<String> = ["out", "target", "a/b/c", "latest", "next"].map(String::from).to_vec();
        own_dirs(&here, &outs, "out", "out/esc/keys").unwrap();
        assert!(!here.join("out/esc").is_symlink() && here.join("out/esc").is_dir());
        // `target` kept on another disk.
        std::os::unix::fs::symlink(&home, here.join("target")).unwrap();
        own_dirs(&here, &outs, "target", "target/debug/app").unwrap();
        assert!(here.join("target").is_symlink() && home.join("debug").is_dir());
        own_dirs(&here, &outs, "a/b/c", "a/b/c").unwrap();
        assert!(here.join("a/b").is_dir() && !here.join("a/b/c").exists());
        // An output that leads to another is written through, but not when a
        // link left in that one leads on to elsewhere.
        std::fs::create_dir_all(here.join("out/v2")).unwrap();
        std::os::unix::fs::symlink("out/v2", here.join("latest")).unwrap();
        own_dirs(&here, &outs, "latest", "latest/new/x").unwrap();
        assert!(here.join("latest").is_symlink() && here.join("out/v2/new").is_dir());
        let away = d.join("away");
        std::fs::create_dir_all(&away).unwrap();
        std::os::unix::fs::symlink(&away, here.join("out/v3")).unwrap();
        for (o, to) in [("latest", "out/v3"), ("next", "latest")] {
            let _ = std::fs::remove_file(here.join(o));
            std::os::unix::fs::symlink(to, here.join(o)).unwrap();
        }
        for o in ["next", "latest"] {
            own_dirs(&here, &outs, o, &format!("{o}/keys/x")).unwrap();
            assert!(!here.join(o).is_symlink() && here.join(o).join("keys").is_dir() && !away.join("keys").exists(), "{o}");
        }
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
        let tree = || {
            let from: Vec<PathBuf> = ["docker/Dockerfile", "main.c", "req.txt"].iter().map(|f| d.join(f)).collect();
            let file = |p: &PathBuf| {
                let m = std::fs::metadata(p).unwrap();
                let path = format!("src/{}", p.strip_prefix(&d).unwrap().to_string_lossy().replace('\\', "/"));
                FileEntry { path, size: m.len(), mtime: crate::stage::mtime_ns(&m), mode: crate::stage::mode(&m), link: None }
            };
            Tree { files: from.iter().map(file).collect(), from }
        };
        let first = tree();
        let (t1, used) = image_tag(&r, &first);
        assert!(t1.starts_with("yard/my-repo:"), "{t1}");
        // Its Dockerfile and what that copies, and all of it as listed.
        assert_eq!(used, [0, 2]);
        assert!(used.iter().all(|i| first.as_listed(*i)));
        std::fs::write(d.join("main.c"), "y").unwrap();
        assert_eq!(image_tag(&r, &tree()).0, t1);
        std::fs::write(d.join("req.txt"), "longer").unwrap();
        assert_ne!(image_tag(&r, &tree()).0, t1);
        // Edited after it was listed: what was sent may be either.
        assert!(!first.as_listed(2));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let before = image_tag(&r, &tree()).0;
            std::fs::set_permissions(d.join("req.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_ne!(image_tag(&r, &tree()).0, before);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn send_for_stops_and_times_out_when_child_ignores_stdin() {
        let d = std::env::temp_dir().join(format!("yard-send-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let stop = d.join("run.stop");
        let spawn = || {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 300"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            Link::wrap(cmd.spawn().unwrap()).unwrap()
        };
        let big = serde_json::json!({ "blob": "x".repeat(256 * 1024) });

        // Stop file aborts a blocked pipe write promptly.
        let mut link = spawn();
        let stop_bg = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            let _ = std::fs::write(&stop_bg, "");
        });
        let t = Instant::now();
        let r = link.send_for(&big, Duration::from_secs(30), Some(&stop));
        assert!(matches!(r, Err(LinkErr::Stopped)));
        assert!(t.elapsed() < Duration::from_secs(3), "stop took {:?}", t.elapsed());
        drop(link);

        // Timeout expires cleanly when the peer never reads stdin.
        let _ = std::fs::remove_file(&stop);
        let mut link = spawn();
        let t = Instant::now();
        let r = link.send_for(&big, Duration::from_millis(300), Some(&stop));
        assert!(matches!(r, Err(LinkErr::Fail(ref m)) if m.contains("stopped reading")));
        assert!(t.elapsed() < Duration::from_secs(3), "timeout took {:?}", t.elapsed());
        drop(link);
        let _ = std::fs::remove_dir_all(&d);
    }
}
