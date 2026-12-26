//! `yard link`: the far end of a link between peers. Another machine's
//! daemon reaches it over SSH (a key whose `authorized_keys` line forces this
//! command) and speaks the daemon's JSON lines through it: requests on stdin,
//! replies and subscription events on stdout, each a whole line. It passes on
//! only what a link may ask; the rest is refused here, before this machine's
//! daemon hears of it. See "Links" in docs/design.md.

use anyhow::Result;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use yard_core::protocol::{request, Reply, Request, SubKind, VERSION};
use yard_core::serve::{Chunk, ChunkLine, LinkVerb};

/// How a link's answer begins when this machine's daemon could not be asked
/// (it is restarting, say): the link is up, but as good as down.
pub const NO_DAEMON: &str = "the daemon here did not answer";

/// What a link may ask. A read-only link reads state, History and logs; an
/// attended one (`--attended`, the key that needs a person) may also start,
/// stop and acknowledge, and take execs (`serve_exec`, `serve_poll` and the
/// stage verbs this end answers itself).
pub fn allowed(req: &Request, attended: bool) -> Result<(), String> {
    let read = matches!(
        req,
        Request::Ping
            | Request::Snapshot
            | Request::Summary { here: true }
            | Request::Subscribe { kind: SubKind::Snapshot }
            | Request::History { .. }
            | Request::Runs { .. }
            | Request::Log { .. }
            | Request::RhWatch { .. }
            | Request::RhCall { .. }
    );
    let control = matches!(
        req,
        Request::Run { .. }
            | Request::RunAt { .. }
            | Request::Stop { .. }
            | Request::StopRun { .. }
            | Request::Unqueue { .. }
            | Request::Ack { .. }
            | Request::ServeExec { .. }
            | Request::ServePoll { .. }
    );
    if read || (attended && control) {
        Ok(())
    } else if control {
        Err("this link only reads: running, stopping, acknowledging and execs go over an attended link".into())
    } else {
        Err("a link may not ask that".into())
    }
}

/// Answers a stage verb here: the tree an exec brings, and the output it
/// takes back. Lines that are not the answer (collected files) go out
/// through `say` first.
fn serve_verb(v: LinkVerb, stager: &mut Option<Result<crate::stage::Stager, String>>, say: &mut dyn FnMut(&str) -> bool) -> Option<Reply> {
    let s = match stager.get_or_insert_with(|| {
        let (cfg, _) = yard_core::config::Config::load();
        match cfg.usable_serve() {
            (Some(s), _) => Ok(crate::stage::Stager::new(s)),
            (None, Some(why)) => Err(format!("this machine takes no execs: {why}")),
            (None, None) => Err("this machine takes no execs: its config has no [serve] table".into()),
        }
    }) {
        Ok(s) => s,
        Err(e) => {
            // A piece of a file gets no answer, even a refusal.
            return (!matches!(v, LinkVerb::ServePut { .. })).then(|| Reply::err(e.clone()));
        }
    };
    let done = |r: Result<(), String>| match r {
        Ok(()) => Reply::ok(),
        Err(e) => Reply::err(e),
    };
    Some(match v {
        LinkVerb::ServeStage { key, files } => match s.stage(&key, files) {
            Ok((stage, want)) => Reply { stage: Some(stage), want: Some(want), ..Reply::ok() },
            Err(e) => Reply::err(e),
        },
        LinkVerb::ServePut { stage, path, data, end } => {
            s.put(&stage, &path, &data, end);
            return None;
        }
        LinkVerb::ServeStaged { stage } => done(s.staged(&stage)),
        LinkVerb::ServeCollect { stage, rel, outputs } => {
            let mut send = |c: Chunk| say(&serde_json::to_string(&ChunkLine { file: c }).unwrap_or_default());
            match s.collect(&stage, &rel, &outputs, &mut send) {
                Ok(n) => Reply::msg(format!("{n} files")),
                Err(e) => Reply::err(e),
            }
        }
        LinkVerb::ServeRelease { stage } => done(s.release(&stage)),
    })
}

/// Only read-only Roundhouse commands may cross a link.
pub fn rh_call_allowed(req: &serde_json::Value) -> bool {
    matches!(req.get("cmd").and_then(|c| c.as_str()), Some("ping" | "snapshot" | "trend"))
}

struct RhWatcher {
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    stream: Arc<Mutex<Option<std::os::unix::net::UnixStream>>>,
}

impl RhWatcher {
    fn cancel(&self) {
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        if let Ok(mut s) = self.stream.lock() {
            if let Some(st) = s.take() {
                let _ = st.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

#[cfg(unix)]
fn rh_call_local(req: &serde_json::Value) -> Reply {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    if !rh_call_allowed(req) {
        return Reply::err("only ping, snapshot and trend may be called on roundhouse");
    }
    let (cfg, _) = yard_core::config::Config::load();
    let Some(path) = crate::daemon::roundhouse_socket(&cfg) else {
        return Reply::err("roundhouse socket path is not configured");
    };
    let mut s = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(e) => return Reply::err(format!("roundhouse is not reachable: {e}")),
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    let line = serde_json::to_string(req).unwrap_or_default();
    if s.write_all(line.as_bytes()).and_then(|()| s.write_all(b"\n")).and_then(|()| s.flush()).is_err() {
        return Reply::err("failed writing to roundhouse");
    }
    let mut buf = String::new();
    match BufReader::new(s).read_line(&mut buf) {
        Ok(0) => Reply::err("roundhouse closed the connection"),
        Ok(_) => match serde_json::from_str::<serde_json::Value>(&buf) {
            Ok(v) => Reply { ok: true, rh: Some(v), ..Default::default() },
            Err(e) => Reply::err(format!("bad reply from roundhouse: {e}")),
        },
        Err(e) => Reply::err(format!("failed reading from roundhouse: {e}")),
    }
}

#[cfg(not(unix))]
fn rh_call_local(req: &serde_json::Value) -> Reply {
    if !rh_call_allowed(req) {
        return Reply::err("only ping, snapshot and trend may be called on roundhouse");
    }
    Reply::err("roundhouse is not supported on this platform")
}

#[cfg(unix)]
fn start_rh_watch(out: Arc<Mutex<std::io::Stdout>>) -> RhWatcher {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;
    let stop = Arc::new(AtomicBool::new(false));
    let stream_slot: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
    let w = RhWatcher { stop: stop.clone(), stream: stream_slot.clone() };
    std::thread::spawn(move || {
        let (cfg, _) = yard_core::config::Config::load();
        let Some(path) = crate::daemon::roundhouse_socket(&cfg) else { return };
        let Ok(mut s) = UnixStream::connect(&path) else { return };
        if s.write_all(br#"{"cmd":"subscribe","kind":"remote_board"}"#).and_then(|()| s.write_all(b"\n")).and_then(|()| s.flush()).is_err()
        {
            return;
        }
        let Ok(read_half) = s.try_clone() else { return };
        if let Ok(mut slot) = stream_slot.lock() {
            if stop.load(Ordering::SeqCst) {
                let _ = s.shutdown(std::net::Shutdown::Both);
                return;
            }
            *slot = Some(s);
        }
        for line in BufReader::new(read_half).lines() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            if v.get("event").and_then(|e| e.as_str()) == Some("snapshot") {
                if let Some(snap) = v.get("snapshot") {
                    let ev = serde_json::json!({"event": "rh_snapshot", "snap": snap});
                    let ok = out.lock().is_ok_and(|mut o| writeln!(o, "{ev}").and_then(|()| o.flush()).is_ok());
                    if !ok {
                        break;
                    }
                }
            }
        }
        if let Ok(mut slot) = stream_slot.lock() {
            *slot = None;
        }
    });
    w
}

#[cfg(not(unix))]
fn start_rh_watch(_out: Arc<Mutex<std::io::Stdout>>) -> RhWatcher {
    RhWatcher { stop: Arc::new(AtomicBool::new(true)) }
}

/// Runs until the other end hangs up.
pub fn serve(args: &[String]) -> Result<i32> {
    let attended = match args {
        [] => false,
        [a] if a == "--attended" => true,
        _ => anyhow::bail!("usage: yard link [--attended]"),
    };
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let say = |out: &Arc<Mutex<std::io::Stdout>>, line: &str| -> bool {
        let Ok(mut o) = out.lock() else { return false };
        o.write_all(line.as_bytes()).and_then(|()| o.write_all(b"\n")).and_then(|()| o.flush()).is_ok()
    };
    let err = |m: String| serde_json::to_string(&Reply { version: Some(VERSION), ..Reply::err(m) }).unwrap_or_default();
    let mut stager = None;
    let mut rh_watch: Option<RhWatcher> = None;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(v) = LinkVerb::decode(&line) {
            let reply = if attended {
                serve_verb(v, &mut stager, &mut |l: &str| say(&out, l))
            } else {
                (!matches!(v, LinkVerb::ServePut { .. })).then(|| Reply::err("this link only reads: execs go over an attended link"))
            };
            if let Some(r) = reply {
                if !say(&out, &serde_json::to_string(&r).unwrap_or_default()) {
                    break;
                }
            }
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                if !say(&out, &err(format!("bad request: {e}"))) {
                    break;
                }
                continue;
            }
        };
        if let Err(why) = allowed(&req, attended) {
            if !say(&out, &err(why)) {
                break;
            }
            continue;
        }
        if let Request::Subscribe { kind } = req {
            // Its events go on for as long as the link does, beside the
            // replies to later requests.
            let out = out.clone();
            std::thread::spawn(move || match yard_core::protocol::subscribe_raw(kind) {
                Ok(lines) => {
                    for l in lines {
                        let Ok(l) = l else { break };
                        if !say(&out, &l) {
                            break;
                        }
                    }
                    // The daemon went away: so does this link, and the other
                    // end dials again.
                    std::process::exit(0);
                }
                Err(e) => {
                    say(&out, &err(format!("the daemon here is not running: {e}")));
                    std::process::exit(0);
                }
            });
            continue;
        }
        if let Request::RhWatch { on } = req {
            if let Some(prev) = rh_watch.take() {
                prev.cancel();
            }
            if on {
                rh_watch = Some(start_rh_watch(out.clone()));
            }
            if !say(&out, &serde_json::to_string(&Reply::ok()).unwrap_or_default()) {
                break;
            }
            continue;
        }
        if let Request::RhCall { req } = req {
            let reply = serde_json::to_string(&rh_call_local(&req)).unwrap_or_default();
            if !say(&out, &reply) {
                break;
            }
            continue;
        }
        let reply = match request(&req) {
            Ok(r) => serde_json::to_string(&r).unwrap_or_default(),
            Err(e) => err(format!("{NO_DAEMON}: {e}")),
        };
        if !say(&out, &reply) {
            break;
        }
    }
    if let Some(prev) = rh_watch.take() {
        prev.cancel();
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use yard_core::protocol::AckPhase;

    #[test]
    fn a_link_reads_and_only_an_attended_one_acts() {
        let run = Request::Run { id: "x".into(), params: Default::default(), variant: None, clean: false, confirm: None };
        assert!(allowed(&Request::Snapshot, false).is_ok());
        assert!(allowed(&Request::Runs { after: 0.0, limit: None }, false).is_ok());
        assert!(allowed(&Request::Subscribe { kind: SubKind::Snapshot }, false).is_ok());
        assert!(allowed(&Request::Log { id: "x".into(), run: Some(3), from: None }, false).is_ok());
        assert!(allowed(&Request::Subscribe { kind: SubKind::Board }, true).is_err());
        assert!(allowed(&run, false).unwrap_err().contains("attended"));
        assert!(allowed(&run, true).is_ok());
        assert!(allowed(&Request::Ack { phase: AckPhase::All, id: None }, true).is_ok());
        for never in [Request::Reload, Request::Shutdown, Request::Hide, Request::Inspection] {
            assert!(allowed(&never, true).is_err(), "{never:?}");
        }
        let exec =
            Request::Exec { dir: "/".into(), argv: vec!["true".into()], env: Default::default(), mem: None, follow: false, on: None };
        assert!(allowed(&exec, true).is_err());
        // An exec from another machine comes as a served one, attended only.
        let served = Request::ServeExec { job: Box::default() };
        assert!(allowed(&served, true).is_ok() && allowed(&served, false).is_err());
        assert!(allowed(&Request::ServePoll { run: 1, offset: 0 }, true).is_ok());
        assert!(allowed(&Request::RhWatch { on: true }, false).is_ok());
        assert!(allowed(&Request::RhCall { req: serde_json::json!({"cmd": "ping"}) }, false).is_ok());
        assert!(allowed(&Request::PeerRhWatch { peer: "rime".into() }, true).is_err());
        assert!(allowed(&Request::PeerRhCall { peer: "rime".into(), req: serde_json::json!({"cmd": "ping"}) }, true).is_err());
    }

    #[test]
    fn rh_call_only_allows_read_only_commands() {
        for ok in ["ping", "snapshot", "trend"] {
            assert!(rh_call_allowed(&serde_json::json!({"cmd": ok})), "{ok}");
        }
        for bad in ["quit", "ack", "unack", "session", "toggle", "show", "hide", "subscribe", "board_visible"] {
            assert!(!rh_call_allowed(&serde_json::json!({"cmd": bad})), "{bad}");
        }
        assert!(!rh_call_allowed(&serde_json::json!({})));
    }
}
