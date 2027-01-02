//! What Switchyard remembers between runs: results, durations, parameter
//! history and your Shelf choices. Stored as JSON in the state directory.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use yard_core::errors::ErrorHit;
use yard_core::model::{LastRun, ParamUse};

const KEEP_RUNS: usize = 50;
const KEEP_DURATIONS: usize = 10;
/// Execs are any command anyone ran: what is kept of them ends.
pub(crate) const KEEP_EXECS: usize = 1000;
pub(crate) const KEEP_EXEC_SECS: f64 = 30.0 * 86400.0;
const HALF_LIFE_DAYS: f64 = 7.0;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TaskHist {
    #[serde(default)]
    pub runs: Vec<f64>,
    #[serde(default)]
    pub durations: Vec<f64>,
    /// Cores each good build used at its busiest (a short average), newest
    /// last: what the main line expects of the task before it shares.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpus: Vec<f32>,
    /// Memory each good build used at its most, newest last: how much more
    /// the main line expects of one that runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mems: Vec<u64>,
    /// Its last run killed for memory, while it still counts: what an exec
    /// with no `--mem` asks for stays above it (see `learn_mem`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_kill: Option<MemKill>,
    #[serde(default)]
    pub last: Option<LastRun>,
    #[serde(default)]
    pub params: BTreeMap<String, Vec<ParamUse>>,
    /// The failure its lamp is red for, until someone acknowledges it or a
    /// later run passes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Failure>,
    /// Active desktop failure notification ID on Linux, replaced on repeat
    /// failure and closed when the task passes or is acknowledged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_id: Option<u32>,
    /// Scheduled runs that did not happen, until one finishes or someone
    /// acknowledges it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed: Option<Missed>,
    /// Its schedule's next run as last planned, so the next daemon knows
    /// whether it passed meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<Due>,
    /// For a task with a `target`: the commit its last good run (or `yard
    /// mark`) put there.
    #[serde(default)]
    pub delivered: Option<Delivered>,
    /// For a task with a `target`: the latest try, when it failed. A stopped
    /// one after it is no news; the next good one ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undelivered: Option<Failure>,
}

/// A run killed for passing its memory cap.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct MemKill {
    /// The cap it was killed at.
    pub cap: u64,
    /// Good builds since; at `KEEP_DURATIONS` the kill is forgotten, like
    /// the peaks it came before.
    pub good: u32,
}

/// The least an exec with no `--mem` asks for.
pub const MEM_FLOOR: u64 = 2 << 30;
const GB: u64 = 1 << 30;

/// Where an exec's memory request came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MemFrom {
    /// `--mem`, or a manifest's `mem`.
    Asked,
    /// Nothing seen of it, or of commands like it: `[mainline] mem`.
    Default,
    /// The peaks of its recent good runs (or, `like`, of the same program in
    /// the same repo with other arguments).
    Learned { runs: usize, most: u64, like: bool },
    /// Its last run was killed at `cap`: twice that, at least.
    Raised { cap: u64 },
}

/// What an exec with no `--mem` asks for, from the peaks of its recent good
/// runs and the cap of a recent memory kill: half again the most it used
/// plus 1 GB, in whole GB, never under `MEM_FLOOR`; and at least twice the
/// cap it was last killed at, so a learned cap never kills it twice. With
/// nothing to go on, `default`.
///
/// The margin is from History in 2026-12: over 6,000 good exec runs, 0.4%
/// used more than this rule would have asked of them from the runs before,
/// and the mean request was 3.6 GB against the 16 GB everyone asked for.
impl MemFrom {
    /// How the request came about, for History and the boards; none for one
    /// asked for outright.
    pub fn note(&self) -> Option<String> {
        use yard_core::size::human;
        match self {
            MemFrom::Asked => None,
            MemFrom::Default => Some("default: nothing like it seen yet".into()),
            MemFrom::Learned { runs, most, like: false } => {
                Some(format!("learned: most {} in its last {runs} good run{}", human(*most), if *runs == 1 { "" } else { "s" }))
            }
            MemFrom::Learned { runs, most, like: true } => Some(format!(
                "learned: most {} in {runs} run{} of it with other arguments",
                human(*most),
                if *runs == 1 { "" } else { "s" }
            )),
            MemFrom::Raised { cap } => Some(format!("raised: killed at {} last time", human(*cap))),
        }
    }
}

pub fn learn_mem(peaks: &[u64], kill: Option<u64>, default: u64) -> (u64, MemFrom) {
    let most = peaks.iter().copied().max();
    let learned = most.map(|m| {
        let want = m.saturating_add(m / 2).saturating_add(GB);
        want.div_ceil(GB).saturating_mul(GB).max(MEM_FLOOR)
    });
    match (learned, kill) {
        (_, Some(cap)) if learned.is_none_or(|l| l < cap.saturating_mul(2)) => {
            (cap.saturating_mul(2).max(MEM_FLOOR), MemFrom::Raised { cap })
        }
        (Some(l), _) => (l, MemFrom::Learned { runs: peaks.len(), most: most.unwrap_or(0), like: false }),
        (None, _) => (default, MemFrom::Default),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Missed {
    /// Unix seconds of the first slot missed.
    pub at: f64,
    pub runs: u32,
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Due {
    /// The schedule as written.
    pub schedule: String,
    /// Unix seconds.
    pub at: f64,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A failure, and when it was.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Failure {
    /// Unix seconds.
    pub at: f64,
    pub message: Option<String>,
    pub error: Option<ErrorHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Delivered {
    pub sha: String,
    /// Uncommitted changes in the tree it was built from.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dirty: u32,
    /// Unix seconds.
    pub at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct History {
    #[serde(default)]
    pub tasks: BTreeMap<String, TaskHist>,
    /// Explicit Shelf placement chosen on the board; overrides the manifest.
    #[serde(default)]
    pub shelved: BTreeMap<String, bool>,
    /// One-off runs waiting for their time, by task. Kept here so they
    /// survive a daemon restart.
    #[serde(default)]
    pub later: BTreeMap<String, Later>,
}

/// A run asked for at a time (`yard run <id> --at 18:00`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Later {
    /// Unix seconds.
    pub at: f64,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub clean: bool,
}

/// Writes `text` so that a crash or a power cut leaves the old file or the new
/// one, never half of either.
pub fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

/// Atomically replaces a reconstructible cache file without `fsync`.
pub fn write_cache(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// Where a file that does not parse is kept: `state.json.bad`, then
/// `state.json.bad.2` and so on.
fn bad_copy(path: &Path) -> PathBuf {
    let name = |n: u32| {
        let mut p = path.as_os_str().to_owned();
        p.push(if n == 1 { ".bad".to_string() } else { format!(".bad.{n}") });
        PathBuf::from(p)
    };
    (1..).map(name).find(|p| !p.exists()).unwrap_or_else(|| name(1))
}

/// A state file that could not be read, kept beside the new one.
#[derive(Debug, Clone, PartialEq)]
pub struct BadState {
    pub kept: PathBuf,
    pub why: String,
}

/// One an earlier start kept, which nobody has dealt with yet.
fn earlier(path: &Path) -> Option<BadState> {
    let mut kept = path.as_os_str().to_owned();
    kept.push(".bad");
    let kept = PathBuf::from(kept);
    kept.exists().then(|| BadState { kept, why: "at an earlier start".into() })
}

/// Writes `state.json` on a thread of its own: syncing it to disk can take a
/// while. The newest text wins, and one like the last is not written again.
pub struct Saver {
    tx: Option<Sender<String>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Saver {
    pub fn new(path: PathBuf) -> Saver {
        let (tx, rx) = channel::<String>();
        let thread = std::thread::spawn(move || {
            let mut last = String::new();
            while let Ok(mut text) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    text = newer;
                }
                if text == last {
                    continue;
                }
                if let Err(e) = write_whole(&path, &text) {
                    eprintln!("switchyard: could not write {}: {e}", path.display());
                } else {
                    last = text;
                }
            }
        });
        Saver { tx: Some(tx), thread: Some(thread) }
    }

    pub fn save(&mut self, h: &History) {
        let Ok(text) = serde_json::to_string(h) else { return };
        if let Some(tx) = &self.tx {
            let _ = tx.send(text);
        }
    }

    /// Waits until everything is on disk.
    pub fn finish(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl History {
    /// What was remembered, and the file it could not be read from, if it
    /// could not: that one is kept, since the next save takes its place.
    pub fn load(path: &Path) -> (History, Option<BadState>) {
        let why = match std::fs::read_to_string(path) {
            Ok(t) => match serde_json::from_str::<History>(&t) {
                Ok(mut h) => {
                    // Up to 0.17.1 a run its place had not measured was kept
                    // as one that used no memory.
                    h.tasks.values_mut().for_each(|t| t.mems.retain(|m| *m > 0));
                    return (h, earlier(path));
                }
                Err(e) => e.to_string(),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (History::default(), earlier(path)),
            Err(e) => e.to_string(),
        };
        let kept = bad_copy(path);
        if let Err(e) = std::fs::rename(path, &kept) {
            eprintln!("switchyard: could not keep {} as {}: {e}", path.display(), kept.display());
        }
        (History::default(), Some(BadState { kept, why }))
    }

    pub fn task(&mut self, id: &str) -> &mut TaskHist {
        self.tasks.entry(id.to_string()).or_default()
    }

    pub fn record_start(&mut self, id: &str, at: f64) {
        let t = self.task(id);
        t.runs.push(at);
        if t.runs.len() > KEEP_RUNS {
            let drop = t.runs.len() - KEEP_RUNS;
            t.runs.drain(..drop);
        }
    }

    pub fn record_duration(&mut self, id: &str, secs: f64) {
        let t = self.task(id);
        t.durations.push(secs);
        if t.durations.len() > KEEP_DURATIONS {
            let drop = t.durations.len() - KEEP_DURATIONS;
            t.durations.drain(..drop);
        }
    }

    pub fn record_cpu(&mut self, id: &str, cores: f32) {
        let t = self.task(id);
        t.cpus.push(cores);
        if t.cpus.len() > KEEP_DURATIONS {
            let drop = t.cpus.len() - KEEP_DURATIONS;
            t.cpus.drain(..drop);
        }
    }

    pub fn record_mem(&mut self, id: &str, peak: u64) {
        let t = self.task(id);
        t.mems.push(peak);
        if t.mems.len() > KEEP_DURATIONS {
            let drop = t.mems.len() - KEEP_DURATIONS;
            t.mems.drain(..drop);
        }
        if let Some(k) = t.mem_kill.as_mut() {
            k.good += 1;
            if k.good as usize >= KEEP_DURATIONS {
                t.mem_kill = None;
            }
        }
    }

    /// A run was killed for passing its memory cap.
    pub fn record_kill(&mut self, id: &str, cap: u64) {
        self.task(id).mem_kill = Some(MemKill { cap, good: 0 });
    }

    /// What an exec kept under `id` (see `exec_stats`) asks for when it gives
    /// no `--mem`: see `learn_mem`. With nothing of its own to go on, the same
    /// program in the same repo run with other arguments (a batch's seeds,
    /// another test filter) is taken for it.
    pub fn mem_ask(&self, id: &str, default: u64) -> (u64, MemFrom) {
        if let Some(t) = self.tasks.get(id).filter(|t| !t.mems.is_empty() || t.mem_kill.is_some()) {
            return learn_mem(&t.mems, t.mem_kill.as_ref().map(|k| k.cap), default);
        }
        let Some((family, _)) = id.split_once('~') else { return (default, MemFrom::Default) };
        let prefix = format!("{family}~");
        let mut peaks = Vec::new();
        let mut kill: Option<u64> = None;
        for (_, t) in self.tasks.range(prefix.clone()..).take_while(|(k, _)| k.starts_with(&prefix)) {
            kill = kill.max(t.mem_kill.as_ref().map(|k| k.cap));
            peaks.extend_from_slice(&t.mems);
        }
        match learn_mem(&peaks, kill, default) {
            (b, MemFrom::Learned { runs, most, .. }) => (b, MemFrom::Learned { runs, most, like: true }),
            other => other,
        }
    }

    /// The most memory the task's recent good builds used, if any were seen.
    pub fn largest(&self, id: &str) -> Option<u64> {
        self.tasks.get(id)?.mems.iter().copied().max()
    }

    /// The most cores the task's recent good builds used, if any were seen.
    pub fn busiest(&self, id: &str) -> Option<f32> {
        self.tasks.get(id)?.cpus.iter().copied().reduce(f32::max)
    }

    /// The cores the task's recent good builds usually used at their busiest
    /// (the median), if any were seen. What sharing counts a build at: one
    /// compile that once filled every core no longer makes it a whole-machine
    /// job forever, and a build that does fill the cores again only runs
    /// slower beside the others, at idle CPU weight. Memory is what kills, and
    /// it is still counted at its most.
    pub fn typical_cores(&self, id: &str) -> Option<f32> {
        let src = &self.tasks.get(id)?.cpus;
        let n = src.len();
        if n == 0 {
            return None;
        }
        if n <= 16 {
            let mut buf = [0.0f32; 16];
            buf[..n].copy_from_slice(src);
            buf[..n].sort_by(f32::total_cmp);
            return Some(if n % 2 == 1 { buf[n / 2] } else { (buf[n / 2 - 1] + buf[n / 2]) / 2.0 });
        }
        let mut c = src.clone();
        c.sort_by(f32::total_cmp);
        Some(if n % 2 == 1 { c[n / 2] } else { (c[n / 2 - 1] + c[n / 2]) / 2.0 })
    }

    /// Drops exec entries unused for a month, and all but the best
    /// `KEEP_EXECS`: those killed for memory and those that came back after
    /// half a day first, then those run more than once, each by last use.
    /// Agents run hundreds of scripts a day, once or a few times in an hour,
    /// and ranking by age or by count alone let those push a repo's test suite
    /// out within a day, so it lost its learned memory cap and asked for
    /// `[mainline] mem` again (in 2026-12 most of the time test runs spent
    /// waiting for the line). True when any went.
    pub fn expire_execs(&mut self, now: f64) -> bool {
        let before = self.tasks.len();
        let rank = |t: &TaskHist| match (t.runs.first(), t.runs.last()) {
            _ if t.mem_kill.is_some() => 2,
            (Some(a), Some(b)) if b - a >= 43_200.0 => 2,
            _ => u8::from(t.runs.len() > 1),
        };
        let mut execs: Vec<(u8, f64, String)> = self
            .tasks
            .iter()
            .filter(|(id, _)| id.starts_with("exec."))
            .map(|(id, t)| (rank(t), t.runs.last().copied().or(t.last.as_ref().map(|l| l.at)).unwrap_or(0.0), id.clone()))
            .collect();
        execs.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)));
        for (i, (_, used, id)) in execs.iter().enumerate() {
            if i >= KEEP_EXECS || now - used > KEEP_EXEC_SECS {
                self.tasks.remove(id);
            }
        }
        before != self.tasks.len()
    }

    /// Adds a value to a parameter's history, newest first, keeping starred
    /// values no matter how old they are.
    pub fn record_param(&mut self, id: &str, param: &str, value: &str, at: f64, keep: usize) {
        let list = self.task(id).params.entry(param.to_string()).or_default();
        let starred = list.iter().any(|u| u.value == value && u.starred);
        list.retain(|u| u.value != value);
        list.insert(0, ParamUse { value: value.to_string(), at, starred });
        let mut unstarred_seen = 0;
        list.retain(|u| {
            if u.starred {
                true
            } else {
                unstarred_seen += 1;
                unstarred_seen <= keep.max(1)
            }
        });
    }

    pub fn star(&mut self, id: &str, param: &str, value: &str, starred: bool, at: f64) {
        let list = self.task(id).params.entry(param.to_string()).or_default();
        match list.iter_mut().find(|u| u.value == value) {
            Some(u) => u.starred = starred,
            None => list.insert(0, ParamUse { value: value.to_string(), at, starred }),
        }
    }

    pub fn frecency(&self, id: &str, now: f64) -> f64 {
        let Some(t) = self.tasks.get(id) else { return 0.0 };
        let inv = -1.0 / (86400.0 * HALF_LIFE_DAYS);
        t.runs.iter().map(|r| ((now - r).max(0.0) * inv).exp2()).sum()
    }

    pub fn last_used(&self, id: &str) -> Option<f64> {
        self.tasks.get(id).and_then(|t| t.runs.last().copied())
    }

    pub fn typical(&self, id: &str) -> Option<f64> {
        self.tasks.get(id).and_then(|t| median_f64(&t.durations))
    }

    /// Median duration of `id`, or for an unseen `yard exec` variant, the
    /// slowest sibling's median in the same command family (`<family>~*`).
    /// Taking the slowest sibling keeps consistently fast families (like
    /// `cargo test`) in the quick lane without letting mixed batch families
    /// sneak ahead.
    pub fn typical_like(&self, id: &str) -> Option<f64> {
        if let Some(t) = self.typical(id) {
            return Some(t);
        }
        let (family, _) = id.split_once('~')?;
        let prefix = format!("{family}~");
        self.tasks
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .filter_map(|(_, t)| median_f64(&t.durations))
            .reduce(f64::max)
    }
}

fn median_f64(src: &[f64]) -> Option<f64> {
    let n = src.len();
    if n == 0 {
        return None;
    }
    let mid = n / 2;
    if n <= 16 {
        let mut buf = [0.0f64; 16];
        buf[..n].copy_from_slice(src);
        return Some(*buf[..n].select_nth_unstable_by(mid, f64::total_cmp).1);
    }
    let mut d = src.to_vec();
    Some(*d.select_nth_unstable_by(mid, f64::total_cmp).1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_file_that_does_not_parse_is_kept() {
        let d = std::env::temp_dir().join(format!("yard-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("state.json");
        assert_eq!(History::load(&f).1, None);
        for (n, text) in [("state.json.bad", "{\"tasks\":{\"a\""), ("state.json.bad.2", "")] {
            std::fs::write(&f, text).unwrap();
            let (h, bad) = History::load(&f);
            assert!(h.tasks.is_empty());
            assert_eq!(bad.unwrap().kept, d.join(n));
            assert_eq!(std::fs::read_to_string(d.join(n)).unwrap(), text);
        }
        let mut h = History::default();
        h.record_start("a", 1.0);
        let mut s = Saver::new(f.clone());
        s.save(&h);
        s.finish();
        let before = std::fs::metadata(&f).unwrap().modified().unwrap();
        assert_eq!(History::load(&f).0.last_used("a"), Some(1.0));
        assert!(!d.join("state.json.tmp").exists());
        // The same again is not written again.
        let mut s = Saver::new(f.clone());
        s.save(&h);
        s.save(&h);
        s.finish();
        assert!(std::fs::read_to_string(&f).unwrap().contains("\"a\""));
        assert!(std::fs::metadata(&f).unwrap().modified().unwrap() >= before);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn params_keep_stars() {
        let mut h = History::default();
        for i in 0..5 {
            h.record_param("t", "seed", &i.to_string(), i as f64, 3);
        }
        h.star("t", "seed", "3", true, 9.0);
        h.record_param("t", "seed", "9", 10.0, 2);
        let vals: Vec<_> = h.tasks["t"].params["seed"].iter().map(|u| u.value.clone()).collect();
        assert_eq!(vals, vec!["9", "4", "3"]);
        h.record_param("t", "seed", "3", 11.0, 2);
        assert!(h.tasks["t"].params["seed"][0].starred);
    }

    #[test]
    fn busiest_is_the_most_of_recent_builds() {
        let mut h = History::default();
        assert_eq!(h.busiest("t"), None);
        h.record_cpu("t", 1.0);
        h.record_cpu("t", 6.5);
        h.record_cpu("t", 2.0);
        assert_eq!(h.busiest("t"), Some(6.5));
        for _ in 0..KEEP_DURATIONS {
            h.record_cpu("t", 1.0);
        }
        assert_eq!(h.busiest("t"), Some(1.0));
    }

    #[test]
    fn typical_cores_is_the_median_of_recent_builds() {
        // picture-disc's export: usually 2 cores, once 15. Counted at its
        // busiest it held the main line alone for hours (2026-12).
        let mut h = History::default();
        assert_eq!(h.typical_cores("t"), None);
        h.record_cpu("t", 2.0);
        h.record_cpu("t", 15.0);
        h.record_cpu("t", 1.5);
        assert_eq!(h.typical_cores("t"), Some(2.0));
        h.record_cpu("t", 3.0);
        assert_eq!(h.typical_cores("t"), Some(2.5));
    }

    #[test]
    fn largest_is_the_most_of_recent_builds() {
        let mut h = History::default();
        assert_eq!(h.largest("t"), None);
        h.record_mem("t", 5);
        h.record_mem("t", 9);
        assert_eq!(h.largest("t"), Some(9));
        for _ in 0..KEEP_DURATIONS {
            h.record_mem("t", 4);
        }
        assert_eq!(h.largest("t"), Some(4));
    }

    #[test]
    fn an_exec_asks_for_half_again_its_peak_and_a_gigabyte() {
        const G: u64 = GB;
        let d = 16 * G;
        assert_eq!(learn_mem(&[], None, d), (d, MemFrom::Default), "never seen");
        // Small jobs get the floor; the rest half again plus 1 GB, whole GB up.
        assert_eq!(learn_mem(&[G / 4], None, d).0, 2 * G);
        assert_eq!(learn_mem(&[G, G / 2], None, d), (3 * G, MemFrom::Learned { runs: 2, most: G, like: false }));
        assert_eq!(learn_mem(&[3 * G + G / 2], None, d).0, 7 * G);
        // A job that peaked near the old 16 GB is not held to it.
        assert_eq!(learn_mem(&[15 * G], None, d).0, 24 * G);
    }

    #[test]
    fn a_memory_kill_doubles_the_cap_until_it_is_forgotten() {
        const G: u64 = GB;
        let d = 16 * G;
        let mut h = History::default();
        let id = "exec.r.godot~0123";
        h.record_mem(id, G);
        assert_eq!(h.mem_ask(id, d).0, 3 * G);
        // Killed at the learned 3 GB: the next asks twice that.
        h.record_kill(id, 3 * G);
        assert_eq!(h.mem_ask(id, d), (6 * G, MemFrom::Raised { cap: 3 * G }));
        // Killed again at 6: 12. It never keeps killing at one cap.
        h.record_kill(id, 6 * G);
        assert_eq!(h.mem_ask(id, d).0, 12 * G);
        // A good run that used 9 GB asks more than the raise.
        h.record_mem(id, 9 * G);
        assert_eq!(h.mem_ask(id, d).0, 15 * G);
        // Ten good runs on, the kill is forgotten; the peaks age out after.
        for _ in 0..KEEP_DURATIONS {
            h.record_mem(id, G);
        }
        assert_eq!(h.tasks[id].mem_kill, None);
        assert_eq!(h.mem_ask(id, d).0, 3 * G);
        // Killed at an explicit 1 GB with nothing learned: 2 GB.
        h.record_kill("exec.r.new~9", G);
        assert_eq!(h.mem_ask("exec.r.new~9", d), (2 * G, MemFrom::Raised { cap: G }));
    }

    #[test]
    fn an_unseen_command_learns_from_its_siblings_in_the_repo() {
        const G: u64 = GB;
        let d = 16 * G;
        let mut h = History::default();
        h.record_mem("exec.r.godot-selfplay~aa", G);
        h.record_mem("exec.r.godot-selfplay~bb", 2 * G);
        h.record_mem("exec.r.godot-selfplayer~cc", 9 * G);
        h.record_mem("exec.other.godot-selfplay~dd", 9 * G);
        assert_eq!(h.mem_ask("exec.r.godot-selfplay~ee", d), (4 * G, MemFrom::Learned { runs: 2, most: 2 * G, like: true }));
        // Its own runs come first.
        h.record_mem("exec.r.godot-selfplay~ee", G / 2);
        assert_eq!(h.mem_ask("exec.r.godot-selfplay~ee", d).0, 2 * G);
        // A manifest task has no siblings.
        assert_eq!(h.mem_ask("storefront", d), (d, MemFrom::Default));
        let one = MemFrom::Learned { runs: 1, most: G, like: true };
        assert_eq!(one.note().unwrap(), "learned: most 1.0 GB in 1 run of it with other arguments");
    }

    /// A batch of many variants once ended the daemon here (2026-12-30).
    #[test]
    fn a_command_with_many_siblings_still_learns_from_them() {
        const G: u64 = GB;
        let mut h = History::default();
        for i in 0..200 {
            h.record_mem(&format!("exec.r.drive~{i:03}"), if i == 150 { 4 * G } else { G });
            let runs = i as usize + 1;
            let most = if i >= 150 { 4 * G } else { G };
            assert_eq!(h.mem_ask("exec.r.drive~new", 16 * G).1, MemFrom::Learned { runs, most, like: true });
        }
    }

    #[test]
    fn exec_entries_expire_and_tasks_do_not() {
        let mut h = History::default();
        let now = 100.0 * 86400.0;
        h.record_start("storefront", 0.0);
        h.record_start("exec.old.make", now - 31.0 * 86400.0);
        for i in 0..(KEEP_EXECS + 5) {
            h.record_start(&format!("exec.r.c{i}"), now - 1000.0 + i as f64);
        }
        assert!(h.expire_execs(now));
        assert!(h.tasks.contains_key("storefront") && !h.tasks.contains_key("exec.old.make"));
        assert!(!h.tasks.contains_key("exec.r.c4") && h.tasks.contains_key("exec.r.c5"));
        assert_eq!(h.tasks.len(), KEEP_EXECS + 1);
        assert!(!h.expire_execs(now));
    }

    #[test]
    fn a_command_run_again_outlasts_newer_one_offs() {
        let mut h = History::default();
        let now = 100.0 * 86400.0;
        h.record_start("exec.r.make-test", now - 5.0 * 86400.0);
        h.record_start("exec.r.make-test", now - 4.0 * 86400.0);
        for i in 0..(KEEP_EXECS + 5) {
            // A script an agent runs twice while it writes it is one too.
            h.record_start(&format!("exec.r.once{i}"), now - 2000.0 + i as f64);
            h.record_start(&format!("exec.r.once{i}"), now - 1000.0 + i as f64);
        }
        assert!(h.expire_execs(now));
        assert!(h.tasks.contains_key("exec.r.make-test"));
        assert_eq!(h.tasks.len(), KEEP_EXECS);
    }

    #[test]
    fn frecency_decays() {
        let mut h = History::default();
        let now = 100.0 * 86400.0;
        h.record_start("a", now);
        h.record_start("b", now - 7.0 * 86400.0);
        assert!((h.frecency("a", now) - 1.0).abs() < 1e-9);
        assert!((h.frecency("b", now) - 0.5).abs() < 1e-9);
        assert_eq!(h.frecency("none", now), 0.0);
    }

    #[test]
    fn typical_is_median() {
        let mut h = History::default();
        for d in [10.0, 50.0, 20.0] {
            h.record_duration("a", d);
        }
        assert_eq!(h.typical("a"), Some(20.0));
    }

    #[test]
    fn an_unseen_command_learns_its_typical_duration_from_siblings() {
        let mut h = History::default();
        for d in [1.0, 2.0] {
            h.record_duration("exec.r.cargo-test~aa", d);
        }
        for d in [10.0, 20.0] {
            h.record_duration("exec.r.cargo-test~bb", d);
        }
        // Prefix and repo isolation.
        h.record_duration("exec.r.cargo-tester~cc", 900.0);
        h.record_duration("exec.other.cargo-test~dd", 900.0);
        assert_eq!(h.typical_like("exec.r.cargo-test~ee"), Some(20.0));

        // Mixed family uses the slowest sibling's median.
        h.record_duration("exec.r.pd-batch~aa", 5.0);
        h.record_duration("exec.r.pd-batch~bb", 1200.0);
        assert_eq!(h.typical_like("exec.r.pd-batch~cc"), Some(1200.0));

        // Own runs override siblings in both directions.
        h.record_duration("exec.r.pd-batch~cc", 3.0);
        assert_eq!(h.typical_like("exec.r.pd-batch~cc"), Some(3.0));
        h.record_duration("exec.r.cargo-test~ee", 450.0);
        assert_eq!(h.typical_like("exec.r.cargo-test~ee"), Some(450.0));

        // Non-exec task without '~' has no siblings.
        assert_eq!(h.typical_like("storefront"), None);
    }
}
