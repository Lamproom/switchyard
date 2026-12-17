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

/// What a link may ask. A read-only link reads state, History and logs; an
/// attended one (`--attended`, the key that needs a person) may also start,
/// stop and acknowledge.
pub fn allowed(req: &Request, attended: bool) -> Result<(), String> {
    let read = matches!(
        req,
        Request::Ping
            | Request::Snapshot
            | Request::Subscribe { kind: SubKind::Snapshot }
            | Request::History { .. }
            | Request::Runs { .. }
            | Request::Log { .. }
    );
    let control =
        matches!(req, Request::Run { .. } | Request::RunAt { .. } | Request::Stop { .. } | Request::StopRun { .. } | Request::Ack { .. });
    if read || (attended && control) {
        Ok(())
    } else if control {
        Err("this link only reads: running, stopping and acknowledging go over an attended link".into())
    } else {
        Err("a link may not ask that".into())
    }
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
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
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
            Err(e) => err(format!("the daemon here did not answer: {e}")),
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
    }
}
