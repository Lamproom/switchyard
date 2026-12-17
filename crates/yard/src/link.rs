//! `yard link`: the far end of a link between peers. Another machine's
//! daemon reaches it over SSH (a key whose `authorized_keys` line forces this
//! command) and speaks the daemon's JSON lines through it: requests on stdin,
//! replies and subscription events on stdout, each a whole line. It passes on
//! only what a link may ask; the rest is refused here, before this machine's
//! daemon hears of it. See "Links" in docs/design.md.

use anyhow::Result;
use std::io::{BufRead, Write};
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
    );
    let control = matches!(
        req,
        Request::Run { .. }
            | Request::RunAt { .. }
            | Request::Stop { .. }
            | Request::StopRun { .. }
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
        let reply = match request(&req) {
            Ok(r) => serde_json::to_string(&r).unwrap_or_default(),
            Err(e) => err(format!("{NO_DAEMON}: {e}")),
        };
        if !say(&out, &reply) {
            break;
        }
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
    }
}
