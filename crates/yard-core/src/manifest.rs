//! Task manifests: `.yard.toml` files, `tasks.d` overlays and `@yard` script
//! headers, resolved into [`TaskDef`]s.

use crate::config::Config;
use crate::paths;
use crate::schedule::Schedule;
use crate::size::parse_size;
use crate::Problem;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const MANIFEST_NAME: &str = ".yard.toml";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "lowercase")]
pub enum Confirm {
    #[default]
    None,
    Hold,
    Type,
}

impl Confirm {
    pub fn as_str(self) -> &'static str {
        match self {
            Confirm::None => "none",
            Confirm::Hold => "hold",
            Confirm::Type => "type",
        }
    }
}

/// The guard a run goes through: its task's, or its variant's when that has
/// one of its own. A variant's lighter guard is for what the variant sets, so
/// a run that sets any of it otherwise, or cleans first, keeps its task's.
pub fn guard(
    task: Confirm,
    variant: Option<(Option<Confirm>, &BTreeMap<String, String>)>,
    params: &BTreeMap<String, String>,
    clean: bool,
) -> Confirm {
    let Some((confirm, sets)) = variant else { return task };
    let own = confirm.unwrap_or(task);
    if clean || params.iter().any(|(k, v)| sets.get(k).is_some_and(|s| s != v)) {
        own.max(task)
    } else {
        own
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum NotifyMode {
    /// Failures always; success when the task had no run phase and took 20 s or more.
    #[default]
    Auto,
    Always,
    Failure,
    Never,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RetryOn {
    /// Exit status 128 or higher: the step was killed by a signal or crashed.
    #[default]
    Signal,
    /// Any non-zero exit.
    Failure,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Rerun {
    /// Clicking a running task stops it and starts a fresh run.
    #[default]
    Restart,
    /// Clicking a running task does nothing but say so.
    Ignore,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Repo,
    Overlay,
    Script,
    /// A command handed over with `yard exec`: kept only while it is queued
    /// or running.
    Exec,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Step {
    pub name: String,
    pub cmd: String,
    /// Run this program with these arguments, with no shell in between;
    /// `cmd` is then only how it reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
}

impl Step {
    /// A step the configured shell runs.
    pub fn shell(name: impl Into<String>, cmd: impl Into<String>) -> Step {
        Step { name: name.into(), cmd: cmd.into(), argv: None }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Retry {
    /// 1-based step index; `None` means every step.
    pub step: Option<usize>,
    pub on: RetryOn,
    pub attempts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ParamDef {
    pub name: String,
    pub default: String,
    pub history: usize,
    pub capture: Option<String>,
    pub choices: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Variant {
    pub name: String,
    pub label: String,
    pub params: BTreeMap<String, String>,
    pub steps: Option<Vec<Step>>,
    pub run: Option<String>,
    pub confirm: Option<Confirm>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Watch {
    pub pattern: String,
    pub title: String,
    pub urgency: String,
    pub throttle: u64,
}

/// A fully resolved task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskDef {
    pub id: String,
    pub label: String,
    pub description: String,
    pub dir: PathBuf,
    pub tags: Vec<String>,
    pub pin: Option<i64>,
    pub heavy: bool,
    pub mem: Option<u64>,
    pub idle_cpu: Option<bool>,
    pub env: BTreeMap<String, String>,
    pub steps: Vec<Step>,
    pub run: Option<String>,
    pub log: PathBuf,
    pub clean: Option<String>,
    pub check: Option<String>,
    pub errors: Vec<String>,
    pub error_regex: Option<String>,
    pub confirm: Confirm,
    pub notify: NotifyMode,
    pub notify_tail: usize,
    pub shelf: bool,
    pub retry: Option<Retry>,
    pub params: Vec<ParamDef>,
    pub variants: Vec<Variant>,
    pub watch: Vec<Watch>,
    pub rerun: Rerun,
    /// Runs on its own at these times.
    pub schedule: Option<Schedule>,
    /// Runs a slot missed while the daemon was down or the machine asleep once
    /// it is back.
    pub catch_up: bool,
    /// Seconds its steps may take before the run is killed and fails; none:
    /// no limit. A server's `run` is not limited, only its build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
    /// Explicitly opts out of `[mainline].exec_timeout` (`yard exec --timeout never`).
    #[serde(default)]
    pub no_timeout: bool,
    /// Its steps run in a container of this image, with the task's directory
    /// mounted where it is: for tools this machine lacks (Node on a NAS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Where this task puts the repo's code ("web", "deck", "steam"): its
    /// last good run's commit is what that place has. Only a word; the task's
    /// own steps know where and how.
    pub target: Option<String>,
    /// Picture produced by the run (relative to the task dir), sent to
    /// Lineside's shelf when the run ends ok or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shot: Option<String>,
    pub source: PathBuf,
    pub origin: Origin,
    /// What its durations and CPU use are kept under, when that is not its id:
    /// see [`exec_stats`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<String>,
    /// An exec from a repo with `[remote]`: where it may run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<Placement>,
}

/// A repo's `[remote]` table: what its execs run in on a place, and what they
/// need there.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Remote {
    /// The Dockerfile, relative to the repo; its context is the repo.
    pub image: String,
    /// Volume names a place has to offer; one without them is skipped.
    pub volumes: Vec<String>,
    /// Folders and files, relative to the exec's directory, synced back.
    pub outputs: Vec<String>,
    /// The caller's variables a job gets on a place. No others leave.
    pub env: Vec<String>,
    /// Folders, relative to the repo's root, that a place keeps between runs
    /// (build caches the tree leaves out, like `target` or `.godot`): each is
    /// a folder of the place's own, shared by the repo's clone and worktrees.
    pub caches: Vec<String>,
    /// Folders outside the repo, relative to its root (`../plos-db/database`),
    /// that a job reads: each goes over with the tree, as it is on disk, and
    /// is mounted read only where that path leads from `/src`.
    pub also: Vec<String>,
    /// Where it may run, in order; every place when absent. `here` lets it
    /// spill onto this machine when they are full or down.
    pub places: Option<Vec<String>>,
    pub gpu: bool,
}

/// Where a folder of `[remote].also` is in the container: the path taken from
/// `/src`, the tree's place. None for one that is not outside the repo or
/// would land on a folder the image needs.
pub fn also_inside(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if path.is_empty() || path.starts_with('/') || path.contains(':') {
        return None;
    }
    let mut parts = vec!["src".to_string()];
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c.to_string()),
        }
    }
    const TAKEN: [&str; 18] = [
        "src", "bin", "boot", "dev", "etc", "home", "lib", "lib32", "lib64", "opt", "proc", "root", "run", "sbin", "sys", "tmp", "usr",
        "var",
    ];
    let top = parts.first()?;
    if TAKEN.contains(&top.as_str()) || top == "volumes" {
        return None;
    }
    Some(format!("/{}", parts.join("/")))
}

impl Remote {
    /// What is wrong with it, if anything.
    pub fn problem(&self) -> Option<String> {
        let relative = |p: &str| {
            let p = p.replace('\\', "/");
            !p.is_empty() && !p.starts_with('/') && !p.contains(':') && p.split('/').all(|c| c != "..")
        };
        if !relative(&self.image) {
            return Some("[remote] image: the Dockerfile, as a path inside the repo".into());
        }
        if let Some(o) = self.outputs.iter().find(|o| !relative(o) || o.trim_matches(['.', '/']).is_empty()) {
            return Some(format!("[remote] outputs: \"{o}\" should be a path inside the exec's directory"));
        }
        if let Some(c) = self.caches.iter().find(|c| !relative(c) || c.trim_matches(['.', '/']).is_empty()) {
            return Some(format!("[remote] caches: \"{c}\" should be a folder inside the repo"));
        }
        if let Some(a) = self.also.iter().find(|a| also_inside(a).is_none()) {
            return Some(format!("[remote] also: \"{a}\" should be a folder outside the repo, such as \"../other/data\""));
        }
        if let Some(v) = self.volumes.iter().find(|v| !valid_volume(v)) {
            return Some(format!("[remote] volumes: \"{v}\" is not a volume name (letters, digits, '_')"));
        }
        if let Some(e) = self.env.iter().find(|e| e.is_empty() || e.contains(['=', '\0'])) {
            return Some(format!("[remote] env: \"{e}\" is not a variable name"));
        }
        None
    }
}

/// A volume's name: what `YARD_VOLUME_<NAME>` is made of.
pub fn valid_volume(name: &str) -> bool {
    !name.is_empty() && name.len() <= 32 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Reads the `[remote]` table of the `.yard.toml` in `root`. None when there
/// is no file or no table; an error when there is one that cannot be used.
pub fn read_remote(root: &Path) -> Result<Option<Remote>, String> {
    #[derive(Deserialize)]
    struct OnlyRemote {
        remote: Option<toml::Value>,
    }
    let path = root.join(MANIFEST_NAME);
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(None) };
    let file = paths::tilde(&path);
    let parsed: OnlyRemote = toml::from_str(&text).map_err(|e| format!("{file}: {}", e.to_string().trim()))?;
    let Some(raw) = parsed.remote else { return Ok(None) };
    let remote: Remote = raw.try_into().map_err(|e: toml::de::Error| format!("{file}: [remote]: {}", e.to_string().trim()))?;
    match remote.problem() {
        Some(p) => Err(format!("{file}: {p}")),
        None => Ok(Some(remote)),
    }
}

/// Where an exec may run, worked out when it was asked for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Placement {
    /// Lanes in the order they are tried: places by name, then `here` when
    /// the job may spill onto this machine.
    pub lanes: Vec<String>,
    pub remote: Remote,
    /// The repository's root, whose tree a place gets.
    pub root: PathBuf,
    /// Places left out from the start, and why ("rime: no volume roms").
    pub skipped: Vec<String>,
    /// An exec another machine sent (the served lane): where its tree is
    /// staged and whose it is. Its environment is the task's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served: Option<Box<crate::serve::ServeJob>>,
}

impl TaskDef {
    /// The name its durations, CPU use and last result are kept under.
    pub fn stats_id(&self) -> &str {
        self.stats.as_deref().unwrap_or(&self.id)
    }

    /// A task known only from a run it left going: what a restarted daemon
    /// makes of one whose definition is nowhere to be found.
    pub fn adopted(id: &str, label: &str, dir: &Path, log: PathBuf, heavy: bool) -> TaskDef {
        TaskDef {
            id: id.to_string(),
            label: label.to_string(),
            description: String::new(),
            dir: dir.to_path_buf(),
            tags: vec![],
            pin: None,
            heavy,
            mem: None,
            idle_cpu: None,
            env: BTreeMap::new(),
            steps: vec![],
            run: None,
            log,
            clean: None,
            check: None,
            errors: vec![],
            error_regex: None,
            confirm: Confirm::None,
            notify: NotifyMode::default(),
            notify_tail: 0,
            shelf: false,
            retry: None,
            params: vec![],
            variants: vec![],
            watch: vec![],
            rerun: Rerun::default(),
            schedule: None,
            catch_up: false,
            timeout: None,
            no_timeout: false,
            image: None,
            target: None,
            shot: None,
            source: dir.to_path_buf(),
            origin: Origin::Overlay,
            stats: None,
            place: None,
        }
    }

    pub fn variant(&self, name: &str) -> Option<&Variant> {
        self.variants.iter().find(|v| v.name == name)
    }

    /// The guard on a run of this task.
    pub fn guard(&self, variant: Option<&str>, params: &BTreeMap<String, String>, clean: bool) -> Confirm {
        guard(self.confirm, variant.and_then(|v| self.variant(v)).map(|v| (v.confirm, &v.params)), params, clean)
    }

    /// A shell rendering of what the task runs, for "copy command".
    pub fn command_preview(&self) -> String {
        let mut parts: Vec<String> = vec![format!("cd {}", shell_quote(&self.dir.to_string_lossy()))];
        for s in &self.steps {
            parts.push(s.cmd.clone());
        }
        if let Some(c) = &self.check {
            parts.push(c.clone());
        }
        if let Some(r) = &self.run {
            parts.push(r.clone());
        }
        parts.join(" && ")
    }
}

pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Characters systemd accepts in a unit name, everything else becomes `_`.
pub fn unit_safe(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// The id of a `yard exec` run: its repo and what it runs
/// ("exec.kepler452b-code.make-test"), so every run of the same command in the
/// same repo shares a History strip. `copy` numbers a run asked for while an
/// earlier one of the same command is still queued or building (from another
/// worktree, folder or session): the second is "exec.kepler452b-code.make-test-2".
pub fn exec_id(argv: &[String], repo: &str, copy: u32) -> String {
    let id = format!("exec.{}.{}", slug(repo), slug(&exec_name(argv)));
    if copy > 1 {
        format!("{id}-{copy}")
    } else {
        id
    }
}

/// Stable 64-bit FNV-1a hash of an exec's argv for stats keys.
pub fn argv_hash(argv: &[String]) -> String {
    // FNV-1a: the same on every machine and in every version.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in argv.iter().flat_map(|a| a.bytes().chain(std::iter::once(0))) {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// What an exec's durations and CPU use are kept under: its repo and name, and
/// a hash of every argument. Copies queued side by side share it, and two
/// commands that merely read alike ("make test" with other flags) do not.
pub fn exec_stats(argv: &[String], repo: &str) -> String {
    format!("{}~{}", exec_id(argv, repo, 1), argv_hash(argv))
}

/// A command handed over with `yard exec`.
#[derive(Debug, Clone)]
pub struct Exec {
    pub dir: PathBuf,
    pub argv: Vec<String>,
    /// The repository's name (its folder's when it isn't one).
    pub repo: String,
    pub copy: u32,
    pub run: u64,
    pub mem: Option<u64>,
    pub env: BTreeMap<String, String>,
    pub timeout: Option<f64>,
    pub no_timeout: bool,
}

/// Where exec runs keep their logs, one file per run.
/// The log one run of an exec writes.
pub fn exec_log(log_dir: &Path, id: &str, run: u64) -> PathBuf {
    exec_log_dir(log_dir).join(format!("{}.{run}.log", unit_safe(id)))
}

pub fn exec_log_dir(log_dir: &Path) -> PathBuf {
    log_dir.join("exec")
}

/// A one-off command run on the main line, as a task of its own, with the id
/// [`exec_id`] gives. Ids come free again when a run ends; the log is the
/// run's alone, so a reader never meets another run's output in it.
pub fn exec_def(x: Exec, log_dir: &Path) -> TaskDef {
    let Exec { dir, argv, repo, copy, run, mem, env, timeout, no_timeout } = x;
    let what = exec_name(&argv);
    let repo_slug = slug(&repo);
    let what_slug = slug(&what);
    let base_id = format!("exec.{repo_slug}.{what_slug}");
    let id = if copy <= 1 { base_id.clone() } else { format!("{base_id}-{copy}") };
    let stats = Some(format!("{base_id}~{}", argv_hash(&argv)));
    let label = if copy > 1 { format!("{repo} · {what} ({copy})") } else { format!("{repo} · {what}") };
    let log = exec_log(log_dir, &id, run);
    TaskDef {
        description: argv.join(" "),
        tags: vec!["exec".into()],
        mem,
        env,
        timeout,
        no_timeout,
        steps: vec![Step { name: what, cmd: argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" "), argv: Some(argv) }],
        // Whoever ran it is watching its output; a failing test run is not news.
        notify: NotifyMode::Never,
        origin: Origin::Exec,
        stats,
        ..TaskDef::adopted(&id, &label, &dir, log, true)
    }
}

/// "90s", "20m", "2h", "1d" (or "1h30m") as seconds.
pub fn parse_span(s: &str) -> Option<f64> {
    let s = s.trim();
    let (mut total, mut num, mut any) = (0.0, String::new(), false);
    for c in s.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let unit = match c {
            's' => 1.0,
            'm' => 60.0,
            'h' => 3600.0,
            'd' => 86400.0,
            ' ' if num.is_empty() => continue,
            _ => return None,
        };
        total += num.parse::<f64>().ok()? * unit;
        num.clear();
        any = true;
    }
    (num.is_empty() && any).then_some(total)
}

/// Seconds as `parse_span` reads them back: "2h", "90m", "45s", "1h30m".
pub fn span_text(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    let (h, m, sec) = (s / 3600, (s / 60) % 60, s % 60);
    let mut out = String::new();
    for (n, u) in [(h, 'h'), (m, 'm'), (sec, 's')] {
        if n > 0 {
            out.push_str(&format!("{n}{u}"));
        }
    }
    if out.is_empty() {
        "0s".into()
    } else {
        out
    }
}

/// The most of one argument an exec's name shows.
const NAME_WORD: usize = 60;

/// Arguments that only say "run the next one": the next one names the command.
const RUN_WORDS: [&str; 7] = ["run", "run-script", "exec", "dlx", "x", "compose", "tool"];

/// What a command runs, in two words: the program and its first argument
/// that isn't a flag ("make test", "cargo build", "godot run_tests.gd"), or
/// three when the second only leads to it ("npm run lint"). A shell's script (`sh -c`, `cmd /C`) is named by its own first words.
pub fn exec_name(argv: &[String]) -> String {
    // A script passed whole (`python3 -c "..."`) is named by its first line:
    // the name is one line of a board, and part of a unit's description.
    let base = |s: &str| {
        let line = s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
        let line = line.rsplit(['/', '\\']).next().unwrap_or(line).trim_end_matches([';', '&', '|']);
        line.chars().filter(|c| !c.is_control()).take(NAME_WORD).collect::<String>()
    };
    let Some(prog) = argv.first() else { return "command".into() };
    let flag: &[&str] = match base(prog).to_lowercase().trim_end_matches(".exe") {
        "sh" | "bash" | "zsh" | "dash" => &["-c"],
        "cmd" => &["/c"],
        "pwsh" | "powershell" => &["-c", "-command"],
        _ => &[],
    };
    if !flag.is_empty() {
        if let Some(i) = argv.iter().position(|a| flag.contains(&a.to_lowercase().as_str())) {
            let words: Vec<String> = argv.get(i + 1).map(|s| s.split_whitespace().map(String::from).collect()).unwrap_or_default();
            if !words.is_empty() {
                return exec_name(&words);
            }
        }
    }
    let mut name = base(prog);
    let mut words = argv[1..].iter().filter(|a| !a.starts_with('-') && !a.contains('='));
    if let Some(arg) = words.next() {
        name = format!("{name} {}", base(arg));
        if let Some(next) = words.next().filter(|_| RUN_WORDS.contains(&arg.as_str())) {
            name = format!("{name} {}", base(next));
        }
    }
    name
}

/// Lowercase letters, digits and single '-' between them, at most 40 long.
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out: String = out.trim_end_matches('-').chars().take(40).collect();
    if out.is_empty() {
        "command".into()
    } else {
        out.trim_end_matches('-').to_string()
    }
}

/// A target names a place in one short word ("web", "deck", "steam-beta").
pub fn valid_target(w: &str) -> bool {
    !w.is_empty() && w.len() <= 24 && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c))
}

// ---------------------------------------------------------------------------
// Raw TOML shapes

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            OneOrMany::One(s) => s.split_whitespace().map(String::from).collect(),
            OneOrMany::Many(v) => v,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum RawStep {
    Cmd(String),
    Named { name: Option<String>, cmd: String },
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawRetry {
    step: Option<usize>,
    on: Option<RetryOn>,
    attempts: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum RawDefault {
    Str(String),
    Int(i64),
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawParam {
    default: Option<RawDefault>,
    history: Option<usize>,
    capture: Option<String>,
    choices: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVariant {
    name: String,
    label: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, toml::Value>,
    steps: Option<Vec<RawStep>>,
    run: Option<String>,
    confirm: Option<Confirm>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWatch {
    #[serde(rename = "match")]
    pattern: String,
    title: Option<String>,
    urgency: Option<String>,
    throttle: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawTask {
    label: Option<String>,
    description: Option<String>,
    dir: Option<String>,
    tags: Option<OneOrMany>,
    pin: Option<i64>,
    heavy: Option<bool>,
    mem: Option<String>,
    idle_cpu: Option<bool>,
    env: Option<BTreeMap<String, String>>,
    steps: Option<Vec<RawStep>>,
    run: Option<String>,
    log: Option<String>,
    clean: Option<String>,
    check: Option<String>,
    errors: Option<OneOrMany>,
    error_regex: Option<String>,
    confirm: Option<Confirm>,
    notify: Option<NotifyMode>,
    notify_tail: Option<usize>,
    shelf: Option<bool>,
    retry: Option<RawRetry>,
    params: Option<BTreeMap<String, RawParam>>,
    variants: Option<Vec<RawVariant>>,
    watch: Option<Vec<RawWatch>>,
    rerun: Option<Rerun>,
    schedule: Option<String>,
    catch_up: Option<bool>,
    timeout: Option<String>,
    image: Option<String>,
    target: Option<String>,
    shot: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    defaults: Option<RawTask>,
    #[serde(default)]
    task: BTreeMap<String, RawTask>,
    /// For execs (see [`read_remote`]); checked here only to say what is wrong.
    remote: Option<toml::Value>,
    /// Probes: only files in `tasks.d` may have them.
    #[serde(default)]
    probe: BTreeMap<String, crate::probe::RawProbe>,
}

fn toml_value_string(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn steps_from(raw: Vec<RawStep>) -> Vec<Step> {
    raw.into_iter()
        .enumerate()
        .map(|(i, s)| match s {
            RawStep::Cmd(cmd) => Step::shell(step_name(&cmd, i), cmd),
            RawStep::Named { name, cmd } => Step::shell(name.unwrap_or_else(|| step_name(&cmd, i)), cmd),
        })
        .collect()
}

/// A short name for an unnamed step: the first two words of the command.
fn step_name(cmd: &str, i: usize) -> String {
    let words: Vec<&str> = cmd.split_whitespace().filter(|w| !w.contains('=') || w.starts_with('-')).take(2).collect();
    if words.is_empty() {
        format!("step {}", i + 1)
    } else {
        words.iter().map(|w| w.rsplit('/').next().unwrap_or(w)).collect::<Vec<_>>().join(" ")
    }
}

/// Merges a task over the file's `[defaults]`.
fn merge(t: RawTask, d: &RawTask) -> RawTask {
    let mut env = d.env.clone().unwrap_or_default();
    if let Some(e) = t.env {
        env.extend(e);
    }
    RawTask {
        label: t.label.or_else(|| d.label.clone()),
        description: t.description.or_else(|| d.description.clone()),
        dir: t.dir.or_else(|| d.dir.clone()),
        tags: t.tags.or_else(|| d.tags.clone()),
        pin: t.pin,
        heavy: t.heavy.or(d.heavy),
        mem: t.mem.or_else(|| d.mem.clone()),
        idle_cpu: t.idle_cpu.or(d.idle_cpu),
        env: Some(env),
        steps: t.steps.or_else(|| d.steps.clone()),
        run: t.run.or_else(|| d.run.clone()),
        log: t.log.or_else(|| d.log.clone()),
        clean: t.clean.or_else(|| d.clean.clone()),
        check: t.check.or_else(|| d.check.clone()),
        errors: t.errors.or_else(|| d.errors.clone()),
        error_regex: t.error_regex.or_else(|| d.error_regex.clone()),
        confirm: t.confirm.or(d.confirm),
        notify: t.notify.or(d.notify),
        notify_tail: t.notify_tail.or(d.notify_tail),
        shelf: t.shelf.or(d.shelf),
        retry: t.retry.or_else(|| d.retry.clone()),
        params: match (t.params, &d.params) {
            (Some(mut p), Some(dp)) => {
                for (k, v) in dp {
                    p.entry(k.clone()).or_insert_with(|| v.clone());
                }
                Some(p)
            }
            (p, dp) => p.or_else(|| dp.clone()),
        },
        variants: t.variants.or_else(|| d.variants.clone()),
        watch: t.watch.or_else(|| d.watch.clone()),
        rerun: t.rerun.or(d.rerun),
        // Like `pin`, a time belongs to one task: a shared one would start
        // the whole file at once.
        schedule: t.schedule,
        catch_up: t.catch_up.or(d.catch_up),
        timeout: t.timeout.or_else(|| d.timeout.clone()),
        image: t.image.or_else(|| d.image.clone()),
        // One place per task, as with `schedule`.
        target: t.target,
        shot: t.shot.or_else(|| d.shot.clone()),
    }
}

struct Ctx<'a> {
    base: &'a Path,
    source: &'a Path,
    origin: Origin,
    log_dir: &'a Path,
}

fn resolve(id: &str, t: RawTask, ctx: &Ctx, problems: &mut Vec<Problem>) -> Option<TaskDef> {
    let file = paths::tilde(ctx.source);
    let problem = |problems: &mut Vec<Problem>, m: String| {
        problems.push(Problem { file: file.clone(), message: m });
    };
    if !valid_id(id) {
        problem(problems, format!("task id \"{id}\" may only use letters, digits, '-', '_' and '.'"));
        return None;
    }
    let steps = steps_from(t.steps.unwrap_or_default());
    if steps.is_empty() && t.run.is_none() {
        problem(problems, format!("task \"{id}\" has neither steps nor run"));
        return None;
    }
    let dir = match &t.dir {
        Some(d) => paths::expand_in(d, ctx.base),
        None => ctx.base.to_path_buf(),
    };
    let mem = match &t.mem {
        Some(m) => match parse_size(m) {
            Some(b) => Some(b),
            None => {
                problem(problems, format!("task \"{id}\": mem \"{m}\" is not a size like \"12G\""));
                None
            }
        },
        None => None,
    };
    let errors = t.errors.map(|e| e.into_vec()).unwrap_or_default();
    for e in &errors {
        if !crate::errors::MATCHERS.contains(&e.as_str()) {
            problem(problems, format!("task \"{id}\": unknown error matcher \"{e}\" (known: {})", crate::errors::MATCHERS.join(", ")));
        }
    }
    if let Some(r) = &t.error_regex {
        if let Err(e) = regex::Regex::new(r) {
            problem(problems, format!("task \"{id}\": error_regex: {e}"));
        }
    }
    let mut params: Vec<ParamDef> = vec![];
    for (name, p) in t.params.unwrap_or_default() {
        if let Some(c) = &p.capture {
            if let Err(e) = regex::Regex::new(c) {
                problem(problems, format!("task \"{id}\": params.{name}.capture: {e}"));
            }
        }
        let default = match p.default {
            Some(RawDefault::Str(s)) => s,
            Some(RawDefault::Int(i)) => i.to_string(),
            None => p.choices.as_ref().and_then(|c| c.first().cloned()).unwrap_or_default(),
        };
        params.push(ParamDef {
            name,
            default,
            history: p.history.unwrap_or(10),
            capture: p.capture,
            choices: p.choices.unwrap_or_default(),
        });
    }
    let variants = t
        .variants
        .unwrap_or_default()
        .into_iter()
        .map(|v| Variant {
            label: v.label.unwrap_or_else(|| v.name.clone()),
            name: v.name,
            params: v.params.iter().map(|(k, v)| (k.clone(), toml_value_string(v))).collect(),
            steps: v.steps.map(steps_from),
            run: v.run,
            confirm: v.confirm,
        })
        .collect();
    let mut watch = vec![];
    for w in t.watch.unwrap_or_default() {
        if let Err(e) = regex::Regex::new(&w.pattern) {
            problem(problems, format!("task \"{id}\": watch match: {e}"));
            continue;
        }
        watch.push(Watch {
            title: w.title.unwrap_or_else(|| "output".into()),
            urgency: w.urgency.unwrap_or_else(|| "normal".into()),
            throttle: w.throttle.unwrap_or(15),
            pattern: w.pattern,
        });
    }
    let schedule = match &t.schedule {
        Some(s) => match Schedule::parse(s) {
            Ok(s) => Some(s),
            Err(e) => {
                problem(problems, format!("task \"{id}\": schedule \"{s}\": {e}"));
                None
            }
        },
        None => None,
    };
    let timeout = match &t.timeout {
        Some(s) => match parse_span(s) {
            Some(secs) if secs > 0.0 => Some(secs),
            _ => {
                problem(problems, format!("task \"{id}\": timeout \"{s}\" is not a time like \"90s\", \"20m\" or \"2h\""));
                None
            }
        },
        None => None,
    };
    let image = match t.image {
        Some(i) if i.is_empty() || i.contains(char::is_whitespace) || i.starts_with('-') => {
            problem(problems, format!("task \"{id}\": image \"{i}\" is not an image name like \"node:22-alpine\""));
            None
        }
        Some(i) => {
            if t.run.is_some() {
                problem(problems, format!("task \"{id}\": image is for its steps; run runs on this machine"));
            }
            Some(i)
        }
        None => None,
    };
    let target = match t.target {
        Some(w) if valid_target(&w) => Some(w),
        Some(w) => {
            problem(problems, format!("task \"{id}\": target \"{w}\" should be one short word: lowercase letters, digits, '-' or '_'"));
            None
        }
        None => None,
    };
    let shot = match t.shot {
        Some(s) => {
            let s = s.trim();
            if s.is_empty() || s.chars().any(char::is_control) {
                problem(problems, format!("task \"{id}\": shot should be a path to a PNG file"));
                None
            } else {
                Some(s.to_string())
            }
        }
        None => None,
    };
    let retry = t.retry.map(|r| Retry { step: r.step, on: r.on.unwrap_or_default(), attempts: r.attempts.unwrap_or(3).max(1) });
    let log = match &t.log {
        Some(l) => paths::expand_in(l, ctx.base),
        None => ctx.log_dir.join(format!("{}.log", unit_safe(id))),
    };
    let description = t.description.unwrap_or_else(|| dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
    Some(TaskDef {
        id: id.to_string(),
        label: t.label.unwrap_or_else(|| id.to_string()),
        description,
        dir,
        tags: t.tags.map(|t| t.into_vec()).unwrap_or_default(),
        pin: t.pin,
        heavy: t.heavy.unwrap_or(false),
        mem,
        idle_cpu: t.idle_cpu,
        env: t.env.unwrap_or_default(),
        steps,
        run: t.run,
        log,
        clean: t.clean,
        check: t.check,
        errors,
        error_regex: t.error_regex,
        confirm: t.confirm.unwrap_or_default(),
        notify: t.notify.unwrap_or_default(),
        notify_tail: t.notify_tail.unwrap_or(0),
        shelf: t.shelf.unwrap_or(false),
        retry,
        params,
        variants,
        watch,
        rerun: t.rerun.unwrap_or_default(),
        schedule,
        catch_up: t.catch_up.unwrap_or(false),
        timeout,
        no_timeout: false,
        image,
        target,
        shot,
        source: ctx.source.to_path_buf(),
        origin: ctx.origin,
        stats: None,
        place: None,
    })
}

/// Parses one manifest file's text.
pub fn parse_manifest(text: &str, source: &Path, origin: Origin, log_dir: &Path, problems: &mut Vec<Problem>) -> Vec<TaskDef> {
    match toml::from_str(text) {
        Ok(raw) => resolve_all(raw, source, origin, log_dir, problems),
        Err(e) => {
            problems.push(Problem { file: paths::tilde(source), message: e.to_string().trim().to_string() });
            vec![]
        }
    }
}

fn resolve_all(raw: RawManifest, source: &Path, origin: Origin, log_dir: &Path, problems: &mut Vec<Problem>) -> Vec<TaskDef> {
    let base = source.parent().unwrap_or(Path::new("/"));
    let ctx = Ctx { base, source, origin, log_dir };
    if let Some(r) = raw.remote {
        let why = match r.try_into::<Remote>() {
            Ok(r) => r.problem(),
            Err(e) => Some(format!("[remote]: {}", e.to_string().trim())),
        };
        if let Some(message) = why {
            problems.push(Problem { file: paths::tilde(source), message });
        }
    }
    let defaults = raw.defaults.unwrap_or_default();
    raw.task.into_iter().filter_map(|(id, t)| resolve(&id, merge(t, &defaults), &ctx, problems)).collect()
}

/// Reads `@yard.key value` header comments from a script.
pub fn parse_script(text: &str, path: &Path, log_dir: &Path, problems: &mut Vec<Problem>) -> Option<TaskDef> {
    let mut keys: Vec<(String, String)> = vec![];
    for line in text.lines().take(60) {
        let l = line.trim_start();
        let Some(idx) = l.find("@yard.") else { continue };
        if !(l.starts_with('#') || l.starts_with("//") || l.starts_with("--")) {
            continue;
        }
        let rest = &l[idx + 6..];
        let (k, v) = match rest.find(char::is_whitespace) {
            Some(i) => (&rest[..i], rest[i..].trim()),
            None => (rest, ""),
        };
        keys.push((k.to_string(), v.to_string()));
    }
    if keys.is_empty() {
        return None;
    }
    let stem = path.file_stem()?.to_string_lossy().to_string();
    let get = |k: &str| keys.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
    let id =
        get("id").unwrap_or_else(|| stem.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect());
    let cmd = shell_quote(&path.to_string_lossy());
    let variants = keys
        .iter()
        .filter(|(k, _)| k == "alt")
        .enumerate()
        .map(|(i, (_, v))| {
            let (cmd_part, label) = match v.find(" # ") {
                Some(p) => (v[..p].trim().to_string(), v[p + 3..].trim().to_string()),
                None => (v.clone(), "alternate".to_string()),
            };
            RawVariant {
                name: if i == 0 { "alt".into() } else { format!("alt{}", i + 1) },
                label: Some(label),
                params: BTreeMap::new(),
                steps: Some(vec![RawStep::Cmd(cmd_part)]),
                run: None,
                confirm: None,
            }
        })
        .collect::<Vec<_>>();
    let raw = RawTask {
        label: get("label"),
        description: get("desc").or_else(|| Some(paths::tilde(path))),
        dir: Some(paths::home().to_string_lossy().to_string()),
        tags: get("tags").map(OneOrMany::One),
        pin: get("pin").and_then(|p| p.parse().ok()),
        heavy: get("heavy").map(|v| v.is_empty() || v == "true"),
        confirm: get("confirm").and_then(|v| match v.as_str() {
            "hold" => Some(Confirm::Hold),
            "type" => Some(Confirm::Type),
            _ => None,
        }),
        shelf: get("shelf").map(|v| v.is_empty() || v == "true"),
        schedule: get("schedule"),
        catch_up: get("catch_up").map(|v| v.is_empty() || v == "true"),
        timeout: get("timeout"),
        shot: get("shot"),
        steps: Some(vec![RawStep::Named { name: Some(stem.clone()), cmd }]),
        variants: if variants.is_empty() { None } else { Some(variants) },
        notify: Some(NotifyMode::Failure),
        ..Default::default()
    };
    let base = path.parent().unwrap_or(Path::new("/"));
    let ctx = Ctx { base, source: path, origin: Origin::Script, log_dir };
    resolve(&id, raw, &ctx, problems)
}

/// Everything discovery looked at, with modification times. Comparing two of
/// these is how the daemon decides to reload without reading every file.
pub type Fingerprint = Vec<(PathBuf, Option<SystemTime>)>;

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn script_files_with_mtime(cfg: &Config) -> Vec<(PathBuf, Option<SystemTime>)> {
    let mut out = vec![];
    for d in &cfg.scripts {
        let dir = paths::expand(d);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            // Follow symlinks: ~/.local/bin is often full of them.
            if let Ok(m) = std::fs::metadata(&p) {
                if m.is_file() && is_executable(&p, &m) && m.len() < 512 * 1024 {
                    out.push((p, m.modified().ok()));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn script_files(cfg: &Config) -> Vec<PathBuf> {
    script_files_with_mtime(cfg).into_iter().map(|(p, _)| p).collect()
}

#[cfg(unix)]
fn is_executable(_p: &Path, m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}

/// Windows has no execute bit: scripts are known by their extension.
#[cfg(not(unix))]
fn is_executable(p: &Path, _m: &std::fs::Metadata) -> bool {
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "ps1" | "cmd" | "bat" | "sh" | "py" | "exe")
}

fn overlay_files() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(paths::overlay_dir())
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "toml")).collect())
        .unwrap_or_default();
    out.sort();
    out
}

pub fn fingerprint(cfg: &Config) -> Fingerprint {
    let mut fp = vec![];
    let cf = paths::config_file();
    fp.push((cf.clone(), mtime(&cf)));
    let od = paths::overlay_dir();
    fp.push((od.clone(), mtime(&od)));
    for f in overlay_files() {
        let m = mtime(&f);
        fp.push((f, m));
    }
    for d in cfg.scan_dirs() {
        let f = d.join(MANIFEST_NAME);
        let m = mtime(&f);
        fp.push((f, m));
    }
    for d in &cfg.scripts {
        let dir = paths::expand(d);
        let m = mtime(&dir);
        fp.push((dir, m));
    }
    for (f, m) in script_files_with_mtime(cfg) {
        fp.push((f, m));
    }
    fp
}

/// The text each config file and manifest had when it last parsed. A file that
/// is half saved or has a slip in it counts as it was until it parses again;
/// only one that is gone is gone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastGood {
    texts: BTreeMap<String, String>,
    #[serde(skip)]
    changed: bool,
}

impl LastGood {
    /// Reads and parses a file: what it says, or said when it last parsed, and
    /// why it cannot be read now. Both are none for a file that is not there.
    pub fn read<T>(&mut self, path: &Path, parse: impl Fn(&str) -> Result<T, String>) -> (Option<T>, Option<String>) {
        let key = path.to_string_lossy().to_string();
        let why = match std::fs::read_to_string(path) {
            Ok(text) => match parse(&text) {
                Ok(v) => {
                    if self.texts.get(&key) != Some(&text) {
                        self.texts.insert(key, text);
                        self.changed = true;
                    }
                    return (Some(v), None);
                }
                Err(e) => e,
            },
            // A link whose target is away for a moment is not a file deleted.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::fs::symlink_metadata(path).is_err() => {
                self.changed |= self.texts.remove(&key).is_some();
                return (None, None);
            }
            Err(e) => e.to_string(),
        };
        match self.texts.get(&key).and_then(|t| parse(t).ok()) {
            Some(v) => (Some(v), Some(format!("{why}\n(until it parses, the last version that did counts)"))),
            None => (None, Some(why)),
        }
    }

    /// True once after something changed.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }
}

pub struct Discovery {
    pub tasks: Vec<TaskDef>,
    /// Every probe in `tasks.d`; an id defined twice keeps the last.
    pub probes: Vec<crate::probe::ProbeDef>,
    pub problems: Vec<Problem>,
    /// Every file was read as it is and no task in one was left out: what is
    /// not in `tasks` does not exist.
    pub clean: bool,
    /// The manifests that do not parse now.
    pub broken: Vec<PathBuf>,
}

/// Loads every task. Repo manifests first, then scripts, then overlays, each
/// sorted by path. A definition of the user's own replaces one that is less so,
/// with a note; of two repos or two scripts the first keeps the id.
pub fn discover(cfg: &Config, good: &mut LastGood) -> Discovery {
    use std::collections::HashMap;
    use std::io::Read;
    let log_dir = cfg.log_dir();
    let mut problems = vec![];
    let mut tasks: Vec<TaskDef> = vec![];
    let mut task_idx: HashMap<String, usize> = HashMap::new();
    let mut clean = true;
    let mut broken = vec![];
    let mut probes: Vec<crate::probe::ProbeDef> = vec![];
    let mut probe_idx: HashMap<String, usize> = HashMap::new();
    let mut manifest = |f: &Path, origin: Origin, problems: &mut Vec<Problem>| -> Vec<TaskDef> {
        let (raw, why) = good.read(f, |t| toml::from_str::<RawManifest>(t).map_err(|e| e.to_string().trim().to_string()));
        if let Some(message) = why {
            broken.push(f.to_path_buf());
            problems.push(Problem { file: paths::tilde(f), message });
        }
        let Some(mut raw) = raw else { return vec![] };
        // A repo's manifest says how to build it, not what to watch on this
        // machine: probes are the machine owner's, in tasks.d.
        if origin == Origin::Overlay {
            for (id, p) in std::mem::take(&mut raw.probe) {
                if let Some(p) = crate::probe::resolve(&id, p, f, problems) {
                    if let Some(&i) = probe_idx.get(&p.id) {
                        probes[i] = p;
                    } else {
                        probe_idx.insert(p.id.clone(), probes.len());
                        probes.push(p);
                    }
                }
            }
        } else if !raw.probe.is_empty() {
            problems.push(Problem { file: paths::tilde(f), message: "probes belong in a file in tasks.d, not a repo's manifest".into() });
        }
        let said = raw.task.len();
        let found = resolve_all(raw, f, origin, &log_dir, problems);
        clean &= found.len() == said;
        found
    };
    let push = |t: TaskDef, tasks: &mut Vec<TaskDef>, task_idx: &mut HashMap<String, usize>, problems: &mut Vec<Problem>| {
        if let Some(&i) = task_idx.get(&t.id) {
            // Two repos (or two scripts) cannot both have the id: the first
            // keeps it, so that a newcomer takes nothing over.
            if t.origin == tasks[i].origin && t.origin != Origin::Overlay {
                problems.push(Problem {
                    file: paths::tilde(&t.source),
                    message: format!("task \"{}\" is already defined in {}: this one is left out", t.id, paths::tilde(&tasks[i].source)),
                });
                return;
            }
            problems.push(Problem {
                file: paths::tilde(&t.source),
                message: format!("task \"{}\" replaces the one in {}", t.id, paths::tilde(&tasks[i].source)),
            });
            tasks[i] = t;
        } else {
            task_idx.insert(t.id.clone(), tasks.len());
            tasks.push(t);
        }
    };
    for d in cfg.scan_dirs() {
        for t in manifest(&d.join(MANIFEST_NAME), Origin::Repo, &mut problems) {
            push(t, &mut tasks, &mut task_idx, &mut problems);
        }
    }
    let mut head_buf = [0u8; 8192];
    for f in script_files(cfg) {
        let Ok(mut file) = std::fs::File::open(&f) else { continue };
        let Ok(n) = file.read(&mut head_buf) else { continue };
        let head = &head_buf[..n];
        if !head.windows(6).any(|w| w == b"@yard.") {
            continue;
        }
        let text = String::from_utf8_lossy(head);
        if let Some(t) = parse_script(&text, &f, &log_dir, &mut problems) {
            push(t, &mut tasks, &mut task_idx, &mut problems);
        }
    }
    for f in overlay_files() {
        for t in manifest(&f, Origin::Overlay, &mut problems) {
            push(t, &mut tasks, &mut task_idx, &mut problems);
        }
    }
    crate::probe::check_after(&mut probes, &mut problems);
    Discovery { tasks, probes, problems, clean: clean && broken.is_empty(), broken }
}

#[cfg(test)]
mod tests {
    #[test]
    fn spans() {
        assert_eq!(parse_span("90s"), Some(90.0));
        assert_eq!(parse_span("20m"), Some(1200.0));
        assert_eq!(parse_span("1h30m"), Some(5400.0));
        assert_eq!(parse_span("1h 30m"), Some(5400.0));
        assert_eq!(parse_span("2"), None);
        assert_eq!(parse_span("2x"), None);
        assert_eq!(parse_span(""), None);
        assert_eq!(span_text(5400.0), "1h30m");
        assert_eq!(span_text(7200.0), "2h");
        assert_eq!(span_text(1.0), "1s");
    }

    use super::*;

    fn parse(text: &str) -> (Vec<TaskDef>, Vec<Problem>) {
        let mut p = vec![];
        let t = parse_manifest(text, Path::new("/code/game/.yard.toml"), Origin::Repo, Path::new("/logs"), &mut p);
        (t, p)
    }

    #[test]
    fn an_exec_is_named_for_its_repo_and_command() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(exec_name(&v(&["make", "test"])), "make test");
        assert_eq!(exec_name(&v(&["cargo", "build", "--release", "--locked"])), "cargo build");
        assert_eq!(exec_name(&v(&["/scratch/godot/Godot_v4", "--headless", "--script", "tests/run_tests.gd"])), "Godot_v4 run_tests.gd");
        assert_eq!(exec_name(&v(&["bash", "-c", "make deploy; echo done"])), "make deploy");
        assert_eq!(exec_name(&v(&["sh", "-c", "echo hi"])), "echo hi");
        assert_eq!(exec_name(&v(&["npm", "run", "lint"])), "npm run lint");
        assert_eq!(exec_name(&v(&["npm", "run", "build", "--", "--x"])), "npm run build");
        assert_eq!(exec_name(&v(&["cargo", "run", "--release"])), "cargo run");
        assert_eq!(exec_name(&v(&["docker", "compose", "up"])), "docker compose up");
        assert_eq!(exec_name(&v(&["cmd", "/C", "echo hi& exit /b 3"])), "echo hi");
        assert_eq!(exec_name(&v(&["C:\\Windows\\System32\\cmd.exe", "/c", "npm test"])), "npm test");
        assert_eq!(exec_name(&v(&["pwsh", "-NoProfile", "-Command", "make deploy"])), "make deploy");
        // One whose argument was a script, newline and all, never started
        // (2026-12: systemd refuses it in the unit's description).
        assert_eq!(exec_name(&v(&["bash", "Cargo.toml\n"])), "bash Cargo.toml");
        assert_eq!(exec_name(&v(&["python3", "\n\timport os\nprint(1)"])), "python3 import os");
        assert_eq!(exec_name(&v(&["perl", &"é".repeat(500)])).chars().count(), 5 + 60);
        let exec = |dir: &str, copy: u32, run: u64| {
            let x = Exec {
                dir: dir.into(),
                argv: v(&["make", "test"]),
                repo: "Kepler452b".into(),
                copy,
                run,
                mem: None,
                env: BTreeMap::new(),
                timeout: None,
                no_timeout: false,
            };
            exec_def(x, Path::new("/logs"))
        };
        let d = exec("/code/kepler", 1, 7);
        assert_eq!(d.id, "exec.kepler452b.make-test");
        assert_eq!(d.label, "Kepler452b · make test");
        assert!(d.heavy && d.origin == Origin::Exec);
        assert_eq!(d.steps[0].cmd, "make test");
        assert_eq!(d.steps[0].argv, Some(v(&["make", "test"])));
        // What its stats are kept under: by the whole command, not the copy.
        let stats = |argv: &[&str]| exec_stats(&v(argv), "Kepler452b");
        assert_eq!(d.stats_id(), stats(&["make", "test"]));
        assert!(d.stats_id().starts_with("exec.kepler452b.make-test~"));
        assert_eq!(exec("/code/kepler-wt", 2, 8).stats_id(), d.stats_id());
        assert_ne!(stats(&["make", "test", "-j1"]), stats(&["make", "test"]));
        assert_ne!(stats(&["make", "ab", "c"]), stats(&["make", "a", "bc"]));
        assert_ne!(exec_stats(&v(&["npm", "run", "lint"]), "r"), exec_stats(&v(&["npm", "run", "build"]), "r"));
        assert_eq!(exec_stats(&v(&["make", "test"]), "r"), "exec.r.make-test~4b05be35306a0f67");
        // A second copy queued beside the first is a job of its own, with its own log.
        let d2 = exec("/code/kepler-wt", 2, 8);
        assert_eq!(d2.id, "exec.kepler452b.make-test-2");
        assert_eq!(d2.label, "Kepler452b · make test (2)");
        assert_ne!(d.log, d2.log);
        // The same id again later is another run, so another log.
        let d3 = exec("/code/kepler", 1, 9);
        assert_eq!(d.id, d3.id);
        assert_ne!(d.log, d3.log);
        assert_eq!(d3.log, Path::new("/logs/exec/exec_kepler452b_make-test.9.log"));
    }

    #[test]
    fn a_target_is_one_word_per_task() {
        let (t, p) = parse(
            r#"
            [defaults]
            steps = ["make deploy"]
            [task.web]
            target = "web"
            [task.deck]
            target = "steam-deck"
            [task.odd]
            target = "Steam Deck"
            "#,
        );
        let get = |id: &str| t.iter().find(|t| t.id == id).unwrap().target.clone();
        assert_eq!(get("web").as_deref(), Some("web"));
        assert_eq!(get("deck").as_deref(), Some("steam-deck"));
        assert_eq!(get("odd"), None);
        assert_eq!(p.len(), 1);
        assert!(p[0].message.contains("target \"Steam Deck\""), "{p:?}");
    }

    #[test]
    fn resolves_defaults_and_steps() {
        let (t, p) = parse(
            r#"
            [defaults]
            tags = ["games"]
            heavy = true
            env = { A = "1" }
            steps = ["dotnet build", { name = "import", cmd = "godot --headless --import" }]
            [defaults.retry]
            step = 2

            [task.lanternfall]
            run = "godot --path . res://Boot.tscn"
            pin = 1
            env = { B = "2" }

            [task.proving]
            label = "proving grounds"
            heavy = false
            run = "godot res://Workbench.tscn"
            "#,
        );
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(t.len(), 2);
        let l = t.iter().find(|t| t.id == "lanternfall").unwrap();
        assert!(l.heavy);
        assert_eq!(l.tags, vec!["games"]);
        assert_eq!(l.steps[0].name, "dotnet build");
        assert_eq!(l.steps[1].name, "import");
        assert_eq!(l.env.get("A").unwrap(), "1");
        assert_eq!(l.env.get("B").unwrap(), "2");
        assert_eq!(l.dir, PathBuf::from("/code/game"));
        assert_eq!(l.log, PathBuf::from("/logs/lanternfall.log"));
        assert_eq!(l.retry.as_ref().unwrap().step, Some(2));
        assert_eq!(l.retry.as_ref().unwrap().attempts, 3);
        assert_eq!(l.description, "game");
        let pg = t.iter().find(|t| t.id == "proving").unwrap();
        assert!(!pg.heavy);
        assert_eq!(pg.label, "proving grounds");
    }

    #[test]
    fn params_variants_watch() {
        let (t, p) = parse(
            r#"
            [task.hollowdeep]
            steps = ["make build"]
            run = "make run SEED={seed}"
            errors = "csharp godot"
            confirm = "hold"
            [task.hollowdeep.params.seed]
            default = "random:u30"
            capture = 'seed (\d+)'
            [task.hollowdeep.params.size]
            choices = ["small", "large"]
            [[task.hollowdeep.variants]]
            name = "small"
            params = { size = "small", depth = 3 }
            [[task.hollowdeep.watch]]
            match = '^ERROR:'
            throttle = 5
            "#,
        );
        assert!(p.is_empty(), "{p:?}");
        let h = &t[0];
        assert_eq!(h.errors, vec!["csharp", "godot"]);
        assert_eq!(h.confirm, Confirm::Hold);
        let seed = h.params.iter().find(|p| p.name == "seed").unwrap();
        assert_eq!(seed.default, "random:u30");
        let size = h.params.iter().find(|p| p.name == "size").unwrap();
        assert_eq!(size.default, "small");
        assert_eq!(h.variants[0].params["depth"], "3");
        assert_eq!(h.watch[0].throttle, 5);
        assert_eq!(h.watch[0].urgency, "normal");
    }

    #[test]
    fn reports_problems() {
        let (t, p) = parse(
            r#"
            [task."bad id"]
            run = "x"
            [task.empty]
            label = "nothing"
            [task.badmem]
            run = "x"
            mem = "lots"
            errors = ["klingon"]
            "#,
        );
        assert_eq!(t.len(), 1);
        assert_eq!(p.len(), 4, "{p:?}");
        let (t, p) = parse("[task.x]\nrun = 1");
        assert!(t.is_empty());
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn schedules() {
        let (t, p) = parse(
            r#"
            [defaults]
            catch_up = true
            schedule = "hourly"
            [task.backup]
            schedule = "03:00"
            steps = ["./backup.sh"]
            [task.manual]
            steps = ["make"]
            [task.typo]
            schedule = "nightly"
            steps = ["make"]
            "#,
        );
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].message.contains("task \"typo\": schedule \"nightly\""), "{p:?}");
        let b = t.iter().find(|t| t.id == "backup").unwrap();
        assert_eq!(b.schedule.as_ref().unwrap().text(), "03:00");
        assert!(b.catch_up);
        // [defaults] never schedules a task by itself.
        let m = t.iter().find(|t| t.id == "manual").unwrap();
        assert!(m.schedule.is_none());
        assert!(m.catch_up);
        assert!(t.iter().find(|t| t.id == "typo").unwrap().schedule.is_none());
    }

    #[test]
    fn a_remote_table_says_what_a_place_needs() {
        let d = std::env::temp_dir().join(format!("yard-remote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(read_remote(&d), Ok(None));
        let write = |text: &str| std::fs::write(d.join(MANIFEST_NAME), text).unwrap();
        write("[task.build]\nsteps = ['make']\n");
        assert_eq!(read_remote(&d), Ok(None));
        write("[remote]\nimage = 'docker/Dockerfile'\nvolumes = ['roms']\noutputs = ['out']\nenv = ['SEED']\ncaches = ['target', '.godot']\nplaces = ['frost', 'here']\n");
        let r = read_remote(&d).unwrap().unwrap();
        assert_eq!(r.image, "docker/Dockerfile");
        assert_eq!(r.caches, ["target", ".godot"]);
        assert_eq!(also_inside("../plos-db/database").as_deref(), Some("/plos-db/database"));
        assert_eq!(also_inside("./../a/./b/").as_deref(), Some("/a/b"));
        assert_eq!(also_inside("../src2").as_deref(), Some("/src2"));
        for bad in ["data", "../src/x", "../../etc", "../../../x", "..", "../volumes/roms", "C:/x"] {
            assert_eq!(also_inside(bad), None, "{bad}");
        }
        assert_eq!((r.volumes, r.outputs, r.env), (vec!["roms".into()], vec!["out".into()], vec!["SEED".into()]));
        assert_eq!(r.places, Some(vec!["frost".into(), "here".into()]));
        assert!(!r.gpu);
        // What cannot be used is an error for the exec and a problem on the board.
        for (text, says) in [
            ("[remote]\nimage = '/etc/Dockerfile'\n", "image"),
            ("[remote]\nimage = 'Dockerfile'\noutputs = ['../up']\n", "outputs"),
            ("[remote]\nimage = 'Dockerfile'\ncaches = ['../target']\n", "caches"),
            ("[remote]\nimage = 'Dockerfile'\ncaches = ['.']\n", "caches"),
            ("[remote]\nimage = 'Dockerfile'\nalso = ['data']\n", "also"),
            ("[remote]\nimage = 'Dockerfile'\nalso = ['../../usr/share']\n", "also"),
            ("[remote]\nimage = 'Dockerfile'\nalso = ['/srv/data']\n", "also"),
            ("[remote]\nimage = 'Dockerfile'\nvolumes = ['no-dash']\n", "volumes"),
            ("[remote]\nimage = 'Dockerfile'\nenv = ['A=B']\n", "env"),
            ("[remote]\nimage = 'Dockerfile'\nplace = ['frost']\n", "unknown field"),
        ] {
            write(text);
            let e = read_remote(&d).unwrap_err();
            assert!(e.contains(says), "{text}: {e}");
            let (_, p) = parse(text);
            assert_eq!(p.len(), 1, "{text}");
            assert!(p[0].message.contains(says), "{text}: {p:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn of_two_repos_the_first_keeps_the_id() {
        let d = std::env::temp_dir().join(format!("yard-twice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for (repo, cmd) in [("zoo", "zoo"), ("app", "app")] {
            std::fs::create_dir_all(d.join(repo)).unwrap();
            std::fs::write(d.join(repo).join(MANIFEST_NAME), format!("[task.build]\nsteps = ['{cmd}']\n")).unwrap();
        }
        let at = |p: &str| d.join(p).to_string_lossy().replace('\\', "/");
        // However the config lists them.
        for scan in [vec![at("*")], vec![at("zoo"), at("app")]] {
            let found = discover(&Config { scan, ..Default::default() }, &mut LastGood::default());
            let build: Vec<&TaskDef> = found.tasks.iter().filter(|t| t.id == "build").collect();
            assert_eq!((build.len(), build[0].steps[0].cmd.as_str()), (1, "app"));
            let p = found.problems.iter().find(|p| p.message.contains("already defined")).unwrap();
            assert!(p.file.contains("zoo") && p.message.contains("app"), "{p:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_broken_file_counts_as_it_was() {
        let d = std::env::temp_dir().join(format!("yard-good-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("a.toml");
        let parse = |t: &str| toml::from_str::<RawManifest>(t).map(|m| m.task.len()).map_err(|e| e.to_string());
        let mut good = LastGood::default();
        assert_eq!(good.read(&f, parse), (None, None));
        std::fs::write(&f, "[task.oops").unwrap();
        let (n, why) = good.read(&f, parse);
        assert!(n.is_none() && why.is_some());
        std::fs::write(&f, "[task.a]\nrun = 'x'").unwrap();
        assert_eq!(good.read(&f, parse), (Some(1), None));
        assert!(good.take_changed() && !good.take_changed());
        // Also for the next daemon.
        let mut good: LastGood = serde_json::from_str(&serde_json::to_string(&good).unwrap()).unwrap();
        for broken in [&b"[task.a]\nrun = 'x"[..], b"\xff\xfe"] {
            std::fs::write(&f, broken).unwrap();
            let (n, why) = good.read(&f, parse);
            assert_eq!(n, Some(1));
            assert!(why.unwrap().contains("the last version that did"));
        }
        #[cfg(unix)]
        {
            // A link whose target is away for a moment.
            std::fs::remove_file(&f).unwrap();
            std::os::unix::fs::symlink(d.join("gone.toml"), &f).unwrap();
            assert_eq!(good.read(&f, parse).0, Some(1));
        }
        std::fs::remove_file(&f).unwrap();
        assert_eq!(good.read(&f, parse), (None, None));
        std::fs::write(&f, "nope").unwrap();
        assert_eq!(good.read(&f, parse).0, None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn script_headers() {
        let text = "#!/bin/bash\n# @yard.label  rotate wallpaper\n# @yard.tags   desk misc\n# @yard.alt    pkill -USR2 -f wallpaper.sh # ban current\npkill -USR1 -f wallpaper.sh\n";
        let mut p = vec![];
        let t = parse_script(text, Path::new("/home/u/.local/bin/wallpaper-next"), Path::new("/logs"), &mut p).unwrap();
        assert_eq!(t.id, "wallpaper-next");
        assert_eq!(t.label, "rotate wallpaper");
        assert_eq!(t.tags, vec!["desk", "misc"]);
        assert_eq!(t.variants[0].label, "ban current");
        assert_eq!(t.variants[0].steps.as_ref().unwrap()[0].cmd, "pkill -USR2 -f wallpaper.sh");
        assert_eq!(t.steps[0].cmd, "/home/u/.local/bin/wallpaper-next");
        assert!(t.schedule.is_none());
        let t = parse_script(
            "#!/bin/sh\n# @yard.schedule  every 30m\n# @yard.catch_up\necho hi\n",
            Path::new("/x/sync"),
            Path::new("/l"),
            &mut p,
        )
        .unwrap();
        assert_eq!(t.schedule.unwrap().text(), "every 30m");
        assert!(t.catch_up);
        assert!(parse_script("#!/bin/sh\necho hi\n", Path::new("/x/y"), Path::new("/l"), &mut p).is_none());
    }

    #[test]
    fn shot_field_inherits_overrides_and_validates() {
        let (t, p) = parse(
            r#"
            [defaults]
            shot = "out/default.png"
            steps = ["make"]
            [task.inh]
            [task.ovr]
            shot = "out/{scene}.png"
            [task.bad_empty]
            shot = "   "
            [task.bad_ctrl]
            shot = "out/a\nb.png"
            "#,
        );
        let get = |id: &str| t.iter().find(|t| t.id == id).unwrap().shot.clone();
        assert_eq!(get("inh").as_deref(), Some("out/default.png"));
        assert_eq!(get("ovr").as_deref(), Some("out/{scene}.png"));
        assert_eq!(get("bad_empty"), None);
        assert_eq!(get("bad_ctrl"), None);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p.iter().all(|p| p.message.contains("shot should be a path")), "{p:?}");

        let mut sp = vec![];
        let s =
            parse_script("#!/bin/bash\n# @yard.shot out/frame.png\necho hi\n", Path::new("/bin/cap"), Path::new("/logs"), &mut sp).unwrap();
        assert!(sp.is_empty(), "{sp:?}");
        assert_eq!(s.shot.as_deref(), Some("out/frame.png"));
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("/a/b"), "/a/b");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(unit_safe("a.b c"), "a_b_c");
    }
}
