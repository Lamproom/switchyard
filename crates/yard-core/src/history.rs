//! Run history: one record per finished run, and the views built from it.
//!
//! A history should answer questions, not store output: when did this start
//! breaking and what fixed it, is it getting slower, what did I spend today
//! waiting on. So runs fold into **episodes** (twelve green runs are one line;
//! a failure streak followed by a pass is one "broken, then fixed" line), and
//! the week folds into four numbers.

use crate::errors::ErrorHit;
use crate::model::{duration, Outcome};
use crate::status::error_code;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StepTime {
    pub name: String,
    pub secs: f64,
    /// More than 1 when the retry policy had to step in.
    pub attempts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct GitRef {
    pub sha: String,
    pub branch: String,
    pub dirty: u32,
}

/// A picture produced by a run and added to Lineside's shelf.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunShot {
    /// Path to the picture on Lineside's shelf.
    pub path: String,
    /// Lineside's shelf id, when `lineside add --json` returned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunRecord {
    pub run: u64,
    pub task: String,
    pub label: String,
    /// When it was asked for (unix seconds).
    pub requested: f64,
    pub started: f64,
    pub ended: f64,
    pub outcome: Outcome,
    #[serde(default)]
    pub code: i32,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub error: Option<ErrorHit>,
    #[serde(default)]
    pub steps: Vec<StepTime>,
    /// Time in the main-line queue, memory waits included.
    #[serde(default)]
    pub queued_secs: f64,
    #[serde(default)]
    pub build_secs: f64,
    #[serde(default)]
    pub run_secs: f64,
    #[serde(default)]
    pub peak_mem: Option<u64>,
    #[serde(default)]
    pub mem_cap: Option<u64>,
    /// How `mem_cap` came about when it was not asked for outright ("learned:
    /// most 1.4 GB in its last 6 good runs").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_from: Option<String>,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub git: Option<GitRef>,
    /// This run's own copy of its log, when one was kept.
    #[serde(default)]
    pub log: Option<String>,
    /// Who started it. Older records were all started by hand.
    #[serde(default)]
    pub trigger: Trigger,
    /// The place it ran on; absent for here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// The tests its log names as failed (`errors::failed_tests`), for a
    /// failed run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_tests: Vec<String>,
    /// Picture sent to Lineside when this run ended (from the task's `shot`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shot: Option<RunShot>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    /// The task's `schedule` or a one-off `--at` run.
    Schedule,
    /// A watched systemd timer's own run.
    Timer,
    /// Recorded with `yard mark`: the work happened outside Switchyard.
    Mark,
    /// The board, the CLI or a restart; or one this yard has no word for yet,
    /// from a newer one's History.
    #[default]
    #[serde(other)]
    Manual,
}

impl RunRecord {
    /// Its memory cap in words, with how it came about when it was not asked
    /// for outright: "3.0 GB learned", "16 GB default".
    pub fn cap_words(&self, cap: u64) -> String {
        let cap = crate::size::human(cap);
        match self.mem_from.as_deref().and_then(|f| f.split(':').next()) {
            Some(how) => format!("{cap} {how}"),
            None => cap,
        }
    }

    pub fn retried(&self) -> bool {
        self.steps.iter().any(|s| s.attempts > 1)
    }

    /// The time that matters for "is it getting slower": the build when there
    /// is one, otherwise the whole run.
    pub fn work_secs(&self) -> f64 {
        if self.build_secs > 0.0 {
            self.build_secs
        } else {
            (self.ended - self.started).max(0.0)
        }
    }

    /// "go", "stop", "stopped" (by hand) or "retry": how a run is drawn.
    pub fn mark(&self) -> &'static str {
        match self.outcome {
            Outcome::Failed => "stop",
            Outcome::Stopped => "stopped",
            Outcome::Missed => "missed",
            _ if self.retried() => "retry",
            _ => "go",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Lamp {
    Go,
    Stop,
    /// Broken, then fixed: drawn half red, half green.
    Fix,
    Caution,
    /// Scheduled runs that did not happen.
    Missed,
    #[serde(other)]
    Frost,
}

impl Lamp {
    /// The state in a word, for whoever can't go by its color.
    pub fn word(&self) -> &'static str {
        match self {
            Lamp::Go => "ok",
            Lamp::Stop => "failed",
            Lamp::Fix => "failed, then fixed",
            Lamp::Caution => "ok, but slower or retried",
            Lamp::Missed => "missed",
            Lamp::Frost => "stopped",
        }
    }
}

/// An episode's runs in words: "3 ok, 1 failed".
pub fn marks_spoken(marks: &[String]) -> String {
    use std::fmt::Write;
    let (mut go, mut retry, mut stop, mut stopped) = (0usize, 0usize, 0usize, 0usize);
    for m in marks {
        match m.as_str() {
            "go" => go += 1,
            "retry" => retry += 1,
            "stop" => stop += 1,
            "stopped" => stopped += 1,
            _ => {}
        }
    }
    let mut out = String::new();
    for (n, w) in [(go, "ok"), (retry, "retried"), (stop, "failed"), (stopped, "stopped")] {
        if n > 0 {
            if !out.is_empty() {
                out.push_str(", ");
            }
            let _ = write!(out, "{n} {w}");
        }
    }
    out
}

/// One line of the feed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Episode {
    pub task: String,
    pub who: String,
    pub lamp: Lamp,
    pub what: String,
    pub sub: String,
    /// A highlighted chip: text and kind ("warn", "ok", "bad").
    pub chip: Option<(String, String)>,
    pub when: String,
    pub marks: Vec<String>,
    pub detail: String,
    pub runs: Vec<u64>,
    pub ended: f64,
}

impl Episode {
    /// Names the episode while runs are added to the feed: its task and its
    /// first run.
    pub fn key(&self) -> String {
        format!("{}#{}", self.task, self.runs.iter().min().copied().unwrap_or(0))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Day {
    pub label: String,
    pub episodes: Vec<Episode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct WeekStats {
    pub building_secs: f64,
    pub waiting_secs: f64,
    pub runs: usize,
    pub failures: usize,
    /// "task step" with the most retries, and how many.
    pub flakiest: Option<(String, u32)>,
    /// The task whose work time grew the most against its earlier runs.
    pub slower: Option<(String, f64)>,
}

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mid = v.len() / 2;
    Some(*v.select_nth_unstable_by(mid, f64::total_cmp).1)
}

/// Hours and minutes in local time, "13:40".
pub fn clock_time(t: f64) -> String {
    let (y, m, d, h, min) = local_parts(t);
    let _ = (y, m, d);
    format!("{h}:{min:02}")
}

/// Local calendar parts without a timezone library: the daemon's notion of
/// local time comes in as an offset (`TZ_OFFSET`, set by [`set_local_offset`]).
fn local_parts(t: f64) -> (i64, u32, u32, u32, u32) {
    let secs = t as i64 + LOCAL_OFFSET.load(std::sync::atomic::Ordering::Relaxed);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = civil(days);
    (y, m, d, (rem / 3600) as u32, ((rem / 60) % 60) as u32)
}

/// The local year and month of a timestamp.
pub fn year_month(t: f64) -> (i64, u32) {
    let (y, m, _, _, _) = local_parts(t);
    (y, m)
}

static LOCAL_OFFSET: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Seconds east of UTC, so days break at local midnight.
pub fn set_local_offset(secs: i64) {
    LOCAL_OFFSET.store(secs, std::sync::atomic::Ordering::Relaxed);
}

fn civil(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's days-to-civil.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// "today", "yday", "mon": a short day name for chart labels.
pub fn short_day(t: f64, now: f64) -> String {
    match day_index(now) - day_index(t) {
        0 => "today".into(),
        1 => "yday".into(),
        _ => ["thu", "fri", "sat", "sun", "mon", "tue", "wed"][day_index(t).rem_euclid(7) as usize].into(),
    }
}

fn day_index(t: f64) -> i64 {
    (t as i64 + LOCAL_OFFSET.load(std::sync::atomic::Ordering::Relaxed)).div_euclid(86400)
}

fn day_label(day: i64, today: i64) -> String {
    match today - day {
        0 => "TODAY".into(),
        1 => "YESTERDAY".into(),
        n if n < 7 => ["THU", "FRI", "SAT", "SUN", "MON", "TUE", "WED"][day.rem_euclid(7) as usize].into(),
        _ => {
            let (_, m, d) = civil(day);
            let months = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
            format!("{} {d}", months[(m - 1) as usize])
        }
    }
}

fn short(sha: &Option<GitRef>) -> Option<String> {
    sha.as_ref().filter(|g| !g.sha.is_empty()).map(|g| g.sha.chars().take(7).collect())
}

/// The step that grew the most between two sets of runs, with the growth.
fn grown_step(before: &[&RunRecord], now: &[&RunRecord]) -> Option<(String, f64)> {
    use std::collections::HashMap;
    fn per_step<'a>(rs: &[&'a RunRecord]) -> HashMap<&'a str, f64> {
        let mut m: HashMap<&'a str, Vec<f64>> = HashMap::new();
        for r in rs {
            for s in &r.steps {
                m.entry(s.name.as_str()).or_default().push(s.secs);
            }
        }
        m.into_iter().filter_map(|(k, mut v)| median(&mut v).map(|x| (k, x))).collect()
    }
    let (a, b) = (per_step(before), per_step(now));
    b.iter()
        .filter_map(|(&k, &v)| a.get(k).filter(|&&x| x > 1.0).map(|&x| (k, v / x - 1.0)))
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .map(|(k, g)| (k.to_string(), g))
}

/// Folds records (any order) into episodes grouped by local day, newest first.
pub fn episodes(records: &[RunRecord], now: f64) -> Vec<Day> {
    use std::collections::{HashMap, VecDeque};
    let tz_off = LOCAL_OFFSET.load(std::sync::atomic::Ordering::Relaxed);
    let day_of = |t: f64| (t as i64 + tz_off).div_euclid(86400);
    let mut by_task: HashMap<&str, Vec<&RunRecord>> = HashMap::new();
    // Runs that did not happen are no part of a streak.
    let mut missed: HashMap<(&str, i64), Vec<&RunRecord>> = HashMap::new();
    for r in records {
        if r.outcome == Outcome::Missed {
            missed.entry((&r.task, day_of(r.ended))).or_default().push(r);
        } else {
            by_task.entry(&r.task).or_default().push(r);
        }
    }
    let mut eps: Vec<Episode> = missed.into_values().map(|rs| skipped(&rs)).collect();
    let mut scratch = Vec::with_capacity(16);
    let mut earlier: VecDeque<&RunRecord> = VecDeque::with_capacity(10);
    for (task, mut runs) in by_task {
        if !runs.is_sorted_by(|a, b| a.ended <= b.ended) {
            runs.sort_by(|a, b| a.ended.total_cmp(&b.ended));
        }
        earlier.clear();
        // Split into same-day stretches, then into streaks inside a day.
        let mut i = 0;
        while i < runs.len() {
            let day = day_of(runs[i].ended);
            let mut j = i;
            while j < runs.len() && day_of(runs[j].ended) == day {
                j += 1;
            }
            let today_runs = &runs[i..j];
            // Compute day's usual median once for all green streaks today.
            scratch.clear();
            for r in &earlier {
                scratch.push(r.work_secs());
            }
            let usual = median(&mut scratch);
            let mut k = 0;
            while k < today_runs.len() {
                let failing = today_runs[k].outcome == Outcome::Failed;
                let mut e = k;
                eps.push(if failing {
                    // To the pass that ends it, or its last failure. A run
                    // stopped by hand is neither.
                    let ok = |r: &&RunRecord| r.outcome == Outcome::Ok;
                    let fix = today_runs[k..].iter().position(ok).map(|i| k + i);
                    e = fix.unwrap_or_else(|| k + 1 + today_runs[k..].iter().rposition(|r| r.outcome == Outcome::Failed).unwrap_or(0));
                    let later = runs[j..].iter().copied().find(ok);
                    let ep = broken(task, &today_runs[k..e], fix.map(|i| today_runs[i]), later, now);
                    k = if fix.is_some() { e + 1 } else { e };
                    ep
                } else {
                    while e < today_runs.len() && today_runs[e].outcome != Outcome::Failed {
                        e += 1;
                    }
                    let streak = &today_runs[k..e];
                    let earlier_slice = earlier.make_contiguous();
                    let ep = green(task, streak, earlier_slice, usual, &mut scratch);
                    k = e;
                    ep
                });
            }
            // Advance rolling 10 most recent Ok runs (newest last, or order doesn't matter for median).
            for &r in today_runs {
                if r.outcome == Outcome::Ok {
                    if earlier.len() == 10 {
                        earlier.pop_front();
                    }
                    earlier.push_back(r);
                }
            }
            i = j;
        }
    }
    eps.sort_by(|a, b| b.ended.total_cmp(&a.ended).then_with(|| a.task.cmp(&b.task)));
    let today = day_of(now);
    let mut days: Vec<Day> = vec![];
    for e in eps {
        let label = day_label(day_of(e.ended), today);
        match days.last_mut() {
            Some(d) if d.label == label => d.episodes.push(e),
            _ => days.push(Day { label, episodes: vec![e] }),
        }
    }
    days
}

/// A day's scheduled runs of one task that did not happen.
fn skipped(runs: &[&RunRecord]) -> Episode {
    let last = runs.iter().max_by(|a, b| a.ended.total_cmp(&b.ended)).expect("a group has one");
    Episode {
        task: last.task.clone(),
        who: last.label.clone(),
        lamp: Lamp::Missed,
        what: if runs.len() == 1 { "missed".into() } else { format!("missed, {} times", runs.len()) },
        sub: last.message.clone().unwrap_or_default(),
        chip: None,
        when: clock_time(last.ended),
        marks: vec![],
        detail: runs.iter().filter_map(|r| r.message.clone()).collect::<Vec<_>>().join(". "),
        runs: runs.iter().map(|r| r.run).collect(),
        ended: last.ended,
    }
}

/// `streak` starts with a failure; `fix` is the same day's pass that ended
/// it, `later` a later day's.
fn broken(task: &str, streak: &[&RunRecord], fix: Option<&RunRecord>, later: Option<&RunRecord>, now: f64) -> Episode {
    let fails: Vec<&RunRecord> = streak.iter().copied().filter(|r| r.outcome == Outcome::Failed).collect();
    let first = fails[0];
    let last = fails[fails.len() - 1];
    let err = fails
        .iter()
        .rev()
        .find_map(|r| r.error.as_ref())
        .map(|e| {
            let loc = match (&e.file, e.line) {
                (Some(f), Some(l)) => format!(" {}:{l}", f.rsplit(['/', '\\']).next().unwrap_or(f)),
                _ => String::new(),
            };
            match error_code(&e.text) {
                Some(c) => format!("{c}{loc}"),
                None if !loc.is_empty() => loc.trim().to_string(),
                None => e.text.chars().take(60).collect::<String>(),
            }
        })
        .or_else(|| last.message.clone())
        .unwrap_or_else(|| "failed".into());
    let n = fails.len();
    let fails_txt = if n == 1 { "1 fail".to_string() } else { format!("{n} fails") };
    let mut marks: Vec<String> = streak.iter().map(|r| r.mark().to_string()).collect();
    let mut runs: Vec<u64> = streak.iter().map(|r| r.run).collect();
    match fix {
        Some(f) => {
            marks.push(f.mark().into());
            runs.push(f.run);
            let mins = ((f.ended - first.ended) / 60.0).round().max(1.0);
            let by = short(&f.git).map(|s| format!(", fixed by {s}")).unwrap_or_else(|| ", then passed".into());
            Episode {
                task: task.into(),
                who: f.label.clone(),
                lamp: Lamp::Fix,
                what: format!("broken for {}{by}", duration(mins * 60.0).replace(" 0s", "")),
                sub: format!("{fails_txt} · {err}"),
                chip: None,
                when: clock_time(f.ended),
                marks,
                runs,
                detail: format!(
                    "First failure at {}{}. Passed again at {}.",
                    clock_time(first.ended),
                    short(&first.git).map(|s| format!(" on {s}")).unwrap_or_default(),
                    clock_time(f.ended)
                ),
                ended: f.ended,
            }
        }
        None => Episode {
            task: task.into(),
            who: last.label.clone(),
            lamp: if later.is_some() { Lamp::Fix } else { Lamp::Stop },
            what: match (n, later) {
                (1, _) => "failed".into(),
                (n, None) => format!("failing, {n} in a row"),
                (n, Some(_)) => format!("failed, {n} in a row"),
            },
            sub: err,
            chip: later.is_none().then(|| ("still red".into(), "bad".into())),
            when: clock_time(last.ended),
            marks,
            runs,
            detail: match later {
                Some(ok) => {
                    format!("First failure at {}. Passed again {} later.", clock_time(first.ended), duration(ok.ended - first.ended))
                }
                None => format!(
                    "Failing since {} ({} ago). {}",
                    clock_time(first.ended),
                    duration((now - first.ended).max(0.0)),
                    last.message.clone().unwrap_or_default()
                ),
            },
            ended: last.ended,
        },
    }
}

fn green(task: &str, runs: &[&RunRecord], earlier: &[&RunRecord], usual: Option<f64>, scratch: &mut Vec<f64>) -> Episode {
    let last = runs[runs.len() - 1];
    let passed: Vec<&RunRecord> = runs.iter().copied().filter(|r| r.outcome != Outcome::Stopped).collect();
    let stopped = passed.is_empty();
    // A run stopped by hand is no pass, and took as long as someone let it.
    let counted: &[&RunRecord] = if stopped { runs } else { &passed };
    let n = counted.len();
    scratch.clear();
    scratch.extend(counted.iter().map(|r| r.work_secs()));
    let med = median(scratch).unwrap_or(0.0);
    let retries: u32 = runs.iter().flat_map(|r| r.steps.iter()).map(|s| s.attempts.saturating_sub(1)).sum();
    let queued: f64 = runs.iter().map(|r| r.queued_secs).sum();
    let what = if stopped {
        if n == 1 {
            "ran, stopped by hand".into()
        } else {
            format!("{n} sessions")
        }
    } else {
        let ok = if n == 1 { "ok".to_string() } else { format!("{n} ok") };
        match runs.len() - n {
            0 => ok,
            s => format!("{ok}, {s} stopped"),
        }
    };
    let mut chip = None;
    let mut lamp = if stopped { Lamp::Frost } else { Lamp::Go };
    let mut sub = if stopped {
        scratch.clear();
        scratch.extend(runs.iter().map(|r| r.run_secs.max(r.ended - r.started)));
        let ran = median(scratch).unwrap_or(0.0);
        format!("ran {}", duration(ran))
    } else if med > 0.5 {
        format!("{} median", duration(med))
    } else {
        String::new()
    };
    let mut detail = String::new();
    if let Some(u) = usual.filter(|u| *u > 2.0) {
        let growth = med / u - 1.0;
        if growth >= 0.2 && n >= 2 && !stopped {
            let step = grown_step(earlier, counted).filter(|(_, g)| *g > 0.15);
            sub = format!("usually {}, now {}", duration(u), duration(med));
            chip = Some((
                format!("+{:.0}%{}", growth * 100.0, step.as_ref().map(|(s, _)| format!(" {s}")).unwrap_or_default()),
                "warn".into(),
            ));
            lamp = Lamp::Caution;
            detail = match &step {
                Some((s, g)) => format!("The {s} step is {:.0}% slower than in the runs before.", g * 100.0),
                None => "Every run took longer than the ones before.".into(),
            };
        } else if growth <= -0.2 && n >= 2 && !stopped {
            chip = Some((format!("{:.0}% faster", -growth * 100.0), "ok".into()));
        }
    }
    if let Some((k, v)) = last.params.iter().next() {
        sub = if sub.is_empty() { format!("{k} {v}") } else { format!("{sub} · {k} {v}") };
    }
    if retries > 0 {
        let s = if retries == 1 { "retry" } else { "retries" };
        if detail.is_empty() {
            detail = format!("{retries} {s}: a step crashed and passed when tried again.");
        }
        if chip.is_none() {
            chip = Some((format!("{retries} {s}"), "warn".into()));
        }
    }
    if queued >= 60.0 {
        let q = format!("waited {} on the main line", duration(queued));
        if chip.is_none() && n == 1 {
            lamp = Lamp::Caution;
            chip = Some((q.clone(), "warn".into()));
        }
        detail = if detail.is_empty() { format!("{q}.") } else { format!("{detail} {q}.") };
    }
    if detail.is_empty() {
        detail = match (runs[0].git.as_ref(), last.git.as_ref()) {
            (Some(a), Some(b)) if a.sha != b.sha => {
                format!("{} to {} on {}.", &a.sha[..a.sha.len().min(7)], &b.sha[..b.sha.len().min(7)], b.branch)
            }
            (_, Some(b)) if !b.sha.is_empty() => format!("{} on {}.", &b.sha[..b.sha.len().min(7)], b.branch),
            _ => "Nothing unusual.".into(),
        };
    }
    Episode {
        task: task.into(),
        who: last.label.clone(),
        lamp,
        what,
        sub,
        chip,
        when: if runs.len() == 1 { clock_time(last.ended) } else { format!("since {}", clock_time(runs[0].started)) },
        marks: runs.iter().map(|r| r.mark().to_string()).collect(),
        runs: runs.iter().map(|r| r.run).collect(),
        detail,
        ended: last.ended,
    }
}

/// How far back "this week" goes.
pub const WEEK_SECS: f64 = 7.0 * 86400.0;

/// The week in four numbers. `records` has to hold all of it.
pub fn week_stats(records: &[RunRecord], now: f64) -> WeekStats {
    use std::collections::HashMap;
    let mut s = WeekStats::default();
    let mut retries: HashMap<(&str, &str), u32> = HashMap::new();
    let mut by_task: HashMap<&str, Vec<(f64, f64)>> = HashMap::new();
    for r in records {
        if now - r.ended < WEEK_SECS && r.outcome != Outcome::Missed {
            s.runs += 1;
            s.building_secs += r.build_secs;
            s.waiting_secs += r.queued_secs;
            if r.outcome == Outcome::Failed {
                s.failures += 1;
            }
            for st in &r.steps {
                if st.attempts > 1 {
                    *retries.entry((r.label.as_str(), st.name.as_str())).or_default() += st.attempts - 1;
                }
            }
        }
        if r.outcome == Outcome::Ok {
            by_task.entry(r.label.as_str()).or_default().push((r.ended, r.work_secs()));
        }
    }
    s.flakiest = retries.into_iter().max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0))).map(|((l, st), n)| (format!("{l} {st}"), n));
    let mut scratch = Vec::new();
    s.slower = by_task
        .into_iter()
        .filter_map(|(label, mut rs)| {
            if rs.len() < 6 {
                return None;
            }
            if !rs.is_sorted_by(|a, b| a.0 <= b.0) {
                rs.sort_by(|a, b| a.0.total_cmp(&b.0));
            }
            let split = rs.len() * 2 / 3;
            scratch.clear();
            scratch.extend(rs[..split].iter().map(|&(_, w)| w));
            let before = median(&mut scratch)?;
            scratch.clear();
            scratch.extend(rs[split..].iter().map(|&(_, w)| w));
            let after = median(&mut scratch)?;
            (before > 2.0).then_some((label, after / before - 1.0))
        })
        .filter(|(_, g)| *g >= 0.15)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(l, g)| (l.to_string(), g));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(run: u64, task: &str, ended: f64, outcome: Outcome, build: f64) -> RunRecord {
        RunRecord {
            run,
            task: task.into(),
            label: task.into(),
            requested: ended - build,
            started: ended - build,
            ended,
            outcome,
            code: if outcome == Outcome::Failed { 1 } else { 0 },
            message: None,
            error: None,
            steps: vec![StepTime { name: "build".into(), secs: build, attempts: 1 }],
            queued_secs: 0.0,
            build_secs: build,
            run_secs: 0.0,
            peak_mem: None,
            mem_cap: None,
            mem_from: None,
            params: BTreeMap::new(),
            variant: None,
            git: Some(GitRef { sha: format!("{run:07}"), branch: "main".into(), dirty: 0 }),
            log: None,
            trigger: Trigger::Manual,
            place: None,
            failed_tests: vec![],
            shot: None,
        }
    }

    const DAY: f64 = 86400.0;

    #[test]
    fn folds_greens_and_fixes() {
        let t0 = 100.0 * DAY + 9.0 * 3600.0;
        let mut rs = vec![];
        for i in 0..5 {
            rs.push(rec(i, "api", t0 + i as f64 * 600.0, Outcome::Ok, 100.0));
        }
        for i in 5..8 {
            rs.push(rec(i, "api", t0 + i as f64 * 600.0, Outcome::Failed, 30.0));
        }
        rs.push(rec(8, "api", t0 + 8.0 * 600.0, Outcome::Ok, 100.0));
        let days = episodes(&rs, t0 + DAY / 3.0);
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].label, "TODAY");
        let eps = &days[0].episodes;
        assert_eq!(eps.len(), 2, "{eps:#?}");
        assert_eq!(eps[0].lamp, Lamp::Fix);
        assert!(eps[0].what.contains("fixed by 0000008"), "{}", eps[0].what);
        assert_eq!(eps[0].marks, vec!["stop", "stop", "stop", "go"]);
        assert_eq!(eps[1].what, "5 ok");
    }

    #[test]
    fn flags_slowdowns_and_open_failures() {
        let t0 = 200.0 * DAY + 9.0 * 3600.0;
        let mut rs = vec![];
        for i in 0..6 {
            rs.push(rec(i, "web", t0 - DAY + i as f64 * 600.0, Outcome::Ok, 100.0));
        }
        for i in 6..10 {
            rs.push(rec(i, "web", t0 + i as f64 * 600.0, Outcome::Ok, 140.0));
        }
        rs.push(rec(10, "docs", t0 + 3600.0, Outcome::Failed, 5.0));
        let days = episodes(&rs, t0 + 4.0 * 3600.0);
        assert_eq!(days[0].label, "TODAY");
        let web = days[0].episodes.iter().find(|e| e.task == "web").unwrap();
        assert_eq!(web.lamp, Lamp::Caution);
        assert!(web.chip.as_ref().unwrap().0.starts_with("+40%"), "{:?}", web.chip);
        let docs = days[0].episodes.iter().find(|e| e.task == "docs").unwrap();
        assert_eq!(docs.lamp, Lamp::Stop);
        assert_eq!(days[1].label, "YESTERDAY");
        let w = week_stats(&rs, t0 + 4.0 * 3600.0);
        assert_eq!(w.runs, 11);
        assert_eq!(w.failures, 1);
        assert!(w.slower.unwrap().1 > 0.3);
    }

    #[test]
    fn a_stopped_run_is_no_fix_and_no_pass() {
        let t0 = 300.0 * DAY + 9.0 * 3600.0;
        let at = |outcomes: &[Outcome]| -> Vec<RunRecord> {
            outcomes.iter().enumerate().map(|(i, o)| rec(i as u64, "dev", t0 + i as f64 * 600.0, *o, 100.0)).collect()
        };
        let told = |outcomes: &[Outcome]| -> Vec<(String, bool)> {
            let days = episodes(&at(outcomes), t0 + 6.0 * 3600.0);
            days[0].episodes.iter().map(|e| (e.what.clone(), e.chip.as_ref().is_some_and(|c| c.0 == "still red"))).collect()
        };
        use Outcome::{Failed as F, Ok as O, Stopped as S};
        assert_eq!(told(&[F, F, S]), [("ran, stopped by hand".to_string(), false), ("failing, 2 in a row".to_string(), true)]);
        assert_eq!(told(&[F, S, F]), [("failing, 2 in a row".to_string(), true)]);
        assert_eq!(marks_spoken(&episodes(&at(&[F, S, F]), t0 + 3600.0)[0].episodes[0].marks), "2 failed, 1 stopped");
        assert_eq!(told(&[F, S, O]), [("broken for 20m, fixed by 0000002".to_string(), false)]);
        assert_eq!(told(&[O, S, O]), [("2 ok, 1 stopped".to_string(), false)]);
        // Fixed on a later day: over, on the day it failed too.
        let mut rs = at(&[F]);
        rs.push(rec(1, "dev", t0 + DAY, O, 100.0));
        let days = episodes(&rs, t0 + DAY + 3600.0);
        let e = &days[1].episodes[0];
        assert_eq!((e.what.as_str(), e.lamp.clone(), &e.chip), ("failed", Lamp::Fix, &None));
        assert!(e.detail.ends_with("Passed again 24h 0m later."), "{}", e.detail);
    }

    #[test]
    fn a_missed_run_is_no_run() {
        let t0 = 300.0 * DAY + 9.0 * 3600.0;
        let mut rs: Vec<RunRecord> = (0..3).map(|i| rec(i, "backup", t0 + i as f64 * 600.0, Outcome::Ok, 100.0)).collect();
        let miss = RunRecord { message: Some("the machine was asleep".into()), ..rec(9, "backup", t0 + 900.0, Outcome::Missed, 0.0) };
        rs.insert(2, miss);
        let eps = &episodes(&rs, t0 + 3600.0)[0].episodes;
        assert_eq!(eps.len(), 2, "{eps:#?}");
        assert_eq!((eps[0].what.as_str(), eps[0].lamp.clone()), ("3 ok", Lamp::Go));
        assert_eq!((eps[1].what.as_str(), eps[1].lamp.clone()), ("missed", Lamp::Missed));
        assert!(eps[1].sub.contains("asleep") && eps[1].marks.is_empty());
        let w = week_stats(&rs, t0 + 3600.0);
        assert_eq!((w.runs, w.failures, w.building_secs), (3, 0, 300.0));
        assert_eq!(serde_json::from_str::<Lamp>("\"Sparkle\"").unwrap(), Lamp::Frost);
    }

    #[test]
    fn codes() {
        assert_eq!(error_code("src/a.ts(3,5): error TS2339: nope").as_deref(), Some("TS2339"));
        assert_eq!(error_code("error[E0425]: cannot find").as_deref(), Some("E0425"));
        assert_eq!(error_code("plain failure"), None);
    }

    #[test]
    fn calendar() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_402), (2025, 11, 10));
        set_local_offset(0);
        assert_eq!(clock_time(3600.0 * 13.0 + 40.0 * 60.0), "13:40");
        assert_eq!(day_label(5, 5), "TODAY");
        assert_eq!(day_label(4, 5), "YESTERDAY");
    }
}
