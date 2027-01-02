//! What `yard serve` hands the Android viewer app.
//!
//! A `Screen` holds the snapshot already digested through `yard_core`'s own
//! planning helpers (`line::plan`, `overview::needs`, `overview::coming`,
//! `grid::swarm`, `grid::chips`, `grid::chip_order`, `grid::monitors`), plus
//! the active `bar-anchor` palette. The phone draws it without duplicating
//! scheduling, chip, or status rules.

use crate::grid::{self, ChipKind};
use crate::history::{self, Day, GitRef, RunRecord, StepTime, Trigger, WeekStats};
use crate::line::{self, Lamp as DepotLamp, RowKind};
use crate::logtail::{self, LogChunk};
use crate::model::{HostBattery, LastRun, LineRun, Outcome, PeerView, Phase, PlaceView, ProbeView, Snapshot, StepInfo, TaskView};
use crate::overview::{self, NeedKind};
use crate::probe::Status as ProbeStatus;
use crate::protocol::HistoryData;
use crate::status;
use crate::Problem;
use bar_anchor::palette::{self, Palette, ThemeId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Wire format version. Raised only when a change breaks an older phone.
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WirePalette {
    pub panel: String,
    pub well: String,
    pub tile: String,
    pub tile_hover: String,
    pub border: String,
    pub fg: String,
    pub bright: String,
    pub dim: String,
    pub accent: String,
    pub ok: String,
    pub warn: String,
    pub burn: String,
    pub bad: String,
    pub violet: String,
    pub frost: String,
    pub blue: String,
}

impl WirePalette {
    pub fn from_palette(p: &Palette) -> WirePalette {
        WirePalette {
            panel: palette::hex(p.panel),
            well: palette::hex(p.well),
            tile: palette::hex(p.tile),
            tile_hover: palette::hex(p.tile_hover),
            border: palette::hex(p.border),
            fg: palette::hex(p.fg),
            bright: palette::hex(p.bright),
            dim: palette::hex(p.dim),
            accent: palette::hex(p.accent),
            ok: palette::hex(p.go),
            warn: palette::hex(p.caution),
            burn: palette::hex(p.burn),
            bad: palette::hex(p.stop),
            violet: palette::hex(p.violet),
            frost: palette::hex(p.frost),
            blue: palette::hex(p.blue),
        }
    }

    pub fn active() -> WirePalette {
        Self::from_palette(&palette::active())
    }

    pub fn nord() -> WirePalette {
        Self::from_palette(&Palette::for_theme(ThemeId::Nord))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LampLine {
    /// "idle", "ok", "running", "queued", "building", "overdue", "failed" or
    /// "offline".
    pub state: String,
    pub count: usize,
    pub tooltip: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct HeadlineLine {
    pub active: usize,
    pub queued: usize,
    pub clears_in: f64,
    pub guessed: usize,
    pub summary: String,
    pub stats: String,
    pub idle_summary: String,
    pub mem_used: Option<u64>,
    pub mem_cap: u64,
    pub mem_available: u64,
    pub mem_total: u64,
    pub waiting_memory: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DownLine {
    pub reason: String,
    pub for_secs: f64,
    pub retry_in: Option<f64>,
    pub when: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct FailureLine {
    pub id: String,
    pub ago: f64,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DepotJobLine {
    pub id: String,
    pub what: String,
    pub from: String,
    pub right: String,
    pub progress: Option<f64>,
    pub waiting: bool,
    pub long: bool,
    pub detail: String,
    pub step: Option<String>,
    pub since: Option<f64>,
    pub usual: Option<f64>,
    pub mem_used: Option<u64>,
    pub mem_peak: Option<u64>,
    pub mem_cap: Option<u64>,
    pub cores: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DepotLine {
    pub name: String,
    pub here: bool,
    /// "idle", "busy" or "down".
    pub lamp: String,
    pub full: bool,
    pub checking: bool,
    pub word: Option<String>,
    pub load: f64,
    pub cores: Option<f32>,
    pub cores_used: f32,
    pub mem: Option<u64>,
    pub mem_used: u64,
    pub mem_asked: u64,
    pub max_jobs: usize,
    pub down: Option<DownLine>,
    pub jobs: Vec<DepotJobLine>,
    pub more: usize,
    /// "ok", "failed", "stopped", "running" or "next".
    pub ticks: Vec<String>,
    pub runs: usize,
    pub failed: Option<FailureLine>,
    pub foot: String,
    pub foot_bad: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct CarLine {
    pub id: String,
    pub what: String,
    pub from: String,
    pub subtitle: String,
    pub place: Option<usize>,
    pub waited: f64,
    pub running: Option<f64>,
    pub usual: Option<f64>,
    pub eta: f64,
    pub progress: Option<f64>,
    pub step: Option<String>,
    pub long_wait: bool,
    pub left: String,
    pub right: String,
    pub detail: String,
    pub since: Option<f64>,
    pub mem_used: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct StrandedLine {
    pub id: String,
    pub what: String,
    pub from: String,
    pub waited: f64,
    pub waiting: String,
    pub why: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct BarLine {
    pub id: String,
    pub label: String,
    pub what: String,
    pub from: String,
    pub asked: f64,
    pub start: f64,
    pub end: f64,
    /// "ok", "failed", "stopped", "running" or "next".
    pub kind: String,
    pub line: usize,
    pub guessed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TrackLine {
    pub name: String,
    pub here: bool,
    /// "idle", "busy" or "down".
    pub lamp: String,
    pub word: Option<String>,
    pub word_bad: bool,
    pub lines: usize,
    pub bars: Vec<BarLine>,
    pub downs: Vec<[f64; 2]>,
    pub down_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TickLine {
    pub at: f64,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct NeedLine {
    pub id: String,
    /// "failed", "missed" or "approval".
    pub kind: String,
    pub mark: String,
    pub label: String,
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ComingLine {
    pub id: String,
    pub label: String,
    pub machine: Option<String>,
    pub next_run: f64,
    pub next_label: String,
    pub schedule: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ChipLine {
    pub name: String,
    /// "tags", "machine" or "monitors".
    pub kind: String,
    pub configured: bool,
    pub count: usize,
    pub failed: usize,
    pub unreachable: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TargetLine {
    pub name: String,
    pub state: String,
    pub chip: String,
    pub commit: String,
    pub behind: Option<u32>,
    pub at: Option<f64>,
    pub failed: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TaskLine {
    pub id: String,
    pub label: String,
    pub subtitle: String,
    pub description: String,
    pub machine: Option<String>,
    pub place: Option<String>,
    pub tags: Vec<String>,
    pub chips: Vec<String>,
    pub phase: String,
    pub since: f64,
    pub status_line: String,
    pub step: Option<StepInfo>,
    pub typical: Option<f64>,
    pub mem: Option<u64>,
    pub cpu: Option<f32>,
    pub last: Option<LastRun>,
    pub next_run: Option<f64>,
    pub next_label: Option<String>,
    pub overdue: bool,
    pub approval: bool,
    pub target: Option<TargetLine>,
    pub watched: bool,
    pub shelf: bool,
    pub stale: bool,
    pub unreachable: Option<f64>,
    pub error_text: Option<String>,
    pub error_loc: Option<String>,
    pub is_exec: bool,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ProbeLine {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub target: String,
    pub status: String,
    pub since: f64,
    pub line: String,
    pub reason: String,
    pub ms: Option<f64>,
    pub after: Option<String>,
    pub fails: u32,
    pub fails_down: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct MonitorGroupLine {
    pub machine: String,
    pub peer: bool,
    pub unreachable: Option<f64>,
    pub link_words: String,
    pub probes: Vec<ProbeLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct MachineLine {
    pub name: String,
    pub here: bool,
    /// "up", "down" or "connecting".
    pub state: String,
    pub since: f64,
    pub link_words: String,
    pub reason: String,
    /// "green", "amber", "red" or "grey".
    pub lamp: String,
    pub tasks_count: usize,
    pub failing_count: usize,
    pub running_count: usize,
    pub probes_up: usize,
    pub probes_down: usize,
    pub probes_held: usize,
    pub health_level: Option<String>,
    pub health_reasons: Vec<String>,
    pub battery: Option<HostBattery>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Screen {
    pub wire: u32,
    pub version: u64,
    /// The daemon does not answer: the rest is how things stood before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub away: bool,
    pub read_only: bool,
    pub now: f64,
    pub machine: String,
    pub lamp: LampLine,
    pub headline: HeadlineLine,
    pub depots: Vec<DepotLine>,
    pub cars: Vec<CarLine>,
    pub stranded: Vec<StrandedLine>,
    pub tracks: Vec<TrackLine>,
    pub span: [f64; 2],
    pub ticks: Vec<TickLine>,
    pub notices: Vec<String>,
    /// Heavy runs finished within the last hour (used to detect completed `exec.*` runs).
    pub recent: Vec<LineRun>,
    pub needs: Vec<NeedLine>,
    pub coming: Vec<ComingLine>,
    pub chips: Vec<ChipLine>,
    pub tasks: Vec<TaskLine>,
    pub monitors: Vec<MonitorGroupLine>,
    pub machines: Vec<MachineLine>,
    pub problems: Vec<Problem>,
    pub history_rev: u64,
    pub inspection_configured: bool,
    pub palette: WirePalette,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct GlanceJob {
    pub id: String,
    pub label: String,
    pub from: String,
    pub place: Option<String>,
    pub step: Option<String>,
    pub since: Option<f64>,
    pub usual: Option<f64>,
    pub progress: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct GlanceProbe {
    pub machine: String,
    pub id: String,
    pub label: String,
    pub status: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct GlancePeer {
    pub name: String,
    pub since: f64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Glance {
    pub wire: u32,
    pub version: u64,
    /// As in [`Screen::away`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub away: bool,
    pub now: f64,
    pub machine: String,
    pub lamp: LampLine,
    pub active_count: usize,
    pub queued_count: usize,
    pub clears_in: f64,
    pub summary: String,
    pub active: Vec<GlanceJob>,
    pub needs: Vec<NeedLine>,
    pub probes_down: Vec<GlanceProbe>,
    pub peers_down: Vec<GlancePeer>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LogReply {
    pub id: String,
    pub run: Option<u64>,
    pub from: u64,
    pub end: u64,
    /// Which run's log it is: another number than before starts it over.
    pub head: u64,
    pub text: String,
    pub error_line: Option<usize>,
    pub error_text: Option<String>,
    pub phase: String,
    pub active: bool,
}

fn depot_lamp(l: DepotLamp) -> &'static str {
    match l {
        DepotLamp::Idle => "idle",
        DepotLamp::Busy => "busy",
        DepotLamp::Down => "down",
    }
}

fn row_kind(k: RowKind) -> &'static str {
    match k {
        RowKind::Ok => "ok",
        RowKind::Failed => "failed",
        RowKind::Stopped => "stopped",
        RowKind::Running => "running",
        RowKind::Next => "next",
    }
}

fn step_label(v: &TaskView) -> Option<String> {
    v.step.as_ref().filter(|s| s.total > 0).map(|s| {
        let attempt = if s.attempt > 1 { format!(" (try {})", s.attempt) } else { String::new() };
        if s.total > 1 {
            format!("{}/{} {}{attempt}", s.index, s.total, s.name)
        } else {
            format!("{}{attempt}", s.name)
        }
    })
}

/// The wording of one reason a machine's lamp gives: Roundhouse's reasons are
/// objects with a `text`, others may be plain strings.
pub fn reason_text(r: &serde_json::Value) -> Option<&str> {
    r.get("text").unwrap_or(r).as_str()
}

fn extract_health(v: Option<&serde_json::Value>) -> (Option<String>, Vec<String>) {
    let Some(lamp) = v.and_then(|h| h.get("lamp")) else {
        return (None, vec![]);
    };
    let level = lamp.get("level").and_then(|x| x.as_str()).map(String::from);
    let reasons = lamp
        .get("reasons")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(reason_text).map(String::from).collect())
        .unwrap_or_default();
    (level, reasons)
}

fn extract_battery(v: Option<&serde_json::Value>) -> Option<HostBattery> {
    let b = v?.get("battery")?;
    let percent = b.get("percent")?.as_u64()?.min(100) as u8;
    let charging = b.get("charging").and_then(|x| x.as_bool()).unwrap_or(false);
    Some(HostBattery { percent, charging })
}

fn error_loc(v: &TaskView) -> Option<String> {
    let e = v.error.as_ref()?;
    let file = e.file.as_deref()?;
    let short = file.rsplit(['/', '\\']).next().unwrap_or(file);
    Some(match e.line {
        Some(l) => format!("{short}:{l}"),
        None => short.to_string(),
    })
}

fn need_lines(tasks: &[&TaskView], now: f64) -> Vec<NeedLine> {
    overview::needs_for(tasks, now)
        .into_iter()
        .map(|n| NeedLine {
            id: n.id,
            kind: match n.kind {
                NeedKind::Failed => "failed",
                NeedKind::Missed => "missed",
                NeedKind::Approval => "approval",
            }
            .into(),
            mark: match n.kind {
                NeedKind::Failed => "✕",
                NeedKind::Missed => "▲",
                NeedKind::Approval => "?",
            }
            .into(),
            label: n.label,
            why: n.why,
        })
        .collect()
}

fn lamp_line(snap: &Snapshot) -> LampLine {
    let agg = &snap.aggregate;
    LampLine { state: agg.class().into(), count: agg.count(), tooltip: agg.tooltip() }
}

fn machine_name_of(snap: &Snapshot) -> String {
    if snap.machine.trim().is_empty() {
        "local".into()
    } else {
        snap.machine.clone()
    }
}

fn job_mem_and_cores(place: Option<&PlaceView>, id: &str) -> (Option<u64>, Option<u64>, Option<u64>, Option<f32>) {
    let Some(pl) = place else {
        return (None, None, None, None);
    };
    let (used, peak, cap) = match pl.job_mem.get(id) {
        Some(m) => (Some(m.used), Some(m.peak), Some(m.asked)),
        None => (None, None, None),
    };
    let cores = pl.job_cores.get(id).copied();
    (used, peak, cap, cores)
}

/// Builds both `Screen` and `Glance` in one pass, sharing the borrowed task
/// list, mainline plan, task index, monitor groups, and need lines.
pub fn build_screen_and_glance(snap: &Snapshot, version: u64, read_only: bool, palette: WirePalette) -> (Screen, Glance) {
    build_screen_inner(snap, version, read_only, palette, true)
}

/// Makes both say that the daemon is away, in the fields an app from before
/// `away` shows too.
pub fn mark_away(screen: &mut Screen, glance: &mut Glance) {
    let say = "Switchyard is not running here: this is how it stood before";
    let lamp = LampLine { state: "offline".into(), count: 0, tooltip: say.into() };
    screen.away = true;
    screen.lamp = lamp.clone();
    screen.notices.insert(0, say.into());
    glance.away = true;
    glance.lamp = lamp;
    glance.summary = "Switchyard is not running".into();
}

pub fn build_screen(snap: &Snapshot, version: u64, read_only: bool, palette: WirePalette) -> Screen {
    build_screen_inner(snap, version, read_only, palette, false).0
}

fn build_screen_inner(snap: &Snapshot, version: u64, read_only: bool, palette: WirePalette, want_glance: bool) -> (Screen, Glance) {
    use std::collections::HashMap;
    let now = snap.now;
    let machine = machine_name_of(snap);
    let plan = line::plan(&snap.mainline, &snap.tasks, &snap.places, now);
    let extra: usize = snap.peers.iter().map(|p| p.tasks.len()).sum();
    let mut all_tasks: Vec<&TaskView> = Vec::with_capacity(snap.tasks.len() + extra);
    all_tasks.extend(snap.tasks.iter());
    for p in &snap.peers {
        all_tasks.extend(p.tasks.iter());
    }
    let task_map: HashMap<&str, &TaskView> = snap.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let task_by_id = |id: &str| task_map.get(id).copied();

    let active_jobs = snap.mainline.current.iter().chain(snap.mainline.beside.iter()).count();
    let headline = HeadlineLine {
        active: active_jobs,
        queued: snap.mainline.queue.len(),
        clears_in: plan.clears_in,
        guessed: plan.guessed,
        summary: plan.summary(),
        stats: plan.stats(),
        idle_summary: plan.idle_summary(),
        mem_used: snap.mainline.current_mem,
        mem_cap: snap.mainline.cap,
        mem_available: snap.mainline.mem_available,
        mem_total: snap.mainline.mem_total,
        waiting_memory: snap.mainline.waiting_memory,
    };

    let depots = plan
        .depots
        .iter()
        .map(|d| {
            let pl = if d.here { None } else { snap.places.iter().find(|p| p.name == d.name) };
            let (foot, foot_bad) = d.foot();
            let (run_all, wait_all) = d.jobs.split_at(d.running.min(d.jobs.len()));
            let jobs = run_all
                .iter()
                .chain(wait_all.iter().take(line::DEPOT_WAITING))
                .map(|j| {
                    let tv = task_by_id(&j.id);
                    let (mem_used, mem_peak, mem_cap, cores) =
                        if d.here { (tv.and_then(|t| t.mem), None, None, tv.and_then(|t| t.cpu)) } else { job_mem_and_cores(pl, &j.id) };
                    DepotJobLine {
                        id: j.id.clone(),
                        what: j.what.clone(),
                        from: j.from.clone(),
                        right: j.right.clone(),
                        progress: j.progress,
                        waiting: j.waiting,
                        long: j.long,
                        detail: j.detail.clone(),
                        step: tv.and_then(step_label),
                        since: tv.map(|t| t.since),
                        usual: tv.and_then(|t| t.typical),
                        mem_used,
                        mem_peak,
                        mem_cap,
                        cores,
                    }
                })
                .collect();
            DepotLine {
                name: d.name.clone(),
                here: d.here,
                lamp: depot_lamp(d.lamp).into(),
                full: d.full,
                checking: d.checking,
                word: d.word().map(String::from),
                load: d.load,
                cores: pl.and_then(|p| p.cores),
                cores_used: pl.map(|p| p.cores_used).unwrap_or(0.0),
                mem: pl.and_then(|p| p.mem),
                mem_used: pl.map(|p| p.mem_used).unwrap_or(snap.mainline.current_mem.unwrap_or(0)),
                mem_asked: pl.map(|p| p.mem_asked).unwrap_or(snap.mainline.cap),
                max_jobs: pl.map(|p| p.max_jobs).unwrap_or(snap.mainline.max_jobs),
                down: d.down.as_ref().map(|dn| DownLine {
                    reason: dn.reason.clone(),
                    for_secs: dn.for_secs,
                    retry_in: dn.retry_in,
                    when: dn.when(),
                }),
                jobs,
                more: d.more,
                ticks: d.ticks.iter().copied().map(|k| row_kind(k).into()).collect(),
                runs: d.runs,
                failed: d.failed.as_ref().map(|f| FailureLine { id: f.id.clone(), ago: f.ago, detail: f.detail.clone() }),
                foot,
                foot_bad,
            }
        })
        .collect();

    let cars = plan
        .cars
        .iter()
        .map(|c| {
            let tv = task_by_id(&c.id);
            let (left, right) = c.meta();
            CarLine {
                id: c.id.clone(),
                what: c.what.clone(),
                from: c.from.clone(),
                subtitle: c.subtitle(),
                place: c.place,
                waited: c.waited,
                running: c.running,
                usual: c.usual,
                eta: c.eta,
                progress: c.progress(),
                step: c.step.clone(),
                long_wait: c.long_wait(),
                left,
                right,
                detail: c.detail(),
                since: tv.map(|t| t.since),
                mem_used: tv.and_then(|t| t.mem),
            }
        })
        .collect();

    let stranded = plan
        .stranded
        .iter()
        .map(|s| StrandedLine {
            id: s.id.clone(),
            what: s.what.clone(),
            from: s.from.clone(),
            waited: s.waited,
            waiting: s.waiting(),
            why: s.why.clone(),
            detail: s.detail.clone(),
        })
        .collect();

    let tracks = plan
        .tracks
        .iter()
        .map(|tr| {
            let (word, word_bad) = match &tr.word {
                Some((w, b)) => (Some(w.clone()), *b),
                None => (None, false),
            };
            TrackLine {
                name: tr.name.clone(),
                here: tr.here,
                lamp: depot_lamp(tr.lamp).into(),
                word,
                word_bad,
                lines: tr.lines.max(1),
                bars: tr
                    .bars
                    .iter()
                    .map(|b| BarLine {
                        id: b.row.id.clone(),
                        label: b.row.label.clone(),
                        what: b.what.clone(),
                        from: b.from.clone(),
                        asked: b.row.asked,
                        start: b.row.start,
                        end: b.row.end,
                        kind: row_kind(b.row.kind).into(),
                        line: b.line,
                        guessed: b.row.guessed,
                        detail: b.detail.clone(),
                    })
                    .collect(),
                downs: tr.downs.iter().map(|&(a, b)| [a, b]).collect(),
                down_note: tr.down_note.clone(),
            }
        })
        .collect();

    let (span_a, span_b) = plan.span();
    let ticks = plan.ticks().into_iter().map(|(at, label)| TickLine { at, label }).collect();

    let needs = need_lines(&all_tasks, now);
    let coming = overview::coming_for(&all_tasks)
        .into_iter()
        .filter_map(|t| {
            Some(ComingLine {
                id: t.id.clone(),
                label: status::name(t),
                machine: t.machine.clone(),
                next_run: t.next_run?,
                next_label: t.next_label.clone().unwrap_or_default(),
                schedule: t.schedule.clone(),
            })
        })
        .collect();

    let raw_chips = grid::chips_for(snap, &all_tasks);
    let chips = raw_chips
        .iter()
        .map(|c| ChipLine {
            name: c.name.clone(),
            kind: match c.kind {
                ChipKind::Tags => "tags",
                ChipKind::Machine => "machine",
                ChipKind::Monitors => "monitors",
            }
            .into(),
            configured: c.configured,
            count: c.count,
            failed: c.failed,
            unreachable: c.unreachable,
        })
        .collect();

    let mut tag_to_chips: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut machine_to_chip: HashMap<&str, &str> = HashMap::new();
    for c in &raw_chips {
        match c.kind {
            ChipKind::Tags => {
                for g in &c.tags {
                    tag_to_chips.entry(g.as_str()).or_default().push(c.name.as_str());
                }
            }
            ChipKind::Machine => {
                machine_to_chip.insert(c.name.as_str(), c.name.as_str());
            }
            ChipKind::Monitors => {}
        }
    }
    let chip_order_map: HashMap<&str, usize> = raw_chips.iter().enumerate().map(|(i, c)| (c.name.as_str(), i)).collect();

    let ordered = grid::chip_order_for(snap, &all_tasks, &raw_chips, &[]);
    let mut seen_chip_idx = vec![0u32; raw_chips.len()];
    let mut chip_gen = 0u32;
    let tasks = ordered
        .into_iter()
        .chain(all_tasks.iter().copied().filter(|t| t.shelf))
        .map(|t| {
            let mut matching_chips: Vec<String> = Vec::new();
            if !t.shelf {
                if let Some(m) = t.machine.as_deref() {
                    if let Some(&name) = machine_to_chip.get(m) {
                        matching_chips.push(name.to_string());
                    }
                } else if !grid::is_exec(t) {
                    chip_gen = chip_gen.wrapping_add(1);
                    if chip_gen == 0 {
                        seen_chip_idx.fill(0);
                        chip_gen = 1;
                    }
                    let mut picked: Vec<usize> = Vec::new();
                    for g in &t.tags {
                        if let Some(names) = tag_to_chips.get(g.as_str()) {
                            for &name in names {
                                if let Some(&ci) = chip_order_map.get(name) {
                                    if seen_chip_idx[ci] != chip_gen {
                                        seen_chip_idx[ci] = chip_gen;
                                        picked.push(ci);
                                    }
                                }
                            }
                        }
                    }
                    picked.sort_unstable();
                    matching_chips.extend(picked.into_iter().map(|ci| raw_chips[ci].name.clone()));
                }
            }
            TaskLine {
                id: t.id.clone(),
                label: t.label.clone(),
                subtitle: status::subtitle(t),
                description: t.description.clone(),
                machine: t.machine.clone(),
                place: t.place.clone(),
                tags: t.tags.clone(),
                chips: matching_chips,
                phase: t.phase.as_str().into(),
                since: t.since,
                status_line: status::status_line(t, now),
                step: t.step.clone(),
                typical: t.typical,
                mem: t.mem,
                cpu: t.cpu,
                last: t.last.clone(),
                next_run: t.next_run,
                next_label: t.next_label.clone(),
                overdue: status::overdue(t).is_some(),
                approval: t.approval.is_some(),
                target: t.target.as_ref().map(|tg| TargetLine {
                    name: tg.name.clone(),
                    state: tg.state().into(),
                    chip: tg.chip(),
                    commit: tg.commit(),
                    behind: tg.behind,
                    at: tg.at,
                    failed: tg.failed.clone(),
                    detail: tg.detail(now),
                }),
                watched: t.watched,
                shelf: t.shelf,
                stale: t.stale,
                unreachable: t.unreachable,
                error_text: t.error.as_ref().map(|e| e.text.clone()).or_else(|| status::failure(t)),
                error_loc: error_loc(t),
                is_exec: grid::is_exec(t),
                active: t.phase.active(),
            }
        })
        .collect();

    let raw_monitors = grid::monitors(snap);
    let mut glance_probes_down = Vec::new();
    let monitors: Vec<MonitorGroupLine> = raw_monitors
        .into_iter()
        .map(|g| {
            let mname = if g.machine.is_empty() { machine.clone() } else { g.machine };
            let probes = g
                .probes
                .into_iter()
                .map(|p| {
                    let st_name = crate::summary::status_name(p.status);
                    if want_glance && g.unreachable.is_none() && matches!(p.status, ProbeStatus::Down | ProbeStatus::Held) {
                        glance_probes_down.push(GlanceProbe {
                            machine: mname.clone(),
                            id: p.id.clone(),
                            label: p.label.clone(),
                            status: st_name.into(),
                            reason: p.reason.clone(),
                        });
                    }
                    ProbeLine {
                        id: p.id.clone(),
                        label: p.label.clone(),
                        kind: p.kind.clone(),
                        target: crate::summary::shown_target(&p.kind, &p.target),
                        status: st_name.into(),
                        since: p.since,
                        line: status::probe_line(p, now),
                        reason: p.reason.clone(),
                        ms: p.ms,
                        after: p.after.clone(),
                        fails: p.fails,
                        fails_down: p.fails_down,
                    }
                })
                .collect();
            MonitorGroupLine {
                machine: mname,
                peer: g.peer,
                unreachable: g.unreachable,
                link_words: g.link.map(|p| grid::link_words(p, now)).unwrap_or_default(),
                probes,
            }
        })
        .collect();

    // Zero-allocation local machine counts matching MachineSummary::of.
    let local_tasks = snap.tasks.len();
    let mut local_failing = 0usize;
    let mut local_overdue = 0usize;
    let mut local_running = 0usize;
    for t in &snap.tasks {
        match t.phase {
            Phase::Failed => local_failing += 1,
            Phase::Building | Phase::Running => local_running += 1,
            _ => {}
        }
        if status::overdue(t).is_some() {
            local_overdue += 1;
        }
    }
    let mut probes_up = 0usize;
    let mut probes_down = 0usize;
    let mut probes_held = 0usize;
    for p in &snap.probes {
        match p.status {
            ProbeStatus::Up => probes_up += 1,
            ProbeStatus::Down => probes_down += 1,
            ProbeStatus::Held => probes_held += 1,
            ProbeStatus::Unknown => {}
        }
    }
    let local_lamp = if local_failing > 0 || probes_down > 0 {
        "red"
    } else if local_overdue > 0 || probes_held > 0 || !snap.problems.is_empty() {
        "amber"
    } else {
        "green"
    };

    let mut machines = Vec::with_capacity(1 + snap.peers.len());
    let (health_level, health_reasons) = extract_health(snap.health.as_ref());
    machines.push(MachineLine {
        name: machine.clone(),
        here: true,
        state: "up".into(),
        since: now,
        link_words: "this hub".into(),
        reason: String::new(),
        lamp: local_lamp.into(),
        tasks_count: local_tasks,
        failing_count: local_failing,
        running_count: local_running,
        probes_up,
        probes_down,
        probes_held,
        health_level,
        health_reasons,
        battery: snap.battery,
    });
    for p in &snap.peers {
        let sum = p.summary.as_ref();
        let (health_level, health_reasons) = extract_health(p.health.as_ref().or_else(|| sum.and_then(|s| s.health.as_ref())));
        let battery = extract_battery(sum.and_then(|s| s.health.as_ref())).or_else(|| extract_battery(p.health.as_ref()));
        let lamp = if p.state == "down" { "grey".into() } else { sum.map(|s| s.lamp.clone()).unwrap_or_else(|| "green".into()) };
        machines.push(MachineLine {
            name: p.name.clone(),
            here: false,
            state: p.state.clone(),
            since: p.since,
            link_words: grid::link_words(p, now),
            reason: p.reason.clone(),
            lamp,
            tasks_count: sum.map(|s| s.tasks).unwrap_or(p.tasks.len()),
            failing_count: sum.map(|s| s.failing.len()).unwrap_or(0),
            running_count: sum.map(|s| s.running.len()).unwrap_or(0),
            probes_up: sum.map(|s| s.probes.up).unwrap_or(0),
            probes_down: sum.map(|s| s.probes.down).unwrap_or(0),
            probes_held: sum.map(|s| s.probes.held).unwrap_or(0),
            health_level,
            health_reasons,
            battery,
        });
    }

    let lamp = lamp_line(snap);
    let glance = if want_glance {
        let active: Vec<GlanceJob> = snap
            .mainline
            .current
            .iter()
            .chain(snap.mainline.beside.iter())
            .map(|id| {
                let tv = task_by_id(id);
                let label = tv.map(|t| t.label.as_str()).unwrap_or(id.as_str());
                let (what, from) = line::split_label(label);
                let car = plan.cars.iter().find(|c| &c.id == id);
                GlanceJob {
                    id: id.clone(),
                    label: what,
                    from,
                    place: tv.and_then(|t| t.place.clone()),
                    step: tv.and_then(step_label),
                    since: tv.map(|t| t.since),
                    usual: tv.and_then(|t| t.typical),
                    progress: car.and_then(line::Car::progress),
                }
            })
            .collect();
        let peers_down = snap
            .peers
            .iter()
            .filter(|p| p.state == "down")
            .map(|p| GlancePeer { name: p.name.clone(), since: p.since, reason: p.reason.clone() })
            .collect();
        let active_count = active.len();
        let queued_count = snap.mainline.queue.len();
        let summary = if active_count == 0 && queued_count == 0 { headline.idle_summary.clone() } else { headline.summary.clone() };
        Glance {
            wire: VERSION,
            version,
            away: false,
            now,
            machine: machine.clone(),
            lamp: lamp.clone(),
            active_count,
            queued_count,
            clears_in: plan.clears_in,
            summary,
            active,
            needs: needs.clone(),
            probes_down: glance_probes_down,
            peers_down,
        }
    } else {
        Glance::default()
    };

    let screen = Screen {
        wire: VERSION,
        version,
        away: false,
        read_only,
        now,
        machine,
        lamp,
        headline,
        depots,
        cars,
        stranded,
        tracks,
        span: [span_a, span_b],
        ticks,
        notices: plan.notices,
        recent: snap.mainline.recent.clone(),
        needs,
        coming,
        chips,
        tasks,
        monitors,
        machines,
        problems: snap.problems.clone(),
        history_rev: snap.history_rev,
        inspection_configured: snap.inspection.is_some(),
        palette,
    };
    (screen, glance)
}

pub fn build_glance(snap: &Snapshot, version: u64) -> Glance {
    let now = snap.now;
    let machine = machine_name_of(snap);
    let plan = line::plan(&snap.mainline, &snap.tasks, &snap.places, now);
    let extra: usize = snap.peers.iter().map(|p| p.tasks.len()).sum();
    let mut all_tasks: Vec<&TaskView> = Vec::with_capacity(snap.tasks.len() + extra);
    all_tasks.extend(snap.tasks.iter());
    for p in &snap.peers {
        all_tasks.extend(p.tasks.iter());
    }
    let task_by_id = |id: &str| snap.tasks.iter().find(|t| t.id == id);

    let active: Vec<GlanceJob> = snap
        .mainline
        .current
        .iter()
        .chain(snap.mainline.beside.iter())
        .map(|id| {
            let tv = task_by_id(id);
            let label = tv.map(|t| t.label.clone()).unwrap_or_else(|| id.clone());
            let (what, from) = line::split_label(&label);
            let car = plan.cars.iter().find(|c| &c.id == id);
            GlanceJob {
                id: id.clone(),
                label: what,
                from,
                place: tv.and_then(|t| t.place.clone()),
                step: tv.and_then(step_label),
                since: tv.map(|t| t.since),
                usual: tv.and_then(|t| t.typical),
                progress: car.and_then(line::Car::progress),
            }
        })
        .collect();

    let mut probes_down = vec![];
    for g in grid::monitors(snap).into_iter().filter(|g| g.unreachable.is_none()) {
        let m = if g.machine.is_empty() { machine.clone() } else { g.machine };
        for p in g.probes.into_iter().filter(|p| matches!(p.status, ProbeStatus::Down | ProbeStatus::Held)) {
            probes_down.push(GlanceProbe {
                machine: m.clone(),
                id: p.id.clone(),
                label: p.label.clone(),
                status: crate::summary::status_name(p.status).into(),
                reason: p.reason.clone(),
            });
        }
    }

    let peers_down = snap
        .peers
        .iter()
        .filter(|p| p.state == "down")
        .map(|p| GlancePeer { name: p.name.clone(), since: p.since, reason: p.reason.clone() })
        .collect();

    let active_count = active.len();
    let queued_count = snap.mainline.queue.len();
    let summary = if active_count == 0 && queued_count == 0 { plan.idle_summary() } else { plan.summary() };

    Glance {
        wire: VERSION,
        version,
        away: false,
        now,
        machine,
        lamp: lamp_line(snap),
        active_count,
        queued_count,
        clears_in: plan.clears_in,
        summary,
        active,
        needs: need_lines(&all_tasks, now),
        probes_down,
        peers_down,
    }
}

/// Builds a `LogReply` from a daemon `LogChunk`, cleaning ANSI escapes and
/// locating the task's `error_text` line when present.
pub fn build_log_reply(id: &str, run: Option<u64>, chunk: LogChunk, phase: Phase, error_text: Option<&str>) -> LogReply {
    let needle = error_text.map(str::trim_end).filter(|t| !t.is_empty()).map(logtail::clean);
    let needle_trimmed = needle.as_deref().map(str::trim_end);
    let needs_clean = chunk.text.as_bytes().iter().any(|&b| b == 0x1b || b == b'\r' || b == 0) || chunk.text.contains('\u{2029}');
    let (text, error_line) = if !needs_clean {
        let error_line = needle_trimmed
            .and_then(|n| chunk.text.lines().enumerate().fold(None, |acc, (i, l)| if l.trim_end().contains(n) { Some(i) } else { acc }));
        (chunk.text, error_line)
    } else {
        let mut text = String::with_capacity(chunk.text.len());
        let mut error_line = None;
        for (idx, raw) in chunk.text.lines().enumerate() {
            if idx > 0 {
                text.push('\n');
            }
            let start = text.len();
            let cleaned = logtail::clean(raw);
            text.push_str(&cleaned);
            if let Some(n) = needle_trimmed {
                if text[start..].trim_end().contains(n) {
                    error_line = Some(idx);
                }
            }
        }
        if chunk.text.ends_with('\n') && !text.is_empty() {
            text.push('\n');
        }
        (text, error_line)
    };
    LogReply {
        id: id.into(),
        run,
        from: chunk.from,
        end: chunk.end,
        head: chunk.head,
        text,
        error_line,
        error_text: error_text.map(String::from),
        phase: phase.as_str().into(),
        active: phase.active(),
    }
}

/// Synthetic fictional dataset for `--demo` mode and Android screenshot tests.
pub mod demo {
    use super::*;
    use crate::errors::ErrorHit;
    use crate::model::{Aggregate, BoardView, MainlineView, Overdue, TabView, TargetView};
    use crate::summary::MachineSummary;

    pub const NOW: f64 = 1_796_250_000.0;
    const TZ_OFFSET: i64 = -6 * 3600;

    pub fn snapshot() -> Snapshot {
        history::set_local_offset(TZ_OFFSET);
        let tasks = vec![
            TaskView {
                id: "exec.lanternfall.godot-export".into(),
                label: "lanternfall · godot export".into(),
                description: "Linux and Windows export".into(),
                tags: vec!["exec".into()],
                heavy: true,
                phase: Phase::Building,
                since: NOW - 165.0,
                step: Some(StepInfo { index: 2, total: 3, name: "pack".into(), attempt: 1 }),
                typical: Some(280.0),
                place: Some("forge".into()),
                ..Default::default()
            },
            TaskView {
                id: "exec.hollowdeep.cargo-test".into(),
                label: "hollowdeep · cargo test".into(),
                description: "workspace tests".into(),
                tags: vec!["exec".into()],
                heavy: true,
                phase: Phase::Building,
                since: NOW - 48.0,
                step: Some(StepInfo { index: 1, total: 1, name: "test".into(), attempt: 1 }),
                typical: Some(120.0),
                place: Some("anvil".into()),
                ..Default::default()
            },
            TaskView {
                id: "exec.storefront.pnpm-build".into(),
                label: "storefront · pnpm build".into(),
                description: "production bundle".into(),
                tags: vec!["exec".into()],
                heavy: true,
                phase: Phase::Queued,
                since: NOW - 92.0,
                typical: Some(95.0),
                queue_pos: Some(0),
                ..Default::default()
            },
            TaskView {
                id: "atlas-deploy".into(),
                label: "atlas deploy".into(),
                description: "publish web build".into(),
                tags: vec!["deploy".into()],
                pin: Some(1),
                phase: Phase::Failed,
                since: NOW - 720.0,
                message: Some("exit 101 in step 2 of 2".into()),
                error: Some(ErrorHit {
                    index: 12,
                    text: "error[E0308]: mismatched types in deploy config".into(),
                    file: Some("src/deploy.rs".into()),
                    line: Some(42),
                    col: Some(9),
                    matcher: "rust".into(),
                }),
                last: Some(LastRun {
                    outcome: Outcome::Failed,
                    at: NOW - 720.0,
                    duration: 54.0,
                    message: Some("exit 101 in step 2 of 2".into()),
                }),
                typical: Some(65.0),
                target: Some(TargetView {
                    name: "web".into(),
                    sha: Some("4f8a21c".into()),
                    dirty: 0,
                    at: Some(NOW - 86_400.0),
                    behind: Some(3),
                    failed: Some("exit 101".into()),
                    failed_at: Some(NOW - 720.0),
                }),
                ..Default::default()
            },
            TaskView {
                id: "lanternfall-build".into(),
                label: "lanternfall build".into(),
                description: "Boot.tscn".into(),
                tags: vec!["games".into()],
                pin: Some(2),
                heavy: true,
                phase: Phase::Idle,
                since: NOW - 3600.0,
                last: Some(LastRun { outcome: Outcome::Ok, at: NOW - 2400.0, duration: 142.0, message: None }),
                typical: Some(150.0),
                target: Some(TargetView {
                    name: "deck".into(),
                    sha: Some("9d2c77e".into()),
                    dirty: 0,
                    at: Some(NOW - 2400.0),
                    behind: Some(0),
                    failed: None,
                    failed_at: None,
                }),
                ..Default::default()
            },
            TaskView {
                id: "hollowdeep-sim".into(),
                label: "hollowdeep sim".into(),
                description: "nightly seed sweep".into(),
                tags: vec!["games".into(), "scheduled".into()],
                heavy: true,
                phase: Phase::Idle,
                since: NOW - 10_800.0,
                schedule: Some("03:00".into()),
                next_run: Some(NOW + 12_600.0),
                next_label: Some("03:00".into()),
                overdue: Some(Overdue { at: NOW - 18_000.0, runs: 1, label: "03:00".into(), why: "machine was asleep".into() }),
                last: Some(LastRun { outcome: Outcome::Ok, at: NOW - 97_200.0, duration: 420.0, message: None }),
                typical: Some(410.0),
                ..Default::default()
            },
            TaskView {
                id: "backup-verify".into(),
                label: "backup verify".into(),
                description: "check nightly snapshot hashes".into(),
                tags: vec!["scheduled".into(), "checks".into()],
                phase: Phase::Idle,
                since: NOW - 7200.0,
                schedule: Some("05:30".into()),
                next_run: Some(NOW + 21_600.0),
                next_label: Some("05:30".into()),
                last: Some(LastRun { outcome: Outcome::Ok, at: NOW - 7200.0, duration: 28.0, message: None }),
                typical: Some(30.0),
                ..Default::default()
            },
        ];

        let mut job_mem = BTreeMap::new();
        job_mem.insert(
            "exec.lanternfall.godot-export".into(),
            crate::model::JobMem { asked: 16 << 30, used: 4_800_000_000, peak: 5_200_000_000 },
        );
        let mut job_cores = BTreeMap::new();
        job_cores.insert("exec.lanternfall.godot-export".into(), 6.4);

        let mut anvil_mem = BTreeMap::new();
        anvil_mem
            .insert("exec.hollowdeep.cargo-test".into(), crate::model::JobMem { asked: 6 << 30, used: 1_900_000_000, peak: 2_300_000_000 });
        let mut anvil_cores = BTreeMap::new();
        anvil_cores.insert("exec.hollowdeep.cargo-test".into(), 2.8);

        let places = vec![
            PlaceView {
                name: "forge".into(),
                host: "yard@10.0.0.14".into(),
                state: "up".into(),
                since: NOW - 21_600.0,
                jobs: vec!["exec.lanternfall.godot-export".into()],
                max_jobs: 6,
                cores: Some(14.0),
                cores_used: 6.4,
                mem: Some(48 << 30),
                mem_used: 4_800_000_000,
                mem_asked: 16 << 30,
                job_mem,
                job_cores,
                ..Default::default()
            },
            PlaceView {
                name: "anvil".into(),
                host: "yard@10.0.0.51".into(),
                state: "up".into(),
                since: NOW - 21_600.0,
                jobs: vec!["exec.hollowdeep.cargo-test".into()],
                max_jobs: 4,
                cores: Some(6.0),
                cores_used: 2.8,
                mem: Some(10 << 30),
                mem_used: 1_900_000_000,
                mem_asked: 6 << 30,
                job_mem: anvil_mem,
                job_cores: anvil_cores,
                ..Default::default()
            },
        ];

        let mut asked = BTreeMap::new();
        asked.insert("exec.lanternfall.godot-export".into(), NOW - 190.0);
        asked.insert("exec.hollowdeep.cargo-test".into(), NOW - 52.0);
        asked.insert("exec.storefront.pnpm-build".into(), NOW - 92.0);

        let mut waits = BTreeMap::new();
        waits.insert(
            "exec.storefront.pnpm-build".into(),
            crate::model::LineWait { lanes: vec!["forge".into(), "anvil".into()], why: vec!["forge full".into(), "anvil busy".into()] },
        );

        let recent = vec![
            LineRun {
                task: "lanternfall-build".into(),
                label: "lanternfall build".into(),
                place: Some("forge".into()),
                asked: NOW - 2600.0,
                started: NOW - 2542.0,
                ended: NOW - 2400.0,
                outcome: Outcome::Ok,
                code: 0,
                error: None,
            },
            LineRun {
                task: "atlas-deploy".into(),
                label: "atlas deploy".into(),
                place: None,
                asked: NOW - 780.0,
                started: NOW - 774.0,
                ended: NOW - 720.0,
                outcome: Outcome::Failed,
                code: 101,
                error: Some("error[E0308]: mismatched types in deploy config".into()),
            },
            LineRun {
                task: "exec.hollowdeep.cargo-clippy".into(),
                label: "hollowdeep · cargo clippy".into(),
                place: Some("anvil".into()),
                asked: NOW - 480.0,
                started: NOW - 460.0,
                ended: NOW - 390.0,
                outcome: Outcome::Ok,
                code: 0,
                error: None,
            },
        ];

        let mainline = MainlineView {
            current: Some("exec.lanternfall.godot-export".into()),
            beside: vec!["exec.hollowdeep.cargo-test".into()],
            queue: vec!["exec.storefront.pnpm-build".into()],
            waiting_memory: false,
            mem_available: 38 << 30,
            mem_total: 64 << 30,
            min_free: 16 << 30,
            cap: 22 << 30,
            current_mem: Some(6_700_000_000),
            asked,
            recent,
            max_jobs: 4,
            show_idle_places: true,
            waits,
            ..Default::default()
        };

        let forge_probes = vec![
            ProbeView {
                id: "proxy".into(),
                label: "reverse proxy".into(),
                kind: "http".into(),
                target: "https://apps.example.lan".into(),
                status: ProbeStatus::Up,
                since: NOW - 86_400.0,
                ms: Some(18.0),
                fails_down: 2,
                ..Default::default()
            },
            ProbeView {
                id: "media".into(),
                label: "media server".into(),
                kind: "tcp".into(),
                target: "10.0.0.51:32400".into(),
                status: ProbeStatus::Down,
                since: NOW - 420.0,
                reason: "Connection refused".into(),
                fails: 3,
                fails_down: 3,
                ..Default::default()
            },
        ];

        let anvil_probes = vec![ProbeView {
            id: "pool".into(),
            label: "storage pool".into(),
            kind: "cmd".into(),
            target: "check-pool.sh".into(),
            status: ProbeStatus::Up,
            since: NOW - 172_800.0,
            ms: Some(42.0),
            fails_down: 2,
            ..Default::default()
        }];

        let forge_tasks = vec![TaskView {
            id: "forge.disk-scrub".into(),
            label: "disk scrub".into(),
            description: "weekly scrub".into(),
            tags: vec!["nas".into()],
            phase: Phase::Idle,
            since: NOW - 43_200.0,
            schedule: Some("sun 02:00".into()),
            next_run: Some(NOW + 180_000.0),
            next_label: Some("Sun 02:00".into()),
            last: Some(LastRun { outcome: Outcome::Ok, at: NOW - 43_200.0, duration: 920.0, message: None }),
            machine: Some("forge".into()),
            ..Default::default()
        }];

        let anvil_tasks = vec![TaskView {
            id: "anvil.nightly-archive".into(),
            label: "nightly archive".into(),
            description: "sync snapshots off-site".into(),
            tags: vec!["nas".into()],
            phase: Phase::Idle,
            since: NOW - 28_800.0,
            schedule: Some("01:30".into()),
            next_run: Some(NOW + 7200.0),
            next_label: Some("01:30".into()),
            last: Some(LastRun { outcome: Outcome::Ok, at: NOW - 28_800.0, duration: 315.0, message: None }),
            machine: Some("anvil".into()),
            ..Default::default()
        }];

        let peers = vec![
            PeerView {
                name: "forge".into(),
                host: "yard@10.0.0.14".into(),
                state: "up".into(),
                since: NOW - 21_600.0,
                attended: true,
                summary: Some(MachineSummary {
                    name: "forge".into(),
                    now: NOW,
                    lamp: "red".into(),
                    tasks: 1,
                    probes: crate::summary::ProbeCounts { total: 2, up: 1, down: 1, held: 0 },
                    ..Default::default()
                }),
                runs: 412,
                tasks: forge_tasks,
                probes: forge_probes,
                health: Some(serde_json::json!({ "lamp": { "level": "ok", "reasons": [] } })),
                ..Default::default()
            },
            PeerView {
                name: "anvil".into(),
                host: "yard@10.0.0.51".into(),
                state: "up".into(),
                since: NOW - 21_600.0,
                attended: true,
                summary: Some(MachineSummary {
                    name: "anvil".into(),
                    now: NOW,
                    lamp: "green".into(),
                    tasks: 1,
                    probes: crate::summary::ProbeCounts { total: 1, up: 1, down: 0, held: 0 },
                    ..Default::default()
                }),
                runs: 830,
                tasks: anvil_tasks,
                probes: anvil_probes,
                health: Some(serde_json::json!({ "lamp": { "level": "ok", "reasons": [] } })),
                ..Default::default()
            },
            PeerView {
                name: "handheld".into(),
                host: "deck@10.0.0.132".into(),
                state: "down".into(),
                since: NOW - 14_400.0,
                reason: "No route to host".into(),
                attended: false,
                summary: Some(MachineSummary {
                    name: "handheld".into(),
                    now: NOW - 14_400.0,
                    lamp: "grey".into(),
                    tasks: 0,
                    health: Some(serde_json::json!({ "battery": { "percent": 74, "charging": false } })),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ];

        let probes = vec![ProbeView {
            id: "wan".into(),
            label: "internet".into(),
            kind: "ping".into(),
            target: "1.1.1.1".into(),
            status: ProbeStatus::Up,
            since: NOW - 86_400.0,
            ms: Some(11.4),
            fails_down: 2,
            ..Default::default()
        }];

        let aggregate = Aggregate::from_tasks(&tasks);
        Snapshot {
            version: crate::protocol::VERSION,
            tasks,
            mainline,
            aggregate,
            tabs: vec![
                TabView { name: "Games".into(), tags: vec!["games".into()] },
                TabView { name: "Deploys".into(), tags: vec!["deploy".into()] },
                TabView { name: "Checks".into(), tags: vec!["checks".into()] },
            ],
            problems: vec![],
            board: BoardView::default(),
            has_editor: true,
            has_terminal: true,
            history_rev: 42,
            inspection: None,
            now: NOW,
            places,
            probes,
            peers,
            machine: "desk".into(),
            serve: None,
            health: Some(serde_json::json!({ "lamp": { "level": "ok", "reasons": [] } })),
            battery: None,
        }
    }

    pub fn screen() -> Screen {
        build_screen(&snapshot(), 1, true, WirePalette::nord())
    }

    pub fn glance() -> Glance {
        build_glance(&snapshot(), 1)
    }

    pub fn history_data() -> HistoryData {
        history::set_local_offset(TZ_OFFSET);
        let mk = |run: u64,
                  task: &str,
                  label: &str,
                  ended: f64,
                  outcome: Outcome,
                  code: i32,
                  build_secs: f64,
                  mem: u64,
                  err: Option<ErrorHit>| {
            RunRecord {
                run,
                task: task.into(),
                label: label.into(),
                requested: ended - build_secs - 12.0,
                started: ended - build_secs,
                ended,
                outcome,
                code,
                message: (outcome == Outcome::Failed).then(|| format!("exit {code} in step 2 of 2")),
                error: err,
                steps: vec![
                    StepTime { name: "build".into(), secs: build_secs * 0.7, attempts: 1 },
                    StepTime { name: "pack".into(), secs: build_secs * 0.3, attempts: 1 },
                ],
                queued_secs: 12.0,
                build_secs,
                run_secs: 0.0,
                peak_mem: Some(mem),
                mem_cap: Some(8 << 30),
                mem_from: Some("learned: most 4.1 GB in last 6 good runs".into()),
                params: BTreeMap::new(),
                variant: None,
                git: Some(GitRef { sha: format!("{:07x}", 0x3f2a100 + run), branch: "main".into(), dirty: 0 }),
                log: None,
                trigger: Trigger::Manual,
                place: Some("forge".into()),
                failed_tests: if outcome == Outcome::Failed { vec!["deploy::config_parses".into()] } else { vec![] },
                shot: None,
            }
        };
        let err = ErrorHit {
            index: 12,
            text: "error[E0308]: mismatched types in deploy config".into(),
            file: Some("src/deploy.rs".into()),
            line: Some(42),
            col: Some(9),
            matcher: "rust".into(),
        };
        let records = vec![
            mk(101, "atlas-deploy", "atlas deploy", NOW - 720.0, Outcome::Failed, 101, 54.0, 2_100_000_000, Some(err)),
            mk(100, "lanternfall-build", "lanternfall build", NOW - 2400.0, Outcome::Ok, 0, 142.0, 4_600_000_000, None),
            mk(99, "lanternfall-build", "lanternfall build", NOW - 4800.0, Outcome::Ok, 0, 138.0, 4_400_000_000, None),
            mk(98, "exec.hollowdeep.cargo-clippy", "hollowdeep · cargo clippy", NOW - 390.0, Outcome::Ok, 0, 70.0, 1_800_000_000, None),
            mk(97, "backup-verify", "backup verify", NOW - 7200.0, Outcome::Ok, 0, 28.0, 220_000_000, None),
            mk(96, "atlas-deploy", "atlas deploy", NOW - 86_400.0, Outcome::Ok, 0, 62.0, 2_050_000_000, None),
            mk(95, "lanternfall-build", "lanternfall build", NOW - 90_000.0, Outcome::Failed, 1, 88.0, 4_100_000_000, None),
            mk(94, "lanternfall-build", "lanternfall build", NOW - 88_000.0, Outcome::Ok, 0, 145.0, 4_500_000_000, None),
        ];
        let days: Vec<Day> = history::episodes(&records, NOW);
        let week: WeekStats = history::week_stats(&records, NOW);
        HistoryData { offset: TZ_OFFSET, records, days, week }
    }

    pub fn log(id: &str) -> LogReply {
        let text = if id == "atlas-deploy" {
            "===== step 1/2: build =====\n\
             Compiling atlas-web v0.4.1 (/src)\n\
             Finished release target in 18.4s\n\
             ===== step 2/2: deploy =====\n\
             Checking deploy manifest...\n\
             error[E0308]: mismatched types in deploy config\n\
               --> src/deploy.rs:42:9\n\
                |\n\
             42 |   timeout: \"30s\",\n\
                |            ^^^^^ expected u64, found &str\n\
             exit 101 in step 2 of 2\n"
        } else {
            "===== step 1/3: sync =====\n\
             1203 files, 4 sent to forge (61 KB) in 0.3s\n\
             ===== step 2/3: pack =====\n\
             [1/4] Exporting textures...\n\
             [2/4] Packing audio banks...\n\
             [3/4] Compiling shader cache...\n"
        };
        let err = (id == "atlas-deploy").then_some("error[E0308]: mismatched types in deploy config");
        let phase = if id == "atlas-deploy" { Phase::Failed } else { Phase::Building };
        build_log_reply(id, None, LogChunk { end: text.len() as u64, text: text.into(), ..Default::default() }, phase, err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_and_glance_carry_expected_views() {
        let s = demo::screen();
        assert_eq!(s.wire, VERSION);
        assert_eq!(s.depots.len(), 3);
        assert_eq!(s.depots[0].name, "forge");
        assert_eq!(s.depots[0].jobs.len(), 2);
        assert!(s.needs.iter().any(|n| n.id == "atlas-deploy" && n.kind == "failed"));
        assert!(s.needs.iter().any(|n| n.id == "hollowdeep-sim" && n.kind == "missed"));
        assert!(s.chips.iter().any(|c| c.name == "Monitors" && c.kind == "monitors"));
        assert_eq!(s.machines.len(), 4);
        assert_eq!(s.machines[3].battery, Some(HostBattery { percent: 74, charging: false }));

        let g = demo::glance();
        assert_eq!(g.active_count, 2);
        assert_eq!(g.queued_count, 1);
        assert_eq!(g.probes_down.len(), 1);
        assert_eq!(g.peers_down.len(), 1);
    }

    #[test]
    fn log_reply_strips_ansi_and_finds_error_line() {
        let chunk = LogChunk { end: 42, text: "line 1\n\x1b[31merror[E0308]: bad\x1b[0m\nok\n".into(), ..Default::default() };
        let r = build_log_reply("atlas-deploy", None, chunk, Phase::Failed, Some("error[E0308]: bad"));
        assert_eq!(r.error_line, Some(1));
        assert!(!r.text.contains('\x1b'));
        assert!(!r.active);
    }

    /// Writes `android/app/src/test/resources/demo/*.json` with `SWITCHYARD_BLESS=1`
    /// and verifies they stay in sync with the wire format.
    #[test]
    fn the_phone_fixtures_are_current() {
        // Written on the desktop and checked on a place in UTC: one zone.
        crate::schedule::UTC_LABELS.set(true);
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../android/app/src/test/resources/demo");
        let files = [
            ("screen.json", serde_json::to_string_pretty(&demo::screen()).unwrap() + "\n"),
            ("glance.json", serde_json::to_string_pretty(&demo::glance()).unwrap() + "\n"),
            ("history.json", serde_json::to_string_pretty(&demo::history_data()).unwrap() + "\n"),
            ("log.json", serde_json::to_string_pretty(&demo::log("atlas-deploy")).unwrap() + "\n"),
        ];
        let bless = std::env::var_os("SWITCHYARD_BLESS").is_some();
        for (name, text) in files {
            let path = dir.join(name);
            if bless {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&path, &text).unwrap();
            } else {
                let old = std::fs::read_to_string(&path).unwrap_or_default();
                assert!(
                    old == text,
                    "{} is stale: run SWITCHYARD_BLESS=1 cargo test -p yard-core the_phone_fixtures_are_current",
                    path.display()
                );
            }
        }
    }
}
