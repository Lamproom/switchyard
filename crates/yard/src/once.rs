//! `yard exec --once`: a command that already passed on exactly these files
//! is not run again. A check run by hand (or by an agent) and then by the
//! pre-push hook on the same tree ran twice for nothing: liner-notes spent
//! 2.9 hours that way in six weeks of 2026.
//!
//! The tree is git's: the working tree as `git add -A` would stage it
//! (uncommitted and untracked files included, ignored ones not), written to a
//! throwaway index so the real one is left alone. A pass is kept by folder,
//! command and tree in `passed.json` in the state directory. Outside a git
//! repository `--once` changes nothing. What is in the environment is not part
//! of the key: a check that reads a variable to decide what to test should
//! take it as an argument (`make check PY=python3.11`).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const KEEP: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Passed {
    pub dir: String,
    pub argv: Vec<String>,
    pub tree: String,
    pub at: f64,
}

fn store() -> PathBuf {
    yard_core::paths::state_dir().join("passed.json")
}

fn load(path: &Path) -> Vec<Passed> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// When `argv` last passed in `dir` on `tree`, if it did.
pub fn passed_at(dir: &str, argv: &[String], tree: &str) -> Option<f64> {
    find(&load(&store()), dir, argv, tree)
}

fn find(all: &[Passed], dir: &str, argv: &[String], tree: &str) -> Option<f64> {
    all.iter().rev().find(|p| p.dir == dir && p.argv == argv && p.tree == tree).map(|p| p.at)
}

/// Keeps that `argv` passed in `dir` on `tree`, newest last.
pub fn record(dir: &str, argv: &[String], tree: &str, at: f64) {
    let path = store();
    let mut all = load(&path);
    add(&mut all, Passed { dir: dir.into(), argv: argv.to_vec(), tree: tree.into(), at });
    if let Ok(b) = serde_json::to_vec(&all) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, b).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn add(all: &mut Vec<Passed>, p: Passed) {
    all.retain(|q| !(q.dir == p.dir && q.argv == p.argv && q.tree == p.tree));
    all.push(p);
    if all.len() > KEEP {
        let drop = all.len() - KEEP;
        all.drain(..drop);
    }
}

fn git(dir: &Path, index: Option<&Path>, args: &[&str]) -> Option<String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(args).stdin(Stdio::null()).stderr(Stdio::null());
    if let Some(i) = index {
        c.env("GIT_INDEX_FILE", i);
    }
    let out = c.output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The git tree of `dir`'s working tree as it stands, or None outside a
/// repository (or when git cannot say).
pub fn tree(dir: &Path) -> Option<String> {
    let top = PathBuf::from(git(dir, None, &["rev-parse", "--show-toplevel"])?);
    let index = git(&top, None, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let tmp = std::env::temp_dir().join(format!("yard-once-{}.index", std::process::id()));
    // Starting from the real index keeps git's stat cache: only changed files
    // are read again. A repository with no commits yet has none.
    if std::fs::copy(&index, &tmp).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    let tree = git(&top, Some(&tmp), &["add", "-A"]).and_then(|_| git(&top, Some(&tmp), &["write-tree"]));
    let _ = std::fs::remove_file(&tmp);
    tree.filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(dir: &str, tree: &str, at: f64) -> Passed {
        Passed { dir: dir.into(), argv: vec!["make".into(), "check".into()], tree: tree.into(), at }
    }

    #[test]
    fn a_pass_is_found_by_folder_command_and_tree_only() {
        let mut all = vec![];
        add(&mut all, p("/r", "t1", 1.0));
        let argv = vec!["make".to_string(), "check".to_string()];
        assert_eq!(find(&all, "/r", &argv, "t1"), Some(1.0));
        assert_eq!(find(&all, "/r", &argv, "t2"), None);
        assert_eq!(find(&all, "/other", &argv, "t1"), None);
        assert_eq!(find(&all, "/r", &["make".to_string(), "test".to_string()], "t1"), None);
        add(&mut all, p("/r", "t1", 5.0));
        assert_eq!((all.len(), find(&all, "/r", &argv, "t1")), (1, Some(5.0)));
    }

    #[test]
    fn only_the_newest_passes_are_kept() {
        let mut all = vec![];
        for i in 0..(KEEP + 3) {
            add(&mut all, p("/r", &format!("t{i}"), i as f64));
        }
        assert_eq!(all.len(), KEEP);
        assert_eq!(all[0].tree, "t3");
    }
}
