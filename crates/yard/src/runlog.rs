//! The run history on disk: one JSON line per finished run, plus a copy of
//! each run's log so any entry can still open its own output.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use yard_core::history::{RunRecord, WeekStats};
use yard_core::model::Outcome;
use yard_core::paths;

/// How long a record is kept, and the most the file may hold (tens of
/// thousands of runs). Past it the oldest execs go first: a day of agents'
/// builds is a megabyte, and would push a nightly job's year out in weeks.
const KEEP_SECS: f64 = 400.0 * 86400.0;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
/// How big `hooks.log` may grow before trimming, and how much tail stays.
pub const HOOKS_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const HOOKS_KEEP_BYTES: u64 = 1024 * 1024;
/// Reverse scan block size (64 KB).
const REV_CHUNK: u64 = 64 * 1024;
/// How many bytes of file head fingerprint a file against trims/replacements.
const HEAD_BYTES: usize = 256;
/// How many records a feed gets unless it asks for more.
pub const FEED: usize = 800;
pub const LOGS_PER_TASK: usize = 20;
const LOG_COPY_BYTES: u64 = 2 * 1024 * 1024;
/// How long what execs wrote is kept, and how much of it at most: History's
/// folders of log copies (one per task id) and the live logs (one per run).
const EXEC_FOLDERS: (Duration, usize) = (Duration::from_secs(30 * 86400), 300);
const EXEC_LOGS: (Duration, usize) = (Duration::from_secs(14 * 86400), 200);
/// The most the live exec logs may hold together: one build that prints
/// without end would otherwise fill the disk for two weeks.
const EXEC_LOG_BYTES: u64 = 2 << 30;
/// Nothing this young goes, whatever the count: a caller may still read it.
const YOUNG: Duration = Duration::from_secs(3600);

static REWRITE_GEN: AtomicU64 = AtomicU64::new(0);

/// Monotonic counter bumped whenever `runs.jsonl` is rewritten (`trim` / `set_shot`).
pub fn rewrite_gen() -> u64 {
    REWRITE_GEN.load(Ordering::Acquire)
}

/// Serializes all writers to `runs.jsonl` (`append`, `trim`, `set_shot`, `expire_records`).
fn write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Sparse index entry: `max(ended)` across all records ending strictly before `offset`.
#[derive(Debug, Clone, Copy)]
struct PrefixMax {
    offset: u64,
    max_ended: f64,
}

struct Cache {
    warm: bool,
    invalidate_gen: u64,
    path: PathBuf,
    len: u64,
    head: Vec<u8>,
    week_start: f64,
    records: Vec<RunRecord>,
    /// Cached 7-day summary with `(expires_at, stats)` where `expires_at` is
    /// when the oldest in-week record falls outside `WEEK_SECS`.
    week: Option<(f64, WeekStats)>,
    /// Monotonically non-decreasing sparse prefix-max index for exact `read_after` seeks.
    idx_path: PathBuf,
    idx_len: u64,
    idx_head: Vec<u8>,
    idx_running_max: f64,
    prefix_max: Vec<PrefixMax>,
}

impl Default for Cache {
    fn default() -> Self {
        Cache {
            warm: false,
            invalidate_gen: 0,
            path: PathBuf::new(),
            len: 0,
            head: Vec::new(),
            week_start: 0.0,
            records: Vec::new(),
            week: None,
            idx_path: PathBuf::new(),
            idx_len: 0,
            idx_head: Vec::new(),
            idx_running_max: f64::NEG_INFINITY,
            prefix_max: Vec::new(),
        }
    }
}

const INDEX_STRIDE: u64 = 64 * 1024;

/// Fast raw-byte extractor for `"ended":<f64>` in compact JSONL lines.
fn extract_ended(line: &[u8]) -> Option<f64> {
    const NEEDLE: &[u8] = b"\"ended\":";
    let pos = line.windows(NEEDLE.len()).position(|w| w == NEEDLE)?;
    let rest = &line[pos + NEEDLE.len()..];
    let start = rest.iter().position(|b| !b.is_ascii_whitespace())?;
    let tail = &rest[start..];
    let end = tail.iter().position(|b| !(b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+' | b'e' | b'E'))).unwrap_or(tail.len());
    let num = std::str::from_utf8(&tail[..end]).ok()?;
    num.parse::<f64>().ok()
}

fn build_prefix_index(path: &Path) -> (u64, Vec<u8>, Vec<PrefixMax>, f64) {
    let Ok(mut f) = std::fs::File::open(path) else {
        return (0, vec![], vec![], f64::NEG_INFINITY);
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut head = vec![0u8; len.min(HEAD_BYTES as u64) as usize];
    if !head.is_empty() && f.read_exact(&mut head).is_err() {
        return (len, vec![], vec![], f64::NEG_INFINITY);
    }
    if f.seek(SeekFrom::Start(0)).is_err() {
        return (len, head, vec![], f64::NEG_INFINITY);
    }
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut buf = Vec::with_capacity(1024);
    let mut idx = Vec::with_capacity((len / INDEX_STRIDE) as usize + 1);
    let mut offset = 0u64;
    let mut next_mark = INDEX_STRIDE;
    let mut max_ended = f64::NEG_INFINITY;
    idx.push(PrefixMax { offset: 0, max_ended: f64::NEG_INFINITY });
    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else { break };
        if n == 0 {
            break;
        }
        let ended = extract_ended(&buf).or_else(|| serde_json::from_slice::<RunRecord>(&buf).ok().map(|r| r.ended));
        if let Some(e) = ended {
            if e > max_ended {
                max_ended = e;
            }
        }
        offset += n as u64;
        if offset >= next_mark {
            idx.push(PrefixMax { offset, max_ended });
            next_mark = offset + INDEX_STRIDE;
        }
    }
    (offset, head, idx, max_ended)
}

impl Cache {
    fn invalidate(&mut self) {
        let next_gen = self.invalidate_gen.wrapping_add(1);
        *self = Cache { invalidate_gen: next_gen, ..Cache::default() };
    }

    fn idx_matches(&self, path: &Path, len: u64, head: &[u8]) -> bool {
        !self.prefix_max.is_empty() && self.idx_path == path && self.idx_len == len && self.idx_head == head
    }

    fn on_append_idx(&mut self, path: &Path, ended: f64, pre_len: u64, post_len: u64, line: &[u8]) {
        if self.prefix_max.is_empty() || self.idx_path != path || self.idx_len != pre_len {
            return;
        }
        self.idx_len = post_len;
        if self.idx_head.len() < HEAD_BYTES {
            let need = HEAD_BYTES - self.idx_head.len();
            self.idx_head.extend_from_slice(&line[..line.len().min(need)]);
        }
        if ended > self.idx_running_max {
            self.idx_running_max = ended;
        }
        let last = self.prefix_max.last().copied().unwrap_or(PrefixMax { offset: 0, max_ended: f64::NEG_INFINITY });
        if post_len - last.offset >= INDEX_STRIDE {
            self.prefix_max.push(PrefixMax { offset: post_len, max_ended: self.idx_running_max });
        }
    }

    fn matches(&self, path: &Path, len: u64, head: &[u8]) -> bool {
        self.warm && self.path == path && self.len == len && self.head == head
    }

    fn cached_week(&mut self, now: f64) -> WeekStats {
        match &self.week {
            Some((expires_at, stats)) if now < *expires_at => stats.clone(),
            _ => {
                let stats = yard_core::history::week_stats(&self.records, now);
                let expires_at = week_expires_at(&self.records, now);
                self.week = Some((expires_at, stats.clone()));
                stats
            }
        }
    }

    fn on_append(&mut self, path: &Path, rec: &RunRecord, pre_len: u64, post_len: u64, line: &[u8], now: f64) {
        if !self.warm || self.path != path || self.len != pre_len {
            return;
        }
        self.len = post_len;
        if self.head.len() < HEAD_BYTES {
            let need = HEAD_BYTES - self.head.len();
            self.head.extend_from_slice(&line[..line.len().min(need)]);
        }
        let cutoff = now - yard_core::history::WEEK_SECS;
        self.records.push(rec.clone());
        let drop_n = self.records.iter().take(self.records.len().saturating_sub(FEED)).take_while(|r| r.ended < cutoff).count();
        if drop_n > 0 {
            self.records.drain(..drop_n);
            if self.week_start < cutoff {
                self.week_start = cutoff;
            }
            self.week = None;
        }
        // Update cached `WeekStats` incrementally when the new record cannot
        // alter `flakiest` or `slower`; otherwise recompute lazily from the
        // in-memory `records` slice on next query.
        if let Some((expires_at, stats)) = self.week.as_mut() {
            if now >= *expires_at || rec.outcome == Outcome::Ok || rec.retried() {
                self.week = None;
            } else if rec.outcome != Outcome::Missed && now - rec.ended < yard_core::history::WEEK_SECS {
                stats.runs += 1;
                stats.building_secs += rec.build_secs;
                stats.waiting_secs += rec.queued_secs;
                if rec.outcome == Outcome::Failed {
                    stats.failures += 1;
                }
                let rec_exp = rec.ended + yard_core::history::WEEK_SECS;
                if rec_exp < *expires_at {
                    *expires_at = rec_exp;
                }
            }
        }
    }
}

fn week_expires_at(records: &[RunRecord], now: f64) -> f64 {
    records
        .iter()
        .filter(|r| r.outcome != Outcome::Missed && now - r.ended < yard_core::history::WEEK_SECS)
        .map(|r| r.ended + yard_core::history::WEEK_SECS)
        .fold(f64::INFINITY, f64::min)
}

/// Reads and caches `(records, week_stats)` without holding the cache mutex
/// during disk I/O. Only warms the cache when neither the file signature nor
/// `invalidate_gen` changed while reading.
fn history_feed_with(
    mu: &Mutex<Cache>,
    path: &Path,
    limit: usize,
    now: f64,
    read_fn: impl FnOnce(&Path, f64) -> Vec<RunRecord>,
) -> (Vec<RunRecord>, WeekStats) {
    let cutoff = now - yard_core::history::WEEK_SECS;
    let sig = file_sig(path);
    let before_gen = {
        let Ok(mut c) = mu.lock() else {
            let records = read_fn(path, cutoff);
            let week = yard_core::history::week_stats(&records, now);
            let start = records.len().saturating_sub(limit);
            return (records[start..].to_vec(), week);
        };
        if c.matches(path, sig.0, &sig.1) && c.week_start <= cutoff {
            let week = c.cached_week(now);
            let start = c.records.len().saturating_sub(limit);
            return (c.records[start..].to_vec(), week);
        }
        c.invalidate_gen
    };
    let mut records = read_fn(path, cutoff);
    let sig_after = file_sig(path);
    let week = yard_core::history::week_stats(&records, now);
    let expires_at = week_expires_at(&records, now);
    let start = records.len().saturating_sub(limit);
    let out = records[start..].to_vec();
    if let Ok(mut c) = mu.lock() {
        if c.invalidate_gen == before_gen && sig_after == sig {
            c.path = path.to_path_buf();
            c.len = sig.0;
            c.head = sig.1;
            c.week_start = cutoff;
            c.records = std::mem::take(&mut records);
            c.week = Some((expires_at, week.clone()));
            c.warm = true;
        }
    }
    (out, week)
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

fn invalidate_cache(path: &Path) {
    if let Ok(mut c) = cache().lock() {
        if c.path == path || c.path.as_os_str().is_empty() {
            c.invalidate();
        }
    }
}

fn file_sig(path: &Path) -> (u64, Vec<u8>) {
    let Ok(mut f) = std::fs::File::open(path) else { return (0, vec![]) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut head = vec![0u8; len.min(HEAD_BYTES as u64) as usize];
    if !head.is_empty() && f.read_exact(&mut head).is_err() {
        return (len, vec![]);
    }
    (len, head)
}

pub fn dir() -> PathBuf {
    paths::state_dir().join("history")
}

pub fn file() -> PathBuf {
    dir().join("runs.jsonl")
}

pub fn append(rec: &RunRecord) {
    let _guard = write_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _ = std::fs::create_dir_all(dir());
    let path = file();
    let pre_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let mut written = None;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        if let Ok(mut line) = serde_json::to_string(rec) {
            line.push('\n');
            if f.write_all(line.as_bytes()).is_ok() {
                let post_len = f.metadata().ok().map(|m| m.len());
                written = Some((line, post_len));
            }
        }
    }
    if let Some((line, post_len)) = written {
        if post_len.is_some_and(|n| n > MAX_BYTES)
            || (post_len.is_none() && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_BYTES)
        {
            keep_small_locked(&path);
        } else if let Ok(mut c) = cache().lock() {
            if post_len == Some(pre_len + line.len() as u64) {
                let post = pre_len + line.len() as u64;
                c.on_append(&path, rec, pre_len, post, line.as_bytes(), yard_core::model::now());
                c.on_append_idx(&path, rec.ended, pre_len, post, line.as_bytes());
            } else if c.path == path || c.path.as_os_str().is_empty() || c.idx_path == path {
                // Another writer raced between `pre_len` and `write_all`, or metadata failed; leave cold.
                c.invalidate();
            }
        }
    } else if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_BYTES {
        keep_small_locked(&path);
    }
}

/// Iterates lines in `path` from end to start in 64 KB chunks without loading
/// the whole file into memory, stopping early when `f` returns `false`.
pub fn for_each_line_rev(path: &Path, mut f: impl FnMut(&str) -> bool) {
    let Ok(mut file) = std::fs::File::open(path) else { return };
    let Ok(mut pos) = file.metadata().map(|m| m.len()) else { return };
    if pos == 0 {
        return;
    }
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; REV_CHUNK as usize];
    let mut first_end = true;
    while pos > 0 {
        let start = pos.saturating_sub(REV_CHUNK);
        let n = (pos - start) as usize;
        if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut buf[..n]).is_err() {
            return;
        }
        pos = start;
        let mut end = n;
        while let Some(nl) = buf[..end].iter().rposition(|&b| b == b'\n') {
            let line_slice = &buf[nl + 1..end];
            let stop = if tail.is_empty() {
                if first_end && line_slice.is_empty() {
                    false
                } else {
                    let s = String::from_utf8_lossy(line_slice);
                    !f(s.strip_suffix('\r').unwrap_or(&s))
                }
            } else {
                let mut joined = Vec::with_capacity(line_slice.len() + tail.len());
                joined.extend_from_slice(line_slice);
                joined.extend_from_slice(&tail);
                tail.clear();
                let s = String::from_utf8_lossy(&joined);
                !f(s.strip_suffix('\r').unwrap_or(&s))
            };
            first_end = false;
            if stop {
                return;
            }
            end = nl;
        }
        if end > 0 {
            if tail.is_empty() {
                tail.extend_from_slice(&buf[..end]);
            } else {
                let mut joined = Vec::with_capacity(end + tail.len());
                joined.extend_from_slice(&buf[..end]);
                joined.extend_from_slice(&tail);
                tail = joined;
            }
        }
    }
    if !tail.is_empty() {
        let s = String::from_utf8_lossy(&tail);
        let _ = f(s.strip_suffix('\r').unwrap_or(&s));
    }
}

/// Drops records that ended before `since`, then the oldest until the rest
/// fits in `bytes`. Streams through a temporary file instead of loading the
/// whole file into memory. Returns true if the file was rewritten.
fn trim(path: &Path, since: f64, bytes: u64) -> bool {
    let _guard = write_lock().lock().unwrap_or_else(|e| e.into_inner());
    trim_locked(path, since, bytes)
}

fn trim_locked(path: &Path, since: f64, bytes: u64) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let Ok(file_len) = f.metadata().map(|m| m.len()) else { return false };
    let mut since_offset = 0u64;
    if since > 0.0 {
        let mut reader = BufReader::new(&mut f);
        let mut line = Vec::new();
        let mut offset = 0u64;
        loop {
            line.clear();
            let Ok(n) = reader.read_until(b'\n', &mut line) else { return false };
            if n == 0 {
                break;
            }
            if serde_json::from_slice::<RunRecord>(&line).is_ok_and(|r| r.ended >= since) {
                since_offset = offset;
                break;
            }
            offset += n as u64;
        }
    }
    let mut start = since_offset;
    if file_len.saturating_sub(since_offset) > bytes {
        let target = file_len - bytes;
        let mut aligned = false;
        if target > since_offset {
            let mut b = [0u8; 1];
            if f.seek(SeekFrom::Start(target - 1)).is_ok() && f.read_exact(&mut b).is_ok() && b[0] == b'\n' {
                start = target;
                aligned = true;
            }
        }
        if !aligned {
            if f.seek(SeekFrom::Start(target)).is_err() {
                return false;
            }
            let mut reader = BufReader::new(&mut f);
            let mut line = Vec::new();
            let Ok(n) = reader.read_until(b'\n', &mut line) else { return false };
            start = target + n as u64;
        }
    }
    if start == 0 {
        return false;
    }
    if f.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let copied = (|| -> std::io::Result<()> {
        let mut out = std::fs::File::create(&tmp)?;
        std::io::copy(&mut f, &mut out)?;
        out.sync_all()?;
        Ok(())
    })();
    drop(f);
    if copied.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    let ok = std::fs::rename(&tmp, path).is_ok();
    if ok {
        REWRITE_GEN.fetch_add(1, Ordering::Release);
        invalidate_cache(path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    ok
}

/// Keeps a file of records, this machine's or a peer's copy, under
/// `MAX_BYTES`. Returns true if the file was trimmed.
pub fn keep_small(path: &Path) -> bool {
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) <= MAX_BYTES {
        return false;
    }
    let _guard = write_lock().lock().unwrap_or_else(|e| e.into_inner());
    keep_small_locked(path)
}

/// Same, for a caller that holds the `write_lock`.
fn keep_small_locked(path: &Path) -> bool {
    let thinned = thin_execs(path, MAX_BYTES / 4 * 3);
    // Not enough execs to drop: the oldest go, whatever they are.
    let over = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) > MAX_BYTES;
    (over && trim_locked(path, 0.0, MAX_BYTES / 4 * 3)) || thinned
}

/// Drops the oldest exec records until the file fits in `bytes`, or none are
/// left. True when it was rewritten.
fn thin_execs(path: &Path, bytes: u64) -> bool {
    #[derive(serde::Deserialize)]
    struct Task {
        #[serde(default)]
        task: String,
    }
    let Ok(text) = std::fs::read(path) else { return false };
    let mut over = (text.len() as u64).saturating_sub(bytes);
    let mut left = Vec::with_capacity(text.len());
    for line in text.split_inclusive(|b| *b == b'\n') {
        if over > 0 && serde_json::from_slice::<Task>(line).is_ok_and(|t| t.task.starts_with("exec.")) {
            over = over.saturating_sub(line.len() as u64);
        } else {
            left.extend_from_slice(line);
        }
    }
    if left.len() == text.len() {
        return false;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written = std::fs::File::create(&tmp).and_then(|mut f| f.write_all(&left).and_then(|()| f.sync_all()));
    if written.is_err() || std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    REWRITE_GEN.fetch_add(1, Ordering::AcqRel);
    invalidate_cache(path);
    true
}

/// Trims a line-oriented log or JSONL file when it exceeds `max_bytes`,
/// keeping whole trailing lines totaling at most `keep_bytes`.
pub fn keep_small_at(path: &Path, max_bytes: u64, keep_bytes: u64) -> bool {
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) <= max_bytes {
        return false;
    }
    trim(path, 0.0, keep_bytes)
}

/// Drops records past their time.
pub fn expire_records(now: f64) {
    let path = file();
    trim(&path, now - KEEP_SECS, u64::MAX);
    keep_small(&path);
}

/// The newest `limit` records, oldest first, optionally for one task.
pub fn read(task: Option<&str>, limit: usize) -> Vec<RunRecord> {
    read_since(task, limit, f64::MAX)
}

/// The newest `limit` records and every one that ended at `since` or later,
/// however many, oldest first, optionally for one task.
pub fn read_since(task: Option<&str>, limit: usize, since: f64) -> Vec<RunRecord> {
    read_since_in(&file(), task, limit, since)
}

/// Cached `(records, week_stats)` for the full history feed (`task == None`
/// and `limit <= FEED`) and for per-task queries satisfied by the warm 7-day
/// cache. Falls back to pre-filtered reverse chunked reads otherwise.
pub fn history_feed(task: Option<&str>, limit: usize, now: f64) -> (Vec<RunRecord>, WeekStats) {
    let path = file();
    if task.is_none() && limit <= FEED {
        return history_feed_with(cache(), &path, limit, now, |p, cutoff| read_since_in(p, None, FEED, cutoff));
    }
    let cutoff = now - yard_core::history::WEEK_SECS;
    if let Some(t) = task {
        let sig = file_sig(&path);
        if let Ok(c) = cache().lock() {
            if c.matches(&path, sig.0, &sig.1) && c.week_start <= cutoff {
                let mut matches: Vec<RunRecord> = Vec::new();
                for r in c.records.iter().rev() {
                    if r.task == t {
                        if matches.len() >= limit && r.ended < cutoff {
                            break;
                        }
                        matches.push(r.clone());
                    }
                }
                if matches.len() >= limit {
                    matches.reverse();
                    let week = yard_core::history::week_stats(&matches, now);
                    let start = matches.len().saturating_sub(limit);
                    return (matches[start..].to_vec(), week);
                }
            }
        }
    }
    let all = read_since_in(&path, task, limit, cutoff);
    let week = yard_core::history::week_stats(&all, now);
    let records = all[all.len().saturating_sub(limit)..].to_vec();
    (records, week)
}

fn read_since_in(path: &Path, task: Option<&str>, limit: usize, since: f64) -> Vec<RunRecord> {
    let mut out: Vec<RunRecord> = vec![];
    let needle = task.map(|t| format!("\"task\":{}", serde_json::to_string(t).unwrap_or_default()));
    let finite_floor = since.is_finite().then_some(since - 86400.0);
    for_each_line_rev(path, |l| {
        if let Some(ref nd) = needle {
            if out.len() >= limit {
                if let Some(floor) = finite_floor {
                    if let Some(ended) = extract_ended(l.as_bytes()) {
                        if ended < floor {
                            return false;
                        }
                    }
                }
            }
            if !l.contains(nd.as_str()) {
                return true;
            }
        } else if out.len() >= limit {
            if let Some(floor) = finite_floor {
                if let Some(ended) = extract_ended(l.as_bytes()) {
                    if ended < floor {
                        return false;
                    }
                }
            }
        }
        let Ok(r) = serde_json::from_str::<RunRecord>(l) else { return true };
        if task.is_some_and(|t| r.task != t) {
            return true;
        }
        if out.len() >= limit && r.ended < since {
            return false;
        }
        out.push(r);
        !(since == f64::MAX && out.len() >= limit)
    });
    out.reverse();
    out
}

#[cfg(test)]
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
    if limit == 0 {
        return vec![];
    }
    let path = file();
    let sig = file_sig(&path);
    let start_offset = {
        let cached = cache().lock().ok().and_then(|c| {
            c.idx_matches(&path, sig.0, &sig.1).then(|| {
                let pos = c.prefix_max.partition_point(|e| e.max_ended < after);
                if pos == 0 {
                    0
                } else {
                    c.prefix_max[pos - 1].offset
                }
            })
        });
        match cached {
            Some(off) => off,
            None => {
                let before_gen = cache().lock().ok().map(|c| c.invalidate_gen).unwrap_or(0);
                let (idx_len, idx_head, idx, running_max) = build_prefix_index(&path);
                let sig_after = file_sig(&path);
                let pos = idx.partition_point(|e| e.max_ended < after);
                let off = if pos == 0 { 0 } else { idx[pos - 1].offset };
                if let Ok(mut c) = cache().lock() {
                    if c.invalidate_gen == before_gen && sig_after == sig && sig_after.0 == idx_len {
                        c.idx_path = path.clone();
                        c.idx_len = idx_len;
                        c.idx_head = idx_head;
                        c.idx_running_max = running_max;
                        c.prefix_max = idx;
                    }
                }
                off
            }
        }
    };
    let Ok(mut f) = std::fs::File::open(&path) else { return vec![] };
    let start_offset = if start_offset > 0 {
        let mut head_buf = [0u8; HEAD_BYTES];
        let hlen = f.read(&mut head_buf).unwrap_or(0);
        let head_ok = cache().lock().ok().is_some_and(|c| c.idx_path == path && c.idx_head.as_slice() == &head_buf[..hlen]);
        if head_ok {
            start_offset
        } else {
            0
        }
    } else {
        0
    };
    if f.seek(SeekFrom::Start(start_offset)).is_err() {
        return vec![];
    }
    let mut reader = BufReader::with_capacity(64 * 1024, f);
    let mut buf = Vec::with_capacity(1024);
    let mut out = vec![];
    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else { break };
        if n == 0 {
            break;
        }
        if let Some(ended) = extract_ended(&buf) {
            if ended < after {
                continue;
            }
        }
        let Ok(r) = serde_json::from_slice::<RunRecord>(&buf) else { continue };
        if r.ended >= after {
            out.push(r);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// The record of one run, wherever it is in the file.
pub fn find(run: u64) -> Option<RunRecord> {
    find_in(&file(), run)
}

/// Attaches a Lineside shot to the recorded run, rewriting the history file
/// atomically. Returns true when a matching run was updated.
pub fn set_shot(run: u64, shot: &yard_core::history::RunShot) -> bool {
    let _guard = write_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = file();
    let updated = set_shot_in(&path, run, shot);
    if updated {
        REWRITE_GEN.fetch_add(1, Ordering::Release);
        invalidate_cache(&path);
    }
    updated
}

fn set_shot_in(path: &Path, run: u64, shot: &yard_core::history::RunShot) -> bool {
    let Ok(f) = std::fs::File::open(path) else { return false };
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let key = format!("\"run\":{run},");
    let mut found = false;
    let res = (|| -> std::io::Result<()> {
        let mut reader = BufReader::with_capacity(64 * 1024, f);
        let mut out = BufWriter::with_capacity(64 * 1024, std::fs::File::create(&tmp)?);
        let mut line = Vec::with_capacity(1024);
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            if let Ok(s) = std::str::from_utf8(&line) {
                if s.contains(&key) {
                    if let Ok(mut r) = serde_json::from_str::<RunRecord>(s) {
                        if r.run == run {
                            r.shot = Some(shot.clone());
                            let mut updated = serde_json::to_string(&r).map_err(std::io::Error::other)?;
                            updated.push('\n');
                            out.write_all(updated.as_bytes())?;
                            found = true;
                            continue;
                        }
                    }
                }
            }
            out.write_all(&line)?;
        }
        out.flush()?;
        out.get_ref().sync_all()?;
        Ok(())
    })();
    if res.is_err() || !found {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, path).is_ok() {
        true
    } else {
        let _ = std::fs::remove_file(&tmp);
        false
    }
}

fn find_in(path: &Path, run: u64) -> Option<RunRecord> {
    let key = format!("\"run\":{run},");
    let mut found = None;
    for_each_line_rev(path, |l| {
        if l.contains(&key) {
            if let Some(r) = serde_json::from_str::<RunRecord>(l).ok().filter(|r| r.run == run) {
                found = Some(r);
                return false;
            }
        }
        true
    });
    found
}

/// Copies the end of a task's log next to the history and returns its path.
/// Keeps the newest few per task.
pub fn archive_log(log: &Path, task: &str, run: u64) -> Option<String> {
    let (path, dir, dst) = archive_log_no_prune(log, task, run)?;
    prune_logs(&dir, &dst, LOGS_PER_TASK);
    Some(path)
}

/// Same as `archive_log`, returning `(path, dir, dst)` so the caller can run
/// `prune_logs` off the event loop.
pub fn archive_log_no_prune(log: &Path, task: &str, run: u64) -> Option<(String, PathBuf, PathBuf)> {
    let mut src = std::fs::File::open(log).ok()?;
    let dir = dir().join("logs").join(yard_core::manifest::unit_safe(task));
    std::fs::create_dir_all(&dir).ok()?;
    let dst = dir.join(format!("{run}.log"));
    let len = src.metadata().ok()?.len();
    if len > LOG_COPY_BYTES {
        use std::io::{Seek, SeekFrom};
        src.seek(SeekFrom::Start(len - LOG_COPY_BYTES)).ok()?;
    }
    let mut out = std::fs::File::create(&dst).ok()?;
    std::io::copy(&mut src, &mut out).ok()?;
    drop(out);
    Some((dst.to_string_lossy().to_string(), dir, dst))
}

/// Keeps the newest `keep` logs in `dir`, `latest` always among them. Newest
/// by when each was written, then by run id: an id from another scheme (or a
/// clock that went back) never makes a new log look old.
pub fn prune_logs(dir: &Path, latest: &Path, keep: usize) {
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
    let logs: Vec<(SystemTime, PathBuf)> = own.chain(older).filter(|p| !keep.contains(p)).map(|p| (written(&p), p)).collect();
    for f in due(logs.clone(), EXEC_LOGS).into_iter().chain(past_size(logs, EXEC_LOG_BYTES, now)) {
        let _ = std::fs::remove_file(f);
    }
}

/// The oldest of `logs` past `most` bytes together, except the young.
fn past_size(mut logs: Vec<(SystemTime, PathBuf)>, most: u64, now: SystemTime) -> Vec<PathBuf> {
    logs.sort_by(|a, b| b.cmp(a));
    let mut sum = 0u64;
    logs.into_iter()
        .filter(|(at, p)| {
            sum = sum.saturating_add(std::fs::metadata(p).map(|m| m.len()).unwrap_or(0));
            sum > most && now.duration_since(*at).unwrap_or_default() > YOUNG
        })
        .map(|(_, p)| p)
        .collect()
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
    fn execs_make_room_before_a_nightly_job_does() {
        let f = std::env::temp_dir().join(format!("yard-thin-{}.jsonl", std::process::id()));
        let named = |i: u64, task: &str| line(i, 1000.0 + i as f64).replace("\"task\":\"t\"", &format!("\"task\":\"{task}\"")) + "\n";
        let text: String = (0..100).map(|i| named(1000 + i, if i % 10 == 0 { "backup" } else { "exec.r.make~1" })).collect();
        std::fs::write(&f, &text).unwrap();
        assert!(thin_execs(&f, text.len() as u64 / 2));
        let left = std::fs::read_to_string(&f).unwrap();
        assert!(left.len() <= text.len() / 2 + 200);
        assert_eq!(left.matches("\"backup\"").count(), 10);
        assert!(left.contains("\"run\":1099,") && !left.contains("\"run\":1001,"), "{left}");
        assert!(!thin_execs(&f, u64::MAX));
        // As `append` does it, at the size where it does.
        let pad = "x".repeat(4000);
        let named = |i: u64, task: &str| named(i, task).replacen('{', &format!("{{\"pad\":\"{pad}\","), 1);
        let text: String = (0..9000).map(|i| named(100_000 + i, if i % 10 == 0 { "backup" } else { "exec.r.make~1" })).collect();
        assert!(text.len() as u64 > MAX_BYTES);
        std::fs::write(&f, &text).unwrap();
        assert!(keep_small_locked(&f));
        let left = std::fs::read_to_string(&f).unwrap();
        assert!(left.len() as u64 <= MAX_BYTES / 4 * 3);
        assert_eq!(left.matches("\"backup\"").count(), 900);
        let _ = std::fs::remove_file(&f);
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

    #[test]
    fn reverse_chunked_reads_handle_chunk_and_utf8_boundaries() {
        let f = std::env::temp_dir().join(format!("yard-rev-chunk-{}.jsonl", std::process::id()));
        // Build > 3 chunks (200 KB+) containing multi-byte UTF-8 labels so
        // records and multi-byte characters cross 64 KB read boundaries.
        let mut text = String::new();
        let pad = "é✓🦀".repeat(40);
        let base = 1_800_000_000.0;
        let total = 1000u64;
        for i in 0..total {
            let ended = base + i as f64;
            let rec = format!(
                r#"{{"run":{i},"task":"t","label":"{pad}-{i}","requested":{ended},"started":{ended},"ended":{ended},"outcome":"ok","build_secs":1}}"#
            );
            text.push_str(&rec);
            text.push('\n');
        }
        assert!(text.len() > (REV_CHUNK * 3) as usize);
        std::fs::write(&f, &text).unwrap();

        // Exact line-by-line parity with `str::lines().rev()` (including UTF-8).
        let mut got_lines = Vec::new();
        for_each_line_rev(&f, |l| {
            got_lines.push(l.to_string());
            true
        });
        let want_lines: Vec<String> = text.lines().rev().map(str::to_string).collect();
        assert_eq!(got_lines.len(), want_lines.len());
        assert_eq!(got_lines, want_lines);

        // `read_since_in` crosses 64 KB boundaries cleanly and stops past cutoff.
        let recent = read_since_in(&f, None, 10, base + 900.0);
        assert_eq!(recent.len(), 100);
        assert_eq!(recent.first().unwrap().run, 900);
        assert_eq!(recent.last().unwrap().run, 999);
        assert!(recent.last().unwrap().label.starts_with(&pad));

        // `find_in` locates records in the first chunk, middle, and last chunk.
        for target in [0, 350, 999] {
            let found = find_in(&f, target).unwrap();
            assert_eq!(found.run, target);
            assert_eq!(found.label, format!("{pad}-{target}"));
        }
        assert!(find_in(&f, 99999).is_none());

        // Partial trailing line without newline is still yielded cleanly.
        let partial_path = std::env::temp_dir().join(format!("yard-rev-partial-{}.jsonl", std::process::id()));
        let mut raw = text.into_bytes();
        // Force a line right across the 64 KB mark with no final newline.
        raw.pop();
        std::fs::write(&partial_path, &raw).unwrap();
        assert_eq!(find_in(&partial_path, total - 1).unwrap().run, total - 1);
        assert_eq!(find_in(&partial_path, 0).unwrap().run, 0);

        // Incremental cache updates on append and invalidates on trim.
        let c = Mutex::new(Cache::default());
        let (recs, w) = history_feed_with(&c, &f, FEED, base + 1000.0, |p, cutoff| read_since_in(p, None, FEED, cutoff));
        assert_eq!(recs.len(), FEED);
        assert_eq!(w.runs, total as usize);
        let pre = std::fs::metadata(&f).unwrap().len();
        let extra = format!(
            r#"{{"run":1000,"task":"t","label":"x","requested":{},"started":{},"ended":{},"outcome":"failed","build_secs":5}}"#,
            base + 1000.0,
            base + 1000.0,
            base + 1000.0
        ) + "\n";
        let extra_rec: RunRecord = serde_json::from_str(extra.trim()).unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
        file.write_all(extra.as_bytes()).unwrap();
        drop(file);
        let post = std::fs::metadata(&f).unwrap().len();
        c.lock().unwrap().on_append(&f, &extra_rec, pre, post, extra.as_bytes(), base + 1000.0);
        let (recs2, w2) = history_feed_with(&c, &f, FEED, base + 1000.0, |p, cutoff| read_since_in(p, None, FEED, cutoff));
        assert_eq!(recs2.last().unwrap().run, 1000);
        assert_eq!((w2.runs, w2.failures), (total as usize + 1, 1));
        assert!(trim(&f, base + 950.0, u64::MAX));
        assert_eq!(find_in(&f, 949), None);
        assert_eq!(find_in(&f, 950).unwrap().run, 950);

        // Concurrent append during cold load leaves the cache cold (no double-count).
        let raced = Mutex::new(Cache::default());
        let raced_rec = format!(
            r#"{{"run":1001,"task":"t","label":"y","requested":{},"started":{},"ended":{},"outcome":"failed","build_secs":3}}"#,
            base + 1001.0,
            base + 1001.0,
            base + 1001.0
        ) + "\n";
        let (got_raced, _) = history_feed_with(&raced, &f, FEED, base + 1001.0, |p, cutoff| {
            let mut file = std::fs::OpenOptions::new().append(true).open(p).unwrap();
            file.write_all(raced_rec.as_bytes()).unwrap();
            drop(file);
            read_since_in(p, None, FEED, cutoff)
        });
        assert_eq!(got_raced.last().unwrap().run, 1001);
        assert!(!raced.lock().unwrap().warm, "cache must remain cold when file changed mid-read");

        // Concurrent invalidation during cold load leaves the cache cold.
        let inv = Mutex::new(Cache::default());
        let (_, _) = history_feed_with(&inv, &f, FEED, base + 1001.0, |p, cutoff| {
            inv.lock().unwrap().invalidate();
            read_since_in(p, None, FEED, cutoff)
        });
        assert!(!inv.lock().unwrap().warm, "cache must remain cold when invalidated mid-read");
        assert_eq!(inv.lock().unwrap().invalidate_gen, 1);

        // Cold-cache invalidation still bumps `invalidate_gen` so an in-flight read cannot warm it.
        let cold = Mutex::new(Cache::default());
        let (_, _) = history_feed_with(&cold, &f, FEED, base + 1001.0, |p, cutoff| {
            let mut c = cold.lock().unwrap();
            if c.path == p || c.path.as_os_str().is_empty() {
                c.invalidate();
            }
            drop(c);
            read_since_in(p, None, FEED, cutoff)
        });
        assert!(!cold.lock().unwrap().warm, "cold cache invalidation must leave in-flight read cold");
        assert_eq!(cold.lock().unwrap().invalidate_gen, 1);

        let _ = std::fs::remove_file(&f);
        let _ = std::fs::remove_file(&partial_path);
    }

    #[test]
    fn set_shot_updates_only_matching_run_and_cleans_tmp() {
        let f = std::env::temp_dir().join(format!("yard-set-shot-{}.jsonl", std::process::id()));
        let text = format!("{}\n{}\n{}\n", line(10, 100.0), line(11, 200.0), line(12, 300.0));
        std::fs::write(&f, &text).unwrap();
        let shot = yard_core::history::RunShot { path: "/shots/2026/12/cap.png".into(), id: Some(42) };
        let mut tmp = f.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);

        assert!(!set_shot_in(&f, 99, &shot));
        assert!(!tmp.exists());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), text);

        assert!(set_shot_in(&f, 11, &shot));
        assert!(!tmp.exists());
        assert_eq!(find_in(&f, 10).unwrap().shot, None);
        assert_eq!(find_in(&f, 11).unwrap().shot, Some(shot));
        assert_eq!(find_in(&f, 12).unwrap().shot, None);
        let _ = std::fs::remove_file(&f);
    }
}
