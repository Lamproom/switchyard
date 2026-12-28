//! Reads repos for the Inspection tab: cheap status on a timer, history when
//! HEAD moves, and the two clean-up actions. Everything here runs on worker
//! threads; the event loop only receives the results.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use yard_core::inspect::{self, ActionKind, InspectionConfig, Output, Signals, Status, Worktree};

/// A git command that cannot run code from the repo's config and takes no
/// optional locks, so a scan never gets in the way of the user's own git.
fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(dir)
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotepath=false", "-c", "color.ui=false"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    c
}

fn out(mut c: Command) -> Option<String> {
    let o = c.output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).to_string())
}

fn ok(mut c: Command) -> bool {
    c.stdout(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn times(text: &str) -> Vec<f64> {
    text.lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// Lowers this thread's priority, so git and the size walk only get CPU
/// nobody else wants. Children inherit it. Linux treats nice as per thread;
/// elsewhere this would lower the whole daemon, so it is Linux only.
pub fn lower_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

/// The repo rows: every repo under `roots`, with worktrees folded into their
/// repo. A worktree whose repo is not under `roots` is a row of its own.
pub fn repo_dirs(cfg: &InspectionConfig) -> Vec<PathBuf> {
    let found = cfg.candidate_dirs();
    // Git records a worktree's repo by its real path (macOS /private/var,
    // Windows long names), so compare real paths on both sides.
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let set: HashSet<PathBuf> = found.iter().map(|p| real(p)).collect();
    found
        .into_iter()
        .filter(|d| {
            let g = d.join(".git");
            if g.is_dir() {
                return true;
            }
            // A worktree's .git is a file: "gitdir: <repo>/.git/worktrees/<name>".
            let main = std::fs::read_to_string(&g).ok().and_then(|t| {
                let p = PathBuf::from(t.trim().strip_prefix("gitdir:")?.trim());
                let p = if p.is_relative() { d.join(p) } else { p };
                p.parent()?.parent()?.parent().map(Path::to_path_buf)
            });
            !main.is_some_and(|m| set.contains(&real(&m)))
        })
        .collect()
}

fn strip_config_comment(s: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, b) in s.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_quotes => escaped = true,
            b'"' => in_quotes = !in_quotes,
            b'#' | b';' if !in_quotes => return &s[..i],
            _ => {}
        }
    }
    s
}

fn unquote_config_val(s: &str) -> String {
    let s = strip_config_comment(s).trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        s.to_string()
    }
}

fn has_config_include(text: &str) -> bool {
    text.lines().any(|line| {
        let t = line.trim_start();
        t.strip_prefix('[').map(str::trim_start).and_then(|s| s.get(..7)).is_some_and(|p| p.eq_ignore_ascii_case("include"))
    })
}

fn read_git_config_remotes(commondir: &Path) -> Option<(Option<String>, bool)> {
    let text = std::fs::read_to_string(commondir.join("config")).ok()?;
    if has_config_include(&text) {
        return None;
    }
    let mut in_origin = false;
    let mut has_remotes = false;
    let mut origin_url = None;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            if let Some(end) = t.find(']') {
                let hdr = t[1..end].trim();
                let in_remote = hdr.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("remote "));
                in_origin = in_remote && hdr[7..].trim() == "\"origin\"";
                if in_remote {
                    has_remotes = true;
                }
                continue;
            }
        }
        if in_origin {
            if let Some((k, v)) = t.split_once('=') {
                if k.trim().eq_ignore_ascii_case("url") {
                    let val = unquote_config_val(v);
                    if !val.is_empty() {
                        origin_url = Some(val);
                    }
                }
            }
        }
    }
    Some((origin_url, has_remotes))
}

fn default_branch_fast(gitdir: &Path, commondir: &Path) -> Option<String> {
    let sym = std::fs::read_to_string(commondir.join("refs/remotes/origin/HEAD")).ok();
    if let Some(s) = sym {
        if let Some(target) = s.trim().strip_prefix("ref:") {
            let target = target.trim();
            if let Some(short) = target.strip_prefix("refs/remotes/") {
                if !short.is_empty() {
                    return Some(short.to_string());
                }
            }
        }
    }
    let ref_exists = |r: &str| {
        commondir.join(r).is_file() || (gitdir != commondir && gitdir.join(r).is_file()) || crate::sys::packed_ref(commondir, r).is_some()
    };
    for r in ["refs/remotes/origin/main", "refs/remotes/origin/master", "refs/heads/main", "refs/heads/master"] {
        if ref_exists(r) {
            return Some(r.trim_start_matches("refs/remotes/").trim_start_matches("refs/heads/").to_string());
        }
    }
    None
}

fn default_branch(dir: &Path, git_dirs: Option<&(PathBuf, PathBuf)>) -> Option<String> {
    if let Some((g, c)) = git_dirs {
        if let Some(b) = default_branch_fast(g, c) {
            return Some(b);
        }
    }
    let mut c = git(dir);
    c.args(["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]);
    if let Some(r) = out(c).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return Some(r);
    }
    for r in ["refs/remotes/origin/main", "refs/remotes/origin/master", "refs/heads/main", "refs/heads/master"] {
        let mut c = git(dir);
        c.args(["rev-parse", "--verify", "--quiet", r]);
        if ok(c) {
            return Some(r.trim_start_matches("refs/remotes/").trim_start_matches("refs/heads/").to_string());
        }
    }
    None
}

fn is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
    let mut c = git(dir);
    c.args(["merge-base", "--is-ancestor", a, b]);
    ok(c)
}

fn dirty_count(dir: &Path) -> u32 {
    let mut c = git(dir);
    c.args(["status", "--porcelain=v2", "--untracked-files=normal"]);
    out(c).map(|t| t.lines().filter(|l| !l.starts_with('#')).count() as u32).unwrap_or(0)
}

fn last_commit(dir: &Path) -> Option<f64> {
    let mut c = git(dir);
    c.args(["log", "-1", "--format=%ct", "HEAD"]);
    out(c).and_then(|t| t.trim().parse().ok())
}

fn mtime(p: &Path) -> Option<f64> {
    let m = std::fs::symlink_metadata(p).ok()?.modified().ok()?;
    m.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

/// Reads a repo's state. `None` when git cannot read it at all.
/// Folders the OS empties on its own: a worktree here can lose its
/// uncommitted work without anyone deleting it.
fn temp_roots() -> &'static [PathBuf] {
    static ROOTS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut v = vec![std::env::temp_dir()];
        if cfg!(unix) {
            v.push(PathBuf::from("/tmp"));
            v.push(PathBuf::from("/var/tmp"));
        }
        let mut v: Vec<PathBuf> = v.into_iter().filter_map(|p| p.canonicalize().ok()).collect();
        v.sort();
        v.dedup();
        v
    })
}

fn stat_stamp(p: &Path) -> (u64, u128, u64) {
    let Ok(m) = std::fs::metadata(p) else { return (0, 0, 0) };
    let len = m.len();
    let mt = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        m.ino()
    };
    #[cfg(not(unix))]
    let ino = 0;
    (len, mt, ino)
}

fn push_tree_fp(root: &Path, fp: &mut Vec<(PathBuf, u64, u128, u64)>, budget: &mut usize) -> bool {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            let p = e.path();
            if e.file_type().is_ok_and(|ft| ft.is_dir()) {
                fp.push((p.clone(), 0, 0, stat_stamp(&p).2));
                stack.push(p);
            } else {
                let (len, mt, ino) = stat_stamp(&p);
                fp.push((p, len, mt, ino));
            }
        }
    }
    true
}

fn ref_fingerprint(gitdir: &Path, commondir: &Path) -> Option<Vec<(PathBuf, u64, u128, u64)>> {
    if commondir.join("reftable").exists() {
        return None;
    }
    if let Ok(cfg) = std::fs::read_to_string(commondir.join("config")) {
        if has_config_include(&cfg) {
            return None;
        }
    }
    let mut fp = Vec::with_capacity(32);
    for p in [gitdir.join("HEAD"), commondir.join("packed-refs"), commondir.join("config")] {
        let (len, mt, ino) = stat_stamp(&p);
        fp.push((p, len, mt, ino));
    }
    let mut budget = 1024;
    if !push_tree_fp(&commondir.join("refs/heads"), &mut fp, &mut budget)
        || !push_tree_fp(&commondir.join("refs/remotes"), &mut fp, &mut budget)
    {
        return None;
    }
    let wt_dir = commondir.join("worktrees");
    if let Ok(rd) = std::fs::read_dir(&wt_dir) {
        for e in rd.flatten() {
            if budget == 0 {
                return None;
            }
            budget -= 1;
            let head = e.path().join("HEAD");
            let (len, mt, ino) = stat_stamp(&head);
            fp.push((head, len, mt, ino));
        }
    }
    fp.sort();
    Some(fp)
}

#[derive(Clone)]
struct RefCacheEntry {
    fp: Vec<(PathBuf, u64, u128, u64)>,
    head: Option<String>,
    branch: String,
    remote_url: Option<String>,
    has_remotes: bool,
    unpushed: u32,
    unpushed_oldest: Option<f64>,
    default_branch: Option<String>,
    merged_branches: Vec<String>,
    last_commit: Option<f64>,
}

fn ref_cache() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, RefCacheEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, RefCacheEntry>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn has_stash_ref(gitdir: &Path, commondir: &Path) -> bool {
    commondir.join("refs/stash").exists()
        || (gitdir != commondir && gitdir.join("refs/stash").exists())
        || crate::sys::packed_ref(commondir, "refs/stash").is_some()
}

fn has_linked_worktrees(commondir: &Path) -> bool {
    std::fs::read_dir(commondir.join("worktrees")).is_ok_and(|mut rd| rd.next().is_some())
}

pub fn status(dir: &Path) -> Option<Status> {
    let mut c = git(dir);
    c.args(["status", "--porcelain=v2", "--branch", "--untracked-files=normal"]);
    let lines = inspect::parse_status(&out(c)?);
    let dirty_oldest = lines
        .paths
        .iter()
        .take(400)
        .filter_map(|p| mtime(&dir.join(p.trim_end_matches('/'))))
        .fold(None, |a: Option<f64>, t| Some(a.map_or(t, |a| a.min(t))));

    let git_dirs = crate::sys::resolve_git_dirs(dir);
    let fp = git_dirs.as_ref().and_then(|(g, c)| ref_fingerprint(g, c));
    let cached = fp.as_ref().and_then(|cur_fp| {
        ref_cache()
            .lock()
            .ok()
            .and_then(|m| m.get(dir).filter(|e| e.fp == *cur_fp && e.head == lines.head && e.branch == lines.branch).cloned())
    });

    let (remote_url, has_remotes, unpushed, unpushed_oldest, default, merged_branches, repo_last_commit) = if let Some(e) = cached {
        (e.remote_url, e.has_remotes, e.unpushed, e.unpushed_oldest, e.default_branch, e.merged_branches, e.last_commit)
    } else {
        let mut all_git_ok = true;
        let (remote_url, has_remotes) = git_dirs.as_ref().and_then(|(_, c)| read_git_config_remotes(c)).unwrap_or_else(|| {
            let mut c = git(dir);
            c.args(["config", "--get", "remote.origin.url"]);
            let remote_url = out(c).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            let mut c = git(dir);
            c.arg("remote");
            let rem_out = out(c);
            if rem_out.is_none() {
                all_git_ok = false;
            }
            let has_remotes = rem_out.is_some_and(|s| !s.trim().is_empty());
            (remote_url, has_remotes)
        });

        let (mut unpushed, mut unpushed_oldest) = (0, None);
        if has_remotes {
            let mut c = git(dir);
            c.args(["log", "--branches", "--not", "--remotes", "--format=%ct"]);
            let t = match out(c) {
                Some(t) => times(&t),
                None => {
                    all_git_ok = false;
                    vec![]
                }
            };
            unpushed = t.len() as u32;
            unpushed_oldest = t.iter().copied().fold(None, |a: Option<f64>, t| Some(a.map_or(t, |a| a.min(t))));
        }

        let default = default_branch(dir, git_dirs.as_ref());
        let mut merged_branches = vec![];
        if let Some(d) = &default {
            let short = d.rsplit('/').next().unwrap_or(d).to_string();
            let mut c = git(dir);
            c.args(["for-each-ref", "--merged", d, "--format=%(refname:short)%09%(worktreepath)", "refs/heads"]);
            let refs_out = match out(c) {
                Some(s) => s,
                None => {
                    all_git_ok = false;
                    String::new()
                }
            };
            for l in refs_out.lines() {
                let mut f = l.splitn(2, '\t');
                let (Some(name), wt) = (f.next(), f.next().unwrap_or("")) else { continue };
                if name.is_empty() || name == short || !wt.trim().is_empty() || name == lines.branch {
                    continue;
                }
                merged_branches.push(name.to_string());
            }
        }
        let repo_last_commit = last_commit(dir);
        if repo_last_commit.is_none() && lines.head.is_some() {
            all_git_ok = false;
        }
        if all_git_ok {
            if let (Some(fp), Ok(mut m)) = (fp, ref_cache().lock()) {
                m.insert(
                    dir.to_path_buf(),
                    RefCacheEntry {
                        fp,
                        head: lines.head.clone(),
                        branch: lines.branch.clone(),
                        remote_url: remote_url.clone(),
                        has_remotes,
                        unpushed,
                        unpushed_oldest,
                        default_branch: default.clone(),
                        merged_branches: merged_branches.clone(),
                        last_commit: repo_last_commit,
                    },
                );
            }
        }
        (remote_url, has_remotes, unpushed, unpushed_oldest, default, merged_branches, repo_last_commit)
    };

    let stashes = if git_dirs.as_ref().is_none_or(|(g, c)| has_stash_ref(g, c)) {
        let mut c = git(dir);
        c.args(["stash", "list", "--format=%ct"]);
        out(c).map(|t| times(&t)).unwrap_or_default()
    } else {
        vec![]
    };

    let mut worktrees = vec![];
    if git_dirs.as_ref().is_none_or(|(_, c)| has_linked_worktrees(c)) {
        let mut c = git(dir);
        c.args(["worktree", "list", "--porcelain"]);
        let canon = dir.canonicalize().unwrap_or(dir.to_path_buf());
        let temps = temp_roots();
        let in_temp = |p: &Path| temps.iter().any(|t| p.starts_with(t));
        let repo_in_temp = in_temp(&canon);
        for w in out(c).map(|t| inspect::parse_worktrees(&t)).unwrap_or_default() {
            let p = PathBuf::from(&w.path);
            if w.bare || p.canonicalize().unwrap_or(p.clone()) == canon || !p.exists() {
                continue;
            }
            let merged = match (&w.branch, &default) {
                (Some(b), Some(d)) => is_ancestor(dir, &format!("refs/heads/{b}"), d),
                _ => false,
            };
            let temp = !repo_in_temp && in_temp(&p.canonicalize().unwrap_or(p.clone()));
            worktrees.push(Worktree {
                path: w.path.clone(),
                branch: w.branch.clone(),
                dirty: dirty_count(&p),
                merged,
                last_commit: last_commit(&p),
                temp,
            });
        }
    }

    Some(Status {
        head: lines.head,
        branch: lines.branch,
        upstream: lines.upstream,
        ahead: lines.ahead,
        behind: lines.behind,
        dirty: lines.paths.len() as u32,
        dirty_oldest,
        stashes,
        remote_url,
        has_remotes,
        unpushed,
        unpushed_oldest,
        last_commit: repo_last_commit,
        default_branch: default,
        worktrees,
        merged_branches,
    })
}

/// Disk use of a tree, without following links.
fn tree_size(p: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
                continue;
            }
            let Ok(m) = e.metadata() else { continue };
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                total += m.blocks() * 512;
            }
            #[cfg(not(unix))]
            {
                total += m.len();
            }
        }
    }
    total
}

const OUTPUT_DIRS: &[&str] = &["target", "node_modules", ".godot"];

fn outputs(dir: &Path, worktrees: &[Worktree]) -> Vec<Output> {
    let mut out = vec![];
    let mut roots = vec![(dir.to_path_buf(), String::new())];
    for w in worktrees {
        let p = PathBuf::from(&w.path);
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        roots.push((p, format!("{name}/")));
    }
    for (root, prefix) in roots {
        for d in OUTPUT_DIRS {
            let p = root.join(d);
            if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                let bytes = tree_size(&p);
                if bytes > 0 {
                    out.push(Output { dir: format!("{prefix}{d}"), bytes });
                }
            }
        }
    }
    out.sort_by_key(|o| std::cmp::Reverse(o.bytes));
    out
}

pub fn status_sweep(dirs: Vec<PathBuf>) -> Vec<(PathBuf, Option<Status>)> {
    let n = dirs.len().clamp(1, 4);
    let idx = std::sync::atomic::AtomicUsize::new(0);
    let out: std::sync::Mutex<Vec<(PathBuf, Option<Status>)>> = std::sync::Mutex::new(Vec::with_capacity(dirs.len()));
    std::thread::scope(|s| {
        for _ in 0..n {
            s.spawn(|| {
                lower_priority();
                loop {
                    let i = idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(d) = dirs.get(i) else { break };
                    let st = status(d);
                    if let Ok(mut g) = out.lock() {
                        g.push((d.clone(), st));
                    }
                }
            });
        }
    });
    out.into_inner().unwrap_or_default()
}

/// Reads the history signals for a repo at `head`.
pub fn history(dir: &Path, head: &str, status: &Status, cfg: &InspectionConfig, now: f64) -> Signals {
    // Fourteen months for the rhythm, or the window if it is longer.
    let since = now - cfg.window_secs().max(430.0 * 86400.0);
    let mut c = git(dir);
    c.args([
        "log",
        "--no-merges",
        &format!("--since=@{}", since as i64),
        &format!("--format={}", inspect::LOG_FORMAT),
        "--name-only",
        "HEAD",
    ]);
    let log_text = out(c).unwrap_or_default();
    let mut c = git(dir);
    c.args(["log", "--no-merges", &format!("--format={}", inspect::PEOPLE_FORMAT), "HEAD"]);
    let people_text = out(c).unwrap_or_default();
    let mut s = inspect::signals_from_git(head, &log_text, &people_text, cfg, now);
    s.output = outputs(dir, &status.worktrees);
    s
}

/// Runs a clean-up action after checking again that it is still safe.
pub fn act(dir: &Path, kind: ActionKind) -> Result<String, String> {
    let s = status(dir).ok_or_else(|| format!("git cannot read {}", dir.display()))?;
    match kind {
        ActionKind::RemoveWorktrees => {
            let targets: Vec<&Worktree> = s.worktrees.iter().filter(|w| w.merged && w.dirty == 0).collect();
            if targets.is_empty() {
                return Err("No merged, clean worktree left to remove".into());
            }
            let mut done = 0;
            let mut failed = vec![];
            for w in targets {
                let mut c = git(dir);
                c.args(["worktree", "remove", &w.path]);
                if ok(c) {
                    done += 1;
                } else {
                    failed.push(Path::new(&w.path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
                }
            }
            let msg = format!("Removed {done} worktree{}", if done == 1 { "" } else { "s" });
            if let Ok(mut m) = ref_cache().lock() {
                m.remove(dir);
            }
            if failed.is_empty() {
                Ok(msg)
            } else {
                Err(format!("{msg}; git refused {}", failed.join(", ")))
            }
        }
        ActionKind::DeleteBranches => {
            if s.merged_branches.is_empty() {
                return Err("No merged branch left to delete".into());
            }
            let mut done = 0;
            let mut failed = vec![];
            for b in &s.merged_branches {
                let mut c = git(dir);
                // -d, never -D: git itself refuses a branch that is not merged.
                c.args(["branch", "-d", b]);
                if ok(c) {
                    done += 1;
                } else {
                    failed.push(b.clone());
                }
            }
            let msg = format!("Deleted {done} merged branch{}", if done == 1 { "" } else { "es" });
            if let Ok(mut m) = ref_cache().lock() {
                m.remove(dir);
            }
            if failed.is_empty() {
                Ok(msg)
            } else {
                Err(format!("{msg}; git refused {}", failed.join(", ")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let s = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(s.success(), "git {args:?}");
    }

    #[test]
    fn reads_worktrees_and_cleans_up() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = std::env::temp_dir().join(format!("yard-inspect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-q", "-m", "feat: start"]);
        run(&repo, &["branch", "done"]);
        run(&repo, &["branch", "wt-branch"]);
        let wt = root.join("repo-wt");
        run(&repo, &["worktree", "add", "-q", wt.to_str().unwrap(), "wt-branch"]);
        std::fs::write(repo.join("b.txt"), "b").unwrap();

        let cfg = InspectionConfig { roots: vec![format!("{}/*", root.to_string_lossy())], ..Default::default() };
        let dirs = repo_dirs(&cfg);
        assert_eq!(dirs.len(), 1, "the worktree folds into its repo: {dirs:?}");

        let s = status(&repo).unwrap();
        assert_eq!(s.branch, "main");
        assert_eq!(s.dirty, 1);
        assert!(!s.has_remotes);
        assert_eq!(s.default_branch.as_deref(), Some("main"));
        assert_eq!(s.worktrees.len(), 1);
        assert!(s.worktrees[0].merged);
        assert_eq!(s.merged_branches, vec!["done"]);

        let sig = history(&repo, s.head.as_deref().unwrap(), &s, &cfg, yard_core::model::now());
        assert_eq!(sig.commits, 1);
        assert_eq!(sig.authors[0].name, "Test");

        assert_eq!(act(&repo, ActionKind::RemoveWorktrees).unwrap(), "Removed 1 worktree");
        assert!(!wt.exists());
        assert_eq!(act(&repo, ActionKind::DeleteBranches).unwrap(), "Deleted 2 merged branches");
        let s = status(&repo).unwrap();
        assert!(s.worktrees.is_empty() && s.merged_branches.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gitdir_shortcuts_work_for_linked_worktrees_and_stashes() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let root = std::env::temp_dir().join(format!("yard-inspect-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-q", "-m", "feat: start"]);

        let (g, c) = crate::sys::resolve_git_dirs(&repo).unwrap();
        assert_eq!(g, c);
        assert!(!has_stash_ref(&g, &c));
        assert!(!has_linked_worktrees(&c));

        // Add a stash and a linked worktree; verify both main repo and linked
        // worktree resolve commondir and report the stash and sibling worktree.
        std::fs::write(repo.join("a.txt"), "modified").unwrap();
        run(&repo, &["stash", "push", "-q", "-m", "wip"]);
        run(&repo, &["branch", "wt-b"]);
        let wt = root.join("wt");
        run(&repo, &["worktree", "add", "-q", wt.to_str().unwrap(), "wt-b"]);

        let (wt_g, wt_c) = crate::sys::resolve_git_dirs(&wt).unwrap();
        assert_ne!(wt_g, wt_c);
        assert_eq!(wt_c.canonicalize().unwrap(), c.canonicalize().unwrap());
        assert!(has_stash_ref(&wt_g, &wt_c));
        assert!(has_linked_worktrees(&wt_c));

        let wt_status = status(&wt).unwrap();
        assert_eq!(wt_status.stashes.len(), 1);
        assert_eq!(wt_status.worktrees.len(), 1);
        assert_eq!(Path::new(&wt_status.worktrees[0].path).canonicalize().unwrap(), repo.canonicalize().unwrap());

        // Relative gitdir inside a linked worktree also resolves cleanly.
        let rel_gitdir = format!("gitdir: ../repo/.git/worktrees/{}\n", wt_g.file_name().unwrap().to_string_lossy());
        std::fs::write(wt.join(".git"), rel_gitdir).unwrap();
        let (rel_g, rel_c) = crate::sys::resolve_git_dirs(&wt).unwrap();
        assert_eq!(rel_g.canonicalize().unwrap(), wt_g.canonicalize().unwrap());
        assert_eq!(rel_c.canonicalize().unwrap(), c.canonicalize().unwrap());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn config_parsing_handles_non_ascii_quotes_comments_and_includes() {
        let dir = std::env::temp_dir().join(format!("yard-inspect-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = "\
[user \"é\"]
  name = Test
[diff \"é\"]
  textconv = cat
[http \"é\"]
  sslVerify = true
[remote \"origin\"]
  url = \"https://example.com/a#b.git\" ; trailing comment
";
        std::fs::write(dir.join("config"), cfg).unwrap();
        assert!(!has_config_include(cfg));
        assert_eq!(read_git_config_remotes(&dir), Some((Some("https://example.com/a#b.git".into()), true)));

        for inc in ["[Include]\n  path = x\n", "[includeIf \"gitdir:x\"]\n  path = y\n"] {
            assert!(has_config_include(inc));
            std::fs::write(dir.join("config"), inc).unwrap();
            assert_eq!(read_git_config_remotes(&dir), None);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
