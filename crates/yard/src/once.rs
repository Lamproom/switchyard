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
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let lock_path = path.with_extension("json.lock");
    let lock = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&lock_path).ok();
    let _guard = lock.as_ref().and_then(|f| f.lock().ok());
    let mut all = load(&path);
    add(&mut all, Passed { dir: dir.into(), argv: argv.to_vec(), tree: tree.into(), at });
    if let Ok(b) = serde_json::to_vec(&all) {
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, b).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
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

fn git_raw_opts(dir: &Path, index: Option<&Path>, no_locks: bool, args: &[&str]) -> Option<String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(args).stdin(Stdio::null()).stderr(Stdio::null());
    if let Some(i) = index {
        c.env("GIT_INDEX_FILE", i);
    }
    if no_locks {
        c.env("GIT_OPTIONAL_LOCKS", "0");
    }
    let out = c.output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string())
}

fn git_raw(dir: &Path, index: Option<&Path>, args: &[&str]) -> Option<String> {
    git_raw_opts(dir, index, false, args)
}

fn git(dir: &Path, index: Option<&Path>, args: &[&str]) -> Option<String> {
    git_raw(dir, index, args).map(|s| s.trim().to_string())
}

fn unique_tmp_index() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!("yard-once-{}-{}.index", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)))
}

/// Copies git's index with its time. Git reads a file again when it is no
/// older than the index, which is how it sees an edit of the same size made in
/// the second of the last `git add` or commit; a copy with a time of its own
/// is newer than that edit and hides it.
fn copy_index(from: &Path, to: &Path) -> std::io::Result<()> {
    // Read before the copy: if git replaces the index in between, a time that
    // is too old only makes it read more files.
    let at = std::fs::metadata(from)?.modified()?;
    std::fs::copy(from, to)?;
    std::fs::OpenOptions::new().write(true).open(to)?.set_modified(at)
}

/// Whether a line of `git status --porcelain=v2` is a submodule with changes
/// of its own: the tree holds only its commit, so it cannot tell them apart.
fn dirty_submodule(line: &str) -> bool {
    let mut words = line.split(' ');
    let changed = matches!(words.next(), Some("1" | "2" | "u"));
    let sub = words.nth(1).unwrap_or_default();
    changed && sub.starts_with('S') && (sub.contains('M') || sub.contains('U'))
}

/// The git tree of `dir`'s working tree as it stands, or None outside a
/// repository, with changes inside a submodule, or when git cannot say.
pub fn tree(dir: &Path) -> Option<String> {
    let (top, gitdir, _commondir) = crate::sys::git_root_dirs_fast(dir).or_else(|| {
        let top = PathBuf::from(git(dir, None, &["rev-parse", "--show-toplevel"])?);
        let (g, c) = crate::sys::resolve_git_dirs(&top)?;
        Some((top, g, c))
    })?;
    let index = gitdir.join("index");
    let tmp = unique_tmp_index();
    let tmp_lock = PathBuf::from(format!("{}.lock", tmp.display()));
    // Starting from a copy of the real index keeps git's stat cache without
    // touching or locking the real index. A repository with no commits yet has none.
    if copy_index(&index, &tmp).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    // Run `git status` (no optional locks) alongside `git add -A` on the temp
    // index so dirty trees don't pay `status` serially before `add -A`, while
    // clean trees still return early once `HEAD^{tree}` resolves.
    let mut add_child = Command::new("git")
        .arg("-C")
        .arg(&top)
        .args(["add", "-A"])
        .env("GIT_INDEX_FILE", &tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok();
    if let Some(st) = git_raw_opts(&top, None, true, &["status", "--porcelain=v2", "--untracked-files=normal", "--ignore-submodules=none"])
    {
        if st.lines().any(dirty_submodule) {
            if let Some(mut ch) = add_child.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(&tmp_lock);
            return None;
        }
        if st.is_empty() {
            if let Some(t) = git(&top, None, &["rev-parse", "HEAD^{tree}"]).filter(|t| !t.is_empty()) {
                if let Some(mut ch) = add_child.take() {
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::remove_file(&tmp_lock);
                return Some(t);
            }
        }
    }
    let added = match add_child {
        Some(mut ch) => ch.wait().is_ok_and(|s| s.success()),
        None => false,
    };
    let tree = if added { git(&top, Some(&tmp), &["write-tree"]) } else { None };
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&tmp_lock);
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
    fn a_submodule_with_changes_of_its_own_is_told_apart() {
        let at = "160000 160000 160000 abc abc lib";
        assert!(dirty_submodule(&format!("1 .M S.M. {at}")));
        assert!(dirty_submodule(&format!("1 .M S..U {at}")));
        assert!(!dirty_submodule(&format!("1 .M SC.. {at}")), "another commit is in the tree");
        assert!(!dirty_submodule("1 .M N... 100644 100644 100644 abc abc SUM"));
        assert!(!dirty_submodule("? S.M."));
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

    #[test]
    fn tree_handles_clean_unstaged_and_staged_states() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("yard-once-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let s = Command::new("git").arg("-C").arg(&dir).args(args).status().unwrap();
            assert!(s.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "init"]);

        let clean = tree(&dir).unwrap();
        assert_eq!(clean, git(&dir, None, &["rev-parse", "HEAD^{tree}"]).unwrap());

        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        let unstaged = tree(&dir).unwrap();
        assert_ne!(unstaged, clean, "unstaged edit must not return HEAD tree");

        run(&["add", "a.txt"]);
        let staged = tree(&dir).unwrap();
        assert_eq!(staged, unstaged);
        assert_eq!(staged, git(&dir, None, &["write-tree"]).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_edit_in_the_second_of_the_commit_is_seen() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("yard-once-racy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let s = Command::new("git").arg("-C").arg(&dir).args(args).status().unwrap();
            assert!(s.success(), "git {args:?} failed");
        };
        // The file, the index and the edit all carry one second, long past.
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let at_then = |p: &Path| std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(then).unwrap();
        let file = dir.join("a.txt");
        run(&["init", "-q"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "core.trustctime", "false"]);
        std::fs::write(&file, "0.17.1\n").unwrap();
        at_then(&file);
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "init"]);
        at_then(&dir.join(".git").join("index"));
        let clean = tree(&dir).unwrap();

        std::fs::write(&file, "0.17.2\n").unwrap();
        at_then(&file);
        assert_ne!(tree(&dir).unwrap(), clean);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
