//! `~/.config/switchyard/config.toml`.

use crate::paths;
use crate::size::parse_size;
use crate::Problem;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub scan: Vec<String>,
    pub scripts: Vec<String>,
    pub path_prepend: Vec<String>,
    pub env_passthrough: Vec<String>,
    pub log_dir: Option<String>,
    pub ok_flash: u64,
    pub terminal: Vec<String>,
    pub editor: Vec<String>,
    /// How steps run: the program and its "run this string" flag. Empty picks
    /// bash on Linux and macOS, and pwsh, powershell or cmd on Windows.
    pub shell: Vec<String>,
    pub mainline: MainlineConfig,
    pub board: BoardConfig,
    #[serde(rename = "tab")]
    pub tabs: Vec<TabConfig>,
    pub shelf: ShelfConfig,
    pub bar: BarConfig,
    /// The optional Inspection tab; `None` turns it and its scanning off.
    pub inspection: Option<crate::inspect::InspectionConfig>,
    /// systemd timers shown as read-only tiles (Linux).
    #[serde(rename = "timer")]
    pub timers: Vec<TimerConfig>,
    pub hooks: HooksConfig,
    /// Other machines that take execs off this one, filled in this order.
    #[serde(rename = "place")]
    pub places: Vec<PlaceConfig>,
    /// What this machine offers a job that could run on a place.
    pub here: HereConfig,
    /// Serve the read-only summary over HTTP; `None` serves nothing.
    pub summary: Option<crate::summary::SummaryConfig>,
    /// Other machines' daemons this one keeps a link to.
    #[serde(rename = "peer")]
    pub peers: Vec<PeerConfig>,
}

/// Another machine running Switchyard, read over a link (`yard link` there,
/// through `ssh`). See "Links" in docs/design.md.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    /// What its tasks are called by here: `<name>.<id>`.
    pub name: String,
    /// The command that reaches it, given the host and a command line: the
    /// read-only link's key, which needs nobody.
    #[serde(default = "default_ssh")]
    pub ssh: Vec<String>,
    pub host: String,
    /// How `yard` is run there, when its key forces no command.
    #[serde(default = "default_yard")]
    pub yard: String,
    /// The command for its attended link (starting, stopping and
    /// acknowledging its tasks), with the key that needs a person. None: it
    /// is only read from here.
    #[serde(default)]
    pub attended: Option<Vec<String>>,
    /// Runs `hooks.on_finish` and `hooks.on_missed` here for its runs too,
    /// as `<name>.<id>` with `YARD_PEER` set: how a machine with the to-do
    /// list files alarms for the others.
    #[serde(default)]
    pub hooks: bool,
}

fn default_yard() -> String {
    "yard".into()
}

impl PeerConfig {
    /// What is wrong with it, if anything.
    pub fn problem(&self) -> Option<String> {
        let name_ok = !self.name.is_empty() && self.name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
        if !name_ok || self.name == HERE {
            return Some(format!("peer \"{}\": a name is letters, digits, '-' and '_', and not \"here\"", self.name));
        }
        if self.ssh.is_empty()
            || self.host.is_empty()
            || self.yard.trim().is_empty()
            || self.attended.as_ref().is_some_and(|a| a.is_empty())
        {
            return Some(format!("peer \"{}\": needs a host, and ssh, attended and yard need a program", self.name));
        }
        None
    }
}

/// Another machine with Docker, reached over SSH, that runs execs from repos
/// with a `[remote]` table: a lane of the main line. Nothing about it is
/// built in; Switchyard never holds its key.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlaceConfig {
    pub name: String,
    /// The command that reaches it, given the host and a command line to run
    /// there: a plain `ssh`, or a wrapper that holds the key.
    #[serde(default = "default_ssh")]
    pub ssh: Vec<String>,
    /// What `ssh` connects to ("user@192.168.1.14").
    pub host: String,
    /// The folder on it where runs keep their trees and output.
    pub work: String,
    /// How Docker is run there.
    #[serde(default = "default_docker")]
    pub docker: Vec<String>,
    /// Cores its jobs may use together; default half of what Docker reports.
    #[serde(default)]
    pub cores: Option<f32>,
    /// Memory its jobs may be capped at together; default half of Docker's.
    #[serde(default)]
    pub mem: Option<String>,
    #[serde(default = "default_place_jobs")]
    pub max_jobs: usize,
    /// What a `gpu = true` job gets there ("nvidia"); none: such jobs skip it.
    #[serde(default)]
    pub gpu: Option<String>,
    /// Names a repo asks for, mapped to a path on the place or an NFS export
    /// (`nfs://host/path`), mounted read only.
    #[serde(default)]
    pub volumes: std::collections::BTreeMap<String, String>,
    /// Scheduled work may run here: the way in needs no person (no broker
    /// grant). Off by default, so a place reached with an attended key only
    /// takes execs somebody is there for.
    #[serde(default)]
    pub unattended: bool,
}

fn default_ssh() -> Vec<String> {
    vec!["ssh".into()]
}

fn default_docker() -> Vec<String> {
    vec!["docker".into()]
}

fn default_place_jobs() -> usize {
    3
}

/// Names a place cannot take, and `here`, the name of this machine as a lane.
pub const HERE: &str = "here";

impl PlaceConfig {
    pub fn mem_bytes(&self) -> Option<u64> {
        self.mem.as_deref().and_then(parse_size)
    }

    /// What is wrong with it, if anything.
    pub fn problem(&self) -> Option<String> {
        let name_ok = !self.name.is_empty() && self.name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
        if !name_ok || self.name == HERE {
            return Some(format!("place \"{}\": a name is letters, digits, '-' and '_', and not \"here\"", self.name));
        }
        if self.ssh.is_empty() || self.docker.is_empty() {
            return Some(format!("place \"{}\": ssh and docker need a program", self.name));
        }
        if self.host.is_empty() || !self.work.starts_with('/') {
            return Some(format!("place \"{}\": needs a host and an absolute work folder", self.name));
        }
        if self.mem.as_deref().is_some_and(|m| parse_size(m).is_none()) {
            return Some(format!("place \"{}\": mem: expected a size like 48G", self.name));
        }
        for (v, src) in &self.volumes {
            if !crate::manifest::valid_volume(v) || !(src.starts_with('/') || src.starts_with("nfs://")) {
                return Some(format!("place \"{}\": volume {v}: a name maps to an absolute path or nfs://host/path", self.name));
            }
        }
        None
    }
}

/// This machine, for jobs that may run on a place or here.
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HereConfig {
    /// The same volume names as the places', as local paths.
    pub volumes: std::collections::BTreeMap<String, String>,
}

/// Commands the daemon runs when something happens, through the configured
/// shell. Only the global config can set them, never a repo's manifest.
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HooksConfig {
    /// After every finished run (ok or failed, not stopped), with `YARD_*`
    /// variables describing it.
    pub on_finish: Option<String>,
    /// After a scheduled run that did not happen (a `missed` record), with
    /// the same variables and `YARD_OUTCOME=missed`.
    pub on_missed: Option<String>,
    /// When a probe goes down or comes back up, with `YARD_PROBE`,
    /// `YARD_STATUS` and the rest describing it.
    pub on_probe: Option<String>,
}

/// A systemd timer someone else installed, watched as a read-only tile.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TimerConfig {
    /// The timer unit, with or without `.timer`. User units are looked up
    /// first, then system ones.
    pub unit: String,
    pub id: Option<String>,
    pub label: Option<String>,
    pub description: Option<String>,
    #[serde(default = "timer_tags")]
    pub tags: Vec<String>,
}

/// The same tag `yard adopt cron` gives, so everything that runs on its own
/// shares one tab.
fn timer_tags() -> Vec<String> {
    vec!["scheduled".into()]
}

impl TimerConfig {
    /// `btrfs-scrub@data`, without `.timer`.
    pub fn name(&self) -> &str {
        self.unit.strip_suffix(".timer").unwrap_or(&self.unit)
    }

    /// The tile's id: `id`, or the unit's name with anything an id cannot
    /// hold turned into `-` (`btrfs-scrub@data` is `btrfs-scrub-data`).
    pub fn id(&self) -> String {
        if let Some(i) = &self.id {
            return i.clone();
        }
        let s: String = self.name().chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
        s.trim_matches('-').to_string()
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            scan: vec![],
            scripts: vec![],
            path_prepend: vec!["~/.local/bin".into(), "~/.cargo/bin".into()],
            env_passthrough: vec![],
            log_dir: None,
            ok_flash: 6,
            terminal: default_terminal(),
            editor: default_editor(),
            shell: vec![],
            mainline: MainlineConfig::default(),
            board: BoardConfig::default(),
            tabs: vec![],
            shelf: ShelfConfig::default(),
            bar: BarConfig::default(),
            inspection: None,
            timers: vec![],
            hooks: HooksConfig::default(),
            places: vec![],
            here: HereConfig::default(),
            summary: None,
            peers: vec![],
        }
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn default_terminal() -> Vec<String> {
    if cfg!(target_os = "macos") {
        strings(&["open", "-a", "Terminal"])
    } else if cfg!(windows) {
        strings(&["wt.exe", "--"])
    } else {
        strings(&["kitty", "--hold", "-e"])
    }
}

fn default_editor() -> Vec<String> {
    if cfg!(any(target_os = "macos", windows)) {
        strings(&["code", "--goto", "{file}:{line}"])
    } else {
        strings(&["kitty", "-e", "nvim", "+{line}", "{file}"])
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MainlineConfig {
    pub min_free: String,
    pub mem: String,
    pub idle_cpu: bool,
    pub nice: i32,
    /// Cores the line's builds may use between them before the next job
    /// waits for one to finish. A job joins a running one only while the
    /// line stays under this; 0 keeps one job at a time.
    pub share_cores: f32,
    /// Most jobs on the line at once.
    pub max_jobs: usize,
}

impl Default for MainlineConfig {
    fn default() -> Self {
        MainlineConfig { min_free: "8G".into(), mem: "16G".into(), idle_cpu: true, nice: 19, share_cores: 4.0, max_jobs: 3 }
    }
}

impl MainlineConfig {
    pub fn min_free_bytes(&self) -> u64 {
        parse_size(&self.min_free).unwrap_or(8 << 30)
    }
    pub fn mem_bytes(&self) -> u64 {
        parse_size(&self.mem).unwrap_or(16 << 30)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BoardConfig {
    pub width: u32,
    pub font: Option<String>,
    pub bar_namespace: String,
    /// Fraction of the monitor height the panel may use.
    pub max_height: f64,
    /// Gap between the bar and the panel, in pixels.
    pub gap: i32,
    /// The tab the board opens on.
    pub open_on: OpenOn,
}

impl Default for BoardConfig {
    fn default() -> Self {
        BoardConfig { width: 640, font: None, bar_namespace: "waybar".into(), max_height: 0.8, gap: 8, open_on: OpenOn::Overview }
    }
}

/// `[board] open_on`: the Overview every time, or the tab it was left on.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum OpenOn {
    #[default]
    Overview,
    Last,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TabConfig {
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShelfConfig {
    pub stale_days: u64,
    pub tools: String,
    pub binds: bool,
    #[serde(rename = "tool")]
    pub extra: Vec<ShelfTool>,
}

impl Default for ShelfConfig {
    fn default() -> Self {
        ShelfConfig { stale_days: 30, tools: "none".into(), binds: true, extra: vec![] }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ShelfTool {
    pub name: String,
    #[serde(default)]
    pub desc: String,
    /// Command to run instead of the bare name.
    #[serde(default)]
    pub cmd: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BarConfig {
    pub icon: String,
    /// Optional text per state; `{icon}` and `{count}` are replaced.
    pub format: std::collections::BTreeMap<String, String>,
    pub show_count: bool,
}

impl Default for BarConfig {
    fn default() -> Self {
        BarConfig { icon: "●".into(), format: Default::default(), show_count: true }
    }
}

impl Config {
    /// Loads the config file. A broken file yields the defaults plus a problem
    /// so the board can say what is wrong instead of refusing to start.
    pub fn load() -> (Config, Vec<Problem>) {
        Self::load_from(&paths::config_file())
    }

    /// As [`Config::load`], for a daemon that remembers the last version that
    /// parsed. False when there is none to go by: what comes back is made up.
    pub fn load_good(good: &mut crate::manifest::LastGood) -> (Config, Vec<Problem>, bool) {
        let path = paths::config_file();
        let (cfg, why) = good.read(&path, |t| toml::from_str::<Config>(t).map_err(|e| e.to_string().trim().to_string()));
        let known = cfg.is_some() || why.is_none();
        let problems = why.into_iter().map(|message| Problem { file: paths::tilde(&path), message }).collect();
        (cfg.unwrap_or_default(), problems, known)
    }

    pub fn load_from(path: &std::path::Path) -> (Config, Vec<Problem>) {
        match std::fs::read_to_string(path) {
            Err(_) => (Config::default(), vec![]),
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(c) => (c, vec![]),
                Err(e) => (Config::default(), vec![Problem { file: paths::tilde(path), message: e.to_string().trim().to_string() }]),
            },
        }
    }

    /// The places that can be used, in order, and what is wrong with the rest.
    pub fn usable_places(&self) -> (Vec<PlaceConfig>, Vec<String>) {
        let (mut ok, mut why) = (vec![], vec![]);
        for p in &self.places {
            match p.problem() {
                Some(w) => why.push(w),
                None if ok.iter().any(|o: &PlaceConfig| o.name == p.name) => why.push(format!("place \"{}\" is named twice", p.name)),
                None => ok.push(p.clone()),
            }
        }
        (ok, why)
    }

    /// The peers that can be linked, and what is wrong with the rest.
    pub fn usable_peers(&self) -> (Vec<PeerConfig>, Vec<String>) {
        let (mut ok, mut why) = (vec![], vec![]);
        for p in &self.peers {
            match p.problem() {
                Some(w) => why.push(w),
                None if ok.iter().any(|o: &PeerConfig| o.name == p.name) => why.push(format!("peer \"{}\" is named twice", p.name)),
                None => ok.push(p.clone()),
            }
        }
        (ok, why)
    }

    pub fn log_dir(&self) -> PathBuf {
        match &self.log_dir {
            Some(d) => paths::expand(d),
            None => paths::default_log_dir(),
        }
    }

    /// Where manifests may be. A pattern passes over linked git worktrees: the
    /// manifest there is a copy of its repo's. A directory named outright is
    /// always one.
    pub fn scan_dirs(&self) -> Vec<PathBuf> {
        let mut out = vec![];
        for pat in &self.scan {
            let p = paths::expand(pat);
            let s = p.to_string_lossy().to_string();
            if s.contains(['*', '?', '[']) {
                if let Ok(entries) = glob::glob(&s) {
                    for e in entries.flatten() {
                        if e.is_dir() && !linked_worktree(&e) {
                            out.push(e);
                        }
                    }
                }
            } else if p.is_dir() {
                out.push(p);
            }
        }
        out.sort();
        out.dedup();
        out
    }
}

/// A linked git worktree: its `.git` is a file that points into a repo's
/// `worktrees`. (A submodule's points into `modules`.)
fn linked_worktree(dir: &std::path::Path) -> bool {
    let git = dir.join(".git");
    if !git.is_file() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&git) else { return false };
    let Some(gitdir) = text.trim().strip_prefix("gitdir:") else { return false };
    let gitdir = dir.join(gitdir.trim());
    let Some(parent) = gitdir.parent().filter(|p| p.file_name().is_some_and(|n| n == "worktrees")) else { return false };
    // A bare repo's, or a submodule's own worktree, says so itself.
    parent.parent().and_then(|p| p.file_name()).is_some_and(|n| n == ".git") || gitdir.join("commondir").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_config() {
        let text = r#"
            scan = ["~/code/*"]
            scripts = ["~/.local/bin"]
            ok_flash = 4
            terminal = ["foot", "-e"]
            [mainline]
            min_free = "16G"
            mem = "12G"
            [board]
            width = 700
            font = "Iosevka"
            open_on = "last"
            [[tab]]
            name = "Games"
            tags = ["games"]
            [shelf]
            tools = "pacman"
            [[shelf.tool]]
            name = "tokei"
            desc = "count lines"
            [bar]
            icon = "S"
            [bar.format]
            failed = "{icon} {count}"
            [inspection]
            roots = ["~/code/*"]
            [inspection.severity]
            foreign_author = "act"
        "#;
        let c: Config = toml::from_str(text).unwrap();
        assert_eq!(c.ok_flash, 4);
        assert_eq!(c.mainline.min_free_bytes(), 16 << 30);
        assert_eq!(c.mainline.mem_bytes(), 12 << 30);
        assert_eq!(c.tabs[0].name, "Games");
        assert_eq!(c.shelf.extra[0].name, "tokei");
        assert_eq!(c.bar.format["failed"], "{icon} {count}");
        assert_eq!(c.board.bar_namespace, "waybar");
        assert_eq!(c.board.open_on, OpenOn::Last);
        assert_eq!(BoardConfig::default().open_on, OpenOn::Overview);
        assert!(toml::from_str::<Config>("[board]\nopen_on = \"grid\"").is_err());
        let i = c.inspection.unwrap();
        assert_eq!(i.roots, vec!["~/code/*"]);
        assert_eq!(i.severity("foreign_author"), crate::inspect::Severity::Act);
        assert!(toml::from_str::<Config>("").unwrap().inspection.is_none());
    }

    #[test]
    fn a_scan_passes_over_linked_worktrees() {
        let d = std::env::temp_dir().join(format!("yard-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let repo = |name: &str, git: Option<&str>| {
            std::fs::create_dir_all(d.join(name)).unwrap();
            match git {
                Some(text) => std::fs::write(d.join(name).join(".git"), text).unwrap(),
                None => std::fs::create_dir_all(d.join(name).join(".git")).unwrap(),
            }
        };
        repo("app", None);
        repo("app-fix", Some("gitdir: /code/app/.git/worktrees/app-fix\n"));
        repo("sub", Some("gitdir: ../app/.git/modules/sub\n"));
        // A submodule that happens to be called that.
        repo("odd", Some("gitdir: ../app/.git/modules/worktrees/odd\n"));
        std::fs::create_dir_all(d.join("bare.git/worktrees/b")).unwrap();
        std::fs::write(d.join("bare.git/worktrees/b/commondir"), "../..\n").unwrap();
        repo("from-bare", Some("gitdir: ../bare.git/worktrees/b\n"));
        std::fs::create_dir_all(d.join("plain")).unwrap();
        let at = |p: &str| d.join(p).to_string_lossy().replace('\\', "/");
        let names = |cfg: &Config| -> Vec<String> {
            cfg.scan_dirs().iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect()
        };
        let mut cfg = Config { scan: vec![at("*")], ..Default::default() };
        assert_eq!(names(&cfg), ["app", "bare.git", "odd", "plain", "sub"]);
        cfg.scan.push(at("app-fix"));
        assert_eq!(names(&cfg), ["app", "app-fix", "bare.git", "odd", "plain", "sub"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn places_and_here() {
        let c: Config = toml::from_str(
            r#"
            [[place]]
            name = "frost"
            ssh = ["vault", "exec", "--", "ssh"]
            host = "yard@10.0.0.2"
            work = "/srv/yard"
            docker = ["sudo", "-n", "docker"]
            cores = 12
            mem = "48G"
            volumes = { roms = "nfs://10.0.0.3/roms", art = "/srv/art" }
            [[place]]
            name = "small"
            host = "small"
            work = "/yard"
            [[place]]
            name = "here"
            host = "x"
            work = "/x"
            [[place]]
            name = "frost"
            host = "x"
            work = "relative"
            [here]
            volumes = { roms = "~/roms" }
        "#,
        )
        .unwrap();
        let (ok, why) = c.usable_places();
        assert_eq!(ok.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["frost", "small"]);
        assert_eq!(
            (ok[0].mem_bytes(), ok[0].cores, ok[1].ssh.clone(), ok[1].max_jobs),
            (Some(48 << 30), Some(12.0), vec!["ssh".into()], 3)
        );
        assert_eq!(why.len(), 2, "{why:?}");
        assert_eq!(c.here.volumes["roms"], "~/roms");
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(toml::from_str::<Config>("scna = []").is_err());
    }
}
