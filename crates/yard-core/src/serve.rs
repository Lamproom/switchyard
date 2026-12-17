//! Execs sent to a peer: what travels over the attended link when a place is
//! another machine's Switchyard. See "A run on a place" in docs/design.md.
//!
//! The tree goes first, as verbs `yard link --attended` answers itself (it
//! writes the files under the peer's `[serve].work`): [`LinkVerb::ServeStage`]
//! lists every file, the answer names the ones the peer lacks, those follow
//! as [`LinkVerb::ServePut`] lines, and [`LinkVerb::ServeStaged`] closes the
//! stage. Then the daemon there takes the job ([`ServeJob`], through
//! `serve_exec`), and the requester asks after it (`serve_poll`) for its log
//! and its end. Its outputs wait on the peer until [`LinkVerb::ServeCollect`]
//! brings them back, and [`LinkVerb::ServeRelease`] lets them go.

use serde::{Deserialize, Serialize};

/// The most raw bytes in one line of file data.
pub const CHUNK: usize = 192 * 1024;

/// One file of a tree: its path from the stage (`src/...` or
/// `also/<name>/...`), and what tells a copy there is the same (size and
/// modification time, as rsync's quick check). A symbolic link carries its
/// target and no data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    /// Nanoseconds since 1970.
    pub mtime: i64,
    /// Unix permission bits.
    pub mode: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// What the link answers itself, before anything reaches the daemon.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum LinkVerb {
    /// Opens a stage for a tree. `key` names the directory it comes from, so
    /// a file the last tree from there has (same size and time) is linked to
    /// rather than sent. Answered with the stage and `want`: which of
    /// `files` to send.
    ServeStage { key: String, files: Vec<FileEntry> },
    /// A piece of one file; no answer. A failure is kept for `serve_staged`.
    ServePut {
        stage: String,
        path: String,
        /// Base64.
        data: String,
        /// Its last piece.
        #[serde(default)]
        end: bool,
    },
    /// The tree is all there: answered ok, or with the first thing that
    /// went wrong.
    ServeStaged { stage: String },
    /// Sends back what a run left under `rel` (its directory in the tree) at
    /// `outputs`: [`Chunk`] lines, then the answer.
    ServeCollect { stage: String, rel: String, outputs: Vec<String> },
    /// The requester has what it needs: the stage may go.
    ServeRelease { stage: String },
}

impl LinkVerb {
    pub fn decode(line: &str) -> Option<LinkVerb> {
        line.starts_with("{\"cmd\":\"serve_").then(|| serde_json::from_str(line).ok()).flatten()
    }
}

/// A piece of a file coming back from `serve_collect`, on a line of its own
/// as `{"file":{...}}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Chunk {
    /// From the run's directory.
    pub path: String,
    pub data: String,
    pub end: bool,
    pub mode: u32,
    pub mtime: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// An empty folder.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ChunkLine {
    pub file: Chunk,
}

/// An exec another machine sends: the tree is already staged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ServeJob {
    pub stage: String,
    /// The machine it comes from, and the place's name there (`YARD_PLACE`).
    pub from: String,
    pub place: String,
    /// The requester's own run, so its board can find this one's load.
    pub from_owner: String,
    pub from_run: u64,
    pub repo: String,
    pub argv: Vec<String>,
    /// What the container gets, already only what `[remote].env` lets go.
    pub env: std::collections::BTreeMap<String, String>,
    /// The cap, in bytes.
    pub mem: u64,
    /// The Dockerfile from the tree's root, and the tag it builds.
    pub image: String,
    pub tag: String,
    /// The exec's directory in the tree, '/'-separated.
    pub rel: String,
    pub outputs: Vec<String>,
    pub caches: Vec<String>,
    pub cache_key: String,
    pub also: Vec<String>,
    /// Volume names, which the peer maps itself.
    pub volumes: Vec<String>,
    pub gpu: bool,
}

/// How a served run stands, answered to `serve_poll`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ServedPoll {
    /// "queued", "waiting", "building", or "done".
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Its log from the offset asked for (base64), and where that leaves off.
    pub log: String,
    pub offset: u64,
    /// Set once it ended and its log is all read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<ServedEnd>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ServedEnd {
    pub code: i32,
    pub oom: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A stage's name: what the peer makes, letters and digits.
pub fn stage_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// A path that stays inside where it is read from: relative, no `..`, no
/// empty or `.` parts, no backslashes.
pub fn rel_ok(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains('\\')
        && !p.contains('\0')
        && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn unb64(text: &str) -> Option<Vec<u8>> {
    let val = |b: u8| -> Option<u32> {
        Some(match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for q in bytes.chunks(4) {
        let pad = q.iter().rev().take_while(|b| **b == b'=').count();
        if pad > 2 {
            return None;
        }
        let mut n = 0u32;
        for (i, b) in q.iter().enumerate() {
            let v = if i >= 4 - pad { 0 } else { val(*b)? };
            n |= v << (18 - 6 * i);
        }
        let got = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&got[..3 - pad]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_goes_both_ways() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            assert_eq!(unb64(&b64(s.as_bytes())).unwrap(), s.as_bytes());
        }
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
        assert_eq!(b64(b"fo"), "Zm8=");
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(unb64(&b64(&all)).unwrap(), all);
        assert!(unb64("abc").is_none() && unb64("a===").is_none() && unb64("ab!=").is_none());
    }

    #[test]
    fn paths_and_stages_stay_inside() {
        assert!(rel_ok("src/a/b.txt") && rel_ok("also/db/x"));
        for bad in ["", "/etc", "a/../b", "a//b", "./a", "a\\b", ".."] {
            assert!(!rel_ok(bad), "{bad}");
        }
        assert!(stage_ok("1765900000-ab12") && !stage_ok("../x") && !stage_ok(""));
    }

    #[test]
    fn link_verbs_are_told_from_requests() {
        let v = LinkVerb::ServeStaged { stage: "s1".into() };
        let line = serde_json::to_string(&v).unwrap();
        assert_eq!(LinkVerb::decode(&line), Some(v));
        assert_eq!(LinkVerb::decode(r#"{"cmd":"ping"}"#), None);
        assert_eq!(LinkVerb::decode(r#"{"cmd":"serve_exec","job":{}}"#), None);
    }
}
