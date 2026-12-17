//! The run history on disk: one JSON line per finished run, plus a copy of
//! each run's log so any entry can still open its own output.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use yard_core::history::RunRecord;
use yard_core::paths;

/// How long a record is kept, and the most the file may hold (tens of
/// thousands of runs): past it the oldest go early.
const KEEP_SECS: f64 = 400.0 * 86400.0;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
/// How many records a feed gets unless it asks for more.
pub const FEED: usize = 800;
const LOGS_PER_TASK: usize = 20;
const LOG_COPY_BYTES: u64 = 2 * 1024 * 1024;
/// How long what execs wrote is kept, and how much of it at most: History's
/// folders of log copies (one per task id) and the live logs (one per run).
const EXEC_FOLDERS: (Duration, usize) = (Duration::from_secs(30 * 86400), 300);
const EXEC_LOGS: (Duration, usize) = (Duration::from_secs(14 * 86400), 200);
/// Nothing this young goes, whatever the count: a caller may still read it.
const YOUNG: Duration = Duration::from_secs(3600);

pub fn dir() -> PathBuf {
    paths::state_dir().join("history")
}

pub fn file() -> PathBuf {
    dir().join("runs.jsonl")
}

pub fn append(rec: &RunRecord) {
    let _ = std::fs::create_dir_all(dir());
    let path = file();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        if let Ok(line) = serde_json::to_string(rec) {
            let _ = writeln!(f, "{line}");
        }
    }
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_BYTES {
        trim(&path, 0.0, MAX_BYTES / 4 * 3);
    }
}

/// Drops records that ended before `since`, then the oldest until the rest
/// fits in `bytes`.
fn trim(path: &Path, since: f64, bytes: u64) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let lines: Vec<&str> = text.lines().collect();
    // In the order they ended, so the first recent one decides.
    let ended = |l: &str| serde_json::from_str::<RunRecord>(l).map(|r| r.ended).ok();
    let mut from = if since > 0.0 { lines.iter().position(|l| ended(l).is_some_and(|e| e >= since)).unwrap_or(0) } else { 0 };
    let mut size: u64 = lines[from..].iter().map(|l| l.len() as u64 + 1).sum();
    while size > bytes && from < lines.len() {
        size -= lines[from].len() as u64 + 1;
        from += 1;
    }
    if from == 0 {
        return;
    }
    let keep: String = lines[from..].iter().flat_map(|l| [l, "\n"]).collect();
    let _ = crate::history::write_whole(path, &keep);
}

/// Keeps a file of records, such as a peer's copy, as small as History.
pub fn keep_small(path: &Path) {
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) > MAX_BYTES {
        trim(path, 0.0, MAX_BYTES / 4 * 3);
    }
}

/// Drops records past their time.
pub fn expire_records(now: f64) {
    trim(&file(), now - KEEP_SECS, MAX_BYTES);
}

/// The newest `limit` records, oldest first, optionally for one task.
pub fn read(task: Option<&str>, limit: usize) -> Vec<RunRecord> {
    read_since(task, limit, f64::MAX)
}

/// The newest `limit` records and every one that ended at `since` or later,
/// however many, oldest first, optionally for one task.
pub fn read_since(task: Option<&str>, limit: usize, since: f64) -> Vec<RunRecord> {
    let Ok(text) = std::fs::read_to_string(file()) else { return vec![] };
    let mut out = newest(text.lines().rev(), task, limit, since);
    out.reverse();
    out
}

fn newest<'a>(lines: impl Iterator<Item = &'a str>, task: Option<&str>, limit: usize, since: f64) -> Vec<RunRecord> {
    let mut out: Vec<RunRecord> = vec![];
    for r in lines.filter_map(|l| serde_json::from_str::<RunRecord>(l).ok()).filter(|r| task.is_none_or(|t| r.task == t)) {
        if out.len() >= limit && r.ended < since {
            break;
        }
        out.push(r);
    }
    out
}

/// How many records one `runs` request gets at most.
pub const RUNS_MAX: usize = 2000;

/// Records that ended at `after` or later, in the order they ended, at most
/// `limit`: the first ones after a peer's mirror leaves off.
pub fn read_after(after: f64, limit: usize) -> Vec<RunRecord> {
    let Ok(text) = std::fs::read_to_string(file()) else { return vec![] };
    text.lines().filter_map(|l| serde_json::from_str::<RunRecord>(l).ok()).filter(|r| r.ended >= after).take(limit).collect()
}

/// The record of one run, wherever it is in the file.
pub fn find(run: u64) -> Option<RunRecord> {
    let text = std::fs::read_to_string(file()).ok()?;
    let key = format!("\"run\":{run},");
    text.lines().rev().filter(|l| l.contains(&key)).find_map(|l| serde_json::from_str::<RunRecord>(l).ok().filter(|r| r.run == run))
}

/// Copies the end of a task's log next to the history and returns its path.
/// Keeps the newest few per task.
pub fn archive_log(log: &Path, task: &str, run: u64) -> Option<String> {
    let src = std::fs::File::open(log).ok()?;
    let dir = dir().join("logs").join(yard_core::manifest::unit_safe(task));
    std::fs::create_dir_all(&dir).ok()?;
    let dst = dir.join(format!("{run}.log"));
    let len = src.metadata().ok()?.len();
    let mut src = src;
    if len > LOG_COPY_BYTES {
        use std::io::{Seek, SeekFrom};
        src.seek(SeekFrom::Start(len - LOG_COPY_BYTES)).ok()?;
    }
    let mut out = std::fs::File::create(&dst).ok()?;
    std::io::copy(&mut src, &mut out).ok()?;
    drop(out);
    prune_logs(&dir, &dst, LOGS_PER_TASK);
    Some(dst.to_string_lossy().to_string())
}

/// Keeps the newest `keep` logs in `dir`, `latest` always among them. Newest
/// by when each was written, then by run id: an id from another scheme (or a
/// clock that went back) never makes a new log look old.
fn prune_logs(dir: &Path, latest: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<(SystemTime, u64, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p != latest)
        .map(|p| {
            let at = std::fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            let id = p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse().ok()).unwrap_or(0);
            (at, id, p)
        })
        .collect();
    logs.sort();
    let extra = (logs.len() + 1).saturating_sub(keep.max(1));
    for (_, _, p) in logs.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}

/// Removes the logs of execs long done. `keep` are live logs of tasks on the
/// board.
pub fn copies_of(task: &str) -> PathBuf {
    dir().join("logs").join(yard_core::manifest::unit_safe(task))
}

pub fn expire(log_dir: &Path, keep: &HashSet<PathBuf>, now: SystemTime) {
    expire_in(&dir().join("logs"), log_dir, keep, now);
}

fn expire_in(copies: &Path, log_dir: &Path, keep: &HashSet<PathBuf>, now: SystemTime) {
    let written = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
    let list = |d: &Path| -> Vec<PathBuf> { std::fs::read_dir(d).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default() };
    let exec = |p: &Path| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("exec_"));
    let due = |mut found: Vec<(SystemTime, PathBuf)>, (age, count): (Duration, usize)| -> Vec<PathBuf> {
        found.sort_by(|a, b| b.cmp(a));
        found
            .into_iter()
            .enumerate()
            .filter(|(i, (at, _))| {
                let old = now.duration_since(*at).unwrap_or_default();
                old > age || (*i >= count && old > YOUNG)
            })
            .map(|(_, (_, p))| p)
            .collect()
    };
    // A folder is as new as its newest log.
    let folders = list(copies)
        .into_iter()
        .filter(|p| p.is_dir() && exec(p) && !keep.contains(p))
        .map(|p| (list(&p).iter().map(|f| written(f)).max().unwrap_or(SystemTime::UNIX_EPOCH), p))
        .collect();
    for d in due(folders, EXEC_FOLDERS) {
        let _ = std::fs::remove_dir_all(d);
    }
    // One log per run in exec/; before that, one per id beside the tasks' own.
    let is_log = |p: &Path| p.is_file() && p.file_name().is_some_and(|n| n.to_string_lossy().contains(".log"));
    let own = list(&yard_core::manifest::exec_log_dir(log_dir)).into_iter().filter(|p| is_log(p));
    let older = list(log_dir).into_iter().filter(|p| is_log(p) && exec(p));
    let logs = own.chain(older).filter(|p| !keep.contains(p)).map(|p| (written(&p), p)).collect();
    for f in due(logs, EXEC_LOGS) {
        let _ = std::fs::remove_file(f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(run: u64, ended: f64) -> String {
        format!(
            r#"{{"run":{run},"task":"t","label":"t","requested":{ended},"started":{ended},"ended":{ended},"outcome":"ok","build_secs":60}}"#
        )
    }

    #[test]
    fn a_week_is_as_long_as_it_is() {
        let now = 1_800_000_000.0;
        // 1,500 runs in six days, then older ones.
        let mut all: Vec<String> = (0..1500).map(|i| line(i, now - i as f64 * 345.0)).collect();
        all.extend((1500..1700).map(|i| line(i, now - 8.0 * 86400.0 - i as f64)));
        let got = newest(all.iter().map(String::as_str), None, 800, now - 7.0 * 86400.0);
        assert_eq!(got.len(), 1500);
        assert_eq!(newest(all.iter().map(String::as_str), None, 1600, now - 7.0 * 86400.0).len(), 1600);
        assert_eq!(newest(all.iter().map(String::as_str), None, 5, f64::MAX).len(), 5);
        let w = yard_core::history::week_stats(&got, now);
        assert_eq!((w.runs, w.building_secs), (1500, 90_000.0));
    }

    #[test]
    fn records_go_by_age_and_then_by_size() {
        let f = std::env::temp_dir().join(format!("yard-trim-{}.jsonl", std::process::id()));
        let text: String = (0..100).map(|i| line(1000 + i, 1000.0 + i as f64) + "\n").collect();
        std::fs::write(&f, &text).unwrap();
        trim(&f, 0.0, u64::MAX);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), text);
        trim(&f, 1090.0, u64::MAX);
        let left = std::fs::read_to_string(&f).unwrap();
        assert_eq!(left.lines().count(), 10);
        trim(&f, 0.0, left.len() as u64 / 2);
        let left = std::fs::read_to_string(&f).unwrap();
        assert_eq!(left.lines().count(), 5);
        assert!(left.lines().last().unwrap().contains("\"run\":1099,"), "{left}");
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn exec_logs_expire_by_age_and_count() {
        let d = std::env::temp_dir().join(format!("yard-expire-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (copies, logs) = (d.join("copies"), d.join("logs"));
        let now = SystemTime::now();
        let write = |p: PathBuf, days: f64| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let f = std::fs::File::create(&p).unwrap();
            f.set_modified(now - Duration::from_secs_f64(days * 86400.0)).unwrap();
            p
        };
        let gone = [
            write(copies.join("exec_a_make/1.log"), 40.0),
            write(logs.join("exec/exec_a_make.1.log"), 15.0),
            write(logs.join("exec_a_make.log"), 15.0),
            write(logs.join("exec_a_make.log.1"), 20.0),
        ];
        let live = write(logs.join("exec/exec_long_build.2.log"), 20.0);
        let kept = [
            write(copies.join("exec_b_make/1.log"), 40.0),
            write(copies.join("exec_b_make/2.log"), 1.0),
            write(copies.join("storefront/1.log"), 400.0),
            write(logs.join("storefront.log"), 400.0),
            write(logs.join("exec_b_make.log"), 1.0),
            live.clone(),
        ];
        let own = write(copies.join("exec_mine/1.log"), 400.0);
        expire_in(&copies, &logs, &HashSet::from([live, copies.join("exec_mine")]), now);
        assert!(own.exists(), "a task's own copies, whatever it is called");
        assert!(gone.iter().all(|p| !p.exists()), "{gone:?}");
        assert!(kept.iter().all(|p| p.exists()), "{kept:?}");
        // Past the count the oldest go, except within the hour.
        let many: Vec<PathBuf> =
            (0..EXEC_LOGS.1 + 10).map(|i| write(logs.join(format!("exec/exec_m.{i}.log")), 0.1 + i as f64 * 0.01)).collect();
        let young: Vec<PathBuf> = (0..20).map(|i| write(logs.join(format!("exec/exec_y.{i}.log")), 0.01)).collect();
        expire_in(&copies, &logs, &HashSet::new(), now);
        assert!(young.iter().all(|p| p.exists()));
        assert!(many[0].exists() && !many.last().unwrap().exists());
        assert!(std::fs::read_dir(logs.join("exec")).unwrap().count() <= EXEC_LOGS.1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pruning_keeps_the_newest_written_whatever_their_ids() {
        let d = std::env::temp_dir().join(format!("yard-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let t0 = SystemTime::now() - std::time::Duration::from_secs(1000);
        let write = |id: u64, secs: u64| {
            let p = d.join(format!("{id}.log"));
            let f = std::fs::File::create(&p).unwrap();
            f.set_modified(t0 + std::time::Duration::from_secs(secs)).unwrap();
            p
        };
        // Old runs with large ids, then a run whose id wrapped round to small.
        for i in 0..5u64 {
            write(99_999_000 + i, i);
        }
        let new = write(7, 100);
        prune_logs(&d, &new, 3);
        let mut left: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        assert_eq!(left, ["7.log", "99999003.log", "99999004.log"]);
        // The same moment: ids decide, and the one just written stays.
        let same: Vec<PathBuf> = (1..5).map(|i| write(i, 500)).collect();
        prune_logs(&d, &same[0], 2);
        let mut left: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        assert_eq!(left, ["1.log", "4.log"]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
