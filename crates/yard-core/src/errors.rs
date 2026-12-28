//! Finds the first real error in a log.

use regex::{Regex, RegexSet};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::OnceLock;

pub const MATCHERS: &[&str] = &["csharp", "rust", "go", "typescript", "gradle", "godot", "python", "generic"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ErrorHit {
    /// Index of the matching line within the lines searched.
    pub index: usize,
    pub text: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub col: Option<u32>,
    pub matcher: String,
}

struct Matcher {
    name: &'static str,
    re: Regex,
    /// A follow-up regex looked for in the next few lines to find a location.
    location: Option<Regex>,
}

struct Matchers {
    set: RegexSet,
    items: Vec<Matcher>,
    prefilter: Option<aho_corasick::packed::Searcher>,
}

#[inline]
fn starts_ci(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}

#[inline]
fn ends_ci(bytes: &[u8], suffix: &[u8]) -> bool {
    bytes.len() >= suffix.len() && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

#[inline]
fn is_error_candidate(line: &str, prefilter: Option<&aho_corasick::packed::Searcher>) -> bool {
    let b = line.as_bytes();
    let trimmed = if b.first().is_some_and(|&c| c >= 0x80) { line.trim_start().as_bytes() } else { line.trim_ascii_start().as_bytes() };
    if starts_ci(trimmed, b"error")
        || starts_ci(trimmed, b"fatal")
        || starts_ci(trimmed, b"npm ")
        || starts_ci(trimmed, b"yarn ")
        || starts_ci(trimmed, b"pnpm ")
        || (b.last().is_some_and(|c| c.eq_ignore_ascii_case(&b'd')) && ends_ci(b, b": command not found"))
    {
        return true;
    }
    match prefilter {
        Some(td) => td.find(b).is_some(),
        None => true,
    }
}

fn matchers() -> &'static Matchers {
    static M: OnceLock<Matchers> = OnceLock::new();
    M.get_or_init(|| {
        let specs: [(&'static str, &'static str, Option<&'static str>); 19] = [
            ("csharp", r"^\s*(?P<file>[^\s(][^(]*?)\((?P<line>\d+),(?P<col>\d+)\): error (?P<code>CS\d+):", None),
            ("csharp", r"^\s*(?:\S+ )?: ?error (?P<code>(CS|MSB|NU)\d+):", None),
            ("rust", r"^error(\[E\d+\])?: ", Some(r"^\s*--> (?P<file>[^:\s]+):(?P<line>\d+):(?P<col>\d+)")),
            ("go", r"^(?:\./)?(?P<file>[^\s:]+\.go):(?P<line>\d+):(?P<col>\d+): ", None),
            ("typescript", r"^(?P<file>[^\s(]+\.[cm]?tsx?)\((?P<line>\d+),(?P<col>\d+)\): error TS\d+", None),
            ("typescript", r"^(?P<file>\S+\.[cm]?tsx?):(?P<line>\d+):(?P<col>\d+) - error TS\d+", None),
            ("gradle", r"^e: (?:file://)?(?P<file>[^:\s]+\.kts?):(?P<line>\d+):(?P<col>\d+) ", None),
            ("gradle", r"^(?P<file>\S+\.java):(?P<line>\d+): error: ", None),
            ("gradle", r"^\* What went wrong:", None),
            ("gradle", r"^FAILURE: Build failed", None),
            ("godot", r"^(?:USER )?(?:SCRIPT )?ERROR: ", Some(r"at: .*\((?P<file>res://[^:)]+):(?P<line>\d+)\)")),
            ("godot", r"^(?:USER )?(?:SCRIPT )?ERROR: ", Some(r"^\s*at: .*\((?P<file>[^:()]+\.(?:gd|cs|cpp|h)):(?P<line>\d+)\)")),
            ("godot", r"^Parse Error: ", None),
            ("godot", r"^Unhandled [Ee]xception", None),
            ("python", r"^Traceback \(most recent call last\)", Some(r#"^\s*File "(?P<file>[^"]+)", line (?P<line>\d+)"#)),
            ("generic", r"(?i)^\s*(error|fatal)(\[[^\]]*\])?: ", None),
            ("generic", r"panicked at ", None),
            ("generic", r"(?i)^\s*(npm|yarn|pnpm) ERR!", None),
            ("generic", r"(?i): command not found$", None),
        ];
        let set = RegexSet::new(specs.iter().map(|(_, re, _)| *re)).unwrap();
        let items = specs
            .into_iter()
            .map(|(name, re, loc)| Matcher { name, re: Regex::new(re).unwrap(), location: loc.map(|l| Regex::new(l).unwrap()) })
            .collect();
        // Every non-(?i)-prefix/suffix built-in matcher contains at least one of these literals.
        let lits = ["error", ".go:", ".kt", "What went", "FAILURE:", "ERROR:", "Parse Error:", "Unhandled ", "Traceback (", "panicked at "];
        let prefilter = aho_corasick::packed::Config::new().builder().extend(lits).build();
        Matchers { set, items, prefilter }
    })
}

/// Searches `lines` top to bottom and returns the first one any enabled
/// matcher accepts. An empty `enabled` list means every built-in matcher.
pub fn find_first_error(lines: &[&str], enabled: &[String], custom: Option<&Regex>) -> Option<ErrorHit> {
    let ms = matchers();
    let mut enabled_mask: u32 = 0;
    if enabled.is_empty() {
        enabled_mask = (1u32 << ms.items.len()) - 1;
    } else {
        for (idx, m) in ms.items.iter().enumerate() {
            if enabled.iter().any(|e| e == m.name) {
                enabled_mask |= 1u32 << idx;
            }
        }
    }
    let pre = ms.prefilter.as_ref();
    for (i, raw) in lines.iter().enumerate() {
        let has_esc = memchr::memchr(0x1b, raw.as_bytes()).is_some();
        if custom.is_none() {
            if enabled_mask == 0 {
                return None;
            }
            if !has_esc && (raw.starts_with("=====") || !is_error_candidate(raw, pre)) {
                continue;
            }
        }
        let line = if has_esc { strip_ansi_cow(raw) } else { Cow::Borrowed(*raw) };
        if line.starts_with("=====") {
            continue;
        }
        if let Some(re) = custom {
            if let Some(c) = re.captures(&line) {
                return Some(hit(i, &line, &c, "custom"));
            }
        }
        if enabled_mask == 0 {
            continue;
        }
        if (has_esc || custom.is_some()) && !is_error_candidate(&line, pre) {
            continue;
        }
        let matches = ms.set.matches(&line);
        if !matches.matched_any() {
            continue;
        }
        let Some(idx) = matches.iter().find(|&idx| (enabled_mask & (1u32 << idx)) != 0) else {
            continue;
        };
        let m = &ms.items[idx];
        let Some(c) = m.re.captures(&line) else { continue };
        let mut h = hit(i, &line, &c, m.name);
        if h.file.is_none() {
            if let Some(loc) = &m.location {
                let look = if m.name == "python" { 40 } else { 6 };
                // Python tracebacks name the innermost frame last.
                let mut found = None;
                for next in lines.iter().skip(i + 1).take(look) {
                    let n = strip_ansi_cow(next);
                    if let Some(lc) = loc.captures(&n) {
                        found = Some((
                            lc.name("file").map(|f| f.as_str().to_string()),
                            lc.name("line").and_then(|l| l.as_str().parse().ok()),
                            lc.name("col").and_then(|l| l.as_str().parse().ok()),
                        ));
                        if m.name != "python" {
                            break;
                        }
                    }
                }
                if let Some((f, l, c)) = found {
                    h.file = f;
                    h.line = l;
                    h.col = c;
                }
            }
        }
        return Some(h);
    }
    None
}

fn hit(i: usize, line: &str, c: &regex::Captures, matcher: &str) -> ErrorHit {
    ErrorHit {
        index: i,
        text: line.trim_end().to_string(),
        file: c.name("file").map(|f| f.as_str().trim().to_string()),
        line: c.name("line").and_then(|l| l.as_str().parse().ok()),
        col: c.name("col").and_then(|l| l.as_str().parse().ok()),
        matcher: matcher.to_string(),
    }
}

/// Removes terminal color codes, which build tools print even into files.
/// Whether a run's trigger (`YARD_TRIGGER`) means nobody started it.
pub fn unattended_trigger(trigger: Option<&str>) -> bool {
    matches!(trigger, Some("schedule" | "timer"))
}

/// The secrets a `broker exec` refused for want of a grant, from the
/// `{"error":"no_grant","names":[...]}` line it prints: the last in `lines`.
pub fn broker_no_grant(lines: &[&str]) -> Option<Vec<String>> {
    lines.iter().rev().find_map(|l| {
        if !l.contains("no_grant") {
            return None;
        }
        let l = strip_ansi_cow(l);
        let at = l.find(r#"{"error":"no_grant""#)?;
        let v: serde_json::Value = serde_json::from_str(l[at..].trim()).ok()?;
        let names: Vec<String> = v.get("names")?.as_array()?.iter().filter_map(|n| Some(n.as_str()?.to_string())).collect();
        (!names.is_empty()).then_some(names)
    })
}

/// Removes ANSI CSI sequences, borrowing `s` directly when no ESC byte exists.
pub fn strip_ansi_cow(s: &str) -> Cow<'_, str> {
    let bytes = s.as_bytes();
    let Some(first) = memchr::memchr(0x1b, bytes) else {
        return Cow::Borrowed(s);
    };
    let mut out = String::with_capacity(s.len());
    out.push_str(&s[..first]);
    let mut i = first;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if b.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            let next = memchr::memchr(0x1b, &bytes[i..]).map_or(bytes.len(), |off| i + off);
            out.push_str(&s[i..next]);
            i = next;
        }
    }
    Cow::Owned(out)
}

pub fn strip_ansi(s: &str) -> String {
    strip_ansi_cow(s).into_owned()
}

/// The slice of a log that belongs to the newest attempt of a failing step:
/// everything after the last `===== step N/` marker (or `===== run` for the
/// run phase). Earlier retried attempts are not the error you care about.
pub fn failing_section<'a>(lines: &'a [&'a str], step: Option<usize>) -> (usize, &'a [&'a str]) {
    let marker = match step {
        Some(n) => format!("===== step {n}/"),
        None => "===== run".to_string(),
    };
    match lines.iter().rposition(|l| l.starts_with(&marker)) {
        Some(p) => (p, &lines[p..]),
        None => {
            // Fall back to the last run header, then the whole log.
            match lines.iter().rposition(|l| l.starts_with("===== switchyard")) {
                Some(p) => (p, &lines[p..]),
                None => (0, lines),
            }
        }
    }
}

/// The tests a failed run's log names as failed, in order, each once: libtest
/// (`test a::b ... FAILED`), unittest (`FAIL: test_x (mod.Class)`), pytest
/// (`FAILED tests/t.py::test_x`), go (`--- FAIL: TestX`), and failing that a
/// plain `FAIL: <what>` line (the Godot suites' own runners). History keeps
/// them on the run's record, so which tests ever fail outlives the logs: a
/// slow test that never has is a candidate for a nightly tier.
pub fn failed_tests(lines: &[&str]) -> Vec<String> {
    const MOST: usize = 50;
    struct FailRes {
        set: RegexSet,
        res: [Regex; 5],
        prefilter: Option<aho_corasick::packed::Searcher>,
    }
    static RES: OnceLock<FailRes> = OnceLock::new();
    let fr = RES.get_or_init(|| {
        let pats = [
            r"^test (\S+) \.\.\. FAILED\s*$",
            r"^(?:FAIL|ERROR): (\S+) \(([^)\s]+)\)",
            r"^FAILED (\S+::\S+)",
            r"^\s*--- FAIL: (\S+)",
            r"^\s*(?:FAIL|FAILED)[:\s]+(\S.*?)\s*$",
        ];
        let prefilter = aho_corasick::packed::Config::new().builder().extend(["FAIL", "ERROR:"]).build();
        FailRes { set: RegexSet::new(pats).unwrap(), res: pats.map(|p| Regex::new(p).unwrap()), prefilter }
    });
    let pre = fr.prefilter.as_ref();
    let mut out: Vec<String> = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    let mut plain_out: Vec<String> = vec![];
    let mut plain_seen: HashSet<String> = HashSet::new();
    fn truncate_160(t: &str) -> &str {
        if t.len() <= 160 {
            return t;
        }
        match t.char_indices().nth(160) {
            Some((idx, _)) => &t[..idx],
            None => t,
        }
    }
    fn push(out: &mut Vec<String>, seen: &mut HashSet<String>, t: &str) {
        if out.len() >= MOST {
            return;
        }
        let s = truncate_160(t);
        if seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    }
    for raw in lines {
        let has_esc = memchr::memchr(0x1b, raw.as_bytes()).is_some();
        if !has_esc && pre.is_some_and(|td| td.find(raw.as_bytes()).is_none()) {
            continue;
        }
        let l = if has_esc { strip_ansi_cow(raw) } else { Cow::Borrowed(*raw) };
        if has_esc && pre.is_some_and(|td| td.find(l.as_bytes()).is_none()) {
            continue;
        }
        let matches = fr.set.matches(&l);
        if !matches.matched_any() {
            continue;
        }
        if matches.matched(0) {
            if let Some(c) = fr.res[0].captures(&l) {
                push(&mut out, &mut seen, &c[1]);
                if out.len() >= MOST {
                    return out;
                }
            }
        } else if matches.matched(1) {
            if let Some(c) = fr.res[1].captures(&l) {
                // 3.11 and later name the test in the parentheses already.
                let (name, place) = (&c[1], &c[2]);
                let already = place.strip_suffix(name).is_some_and(|p| p.ends_with('.'));
                if already {
                    push(&mut out, &mut seen, place);
                } else {
                    let full = format!("{place}.{name}");
                    push(&mut out, &mut seen, &full);
                }
                if out.len() >= MOST {
                    return out;
                }
            }
        } else if matches.matched(2) {
            if let Some(c) = fr.res[2].captures(&l) {
                push(&mut out, &mut seen, &c[1]);
                if out.len() >= MOST {
                    return out;
                }
            }
        } else if matches.matched(3) {
            if let Some(c) = fr.res[3].captures(&l) {
                push(&mut out, &mut seen, &c[1]);
                if out.len() >= MOST {
                    return out;
                }
            }
        } else if out.is_empty() && plain_out.len() < MOST && matches.matched(4) {
            if let Some(c) = fr.res[4].captures(&l) {
                push(&mut plain_out, &mut plain_seen, &c[1]);
            }
        }
    }
    if out.is_empty() {
        plain_out
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(text: &str) -> Option<ErrorHit> {
        let lines: Vec<&str> = text.lines().collect();
        find_first_error(&lines, &[], None)
    }

    #[test]
    fn csharp() {
        let h = first(
            "  Restoring...\nScripts/Combat/HitResolver.cs(212,17): error CS0103: The name 'critRoll' does not exist\n    1 Error(s)",
        )
        .unwrap();
        assert_eq!(h.index, 1);
        assert_eq!(h.file.as_deref(), Some("Scripts/Combat/HitResolver.cs"));
        assert_eq!(h.line, Some(212));
        assert_eq!(h.col, Some(17));
        assert_eq!(h.matcher, "csharp");
    }

    #[test]
    fn msbuild_counts_are_not_errors() {
        assert!(first("    0 Warning(s)\n    1 Error(s)\nTime Elapsed 00:00:07.41").is_none());
    }

    #[test]
    fn rust_with_location() {
        let h = first("   Compiling x v0.1.0\nerror[E0425]: cannot find value `y` in this scope\n --> src/main.rs:4:13\n  |").unwrap();
        assert_eq!(h.file.as_deref(), Some("src/main.rs"));
        assert_eq!(h.line, Some(4));
        assert_eq!(h.matcher, "rust");
    }

    #[test]
    fn godot_location() {
        let h =
            first("Godot Engine v4.7\nSCRIPT ERROR: Invalid call. Nonexistent function 'foo'.\n   at: _ready (res://scripts/player.gd:42)")
                .unwrap();
        assert_eq!(h.file.as_deref(), Some("res://scripts/player.gd"));
        assert_eq!(h.line, Some(42));
    }

    #[test]
    fn go_ts_gradle_python() {
        assert_eq!(first("# pkg\n./main.go:10:2: undefined: foo").unwrap().line, Some(10));
        assert_eq!(first("src/a.ts(3,5): error TS2304: Cannot find name 'x'.").unwrap().file.as_deref(), Some("src/a.ts"));
        assert_eq!(first("e: file:///p/App.kt:12:5 Unresolved reference: foo").unwrap().file.as_deref(), Some("/p/App.kt"));
        let p =
            first("Traceback (most recent call last):\n  File \"a.py\", line 1, in <module>\n  File \"b.py\", line 9, in f\nValueError: x")
                .unwrap();
        assert_eq!(p.file.as_deref(), Some("b.py"));
        assert_eq!(p.line, Some(9));
    }

    #[test]
    fn generic_and_enabled_filter() {
        assert_eq!(first("ok\nerror: linker failed").unwrap().index, 1);
        assert_eq!(first("ok\n  fatal: not a git repository").unwrap().matcher, "generic");
        let lines = vec!["error: thing"];
        assert!(find_first_error(&lines, &["csharp".into()], None).is_none());
        let re = Regex::new("BOOM (?P<file>\\S+):(?P<line>\\d+)").unwrap();
        let lines = vec!["fine", "BOOM a.c:3"];
        let h = find_first_error(&lines, &["csharp".into()], Some(&re)).unwrap();
        assert_eq!(h.matcher, "custom");
        assert_eq!(h.line, Some(3));
    }

    #[test]
    fn ansi_and_markers() {
        assert_eq!(strip_ansi("\u{1b}[31merror\u{1b}[0m: x"), "error: x");
        assert!(first("===== exit 1 · error: stopped =====").is_none());
    }

    #[test]
    fn newest_attempt_only() {
        let log = "===== step 2/2: import =====\nERROR: crash\n===== step 2/2: import (try 2 of 3) =====\nerror: real";
        let lines: Vec<&str> = log.lines().collect();
        let (off, sec) = failing_section(&lines, Some(2));
        assert_eq!(off, 2);
        let h = find_first_error(sec, &[], None).unwrap();
        assert_eq!(h.text, "error: real");
    }

    #[test]
    fn broker_refusal() {
        let log = [
            "fetching",
            "\x1b[31m{\"error\":\"no_grant\",\"names\":[\"NAS_ROOT_SSH_KEY\",\"X\"],\"ask_human\":\"broker grant NAS_ROOT_SSH_KEY X --for 1h\"}\x1b[0m",
            "error: could not reach rime",
        ];
        assert_eq!(broker_no_grant(&log), Some(vec!["NAS_ROOT_SSH_KEY".to_string(), "X".to_string()]));
        assert_eq!(broker_no_grant(&["{\"error\":\"denied\",\"names\":[\"X\"]}", "no_grant"]), None);
        assert!(unattended_trigger(Some("schedule")) && unattended_trigger(Some("timer")));
        assert!(!unattended_trigger(Some("manual")) && !unattended_trigger(None));
    }

    #[test]
    fn failed_tests_are_named_by_each_runner_once() {
        let log = [
            "test walk::boot::tests::c64 ... FAILED",
            "test walk::ok ... ok",
            "test walk::boot::tests::c64 ... FAILED",
            "FAIL: test_a (tests.test_app.AppTest)",
            "ERROR: test_b (tests.test_app.AppTest.test_b)",
            "FAILED tests/test_x.py::test_y - AssertionError: no",
            "    --- FAIL: TestPick (0.00s)",
            "FAIL: something plain",
        ];
        assert_eq!(
            failed_tests(&log),
            vec![
                "walk::boot::tests::c64",
                "tests.test_app.AppTest.test_a",
                "tests.test_app.AppTest.test_b",
                "tests/test_x.py::test_y",
                "TestPick",
            ]
        );
        // A runner of its own: its FAIL lines are the names.
        assert_eq!(failed_tests(&["ok: fine", "FAIL: the card has a Use now button", "1 failures"]), vec!["the card has a Use now button"]);
        assert!(failed_tests(&["all good"]).is_empty());
    }

    #[test]
    fn prefilter_handles_odd_casing_and_ansi() {
        assert_eq!(first("ok\neRRor: boom").unwrap().matcher, "generic");
        assert_eq!(first("ok\n  FaTaL[x]: bad").unwrap().matcher, "generic");
        assert_eq!(first("ok\n  nPm ERR! fail").unwrap().matcher, "generic");
        assert_eq!(first("ok\nsh: foo: CoMmAnD nOt FoUnD").unwrap().matcher, "generic");
        let wrapped = first("\x1b[31me\x1b[0mrror: wrapped").unwrap();
        assert_eq!((wrapped.matcher.as_str(), wrapped.text.as_str()), ("rust", "error: wrapped"));
        assert_eq!(first("ok\nsh: x: command not found\x1b[0m").unwrap().matcher, "generic");
        assert_eq!(failed_tests(&["\x1b[31mFA\x1b[0mIL: ansi split"]), vec!["ansi split"]);
    }
}
