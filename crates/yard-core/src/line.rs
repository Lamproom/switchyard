//! The main line as both boards draw it. The train is the glance: the job on
//! the line now, then each waiting job in order with how long it has waited
//! and how long it usually takes. The timeline is the detail: the last hour
//! of heavy runs, one row each, with the queue projected past "now". `plan`
//! turns a snapshot into both, so the GTK board and the tray agree on every
//! number.
//!
//! With places configured, the train becomes depots (one card per place,
//! and here) and the timeline one track per place; see [`Depot`] and
//! [`Track`].

use crate::config::HERE;
use crate::model::{ago, clock, LineRun, LineWait, MainlineView, Outcome, PlaceView, TaskView};

/// What a job with no clean run yet is assumed to take.
pub const GUESS_SECS: f64 = 300.0;
/// How far back the timeline looks.
pub const WINDOW_SECS: f64 = 3600.0;
/// The most past runs the timeline shows.
pub const RECENT_ROWS: usize = 10;
/// A queued job that has waited this long stands out.
pub const LONG_WAIT_SECS: f64 = 300.0;
/// The least a running job is assumed to have left, once it overruns.
const MIN_LEFT_SECS: f64 = 10.0;

/// One car of the train.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Car {
    pub id: String,
    /// "make test": the command for an exec, or the task's label.
    pub what: String,
    /// "bubble-and-breakfast": the repo or session an exec came from.
    pub from: String,
    /// 1-based place in the queue; None for the job on the line now.
    pub place: Option<usize>,
    /// Seconds it waited for the line (so far, while queued).
    pub waited: f64,
    /// Seconds it has been on the line, for the current job.
    pub running: Option<f64>,
    /// Its typical run; None when it has no clean run yet.
    pub usual: Option<f64>,
    /// Seconds from now until it should start (queued) or end (current).
    pub eta: f64,
    /// "2/3 test" for the current job of a multi-step task.
    pub step: Option<String>,
}

impl Car {
    /// The second line: "plos-origins · 2/3 test" or "#2 · kepler452b-code".
    pub fn subtitle(&self) -> String {
        let parts: Vec<String> = match self.place {
            Some(n) => vec![format!("#{n}"), self.from.clone()],
            None => vec![self.from.clone(), self.step.clone().unwrap_or_default()],
        };
        parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")
    }

    /// The bottom line, left and right: ("waited 13:45", "~16s") for a queued
    /// job, ("6:09", "~?") for the current one.
    pub fn meta(&self) -> (String, String) {
        let usual = match self.usual {
            Some(u) => format!("~{}", approx(u)),
            None => "~?".into(),
        };
        match self.running {
            Some(r) => (clock(r), usual),
            None => (format!("waited {}", clock(self.waited)), usual),
        }
    }

    pub fn long_wait(&self) -> bool {
        self.place.is_some() && self.waited >= LONG_WAIT_SECS
    }

    /// How far through its usual time the current job is.
    pub fn progress(&self) -> Option<f64> {
        let (r, u) = (self.running?, self.usual?);
        Some((r / u.max(1.0)).clamp(0.0, 1.0))
    }

    /// A tooltip with everything the car leaves out.
    pub fn detail(&self) -> String {
        let usual = match self.usual {
            Some(u) => format!("usually {}", approx(u)),
            None => format!("no clean run yet, guessed {}", approx(GUESS_SECS)),
        };
        match self.running {
            Some(r) => {
                let wait = if self.waited >= 1.0 { format!(", waited {} first", clock(self.waited)) } else { String::new() };
                format!("{}\non the line for {}{wait}\n{usual}, done in ~{}", self.what, clock(r), approx(self.eta))
            }
            None => format!("{}\nwaiting for {}\n{usual}, starts in ~{}", self.what, clock(self.waited), approx(self.eta)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Ok,
    Failed,
    Stopped,
    /// On the line now: solid up to now, projected after.
    Running,
    /// Queued: all of it is projected.
    Next,
}

/// One row of the timeline. Times are seconds relative to now, so the past
/// is negative.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: String,
    pub label: String,
    pub asked: f64,
    pub start: f64,
    pub end: f64,
    pub kind: RowKind,
    /// Its length is the guess, for want of a clean run.
    pub guessed: bool,
}

impl Row {
    pub fn waited(&self) -> f64 {
        (self.start.min(0.0) - self.asked).max(0.0)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub cars: Vec<Car>,
    pub rows: Vec<Row>,
    /// Seconds until everything on the line now should be done.
    pub clears_in: f64,
    /// Jobs whose length is the guess.
    pub guessed: usize,
    /// Seconds spent waiting for the line in the last hour, the queue's
    /// waits so far included.
    pub waited: f64,
    pub worst: f64,
    /// Seconds since the last run on the line ended, within the hour.
    pub last_ended: Option<f64>,
    /// Heavy runs that finished within the hour.
    pub runs: usize,
    /// With places: one depot per place in use, then here. Empty without
    /// places, and the train is cars as before.
    pub depots: Vec<Depot>,
    /// Queued jobs no place can take now, with why.
    pub stranded: Vec<Stranded>,
    /// With places: the timeline's tracks, in the depots' order.
    pub tracks: Vec<Track>,
    /// A line per place that is down, for the timeline's header.
    pub notices: Vec<String>,
}

/// Whether a board shows the main line strip: while anything is on the line,
/// and for an hour after the last run, so the timeline can look back.
pub fn visible(m: &MainlineView, now: f64) -> bool {
    m.current.is_some() || !m.beside.is_empty() || !m.queue.is_empty() || m.recent.iter().any(|r| r.ended >= now - WINDOW_SECS)
}

impl Plan {
    pub fn waiting(&self) -> usize {
        self.cars.iter().filter(|c| c.place.is_some()).count()
    }

    pub fn running(&self) -> usize {
        self.cars.iter().filter(|c| c.running.is_some()).count()
    }

    /// Nothing on the line now; the strip shows the hour behind it.
    pub fn idle(&self) -> bool {
        self.cars.is_empty()
    }

    /// The idle headline: "last run 4m ago · 6 runs this hour · waited 41m".
    pub fn idle_summary(&self) -> String {
        let mut parts = vec![];
        if let Some(e) = self.last_ended {
            parts.push(format!("last run {}", ago(e)));
        }
        parts.push(format!("{} {} this hour", self.runs, if self.runs == 1 { "run" } else { "runs" }));
        parts.push(self.waits());
        parts.join(" · ")
    }

    fn waits(&self) -> String {
        if self.waited < 1.0 {
            "no waits".into()
        } else {
            format!("waited {}", approx(self.waited))
        }
    }

    /// The train's headline: "6 waiting · clears in ~19m · 2 guessed".
    pub fn summary(&self) -> String {
        let mut parts = vec![];
        if self.waiting() > 0 {
            parts.push(format!("{} waiting", self.waiting()));
        }
        if self.clears_in > 0.0 {
            parts.push(format!("clears in ~{}", approx(self.clears_in)));
        }
        if self.guessed > 0 {
            parts.push(format!("{} guessed", self.guessed));
        }
        parts.join(" · ")
    }

    /// The timeline's headline: "waited 41m this hour · worst 18:20 · clears in ~19m".
    pub fn stats(&self) -> String {
        let mut parts = vec![format!("{} this hour", self.waits())];
        if self.worst >= 1.0 {
            parts.push(format!("worst {}", clock(self.worst)));
        }
        if self.clears_in > 0.0 {
            parts.push(format!("clears in ~{}", approx(self.clears_in)));
        }
        if self.guessed > 0 {
            parts.push(format!("{} guessed", self.guessed));
        }
        parts.join(" · ")
    }

    /// The timeline's wait headline without queue projections:
    /// "waited 41m this hour · worst 18:20".
    pub fn wait_stats(&self) -> String {
        let mut parts = vec![format!("{} this hour", self.waits())];
        if self.worst >= 1.0 {
            parts.push(format!("worst {}", clock(self.worst)));
        }
        parts.join(" · ")
    }

    /// The timeline's x range in seconds from now: back to the earliest row
    /// and on past the projection, with a little room either side.
    pub fn span(&self) -> (f64, f64) {
        let (from, to) = if self.tracks.is_empty() {
            let from = self.rows.iter().map(|r| r.asked.min(r.start)).fold(0.0, f64::min).max(-WINDOW_SECS);
            let to = self.rows.iter().map(|r| r.end).fold(0.0, f64::max);
            (from, to)
        } else {
            let bars = || self.tracks.iter().flat_map(|t| t.bars.iter().chain(t.overflow.iter()).map(|b| &b.row));
            let from = bars()
                .map(|r| r.start)
                .chain(self.tracks.iter().flat_map(|t| t.downs.iter().map(|d| d.0)))
                .chain(self.stranded.iter().map(|s| -s.waited))
                .fold(0.0, f64::min)
                .max(-WINDOW_SECS);
            let to = bars().map(|r| r.end).fold(0.0, f64::max);
            (from, to)
        };
        let pad = ((to - from) * 0.02).max(5.0);
        (from - pad, to.max(60.0) + pad)
    }

    /// Gridlines for the span: (seconds from now, "-10m" / "now" / "+5m").
    pub fn ticks(&self) -> Vec<(f64, String)> {
        let (a, b) = self.span();
        let step =
            [60.0, 120.0, 300.0, 600.0, 900.0, 1200.0, 1800.0, 3600.0, 7200.0].into_iter().find(|s| (b - a) / s <= 7.0).unwrap_or(14_400.0);
        let mut out = vec![];
        let mut t = (a / step).ceil() * step;
        while t <= b {
            let label = if t.abs() < 0.5 {
                "now".to_string()
            } else if t < 0.0 {
                format!("-{}", approx(-t))
            } else {
                format!("+{}", approx(t))
            };
            out.push((t, label));
            t += step;
        }
        out
    }
}

/// "16s", "4m", "1h05".
pub fn approx(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", ((s as f64) / 60.0).round() as u64)
    } else {
        format!("{}h{:02}", s / 3600, (s / 60) % 60)
    }
}

/// Splits "repo · what" (an exec's label) into ("what", "repo"), dropping
/// the date an agent session's folder starts with. Any other label is all
/// "what".
pub fn split_label(label: &str) -> (String, String) {
    match label.split_once(" · ") {
        Some((from, what)) => (what.to_string(), short_from(from)),
        None => (label.to_string(), String::new()),
    }
}

fn short_from(from: &str) -> String {
    let b = from.as_bytes();
    let dated = b.len() > 11
        && b[..10].iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() })
        && b[10] == b'-';
    if dated {
        from[11..].to_string()
    } else {
        from.to_string()
    }
}

fn short_label(label: &str) -> String {
    match label.split_once(" · ") {
        Some((from, what)) => format!("{} · {what}", short_from(from)),
        None => label.to_string(),
    }
}

fn step_text(v: &TaskView) -> Option<String> {
    v.step.as_ref().filter(|s| s.total > 1).map(|s| format!("{}/{} {}", s.index, s.total, s.name))
}

/// Everything a board draws for the main line at `now`.
pub fn plan(m: &MainlineView, tasks: &[TaskView], places: &[PlaceView], now: f64) -> Plan {
    use std::collections::HashMap;
    let index: Option<HashMap<&str, &TaskView>> = (tasks.len() > 16).then(|| tasks.iter().map(|t| (t.id.as_str(), t)).collect());
    let task = |id: &str| match &index {
        Some(map) => map.get(id).copied(),
        None => tasks.iter().find(|t| t.id == id),
    };
    let mut p = Plan::default();
    // Seconds from now until the next job can start: when the first build
    // on the line should end.
    let mut free: Option<f64> = None;
    for cur in m.current.iter().chain(m.beside.iter()) {
        let v = task(cur);
        let lbl = v.map(|t| t.label.as_str()).unwrap_or(cur.as_str());
        let started = v.map(|v| v.since).unwrap_or(now).min(now);
        let asked = m.asked.get(cur).copied().unwrap_or(started).min(started);
        let running = now - started;
        let usual = v.and_then(|v| v.typical);
        let left = (usual.unwrap_or(GUESS_SECS) - running).max(MIN_LEFT_SECS);
        free = Some(free.map_or(left, |f: f64| f.min(left)));
        let (what, from) = split_label(lbl);
        p.cars.push(Car {
            id: cur.clone(),
            what,
            from,
            place: None,
            waited: started - asked,
            running: Some(running),
            usual,
            eta: left,
            step: v.and_then(step_text),
        });
        p.rows.push(Row {
            id: cur.clone(),
            label: short_label(lbl),
            asked: asked - now,
            start: started - now,
            end: left,
            kind: RowKind::Running,
            guessed: usual.is_none(),
        });
    }
    let ends = p.rows.iter().map(|r| r.end).reduce(f64::max).unwrap_or(0.0);
    let mut free = free.unwrap_or(0.0);
    for (i, id) in m.queue.iter().enumerate() {
        let v = task(id);
        let lbl = v.map(|t| t.label.as_str()).unwrap_or(id.as_str());
        let asked = m.asked.get(id).copied().or(v.map(|v| v.since)).unwrap_or(now).min(now);
        let usual = v.and_then(|v| v.typical);
        let len = usual.unwrap_or(GUESS_SECS);
        let (what, from) = split_label(lbl);
        p.cars.push(Car {
            id: id.clone(),
            what,
            from,
            place: Some(i + 1),
            waited: now - asked,
            running: None,
            usual,
            eta: free,
            step: None,
        });
        p.rows.push(Row {
            id: id.clone(),
            label: short_label(lbl),
            asked: asked - now,
            start: free,
            end: free + len,
            kind: RowKind::Next,
            guessed: usual.is_none(),
        });
        free += len;
    }
    let free = if m.queue.is_empty() { ends } else { free.max(ends) };
    p.guessed = p.rows.iter().filter(|r| r.guessed).count();
    p.clears_in = if p.rows.is_empty() { 0.0 } else { free };

    let past: Vec<&LineRun> = m.recent.iter().filter(|r| r.ended >= now - WINDOW_SECS).collect();
    p.runs = past.len();
    p.last_ended = past.iter().map(|r| (now - r.ended).max(0.0)).reduce(f64::min);
    let waits = past.iter().map(|r| (r.started - r.asked).max(0.0)).chain(p.rows.iter().map(Row::waited));
    for w in waits {
        p.waited += w;
        p.worst = p.worst.max(w);
    }
    let shown = past.len().saturating_sub(RECENT_ROWS);
    let mut rows: Vec<Row> = past[shown..]
        .iter()
        .map(|r| Row {
            id: r.task.clone(),
            label: short_label(&r.label),
            asked: r.asked - now,
            start: r.started - now,
            end: r.ended - now,
            kind: match r.outcome {
                Outcome::Ok => RowKind::Ok,
                Outcome::Failed => RowKind::Failed,
                Outcome::Stopped | Outcome::Missed => RowKind::Stopped,
            },
            guessed: false,
        })
        .collect();
    rows.append(&mut p.rows);
    p.rows = rows;
    if !places.is_empty() {
        depots(&mut p, m, &task, places, &past, now);
    }
    p
}

/// The most of the hour's runs a depot shows as ticks.
pub const MAX_TICKS: usize = 16;
/// The most running jobs a collapsed depot lists; the rest are counted.
pub const DEPOT_RUNNING: usize = 3;
/// The most waiting jobs a depot lists when fewer than [`DEPOT_RUNNING`] run.
pub const DEPOT_WAITING: usize = 2;
/// The most waiting jobs a collapsed depot lists when [`DEPOT_RUNNING`] or more run.
pub const DEPOT_WAITING_BUSY: usize = 1;
/// The most lines a track splits into for runs that overlap.
pub const TRACK_LINES: usize = 3;
/// Track geometry both boards draw with: a line's height, the padding above
/// and below a track's lines, the gap between tracks, a waiting row's height.
pub const TRACK_LINE_H: f64 = 15.0;
pub const TRACK_PAD: f64 = 4.0;
pub const TRACK_GAP: f64 = 5.0;
pub const WAIT_ROW_H: f64 = 17.0;

/// Tone for a depot's corner badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeTone {
    Stop,
    Caution,
    Dim,
}

/// Visible and hidden job slices for a depot card.
#[derive(Debug, Clone, Copy)]
pub struct DepotSlice<'a> {
    pub running: &'a [DepotJob],
    pub hidden_running: &'a [DepotJob],
    pub waiting: &'a [DepotJob],
    pub hidden_waiting: &'a [DepotJob],
}

/// A depot's or a track's lamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lamp {
    #[default]
    Idle,
    Busy,
    Down,
}

/// One card of the train with places: a place, or here.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Depot {
    pub name: String,
    pub here: bool,
    pub lamp: Lamp,
    /// It can take no more now, as the scheduler decides it.
    pub full: bool,
    /// Being reached.
    pub checking: bool,
    /// Its load meter, 0 to 1: its jobs against its job limit or (on a
    /// place) their cores against what it offers, whichever is more; 1 when
    /// full.
    pub load: f64,
    /// Set while it is down.
    pub down: Option<Down>,
    /// Its jobs: all running jobs, then all waiting jobs in order.
    pub jobs: Vec<DepotJob>,
    /// Number of running jobs at the front of `jobs`.
    pub running: usize,
    /// Jobs waiting for it past [`DEPOT_WAITING`] (kept for wire compatibility).
    pub more: usize,
    /// The hour's runs on it, oldest first (the last [`MAX_TICKS`]).
    pub ticks: Vec<RowKind>,
    pub runs: usize,
    /// The latest of the hour's runs, when it failed.
    pub failed: Option<Failure>,
}

/// Why a place is down, and for how long.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Down {
    /// The first line its `ssh` or Docker said: "no_grant: YARD_SSH_KEY".
    pub reason: String,
    /// Seconds it has been down, in this stretch.
    pub for_secs: f64,
    /// Seconds until it is tried again.
    pub retry_in: Option<f64>,
}

impl Down {
    /// "down 9m", then "tries again in 0:42".
    pub fn when(&self) -> String {
        let mut s = format!("down {}", approx(self.for_secs));
        if let Some(r) = self.retry_in {
            s.push_str(&format!("\ntries again in {}", clock(r)));
        }
        s
    }
}

/// A failed run, for a depot's foot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Failure {
    pub id: String,
    /// Seconds since it ended.
    pub ago: f64,
    pub detail: String,
}

/// A job in a depot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DepotJob {
    pub id: String,
    pub what: String,
    pub from: String,
    /// "3:10:00" while it runs; "next" or "#2 · 4:12" while it waits.
    pub right: String,
    /// How far through its usual time it is, while it runs.
    pub progress: Option<f64>,
    /// True when a running job has exceeded its usual time.
    pub overrun: bool,
    pub waiting: bool,
    /// It has waited [`LONG_WAIT_SECS`].
    pub long: bool,
    pub detail: String,
}

/// A queued job that no place can take now: a lane of it is down.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stranded {
    pub id: String,
    pub what: String,
    pub from: String,
    pub waited: f64,
    /// Each lane's state, short: "hoarfrost full · rime down".
    pub why: String,
    pub detail: String,
}

impl Stranded {
    /// "waiting 6:30 for a place".
    pub fn waiting(&self) -> String {
        format!("waiting {} for a place", clock(self.waited))
    }
}

impl Depot {
    /// Splits `jobs` into visible and hidden running/waiting slices.
    pub fn slice(&self, expanded: bool) -> DepotSlice<'_> {
        let (run_all, wait_all) = self.jobs.split_at(self.running.min(self.jobs.len()));
        if expanded {
            return DepotSlice { running: run_all, hidden_running: &[], waiting: wait_all, hidden_waiting: &[] };
        }
        let r_cap = DEPOT_RUNNING.min(run_all.len());
        let w_cap = (if self.running >= DEPOT_RUNNING { DEPOT_WAITING_BUSY } else { DEPOT_WAITING }).min(wait_all.len());
        let (running, hidden_running) = run_all.split_at(r_cap);
        let (waiting, hidden_waiting) = wait_all.split_at(w_cap);
        DepotSlice { running, hidden_running, waiting, hidden_waiting }
    }

    /// Whether collapsing hides at least one running or waiting job.
    pub fn can_collapse(&self) -> bool {
        let s = self.slice(false);
        !s.hidden_running.is_empty() || !s.hidden_waiting.is_empty()
    }

    /// The word in its corner: "down", "full" or "checking".
    pub fn word(&self) -> Option<&'static str> {
        if self.down.is_some() {
            Some("down")
        } else if self.full {
            Some("full")
        } else if self.checking {
            Some("checking")
        } else {
            None
        }
    }

    /// Corner badge including running count when helpful.
    pub fn badge(&self) -> Option<(String, BadgeTone)> {
        if self.down.is_some() {
            Some(("down".into(), BadgeTone::Stop))
        } else if self.full && self.running > 0 {
            Some((format!("{} full", self.running), BadgeTone::Caution))
        } else if self.full {
            Some(("full".into(), BadgeTone::Caution))
        } else if self.checking {
            Some(("checking".into(), BadgeTone::Dim))
        } else if self.running > 0 {
            Some((self.running.to_string(), BadgeTone::Dim))
        } else {
            None
        }
    }

    /// Its foot: ("✕ 20m ago", true) when the latest run failed, else
    /// ("2 this hour", false).
    pub fn foot(&self) -> (String, bool) {
        match &self.failed {
            Some(f) => (format!("✕ {}", ago(f.ago)), true),
            None if self.runs > 0 => (format!("{} this hour", self.runs), false),
            None => (String::new(), false),
        }
    }
}

/// Tooltip text listing hidden depot jobs and the action hint.
pub fn hidden_jobs_tooltip(jobs: &[DepotJob], action: &str) -> String {
    let mut lines: Vec<String> = jobs
        .iter()
        .map(|j| if j.from.is_empty() { format!("{} · {}", j.what, j.right) } else { format!("{} ({}) · {}", j.what, j.from, j.right) })
        .collect();
    lines.push(action.to_string());
    lines.join("\n")
}

/// One track of the timeline with places.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Track {
    pub name: String,
    pub here: bool,
    pub lamp: Lamp,
    /// Under its name: "down" or "N failed" (both bad), or "full".
    pub word: Option<(String, bool)>,
    /// Lines its bars take, so runs that overlap don't cover each other.
    pub lines: usize,
    pub bars: Vec<Bar>,
    /// Bars omitted because all [`TRACK_LINES`] lines were occupied.
    pub overflow: Vec<Bar>,
    pub overflow_running: usize,
    pub overflow_failed: usize,
    /// When it was down, in seconds from now.
    pub downs: Vec<(f64, f64)>,
    /// What hovering a down stretch says.
    pub down_note: String,
}

impl Track {
    /// Label for overflow bars in the track's left column, and whether any failed.
    pub fn overflow_label(&self) -> Option<(String, bool)> {
        if self.overflow.is_empty() {
            return None;
        }
        let past = self.overflow.len().saturating_sub(self.overflow_running);
        let text = if self.overflow_running > 0 && past == 0 {
            format!("+{} running", self.overflow_running)
        } else if self.overflow_running > 0 {
            format!("+{} run +{}", self.overflow_running, past)
        } else {
            format!("+{} more", past)
        };
        Some((text, self.overflow_failed > 0))
    }

    /// Hover tooltip describing bars omitted from the track.
    pub fn overflow_detail(&self) -> String {
        let mut lines = vec![format!("{} · {} more not on track", self.name, self.overflow.len())];
        let mut running = vec![];
        let mut other = vec![];
        for b in &self.overflow {
            if b.row.kind == RowKind::Running {
                running.push(b);
            } else {
                other.push(b);
            }
        }
        for b in &running {
            lines.push(format!("{} · running {}", b.row.label, clock(-b.row.start)));
        }
        let shown_other = other.len().min(6);
        for b in &other[..shown_other] {
            let state = match b.row.kind {
                RowKind::Ok => "ok",
                RowKind::Failed => "failed",
                RowKind::Stopped => "stopped",
                RowKind::Next => "queued",
                RowKind::Running => "running",
            };
            lines.push(format!("{} · {state}", b.row.label));
        }
        if other.len() > shown_other {
            lines.push(format!("+{} more", other.len() - shown_other));
        }
        lines.join("\n")
    }
}

/// A run on a track.
#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    pub row: Row,
    pub line: usize,
    pub what: String,
    pub from: String,
    pub detail: String,
}

/// Which item on the tracks timeline is under the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackTarget {
    Bar(usize, usize),
    Down(usize, usize),
    Stranded(usize),
    Overflow(usize),
}

/// A hit on the tracks timeline: what was hit, its task id (if clickable),
/// and its hover detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackHit {
    pub target: TrackTarget,
    pub task_id: Option<String>,
    pub detail: String,
}

impl Plan {
    /// Each track's top (from the top of the tracks) and height, then the
    /// waiting row's top.
    pub fn track_layout(&self) -> (Vec<(f64, f64)>, f64) {
        let mut y = 0.0;
        let mut out = Vec::with_capacity(self.tracks.len());
        for t in &self.tracks {
            let h = t.lines.max(1) as f64 * TRACK_LINE_H + 2.0 * TRACK_PAD;
            out.push((y, h));
            y += h + TRACK_GAP;
        }
        (out, y)
    }

    /// How tall the tracks and the waiting row are together.
    pub fn tracks_height(&self) -> f64 {
        let mut y = 0.0;
        for t in &self.tracks {
            y += t.lines.max(1) as f64 * TRACK_LINE_H + 2.0 * TRACK_PAD + TRACK_GAP;
        }
        y + self.stranded.len() as f64 * WAIT_ROW_H
    }

    /// The middle of a track's line, from the top of the tracks.
    pub fn line_mid(&self, top: f64, line: usize) -> f64 {
        top + TRACK_PAD + line as f64 * TRACK_LINE_H + TRACK_LINE_H / 2.0
    }

    /// Hit-tests a track's left label column for overflow details.
    pub fn track_overflow_hit_at(&self, y: f64) -> Option<TrackHit> {
        let mut top = 0.0;
        for (ti, tr) in self.tracks.iter().enumerate() {
            let h = tr.lines.max(1) as f64 * TRACK_LINE_H + 2.0 * TRACK_PAD;
            if y >= top && y < top + h {
                return (!tr.overflow.is_empty()).then(|| TrackHit {
                    target: TrackTarget::Overflow(ti),
                    task_id: None,
                    detail: tr.overflow_detail(),
                });
            }
            top += h + TRACK_GAP;
        }
        None
    }

    /// What is under the pointer at `t` seconds from now and `y` from the top
    /// of the tracks: a bar (or a waiting job) with its target, task id and
    /// detail, or a down stretch with its note. `slack` is how many seconds a
    /// pixel or two comes to, so a short bar can still be hit.
    pub fn track_hit_at(&self, t: f64, y: f64, slack: f64) -> Option<TrackHit> {
        let mut top = 0.0;
        for (ti, tr) in self.tracks.iter().enumerate() {
            let h = tr.lines.max(1) as f64 * TRACK_LINE_H + 2.0 * TRACK_PAD;
            if y >= top && y < top + h {
                let line = (((y - top - TRACK_PAD) / TRACK_LINE_H).floor().max(0.0) as usize).min(tr.lines.max(1) - 1);
                let bar = tr
                    .bars
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| b.line == line && t >= b.row.start - slack && t <= b.row.end + slack)
                    .min_by(|(_, a), (_, b)| dist(a, t).total_cmp(&dist(b, t)));
                if let Some((bi, b)) = bar {
                    return Some(TrackHit { target: TrackTarget::Bar(ti, bi), task_id: Some(b.row.id.clone()), detail: b.detail.clone() });
                }
                if let Some((di, _)) = tr.downs.iter().enumerate().find(|(_, d)| t >= d.0 && t <= d.1) {
                    return Some(TrackHit { target: TrackTarget::Down(ti, di), task_id: None, detail: tr.down_note.clone() });
                }
                return None;
            }
            top += h + TRACK_GAP;
        }
        let i = ((y - top) / WAIT_ROW_H).floor();
        if i >= 0.0 {
            let si = i as usize;
            if let Some(s) = self.stranded.get(si) {
                return Some(TrackHit { target: TrackTarget::Stranded(si), task_id: Some(s.id.clone()), detail: s.detail.clone() });
            }
        }
        None
    }

    /// What is under the pointer at `t` seconds from now and `y` from the top
    /// of the tracks: a bar (or a waiting job) as its task and detail, or a
    /// down stretch as its note. `slack` is how many seconds a pixel or two
    /// comes to, so a short bar can still be hit.
    pub fn track_hit(&self, t: f64, y: f64, slack: f64) -> Option<(Option<String>, String)> {
        self.track_hit_at(t, y, slack).map(|h| (h.task_id, h.detail))
    }
}

fn dist(b: &Bar, t: f64) -> f64 {
    if t < b.row.start {
        b.row.start - t
    } else if t > b.row.end {
        t - b.row.end
    } else {
        0.0
    }
}

/// "on hoarfrost" or "here".
fn at(lane: &str) -> String {
    if lane == HERE {
        HERE.to_string()
    } else {
        format!("on {lane}")
    }
}

fn usual_text(usual: Option<f64>) -> String {
    match usual {
        Some(u) => format!("usually {}", approx(u)),
        None => format!("no clean run yet, guessed {}", approx(GUESS_SECS)),
    }
}

/// A finished run's hover: what, where, when, how it ended.
fn run_detail(r: &LineRun, usual: Option<f64>, now: f64) -> String {
    let lane = r.place.as_deref().unwrap_or(HERE);
    let took = clock(r.ended - r.started);
    let when = ago(now - r.ended);
    let mut s = format!("{}\n", short_label(&r.label));
    match r.outcome {
        Outcome::Ok => s.push_str(&format!("ran {} {when}, took {took}", at(lane))),
        Outcome::Failed => s.push_str(&format!("failed {} {when}, after {took}", at(lane))),
        Outcome::Stopped | Outcome::Missed => s.push_str(&format!("stopped {} {when}, after {took}", at(lane))),
    }
    if r.outcome == Outcome::Failed {
        match (&r.error, r.code) {
            (Some(e), 0) => s.push_str(&format!("\n{e}")),
            (Some(e), c) => s.push_str(&format!("\nexit {c}: {e}")),
            (None, 0) => {}
            (None, c) => s.push_str(&format!("\nexit {c}")),
        }
    }
    if let Some(u) = usual {
        s.push_str(&format!("\nusually {}", approx(u)));
    }
    s.push_str("\nclick for its log");
    s
}

fn job_name(c: &Car) -> String {
    if c.from.is_empty() {
        c.what.clone()
    } else {
        format!("{} · {}", c.from, c.what)
    }
}

/// "hoarfrost full · rime down": what each lane said, without the reasons
/// (a down place's depot has those).
fn short_why(w: &LineWait) -> String {
    w.why.iter().map(|p| p.split_once(" (").map(|(a, _)| a).unwrap_or(p).to_string()).collect::<Vec<_>>().join(" · ")
}

/// Fills the depots, the tracks and what waits for no place.
fn depots<'a, 'b>(
    p: &mut Plan,
    m: &'a MainlineView,
    task: &dyn Fn(&str) -> Option<&'b TaskView>,
    places: &[PlaceView],
    past: &[&'a LineRun],
    now: f64,
) {
    use std::collections::HashMap;
    let lane_of = |id: &str| task(id).and_then(|t| t.place.as_deref()).unwrap_or(HERE);
    let place = |lane: &str| places.iter().find(|pl| pl.name == lane);
    let is_down = |lane: &str| place(lane).is_some_and(|pl| pl.state == "down");
    let lanes: Vec<&str> = places.iter().map(|pl| pl.name.as_str()).chain([HERE]).collect();
    let default_wait = LineWait { lanes: vec![HERE.into()], why: vec![] };

    // Group past runs by lane in one pass.
    let mut past_by_lane: HashMap<&str, Vec<&LineRun>> = HashMap::new();
    for &r in past {
        past_by_lane.entry(r.place.as_deref().unwrap_or(HERE)).or_default().push(r);
    }

    // When each lane next has room, for the waiting jobs' projections.
    let mut free: HashMap<&str, f64> = HashMap::new();
    let mut running: HashMap<&str, Vec<&Car>> = HashMap::new();
    for c in p.cars.iter().filter(|c| c.running.is_some()) {
        let lane = lane_of(&c.id);
        let f = free.entry(lane).or_insert(c.eta);
        *f = f.min(c.eta);
        running.entry(lane).or_default().push(c);
    }
    type Waiting<'b> = (&'b Car, f64, &'b LineWait);
    let mut queued: HashMap<&str, Vec<Waiting>> = HashMap::new();
    for c in p.cars.iter().filter(|c| c.place.is_some()) {
        let w = m.waits.get(&c.id).unwrap_or(&default_wait);
        let lane = w.lanes.first().map(String::as_str).unwrap_or(HERE);
        let somewhere = w.lanes.iter().any(|l| l != HERE);
        if (somewhere && w.lanes.iter().any(|l| is_down(l))) || !lanes.contains(&lane) {
            let why = short_why(w);
            p.stranded.push(Stranded {
                id: c.id.clone(),
                what: c.what.clone(),
                from: c.from.clone(),
                waited: c.waited,
                detail: format!(
                    "{}\nwaiting {} for {}\n{}\n{}\nclick for its log",
                    job_name(c),
                    clock(c.waited),
                    w.lanes.join(" or "),
                    w.why.join(", "),
                    usual_text(c.usual)
                ),
                why,
            });
            continue;
        }
        let f = free.entry(lane).or_insert(0.0);
        let start = *f;
        *f += c.usual.unwrap_or(GUESS_SECS);
        queued.entry(lane).or_default().push((c, start, w));
    }

    for &lane in &lanes {
        let here = lane == HERE;
        let pl = place(lane);
        let recent = past_by_lane.remove(lane).unwrap_or_default();
        let run = running.remove(lane).unwrap_or_default();
        let wait = queued.remove(lane).unwrap_or_default();
        let down = pl.filter(|pl| pl.state == "down").map(|pl| Down {
            reason: pl.reason.clone().unwrap_or_default(),
            for_secs: pl.downs.last().map(|d| now - d.0).unwrap_or(now - pl.since).max(0.0),
            retry_in: pl.until.map(|u| (u - now).max(0.0)),
        });
        let busy = !run.is_empty() || pl.is_some_and(|pl| !pl.jobs.is_empty());
        if !here && !m.show_idle_places && down.is_none() && !busy && wait.is_empty() && recent.is_empty() {
            continue;
        }
        let full = if here { m.full } else { pl.is_some_and(|pl| pl.full) };
        let load = if full {
            1.0
        } else if here {
            run.len() as f64 / m.max_jobs.max(1) as f64
        } else {
            let pl = pl.expect("a place lane has its place");
            let jobs = pl.jobs.len().max(run.len()) as f64 / pl.max_jobs.max(1) as f64;
            let cores = pl.cores.filter(|c| *c > 0.0).map(|c| (pl.cores_used / c) as f64).unwrap_or(0.0);
            jobs.max(cores)
        };
        let lamp = if down.is_some() {
            Lamp::Down
        } else if busy {
            Lamp::Busy
        } else {
            Lamp::Idle
        };
        let mut jobs = vec![];
        let mut bars = vec![];
        for r in &recent {
            let usual = task(&r.task).and_then(|t| t.typical);
            let (what, from) = split_label(&r.label);
            bars.push(Bar {
                row: Row {
                    id: r.task.clone(),
                    label: short_label(&r.label),
                    asked: r.asked - now,
                    start: r.started - now,
                    end: r.ended - now,
                    kind: match r.outcome {
                        Outcome::Ok => RowKind::Ok,
                        Outcome::Failed => RowKind::Failed,
                        Outcome::Stopped | Outcome::Missed => RowKind::Stopped,
                    },
                    guessed: false,
                },
                line: 0,
                what,
                from,
                detail: run_detail(r, usual, now),
            });
        }
        let ticks: Vec<RowKind> = bars[bars.len().saturating_sub(MAX_TICKS)..].iter().map(|b| b.row.kind).collect();
        let failed = recent.last().filter(|r| r.outcome == Outcome::Failed).map(|r| Failure {
            id: r.task.clone(),
            ago: now - r.ended,
            detail: run_detail(r, task(&r.task).and_then(|t| t.typical), now),
        });
        for c in &run {
            let running = c.running.unwrap_or(0.0);
            let cores =
                if here { task(&c.id).and_then(|t| t.cpu).map(|c| c / 100.0) } else { pl.and_then(|pl| pl.job_cores.get(&c.id).copied()) };
            let step = c.step.as_ref().map(|s| format!(" · {s}")).unwrap_or_default();
            let mut detail = format!("{}{step}\nrunning {} for {}, done in ~{}", job_name(c), at(lane), clock(running), approx(c.eta));
            if let Some(n) = cores {
                detail.push_str(&format!("\nusing {n:.1} cores"));
            }
            detail.push_str(&format!("\n{}\nclick for its log", usual_text(c.usual)));
            let overrun = c.running.zip(c.usual).is_some_and(|(r, u)| r > u);
            jobs.push(DepotJob {
                id: c.id.clone(),
                what: c.what.clone(),
                from: c.from.clone(),
                right: clock(running),
                progress: c.progress(),
                overrun,
                waiting: false,
                long: false,
                detail: detail.clone(),
            });
            bars.push(Bar {
                row: Row {
                    id: c.id.clone(),
                    label: job_name(c),
                    asked: -running - c.waited,
                    start: -running,
                    end: c.eta,
                    kind: RowKind::Running,
                    guessed: c.usual.is_none(),
                },
                line: 0,
                what: c.what.clone(),
                from: c.from.clone(),
                detail,
            });
        }
        for (i, (c, start, w)) in wait.iter().enumerate() {
            let len = c.usual.unwrap_or(GUESS_SECS);
            let why = short_why(w);
            let why = if why.is_empty() { String::new() } else { format!("\n{why}") };
            let detail = format!(
                "{}\nwaiting {} for {}{why}\n{}, starts in ~{}\nclick for its log",
                job_name(c),
                clock(c.waited),
                w.lanes.join(" or "),
                usual_text(c.usual),
                approx(*start)
            );
            let mut right = if i == 0 { "next".to_string() } else { format!("#{}", i + 1) };
            if c.waited >= 60.0 {
                right.push_str(&format!(" · {}", clock(c.waited)));
            }
            jobs.push(DepotJob {
                id: c.id.clone(),
                what: c.what.clone(),
                from: c.from.clone(),
                right,
                progress: None,
                overrun: false,
                waiting: true,
                long: c.long_wait(),
                detail: detail.clone(),
            });
            bars.push(Bar {
                row: Row {
                    id: c.id.clone(),
                    label: job_name(c),
                    asked: -c.waited,
                    start: *start,
                    end: start + len,
                    kind: RowKind::Next,
                    guessed: c.usual.is_none(),
                },
                line: 0,
                what: c.what.clone(),
                from: c.from.clone(),
                detail,
            });
        }
        let (lines, bars, overflow) = lay_out(bars);
        let overflow_running = overflow.iter().filter(|b| b.row.kind == RowKind::Running).count();
        let overflow_failed = overflow.iter().filter(|b| b.row.kind == RowKind::Failed).count();
        let failures = recent.iter().filter(|r| r.outcome == Outcome::Failed).count();
        let word = if down.is_some() {
            Some(("down".to_string(), true))
        } else if full {
            Some(("full".to_string(), false))
        } else if failures > 0 {
            Some((format!("{failures} failed"), true))
        } else {
            None
        };
        let downs: Vec<(f64, f64)> = pl
            .map(|pl| pl.downs.iter().map(|d| ((d.0 - now).max(-WINDOW_SECS), (d.1 - now).min(0.0))).filter(|d| d.1 > d.0).collect())
            .unwrap_or_default();
        let down_note = match &down {
            Some(d) => format!("{lane} down: {}\n{}", d.reason, d.when()),
            None => format!("{lane} was down"),
        };
        if let Some(d) = &down {
            let retry = d.retry_in.map(|r| format!(" · tries again in {}", clock(r))).unwrap_or_default();
            p.notices.push(format!("{lane} down: {}{retry}", d.reason));
        }
        // A word under the name needs a second line's height; an overflow label needs a third when word is shown.
        let min_lines = match (word.is_some(), !overflow.is_empty()) {
            (true, true) => 3,
            (true, false) | (false, true) => 2,
            (false, false) => 1,
        };
        let lines = lines.max(min_lines);
        p.tracks.push(Track {
            name: lane.to_string(),
            here,
            lamp,
            word,
            lines,
            bars,
            overflow,
            overflow_running,
            overflow_failed,
            downs,
            down_note,
        });
        p.depots.push(Depot {
            name: lane.to_string(),
            here,
            lamp,
            full,
            checking: pl.is_some_and(|pl| pl.state == "checking"),
            load: load.clamp(0.0, 1.0),
            down,
            jobs,
            running: run.len(),
            more: wait.len().saturating_sub(DEPOT_WAITING),
            ticks,
            runs: recent.len(),
            failed,
        });
    }
    if !p.tracks.is_empty() {
        let track_end = p
            .tracks
            .iter()
            .flat_map(|t| t.bars.iter().chain(t.overflow.iter()))
            .filter(|b| matches!(b.row.kind, RowKind::Running | RowKind::Next))
            .map(|b| b.row.end)
            .fold(0.0, f64::max);
        let stranded_end: f64 = p.stranded.iter().map(|s| task(&s.id).and_then(|t| t.typical).unwrap_or(GUESS_SECS)).sum();
        p.clears_in = track_end.max(stranded_end);
    }
}

/// Puts each bar on the first free line (up to [`TRACK_LINES`]) so overlapping
/// bars never cover each other; bars that do not fit go into overflow.
fn lay_out(mut bars: Vec<Bar>) -> (usize, Vec<Bar>, Vec<Bar>) {
    bars.sort_by(|a, b| a.row.start.total_cmp(&b.row.start));
    let mut ends: Vec<f64> = vec![];
    let mut placed = Vec::with_capacity(bars.len());
    let mut overflow = vec![];
    for mut b in bars {
        let line = match ends.iter().position(|e| *e <= b.row.start + 0.5) {
            Some(i) => Some(i),
            None if ends.len() < TRACK_LINES => {
                ends.push(f64::MIN);
                Some(ends.len() - 1)
            }
            None => None,
        };
        if let Some(i) = line {
            ends[i] = b.row.end;
            b.line = i;
            placed.push(b);
        } else {
            overflow.push(b);
        }
    }
    (ends.len().max(1), placed, overflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Phase, StepInfo};

    fn task(id: &str, label: &str, phase: Phase, since: f64, typical: Option<f64>) -> TaskView {
        TaskView { id: id.into(), label: label.into(), phase, since, typical, heavy: true, ..Default::default() }
    }

    fn line() -> (MainlineView, Vec<TaskView>) {
        let now = 10_000.0;
        let mut m = MainlineView {
            current: Some("exec.plos.full-bin".into()),
            queue: vec!["exec.pos.uv-run".into(), "exec.kep.cd-wt".into(), "exec.bb.make-test".into()],
            ..Default::default()
        };
        m.asked.insert("exec.plos.full-bin".into(), now - 900.0);
        m.asked.insert("exec.pos.uv-run".into(), now - 825.0);
        m.asked.insert("exec.kep.cd-wt".into(), now - 475.0);
        m.asked.insert("exec.bb.make-test".into(), now - 60.0);
        m.recent = vec![
            LineRun {
                task: "old".into(),
                label: "old".into(),
                asked: now - 5000.0,
                started: now - 4000.0,
                ended: now - 3700.0,
                outcome: Outcome::Ok,
                place: None,
                ..Default::default()
            },
            LineRun {
                task: "exec.x.shot".into(),
                label: "2026-11-29-i-ve-got-an-archived-303db86c · build.sh".into(),
                asked: now - 958.0,
                started: now - 502.0,
                ended: now - 481.0,
                outcome: Outcome::Stopped,
                place: None,
                ..Default::default()
            },
        ];
        let tasks = vec![
            task("exec.plos.full-bin", "plos-origins · full-bin dbV", Phase::Building, now - 369.0, None),
            task("exec.pos.uv-run", "plains-of-sedia · uv run", Phase::Queued, now - 825.0, Some(16.0)),
            task("exec.kep.cd-wt", "kepler452b-code · cd wt", Phase::Queued, now - 475.0, None),
            task("exec.bb.make-test", "bubble-and-breakfast · make test", Phase::Queued, now - 60.0, Some(110.0)),
        ];
        (m, tasks)
    }

    #[test]
    fn the_train_runs_in_queue_order_with_projected_starts() {
        let (m, tasks) = line();
        let p = plan(&m, &tasks, &[], 10_000.0);
        let ids: Vec<&str> = p.cars.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["exec.plos.full-bin", "exec.pos.uv-run", "exec.kep.cd-wt", "exec.bb.make-test"]);
        let engine = &p.cars[0];
        assert_eq!((engine.what.as_str(), engine.from.as_str()), ("full-bin dbV", "plos-origins"));
        assert_eq!(engine.running, Some(369.0));
        assert_eq!(engine.waited, 531.0);
        // No history: the guess, less what it has run, but never under the floor.
        assert_eq!(engine.eta, MIN_LEFT_SECS);
        assert_eq!(p.cars[1].eta, MIN_LEFT_SECS);
        assert_eq!(p.cars[2].eta, MIN_LEFT_SECS + 16.0);
        assert_eq!(p.cars[3].eta, MIN_LEFT_SECS + 16.0 + GUESS_SECS);
        assert_eq!(p.clears_in, MIN_LEFT_SECS + 16.0 + GUESS_SECS + 110.0);
        assert_eq!(p.guessed, 2);
        assert_eq!(p.cars[1].meta(), ("waited 13:45".to_string(), "~16s".to_string()));
        assert_eq!(p.cars[2].meta().1, "~?");
        assert_eq!(p.cars[2].subtitle(), "#2 · kepler452b-code");
        assert!(p.cars[1].long_wait() && !p.cars[3].long_wait());
        assert_eq!(p.summary(), "3 waiting · clears in ~7m · 2 guessed");
    }

    #[test]
    fn the_timeline_keeps_the_last_hour_then_projects_the_queue() {
        let (m, tasks) = line();
        let p = plan(&m, &tasks, &[], 10_000.0);
        let kinds: Vec<RowKind> = p.rows.iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [RowKind::Stopped, RowKind::Running, RowKind::Next, RowKind::Next, RowKind::Next]);
        assert_eq!(p.rows[0].label, "i-ve-got-an-archived-303db86c · build.sh");
        assert_eq!((p.rows[0].start, p.rows[0].end), (-502.0, -481.0));
        // Waits: 456 (finished) + 531 (current) + 825 + 475 + 60 so far.
        assert_eq!(p.waited, 456.0 + 531.0 + 825.0 + 475.0 + 60.0);
        assert_eq!(p.worst, 825.0);
        let (a, b) = p.span();
        assert!(a < -900.0 && b > p.clears_in);
        let ticks = p.ticks();
        assert!(ticks.iter().any(|(t, l)| *t == 0.0 && l == "now"));
        assert!(ticks.len() <= 8);
    }

    #[test]
    fn steps_and_labels() {
        let mut v = task("t", "kepler → deck", Phase::Building, 0.0, Some(60.0));
        v.step = Some(StepInfo { index: 2, total: 3, name: "export".into(), attempt: 1 });
        let m = MainlineView { current: Some("t".into()), ..Default::default() };
        let p = plan(&m, &[v], &[], 30.0);
        assert_eq!(p.cars[0].what, "kepler → deck");
        assert_eq!(p.cars[0].subtitle(), "2/3 export");
        assert_eq!(p.cars[0].progress(), Some(0.5));
        assert_eq!(p.summary(), "clears in ~30s");
        assert_eq!(split_label("2026-11-29-nano-banana · cd tender"), ("cd tender".to_string(), "nano-banana".to_string()));
        assert_eq!(approx(3900.0), "1h05");
    }

    #[test]
    fn an_idle_line_still_shows_the_hour_behind_it() {
        let (mut m, tasks) = line();
        m.current = None;
        m.queue.clear();
        let now = 10_000.0;
        assert!(visible(&m, now));
        let p = plan(&m, &tasks, &[], now);
        assert!(p.idle());
        assert_eq!(p.rows.len(), 1);
        assert_eq!(p.idle_summary(), "last run 8m ago · 1 run this hour · waited 8m");
        assert_eq!(p.stats(), "waited 8m this hour · worst 7:36");
        // An hour on, there is nothing left to show.
        assert!(!visible(&m, now + WINDOW_SECS));
    }

    #[test]
    fn builds_sharing_the_line_each_get_a_car() {
        let now = 1_000.0;
        let m = MainlineView { current: Some("a".into()), beside: vec!["b".into()], queue: vec!["c".into()], ..Default::default() };
        let tasks = vec![
            task("a", "repo · make test", Phase::Building, now - 100.0, Some(700.0)),
            task("b", "repo · dotnet test", Phase::Building, now - 10.0, Some(40.0)),
            task("c", "repo · gradlew", Phase::Queued, now - 5.0, Some(300.0)),
        ];
        let p = plan(&m, &tasks, &[], now);
        assert_eq!(p.cars.iter().map(|c| c.place).collect::<Vec<_>>(), vec![None, None, Some(1)]);
        assert_eq!(p.cars[0].eta, 600.0);
        assert_eq!(p.cars[1].eta, 30.0);
        // The next job starts when the first build ends; the line clears
        // when the last one does.
        assert_eq!(p.cars[2].eta, 30.0);
        assert_eq!(p.clears_in, 600.0);
    }

    #[test]
    fn an_empty_line_has_nothing_to_clear() {
        let p = plan(&MainlineView::default(), &[], &[], 100.0);
        assert!(p.cars.is_empty() && p.rows.is_empty());
        assert_eq!(p.clears_in, 0.0);
        assert_eq!(p.summary(), "");
        assert!(!visible(&MainlineView::default(), 100.0));
    }

    fn place(name: &str, state: &str, jobs: &[&str]) -> PlaceView {
        PlaceView {
            name: name.into(),
            state: state.into(),
            jobs: jobs.iter().map(|j| j.to_string()).collect(),
            max_jobs: 2,
            cores: Some(4.0),
            ..Default::default()
        }
    }

    fn on(mut t: TaskView, place: &str) -> TaskView {
        t.place = Some(place.into());
        t
    }

    fn ran(task: &str, label: &str, place: Option<&str>, ended: f64, secs: f64, outcome: Outcome) -> LineRun {
        LineRun {
            task: task.into(),
            label: label.into(),
            place: place.map(String::from),
            asked: ended - secs,
            started: ended - secs,
            ended,
            outcome,
            ..Default::default()
        }
    }

    /// Hoarfrost full, rime down, a job that could go to either waiting.
    fn trouble() -> (MainlineView, Vec<TaskView>, Vec<PlaceView>) {
        let now = 10_000.0;
        let mut m = MainlineView {
            current: Some("pytest".into()),
            beside: vec!["batch".into(), "mt".into()],
            queue: vec!["ia".into()],
            max_jobs: 3,
            ..Default::default()
        };
        m.asked.insert("ia".into(), now - 390.0);
        m.waits.insert(
            "ia".into(),
            LineWait {
                lanes: vec!["hoarfrost".into(), "rime".into()],
                why: vec!["hoarfrost full".into(), "rime down (no_grant: YARD_SSH_KEY)".into()],
            },
        );
        let mut failed = ran("exec.od", "oddseed · make test", Some("hoarfrost"), now - 1920.0, 390.0, Outcome::Failed);
        failed.code = 2;
        failed.error = Some("tests/test_world.py::test_seed_drift".into());
        m.recent = vec![
            ran("exec.ia", "idle-apocrypha · make test", Some("rime"), now - 1860.0, 180.0, Outcome::Ok),
            failed,
            ran("exec.ln", "liner-notes · pytest", None, now - 1050.0, 390.0, Outcome::Ok),
        ];
        let tasks = vec![
            task("pytest", "liner-notes · pytest", Phase::Building, now - 90.0, Some(120.0)),
            on(task("batch", "picture-disc · batch", Phase::Building, now - 12_000.0, Some(16_000.0)), "hoarfrost"),
            on(task("mt", "plos-origins · make test", Phase::Building, now - 782.0, Some(900.0)), "hoarfrost"),
            task("ia", "idle-apocrypha · make test", Phase::Queued, now - 390.0, Some(160.0)),
        ];
        let mut hoarfrost = place("hoarfrost", "up", &["batch", "mt"]);
        hoarfrost.full = true;
        hoarfrost.cores_used = 3.5;
        hoarfrost.job_cores.insert("batch".into(), 2.0);
        let mut rime = place("rime", "down", &[]);
        rime.reason = Some("no_grant: YARD_SSH_KEY".into());
        rime.since = now - 18.0;
        rime.until = Some(now + 42.0);
        rime.downs = vec![(now - 540.0, now)];
        // A place with nothing to say has no depot.
        let quiet = place("quiet", "up", &[]);
        (m, tasks, vec![hoarfrost, rime, quiet])
    }

    #[test]
    fn places_become_depots_and_a_down_one_says_why() {
        let (m, tasks, places) = trouble();
        let now = 10_000.0;
        let p = plan(&m, &tasks, &places, now);
        let names: Vec<&str> = p.depots.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["hoarfrost", "rime", "here"]);
        let (hf, rime, here) = (&p.depots[0], &p.depots[1], &p.depots[2]);
        assert_eq!((hf.word(), hf.load, hf.lamp), (Some("full"), 1.0, Lamp::Busy));
        assert_eq!(hf.jobs.iter().map(|j| j.what.as_str()).collect::<Vec<_>>(), ["batch", "make test"]);
        assert_eq!(hf.jobs[0].right, "3:20:00");
        assert!(hf.jobs[0].detail.contains("running on hoarfrost") && hf.jobs[0].detail.contains("using 2.0 cores"));
        assert_eq!(hf.foot(), ("✕ 32m ago".to_string(), true));
        assert!(hf
            .failed
            .as_ref()
            .unwrap()
            .detail
            .contains("failed on hoarfrost 32m ago, after 6:30\nexit 2: tests/test_world.py::test_seed_drift"));
        assert_eq!((rime.word(), rime.lamp), (Some("down"), Lamp::Down));
        let down = rime.down.as_ref().unwrap();
        assert_eq!(down.reason, "no_grant: YARD_SSH_KEY");
        assert_eq!(down.when(), "down 9m\ntries again in 0:42");
        assert_eq!(rime.foot(), ("1 this hour".to_string(), false));
        assert!(here.here && here.jobs.len() == 1 && here.word().is_none());
        assert!((here.load - 1.0 / 3.0).abs() < 1e-9);
        // The job that could go to either waits for a place, and says why.
        assert_eq!(p.stranded.len(), 1);
        assert_eq!(p.stranded[0].why, "hoarfrost full · rime down");
        assert_eq!(p.stranded[0].waiting(), "waiting 6:30 for a place");
        assert!(p.depots.iter().all(|d| d.jobs.iter().all(|j| j.id != "ia")));
        assert_eq!(p.notices, ["rime down: no_grant: YARD_SSH_KEY · tries again in 0:42"]);
        // The header summary is the same as without places.
        assert_eq!(p.summary(), plan(&m, &tasks, &[], now).summary());
    }

    #[test]
    fn tracks_fold_jobs_into_one_per_place() {
        let (m, tasks, places) = trouble();
        let p = plan(&m, &tasks, &places, 10_000.0);
        let names: Vec<&str> = p.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["hoarfrost", "rime", "here"]);
        let hf = &p.tracks[0];
        assert_eq!(hf.word, Some(("full".to_string(), false)));
        // The batch has run for hours; the test and the failure share the second line.
        assert_eq!(hf.lines, 2);
        let line = |id: &str| hf.bars.iter().find(|b| b.row.id == id).unwrap().line;
        assert_eq!((line("batch"), line("exec.od"), line("mt")), (0, 1, 1));
        assert_eq!(p.tracks[1].downs, vec![(-540.0, 0.0)]);
        assert_eq!(p.tracks[1].word, Some(("down".to_string(), true)));
        // Hovering: the failed run on hoarfrost's second line, rime's down
        // stretch, and the waiting row.
        let (layout, wait_top) = p.track_layout();
        let (top, _) = layout[0];
        let hit_bar = p.track_hit_at(-2000.0, p.line_mid(top, 1), 5.0).unwrap();
        assert_eq!(hit_bar.task_id.as_deref(), Some("exec.od"));
        assert!(matches!(hit_bar.target, TrackTarget::Bar(0, _)));
        let (rtop, _) = layout[1];
        let hit_down = p.track_hit_at(-60.0, p.line_mid(rtop, 0), 5.0).unwrap();
        assert_eq!(hit_down.target, TrackTarget::Down(1, 0));
        assert!(hit_down.task_id.is_none() && hit_down.detail.starts_with("rime down: no_grant"));
        let hit_wait = p.track_hit_at(-10.0, wait_top + 2.0, 5.0).unwrap();
        assert_eq!(hit_wait.target, TrackTarget::Stranded(0));
        assert_eq!(hit_wait.task_id.as_deref(), Some("ia"));
        assert_eq!(p.track_hit(-2000.0, p.line_mid(top, 1), 5.0).unwrap().0.as_deref(), Some("exec.od"));
        assert!(p.track_hit(-60.0, p.line_mid(rtop, 0), 5.0).unwrap().1.starts_with("rime down: no_grant"));
        assert_eq!(p.track_hit(-10.0, wait_top + 2.0, 5.0).unwrap().0.as_deref(), Some("ia"));
        assert_eq!(p.tracks_height(), wait_top + WAIT_ROW_H);
        let (a, _) = p.span();
        assert!(a <= -1920.0 - 390.0);
    }

    #[test]
    fn a_job_waiting_for_a_place_that_is_up_is_next_in_its_depot() {
        let (mut m, tasks, mut places) = trouble();
        let now = 10_000.0;
        places[1] = place("rime", "up", &[]);
        m.waits.get_mut("ia").unwrap().why = vec!["hoarfrost full".into(), "rime full".into()];
        let p = plan(&m, &tasks, &places, now);
        assert!(p.stranded.is_empty() && p.notices.is_empty());
        let hf = &p.depots[0];
        let next = hf.jobs.last().unwrap();
        assert_eq!((next.id.as_str(), next.right.as_str(), next.waiting, next.long), ("ia", "next · 6:30", true, true));
        // It starts when the first job there should end, on hoarfrost's track.
        let bar = p.tracks[0].bars.iter().find(|b| b.row.id == "ia").unwrap();
        assert_eq!((bar.row.kind, bar.row.start), (RowKind::Next, 118.0));
        // Rime ran within the hour, so it keeps its depot.
        assert_eq!(p.depots[1].name, "rime");
        assert!(p.depots[1].jobs.is_empty() && p.depots[1].lamp == Lamp::Idle);
    }

    #[test]
    fn idle_places_show_when_asked() {
        let (mut m, tasks, places) = trouble();
        let names = |m: &MainlineView| {
            let p = plan(m, &tasks, &places, 10_000.0);
            let depots: Vec<String> = p.depots.iter().map(|d| d.name.clone()).collect();
            let tracks: Vec<String> = p.tracks.iter().map(|t| t.name.clone()).collect();
            (depots, tracks)
        };
        assert_eq!(names(&m).0, ["hoarfrost", "rime", "here"]);
        m.show_idle_places = true;
        let (depots, tracks) = names(&m);
        assert_eq!(depots, ["hoarfrost", "rime", "quiet", "here"]);
        assert_eq!(tracks, depots);
        let p = plan(&m, &tasks, &places, 10_000.0);
        let quiet = &p.depots[2];
        assert!(quiet.jobs.is_empty() && quiet.lamp == Lamp::Idle && quiet.down.is_none());
    }

    #[test]
    fn without_places_there_are_no_depots() {
        let (m, tasks) = line();
        let p = plan(&m, &tasks, &[], 10_000.0);
        assert!(p.depots.is_empty() && p.tracks.is_empty() && p.stranded.is_empty());
    }

    #[test]
    fn tracks_span_follows_tracks_not_serial_rows() {
        let now = 10_000.0;
        let mut m = MainlineView { queue: vec!["a".into(), "b".into()], ..Default::default() };
        m.asked.insert("a".into(), now - 1800.0);
        m.asked.insert("b".into(), now - 1800.0);
        m.waits.insert("a".into(), LineWait { lanes: vec!["hoarfrost".into()], why: vec!["hoarfrost full".into()] });
        m.waits.insert("b".into(), LineWait { lanes: vec![HERE.into()], why: vec!["here full".into()] });
        let tasks = vec![
            task("a", "repo-a · build", Phase::Queued, now - 1800.0, Some(600.0)),
            task("b", "repo-b · test", Phase::Queued, now - 1800.0, Some(600.0)),
        ];
        let places = vec![place("hoarfrost", "up", &[])];
        let p = plan(&m, &tasks, &places, now);
        assert!(!p.tracks.is_empty());
        assert!(p.rows.iter().map(|r| r.end).fold(0.0, f64::max) >= 1200.0);
        assert!(p.clears_in > 590.0 && p.clears_in < 610.0, "expected parallel clears_in near 600s, got {}", p.clears_in);
        let (a, b) = p.span();
        assert!(b > 600.0 && b < 1000.0, "expected track span end near 600s, got {b}");
        assert!(a > -100.0, "expected track span start near 0s, got {a}");
    }

    #[test]
    fn depots_collapse_running_and_waiting_and_mark_overruns() {
        let now = 10_000.0;
        let mut m = MainlineView { max_jobs: 8, ..Default::default() };
        let mut tasks = vec![];
        for i in 0..5 {
            let id = format!("run{i}");
            if i == 0 {
                m.current = Some(id.clone());
            } else {
                m.beside.push(id.clone());
            }
            let elapsed = if i == 0 { 400.0 } else { 60.0 };
            tasks.push(task(&id, &format!("repo · r{i}"), Phase::Building, now - elapsed, Some(300.0)));
        }
        for i in 0..3 {
            let id = format!("wait{i}");
            m.queue.push(id.clone());
            m.asked.insert(id.clone(), now - (i as f64 + 1.0) * 120.0);
            tasks.push(task(&id, &format!("repo · w{i}"), Phase::Queued, now - 120.0, Some(100.0)));
        }
        let mut hf = place("hoarfrost", "up", &[]);
        hf.max_jobs = 2;
        let p = plan(&m, &tasks, &[hf], now);
        let here = p.depots.iter().find(|d| d.here).unwrap();
        assert_eq!(here.running, 5);
        assert!(here.can_collapse());
        assert_eq!(here.badge(), Some(("5".into(), BadgeTone::Dim)));
        assert!(here.jobs[0].overrun);
        assert!(!here.jobs[1].overrun);
        let collapsed = here.slice(false);
        assert_eq!(collapsed.running.len(), DEPOT_RUNNING);
        assert_eq!(collapsed.hidden_running.len(), 2);
        assert_eq!(collapsed.waiting.len(), DEPOT_WAITING_BUSY);
        assert_eq!(collapsed.hidden_waiting.len(), 2);
        let expanded = here.slice(true);
        assert_eq!(expanded.running.len(), 5);
        assert_eq!(expanded.waiting.len(), 3);
        assert!(expanded.hidden_running.is_empty() && expanded.hidden_waiting.is_empty());

        // Fewer than 3 running keeps 2 waiting visible when collapsed.
        let mut small = here.clone();
        small.running = 2;
        small.jobs = here.jobs[..2].iter().chain(&here.jobs[5..]).cloned().collect();
        let cs = small.slice(false);
        assert_eq!(cs.running.len(), 2);
        assert!(cs.hidden_running.is_empty());
        assert_eq!(cs.waiting.len(), DEPOT_WAITING);
        assert_eq!(cs.hidden_waiting.len(), 1);
    }

    #[test]
    fn track_bars_never_overlap_and_overflow_is_reported() {
        let now = 10_000.0;
        let mut m = MainlineView { max_jobs: 8, ..Default::default() };
        let mut tasks = vec![];
        for i in 0..6 {
            let id = format!("r{i}");
            if i == 0 {
                m.current = Some(id.clone());
            } else {
                m.beside.push(id.clone());
            }
            tasks.push(task(&id, &format!("repo · job{i}"), Phase::Building, now - 600.0 + i as f64 * 10.0, Some(900.0)));
        }
        m.recent.push(ran("fail1", "repo · bad", None, now - 100.0, 400.0, Outcome::Failed));
        let p = plan(&m, &tasks, &[place("hoarfrost", "up", &[])], now);
        let tr = p.tracks.iter().find(|t| t.here).unwrap();
        assert_eq!(tr.lines, TRACK_LINES);
        for line in 0..TRACK_LINES {
            let mut on_line: Vec<&Bar> = tr.bars.iter().filter(|b| b.line == line).collect();
            on_line.sort_by(|a, b| a.row.start.total_cmp(&b.row.start));
            for pair in on_line.windows(2) {
                assert!(pair[0].row.end <= pair[1].row.start + 0.5, "overlap on line {line}: {:?} vs {:?}", pair[0].row, pair[1].row);
            }
        }
        assert_eq!(tr.overflow_running, 3);
        assert_eq!(tr.overflow_failed, 1);
        assert_eq!(tr.overflow_label(), Some(("+3 run +1".into(), true)));
        assert!(tr.overflow_detail().contains("4 more not on track"));
        let (layout, _) = p.track_layout();
        let hi = p.tracks.iter().position(|t| t.here).unwrap();
        let hit = p.track_overflow_hit_at(layout[hi].0 + 10.0).unwrap();
        assert_eq!(hit.target, TrackTarget::Overflow(hi));
        assert!(hit.task_id.is_none());
        let ws = p.wait_stats();
        assert!(ws.contains("this hour") && !ws.contains("clears in") && !ws.contains("guessed"));
    }
}
