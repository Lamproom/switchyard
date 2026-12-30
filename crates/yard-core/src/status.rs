//! The words both boards use for a task: its status line, subtitle and the
//! short code of an error.

use crate::errors::ErrorHit;
use crate::manifest::Confirm;
use crate::model::{ago, clock, duration, LastRun, LineRun, Outcome, Overdue, Phase, TargetView, TaskView};
use crate::press::RunArgs;
use crate::size::human;

/// A tile's status line: "cargo build 2/3 (try 2) · 1:04", "failed 6m · E0425".
pub fn status_line(v: &TaskView, now: f64) -> String {
    if let Some(at) = v.unreachable {
        return format!("unreachable since {}", crate::schedule::next_label(at, now));
    }
    let mut out = String::new();
    let elapsed = now - v.since;
    match v.phase {
        Phase::Building => {
            use std::fmt::Write;
            if let Some(s) = v.step.as_ref().filter(|s| s.total > 0) {
                out.push_str(&s.name);
                if s.total > 1 {
                    let _ = write!(out, " {}/{}", s.index, s.total);
                }
                if s.attempt > 1 {
                    let _ = write!(out, " (try {})", s.attempt);
                }
            } else {
                out.push_str("starting");
            }
            out.push_str(" · ");
            out.push_str(&clock(elapsed));
            if let Some(at) = v.stalled {
                let _ = write!(out, " · stalled {}", minutes(now - at));
            }
            out
        }
        Phase::Running => match v.mem {
            Some(m) => format!("running {} · {}", clock(elapsed), human(m)),
            None => format!("running {}", clock(elapsed)),
        },
        Phase::Queued => format!("queued #{}{}", v.queue_pos.unwrap_or(0) + 1, if v.heavy { " · heavy" } else { "" }),
        Phase::Waiting => "waiting for memory".into(),
        Phase::Ok => match &v.last {
            Some(l) if l.duration >= 1.0 => format!("ok · {}", duration(l.duration)),
            _ => "ok".into(),
        },
        Phase::Failed => {
            let what = v.error.as_ref().and_then(|e| error_code_str(&e.text)).or(v.message.as_deref()).unwrap_or("failed");
            let a = ago(now - v.since);
            format!("failed {} · {what}", a.strip_suffix(" ago").unwrap_or(&a))
        }
        Phase::Idle if v.approval.is_some() => "schedule needs approval".into(),
        Phase::Idle if v.overdue.is_some() => {
            let m = v.overdue.as_ref().map(missed).unwrap_or_default();
            match &v.next_label {
                Some(n) => format!("{m} · next {n}"),
                None => m,
            }
        }
        Phase::Idle => match &v.last {
            Some(l) => {
                let o = match l.outcome {
                    Outcome::Ok => "ok",
                    Outcome::Failed => "failed",
                    Outcome::Stopped | Outcome::Missed => "stopped",
                };
                if v.stale {
                    format!("unused {} · Shelf?", ago(now - v.last_used.unwrap_or(l.at)))
                } else if let Some(n) = &v.next_label {
                    format!("{o} {} · next {n}", ago(now - l.at))
                } else {
                    format!("idle · {o} {}", ago(now - l.at))
                }
            }
            None => match &v.next_label {
                Some(n) => format!("idle · next {n}"),
                None if v.step.is_some() => "ended".into(),
                None => "idle · never run".into(),
            },
        },
    }
}

/// A span to the minute, as a config would write it: "25m", "2h5m".
pub fn minutes(secs: f64) -> String {
    crate::manifest::span_text(((secs / 60.0).floor() * 60.0).max(60.0))
}

/// "missed 03:00", "missed 3 runs since Tue 03:00".
pub fn missed(o: &Overdue) -> String {
    match o.runs {
        0 | 1 => format!("missed {}", o.label),
        n => format!("missed {n} runs since {}", o.label),
    }
}

/// The scheduled runs a task missed, while it is quiet about anything else.
pub fn overdue(v: &TaskView) -> Option<&Overdue> {
    v.overdue.as_ref().filter(|_| matches!(v.phase, Phase::Idle | Phase::Ok))
}

/// What went wrong, for the head of its log: the failure its lamp is red for,
/// or the last run's once that was acknowledged.
pub fn failure(v: &TaskView) -> Option<String> {
    let message = match (v.phase, &v.last) {
        (Phase::Failed, _) => v.message.clone(),
        (Phase::Idle, Some(l)) if l.outcome == Outcome::Failed => l.message.clone(),
        _ => return None,
    };
    Some(message.unwrap_or_else(|| "failed".into()))
}

/// A task that left the snapshot while its log was open, as an exec does when
/// it ends: as `v` last showed it, with how that run ended when it is among
/// the line's `recent` ones. `v` keeps that, since a run is recent for an hour
/// only. Without it the task just "ended" (it has a step, and no last run: the
/// one `v` has is the run before).
pub fn ended(v: &mut TaskView, recent: &[LineRun]) -> TaskView {
    if !v.phase.active() {
        return v.clone();
    }
    let mut e = TaskView { phase: Phase::Idle, stalled: None, queue_pos: None, last: None, ..v.clone() };
    let Some(r) = recent.iter().find(|r| r.task == v.id && r.ended >= v.since) else {
        e.step.get_or_insert_default();
        return e;
    };
    (e.since, e.step) = (r.ended, None);
    if e.error.is_none() {
        e.error = r.error.clone().map(|text| ErrorHit { text, ..Default::default() });
    }
    let message = r.error.clone().or_else(|| (r.code != 0).then(|| format!("exit {}", r.code)));
    e.last = Some(LastRun { outcome: r.outcome, at: r.ended, duration: r.ended - r.started, message });
    v.clone_from(&e);
    e
}

/// What `r` says on the log of one that a board cannot run.
pub const NOT_OURS: &str = "yard exec started this one: run it again where it came from";

/// Whether a board can run it again: an exec is its caller's to run.
pub fn can_run(v: &TaskView) -> bool {
    !v.id.starts_with("exec.")
}

/// The failure a board opens by itself when it is shown: the newest, once.
/// `shown` is when the newest one already opened like that failed.
/// Another machine's failure waits on its tile: opening its log reads it over
/// the link, and acknowledges it there.
pub fn fresh_failure(tasks: &[TaskView], shown: f64) -> Option<(String, f64)> {
    let newest = tasks.iter().filter(|t| t.phase == Phase::Failed && t.machine.is_none()).max_by(|a, b| a.since.total_cmp(&b.since))?;
    (newest.since > shown).then(|| (newest.id.clone(), newest.since))
}

/// The line under a tile's name: its latest parameter value ("seed 7731904"),
/// or its description; another machine's task says whose it is first.
pub fn subtitle(v: &TaskView) -> String {
    if let Some(m) = &v.machine {
        return if v.description.is_empty() { m.clone() } else { format!("{m} · {}", v.description) };
    }
    if v.last.is_some() && matches!(v.phase, Phase::Running | Phase::Ok | Phase::Idle) {
        if let Some((n, h)) = v.params.iter().find_map(|p| p.history.first().map(|h| (&p.name, &h.value))) {
            return format!("{n} {h}");
        }
    }
    v.description.clone()
}

/// What a screen reader says for a tile: its name, state and how to run it.
pub fn spoken(v: &TaskView, now: f64) -> String {
    let guard = match v.confirm {
        Confirm::Hold => ", hold to run",
        Confirm::Type => ", type its name to run",
        Confirm::None => "",
    };
    let place = v.target.as_ref().map(|t| format!(", {} {}", t.name, t.state())).unwrap_or_default();
    format!("{}, {}{place}{guard}", name(v), status_line(v, now))
}

/// A probe's state in a few words, as the Monitors show it: "up 3h", "down
/// since 03:40 · HTTP 502", "held behind proxy", "not checked yet".
pub fn probe_line(p: &crate::model::ProbeView, now: f64) -> String {
    use crate::probe::Status;
    match p.status {
        Status::Up if p.since > 0.0 => {
            let a = ago(now - p.since);
            format!("up {}", a.strip_suffix(" ago").unwrap_or(&a))
        }
        Status::Up => "up".into(),
        Status::Down if p.reason.is_empty() => format!("down since {}", crate::schedule::next_label(p.since, now)),
        Status::Down => format!("down since {} · {}", crate::schedule::next_label(p.since, now), p.reason),
        Status::Held => format!("held behind {}", p.after.as_deref().unwrap_or("another probe")),
        Status::Unknown => "not checked yet".into(),
    }
}

/// A task's name where machines are mixed: its label, and whose it is when
/// it is another machine's ("rime · daily report").
pub fn name(v: &TaskView) -> String {
    match &v.machine {
        Some(m) => format!("{m} · {}", v.label),
        None => v.label.clone(),
    }
}

/// The target a tile shows, as a chip and on its edge: the task's own. Other
/// tasks of the same repo show theirs.
pub fn tile_target(v: &TaskView) -> Option<&TargetView> {
    v.target.as_ref()
}

/// How the tile's edge reads its target ("behind", "failed" or ""), while the
/// task itself has nothing louder to say.
pub fn target_edge(v: &TaskView) -> &'static str {
    match tile_target(v) {
        Some(t) if matches!(v.phase, Phase::Idle | Phase::Ok) => TargetView::worst(std::slice::from_ref(t)),
        _ => "",
    }
}

/// The confirmation a run needs: its variant's, else the task's.
pub fn confirm_for(v: &TaskView, run: &RunArgs) -> Confirm {
    if run.stop {
        return v.stop_confirm;
    }
    let variant = run.variant.as_ref().and_then(|n| v.variants.iter().find(|x| x.name == *n));
    crate::manifest::guard(v.confirm, variant.map(|x| (Some(x.confirm), &x.params)), &run.params, run.clean)
}

/// "CS0103", "TS2304", "E0425": the short code a build tool gives an error.
pub fn error_code_str(text: &str) -> Option<&str> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\b(?:CS|CA|TS|MSB|NU|E|F)\d{3,5}\b").unwrap());
    re.find(text).map(|m| m.as_str())
}

pub fn error_code(text: &str) -> Option<String> {
    error_code_str(text).map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_in_a_few_words() {
        use crate::model::ProbeView;
        use crate::probe::Status;
        let p = |status, reason: &str| ProbeView {
            status,
            since: 1000.0,
            reason: reason.into(),
            after: Some("npm".into()),
            ..Default::default()
        };
        assert_eq!(probe_line(&p(Status::Up, ""), 1000.0 + 3.0 * 3600.0), "up 3h");
        assert!(probe_line(&p(Status::Down, "HTTP 502"), 1100.0).ends_with(" · HTTP 502"));
        assert_eq!(probe_line(&p(Status::Held, "x"), 1100.0), "held behind npm");
        assert_eq!(probe_line(&p(Status::Unknown, ""), 1100.0), "not checked yet");
    }
    use crate::model::{StepInfo, VariantView};

    #[test]
    fn a_retried_step_says_which_try() {
        let mut v = TaskView { phase: Phase::Building, ..Default::default() };
        v.step = Some(StepInfo { index: 2, total: 3, name: "bundle".into(), attempt: 2 });
        assert_eq!(status_line(&v, 64.0), "bundle 2/3 (try 2) · 1:04");
        v.step = Some(StepInfo { index: 1, total: 1, name: "bundle".into(), attempt: 1 });
        assert_eq!(status_line(&v, 64.0), "bundle · 1:04");
        v.stalled = Some(64.0 - 25.0 * 60.0);
        assert_eq!(status_line(&v, 64.0), "bundle · 1:04 · stalled 25m");
    }

    #[test]
    fn a_task_that_left_while_its_log_was_open_says_how_it_ended() {
        let step = Some(StepInfo { index: 1, total: 1, name: "make".into(), attempt: 1 });
        // The run before it, which is not how this one ended.
        let last = Some(LastRun { outcome: Outcome::Failed, at: 90.0, duration: 5.0, message: Some("error: old".into()) });
        let mut v = TaskView { id: "exec.a.make".into(), phase: Phase::Building, since: 100.0, step, last, ..Default::default() };
        let run = |ended, outcome, error: Option<&str>| LineRun {
            task: "exec.a.make".into(),
            started: 100.0,
            ended,
            outcome,
            error: error.map(String::from),
            ..Default::default()
        };
        let before = run(90.0, Outcome::Ok, None);
        let e = ended(&mut v, std::slice::from_ref(&before));
        assert_eq!((status_line(&e, 130.0).as_str(), failure(&e)), ("ended", None));
        // It went from the queue without a step.
        let e = ended(&mut TaskView { phase: Phase::Queued, step: None, ..v.clone() }, &[]);
        assert_eq!((status_line(&e, 130.0).as_str(), failure(&e)), ("ended", None));
        let next = run(140.0, Outcome::Ok, None);
        ended(&mut v, &[before, run(120.0, Outcome::Failed, Some("error: x")), next]);
        // Still known when it is recent no more.
        let e = ended(&mut v, &[]);
        assert_eq!((e.phase, failure(&e).as_deref()), (Phase::Idle, Some("error: x")));
        assert_eq!(e.error.map(|e| e.text).as_deref(), Some("error: x"));
    }

    #[test]
    fn only_the_task_that_fills_a_target_shows_it() {
        let failed = TargetView { name: "deck".into(), failed: Some("asleep".into()), ..Default::default() };
        let test = TaskView { repo_targets: vec![failed.clone()], ..Default::default() };
        assert_eq!((tile_target(&test), target_edge(&test)), (None, ""));
        let mut deploy = TaskView { target: Some(failed.clone()), repo_targets: vec![failed], ..Default::default() };
        assert_eq!(target_edge(&deploy), "failed");
        deploy.phase = Phase::Building;
        assert_eq!(target_edge(&deploy), "");
    }

    #[test]
    fn an_overdue_tile_says_what_it_missed() {
        let o = Overdue { runs: 1, label: "03:00".into(), ..Default::default() };
        let mut v = TaskView { overdue: Some(o), next_label: Some("Mon 03:00".into()), ..Default::default() };
        assert_eq!(status_line(&v, 0.0), "missed 03:00 · next Mon 03:00");
        v.overdue.as_mut().unwrap().runs = 29;
        assert!(status_line(&v, 0.0).starts_with("missed 29 runs since 03:00"));
        v.phase = Phase::Running;
        assert!(overdue(&v).is_none() && !status_line(&v, 0.0).contains("missed"));
    }

    #[test]
    fn a_failure_opens_by_itself_once() {
        let t = |id: &str, phase: Phase, since: f64| TaskView { id: id.into(), phase, since, ..Default::default() };
        let tasks = [t("a", Phase::Failed, 10.0), t("b", Phase::Failed, 20.0), t("c", Phase::Ok, 30.0)];
        let (id, at) = fresh_failure(&tasks, 0.0).unwrap();
        assert_eq!((id.as_str(), at), ("b", 20.0));
        assert_eq!(fresh_failure(&tasks, at), None);
        assert_eq!(fresh_failure(&tasks[2..], 0.0), None);
    }

    #[test]
    fn an_acknowledged_failure_still_heads_its_log() {
        let last = crate::model::LastRun { outcome: Outcome::Failed, at: 0.0, duration: 0.0, message: Some("exit 3".into()) };
        let mut v = TaskView { phase: Phase::Idle, last: Some(last), ..Default::default() };
        assert_eq!(failure(&v).as_deref(), Some("exit 3"));
        v.phase = Phase::Building;
        assert_eq!(failure(&v), None);
    }

    #[test]
    fn a_variant_brings_its_own_guard() {
        let sets = |v: &str| [("env".to_string(), v.to_string())].into();
        let mut v = TaskView {
            variants: vec![VariantView { name: "wipe".into(), confirm: Confirm::Hold, ..Default::default() }],
            ..Default::default()
        };
        let run = |variant: &str| RunArgs { variant: (!variant.is_empty()).then(|| variant.into()), ..Default::default() };
        assert_eq!(confirm_for(&v, &run("")), Confirm::None);
        assert_eq!(confirm_for(&v, &run("wipe")), Confirm::Hold);
        assert_eq!(confirm_for(&v, &run("gone")), Confirm::None);
        // A lighter one is for what it sets.
        v.confirm = Confirm::Type;
        v.stop_confirm = Confirm::Hold;
        v.variants.push(VariantView { name: "dry".into(), confirm: Confirm::None, params: sets("dry"), ..Default::default() });
        assert_eq!(confirm_for(&v, &run("dry")), Confirm::None);
        assert_eq!(confirm_for(&v, &RunArgs { params: sets("dry"), ..run("dry") }), Confirm::None);
        assert_eq!(confirm_for(&v, &RunArgs { params: sets("prod"), ..run("dry") }), Confirm::Type);
        assert_eq!(confirm_for(&v, &RunArgs { clean: true, ..run("dry") }), Confirm::Type);
        assert_eq!(confirm_for(&v, &RunArgs { stop: true, ..run("") }), Confirm::Hold);
    }

    #[test]
    fn error_codes() {
        assert_eq!(error_code("a.cs(1,2): error CS0103: no").as_deref(), Some("CS0103"));
        assert_eq!(error_code("HTTP500 from SHA256"), None);
    }
}
