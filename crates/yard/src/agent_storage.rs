//! Safe, dry-run-first agent storage scanner and GC (`yard agent-storage`):
//! - Detects settled/merged/orphaned T3 worktrees in `~/.t3/worktrees`
//! - Compresses cold JSONL transcripts (`> --cold-days`) with verified `zstd`
//! - Reports per-project storage and SQLite DB bloat (`statev2.sqlite`)

use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use yard_core::agent_storage::{
    classify_worktree, format_report, AgentStorageReport, DbBloat, ProjectStorage, WorktreeClass, WorktreeEntry, DEFAULT_COLD_DAYS,
    DEFAULT_DB_WARN_GB, DEFAULT_MAX_WORKTREES, DEFAULT_MIN_WORKTREE_AGE_SECS,
};
use yard_core::paths;

const MIN_COLD_JSONL_BYTES: u64 = 64 * 1024;
const EST_ZSTD_SAVINGS_NUM: u64 = 4;
const EST_ZSTD_SAVINGS_DEN: u64 = 5;

struct Options {
    json: bool,
    cold_days: u64,
    db_warn_gb: f64,
    max_worktrees: usize,
    no_save: bool,
    apply: bool,
    safe_only: bool,
    yes: bool,
    min_worktree_age_secs: f64,
    worktrees_root: PathBuf,
    transcript_roots: Vec<PathBuf>,
    t3_db: PathBuf,
    report_path: PathBuf,
}

impl Options {
    fn from_args(args: &[String]) -> Result<Self> {
        let home = paths::home();
        let mut opts = Options {
            json: false,
            cold_days: DEFAULT_COLD_DAYS,
            db_warn_gb: DEFAULT_DB_WARN_GB,
            max_worktrees: DEFAULT_MAX_WORKTREES,
            no_save: false,
            apply: false,
            safe_only: false,
            yes: false,
            min_worktree_age_secs: DEFAULT_MIN_WORKTREE_AGE_SECS,
            worktrees_root: home.join(".t3/worktrees"),
            transcript_roots: vec![
                home.join(".claude/projects"),
                home.join(".claude-work/projects"),
                home.join(".t3/userdata/providers/antigravity"),
            ],
            t3_db: home.join(".t3/userdata/statev2.sqlite"),
            report_path: paths::agent_storage_report(),
        };
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--json" => opts.json = true,
                "--no-save" => opts.no_save = true,
                "--apply" => opts.apply = true,
                "--safe-only" => opts.safe_only = true,
                "--yes" | "-y" => opts.yes = true,
                "--cold-days" => {
                    i += 1;
                    let v = args.get(i).context("--cold-days needs a number")?;
                    opts.cold_days = v.parse().context("--cold-days must be a non-negative integer")?;
                }
                "--db-warn-gb" => {
                    i += 1;
                    let v = args.get(i).context("--db-warn-gb needs a number")?;
                    opts.db_warn_gb = v.parse().context("--db-warn-gb must be a number")?;
                }
                "--max-worktrees" => {
                    i += 1;
                    let v = args.get(i).context("--max-worktrees needs a number")?;
                    opts.max_worktrees = v.parse().context("--max-worktrees must be a non-negative integer")?;
                }
                other => bail!("unknown flag \"{other}\" for yard agent-storage"),
            }
            i += 1;
        }
        Ok(opts)
    }
}

pub fn run(args: &[String]) -> Result<i32> {
    let opts = Options::from_args(args)?;
    if opts.apply && !opts.safe_only && !opts.yes {
        eprintln!("yard agent-storage: refusing --apply without --safe-only or --yes");
        return Ok(2);
    }
    let report = run_with_options(&opts)?;
    if !opts.no_save {
        save_report(&opts.report_path, &report)?;
    }
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }
    Ok(0)
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn mtime_secs(p: &Path) -> Option<f64> {
    fs::symlink_metadata(p).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

fn file_disk_bytes(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

fn tree_disk_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(file_disk_bytes(&meta));
            }
        }
    }
    total
}

fn git_cmd(dir: &Path) -> Command {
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

fn git_out(mut c: Command) -> Option<String> {
    let o = c.output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).to_string())
}

fn git_ok(mut c: Command) -> bool {
    c.stdout(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn resolve_main_repo(wt_path: &Path) -> Option<PathBuf> {
    let dot_git = wt_path.join(".git");
    if dot_git.is_dir() {
        return Some(wt_path.to_path_buf());
    }
    let text = fs::read_to_string(&dot_git).ok()?;
    let raw = text.trim().strip_prefix("gitdir:")?.trim();
    let p = PathBuf::from(raw);
    let gitdir = if p.is_relative() { wt_path.join(p) } else { p };
    // Expect <main>/.git/worktrees/<name>
    let worktrees_dir = gitdir.parent()?;
    if worktrees_dir.file_name()?.to_string_lossy() != "worktrees" {
        return None;
    }
    let dot_git_dir = worktrees_dir.parent()?;
    let main_repo = dot_git_dir.parent()?;
    main_repo.is_dir().then(|| main_repo.to_path_buf())
}

fn default_branch(main_repo: &Path) -> Option<String> {
    let mut c = git_cmd(main_repo);
    c.args(["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]);
    if let Some(b) = git_out(c).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return Some(b);
    }
    for r in ["refs/remotes/origin/main", "refs/remotes/origin/master", "refs/heads/main", "refs/heads/master"] {
        let mut c = git_cmd(main_repo);
        c.args(["rev-parse", "--verify", "--quiet", r]);
        if git_ok(c) {
            return Some(r.trim_start_matches("refs/remotes/").trim_start_matches("refs/heads/").to_string());
        }
    }
    None
}

struct ThreadState {
    active_paths: HashSet<PathBuf>,
    active_branches: HashSet<String>,
    ok: bool,
}

fn active_t3_threads(db_path: &Path) -> ThreadState {
    let mut active_paths = HashSet::new();
    let mut active_branches = HashSet::new();
    if !db_path.is_file() {
        return ThreadState { active_paths, active_branches, ok: true };
    }
    let script = r#"
import json, sqlite3, sys
from urllib.parse import quote
db = sys.argv[1]
uri = f"file:{quote(db)}?mode=ro"
con = sqlite3.connect(uri, uri=True, timeout=0.5)
con.execute("PRAGMA query_only=ON")
con.execute("PRAGMA busy_timeout=500")
cur = con.cursor()
cur.execute("""
  SELECT json_extract(payload_json, '$.worktreePath'),
         json_extract(payload_json, '$.branch')
  FROM orchestration_v2_projection_threads
  WHERE archived_at IS NULL
    AND deleted_at IS NULL
    AND json_extract(payload_json, '$.settledAt') IS NULL
""")
out = []
for wp, br in cur.fetchall():
    if wp or br:
        out.append([wp or "", br or ""])
print(json.dumps(out))
"#;
    let output = Command::new("python3").arg("-c").arg(script).arg(db_path).stdin(Stdio::null()).stderr(Stdio::null()).output();
    let Ok(out) = output else {
        return ThreadState { active_paths, active_branches, ok: false };
    };
    if !out.status.success() {
        return ThreadState { active_paths, active_branches, ok: false };
    }
    let Ok(rows) = serde_json::from_slice::<Vec<(String, String)>>(&out.stdout) else {
        return ThreadState { active_paths, active_branches, ok: false };
    };
    for (wp, br) in rows {
        if !wp.trim().is_empty() {
            let p = PathBuf::from(wp.trim());
            active_paths.insert(p.canonicalize().unwrap_or(p));
        }
        if !br.trim().is_empty() {
            active_branches.insert(br.trim().to_string());
        }
    }
    ThreadState { active_paths, active_branches, ok: true }
}

fn inspect_worktree(
    repo_name: &str,
    wt_name: &str,
    wt_path: &Path,
    now: f64,
    min_age_secs: f64,
    threads: &ThreadState,
) -> (WorktreeEntry, Option<PathBuf>, Option<String>) {
    let bytes = tree_disk_bytes(wt_path);
    let canon = wt_path.canonicalize().unwrap_or_else(|_| wt_path.to_path_buf());
    let main_repo = resolve_main_repo(wt_path);
    let Some(main_dir) = main_repo else {
        let age_secs = mtime_secs(wt_path).map(|t| (now - t).max(0.0)).unwrap_or(0.0);
        let entry = WorktreeEntry {
            repo: repo_name.to_string(),
            name: wt_name.to_string(),
            path: wt_path.display().to_string(),
            branch: None,
            class: Some(WorktreeClass::Orphaned),
            bytes,
            dirty: 0,
            unpushed: 0,
            merged: false,
            thread_active: false,
            age_secs,
            has_git_repo: false,
            reason: "missing .git link".into(),
        };
        return (entry, None, None);
    };

    let mut status_c = git_cmd(wt_path);
    status_c.args(["status", "--porcelain=v2", "--untracked-files=normal"]);
    let status_out = git_out(status_c);
    let dirty =
        status_out.as_deref().map(|t| t.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()).count() as u32).unwrap_or(1);

    let mut br_c = git_cmd(wt_path);
    br_c.args(["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let branch = git_out(br_c).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());

    let mut rem_c = git_cmd(&main_dir);
    rem_c.arg("remote");
    let has_remotes = git_out(rem_c).is_some_and(|s| !s.trim().is_empty());

    let unpushed = if has_remotes {
        let mut c = git_cmd(wt_path);
        c.args(["rev-list", "--count", "HEAD", "--not", "--remotes"]);
        git_out(c).and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(1)
    } else {
        0
    };

    let def_branch = default_branch(&main_dir);
    let merged = match def_branch.as_deref() {
        Some(d) => {
            let mut c = git_cmd(&main_dir);
            c.args(["merge-base", "--is-ancestor", &wt_head_ref(wt_path), d]);
            git_ok(c)
        }
        None => false,
    };

    let mut ts_c = git_cmd(wt_path);
    ts_c.args(["log", "-1", "--format=%ct", "HEAD"]);
    let commit_ts = git_out(ts_c).and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
    let dir_ts = mtime_secs(wt_path).unwrap_or(0.0);
    let latest_ts = commit_ts.max(dir_ts);
    let age_secs = if latest_ts > 0.0 { (now - latest_ts).max(0.0) } else { 0.0 };

    let thread_active =
        !threads.ok || threads.active_paths.contains(&canon) || branch.as_deref().is_some_and(|b| threads.active_branches.contains(b));

    let class = classify_worktree(true, dirty, unpushed, merged, thread_active, age_secs, min_age_secs);
    let reason = match class {
        WorktreeClass::SafeMerged => "clean, merged, no active thread".into(),
        WorktreeClass::Dirty => format!("{dirty} uncommitted change(s)"),
        WorktreeClass::Unpushed => format!("{unpushed} unpushed commit(s)"),
        WorktreeClass::ActiveThread => {
            if threads.ok {
                "attached to unsettled T3 thread".into()
            } else {
                "T3 active-thread DB unavailable".into()
            }
        }
        WorktreeClass::Recent => "modified within safety window".into(),
        WorktreeClass::Unmerged => "not merged into default branch".into(),
        WorktreeClass::Orphaned => "missing .git link".into(),
    };

    let entry = WorktreeEntry {
        repo: repo_name.to_string(),
        name: wt_name.to_string(),
        path: wt_path.display().to_string(),
        branch,
        class: Some(class),
        bytes,
        dirty,
        unpushed,
        merged,
        thread_active,
        age_secs,
        has_git_repo: true,
        reason,
    };
    (entry, Some(main_dir), def_branch)
}

fn wt_head_ref(wt_path: &Path) -> String {
    let mut c = git_cmd(wt_path);
    c.args(["rev-parse", "HEAD"]);
    git_out(c).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "HEAD".into())
}

struct ColdFile {
    path: PathBuf,
    bytes: u64,
    mtime: Option<SystemTime>,
}

fn project_from_transcript(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let first = rel.components().next().map(|c| c.as_os_str().to_string_lossy().to_string()).unwrap_or_default();
    let root_name = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if root_name == "antigravity" {
        return "antigravity".into();
    }
    if first.starts_with("-home-") || first.starts_with('-') {
        if let Some(idx) = first.rfind("-Sites-") {
            return first[idx + 7..].to_string();
        }
        if let Some(idx) = first.rfind("-worktrees-") {
            let rest = &first[idx + 11..];
            return rest.split('-').next().unwrap_or(rest).to_string();
        }
        return first.trim_start_matches('-').rsplit('-').next().unwrap_or(&first).to_string();
    }
    if first.is_empty() {
        "transcripts".into()
    } else {
        first
    }
}

fn scan_transcripts(roots: &[PathBuf], now: f64, cold_days: u64, projects: &mut BTreeMap<String, ProjectStorage>) -> Vec<ColdFile> {
    let cutoff = cold_days as f64 * 86_400.0;
    let mut cold = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                if ft.is_symlink() {
                    continue;
                }
                let p = entry.path();
                if ft.is_dir() {
                    stack.push(p);
                    continue;
                }
                let name = entry.file_name();
                let name_s = name.to_string_lossy();
                if !name_s.ends_with(".jsonl") && !name_s.ends_with(".jsonl.zst") {
                    continue;
                }
                let Ok(meta) = entry.metadata() else { continue };
                let bytes = file_disk_bytes(&meta);
                let proj = project_from_transcript(root, &p);
                let ps = projects.entry(proj.clone()).or_insert_with(|| ProjectStorage { project: proj.clone(), ..Default::default() });
                ps.transcript_bytes = ps.transcript_bytes.saturating_add(bytes);

                if !name_s.ends_with(".jsonl") || bytes < MIN_COLD_JSONL_BYTES {
                    continue;
                }
                let zst_sibling = PathBuf::from(format!("{}.zst", p.display()));
                if zst_sibling.exists() {
                    continue;
                }
                let mtime = meta.modified().ok();
                let age = mtime.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| (now - d.as_secs_f64()).max(0.0)).unwrap_or(0.0);
                if age >= cutoff {
                    ps.cold_jsonl_files += 1;
                    ps.cold_jsonl_bytes = ps.cold_jsonl_bytes.saturating_add(bytes);
                    cold.push(ColdFile { path: p, bytes, mtime });
                }
            }
        }
    }
    cold
}

fn scan_dbs(t3_db: &Path, warn_gb: f64) -> Vec<DbBloat> {
    if !t3_db.is_file() {
        return Vec::new();
    }
    let bytes = fs::metadata(t3_db).map(|m| file_disk_bytes(&m)).unwrap_or(0);
    let wal_bytes = fs::metadata(PathBuf::from(format!("{}-wal", t3_db.display()))).map(|m| file_disk_bytes(&m)).unwrap_or(0);
    let shm_bytes = fs::metadata(PathBuf::from(format!("{}-shm", t3_db.display()))).map(|m| file_disk_bytes(&m)).unwrap_or(0);
    let threshold = (warn_gb.max(0.1) * (1024.0 * 1024.0 * 1024.0)) as u64;
    let warn = bytes.saturating_add(wal_bytes) >= threshold;
    let backup_note = if warn { "nightly backup copies full DB".into() } else { String::new() };
    let name = t3_db.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "statev2.sqlite".into());
    vec![DbBloat { name, path: t3_db.display().to_string(), bytes, wal_bytes, shm_bytes, warn, backup_note }]
}

fn compress_jsonl(cf: &ColdFile) -> Result<u64> {
    let dst = PathBuf::from(format!("{}.zst", cf.path.display()));
    if dst.exists() {
        return Ok(0);
    }
    let tmp = PathBuf::from(format!("{}.zst.tmp", cf.path.display()));
    let _ = fs::remove_file(&tmp);
    let status = Command::new("zstd")
        .args(["-q", "-T2", "-3", "--no-progress", "-f"])
        .arg(&cf.path)
        .arg("-o")
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("running zstd")?;
    if !status.success() {
        let _ = fs::remove_file(&tmp);
        bail!("zstd failed on {}", cf.path.display());
    }
    let test_ok = Command::new("zstd")
        .args(["-q", "-t"])
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !test_ok {
        let _ = fs::remove_file(&tmp);
        bail!("zstd -t failed on {}", tmp.display());
    }
    let new_meta = fs::metadata(&tmp)?;
    let new_len = new_meta.len();
    if new_len == 0 || new_len >= cf.bytes {
        let _ = fs::remove_file(&tmp);
        return Ok(0);
    }
    if let Some(mt) = cf.mtime {
        if let Ok(f) = File::options().write(true).open(&tmp) {
            let _ = f.set_modified(mt);
        }
    }
    fs::rename(&tmp, &dst).context("renaming compressed transcript")?;
    let verify_final = Command::new("zstd")
        .args(["-q", "-t"])
        .arg(&dst)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !verify_final {
        let _ = fs::remove_file(&dst);
        bail!("final zstd -t failed on {}", dst.display());
    }
    let saved = cf.bytes.saturating_sub(new_len);
    fs::remove_file(&cf.path).context("removing original jsonl after verified compression")?;
    Ok(saved)
}

fn run_with_options(opts: &Options) -> Result<AgentStorageReport> {
    let now = now_secs();
    let threads = active_t3_threads(&opts.t3_db);
    let mut projects: BTreeMap<String, ProjectStorage> = BTreeMap::new();
    let mut worktrees = Vec::new();
    let mut wt_meta: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut notes = Vec::new();

    if opts.worktrees_root.is_dir() {
        let mut repos: Vec<_> = fs::read_dir(&opts.worktrees_root).into_iter().flatten().flatten().collect();
        repos.sort_by_key(|e| e.file_name());
        for repo_ent in repos {
            if !repo_ent.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let repo_name = repo_ent.file_name().to_string_lossy().to_string();
            let mut kids: Vec<_> = fs::read_dir(repo_ent.path()).into_iter().flatten().flatten().collect();
            kids.sort_by_key(|e| e.file_name());
            for wt_ent in kids {
                if !wt_ent.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let wt_name = wt_ent.file_name().to_string_lossy().to_string();
                let wt_path = wt_ent.path();
                let (entry, main_dir, def_branch) =
                    inspect_worktree(&repo_name, &wt_name, &wt_path, now, opts.min_worktree_age_secs, &threads);
                let ps = projects
                    .entry(repo_name.clone())
                    .or_insert_with(|| ProjectStorage { project: repo_name.clone(), ..Default::default() });
                ps.worktrees += 1;
                ps.worktree_bytes = ps.worktree_bytes.saturating_add(entry.bytes);
                if entry.class == Some(WorktreeClass::SafeMerged) {
                    ps.safe_worktrees += 1;
                }
                worktrees.push(entry);
                if let Some(md) = main_dir {
                    wt_meta.push((md, def_branch));
                } else {
                    wt_meta.push((PathBuf::new(), None));
                }
            }
        }
    }

    let cold_files = scan_transcripts(&opts.transcript_roots, now, opts.cold_days, &mut projects);
    let dbs = scan_dbs(&opts.t3_db, opts.db_warn_gb);

    let mut worktrees_removed = 0usize;
    let mut worktrees_removed_bytes = 0u64;
    let mut compressed_count = 0usize;
    let mut compressed_saved_bytes = 0u64;

    if opts.apply {
        let has_zstd =
            Command::new("zstd").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if !has_zstd && !cold_files.is_empty() {
            notes.push("zstd not found; skipped cold transcript compression".into());
        } else {
            for cf in &cold_files {
                match compress_jsonl(cf) {
                    Ok(saved) if saved > 0 => {
                        compressed_count += 1;
                        compressed_saved_bytes = compressed_saved_bytes.saturating_add(saved);
                    }
                    Ok(_) => {}
                    Err(e) => notes.push(format!("compress {}: {e}", cf.path.display())),
                }
            }
        }

        let mut pruned_repos = HashSet::new();
        for (entry, (main_dir, def_branch)) in worktrees.iter().zip(wt_meta.iter()) {
            if worktrees_removed >= opts.max_worktrees {
                break;
            }
            if entry.class != Some(WorktreeClass::SafeMerged) || main_dir.as_os_str().is_empty() {
                continue;
            }
            let wt_path = Path::new(&entry.path);
            if !wt_path.is_dir() {
                continue;
            }
            // Re-verify clean and unpushed right before removing (never --force).
            let mut st_c = git_cmd(wt_path);
            st_c.args(["status", "--porcelain=v2", "--untracked-files=normal"]);
            let still_clean = git_out(st_c).is_some_and(|t| t.lines().all(|l| l.starts_with('#') || l.trim().is_empty()));
            if !still_clean {
                notes.push(format!("skipped {}: became dirty", entry.path));
                continue;
            }
            let mut rm_c = git_cmd(main_dir);
            rm_c.args(["worktree", "remove", &entry.path]);
            if git_ok(rm_c) {
                worktrees_removed += 1;
                worktrees_removed_bytes = worktrees_removed_bytes.saturating_add(entry.bytes);
                pruned_repos.insert(main_dir.clone());
                if let Some(br) = entry.branch.as_deref() {
                    let def_short = def_branch.as_deref().map(|d| d.rsplit('/').next().unwrap_or(d));
                    if def_short != Some(br) {
                        let mut br_c = git_cmd(main_dir);
                        // Lowercase -d only: git itself refuses unmerged branches.
                        br_c.args(["branch", "-d", br]);
                        let _ = git_ok(br_c);
                    }
                }
            } else {
                notes.push(format!("git refused worktree remove {}", entry.path));
            }
        }
        for repo_dir in pruned_repos {
            let mut p_c = git_cmd(&repo_dir);
            p_c.args(["worktree", "prune"]);
            let _ = git_ok(p_c);
        }
    }

    let safe_worktree_count = worktrees.iter().filter(|w| w.class == Some(WorktreeClass::SafeMerged)).count();
    let safe_worktree_bytes: u64 = worktrees.iter().filter(|w| w.class == Some(WorktreeClass::SafeMerged)).map(|w| w.bytes).sum();
    let cold_jsonl_count = cold_files.len();
    let cold_jsonl_bytes: u64 = cold_files.iter().map(|c| c.bytes).sum();
    let cold_estimated_savings_bytes = cold_jsonl_bytes.saturating_mul(EST_ZSTD_SAVINGS_NUM) / EST_ZSTD_SAVINGS_DEN;

    let mut proj_vec: Vec<ProjectStorage> = projects.into_values().collect();
    proj_vec.sort_by(|a, b| b.total_bytes().cmp(&a.total_bytes()).then_with(|| a.project.cmp(&b.project)));

    let db_bytes: u64 = dbs.iter().map(|d| d.bytes.saturating_add(d.wal_bytes).saturating_add(d.shm_bytes)).sum();
    let total_bytes: u64 = proj_vec.iter().map(ProjectStorage::total_bytes).sum::<u64>().saturating_add(db_bytes);
    let reclaimable_bytes = safe_worktree_bytes.saturating_add(cold_estimated_savings_bytes);
    let backup_delta_savings_bytes =
        if opts.apply { worktrees_removed_bytes.saturating_add(compressed_saved_bytes) } else { reclaimable_bytes };

    Ok(AgentStorageReport {
        generated_at: now,
        dry_run: !opts.apply,
        cold_days: opts.cold_days,
        db_warn_gb: opts.db_warn_gb,
        min_worktree_age_secs: opts.min_worktree_age_secs,
        worktrees_scanned: worktrees.len(),
        safe_worktree_count,
        safe_worktree_bytes,
        worktrees_removed,
        worktrees_removed_bytes,
        cold_jsonl_count,
        cold_jsonl_bytes,
        cold_estimated_savings_bytes,
        compressed_count,
        compressed_saved_bytes,
        total_bytes,
        reclaimable_bytes,
        backup_delta_savings_bytes,
        active_thread_check_ok: threads.ok,
        dbs,
        projects: proj_vec,
        worktrees,
        notes,
    })
}

fn save_report(path: &Path, report: &AgentStorageReport) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut f = File::create(&tmp)?;
    let bytes = serde_json::to_vec_pretty(report)?;
    f.write_all(&bytes)?;
    f.flush()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn git(dir: &Path, args: &[&str]) {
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
    fn dry_run_and_safe_apply_preserve_unsafe_worktrees_and_fresh_jsonl() {
        if Command::new("git").arg("--version").output().is_err() || Command::new("zstd").arg("--version").output().is_err() {
            return;
        }
        let root = std::env::temp_dir().join(format!("yard-agent-storage-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bare = root.join("origin.git");
        let main = root.join("repo");
        let wt_root = root.join("worktrees");
        let wt_repo = wt_root.join("repo");
        let tx_root = root.join("claude-projects/-home-nate-Sites-repo");
        fs::create_dir_all(&bare).unwrap();
        fs::create_dir_all(&main).unwrap();
        fs::create_dir_all(&wt_repo).unwrap();
        fs::create_dir_all(&tx_root).unwrap();

        git(&bare, &["init", "--bare", "-q"]);
        git(&main, &["init", "-q"]);
        fs::write(main.join("a.txt"), "hello").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "feat: init"]);
        git(&main, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&main, &["push", "-q", "-u", "origin", "main"]);

        // 1. Safe merged worktree
        let wt_safe = wt_repo.join("safe-wt");
        git(&main, &["branch", "safe-wt"]);
        git(&main, &["worktree", "add", "-q", wt_safe.to_str().unwrap(), "safe-wt"]);

        // 2. Dirty merged worktree
        let wt_dirty = wt_repo.join("dirty-wt");
        git(&main, &["branch", "dirty-wt"]);
        git(&main, &["worktree", "add", "-q", wt_dirty.to_str().unwrap(), "dirty-wt"]);
        fs::write(wt_dirty.join("uncommitted.txt"), "keep").unwrap();

        // 3. Unpushed worktree
        let wt_unpushed = wt_repo.join("unpushed-wt");
        git(&main, &["branch", "unpushed-wt"]);
        git(&main, &["worktree", "add", "-q", wt_unpushed.to_str().unwrap(), "unpushed-wt"]);
        fs::write(wt_unpushed.join("local.txt"), "local").unwrap();
        git(&wt_unpushed, &["add", "."]);
        git(&wt_unpushed, &["commit", "-q", "-m", "feat: unpushed"]);

        // 4. Orphaned dir without .git
        let wt_orphan = wt_repo.join("orphan-wt");
        fs::create_dir_all(&wt_orphan).unwrap();
        fs::write(wt_orphan.join("notes.txt"), "orphan").unwrap();

        // Cold and fresh JSONL files (>64 KiB)
        let payload = "{\"type\":\"user\",\"message\":{\"content\":\"hello world repeating text\"}}\n".repeat(1600);
        let cold_jsonl = tx_root.join("cold.jsonl");
        let fresh_jsonl = tx_root.join("fresh.jsonl");
        fs::write(&cold_jsonl, &payload).unwrap();
        fs::write(&fresh_jsonl, &payload).unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(30 * 86_400);
        File::options().write(true).open(&cold_jsonl).unwrap().set_modified(old_time).unwrap();

        let opts_dry = Options {
            json: false,
            cold_days: 14,
            db_warn_gb: 4.0,
            max_worktrees: 25,
            no_save: true,
            apply: false,
            safe_only: false,
            yes: false,
            min_worktree_age_secs: 0.0,
            worktrees_root: wt_root.clone(),
            transcript_roots: vec![root.join("claude-projects")],
            t3_db: root.join("missing.sqlite"),
            report_path: root.join("report.json"),
        };
        let dry = run_with_options(&opts_dry).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.worktrees_scanned, 4);
        assert_eq!(dry.safe_worktree_count, 1);
        assert_eq!(dry.cold_jsonl_count, 1);
        assert!(wt_safe.exists() && wt_dirty.exists() && wt_unpushed.exists() && wt_orphan.exists());
        assert!(cold_jsonl.exists() && fresh_jsonl.exists());

        let opts_apply = Options { apply: true, safe_only: true, ..opts_dry };
        let applied = run_with_options(&opts_apply).unwrap();
        assert!(!applied.dry_run);
        assert_eq!(applied.worktrees_removed, 1);
        assert_eq!(applied.compressed_count, 1);
        assert!(!wt_safe.exists());
        assert!(wt_dirty.exists());
        assert!(wt_unpushed.exists());
        assert!(wt_orphan.exists());
        assert!(!cold_jsonl.exists());
        assert!(PathBuf::from(format!("{}.zst", cold_jsonl.display())).is_file());
        assert!(fresh_jsonl.exists());

        let _ = fs::remove_dir_all(&root);
    }
}
