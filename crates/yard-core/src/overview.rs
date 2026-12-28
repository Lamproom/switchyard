//! The Overview tab both boards open on: what needs you, what runs next on
//! its own, and the pinned tasks a letter runs. The main line above it is
//! [`crate::line`]'s, drawn whole.

use crate::grid::{is_exec, HINTS};
use crate::model::{Phase, Snapshot, TaskView};
use crate::status;
use std::cmp::Ordering;

/// Scheduled runs the Overview lists.
pub const COMING: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedKind {
    /// Red, and nobody has acknowledged it.
    Failed,
    /// A scheduled run did not happen.
    Missed,
    /// Its schedule waits for `yard approve`.
    Approval,
}

/// One thing that needs you, as a row.
#[derive(Debug, Clone, PartialEq)]
pub struct Need {
    pub id: String,
    pub kind: NeedKind,
    pub label: String,
    /// Its status line: "failed 6m · E0308", "missed 03:00 · next 15:00".
    pub why: String,
}

impl Need {
    /// The mark before it, the shape History and the tiles use for the same.
    pub fn mark(&self) -> &'static str {
        match self.kind {
            NeedKind::Failed => "✕",
            NeedKind::Missed => "▲",
            NeedKind::Approval => "?",
        }
    }

    /// What a click or Enter on it does, in words.
    pub fn action(&self) -> &'static str {
        match self.kind {
            NeedKind::Failed => "log",
            NeedKind::Missed => "run now",
            NeedKind::Approval => "log",
        }
    }
}

/// Failures (newest first), then missed runs, then schedules waiting for
/// approval. Shelved tasks count: a red lamp is red wherever it sits. A
/// machine out of reach says nothing new: its tiles are dimmed.
pub fn needs(s: &Snapshot, now: f64) -> Vec<Need> {
    let tasks: Vec<&TaskView> = s.tasks.iter().collect();
    needs_for(&tasks, now)
}

/// Same as [`needs`], over a borrowed slice of tasks (avoids cloning snapshots).
pub fn needs_for(tasks: &[&TaskView], now: f64) -> Vec<Need> {
    let mut v: Vec<(&TaskView, NeedKind)> = tasks
        .iter()
        .copied()
        .filter(|t| t.unreachable.is_none())
        .filter_map(|t| {
            let kind = if t.phase == Phase::Failed {
                NeedKind::Failed
            } else if status::overdue(t).is_some() {
                NeedKind::Missed
            } else if t.approval.is_some() && t.phase == Phase::Idle {
                NeedKind::Approval
            } else {
                return None;
            };
            Some((t, kind))
        })
        .collect();
    let rank = |k: NeedKind| k as u8;
    v.sort_by(|a, b| {
        rank(a.1).cmp(&rank(b.1)).then(b.0.since.partial_cmp(&a.0.since).unwrap_or(Ordering::Equal)).then(a.0.label.cmp(&b.0.label))
    });
    v.into_iter().map(|(t, kind)| Need { id: t.id.clone(), kind, label: status::name(t), why: status::status_line(t, now) }).collect()
}

/// Zero-allocation `(total, failed)` counts for [`needs`].
pub fn need_counts(s: &Snapshot) -> (usize, usize) {
    let mut total = 0usize;
    let mut failed = 0usize;
    for t in &s.tasks {
        if t.unreachable.is_some() {
            continue;
        }
        if t.phase == Phase::Failed {
            total += 1;
            failed += 1;
        } else if status::overdue(t).is_some() || (t.approval.is_some() && t.phase == Phase::Idle) {
            total += 1;
        }
    }
    (total, failed)
}

/// The next scheduled runs, soonest first; a machine's that is out of reach
/// are not known.
pub fn coming(s: &Snapshot) -> Vec<&TaskView> {
    let tasks: Vec<&TaskView> = s.tasks.iter().collect();
    coming_for(&tasks)
}

/// Same as [`coming`], over a borrowed slice of tasks (avoids cloning snapshots).
pub fn coming_for<'a>(tasks: &[&'a TaskView]) -> Vec<&'a TaskView> {
    let mut v: Vec<&'a TaskView> =
        tasks.iter().copied().filter(|t| t.next_run.is_some() && t.approval.is_none() && !t.shelf && t.unreachable.is_none()).collect();
    v.sort_by(|a, b| a.next_run.partial_cmp(&b.next_run).unwrap_or(Ordering::Equal).then(a.label.cmp(&b.label)));
    v.truncate(COMING);
    v
}

/// The pinned tasks, in pin order, each with the letter that runs it from
/// the Overview.
pub fn pinned(s: &Snapshot) -> Vec<(char, &TaskView)> {
    let mut v: Vec<&TaskView> = s.tasks.iter().filter(|t| t.pin.is_some() && !t.shelf && !is_exec(t)).collect();
    v.sort_by(|a, b| {
        a.pin
            .unwrap_or(0)
            .cmp(&b.pin.unwrap_or(0))
            .then_with(|| crate::grid::cmp_ignore_case(&a.label, &b.label))
            .then_with(|| a.id.cmp(&b.id))
    });
    HINTS.chars().zip(v).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Approval, Overdue};

    fn task(id: &str) -> TaskView {
        TaskView { id: id.into(), label: id.into(), ..Default::default() }
    }

    fn snap(tasks: Vec<TaskView>) -> Snapshot {
        Snapshot { tasks, ..Default::default() }
    }

    #[test]
    fn failures_come_first_newest_on_top() {
        let missed = Overdue { at: 0.0, runs: 1, label: "03:00".into(), why: String::new() };
        let s = snap(vec![
            TaskView { overdue: Some(missed.clone()), ..task("backup") },
            TaskView { phase: Phase::Failed, since: 10.0, ..task("old") },
            TaskView { phase: Phase::Failed, since: 50.0, shelf: true, ..task("new") },
            TaskView { approval: Some(Approval::default()), ..task("repo-cron") },
            task("fine"),
            // A missed run is not news while the task is red.
            TaskView { phase: Phase::Failed, since: 5.0, overdue: Some(missed), ..task("both") },
        ]);
        let n = needs(&s, 100.0);
        let ids: Vec<&str> = n.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["new", "old", "both", "backup", "repo-cron"]);
        assert_eq!(n[3].kind, NeedKind::Missed);
        assert_eq!((n[3].mark(), n[3].action()), ("▲", "run now"));
        assert!(n[3].why.starts_with("missed 03:00"), "{}", n[3].why);
        assert_eq!(n[4].why, "schedule needs approval");
    }

    #[test]
    fn a_peer_s_failure_is_named_with_its_machine_and_dimmed_when_out_of_reach() {
        let theirs = |id: &str, unreachable: Option<f64>| TaskView {
            phase: Phase::Failed,
            since: 50.0,
            machine: Some("rime".into()),
            unreachable,
            ..task(&format!("rime.{id}"))
        };
        let s =
            snap(vec![theirs("backup", None), theirs("report", Some(40.0)), TaskView { next_run: Some(9.0), ..theirs("x", Some(1.0)) }]);
        let n = needs(&s, 100.0);
        assert_eq!(n.len(), 1);
        assert_eq!((n[0].id.as_str(), n[0].label.as_str()), ("rime.backup", "rime · rime.backup"));
        assert!(coming(&s).is_empty());
        assert_eq!(crate::status::fresh_failure(&s.tasks, 0.0), None);
        assert!(crate::status::status_line(&s.tasks[1], 100.0).starts_with("unreachable since "));
    }

    #[test]
    fn coming_up_is_the_soonest_few() {
        let at = |id: &str, t: f64| TaskView { next_run: Some(t), ..task(id) };
        let s = snap(vec![
            at("e", 50.0),
            at("a", 10.0),
            at("c", 30.0),
            TaskView { shelf: true, ..at("shelved", 1.0) },
            TaskView { approval: Some(Approval::default()), ..at("unapproved", 2.0) },
            at("b", 20.0),
            at("d", 40.0),
            task("never"),
        ]);
        let ids: Vec<&str> = coming(&s).iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);
    }

    #[test]
    fn pinned_tasks_take_letters_in_pin_order() {
        let pin = |id: &str, p: i64| TaskView { pin: Some(p), ..task(id) };
        let s = snap(vec![pin("deploy", 3), task("loose"), pin("test", 1), TaskView { shelf: true, ..pin("old", 2) }, pin("exec.x.y", 0)]);
        let got: Vec<(char, &str)> = pinned(&s).into_iter().map(|(c, t)| (c, t.id.as_str())).collect();
        assert_eq!(got, [('a', "test"), ('s', "deploy")]);
    }
}
