//! Pure data types, classification rules, summary helpers, and formatter for
//! `yard agent-storage` (dry-run-first agent worktree GC, cold transcript
//! compression, and SQLite DB bloat reporting).

use crate::size::human;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const DEFAULT_COLD_DAYS: u64 = 14;
pub const DEFAULT_DB_WARN_GB: f64 = 4.0;
pub const DEFAULT_MAX_WORKTREES: usize = 25;
pub const DEFAULT_MIN_WORKTREE_AGE_SECS: f64 = 86_400.0;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeClass {
    SafeMerged,
    Dirty,
    Unpushed,
    ActiveThread,
    Recent,
    Unmerged,
    Orphaned,
}

impl WorktreeClass {
    pub fn as_str(self) -> &'static str {
        match self {
            WorktreeClass::SafeMerged => "safe_merged",
            WorktreeClass::Dirty => "dirty",
            WorktreeClass::Unpushed => "unpushed",
            WorktreeClass::ActiveThread => "active_thread",
            WorktreeClass::Recent => "recent",
            WorktreeClass::Unmerged => "unmerged",
            WorktreeClass::Orphaned => "orphaned",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct WorktreeEntry {
    pub repo: String,
    pub name: String,
    pub path: String,
    pub branch: Option<String>,
    pub class: Option<WorktreeClass>,
    pub bytes: u64,
    pub dirty: u32,
    pub unpushed: u32,
    pub merged: bool,
    pub thread_active: bool,
    pub age_secs: f64,
    pub has_git_repo: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ProjectStorage {
    pub project: String,
    pub worktree_bytes: u64,
    pub transcript_bytes: u64,
    pub cold_jsonl_bytes: u64,
    pub worktrees: usize,
    pub safe_worktrees: usize,
    pub cold_jsonl_files: usize,
}

impl ProjectStorage {
    pub fn total_bytes(&self) -> u64 {
        self.worktree_bytes.saturating_add(self.transcript_bytes)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DbBloat {
    pub name: String,
    pub path: String,
    pub bytes: u64,
    pub wal_bytes: u64,
    pub shm_bytes: u64,
    pub warn: bool,
    pub backup_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct AgentStorageReport {
    pub generated_at: f64,
    pub dry_run: bool,
    pub cold_days: u64,
    pub db_warn_gb: f64,
    pub min_worktree_age_secs: f64,
    pub worktrees_scanned: usize,
    pub safe_worktree_count: usize,
    pub safe_worktree_bytes: u64,
    pub worktrees_removed: usize,
    pub worktrees_removed_bytes: u64,
    pub cold_jsonl_count: usize,
    pub cold_jsonl_bytes: u64,
    pub cold_estimated_savings_bytes: u64,
    pub compressed_count: usize,
    pub compressed_saved_bytes: u64,
    pub total_bytes: u64,
    pub reclaimable_bytes: u64,
    pub backup_delta_savings_bytes: u64,
    pub active_thread_check_ok: bool,
    pub dbs: Vec<DbBloat>,
    pub projects: Vec<ProjectStorage>,
    pub worktrees: Vec<WorktreeEntry>,
    pub notes: Vec<String>,
}

/// Compact snapshot carried on `InspectionData` and read by Roundhouse Storage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct AgentStorageSummary {
    pub generated_at: f64,
    pub total_bytes: u64,
    pub reclaimable_bytes: u64,
    pub safe_worktree_count: usize,
    pub safe_worktree_bytes: u64,
    pub cold_jsonl_count: usize,
    pub cold_jsonl_bytes: u64,
    pub cold_estimated_savings_bytes: u64,
    pub backup_delta_savings_bytes: u64,
    pub db_bloat_warnings: Vec<String>,
    pub top_projects: Vec<ProjectStorage>,
}

/// Pure safety classifier for a T3 worktree.
/// Returns `SafeMerged` ONLY when the worktree belongs to a valid git repo,
/// is clean, has no unpushed commits, is merged into the default branch, has
/// no unsettled T3 thread attached, and is at least `min_age_secs` old.
pub fn classify_worktree(
    has_git_repo: bool,
    dirty: u32,
    unpushed: u32,
    merged: bool,
    thread_active: bool,
    age_secs: f64,
    min_age_secs: f64,
) -> WorktreeClass {
    if !has_git_repo {
        WorktreeClass::Orphaned
    } else if thread_active {
        WorktreeClass::ActiveThread
    } else if dirty > 0 {
        WorktreeClass::Dirty
    } else if unpushed > 0 {
        WorktreeClass::Unpushed
    } else if !merged {
        WorktreeClass::Unmerged
    } else if age_secs < min_age_secs {
        WorktreeClass::Recent
    } else {
        WorktreeClass::SafeMerged
    }
}

impl AgentStorageReport {
    pub fn summary(&self) -> AgentStorageSummary {
        let db_bloat_warnings = self
            .dbs
            .iter()
            .filter(|db| db.warn)
            .map(|db| {
                let total = db.bytes.saturating_add(db.wal_bytes);
                if db.backup_note.is_empty() {
                    format!("{} is {}", db.name, human(total))
                } else {
                    format!("{} is {} ({})", db.name, human(total), db.backup_note)
                }
            })
            .collect();
        let top_projects = self.projects.iter().take(3).cloned().collect();
        AgentStorageSummary {
            generated_at: self.generated_at,
            total_bytes: self.total_bytes,
            reclaimable_bytes: self.reclaimable_bytes,
            safe_worktree_count: self.safe_worktree_count,
            safe_worktree_bytes: self.safe_worktree_bytes,
            cold_jsonl_count: self.cold_jsonl_count,
            cold_jsonl_bytes: self.cold_jsonl_bytes,
            cold_estimated_savings_bytes: self.cold_estimated_savings_bytes,
            backup_delta_savings_bytes: self.backup_delta_savings_bytes,
            db_bloat_warnings,
            top_projects,
        }
    }
}

/// Loads the compact summary from a saved `agent-storage.json` report.
pub fn load_summary(path: &Path) -> Option<AgentStorageSummary> {
    let raw = std::fs::read_to_string(path).ok()?;
    let report: AgentStorageReport = serde_json::from_str(&raw).ok()?;
    Some(report.summary())
}

/// Human-readable report printed by `yard agent-storage`.
pub fn format_report(r: &AgentStorageReport) -> String {
    let mut out = String::new();
    let mode = if r.dry_run { "dry-run" } else { "applied (safe-only)" };
    out.push_str(&format!("agent storage ({mode})\n"));
    out.push_str(&format!(
        "  total: {}  reclaimable: {}  backup delta savings: {}\n",
        human(r.total_bytes),
        human(r.reclaimable_bytes),
        human(r.backup_delta_savings_bytes),
    ));
    out.push_str(&format!(
        "  worktrees: {} scanned, {} safe merged ({})\n",
        r.worktrees_scanned,
        r.safe_worktree_count,
        human(r.safe_worktree_bytes),
    ));
    if !r.dry_run && (r.worktrees_removed > 0 || r.compressed_count > 0) {
        out.push_str(&format!(
            "  cleaned: {} worktrees removed ({}), {} transcripts compressed (saved {})\n",
            r.worktrees_removed,
            human(r.worktrees_removed_bytes),
            r.compressed_count,
            human(r.compressed_saved_bytes),
        ));
    }
    out.push_str(&format!(
        "  cold jsonl (>{}d): {} files, {} (~{} est. zstd savings)\n",
        r.cold_days,
        r.cold_jsonl_count,
        human(r.cold_jsonl_bytes),
        human(r.cold_estimated_savings_bytes),
    ));
    if !r.active_thread_check_ok {
        out.push_str("  note: T3 active-thread DB check unavailable; all worktrees kept safe\n");
    }
    if !r.dbs.is_empty() {
        out.push_str("databases:\n");
        for db in &r.dbs {
            let tag = if db.warn { "WARN" } else { "ok" };
            let wal = if db.wal_bytes > 0 { format!(" + {} wal", human(db.wal_bytes)) } else { String::new() };
            let note = if db.backup_note.is_empty() { String::new() } else { format!(" ({})", db.backup_note) };
            out.push_str(&format!("  [{tag}] {}: {}{wal}{note}\n", db.name, human(db.bytes)));
        }
    }
    if !r.projects.is_empty() {
        out.push_str("top projects:\n");
        for p in r.projects.iter().take(8) {
            out.push_str(&format!(
                "  {:<28} {:>9}  wt: {} ({} safe)  tx: {} ({} cold)\n",
                p.project,
                human(p.total_bytes()),
                human(p.worktree_bytes),
                p.safe_worktrees,
                human(p.transcript_bytes),
                p.cold_jsonl_files,
            ));
        }
    }
    for n in &r.notes {
        out.push_str(&format!("note: {n}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_protects_every_unsafe_state() {
        let day = DEFAULT_MIN_WORKTREE_AGE_SECS;
        assert_eq!(classify_worktree(false, 0, 0, true, false, day * 2.0, day), WorktreeClass::Orphaned);
        assert_eq!(classify_worktree(true, 0, 0, true, true, day * 2.0, day), WorktreeClass::ActiveThread);
        assert_eq!(classify_worktree(true, 1, 0, true, false, day * 2.0, day), WorktreeClass::Dirty);
        assert_eq!(classify_worktree(true, 0, 2, true, false, day * 2.0, day), WorktreeClass::Unpushed);
        assert_eq!(classify_worktree(true, 0, 0, false, false, day * 2.0, day), WorktreeClass::Unmerged);
        assert_eq!(classify_worktree(true, 0, 0, true, false, day - 1.0, day), WorktreeClass::Recent);
        assert_eq!(classify_worktree(true, 0, 0, true, false, day, day), WorktreeClass::SafeMerged);
    }

    #[test]
    fn report_summary_round_trips_json() {
        let report = AgentStorageReport {
            generated_at: 1_700_000_000.0,
            dry_run: true,
            cold_days: 14,
            db_warn_gb: 4.0,
            min_worktree_age_secs: 86_400.0,
            total_bytes: 10_000,
            reclaimable_bytes: 6_000,
            safe_worktree_count: 2,
            safe_worktree_bytes: 4_000,
            cold_jsonl_count: 5,
            cold_jsonl_bytes: 2_500,
            cold_estimated_savings_bytes: 2_000,
            backup_delta_savings_bytes: 6_000,
            dbs: vec![DbBloat {
                name: "statev2.sqlite".into(),
                path: "/tmp/statev2.sqlite".into(),
                bytes: 13_000_000_000,
                wal_bytes: 80_000_000,
                shm_bytes: 32_768,
                warn: true,
                backup_note: "nightly backup copies full DB".into(),
            }],
            projects: vec![ProjectStorage {
                project: "demo".into(),
                worktree_bytes: 4_000,
                transcript_bytes: 6_000,
                cold_jsonl_bytes: 2_500,
                worktrees: 2,
                safe_worktrees: 2,
                cold_jsonl_files: 5,
            }],
            ..Default::default()
        };
        let raw = serde_json::to_string(&report).unwrap();
        let parsed: AgentStorageReport = serde_json::from_str(&raw).unwrap();
        let sum = parsed.summary();
        assert_eq!(sum.safe_worktree_count, 2);
        assert_eq!(sum.reclaimable_bytes, 6_000);
        assert_eq!(sum.db_bloat_warnings.len(), 1);
        assert_eq!(sum.top_projects.len(), 1);
    }
}
