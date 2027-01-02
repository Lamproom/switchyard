//! The daemon socket: newline-delimited JSON.

use crate::model::{Anchor, Outcome, Phase, ShelfData, Snapshot};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

/// What a client and a daemon have to agree on. Raised when either side of
/// the protocol changes in a way the other can notice; fields that can be left
/// out do not raise it. A daemon from before there was one counts as 0.
pub const VERSION: u32 = 2;

/// What to say when the daemon speaks another version than `me` ("yard", "the
/// board").
pub fn mismatch(daemon: u32, me: &str) -> Option<String> {
    use std::cmp::Ordering::*;
    match daemon.cmp(&VERSION) {
        Equal => None,
        Less => Some(format!("{me} is newer than the running daemon: restart the daemon")),
        Greater if me == "yard" => Some("this yard is older than the running daemon: use the yard installed with it".into()),
        Greater => Some(format!("{me} is older than the running daemon: restart {me}")),
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SubKind {
    Board,
    Bar,
    Snapshot,
    /// The peers and their health only ([`PeerBrief`]): for a client that
    /// needs no tasks, and so no line for every change to one.
    Peers,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AckPhase {
    /// Boards before protocol version 2 sent these when they opened and
    /// closed. Looking at the board acknowledges nothing, so they do nothing.
    Open,
    Close,
    /// Clears a task's failure, or every one (bar right-click, `yard ack`).
    All,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OpenWhat {
    Editor,
    Terminal,
    Log,
    Shot,
    Tool,
    Man,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Status,
    Snapshot,
    /// The read-only summary (`[summary]`, `yard summary`): this machine
    /// with its lists and, unless `here`, each peer, its lists asked of it
    /// over its link (with `here`, so no link asks further).
    Summary {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        here: bool,
    },
    Subscribe {
        kind: SubKind,
    },
    Run {
        id: String,
        #[serde(default)]
        params: BTreeMap<String, String>,
        #[serde(default)]
        variant: Option<String>,
        #[serde(default)]
        clean: bool,
        /// The task's id again, from whoever passed its guard: a guarded run
        /// is refused without it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<String>,
    },
    /// Runs a task once at `at` (unix seconds), as if clicked then. A later
    /// `run_at` for the same task replaces it; `stop` cancels it.
    RunAt {
        id: String,
        at: f64,
        #[serde(default)]
        params: BTreeMap<String, String>,
        #[serde(default)]
        variant: Option<String>,
        #[serde(default)]
        clean: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<String>,
    },
    Stop {
        id: String,
        /// As for `run`, when the run in flight went through a guard.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<String>,
    },
    /// Stops one run, queued or going, whatever its task is called.
    StopRun {
        run: u64,
    },
    /// Takes a run off the queue if it is still waiting there, and answers
    /// an error when it started: a place's sender taking back a job the
    /// place kept queued, to run it on another lane.
    Unqueue {
        run: u64,
    },
    /// Follows one run: the connection stays open and carries a [`RunEvent`]
    /// line now, one each time the run's state changes, and a last one when it
    /// ended. A run that already ended is answered from the history.
    Follow {
        run: u64,
    },
    Ack {
        phase: AckPhase,
        #[serde(default)]
        id: Option<String>,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    Hide,
    BoardVisible {
        visible: bool,
    },
    Shelf,
    /// Run history: records, the day-by-day episode feed and the week.
    History {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Reload,
    /// Finished runs that ended at `after` (unix seconds) or later, in the
    /// order they ended, at most `limit`: what a peer mirrors of another's
    /// History. A record that ended exactly at `after` may come again.
    Runs {
        after: f64,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// A task's log, or one run's copy of it in History, from byte `from`
    /// on (its last [`crate::logtail::MAX_BYTES`] without it): how a board
    /// reads a log that is not on this machine. The reply's `log` says where
    /// the text starts; when that is not `from`, the log started over or was
    /// cut, and the text is all there is now.
    Log {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<u64>,
    },
    /// Lets a repo's schedule run as it now stands.
    Approve {
        id: String,
    },
    Star {
        id: String,
        param: String,
        value: String,
        starred: bool,
    },
    Shelve {
        id: String,
        shelved: bool,
    },
    Touch {
        id: String,
    },
    /// Opens something for the user: an editor, a terminal, a log or a tool.
    Open {
        what: OpenWhat,
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        file: Option<String>,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        tool: Option<String>,
        /// A directory to open in when there is no task, such as a repo on
        /// the Inspection tab.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
    },
    /// Every repo on the Inspection tab.
    Inspection,
    /// One repo by its directory.
    Inspect {
        dir: String,
    },
    /// Runs one of a repo's actions.
    InspectAct {
        dir: String,
        action: crate::inspect::ActionKind,
    },
    /// Reads every repo again now.
    InspectRefresh,
    /// Sent by the runner inside a task unit.
    Progress {
        run: u64,
        index: usize,
        total: usize,
        name: String,
        attempt: u32,
    },
    /// Sent by the runner when a phase ends.
    Finished {
        run: u64,
        phase: String,
        code: i32,
        #[serde(default)]
        oom: bool,
        /// A run on a place that could not reach it: why.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        down: Option<String>,
        /// Nothing of it ran there, so it may go to another place.
        #[serde(default)]
        again: bool,
    },
    Shutdown,
    /// Runs a command on the main line as a task of its own (`yard exec`):
    /// `argv` in `dir`, with `env` as it is, capped at `mem` ("16G"). Every
    /// request is a run of its own, also when the same command is already
    /// queued or building. The reply's `task` names the task and its `run` the
    /// run. With `follow` the connection then goes on as if `follow` had been
    /// asked for that run.
    Exec {
        dir: String,
        argv: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        mem: Option<String>,
        #[serde(default)]
        follow: bool,
        /// Where it runs: a place's name, or `here`. None goes by the repo's
        /// `[remote]` table: a place when it has one, else here.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<String>,
        /// Kill the command if it runs past this span ("90s", "20m", "2h", or
        /// "never" to opt out of `[mainline].exec_timeout`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout: Option<String>,
    },
    /// Takes an exec another machine sent, its tree already staged by the
    /// link (`yard link --attended`): a run of its own in the `served` lane.
    /// The reply's `task` and `run` name it here.
    ServeExec {
        job: Box<crate::serve::ServeJob>,
    },
    /// Which run took a stage, if one did: asked when the link went before
    /// `serve_exec` was answered.
    ServeFind {
        stage: String,
    },
    /// How a served run stands: its log from `offset` on, and its end once
    /// the log is all read.
    ServePoll {
        run: u64,
        #[serde(default)]
        offset: u64,
    },
    /// Records a run that happened outside Switchyard (`yard mark`): ok at
    /// `commit` (the repo's head when absent), or failed with `failed` as its
    /// message.
    Mark {
        id: String,
        #[serde(default)]
        commit: Option<String>,
        #[serde(default)]
        failed: Option<String>,
    },
    /// On a link: start (`true`) or stop (`false`) streaming local Roundhouse
    /// live snapshots (`rh_snapshot` events).
    RhWatch {
        on: bool,
    },
    /// On a link: forward one read-only Roundhouse command (`ping`,
    /// `snapshot`, `trend`) to local `rh.sock`.
    RhCall {
        req: serde_json::Value,
    },
    /// Subscribe to a peer's live Roundhouse snapshots (`rh_snapshot` events).
    PeerRhWatch {
        peer: String,
    },
    /// Forward one read-only Roundhouse command to a peer over its link.
    PeerRhCall {
        peer: String,
        req: serde_json::Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Reply {
    pub ok: bool,
    /// The daemon's [`VERSION`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Box<Snapshot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shelf: Option<ShelfData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Box<HistoryData>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspection: Option<Box<crate::inspect::InspectionData>>,
    /// The task an `exec` started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// The run an `exec` started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    /// What `runs` asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs: Option<Vec<crate::history::RunRecord>>,
    /// What `log` asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<crate::logtail::LogChunk>,
    /// The stage a link opened for a tree (`serve_stage`), and which of its
    /// files to send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub want: Option<Vec<usize>>,
    /// What `serve_poll` asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served: Option<Box<crate::serve::ServedPoll>>,
    /// What `summary` asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Box<crate::summary::Summary>>,
    /// What `rh_call` or `peer_rh_call` asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rh: Option<serde_json::Value>,
    /// What `status` asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<crate::model::Aggregate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HistoryData {
    /// The daemon's offset from UTC in seconds, so clients agree on "today".
    #[serde(default)]
    pub offset: i64,
    pub records: Vec<crate::history::RunRecord>,
    pub days: Vec<crate::history::Day>,
    pub week: crate::history::WeekStats,
}

impl Reply {
    pub fn ok() -> Reply {
        Reply { ok: true, ..Default::default() }
    }
    pub fn msg(m: impl Into<String>) -> Reply {
        Reply { ok: true, message: Some(m.into()), ..Default::default() }
    }
    pub fn err(e: impl Into<String>) -> Reply {
        Reply { ok: false, error: Some(e.into()), ..Default::default() }
    }
}

/// The waybar module line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BarLine {
    pub text: String,
    pub class: String,
    pub tooltip: String,
    pub alt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Snapshot(Box<Snapshot>),
    Show {
        anchor: Option<Anchor>,
    },
    Hide,
    Toggle {
        anchor: Option<Anchor>,
    },
    Bar(BarLine),
    /// What a `peers` subscription gets: at once, when one of them changes,
    /// and again after a while without a change.
    Peers {
        peers: Vec<PeerBrief>,
    },
    /// A live Roundhouse snapshot streamed from a watched peer.
    RhSnapshot {
        snap: serde_json::Value,
    },
    /// A line this version cannot read. The subscription goes on.
    #[serde(skip)]
    Undecoded {
        /// It held the state itself, so what is shown is out of date.
        state: bool,
    },
}

impl Event {
    /// Reads one line of a subscription. One that does not decode is never a
    /// reason to drop the connection: the next daemon would send it again.
    pub fn decode(line: &str) -> Event {
        serde_json::from_str(line).unwrap_or_else(|_| {
            let kind = serde_json::from_str::<serde_json::Value>(line).ok().and_then(|v| Some(v.get("event")?.as_str()?.to_string()));
            Event::Undecoded { state: kind.is_none_or(|k| k == "snapshot") }
        })
    }
}

/// A peer as a `peers` subscription tells it: the fields of the snapshot's
/// [`crate::model::PeerView`] of the same names.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct PeerBrief {
    pub name: String,
    pub host: String,
    pub state: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<serde_json::Value>,
}

impl PeerBrief {
    /// Without the clock readings in its health, which move on their own.
    pub fn steady(&self) -> PeerBrief {
        let mut b = self.clone();
        if let Some(h) = b.health.as_mut().and_then(|h| h.as_object_mut()) {
            h.remove("now");
            if let Some(s) = h.get_mut("summary").and_then(|s| s.as_object_mut()) {
                s.remove("now");
            }
        }
        b
    }
}

/// What a connection that follows a run carries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum RunEvent {
    Run(Box<RunView>),
}

/// One run as its follower sees it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunView {
    pub run: u64,
    pub task: String,
    pub phase: Phase,
    /// Why it waits, while it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The log it writes.
    pub log: String,
    /// How it ended, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<RunEnd>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunEnd {
    pub outcome: Outcome,
    pub code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The copy History kept of its log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
}

pub use crate::transport::{connect, Stream};

/// Sends one request on an already-connected stream and waits for its reply.
pub fn request_on(mut s: Stream, req: &Request) -> Result<Reply> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut r = BufReader::with_capacity(64 * 1024, s);
    let mut buf = String::new();
    r.read_line(&mut buf)?;
    if buf.is_empty() {
        return Err(anyhow!("the daemon closed the connection without replying"));
    }
    Ok(serde_json::from_str(&buf)?)
}

/// Sends one request and waits for its reply.
pub fn request(req: &Request) -> Result<Reply> {
    request_on(connect()?, req)
}

/// Event iterator that reuses one line buffer across snapshots.
struct EventIter {
    reader: BufReader<Stream>,
    buf: String,
}

impl Iterator for EventIter {
    type Item = Result<Event>;
    fn next(&mut self) -> Option<Self::Item> {
        self.buf.clear();
        match self.reader.read_line(&mut self.buf) {
            Ok(0) => None,
            Ok(_) => {
                let line = self.buf.trim_end_matches(['\r', '\n']);
                Some(Ok(Event::decode(line)))
            }
            Err(e) => Some(Err(e.into())),
        }
    }
}

/// Opens a subscription and returns a reader of events. An error is the
/// connection's: it is over.
pub fn subscribe(kind: SubKind) -> Result<impl Iterator<Item = Result<Event>>> {
    let mut s = connect()?;
    let mut line = serde_json::to_string(&Request::Subscribe { kind })?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    Ok(EventIter { reader: BufReader::with_capacity(64 * 1024, s), buf: String::new() })
}

/// Opens a subscription and returns the raw lines (the bar stream is plain
/// waybar JSON, not tagged events).
pub fn subscribe_raw(kind: SubKind) -> Result<impl Iterator<Item = std::io::Result<String>>> {
    let mut s = connect()?;
    let mut line = serde_json::to_string(&Request::Subscribe { kind })?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    Ok(BufReader::with_capacity(64 * 1024, s).lines())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_say_who_has_to_restart() {
        assert_eq!(mismatch(VERSION, "the board"), None);
        assert!(mismatch(0, "the board").unwrap().ends_with("restart the daemon"));
        assert!(mismatch(VERSION + 1, "the board").unwrap().ends_with("restart the board"));
        assert!(mismatch(VERSION + 1, "yard").unwrap().contains("older than the running daemon"));
        assert_eq!(serde_json::from_str::<Reply>(r#"{"ok":true,"mood":"good"}"#).unwrap().version, None);
    }

    #[test]
    fn a_line_that_does_not_decode_is_an_event_not_an_end() {
        assert_eq!(Event::decode(r#"{"event":"fireworks","colors":3}"#), Event::Undecoded { state: false });
        assert_eq!(Event::decode(r#"{"event":"snapshot","tasks":"all of them"}"#), Event::Undecoded { state: true });
        assert_eq!(Event::decode("{\"event\":\"sna"), Event::Undecoded { state: true });
        assert_eq!(Event::decode(r#"{"event":"hide"}"#), Event::Hide);
    }

    #[test]
    fn request_shapes() {
        let r: Request = serde_json::from_str(r#"{"cmd":"run","id":"x","params":{"seed":"1"}}"#).unwrap();
        assert_eq!(
            r,
            Request::Run { id: "x".into(), params: [("seed".into(), "1".into())].into(), variant: None, clean: false, confirm: None }
        );
        let c = crate::press::RunArgs::default().request("x", true);
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"cmd":"run","id":"x","params":{},"variant":null,"clean":false,"confirm":"x"}"#);
        let s = serde_json::to_string(&Request::Ack { phase: AckPhase::Open, id: None }).unwrap();
        assert_eq!(s, r#"{"cmd":"ack","phase":"open","id":null}"#);
        let e = serde_json::to_string(&Event::Hide).unwrap();
        assert_eq!(e, r#"{"event":"hide"}"#);
        // An older client's exec has no `follow` or `timeout`, and an older daemon's reply no `run`.
        let x: Request = serde_json::from_str(r#"{"cmd":"exec","dir":"/","argv":["true"]}"#).unwrap();
        assert!(matches!(x, Request::Exec { follow: false, timeout: None, .. }));
        assert!(!serde_json::to_string(&x).unwrap().contains("timeout"));
        let xt: Request = serde_json::from_str(r#"{"cmd":"exec","dir":"/","argv":["true"],"timeout":"20m"}"#).unwrap();
        assert!(matches!(xt, Request::Exec { timeout: Some(ref t), .. } if t == "20m"));
        assert!(serde_json::to_string(&xt).unwrap().contains(r#""timeout":"20m""#));
        assert_eq!(serde_json::from_str::<Reply>(r#"{"ok":true,"task":"exec.a.b"}"#).unwrap().run, None);
        let v = RunView { run: 7, task: "t".into(), phase: Phase::Queued, message: None, log: "/l".into(), ended: None };
        let line = serde_json::to_string(&RunEvent::Run(Box::new(v.clone()))).unwrap();
        assert_eq!(line, r#"{"event":"run","run":7,"task":"t","phase":"queued","log":"/l"}"#);
        assert_eq!(serde_json::from_str::<RunEvent>(&line).unwrap(), RunEvent::Run(Box::new(v)));
        let b = Event::Bar(BarLine { text: "●".into(), class: "idle".into(), tooltip: "t".into(), alt: "idle".into() });
        let back: Event = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
        assert_eq!(back, b);
    }
}
