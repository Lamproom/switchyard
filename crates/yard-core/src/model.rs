//! What the daemon tells its clients: the snapshot of every task.

use crate::config::{BoardConfig, OpenOn, TabConfig};
use crate::errors::ErrorHit;
use crate::manifest::Confirm;
use crate::Problem;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Queued,
    Waiting,
    Building,
    Running,
    Ok,
    /// Failed, and nobody has acknowledged it. Older daemons also had "seen".
    #[serde(alias = "seen")]
    Failed,
    /// Also what a phase from a newer daemon reads as.
    #[default]
    #[serde(other)]
    Idle,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Queued => "queued",
            Phase::Waiting => "waiting",
            Phase::Building => "building",
            Phase::Running => "running",
            Phase::Ok => "ok",
            Phase::Failed => "failed",
        }
    }

    pub fn active(self) -> bool {
        matches!(self, Phase::Queued | Phase::Waiting | Phase::Building | Phase::Running)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ok,
    Failed,
    /// A scheduled run that did not happen: its slot passed while the machine
    /// slept, the daemon was down or the last run was still going.
    Missed,
    #[default]
    #[serde(other)]
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct StepInfo {
    /// 1-based.
    pub index: usize,
    pub total: usize,
    pub name: String,
    pub attempt: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LastRun {
    pub outcome: Outcome,
    /// Unix seconds when it ended.
    pub at: f64,
    /// Seconds the build phase took (or the whole run for run-only tasks).
    pub duration: f64,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ParamUse {
    pub value: String,
    pub at: f64,
    pub starred: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ParamView {
    pub name: String,
    pub default: String,
    pub choices: Vec<String>,
    pub history: Vec<ParamUse>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct VariantView {
    pub name: String,
    pub label: String,
    #[serde(deserialize_with = "guard")]
    pub confirm: Confirm,
    /// What it sets, which its guard is for.
    pub params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct GitInfo {
    pub branch: String,
    pub dirty: u32,
    pub ahead: u32,
    pub behind: u32,
    /// The checked-out commit, abbreviated.
    pub head: String,
}

/// What a task with a `target` has put there: its last good run's commit,
/// how far the repo has moved on since, and whether the latest try failed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TargetView {
    /// The manifest's word ("web", "deck").
    pub name: String,
    /// The commit the last good run (or `yard mark`) started on.
    pub sha: Option<String>,
    /// Uncommitted changes in the tree it was built from: what is there is no
    /// commit's.
    pub dirty: u32,
    /// Unix seconds that run ended.
    pub at: Option<f64>,
    /// Commits on the repo's head since `sha`; None until counted, or when
    /// `sha` is no longer in the repo.
    pub behind: Option<u32>,
    /// The latest try's message when it failed after the last good one.
    pub failed: Option<String>,
    /// Unix seconds of that failure.
    pub failed_at: Option<f64>,
}

impl TargetView {
    /// "head", "head+dirty" (the head commit and uncommitted changes), "behind",
    /// "failed", "never" or "unknown" (not counted yet, or its commit is no
    /// longer in the repo): how a chip is drawn.
    pub fn state(&self) -> &'static str {
        if self.failed.is_some() {
            "failed"
        } else if self.sha.is_none() {
            "never"
        } else {
            match self.behind {
                Some(0) if self.dirty > 0 => "head+dirty",
                Some(0) => "head",
                Some(_) => "behind",
                None => "unknown",
            }
        }
    }

    /// What is there, as a commit: "abc1234", "abc1234+dirty".
    pub fn commit(&self) -> String {
        let sha = self.sha.as_deref().unwrap_or_default();
        if self.dirty > 0 {
            format!("{sha}+dirty")
        } else {
            sha.to_string()
        }
    }

    /// The chip's words: "web ●", "web head+dirty", "deck 23▼", "deck ✕", and a
    /// dash for nothing yet.
    pub fn chip(&self) -> String {
        match self.state() {
            "failed" => format!("{} ✕", self.name),
            "never" => format!("{} –", self.name),
            "behind" => format!("{} {}▼", self.name, self.behind.unwrap_or(0)),
            "unknown" => format!("{} ?", self.name),
            "head+dirty" => format!("{} head+dirty", self.name),
            _ => format!("{} ●", self.name),
        }
    }

    /// The chip's tooltip: what is there, and since when.
    pub fn detail(&self, now: f64) -> String {
        let when = |at: Option<f64>| at.map(|a| ago(now - a)).unwrap_or_default();
        let sha = match self.dirty {
            0 => self.commit(),
            1 => format!("{} and 1 uncommitted change", self.sha.as_deref().unwrap_or_default()),
            n => format!("{} and {n} uncommitted changes", self.sha.as_deref().unwrap_or_default()),
        };
        let has = match (&self.sha, self.state()) {
            (None, _) => format!("{}: nothing delivered yet", self.name),
            (_, "behind") => format!("{}: {sha}, {} commits behind head ({})", self.name, self.behind.unwrap_or(0), when(self.at)),
            (_, "unknown") => format!("{}: {sha} ({}), not yet counted against head", self.name, when(self.at)),
            _ => format!("{}: {sha} ({})", self.name, when(self.at)),
        };
        match &self.failed {
            Some(m) => format!("{has}\nlast try failed: {m} ({})", when(self.failed_at)),
            None => has,
        }
    }

    /// The worst of several, for a tile's edge: "failed", then "behind", else "".
    pub fn worst(all: &[TargetView]) -> &'static str {
        if all.iter().any(|t| t.state() == "failed") {
            "failed"
        } else if all.iter().any(|t| t.state() == "behind") {
            "behind"
        } else {
            ""
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TaskView {
    pub id: String,
    pub label: String,
    pub description: String,
    pub tags: Vec<String>,
    pub pin: Option<i64>,
    pub heavy: bool,
    #[serde(deserialize_with = "guard")]
    pub confirm: Confirm,
    /// The guard on stopping it now: the one the run in flight went through.
    #[serde(deserialize_with = "guard")]
    pub stop_confirm: Confirm,
    /// On the Shelf (manifest `shelf = true` or moved there by hand).
    pub shelf: bool,
    /// Unpinned and unused for `shelf.stale_days`.
    pub stale: bool,
    pub phase: Phase,
    /// Unix seconds when the current phase began.
    pub since: f64,
    pub step: Option<StepInfo>,
    pub message: Option<String>,
    pub error: Option<ErrorHit>,
    pub mem: Option<u64>,
    pub cpu: Option<f32>,
    pub mem_history: Vec<u64>,
    pub last: Option<LastRun>,
    /// Median of recent successful build durations, in seconds.
    pub typical: Option<f64>,
    pub params: Vec<ParamView>,
    pub variants: Vec<VariantView>,
    pub has_clean: bool,
    pub has_run: bool,
    pub log: String,
    pub dir: String,
    pub git: Option<GitInfo>,
    pub last_used: Option<f64>,
    pub frecency: f64,
    pub queue_pos: Option<usize>,
    pub command: String,
    /// The task's schedule as written, when it runs on its own.
    pub schedule: Option<String>,
    /// Unix seconds of the next scheduled run.
    pub next_run: Option<f64>,
    /// The next run as a board shows it: "03:00", "Tue 03:00", "Dec 1".
    pub next_label: Option<String>,
    /// Scheduled runs that did not happen, and nothing has finished since.
    pub overdue: Option<Overdue>,
    /// Its schedule waits for `yard approve`.
    pub approval: Option<Approval>,
    /// A systemd timer Switchyard only watches: no steps, params or variants.
    pub watched: bool,
    /// Where this task delivers the repo (manifest `target`), and what it has.
    pub target: Option<TargetView>,
    /// Every target of the tasks in this task's directory (its own too), by
    /// name: the chips a tile shows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub repo_targets: Vec<TargetView>,
    /// The place its run is on (an exec from a repo with `[remote]`); none
    /// while it is here or waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// Another machine's task, as a peer's link shows it here: that machine's
    /// name. Its id is then `<machine>.<id>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// That machine's link is down: since when (unix seconds, this machine's
    /// clock). What the task shows is the last it heard.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable: Option<f64>,
    /// Its build has gone this long with no new output and no CPU, past
    /// `mainline.stall`: since when (unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled: Option<f64>,
}

impl TaskView {
    /// This task as another machine's board shows it: `<peer>.<id>`, with
    /// what only matters where it runs (its paths, command, parameters,
    /// memory and use) left out, so a peer's copy stays small and changes
    /// only when its state does.
    pub fn for_peer(&self, peer: &str) -> TaskView {
        TaskView {
            id: format!("{peer}.{}", self.id),
            label: self.label.clone(),
            description: self.description.clone(),
            tags: self.tags.clone(),
            heavy: self.heavy,
            confirm: self.confirm,
            stop_confirm: self.stop_confirm,
            phase: self.phase,
            since: self.since,
            step: self.step.clone(),
            message: self.message.clone(),
            error: self.error.clone(),
            last: self.last.clone(),
            typical: self.typical,
            variants: self.variants.clone(),
            has_run: self.has_run,
            schedule: self.schedule.clone(),
            next_run: self.next_run,
            next_label: self.next_label.clone(),
            overdue: self.overdue.clone(),
            watched: self.watched,
            stalled: self.stalled,
            machine: Some(peer.to_string()),
            ..Default::default()
        }
    }
}

/// A repo's schedule that does not run before someone approved it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Approval {
    /// "new", or "changed" since it was approved.
    pub state: String,
    /// The manifest it is in.
    pub file: String,
    /// What would run, line by line.
    pub what: Vec<String>,
}

/// Scheduled runs that did not happen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Overdue {
    /// Unix seconds of the first one's slot.
    pub at: f64,
    pub runs: u32,
    /// That slot as a board shows it: "03:00", "Tue 03:00", "Nov 24".
    pub label: String,
    /// Why, in words.
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct MainlineView {
    /// The oldest build on the main line.
    pub current: Option<String>,
    /// Builds sharing the line with `current`, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub beside: Vec<String>,
    pub queue: Vec<String>,
    pub waiting_memory: bool,
    pub mem_available: u64,
    pub mem_total: u64,
    pub min_free: u64,
    pub cap: u64,
    /// Memory used by the builds on the line, together (`cap` is theirs
    /// together too while any run).
    pub current_mem: Option<u64>,
    /// When each job on the line (the current one and every queued one) was
    /// asked for, in unix seconds.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub asked: BTreeMap<String, f64>,
    /// Heavy runs that ended within the last hour, oldest first: the past
    /// half of a board's timeline.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<LineRun>,
    /// How many builds may share the line here (`mainline.max_jobs`).
    pub max_jobs: usize,
    /// Here can take no more now, as the scheduler last found it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub full: bool,
    /// Every place gets a card and a track, idle ones too
    /// (`mainline.show_idle_places`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub show_idle_places: bool,
    /// For each queued job while places are configured: the lanes it may
    /// use and why it waits.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub waits: BTreeMap<String, LineWait>,
}

/// Why a queued job waits, as the scheduler found its lanes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LineWait {
    /// The lanes it may take, in the order it tries them ("here" for here).
    pub lanes: Vec<String>,
    /// What each lane said, in that order: "hoarfrost full", "rime down
    /// (no_grant: YARD_SSH_KEY)".
    pub why: Vec<String>,
}

/// A finished run on the main line, as the timeline draws it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LineRun {
    pub task: String,
    pub label: String,
    /// The place it ran on; none for here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// Unix seconds: asked for, started on the line, ended.
    pub asked: f64,
    pub started: f64,
    pub ended: f64,
    pub outcome: Outcome,
    /// Its exit code, when it failed.
    #[serde(skip_serializing_if = "is_zero")]
    pub code: i32,
    /// The first real error its log showed (a failing test), when it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn is_zero(n: &i32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Aggregate {
    pub phase: Phase,
    pub failed: Vec<String>,
    pub building: Vec<String>,
    pub queued: Vec<String>,
    pub running: Vec<String>,
    pub ok: Vec<String>,
    /// Quiet tasks whose scheduled run did not happen.
    pub overdue: Vec<String>,
    /// Probes that are down. As red as a failed task.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub down: Vec<String>,
    /// Files with a problem. They want someone as an overdue task does.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

impl Aggregate {
    /// The most urgent state wins: failed, building, queued, running, ok, idle.
    pub fn from_tasks(tasks: &[TaskView]) -> Aggregate {
        Self::from_items(tasks.iter().map(|t| (t.label.as_str(), t.phase, crate::status::overdue(t).is_some())))
    }

    /// Aggregates `(label, phase, overdue)` tuples without constructing full
    /// `TaskView` values.
    pub fn from_items<'a>(items: impl IntoIterator<Item = (&'a str, Phase, bool)>) -> Aggregate {
        let mut a = Aggregate::default();
        for (label, phase, overdue) in items {
            if overdue {
                a.overdue.push(label.to_string());
            }
            match phase {
                Phase::Failed => a.failed.push(label.to_string()),
                Phase::Building => a.building.push(label.to_string()),
                Phase::Queued | Phase::Waiting => a.queued.push(label.to_string()),
                Phase::Running => a.running.push(label.to_string()),
                Phase::Ok => a.ok.push(label.to_string()),
                _ => {}
            }
        }
        a.phase = if !a.failed.is_empty() {
            Phase::Failed
        } else if !a.building.is_empty() {
            Phase::Building
        } else if !a.queued.is_empty() {
            Phase::Queued
        } else if !a.running.is_empty() {
            Phase::Running
        } else if !a.ok.is_empty() {
            Phase::Ok
        } else {
            Phase::Idle
        };
        a
    }

    /// Adds what is wrong and is no task: probes that are down, files with a
    /// problem.
    pub fn add_beside(&mut self, down: impl IntoIterator<Item = String>, problems: impl IntoIterator<Item = String>) {
        self.down.extend(down);
        for p in problems {
            if !self.problems.contains(&p) {
                self.problems.push(p);
            }
        }
        if !self.down.is_empty() {
            self.phase = Phase::Failed;
        }
    }

    /// The state as the bar shows it: the phase, or "overdue" when nothing
    /// more urgent than a running task is going on.
    pub fn class(&self) -> &'static str {
        let waits = !self.overdue.is_empty() || !self.problems.is_empty();
        if waits && matches!(self.phase, Phase::Running | Phase::Ok | Phase::Idle) {
            "overdue"
        } else {
            self.phase.as_str()
        }
    }

    pub fn tooltip(&self) -> String {
        let mut out = String::new();
        let mut add = |label: &str, v: &[String]| {
            if v.is_empty() {
                return;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(label);
            out.push_str(": ");
            for (i, item) in v.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(item);
            }
        };
        add("failed", &self.failed);
        add("down", &self.down);
        add("building", &self.building);
        add("queued", &self.queued);
        add("overdue", &self.overdue);
        add("problem in", &self.problems);
        add("running", &self.running);
        add("ok", &self.ok);
        if out.is_empty() {
            "Switchyard: all quiet".into()
        } else {
            out
        }
    }

    pub fn count(&self) -> usize {
        if self.class() == "overdue" {
            return self.overdue.len() + self.problems.len();
        }
        match self.phase {
            Phase::Failed => self.failed.len() + self.down.len(),
            Phase::Building => self.building.len(),
            Phase::Queued => self.queued.len(),
            Phase::Running => self.running.len(),
            Phase::Ok => self.ok.len(),
            _ => 0,
        }
    }
}

/// `[board]` as a board gets it. Not [`BoardConfig`], which refuses keys it
/// does not know: a newer daemon may send some.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BoardView {
    pub width: u32,
    pub font: Option<String>,
    pub bar_namespace: String,
    pub max_height: f64,
    pub gap: i32,
    /// An unknown value from a newer daemon reads as the Overview.
    #[serde(deserialize_with = "open_on_or_default")]
    pub open_on: OpenOn,
}

fn open_on_or_default<'de, D: serde::Deserializer<'de>>(d: D) -> Result<OpenOn, D::Error> {
    Ok(OpenOn::deserialize(d).unwrap_or_default())
}

impl Default for BoardView {
    fn default() -> Self {
        BoardView::from(&BoardConfig::default())
    }
}

impl From<&BoardConfig> for BoardView {
    fn from(c: &BoardConfig) -> Self {
        BoardView {
            width: c.width,
            font: c.font.clone(),
            bar_namespace: c.bar_namespace.clone(),
            max_height: c.max_height,
            gap: c.gap,
            open_on: c.open_on,
        }
    }
}

/// `[[tab]]` as a board gets it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TabView {
    pub name: String,
    pub tags: Vec<String>,
}

impl From<&TabConfig> for TabView {
    fn from(c: &TabConfig) -> Self {
        TabView { name: c.name.clone(), tags: c.tags.clone() }
    }
}

/// A guard this version does not know is the strictest one it does.
fn guard<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Confirm, D::Error> {
    struct ConfirmVisitor;
    impl<'de> serde::de::Visitor<'de> for ConfirmVisitor {
        type Value = Confirm;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a confirmation guard string")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Confirm, E> {
            Ok(match v {
                "none" => Confirm::None,
                "hold" => Confirm::Hold,
                "type" => Confirm::Type,
                _ => Confirm::Type,
            })
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Confirm, E> {
            Ok(Confirm::Type)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Confirm, E> {
            Ok(Confirm::Type)
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Confirm, E> {
            Ok(Confirm::Type)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Confirm, E> {
            Ok(Confirm::Type)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Confirm, E> {
            Ok(Confirm::Type)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Confirm, E> {
            Ok(Confirm::Type)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Confirm, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(Confirm::Type)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Confirm, A::Error> {
            while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
            Ok(Confirm::Type)
        }
    }
    d.deserialize_any(ConfirmVisitor)
}

/// A host's system battery, read from Linux `/sys/class/power_supply`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostBattery {
    /// Charge percentage, 0..=100.
    pub percent: u8,
    pub charging: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Snapshot {
    /// The daemon's [`crate::protocol::VERSION`]; 0 from one that had none.
    pub version: u32,
    pub tasks: Vec<TaskView>,
    pub mainline: MainlineView,
    pub aggregate: Aggregate,
    pub tabs: Vec<TabView>,
    pub problems: Vec<Problem>,
    pub board: BoardView,
    pub has_editor: bool,
    pub has_terminal: bool,
    /// Bumps whenever a run finishes, so a board knows to refresh history.
    pub history_rev: u64,
    /// Row counts for the Inspection tab; `None` when it is not configured.
    pub inspection: Option<crate::inspect::InspectionCounts>,
    /// Unix seconds on the daemon's clock, so clients can correct for skew.
    pub now: f64,
    /// Each configured place, in the order they are filled.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub places: Vec<PlaceView>,
    /// Each probe, in id order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<ProbeView>,
    /// Each peer this daemon links to, in the config's order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerView>,
    /// What this machine is called among its peers (`[summary] name`, else
    /// its host name).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub machine: String,
    /// This machine as a place (`[serve]`): its `served` lane, which its
    /// peers read to choose where an exec goes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serve: Option<PlaceView>,
    /// Local Roundhouse compact lamp view (`View`), when `rh.sock` answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<serde_json::Value>,
    /// Local host battery, when `/sys/class/power_supply` exposes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery: Option<HostBattery>,
}

/// Another machine's daemon, as its link shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct PeerView {
    pub name: String,
    pub host: String,
    /// "connecting", "up" or "down".
    pub state: String,
    /// Since when it has stood so (unix seconds, this machine's clock).
    pub since: f64,
    /// Why it is down: what ssh or the far end said.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// Whether its tasks can be run, stopped and acknowledged from here.
    pub attended: bool,
    /// Its own summary, as of its last snapshot; kept while it is down.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<crate::summary::MachineSummary>,
    /// Records copied from its History.
    pub runs: usize,
    /// Its tasks as of its last snapshot (see [`TaskView::for_peer`]), each
    /// with `unreachable` set while its link is down; kept while it is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<TaskView>,
    /// Its probes as of its last snapshot (see [`ProbeView::steady`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<ProbeView>,
    /// Its Roundhouse compact lamp view (`View`), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<serde_json::Value>,
}

/// A probe and where it stands.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ProbeView {
    pub id: String,
    pub label: String,
    /// "http", "tcp", "ping" or "cmd", and what it is pointed at.
    pub kind: String,
    pub target: String,
    pub status: crate::probe::Status,
    /// Unix seconds: since when it has stood so.
    pub since: f64,
    /// Why it is down or held; the last failure while it is up.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// Failures in a row so far, and how many make it down.
    pub fails: u32,
    pub fails_down: u32,
    /// When it was last checked, and how long that took in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ms: Option<f64>,
    /// When it is checked next.
    pub next: f64,
    /// Seconds between checks; 0 from a daemon before 0.8.0.
    pub every: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl ProbeView {
    /// The probe without what moves at every check (when it was checked, how
    /// long that took, when it is checked next): another machine's copy,
    /// which then changes only when the probe's state does.
    pub fn steady(&self) -> ProbeView {
        ProbeView { checked: None, ms: None, next: 0.0, ..self.clone() }
    }
}

/// A place: another machine whose Docker takes execs, as a lane of the main
/// line.
/// A job's memory on a place, in bytes: its cap (what it asked for), what it
/// uses now and the most it has used this run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct JobMem {
    pub asked: u64,
    pub used: u64,
    pub peak: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct PlaceView {
    pub name: String,
    pub host: String,
    /// "up", "down", "checking" or "unknown" (not reached yet).
    pub state: String,
    /// Why it is down: the first line its `ssh` or Docker said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Unix seconds: when the state was learned, and until when a down place
    /// is skipped.
    pub since: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<f64>,
    /// Tasks whose runs are on it now, oldest first.
    pub jobs: Vec<String>,
    pub max_jobs: usize,
    /// What its jobs may use together, and what they use (from `docker
    /// stats`); none until it has been reached.
    pub cores: Option<f32>,
    pub cores_used: f32,
    pub mem: Option<u64>,
    pub mem_used: u64,
    /// The memory caps its jobs asked for together.
    pub mem_asked: u64,
    /// What its jobs may come to use together by the place's own rules (each
    /// at its usual cores, or what it uses now when that is more; its memory
    /// at twice its most, never past its cap): what it judges its room by,
    /// so a machine sending it a job judges the same. None from a Switchyard
    /// before 0.13.1, which judged by `cores_used` and `mem_asked`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cores_load: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_load: Option<u64>,
    /// A job there is too new to judge (no record, not yet `SETTLE_SECS`
    /// old): it takes nothing more until it is.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unjudged: bool,
    /// Each job's memory, by task: what it asked for against what it uses.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub job_mem: BTreeMap<String, JobMem>,
    /// Cores each of its jobs uses, by task (from `docker stats`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub job_cores: BTreeMap<String, f32>,
    /// It can take no more now, as the scheduler decides it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub full: bool,
    /// When it was down within the last hour: (from, to) in unix seconds,
    /// oldest first; a stretch still going ends now.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub downs: Vec<(f64, f64)>,
    /// The volume names it offers, and its GPU.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
    /// For the `served` lane: whose run each of its jobs is, by task.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub from: BTreeMap<String, ServedFrom>,
}

/// The machine a served job came from, and its run there.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ServedFrom {
    /// The requester's daemon, as it marks its own (`yard.owner`).
    pub owner: String,
    pub run: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ShelfItem {
    pub name: String,
    pub desc: String,
    pub cmd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ShelfData {
    pub tools: Vec<ShelfItem>,
    pub binds: Vec<ShelfItem>,
}

pub use bar_anchor::{Anchor, Edge};

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// "4:12", "1:02:09".
pub fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// "just now", "6m ago", "2h ago", "yesterday", "3d ago".
pub fn ago(secs: f64) -> String {
    let s = secs.max(0.0);
    if s < 45.0 {
        "just now".into()
    } else if s < 3600.0 {
        format!("{}m ago", (s / 60.0).round().max(1.0) as u64)
    } else if s < 86400.0 {
        format!("{}h ago", (s / 3600.0).round() as u64)
    } else if s < 2.0 * 86400.0 {
        "yesterday".into()
    } else {
        format!("{}d ago", (s / 86400.0) as u64)
    }
}

/// "1m 52s", "48s", "1h 3m".
pub fn duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{}h {}m", s / 3600, (s / 60) % 60)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_board_reads_an_open_on_it_does_not_know_as_the_overview() {
        use super::{BoardView, OpenOn};
        let v: BoardView = serde_json::from_str(r#"{"open_on":"someday"}"#).unwrap();
        assert_eq!(v.open_on, OpenOn::Overview);
        let v: BoardView = serde_json::from_str(r#"{"open_on":"last"}"#).unwrap();
        assert_eq!(v.open_on, OpenOn::Last);
        assert_eq!(serde_json::from_str::<BoardView>("{}").unwrap().open_on, OpenOn::Overview);
    }

    #[test]
    fn targets_draw_by_what_the_place_has() {
        let t = |sha: Option<&str>, behind: Option<u32>, failed: Option<&str>| TargetView {
            name: "deck".into(),
            sha: sha.map(String::from),
            at: Some(0.0),
            behind,
            failed: failed.map(String::from),
            failed_at: Some(10.0),
            ..Default::default()
        };
        let head = t(Some("abc1234"), Some(0), None);
        let behind = t(Some("abc1234"), Some(23), None);
        let failed = t(Some("abc1234"), Some(0), Some("deck offline"));
        let never = t(None, None, None);
        let uncounted = t(Some("abc1234"), None, None);
        assert_eq!((uncounted.state(), uncounted.chip()), ("unknown", "deck ?".to_string()));
        assert_eq!((head.state(), head.chip()), ("head", "deck ●".to_string()));
        assert_eq!((behind.state(), behind.chip()), ("behind", "deck 23▼".to_string()));
        assert_eq!((failed.state(), failed.chip()), ("failed", "deck ✕".to_string()));
        assert_eq!((never.state(), never.chip()), ("never", "deck –".to_string()));
        assert!(behind.detail(3600.0).contains("23 commits behind"));
        assert!(failed.detail(3600.0).contains("last try failed: deck offline"));
        assert_eq!(TargetView::worst(&[head.clone(), behind.clone()]), "behind");
        assert_eq!(TargetView::worst(&[behind, failed]), "failed");
        let dirty = TargetView { dirty: 2, ..head.clone() };
        assert_eq!((dirty.state(), dirty.chip()), ("head+dirty", "deck head+dirty".to_string()));
        assert!(dirty.detail(3600.0).contains("abc1234 and 2 uncommitted changes"), "{}", dirty.detail(3600.0));
        let stale = TargetView { dirty: 1, behind: Some(3), ..head.clone() };
        assert_eq!((stale.state(), stale.commit()), ("behind", "abc1234+dirty".to_string()));
        assert_eq!(TargetView::worst(&[head, never, dirty]), "");
    }
    use super::*;

    #[test]
    fn a_snapshot_from_another_version_still_reads() {
        // From before some fields, and from after others.
        let s: Snapshot = serde_json::from_str(
            r#"{"tasks":[
                 {"id":"a","phase":"levitating","confirm":"retina","colour":7,"last":{"outcome":"shelved","at":1}},
                 {"id":"b","variants":[{"name":"v","confirm":"hold"}]}],
                "tabs":[{"name":"All","icon":"x"}],
                "board":{"width":700,"blur":3},
                "mainline":{"queue":["a"],"lanes":2},
                "weather":"fine"}"#,
        )
        .unwrap();
        assert_eq!((s.version, s.tasks.len(), s.board.width), (0, 2, 700));
        assert_eq!((s.tasks[0].phase, s.tasks[0].confirm), (Phase::Idle, Confirm::Type));
        assert_eq!(s.tasks[0].last.as_ref().unwrap().outcome, Outcome::Stopped);
        assert_eq!((s.tasks[1].confirm, s.tasks[1].variants[0].confirm), (Confirm::None, Confirm::Hold));
        assert_eq!((s.board.gap, s.mainline.queue.len()), (BoardView::default().gap, 1));
        let back: Snapshot = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn overdue_is_not_failed() {
        let late = TaskView { label: "nightly".into(), overdue: Some(Overdue::default()), ..Default::default() };
        let t = |phase| TaskView { label: "x".into(), phase, ..Default::default() };
        let class = |tasks: &[TaskView]| Aggregate::from_tasks(tasks).class();
        assert_eq!(class(&[late.clone(), t(Phase::Running), t(Phase::Ok)]), "overdue");
        assert_eq!(class(&[late.clone(), t(Phase::Building)]), "building");
        assert_eq!(class(&[late.clone(), t(Phase::Failed)]), "failed");
        let a = Aggregate::from_tasks(&[late.clone(), t(Phase::Running)]);
        assert_eq!((a.phase, a.count()), (Phase::Running, 1));
        assert!(a.tooltip().contains("overdue: nightly"));
        // It is being dealt with.
        assert_eq!(class(&[TaskView { phase: Phase::Building, ..late }]), "building");
        assert_eq!(serde_json::from_str::<Outcome>("\"missed\"").unwrap(), Outcome::Missed);
    }

    #[test]
    fn formatting() {
        assert_eq!(clock(252.0), "4:12");
        assert_eq!(clock(3729.0), "1:02:09");
        assert_eq!(ago(10.0), "just now");
        assert_eq!(ago(360.0), "6m ago");
        assert_eq!(ago(7200.0), "2h ago");
        assert_eq!(ago(90000.0), "yesterday");
        assert_eq!(ago(3.0 * 86400.0), "3d ago");
        assert_eq!(duration(112.0), "1m 52s");
        assert_eq!(duration(48.0), "48s");
    }
}
