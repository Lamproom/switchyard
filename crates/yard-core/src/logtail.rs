//! A task's log as a board reads it: the end of the file, what it gains while
//! open, and the line its error is on. Both boards show `lines` and nothing
//! else, so an index into it is an index into what is on screen.

use crate::errors::strip_ansi_cow;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// How much of a long log's end is read.
pub const MAX_BYTES: u64 = 768 * 1024;
/// Extra headroom before streaming head lines are trimmed back to [`MAX_BYTES`].
const TRIM_SLACK: usize = 128 * 1024;

/// What a poll found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    None,
    /// A new run started the file over: every line is new.
    Restarted,
    /// Lines were added, the first of them at this index. It can be a line
    /// that was there already and has only now ended.
    Added(usize),
    /// As `Added`, and `dropped` lines went from the start to make room: `from`
    /// is where the added ones begin without those.
    Trimmed {
        dropped: usize,
        from: usize,
    },
}

/// A piece of a log as the `log` request answers it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct LogChunk {
    /// Where in the file `text` starts, and where the file ended when read,
    /// in bytes: the next chunk is asked for from `end`.
    pub from: u64,
    pub end: u64,
    /// The bytes as text; anything not UTF-8 is replaced.
    pub text: String,
    /// Which run's log it is, by its first line (see [`head`]).
    pub head: u64,
}

/// How much of a first line tells one log from another.
const HEAD_BYTES: usize = 1024;

/// Names a log by its first line, which holds what ran and when: a new run
/// starts its log at the same path, and its length does not tell, since it
/// can be past the old one's by the next look. 0 until that line is whole,
/// or from a daemon that does not say. Fits an `i64`, for the phone.
pub fn head(f: &mut std::fs::File) -> u64 {
    let mut buf = Vec::with_capacity(HEAD_BYTES);
    if f.seek(SeekFrom::Start(0)).is_err() || f.take(HEAD_BYTES as u64).read_to_end(&mut buf).is_err() {
        return 0;
    }
    let line = match memchr::memchr(b'\n', &buf) {
        Some(n) => &buf[..n],
        None if buf.len() == HEAD_BYTES => &buf[..],
        None => return 0,
    };
    let h = line.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3));
    (h >> 1).max(1)
}

/// Whether two [`head`]s are of two logs, as far as both are known.
pub fn another_run(a: u64, b: u64) -> bool {
    a != 0 && b != 0 && a != b
}

/// A log's bytes from `from` on, or its last [`MAX_BYTES`] from its first
/// whole line when that is less, or when there is no `from`. A file shorter
/// than `from` started over: then it is read from the start. `None` when
/// there is no file.
pub fn chunk(path: &Path, from: Option<u64>) -> Option<LogChunk> {
    let mut f = std::fs::File::open(path).ok()?;
    let head = head(&mut f);
    let len = f.metadata().ok()?.len();
    let req_from = from.filter(|&fr| fr <= len).unwrap_or(0);
    let (bytes, end) = read_file(&mut f, len, req_from)?;
    let from_pos = end - bytes.len() as u64;
    let text = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
    Some(LogChunk { from: from_pos, end, text, head })
}

#[derive(Debug, Clone, Default)]
pub struct LogTail {
    path: PathBuf,
    lines: Vec<String>,
    total_bytes: usize,
    offset: u64,
    /// Which run's log the lines are of (see [`head`]).
    head: u64,
    /// The next chunk fed is of another run: it starts the lines over.
    stale: bool,
    /// The last line has no newline yet.
    open_line: bool,
    error: Option<usize>,
    error_text: Option<String>,
    error_needle: Option<String>,
    /// Fed by [`LogTail::feed`], not read from `path`.
    fed: bool,
    /// A chunk was fed.
    got: bool,
}

impl LogTail {
    /// Reads a log's end. `None` when there is no log to read.
    pub fn open(path: &Path) -> Option<LogTail> {
        let mut t = LogTail { path: path.to_path_buf(), ..Default::default() };
        t.reload().then_some(t)
    }

    /// A tail that has nothing to read yet and shows `text` until it does.
    pub fn placeholder(path: &Path, text: &str) -> LogTail {
        LogTail { path: path.to_path_buf(), lines: text.lines().map(clean).collect(), ..Default::default() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    fn reload(&mut self) -> bool {
        let Some((bytes, skip, end, head)) = read_raw(&self.path) else { return false };
        let slice = &bytes[skip..];
        self.lines.clear();
        self.total_bytes = 0;
        split_into(slice, &mut self.lines, &mut self.total_bytes, false);
        self.open_line = !slice.is_empty() && !slice.ends_with(b"\n");
        self.offset = end;
        self.head = head;
        // The old line number means nothing in the new lines.
        self.error = None;
        self.find_error(0);
        true
    }

    /// Names the error line by its text, as the daemon reported it. Returns
    /// true when that is a different error than before.
    pub fn set_error(&mut self, text: Option<&str>) -> bool {
        let text = text.map(|t| t.trim_end().to_string());
        if self.error_text == text {
            return false;
        }
        self.error_needle = text.as_deref().filter(|t| !t.is_empty()).map(|t| clean(t).trim_end().to_string());
        self.error_text = text;
        self.error = None;
        self.find_error(0);
        true
    }

    fn find_error(&mut self, from: usize) {
        if let Some(needle) = self.error_needle.as_deref() {
            if from < self.lines.len() {
                self.error = self.lines[from..].iter().rposition(|l| l.trim_end() == needle).map(|i| from + i);
            }
        }
    }

    /// Drops the first lines of a log that has grown long, after lines were
    /// added at `from`.
    fn trim_head(&mut self, from: usize) -> Change {
        let cap = MAX_BYTES as usize;
        if self.total_bytes <= cap + TRIM_SLACK {
            return Change::Added(from);
        }
        let mut drop_n = 0usize;
        let mut bytes = self.total_bytes;
        while drop_n < self.lines.len().saturating_sub(1) && bytes > cap {
            bytes = bytes.saturating_sub(self.lines[drop_n].len() + 1);
            drop_n += 1;
        }
        if drop_n == 0 {
            return Change::Added(from);
        }
        self.lines.drain(..drop_n);
        self.total_bytes = bytes;
        self.error = self.error.and_then(|e| e.checked_sub(drop_n));
        if self.error.is_none() {
            self.find_error(0);
        }
        // Nothing of what was there is left.
        from.checked_sub(drop_n).map_or(Change::Restarted, |from| Change::Trimmed { dropped: drop_n, from })
    }

    /// The line the error is on, when it is among the lines read.
    pub fn error(&self) -> Option<usize> {
        self.error.filter(|i| *i < self.lines.len())
    }

    /// The error line and the indented lines that belong to it.
    pub fn error_block(&self) -> Option<std::ops::Range<usize>> {
        let first = self.error()?;
        let mut end = first + 1;
        while end < self.lines.len() && end <= first + 4 {
            let next = &self.lines[end];
            if next.trim().is_empty() || next.starts_with("=====") || !next.starts_with(char::is_whitespace) {
                break;
            }
            end += 1;
        }
        Some(first..end)
    }

    /// What copying copies: the error and a few lines after it, or the end of
    /// the log.
    pub fn excerpt(&self) -> String {
        match self.error() {
            Some(i) => self.lines[i..(i + 6).min(self.lines.len())].join("\n"),
            None => self.lines[self.lines.len().saturating_sub(20)..].join("\n"),
        }
    }

    /// A tail of a log on another machine: it shows `text` until the first
    /// [`LogTail::feed`], and [`LogTail::poll`] reads nothing.
    pub fn remote(name: &str, text: &str) -> LogTail {
        LogTail { path: PathBuf::from(name), lines: text.lines().map(clean).collect(), fed: true, ..Default::default() }
    }

    /// Whether `log` is another file than the one read here, and there: each
    /// run of an exec has one of its own.
    pub fn moved(&self, log: &str) -> bool {
        !self.fed && self.path != Path::new(log) && Path::new(log).is_file()
    }

    /// Whether it is fed rather than read.
    pub fn is_remote(&self) -> bool {
        self.fed
    }

    /// Where the next chunk of a remote tail is asked for from: none before
    /// the first, which is the log's end.
    pub fn next_from(&self) -> Option<u64> {
        self.got.then_some(self.offset)
    }

    /// Takes a chunk of a remote log: what follows the last one, or, when it
    /// does not start where that one ended, the log anew. A chunk from the
    /// middle of another run's log is left alone, and that log asked for from
    /// its start next.
    pub fn feed(&mut self, c: &LogChunk) -> Change {
        if self.got && !self.stale && c.from > 0 && another_run(self.head, c.head) {
            self.stale = true;
            self.offset = 0;
            return Change::None;
        }
        if self.got && !self.stale && c.from == self.offset && !another_run(self.head, c.head) {
            if self.head == 0 {
                self.head = c.head;
            }
            if c.end <= self.offset {
                return Change::None;
            }
            let mut from = self.lines.len();
            if self.open_line {
                from = from.saturating_sub(1);
            }
            split_into(c.text.as_bytes(), &mut self.lines, &mut self.total_bytes, self.open_line);
            self.open_line = !c.text.ends_with('\n');
            self.offset = c.end;
            if self.error.is_none() {
                self.find_error(from);
            }
            return self.trim_head(from);
        }
        self.got = true;
        self.stale = false;
        self.head = c.head;
        self.lines.clear();
        self.total_bytes = 0;
        split_into(c.text.as_bytes(), &mut self.lines, &mut self.total_bytes, false);
        self.open_line = !c.text.is_empty() && !c.text.ends_with('\n');
        self.offset = c.end;
        self.error = None;
        self.find_error(0);
        Change::Restarted
    }

    /// Takes whatever the file gained since the last read.
    pub fn poll(&mut self) -> Change {
        if self.fed {
            return Change::None;
        }
        let mut f = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(_) => return Change::None,
        };
        let head = head(&mut f);
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.offset || another_run(self.head, head) || (self.offset == 0 && len > 0) {
            return if self.reload() { Change::Restarted } else { Change::None };
        }
        if len == self.offset {
            return Change::None;
        }
        if self.head == 0 {
            self.head = head;
        }
        let Some((bytes, skip, end)) = read_file_raw(&mut f, len, self.offset) else { return Change::None };
        let slice = &bytes[skip..];
        // Only whole lines; the rest comes with the next poll.
        let Some(cut) = memchr::memrchr(b'\n', slice) else { return Change::None };
        self.offset = end - (slice.len() - cut - 1) as u64;
        let mut from = self.lines.len();
        if self.open_line {
            from = from.saturating_sub(1);
        }
        split_into(&slice[..=cut], &mut self.lines, &mut self.total_bytes, self.open_line);
        self.open_line = false;
        if self.error.is_none() {
            self.find_error(from);
        }
        self.trim_head(from)
    }
}

/// The last `n` lines of a log's text, as shown.
pub fn last_lines(text: &str, n: usize) -> Vec<String> {
    if n == 0 {
        return vec![];
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        return vec![];
    }
    let mut out: Vec<String> = trimmed.rsplit('\n').take(n).map(clean).collect();
    out.reverse();
    out
}

/// One line as shown: no color codes, nothing a text view would take for
/// another line break, and no NUL, for which GTK refuses the whole text.
pub fn clean(line: &str) -> String {
    let trimmed = line.trim_end_matches('\r');
    let l = strip_ansi_cow(trimmed);
    if l.contains(['\r', '\0', '\u{2029}']) {
        l.replace(['\r', '\0', '\u{2029}'], " ")
    } else {
        l.into_owned()
    }
}

fn split_into(bytes: &[u8], out: &mut Vec<String>, total_bytes: &mut usize, mut join_first: bool) {
    if bytes.is_empty() {
        return;
    }
    if memchr::memchr3(0x1b, b'\r', 0, bytes).is_none() && memchr::memmem::find(bytes, b"\xe2\x80\xa9").is_none() {
        if let Ok(text) = std::str::from_utf8(bytes) {
            out.reserve(bytes.len() / 64);
            let mut s = 0;
            for n in memchr::memchr_iter(b'\n', bytes) {
                let seg = &text[s..n];
                if join_first {
                    join_first = false;
                    if let Some(last) = out.last_mut() {
                        *total_bytes += seg.len();
                        last.push_str(seg);
                        s = n + 1;
                        continue;
                    }
                }
                *total_bytes += seg.len() + 1;
                out.push(seg.to_owned());
                s = n + 1;
            }
            if s < bytes.len() {
                let seg = &text[s..];
                if join_first {
                    if let Some(last) = out.last_mut() {
                        *total_bytes += seg.len();
                        last.push_str(seg);
                        return;
                    }
                }
                *total_bytes += seg.len() + 1;
                out.push(seg.to_owned());
            }
            return;
        }
    }
    let text = String::from_utf8_lossy(bytes);
    for raw in text.split_terminator('\n') {
        let seg = clean(raw);
        if join_first {
            join_first = false;
            if let Some(last) = out.last_mut() {
                *total_bytes += seg.len();
                last.push_str(&seg);
                continue;
            }
        }
        *total_bytes += seg.len() + 1;
        out.push(seg);
    }
}

/// The file from `from`, or its last `MAX_BYTES` from the first whole line,
/// returning `(buf, skip_offset, end)` so callers avoid memmoving 768 KB.
fn read_file_raw(f: &mut std::fs::File, len: u64, from: u64) -> Option<(Vec<u8>, usize, u64)> {
    let start = if len.saturating_sub(from) > MAX_BYTES { len - MAX_BYTES } else { from };
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len.saturating_sub(start)) as usize);
    f.read_to_end(&mut buf).ok()?;
    let end = start + buf.len() as u64;
    let skip = if start > from { memchr::memchr(b'\n', &buf).map_or(0, |p| p + 1) } else { 0 };
    Some((buf, skip, end))
}

/// A whole log's end as [`read_file_raw`] reads it, and its [`head`].
fn read_raw(path: &Path) -> Option<(Vec<u8>, usize, u64, u64)> {
    let mut f = std::fs::File::open(path).ok()?;
    let head = head(&mut f);
    let len = f.metadata().ok()?.len();
    let (buf, skip, end) = read_file_raw(&mut f, len, 0)?;
    Some((buf, skip, end, head))
}

fn read_file(f: &mut std::fs::File, len: u64, from: u64) -> Option<(Vec<u8>, u64)> {
    let (mut buf, skip, end) = read_file_raw(f, len, from)?;
    if skip > 0 {
        buf.drain(..skip);
    }
    Some((buf, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct File(PathBuf);

    impl File {
        fn new(name: &str, text: &str) -> File {
            let p = std::env::temp_dir().join(format!("yard-logtail-{}-{name}", std::process::id()));
            std::fs::write(&p, text).unwrap();
            File(p)
        }
        fn append(&self, text: &str) {
            let mut s = std::fs::read_to_string(&self.0).unwrap();
            s.push_str(text);
            std::fs::write(&self.0, s).unwrap();
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn a_restarted_log_forgets_where_the_error_was() {
        let long: String = (0..50).map(|i| format!("line {i}\n")).collect();
        let f = File::new("rotate", &format!("{long}error: boom\n  at x\n"));
        let mut t = LogTail::open(&f.0).unwrap();
        t.set_error(Some("error: boom"));
        assert_eq!(t.error(), Some(50));
        assert_eq!(t.excerpt(), "error: boom\n  at x");
        std::fs::write(&f.0, "one\ntwo\n").unwrap();
        assert_eq!(t.poll(), Change::Restarted);
        assert_eq!((t.error(), t.error_block()), (None, None));
        assert_eq!(t.excerpt(), "one\ntwo");
        // The same error in the new run is found where it is now.
        f.append("error: boom\n");
        assert_eq!(t.poll(), Change::Added(2));
        assert_eq!(t.error(), Some(2));
        // An empty log has nothing to copy and nothing to trip on.
        std::fs::write(&f.0, "").unwrap();
        assert_eq!(t.poll(), Change::Restarted);
        assert_eq!(t.excerpt(), "");
    }

    #[test]
    fn a_new_run_that_is_already_longer_starts_the_lines_over() {
        let f = File::new("longer", "== run 1\nold\n");
        let mut t = LogTail::open(&f.0).unwrap();
        let mut far = LogTail::remote("rime.x", "");
        far.feed(&chunk(&f.0, far.next_from()).unwrap());
        let new = "== run 2\nnew 1\nnew 2\nnew 3\n";
        std::fs::write(&f.0, new).unwrap();
        let want: Vec<&str> = new.lines().collect();
        assert_eq!(t.poll(), Change::Restarted);
        assert_eq!(t.lines(), want);
        // Read over a link, the old lines stay until the new ones are here.
        assert_eq!(far.feed(&chunk(&f.0, far.next_from()).unwrap()), Change::None);
        assert_eq!(far.lines(), ["== run 1", "old"]);
        assert_eq!(far.feed(&chunk(&f.0, far.next_from()).unwrap()), Change::Restarted);
        assert_eq!(far.lines(), want);
        // Just as long as the old one.
        std::fs::write(&f.0, new.replace("run 2", "run 3")).unwrap();
        assert_eq!(t.poll(), Change::Restarted);
        assert_eq!(t.lines()[0], "== run 3");
        assert_eq!(t.poll(), Change::None);
    }

    #[test]
    fn half_a_line_is_finished_not_repeated() {
        let f = File::new("half", "a\nbuild");
        let mut t = LogTail::open(&f.0).unwrap();
        assert_eq!(t.lines(), ["a", "build"]);
        f.append("ing");
        assert_eq!(t.poll(), Change::None);
        f.append(" done\nc\n");
        assert_eq!(t.poll(), Change::Added(1));
        assert_eq!(t.lines(), ["a", "building done", "c"]);
        f.append("d\n");
        assert_eq!(t.poll(), Change::Added(3));
    }

    #[test]
    fn a_remote_log_is_fed_in_chunks() {
        let f = File::new("remote", "a\nbuild");
        let mut t = LogTail::remote("rime.x", "Reading the log on rime…");
        assert_eq!((t.next_from(), t.poll()), (None, Change::None));
        let c = chunk(&f.0, t.next_from()).unwrap();
        assert_eq!((c.from, c.end), (0, 7));
        assert_eq!(t.feed(&c), Change::Restarted);
        assert_eq!(t.lines(), ["a", "build"]);
        assert_eq!(t.feed(&chunk(&f.0, t.next_from()).unwrap()), Change::None);
        f.append("ing done\nc\n");
        assert_eq!(t.feed(&chunk(&f.0, t.next_from()).unwrap()), Change::Added(1));
        assert_eq!(t.lines(), ["a", "building done", "c"]);
        // A new run starts the file over: the next chunk is all of it.
        std::fs::write(&f.0, "new\n").unwrap();
        let c = chunk(&f.0, t.next_from()).unwrap();
        assert_eq!((c.from, c.end), (0, 4));
        assert_eq!(t.feed(&c), Change::Restarted);
        assert_eq!(t.lines(), ["new"]);
        // A long log is cut to its end, from a whole line.
        let long: String = (0..200_000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&f.0, &long).unwrap();
        let c = chunk(&f.0, None).unwrap();
        assert!(c.from > 0 && c.end == long.len() as u64 && c.text.starts_with("line "), "{}", c.from);
        assert!(c.text.len() as u64 <= MAX_BYTES);
        assert!(chunk(Path::new("/nonexistent/yard.log"), None).is_none());
    }

    #[test]
    fn a_long_log_says_what_it_dropped_from_its_start() {
        // Kept as a view would keep it, by what each change says.
        let mut seen: Vec<String> = vec![];
        let mut t = LogTail::remote("rime.job", "");
        let (mut at, mut trims) = (0u64, 0);
        for i in 0..30 {
            let text: String = (0..1000).map(|n| format!("{i} {n} {}\n", "x".repeat(90))).collect();
            let c = LogChunk { from: at, end: at + text.len() as u64, text, head: 5 };
            at = c.end;
            let from = match t.feed(&c) {
                Change::Trimmed { dropped, from } => {
                    seen.drain(..dropped);
                    trims += 1;
                    from
                }
                Change::Added(from) => from,
                Change::Restarted => 0,
                Change::None => panic!("nothing new"),
            };
            seen.truncate(from);
            seen.extend_from_slice(&t.lines()[from..]);
            assert!(seen == t.lines(), "chunk {i}");
        }
        assert!(trims > 5, "{trims}");
    }

    #[test]
    fn lines_match_what_a_text_view_shows() {
        let f = File::new("cr", "10%\r20%\r\n\u{1b}[31merror\u{1b}[0m\u{2029}x\nlast\n");
        let t = LogTail::open(&f.0).unwrap();
        assert_eq!(t.lines(), ["10% 20%", "error x", "last"]);
        let f = File::new("nul", "a\nb\0c\n");
        assert_eq!(LogTail::open(&f.0).unwrap().lines(), ["a", "b c"]);
    }

    #[test]
    fn a_log_that_appears_later_replaces_the_placeholder() {
        let f = File::new("late", "");
        std::fs::remove_file(&f.0).unwrap();
        assert!(LogTail::open(&f.0).is_none());
        let mut t = LogTail::placeholder(&f.0, "No log yet.\nSoon.");
        assert_eq!(t.poll(), Change::None);
        std::fs::write(&f.0, "hello\n").unwrap();
        assert_eq!(t.poll(), Change::Restarted);
        assert_eq!(t.lines(), ["hello"]);
    }

    #[test]
    fn the_block_stops_at_the_next_message() {
        let f = File::new("block", "error: a\n  1\n  2\nnext\n");
        let mut t = LogTail::open(&f.0).unwrap();
        t.set_error(Some("error: a"));
        assert_eq!(t.error_block(), Some(0..3));
    }
}
