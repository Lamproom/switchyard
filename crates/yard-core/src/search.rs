//! Filtering and ranking for the board's search and the Shelf. The Linux
//! board and the macOS and Windows tray both call these, so a query finds
//! the same things in the same order everywhere.

use crate::model::ShelfItem;

/// How well `needle` matches `hay`, or `None` when it doesn't. Every letter
/// of the needle has to appear in order (so "lf" finds "lanternfall"), and
/// higher scores go to, in order of weight:
///
/// - the whole needle as one run of text, more so at the start of a word
///   ("clip" in "Clipboard history" beats "clip" inside "eclipse");
/// - letters at the start of words ("ws" in "workspace switch");
/// - letters next to each other;
/// - a match that starts early.
///
/// An empty needle matches everything with score 0. Case is ignored.
/// Pre-lowercased query with reusable DP scratch buffers so filtering a large
/// list (e.g. 1,000+ Shelf items) scores each item once with zero per-item
/// vector allocations on the ASCII path.
pub struct Query {
    empty: bool,
    ascii: Option<Vec<u8>>,
    chars: Vec<char>,
    hay_chars: Vec<char>,
    best: Vec<i64>,
    next: Vec<i64>,
}

impl Query {
    pub fn new(needle: &str) -> Self {
        if needle.is_empty() {
            return Self { empty: true, ascii: None, chars: vec![], hay_chars: vec![], best: vec![], next: vec![] };
        }
        if needle.is_ascii() {
            let ascii: Vec<u8> = needle.bytes().map(|b| b.to_ascii_lowercase()).collect();
            Self { empty: false, ascii: Some(ascii), chars: vec![], hay_chars: vec![], best: vec![], next: vec![] }
        } else {
            let chars: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
            Self { empty: false, ascii: None, chars, hay_chars: vec![], best: vec![], next: vec![] }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.empty
    }

    pub fn score(&mut self, hay: &str) -> Option<i64> {
        if self.empty {
            return Some(0);
        }
        if let (Some(needle), true) = (&self.ascii, hay.is_ascii()) {
            let hb = hay.as_bytes();
            let nb = needle.as_slice();
            // O(|H|) greedy subsequence rejection before allocating or running DP.
            let mut ni = 0usize;
            for &b in hb {
                if b.to_ascii_lowercase() == nb[ni] {
                    ni += 1;
                    if ni == nb.len() {
                        break;
                    }
                }
            }
            if ni < nb.len() {
                return None;
            }
            let fuzzy = subsequence_ascii(hb, nb, &mut self.best, &mut self.next)?;
            let run = best_run_ascii(hb, nb);
            return Some(run + fuzzy);
        }
        self.hay_chars.clear();
        self.hay_chars.extend(hay.chars().flat_map(char::to_lowercase));
        if let Some(nb) = &self.ascii {
            self.chars.clear();
            self.chars.extend(nb.iter().map(|&b| b as char));
        }
        let hc = &self.hay_chars;
        let nc = &self.chars;
        // Greedy rejection before DP.
        let mut ni = 0usize;
        for &c in hc {
            if c == nc[ni] {
                ni += 1;
                if ni == nc.len() {
                    break;
                }
            }
        }
        if ni < nc.len() {
            return None;
        }
        let fuzzy = subsequence_chars(hc, nc, &mut self.best, &mut self.next)?;
        let run = best_run_chars(hc, nc);
        Some(run + fuzzy)
    }

    /// Scores every item once, keeping only items at or above [`RUN`] if any
    /// matched as a contiguous run (else all matches), sorted best-first stably.
    pub fn rank<'a, T>(&mut self, items: &'a [T], mut hay: impl FnMut(&T) -> &str) -> Vec<&'a T> {
        let mut hits: Vec<(i64, &T)> = Vec::new();
        let mut has_run = false;
        for t in items {
            if let Some(s) = self.score(hay(t)) {
                if s >= RUN {
                    has_run = true;
                }
                hits.push((s, t));
            }
        }
        if has_run {
            hits.retain(|h| h.0 >= RUN);
        }
        hits.sort_by_key(|h| std::cmp::Reverse(h.0));
        hits.into_iter().map(|(_, t)| t).collect()
    }
}

pub fn score(hay: &str, needle: &str) -> Option<i64> {
    if needle.is_empty() {
        return Some(0);
    }
    Query::new(needle).score(hay)
}

/// Scores from here up hold the query as one run of text.
pub const RUN: i64 = 1000;

/// The least score worth listing for `q` across a whole list. When any
/// entry holds `q` as one run of text, a match that only scatters its
/// letters is noise: "clip" should list the clipboard bind, not every row
/// with a c, l, i and p in order. Then the floor is [`RUN`]; when nothing
/// holds it, it's 0 and every scattered match counts.
pub fn floor<S: AsRef<str>>(hays: impl IntoIterator<Item = S>, q: &str) -> i64 {
    if q.is_empty() {
        return 0;
    }
    let mut query = Query::new(q);
    if hays.into_iter().any(|h| query.score(h.as_ref()).is_some_and(|s| s >= RUN)) {
        RUN
    } else {
        0
    }
}

/// The text a Shelf item is searched by: its name and description.
pub fn shelf_hay(t: &ShelfItem) -> String {
    format!("{} {}", t.name, t.desc)
}

/// Shelf items matching `q` with at least score `min`, best first.
pub fn ranked<'a>(items: &'a [ShelfItem], q: &str, min: i64) -> Vec<&'a ShelfItem> {
    rank(items, q, min, shelf_hay)
}

/// Single-pass Shelf ranking: scores each item once with the automatic [`RUN`] floor.
pub fn ranked_auto<'a>(items: &'a [ShelfItem], q: &str) -> Vec<&'a ShelfItem> {
    if q.is_empty() {
        return items.iter().collect();
    }
    let mut query = Query::new(q);
    let mut buf = String::with_capacity(128);
    let mut hits: Vec<(i64, &ShelfItem)> = Vec::new();
    let mut has_run = false;
    for item in items {
        buf.clear();
        buf.push_str(&item.name);
        buf.push(' ');
        buf.push_str(&item.desc);
        if let Some(s) = query.score(&buf) {
            if s >= RUN {
                has_run = true;
            }
            hits.push((s, item));
        }
    }
    if has_run {
        hits.retain(|h| h.0 >= RUN);
    }
    hits.sort_by_key(|h| std::cmp::Reverse(h.0));
    hits.into_iter().map(|(_, t)| t).collect()
}

/// `items` matching `q` with at least score `min` on the text `hay` gives
/// for each, best first. The sort is stable, so ties keep their order and
/// an empty query lists everything as given.
pub fn rank<'a, T>(items: &'a [T], q: &str, min: i64, hay: impl Fn(&T) -> String) -> Vec<&'a T> {
    let mut query = Query::new(q);
    let mut hits: Vec<(i64, &T)> = items.iter().filter_map(|t| Some((query.score(&hay(t))?, t))).filter(|h| h.0 >= min).collect();
    hits.sort_by_key(|h| std::cmp::Reverse(h.0));
    hits.into_iter().map(|(_, t)| t).collect()
}

/// A Shelf description split at its first " · " into what the item does
/// and the search words after it: "Clipboard history · paste copy" gives
/// ("Clipboard history", "paste copy"). The words are "" when there are none.
pub fn split_tags(desc: &str) -> (&str, &str) {
    match desc.split_once(" · ") {
        Some((what, tags)) => (what.trim_end(), tags.trim()),
        None => (desc, ""),
    }
}

#[inline]
fn word_start_ascii(hay: &[u8], i: usize) -> bool {
    i == 0 || !hay[i - 1].is_ascii_alphanumeric()
}

#[inline]
fn word_start_chars(hay: &[char], i: usize) -> bool {
    i == 0 || !hay[i - 1].is_alphanumeric()
}

fn best_run_ascii(hay: &[u8], needle: &[u8]) -> i64 {
    if hay.len() < needle.len() {
        return 0;
    }
    let mut best = 0;
    let first = needle[0];
    let limit = hay.len() - needle.len() + 1;
    for i in 0..limit {
        if hay[i].to_ascii_lowercase() == first
            && hay[i + 1..i + needle.len()].iter().zip(&needle[1..]).all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            if word_start_ascii(hay, i) {
                return 2000;
            }
            best = 1000;
        }
    }
    best
}

fn best_run_chars(hay: &[char], needle: &[char]) -> i64 {
    if hay.len() < needle.len() {
        return 0;
    }
    let mut best = 0;
    let limit = hay.len() - needle.len() + 1;
    for i in 0..limit {
        if hay[i..i + needle.len()] == needle[..] {
            if word_start_chars(hay, i) {
                return 2000;
            }
            best = 1000;
        }
    }
    best
}

/// The best way to pick `needle`'s bytes out of `hay` in order (ASCII).
fn subsequence_ascii(hay: &[u8], needle: &[u8], best: &mut Vec<i64>, next: &mut Vec<i64>) -> Option<i64> {
    const NONE: i64 = i64::MIN / 2;
    let hlen = hay.len();
    best.clear();
    best.resize(hlen, NONE);
    next.clear();
    next.resize(hlen, NONE);
    let letter = |i: usize| 1 + if word_start_ascii(hay, i) { 10 } else { 0 };
    let n0 = needle[0];
    for i in 0..hlen {
        if hay[i].to_ascii_lowercase() == n0 {
            best[i] = letter(i) + 9 - (i as i64).min(9);
        }
    }
    for &n in &needle[1..] {
        next.fill(NONE);
        let mut before = NONE;
        let mut any = false;
        for i in 1..hlen {
            if i >= 2 {
                before = before.max(best[i - 2]);
            }
            if hay[i].to_ascii_lowercase() == n {
                let adjacent = if best[i - 1] > NONE { best[i - 1] + 8 } else { NONE };
                let from = before.max(adjacent);
                if from > NONE {
                    next[i] = from + letter(i);
                    any = true;
                }
            }
        }
        if !any {
            return None;
        }
        std::mem::swap(best, next);
    }
    best.iter().copied().filter(|&s| s > NONE).max()
}

/// The best way to pick `needle`'s letters out of `hay` in order (Unicode).
fn subsequence_chars(hay: &[char], needle: &[char], best: &mut Vec<i64>, next: &mut Vec<i64>) -> Option<i64> {
    const NONE: i64 = i64::MIN / 2;
    let hlen = hay.len();
    best.clear();
    best.resize(hlen, NONE);
    next.clear();
    next.resize(hlen, NONE);
    let letter = |i: usize| 1 + if word_start_chars(hay, i) { 10 } else { 0 };
    let n0 = needle[0];
    for i in 0..hlen {
        if hay[i] == n0 {
            best[i] = letter(i) + 9 - (i as i64).min(9);
        }
    }
    for &n in &needle[1..] {
        next.fill(NONE);
        let mut before = NONE;
        let mut any = false;
        for i in 1..hlen {
            if i >= 2 {
                before = before.max(best[i - 2]);
            }
            if hay[i] == n {
                let adjacent = if best[i - 1] > NONE { best[i - 1] + 8 } else { NONE };
                let from = before.max(adjacent);
                if from > NONE {
                    next[i] = from + letter(i);
                    any = true;
                }
            }
        }
        if !any {
            return None;
        }
        std::mem::swap(best, next);
    }
    best.iter().copied().filter(|&s| s > NONE).max()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, desc: &str) -> ShelfItem {
        ShelfItem { name: name.into(), desc: desc.into(), cmd: None }
    }

    fn names<'a>(items: &[&'a ShelfItem]) -> Vec<&'a str> {
        items.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn letters_in_order() {
        assert!(score("lanternfall", "lf").is_some());
        assert!(score("lanternfall", "xz").is_none());
        assert!(score("lanternfall", "fl").is_some());
        assert!(score("lanternfall", "lfz").is_none());
        assert_eq!(score("anything", ""), Some(0));
        assert!(score("Lanternfall", "LAN").is_some());
    }

    #[test]
    fn adjacent_letters_beat_scattered_ones() {
        assert!(score("lanternfall", "lan").unwrap() > score("lanternfall", "lnl").unwrap());
    }

    #[test]
    fn word_starts_beat_letters_inside_words() {
        // The w and s of "brownish" come first, but the later w and s start words.
        assert!(score("workspace switch", "ws").unwrap() > score("brownish", "ws").unwrap());
        assert!(score("brownish · workspace switch", "ws").unwrap() > score("brownish", "ws").unwrap());
        assert!(score("Clipboard history", "clip").unwrap() > score("eclipse", "clip").unwrap());
    }

    #[test]
    fn a_run_of_text_beats_any_scatter() {
        let binds = vec![
            item("Super + 1", "Go to workspace 1 · switch desktop"),
            item("Super + Alt + V", "Clipboard history · paste copy"),
            item("Super + Q", "Close window · quit"),
        ];
        assert_eq!(names(&ranked(&binds, "paste", 0)), ["Super + Alt + V", "Super + 1"]);
        assert_eq!(names(&ranked(&binds, "", 0)), ["Super + 1", "Super + Alt + V", "Super + Q"]);
    }

    #[test]
    fn a_run_anywhere_drops_the_scatter() {
        let binds =
            vec![item("Super + Ctrl + L", "Shift column right · reorder tape"), item("Super + Alt + V", "Clipboard history · paste copy")];
        let tools = vec![item("scc", "count lines of code in a repo per language")];
        let all = || binds.iter().chain(&tools).map(shelf_hay);
        let min = floor(all(), "clip");
        assert_eq!(min, RUN);
        assert_eq!(names(&ranked(&binds, "clip", min)), ["Super + Alt + V"]);
        assert!(ranked(&tools, "clip", min).is_empty());
        assert_eq!(floor(all(), "ctrl"), RUN);
        // Nothing holds "cclr" as a run, so scattered matches still count.
        assert_eq!(floor(all(), "cclr"), 0);
        assert_eq!(floor(all(), ""), 0);
    }

    #[test]
    fn rank_keeps_ties_in_order() {
        let words = ["alpha one", "alpha two", "beta"];
        assert_eq!(rank(&words, "alpha", 0, |w| w.to_string()), [&"alpha one", &"alpha two"]);
    }

    #[test]
    fn tags_split_at_the_dot() {
        assert_eq!(split_tags("Clipboard history · paste copy yank"), ("Clipboard history", "paste copy yank"));
        assert_eq!(split_tags("Close window"), ("Close window", ""));
        assert_eq!(split_tags("Go to workspace 1 · switch · desktop"), ("Go to workspace 1", "switch · desktop"));
    }

    #[test]
    fn needle_longer_than_hay() {
        assert!(score("ab", "abc").is_none());
    }
}
