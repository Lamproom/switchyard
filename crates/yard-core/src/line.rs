//! The main line as both boards draw it. The train is the glance: the job on
//! the line now, then each waiting job in order with how long it has waited
//! and how long it usually takes. The timeline is the detail: the last hour
//! of heavy runs, one row each, with the queue projected past "now". `plan`
//! turns a snapshot into both, so the GTK board and the tray agree on every
//! number.

use crate::model::{ago, clock, LineRun, MainlineView, Outcome, TaskView};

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

    /// The timeline's x range in seconds from now: back to the earliest row
    /// and on past the projection, with a little room either side.
    pub fn span(&self) -> (f64, f64) {
        let from = self.rows.iter().map(|r| r.asked.min(r.start)).fold(0.0, f64::min).max(-WINDOW_SECS);
        let to = self.rows.iter().map(|r| r.end).fold(0.0, f64::max);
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
pub fn plan(m: &MainlineView, tasks: &[TaskView], now: f64) -> Plan {
    let task = |id: &str| tasks.iter().find(|t| t.id == id);
    let label = |id: &str| task(id).map(|t| t.label.clone()).unwrap_or_else(|| id.to_string());
    let mut p = Plan::default();
    // Seconds from now until the next job can start: when the first build
    // on the line should end.
    let mut free: Option<f64> = None;
    for cur in m.current.iter().chain(m.beside.iter()) {
        let v = task(cur);
        let started = v.map(|v| v.since).unwrap_or(now).min(now);
        let asked = m.asked.get(cur).copied().unwrap_or(started).min(started);
        let running = now - started;
        let usual = v.and_then(|v| v.typical);
        let left = (usual.unwrap_or(GUESS_SECS) - running).max(MIN_LEFT_SECS);
        free = Some(free.map_or(left, |f: f64| f.min(left)));
        let (what, from) = split_label(&label(cur));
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
            label: short_label(&label(cur)),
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
        let asked = m.asked.get(id).copied().or(v.map(|v| v.since)).unwrap_or(now).min(now);
        let usual = v.and_then(|v| v.typical);
        let len = usual.unwrap_or(GUESS_SECS);
        let (what, from) = split_label(&label(id));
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
            label: short_label(&label(id)),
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
    p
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
        let p = plan(&m, &tasks, 10_000.0);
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
        let p = plan(&m, &tasks, 10_000.0);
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
        let p = plan(&m, &[v], 30.0);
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
        let p = plan(&m, &tasks, now);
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
        let p = plan(&m, &tasks, now);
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
        let p = plan(&MainlineView::default(), &[], 100.0);
        assert!(p.cars.is_empty() && p.rows.is_empty());
        assert_eq!(p.clears_in, 0.0);
        assert_eq!(p.summary(), "");
        assert!(!visible(&MainlineView::default(), 100.0));
    }
}
