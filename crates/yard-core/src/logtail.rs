//! A task's log as a board reads it: the end of the file, what it gains while
//! open, and the line its error is on. Both boards show `lines` and nothing
//! else, so an index into it is an index into what is on screen.

use crate::errors::strip_ansi;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// How much of a long log's end is read.
pub const MAX_BYTES: u64 = 768 * 1024;

/// What a poll found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    None,
    /// A new run started the file over: every line is new.
    Restarted,
    /// Lines were added, the first of them at this index. It can be a line
    /// that was there already and has only now ended.
    Added(usize),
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
}

/// A log's bytes from `from` on, or its last [`MAX_BYTES`] from its first
/// whole line when that is less, or when there is no `from`. A file shorter
/// than `from` started over: then it is read from the start. `None` when
/// there is no file.
pub fn chunk(path: &Path, from: Option<u64>) -> Option<LogChunk> {
    let len = std::fs::metadata(path).ok()?.len();
    let (bytes, end) = read(path, from.filter(|f| *f <= len).unwrap_or(0))?;
    Some(LogChunk { from: end - bytes.len() as u64, end, text: String::from_utf8_lossy(&bytes).into_owned() })
}

#[derive(Debug, Clone, Default)]
pub struct LogTail {
    path: PathBuf,
    lines: Vec<String>,
    offset: u64,
    /// The last line has no newline yet.
    open_line: bool,
    error: Option<usize>,
    error_text: Option<String>,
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
        let Some((bytes, end)) = read(&self.path, 0) else { return false };
        self.lines = split(&bytes);
        self.open_line = !bytes.is_empty() && !bytes.ends_with(b"\n");
        self.offset = end;
        // The old line number means nothing in the new lines.
        self.error = None;
        self.find_error();
        true
    }

    /// Names the error line by its text, as the daemon reported it. Returns
    /// true when that is a different error than before.
    pub fn set_error(&mut self, text: Option<&str>) -> bool {
        let text = text.map(|t| t.trim_end().to_string());
        if self.error_text == text {
            return false;
        }
        self.error_text = text;
        self.error = None;
        self.find_error();
        true
    }

    fn find_error(&mut self) {
        if let Some(t) = self.error_text.as_deref().filter(|t| !t.is_empty()) {
            let t = clean(t);
            self.error = self.lines.iter().rposition(|l| l.trim_end() == t.trim_end());
        }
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
    /// does not start where that one ended, the log anew.
    pub fn feed(&mut self, c: &LogChunk) -> Change {
        if self.got && c.from == self.offset {
            if c.end <= self.offset {
                return Change::None;
            }
            let mut new = split(c.text.as_bytes());
            let mut from = self.lines.len();
            if self.open_line && !new.is_empty() {
                if let Some(last) = self.lines.last_mut() {
                    last.push_str(&new.remove(0));
                    from -= 1;
                }
            }
            self.open_line = !c.text.ends_with('\n');
            self.offset = c.end;
            self.lines.extend(new);
            if self.error.is_none() {
                self.find_error();
            }
            return Change::Added(from);
        }
        self.got = true;
        self.lines = split(c.text.as_bytes());
        self.open_line = !c.text.is_empty() && !c.text.ends_with('\n');
        self.offset = c.end;
        self.error = None;
        self.find_error();
        Change::Restarted
    }

    /// Takes whatever the file gained since the last read.
    pub fn poll(&mut self) -> Change {
        if self.fed {
            return Change::None;
        }
        let len = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if len == self.offset {
            return Change::None;
        }
        if len < self.offset || self.offset == 0 {
            return if self.reload() { Change::Restarted } else { Change::None };
        }
        let Some((bytes, end)) = read(&self.path, self.offset) else { return Change::None };
        // Only whole lines; the rest comes with the next poll.
        let Some(cut) = bytes.iter().rposition(|b| *b == b'\n') else { return Change::None };
        self.offset = end - (bytes.len() - cut - 1) as u64;
        let mut new = split(&bytes[..=cut]);
        let mut from = self.lines.len();
        if self.open_line && !new.is_empty() {
            if let Some(last) = self.lines.last_mut() {
                last.push_str(&new.remove(0));
                from -= 1;
            }
        }
        self.open_line = false;
        self.lines.extend(new);
        if self.error.is_none() {
            self.find_error();
        }
        Change::Added(from)
    }
}

/// The last `n` lines of a log's text, as shown.
pub fn last_lines(text: &str, n: usize) -> Vec<String> {
    let lines: Vec<&str> = text.split_terminator('\n').collect();
    lines[lines.len().saturating_sub(n)..].iter().map(|l| clean(l)).collect()
}

/// One line as shown: no color codes, and nothing a text view would take for
/// another line break.
pub fn clean(line: &str) -> String {
    let l = strip_ansi(line.trim_end_matches('\r'));
    if l.contains(['\r', '\u{2029}']) {
        l.replace(['\r', '\u{2029}'], " ")
    } else {
        l
    }
}

fn split(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes).split_terminator('\n').map(clean).collect()
}

/// The file from `from`, or its last `MAX_BYTES` from the first whole line.
fn read(path: &Path, from: u64) -> Option<(Vec<u8>, u64)> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = if len.saturating_sub(from) > MAX_BYTES { len - MAX_BYTES } else { from };
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let end = start + buf.len() as u64;
    if start > from {
        if let Some(p) = buf.iter().position(|b| *b == b'\n') {
            buf.drain(..=p);
        }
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
    fn lines_match_what_a_text_view_shows() {
        let f = File::new("cr", "10%\r20%\r\n\u{1b}[31merror\u{1b}[0m\u{2029}x\nlast\n");
        let t = LogTail::open(&f.0).unwrap();
        assert_eq!(t.lines(), ["10% 20%", "error x", "last"]);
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
