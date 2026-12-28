//! The read-only summary: what a house dashboard needs to know about this
//! machine (its lamp, what failed, what is overdue, which probes are down,
//! what runs next) and nothing more. No logs, no commands, no control. See
//! "Summary" in docs/design.md.

use crate::history::RunRecord;
use crate::model::{Outcome, Phase, Snapshot, TaskView};
use crate::probe::{Change, Status};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;

/// How many upcoming runs the summary lists.
pub const NEXT: usize = 8;
/// How many of each job's runs it lists.
pub const RUNS: usize = 14;
/// How many clock hours of each probe it lists.
pub const HOURS: usize = 24;
/// How far back probe changes go, and how many at most.
pub const CHANGE_SECS: f64 = 7.0 * 86400.0;
pub const CHANGES: usize = 50;

/// `[summary]` in the config: serve the summary over HTTP.
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SummaryConfig {
    /// Address and port to listen on, e.g. "0.0.0.0:7377".
    pub listen: String,
    /// Addresses and networks that may ask ("192.168.1.0/24",
    /// "172.16.0.0/12"); everyone else is refused. This machine itself
    /// always may.
    pub allow: Vec<String>,
    /// What the summary calls this machine; its host name when not given.
    pub name: Option<String>,
}

/// An address or a network in CIDR form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Net {
    pub addr: IpAddr,
    pub bits: u8,
}

impl Net {
    /// "192.168.1.0/24", "10.0.0.5" (one address) or "fd00::/8".
    pub fn parse(s: &str) -> Option<Net> {
        let (a, bits) = match s.trim().split_once('/') {
            Some((a, b)) => (a, Some(b.parse::<u8>().ok()?)),
            None => (s.trim(), None),
        };
        let addr: IpAddr = a.parse().ok()?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let bits = bits.unwrap_or(max);
        (bits <= max).then_some(Net { addr, bits })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        // An IPv4 peer on a dual-stack socket comes as ::ffff:a.b.c.d.
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            v4 => v4,
        };
        let (a, b, bits) = match (self.addr, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) => (u32::from(n) as u128, u32::from(i) as u128, 32 - self.bits as u32),
            (IpAddr::V6(n), IpAddr::V6(i)) => (u128::from(n), u128::from(i), 128 - self.bits as u32),
            _ => return false,
        };
        let mask = if bits >= 128 { 0 } else { u128::MAX << bits };
        a & mask == b & mask
    }
}

/// Whether `ip` may read the summary: this machine, or one of `allow`.
pub fn allowed(ip: IpAddr, allow: &[Net]) -> bool {
    let ip4 = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    };
    ip4.is_loopback() || allow.iter().any(|n| n.contains(ip))
}

/// The whole summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Summary {
    /// Bumped when a field changes meaning.
    pub version: u32,
    /// One per machine; today the one that answered.
    pub machines: Vec<MachineSummary>,
}

/// One machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct MachineSummary {
    pub name: String,
    /// Unix seconds on its clock.
    pub now: f64,
    /// "red" (a failure or a probe down), "amber" (overdue, held, or a
    /// problem with a file) or "green".
    pub lamp: String,
    pub tasks: usize,
    pub failing: Vec<Item>,
    pub overdue: Vec<Item>,
    pub running: Vec<Item>,
    /// The next runs, soonest first, at most [`NEXT`].
    pub next: Vec<Item>,
    pub probes: ProbeCounts,
    /// Probes down or held.
    pub probes_down: Vec<Item>,
    /// Files with something wrong in them.
    pub problems: usize,
    /// What is wrong with them, each with its file.
    pub problem_list: Vec<crate::Problem>,
    /// A peer whose link is down: since when, this summary being the last it
    /// sent. Its lamp is then "grey".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable_since: Option<f64>,
    /// Every task, and each exec queued or running here, with its last runs.
    pub jobs: Vec<Job>,
    /// Every probe, with its last day hour by hour.
    pub probe_list: Vec<ProbeEntry>,
    /// Probes going down and up again, newest first: the last
    /// [`CHANGE_SECS`], at most [`CHANGES`].
    pub probe_changes: Vec<ProbeChange>,
    /// Compact Roundhouse lamp view (`View`) when Roundhouse is running there,
    /// and/or host `battery` (`{"percent": 0..=100, "charging": bool}`) on
    /// Linux. Its presence alone does not mean Roundhouse is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<serde_json::Value>,
}

/// A task or exec, as the summary's list of jobs has it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Job {
    pub id: String,
    /// An exec sent from another machine says so: "render (from frostyarch)".
    pub label: String,
    /// "task" or "exec".
    pub kind: String,
    /// As a person says it ("daily 01:30", "every 15 min"); none for a task
    /// that only runs when asked.
    pub schedule: Option<String>,
    /// "idle", "running" or "queued".
    pub state: String,
    pub next_at: Option<f64>,
    pub last: Option<JobRun>,
    /// The last [`RUNS`], oldest first.
    pub runs: Vec<RunDot>,
}

/// A job's last run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct JobRun {
    /// When it started and ended.
    pub at: f64,
    pub ended: f64,
    pub ok: bool,
    /// None for a run that was stopped, or one only its outcome is known of.
    pub exit: Option<i32>,
    pub duration_s: f64,
    /// The first error line it printed, or why it failed.
    pub error: Option<String>,
}

/// One of a job's last runs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct RunDot {
    pub at: f64,
    pub ok: bool,
    pub duration_s: f64,
}

/// A probe, as the summary's list of probes has it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ProbeEntry {
    pub id: String,
    pub label: String,
    /// "http", "tcp", "ping" or "cmd".
    pub kind: String,
    /// What it checks: an address without user or query, a host, or the
    /// command line.
    pub target: String,
    pub after: Option<String>,
    pub every_s: f64,
    /// Failures in a row that make it down.
    pub fails: u32,
    /// "up", "down" or "held"; "unknown" until its first check.
    pub status: String,
    pub since: f64,
    /// What its last check said, when that was not simply fine.
    pub message: Option<String>,
    /// How long its last check took, when it passed.
    pub ms: Option<f64>,
    /// [`HOURS`] clock hours, oldest first, the current one last.
    pub hours: Vec<Hour>,
}

/// One clock hour of a probe's checks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Hour {
    /// When the hour began.
    pub at: f64,
    /// The worst it stood at after a check that hour; none when it was not
    /// checked.
    pub worst: Option<String>,
    /// Of the checks that passed, how long they took.
    pub ms_p50: Option<f64>,
    pub ms_max: Option<f64>,
}

/// A probe going down or up again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ProbeChange {
    pub at: f64,
    pub id: String,
    pub label: String,
    pub from: String,
    pub to: String,
    pub message: Option<String>,
}

/// A run, as much of it as the summary needs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct RunBrief {
    pub started: f64,
    pub ended: f64,
    pub outcome: Outcome,
    pub code: i32,
    pub error: Option<String>,
}

impl RunBrief {
    /// A finished run; none for a scheduled one that never happened.
    pub fn of(r: &RunRecord) -> Option<RunBrief> {
        (r.outcome != Outcome::Missed).then(|| RunBrief {
            started: r.started,
            ended: r.ended,
            outcome: r.outcome,
            code: r.code,
            error: match r.outcome {
                Outcome::Ok => None,
                _ => r.error.as_ref().map(|e| e.text.trim().to_string()).filter(|e| !e.is_empty()).or_else(|| r.message.clone()),
            },
        })
    }
}

/// One clock hour of a probe's checks, as the daemon keeps it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct HourBucket {
    pub at: f64,
    pub worst: Status,
    pub ms_max: Option<f64>,
    /// Set once the hour is over and its samples are dropped.
    pub ms_p50: Option<f64>,
    /// The times of its checks that passed, while the hour goes on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub samples: Vec<f32>,
}

/// How bad a status is, for the worst of an hour.
fn badness(s: Status) -> u8 {
    match s {
        Status::Unknown => 0,
        Status::Up => 1,
        Status::Held => 2,
        Status::Down => 3,
    }
}

impl HourBucket {
    /// Adds a check: what the probe stood at after it, and how long it took
    /// when it passed.
    pub fn add(&mut self, status: Status, ms: Option<f64>) {
        if badness(status) > badness(self.worst) {
            self.worst = status;
        }
        if let Some(ms) = ms {
            self.ms_max = Some(self.ms_max.map_or(ms, |m| m.max(ms)));
            // A check every 10 s at most: 360 an hour.
            if self.samples.len() < 400 {
                self.samples.push(ms as f32);
            }
        }
    }

    /// The middle of its times.
    pub fn p50(&self) -> Option<f64> {
        if self.samples.is_empty() {
            return self.ms_p50;
        }
        let mut v = self.samples.clone();
        let mid = v.len() / 2;
        Some(*v.select_nth_unstable_by(mid, f32::total_cmp).1 as f64)
    }

    /// The hour is over: keeps its middle and drops the samples.
    pub fn close(&mut self) {
        if !self.samples.is_empty() {
            let mid = self.samples.len() / 2;
            self.ms_p50 = Some(*self.samples.select_nth_unstable_by(mid, f32::total_cmp).1 as f64);
            self.samples.clear();
            self.samples.shrink_to_fit();
        }
    }
}

/// When the local clock hour that holds `t` began.
pub fn hour_start(t: f64) -> f64 {
    use chrono::{Offset, TimeZone};
    let off = chrono::Local.timestamp_opt(t as i64, 0).single().map(|d| d.offset().fix().local_minus_utc()).unwrap_or(0) as f64;
    ((t + off) / 3600.0).floor() * 3600.0 - off
}

/// A probe's last [`HOURS`] clock hours up to `now`'s, oldest first.
pub fn hours(buckets: &[HourBucket], now: f64) -> Vec<Hour> {
    let cur = hour_start(now);
    (0..HOURS)
        .map(|i| {
            let at = cur - (HOURS - 1 - i) as f64 * 3600.0;
            match buckets.iter().find(|b| (b.at - at).abs() < 1.0).filter(|b| b.worst != Status::Unknown) {
                Some(b) => Hour { at, worst: Some(status_name(b.worst).into()), ms_p50: b.p50(), ms_max: b.ms_max },
                None => Hour { at, ..Default::default() },
            }
        })
        .collect()
}

pub fn status_name(s: Status) -> &'static str {
    match s {
        Status::Unknown => "unknown",
        Status::Up => "up",
        Status::Down => "down",
        Status::Held => "held",
    }
}

/// What a probe checks, fit to show: an address keeps its scheme, host and
/// path, never a user, password or query.
pub fn shown_target(kind: &str, target: &str) -> String {
    if kind != "http" {
        return target.to_string();
    }
    let u = target.split(['?', '#']).next().unwrap_or(target);
    let Some((scheme, rest)) = u.split_once("://") else { return u.to_string() };
    let (auth, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    format!("{scheme}://{host}{path}")
}

/// What the lists need beyond a snapshot: each task's last runs (oldest
/// first, by task id), each probe's hours and the probe changes kept.
#[derive(Debug, Clone, Default)]
pub struct Details {
    pub runs: HashMap<String, Vec<RunBrief>>,
    pub hours: BTreeMap<String, Vec<HourBucket>>,
    pub changes: Vec<Change>,
}

/// A task or probe as a line: its id and name, since or at when, and why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Item {
    pub id: String,
    pub label: String,
    /// Since when (failing, running, down) or when (next, overdue's slot).
    pub at: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub why: String,
    /// A probe's "down" or "held".
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ProbeCounts {
    pub total: usize,
    pub up: usize,
    pub down: usize,
    pub held: usize,
}

/// Returns `health` with `battery` attached under `"battery"` when present.
/// Keeps `health` untouched when `battery` is `None`.
pub fn health_with_battery(health: Option<&serde_json::Value>, battery: Option<crate::model::HostBattery>) -> Option<serde_json::Value> {
    let Some(b) = battery else { return health.cloned() };
    let bat = serde_json::json!({ "percent": b.percent, "charging": b.charging });
    match health {
        Some(serde_json::Value::Object(map)) => {
            let mut out = map.clone();
            out.insert("battery".into(), bat);
            Some(serde_json::Value::Object(out))
        }
        Some(other) => Some(other.clone()),
        None => Some(serde_json::json!({ "battery": bat })),
    }
}

impl MachineSummary {
    pub fn of(snap: &Snapshot, name: &str) -> MachineSummary {
        let mut m = MachineSummary {
            name: name.to_string(),
            now: snap.now,
            tasks: snap.tasks.len(),
            health: health_with_battery(snap.health.as_ref(), snap.battery),
            ..Default::default()
        };
        let item =
            |id: &str, label: &str, at: f64, why: String| Item { id: id.into(), label: label.into(), at, why, status: String::new() };
        for t in &snap.tasks {
            match t.phase {
                Phase::Failed => {
                    let why = t.message.clone().or_else(|| t.last.as_ref().and_then(|l| l.message.clone())).unwrap_or_default();
                    m.failing.push(item(&t.id, &t.label, t.since, why));
                }
                Phase::Building | Phase::Running => m.running.push(item(&t.id, &t.label, t.since, String::new())),
                _ => {}
            }
            if let Some(o) = crate::status::overdue(t) {
                m.overdue.push(item(&t.id, &t.label, o.at, o.why.clone()));
            }
            if let Some(at) = t.next_run {
                m.next.push(item(&t.id, &t.label, at, String::new()));
            }
        }
        m.next.sort_by(|a, b| a.at.total_cmp(&b.at));
        m.next.truncate(NEXT);
        for p in &snap.probes {
            m.probes.total += 1;
            let status = match p.status {
                Status::Up => {
                    m.probes.up += 1;
                    continue;
                }
                Status::Down => {
                    m.probes.down += 1;
                    "down"
                }
                Status::Held => {
                    m.probes.held += 1;
                    "held"
                }
                Status::Unknown => continue,
            };
            m.probes_down.push(Item { status: status.into(), ..item(&p.id, &p.label, p.since, p.reason.clone()) });
        }
        m.problems = snap.problems.len();
        m.problem_list = snap.problems.clone();
        m.lamp = if !m.failing.is_empty() || m.probes.down > 0 {
            "red"
        } else if !m.overdue.is_empty() || m.probes.held > 0 || m.problems > 0 {
            "amber"
        } else {
            "green"
        }
        .into();
        m
    }

    /// Fills `jobs`, `probe_list` and `probe_changes` from the snapshot and
    /// what this machine keeps beside it.
    pub fn add_lists(&mut self, snap: &Snapshot, d: &Details) {
        self.jobs = snap.tasks.iter().filter_map(|t| job(t, d.runs.get(&t.id).map(Vec::as_slice).unwrap_or(&[]))).collect();
        self.probe_list = snap
            .probes
            .iter()
            .map(|p| ProbeEntry {
                id: p.id.clone(),
                label: p.label.clone(),
                kind: p.kind.clone(),
                target: shown_target(&p.kind, &p.target),
                after: p.after.clone(),
                every_s: p.every,
                fails: p.fails_down,
                status: status_name(p.status).into(),
                since: p.since,
                message: Some(p.reason.clone()).filter(|r| !r.is_empty()),
                ms: p.ms,
                hours: hours(d.hours.get(&p.id).map(Vec::as_slice).unwrap_or(&[]), snap.now),
            })
            .collect();
        let mut changes: Vec<&Change> = d.changes.iter().filter(|c| c.at >= snap.now - CHANGE_SECS).collect();
        if changes.len() > CHANGES {
            changes.select_nth_unstable_by(CHANGES, |a, b| b.at.total_cmp(&a.at));
            changes.truncate(CHANGES);
        }
        changes.sort_by(|a, b| b.at.total_cmp(&a.at));
        self.probe_changes = changes
            .into_iter()
            .map(|c| ProbeChange {
                at: c.at,
                id: c.probe.clone(),
                label: c.label.clone(),
                // Older records say only where it went.
                from: status_name(c.from.unwrap_or(if c.status == Status::Down { Status::Up } else { Status::Down })).into(),
                to: status_name(c.status).into(),
                message: Some(c.reason.clone()).filter(|r| !r.is_empty()),
            })
            .collect();
    }

    /// Takes another machine's lists, from the summary it sent of itself.
    pub fn take_lists(&mut self, from: &MachineSummary) {
        self.jobs = from.jobs.clone();
        self.probe_list = from.probe_list.clone();
        self.probe_changes = from.probe_changes.clone();
    }

    /// Without the lists: what a board needs of a peer.
    pub fn without_lists(&self) -> MachineSummary {
        MachineSummary {
            name: self.name.clone(),
            now: self.now,
            lamp: self.lamp.clone(),
            tasks: self.tasks,
            failing: self.failing.clone(),
            overdue: self.overdue.clone(),
            running: self.running.clone(),
            next: self.next.clone(),
            probes: self.probes.clone(),
            probes_down: self.probes_down.clone(),
            problems: self.problems,
            problem_list: self.problem_list.clone(),
            unreachable_since: self.unreachable_since,
            jobs: vec![],
            probe_list: vec![],
            probe_changes: vec![],
            health: self.health.clone(),
        }
    }
}

/// A task as a job, with its last runs; none for an exec whose run is on
/// another machine.
fn job(t: &TaskView, runs: &[RunBrief]) -> Option<Job> {
    let exec = crate::grid::is_exec(t);
    if exec && t.place.as_deref().is_some_and(|p| p != crate::config::SERVED) {
        return None;
    }
    let last = runs
        .last()
        .map(|r| JobRun {
            at: r.started,
            ended: r.ended,
            ok: r.outcome == Outcome::Ok,
            exit: (r.outcome != Outcome::Stopped).then_some(r.code),
            duration_s: (r.ended - r.started).max(0.0),
            error: r.error.clone(),
        })
        .or_else(|| {
            t.last.as_ref().filter(|l| l.outcome != Outcome::Missed).map(|l| JobRun {
                at: l.at - l.duration,
                ended: l.at,
                ok: l.outcome == Outcome::Ok,
                exit: None,
                duration_s: l.duration,
                error: l.message.clone().filter(|_| l.outcome != Outcome::Ok),
            })
        });
    Some(Job {
        id: t.id.clone(),
        label: t.label.clone(),
        kind: if exec { "exec" } else { "task" }.into(),
        schedule: t
            .schedule
            .as_deref()
            .map(|s| crate::schedule::Schedule::parse(s).map(|p| p.describe()).unwrap_or_else(|_| s.to_string())),
        state: match t.phase {
            Phase::Queued | Phase::Waiting => "queued",
            Phase::Building | Phase::Running => "running",
            _ => "idle",
        }
        .into(),
        next_at: t.next_run,
        last,
        runs: runs
            .iter()
            .map(|r| RunDot { at: r.started, ok: r.outcome == Outcome::Ok, duration_s: (r.ended - r.started).max(0.0) })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks() {
        let lan = Net::parse("192.168.1.0/24").unwrap();
        assert!(lan.contains("192.168.1.51".parse().unwrap()));
        assert!(lan.contains("::ffff:192.168.1.14".parse().unwrap()));
        assert!(!lan.contains("192.168.2.1".parse().unwrap()));
        let one = Net::parse("10.0.0.5").unwrap();
        assert!(one.contains("10.0.0.5".parse().unwrap()) && !one.contains("10.0.0.6".parse().unwrap()));
        let all = Net::parse("0.0.0.0/0").unwrap();
        assert!(all.contains("8.8.8.8".parse().unwrap()));
        assert!(Net::parse("fd00::/8").unwrap().contains("fd12::1".parse().unwrap()));
        assert!(Net::parse("192.168.1.0/33").is_none() && Net::parse("lan").is_none());
        assert!(allowed("127.0.0.1".parse().unwrap(), &[]) && allowed("::1".parse().unwrap(), &[]));
        assert!(!allowed("192.168.1.9".parse().unwrap(), &[]));
    }

    #[test]
    fn targets_keep_no_secrets() {
        assert_eq!(shown_target("http", "https://u:pw@plex.frosty.house:32400/web?token=abc#x"), "https://plex.frosty.house:32400/web");
        assert_eq!(shown_target("http", "http://host"), "http://host");
        assert_eq!(shown_target("cmd", "zpool status -x | grep -q healthy"), "zpool status -x | grep -q healthy");
        assert_eq!(shown_target("tcp", "10.0.0.1:22"), "10.0.0.1:22");
    }

    #[test]
    fn an_hour_keeps_its_worst_and_its_times() {
        let mut b = HourBucket { at: hour_start(1_000_000.0), ..Default::default() };
        for ms in [30.0, 10.0, 20.0] {
            b.add(Status::Up, Some(ms));
        }
        b.add(Status::Held, None);
        assert_eq!((b.worst, b.p50(), b.ms_max), (Status::Held, Some(20.0), Some(30.0)));
        b.close();
        assert!(b.samples.is_empty());
        assert_eq!(b.p50(), Some(20.0));
        // A later check does not make it better.
        b.add(Status::Up, None);
        assert_eq!(b.worst, Status::Held);

        let now = b.at + 2.0 * 3600.0 + 60.0;
        let h = hours(&[b.clone()], now);
        assert_eq!(h.len(), HOURS);
        assert_eq!(h[HOURS - 1].at, hour_start(now));
        assert_eq!(h[HOURS - 3].at, b.at);
        assert_eq!(h[HOURS - 3].worst.as_deref(), Some("held"));
        assert_eq!(h[HOURS - 3].ms_p50, Some(20.0));
        assert!(h[HOURS - 1].worst.is_none() && h[HOURS - 2].ms_max.is_none());
        assert!(h.windows(2).all(|w| w[1].at - w[0].at == 3600.0));
    }

    #[test]
    fn lists() {
        use crate::model::{LastRun, ProbeView, TaskView};
        let now = 2_000_000.0;
        let task = |id: &str, phase: Phase| TaskView { id: id.into(), label: id.into(), phase, ..Default::default() };
        let snap = Snapshot {
            now,
            tasks: vec![
                TaskView { schedule: Some("01:30".into()), next_run: Some(now + 60.0), ..task("backup", Phase::Ok) },
                TaskView {
                    last: Some(LastRun { outcome: Outcome::Failed, at: now - 10.0, duration: 5.0, message: Some("exit 2".into()) }),
                    ..task("manual", Phase::Failed)
                },
                TaskView { label: "render (from frostyarch)".into(), place: Some("served".into()), ..task("exec.render", Phase::Running) },
                TaskView { place: Some("hoarfrost".into()), ..task("exec.away", Phase::Running) },
                task("exec.waits", Phase::Queued),
            ],
            probes: vec![
                ProbeView {
                    id: "plex".into(),
                    label: "Plex".into(),
                    kind: "http".into(),
                    target: "https://a:b@plex/?t=1".into(),
                    status: Status::Down,
                    reason: "503".into(),
                    fails_down: 2,
                    every: 60.0,
                    after: Some("proxy".into()),
                    ..Default::default()
                },
                ProbeView { id: "proxy".into(), kind: "tcp".into(), status: Status::Up, ms: Some(4.0), ..Default::default() },
            ],
            problems: vec![crate::Problem { file: "~/game/.yard.toml".into(), message: "task \"x\" has neither steps nor run".into() }],
            ..Default::default()
        };
        let brief = |started: f64, outcome: Outcome, error: Option<&str>| RunBrief {
            started,
            ended: started + 30.0,
            outcome,
            code: if outcome == Outcome::Ok { 0 } else { 1 },
            error: error.map(Into::into),
        };
        let mut d = Details::default();
        d.runs.insert(
            "backup".into(),
            vec![brief(now - 2.0 * 86400.0, Outcome::Failed, Some("disk full")), brief(now - 86400.0, Outcome::Ok, None)],
        );
        d.changes = vec![
            Change { at: now - 8.0 * 86400.0, probe: "plex".into(), status: Status::Down, ..Default::default() },
            Change {
                at: now - 3600.0,
                probe: "plex".into(),
                label: "Plex".into(),
                status: Status::Down,
                reason: "503".into(),
                ..Default::default()
            },
            Change { at: now - 7200.0, probe: "plex".into(), status: Status::Up, from: Some(Status::Held), ..Default::default() },
        ];
        let mut m = MachineSummary::of(&snap, "rime");
        m.add_lists(&snap, &d);

        // Each problem with its file, not only how many.
        assert_eq!(m.problems, 1);
        assert_eq!(m.problem_list[0].file, "~/game/.yard.toml");
        assert_eq!(m.lamp, "red");

        let ids: Vec<&str> = m.jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, ["backup", "manual", "exec.render", "exec.waits"], "an exec on another machine is not here");
        let b = &m.jobs[0];
        assert_eq!(
            (b.kind.as_str(), b.schedule.as_deref(), b.state.as_str(), b.next_at),
            ("task", Some("daily 01:30"), "idle", Some(now + 60.0))
        );
        assert_eq!(b.runs.len(), 2);
        assert!(!b.runs[0].ok && b.runs[1].ok && b.runs[1].duration_s == 30.0);
        let last = b.last.as_ref().unwrap();
        assert_eq!(
            (last.at, last.ended, last.ok, last.exit, last.error.as_deref()),
            (now - 86400.0, now - 86400.0 + 30.0, true, Some(0), None)
        );
        // Known only from the snapshot.
        let last = m.jobs[1].last.as_ref().unwrap();
        assert_eq!((last.at, last.ok, last.exit, last.error.as_deref()), (now - 15.0, false, None, Some("exit 2")));
        assert!(m.jobs[1].schedule.is_none() && m.jobs[1].runs.is_empty());
        assert_eq!((m.jobs[2].kind.as_str(), m.jobs[2].state.as_str()), ("exec", "running"));
        assert_eq!(m.jobs[2].label, "render (from frostyarch)");
        assert_eq!(m.jobs[3].state, "queued");

        let p = &m.probe_list[0];
        assert_eq!(
            (p.target.as_str(), p.status.as_str(), p.message.as_deref(), p.after.as_deref()),
            ("https://plex/", "down", Some("503"), Some("proxy"))
        );
        assert_eq!((p.every_s, p.fails, p.hours.len()), (60.0, 2, HOURS));
        assert!(p.hours.iter().all(|h| h.worst.is_none()));
        assert_eq!((m.probe_list[1].ms, m.probe_list[1].message.as_deref()), (Some(4.0), None));

        // A week's changes, newest first.
        assert_eq!(m.probe_changes.len(), 2);
        let c = &m.probe_changes[0];
        assert_eq!((c.at, c.from.as_str(), c.to.as_str(), c.message.as_deref()), (now - 3600.0, "up", "down", Some("503")));
        assert_eq!((m.probe_changes[1].from.as_str(), m.probe_changes[1].to.as_str()), ("held", "up"));

        // In JSON, what is not there is null, not left out.
        let v = serde_json::to_value(&m).unwrap();
        assert!(v["jobs"][1]["schedule"].is_null() && v["jobs"][1]["last"]["exit"].is_null(), "{v}");
        assert!(v["probe_list"][0]["hours"][0]["worst"].is_null() && v["probe_list"][1]["after"].is_null(), "{v}");
        assert!(m.without_lists().jobs.is_empty());
    }

    #[test]
    fn health_merges_battery_without_dropping_roundhouse() {
        use crate::model::HostBattery;
        let bat = HostBattery { percent: 82, charging: true };
        let rh = serde_json::json!({ "lamp": { "level": "ok" } });

        assert_eq!(health_with_battery(None, None), None);
        assert_eq!(health_with_battery(Some(&rh), None), Some(rh.clone()));
        assert_eq!(health_with_battery(None, Some(bat)), Some(serde_json::json!({ "battery": { "percent": 82, "charging": true } })));
        assert_eq!(
            health_with_battery(Some(&rh), Some(bat)),
            Some(serde_json::json!({ "lamp": { "level": "ok" }, "battery": { "percent": 82, "charging": true } }))
        );
        let snap = Snapshot { battery: Some(bat), ..Default::default() };
        assert_eq!(MachineSummary::of(&snap, "deck").health, Some(serde_json::json!({ "battery": { "percent": 82, "charging": true } })));
    }
}
