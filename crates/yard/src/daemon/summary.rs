//! The read-only summary over HTTP, for a house dashboard: one GET, answered
//! only to the networks `[summary].allow` names. See "Summary" in
//! docs/design.md.

use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, RwLock};
use yard_core::summary::{allowed, MachineSummary, Net, Summary};

/// Requests answered at once; more are turned away rather than queued.
const AT_ONCE: usize = 8;

/// The summary's listener, once it is up, and what reloads may change.
#[derive(Default)]
pub struct Served {
    listen: String,
    shared: Arc<RwLock<Shared>>,
}

#[derive(Default, Clone)]
struct Shared {
    allow: Vec<Net>,
    name: String,
}

impl Daemon {
    /// Takes `[summary]` as the config now says. The networks and the name
    /// change at once; the address only with a restart, since a listener
    /// cannot be moved.
    pub(super) fn reload_summary(&mut self) {
        let file = paths::tilde(&paths::config_file());
        let Some(cfg) = self.cfg.summary.clone().filter(|c| !c.listen.trim().is_empty()) else {
            if !self.served.listen.is_empty() {
                self.problems.push(Problem {
                    file,
                    message: format!("[summary] is gone, but {} still serves it until the daemon restarts", self.served.listen),
                });
            }
            return;
        };
        let mut allow = vec![];
        for a in &cfg.allow {
            match Net::parse(a) {
                Some(n) => allow.push(n),
                None => self.problems.push(Problem {
                    file: file.clone(),
                    message: format!("summary.allow \"{a}\" is not an address or a network like \"192.168.1.0/24\""),
                }),
            }
        }
        if let Ok(mut s) = self.served.shared.write() {
            *s = Shared { allow, name: crate::sys::machine_name(&self.cfg) };
        }
        if self.served.listen.is_empty() {
            match TcpListener::bind(cfg.listen.trim()) {
                Ok(l) => {
                    eprintln!("switchyard: summary on http://{}/summary", cfg.listen.trim());
                    self.served.listen = cfg.listen.trim().to_string();
                    let shared = self.served.shared.clone();
                    std::thread::spawn(move || serve(l, shared));
                }
                // Tried again at the next reload.
                Err(e) => self.problems.push(Problem { file, message: format!("summary: could not listen on {}: {e}", cfg.listen.trim()) }),
            }
        } else if self.served.listen != cfg.listen.trim() {
            self.problems.push(Problem {
                file,
                message: format!("summary.listen changed: it moves from {} once the daemon restarts", self.served.listen),
            });
        }
    }
}

fn serve(l: TcpListener, shared: Arc<RwLock<Shared>>) {
    static BUSY: AtomicUsize = AtomicUsize::new(0);
    for s in l.incoming() {
        let Ok(s) = s else { continue };
        if BUSY.fetch_add(1, Ordering::SeqCst) >= AT_ONCE {
            BUSY.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let shared = shared.read().map(|s| s.clone()).unwrap_or_default();
        std::thread::spawn(move || {
            answer(s, &shared);
            BUSY.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

fn answer(mut s: TcpStream, shared: &Shared) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    let reply = |s: &mut TcpStream, status: &str, body: &str| {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            if status.starts_with("200") { "application/json" } else { "text/plain; charset=utf-8" },
            body.len()
        );
        let _ = s.write_all(head.as_bytes()).and_then(|()| s.write_all(body.as_bytes()));
    };
    let Ok(peer) = s.peer_addr() else { return };
    if !allowed(peer.ip(), &shared.allow) {
        reply(&mut s, "403 Forbidden", "not from here\n");
        return;
    }
    // The request line is all that matters; the headers are read and dropped.
    let mut buf = vec![];
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut first = text.lines().next().unwrap_or("").split_whitespace();
    let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let path = path.split('?').next().unwrap_or("");
    if method != "GET" {
        reply(&mut s, "405 Method Not Allowed", "GET only\n");
        return;
    }
    if path != "/" && path != "/summary" {
        reply(&mut s, "404 Not Found", "the summary is at /summary\n");
        return;
    }
    // Asked of this daemon like any client asks, so the event loop is never
    // held by a slow reader.
    let snap = match request(&Request::Snapshot) {
        Ok(r) => r.snapshot,
        Err(_) => None,
    };
    let Some(snap) = snap else {
        reply(&mut s, "503 Service Unavailable", "the daemon did not answer\n");
        return;
    };
    let body = summary_json(&snap, &shared.name);
    reply(&mut s, "200 OK", &body);
}

/// The summary of this machine and the peers it links to, as served. A peer
/// that is down is its last summary, grey, with since when.
pub fn summary_json(snap: &Snapshot, name: &str) -> String {
    let mut machines = vec![MachineSummary::of(snap, name)];
    for p in &snap.peers {
        let mut m = p.summary.clone().unwrap_or_else(|| MachineSummary { name: p.name.clone(), ..Default::default() });
        m.name = p.name.clone();
        if p.state != "up" {
            m.lamp = "grey".into();
            m.unreachable_since = Some(p.since);
        }
        machines.push(m);
    }
    let sum = Summary { version: 1, machines };
    serde_json::to_string(&sum).unwrap_or_default() + "\n"
}
