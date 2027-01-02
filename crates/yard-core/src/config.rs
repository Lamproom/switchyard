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
    /// This machine takes execs from its peers; `None` takes none.
    pub serve: Option<ServeConfig>,
    /// What this machine offers a job that could run on a place.
    pub here: HereConfig,
    /// Serve the read-only summary over HTTP; `None` serves nothing.
    pub summary: Option<crate::summary::SummaryConfig>,
    /// Phone viewer server (`yard serve` / `yard pair`).
    pub phone: PhoneConfig,
    /// Optional local Roundhouse daemon socket for fleet health and live stats.
    pub roundhouse: RoundhouseConfig,
    /// Other machines' daemons this one keeps a link to.
    #[serde(rename = "peer")]
    pub peers: Vec<PeerConfig>,
}

/// `[phone]` in the config: the read-only HTTPS/HTTP viewer server (`yard serve`)
/// and pairing link (`yard pair`) for the Android app.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PhoneConfig {
    /// Address and port to listen on, e.g. "192.168.1.55:8447".
    pub listen: String,
    /// Address written into `yard pair` links; empty picks this machine's LAN IP.
    pub url: String,
    /// Optional PEM certificate and key: when both are set, `yard serve` speaks HTTPS.
    pub cert: String,
    pub key: String,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        PhoneConfig { listen: "0.0.0.0:8447".into(), url: String::new(), cert: String::new(), key: String::new() }
    }
}

/// Local Roundhouse daemon location for health bridging and `yard link`.
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RoundhouseConfig {
    /// Override the Roundhouse socket path (`rh.sock`).
    pub socket: Option<String>,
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

/// Another machine's Switchyard that takes execs from repos with a `[remote]`
/// table: a lane of the main line. A place is a peer: execs go to it over the
/// peer's attended link, and what it offers (its work folder, Docker, cores,
/// memory, volumes) is its own `[serve]` table, read live over the link.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlaceConfig {
    pub name: String,
    /// The `[[peer]]` that is this place; default the place's own name.
    #[serde(default)]
    pub peer: Option<String>,
    /// Scheduled work may run here: the way in needs no person (no broker
    /// grant). Off by default, so a place reached with an attended key only
    /// takes execs somebody is there for.
    #[serde(default)]
    pub unattended: bool,
    // What a place said of itself before it was a peer. Read so a config
    // from then still loads, and named as a problem: it is the peer's own
    // `[serve]` table now.
    #[serde(default)]
    ssh: Option<toml::Value>,
    #[serde(default)]
    host: Option<toml::Value>,
    #[serde(default)]
    work: Option<toml::Value>,
    #[serde(default)]
    docker: Option<toml::Value>,
    #[serde(default)]
    cores: Option<toml::Value>,
    #[serde(default)]
    mem: Option<toml::Value>,
    #[serde(default)]
    max_jobs: Option<toml::Value>,
    #[serde(default)]
    gpu: Option<toml::Value>,
    #[serde(default)]
    volumes: Option<toml::Value>,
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
/// The lane on a machine with `[serve]` that its peers' execs run in.
pub const SERVED: &str = "served";

impl PlaceConfig {
    /// A place on the peer of the same name.
    pub fn new(name: &str) -> PlaceConfig {
        PlaceConfig {
            name: name.into(),
            peer: None,
            unattended: false,
            ssh: None,
            host: None,
            work: None,
            docker: None,
            cores: None,
            mem: None,
            max_jobs: None,
            gpu: None,
            volumes: None,
        }
    }

    /// The `[[peer]]` it is.
    pub fn peer_name(&self) -> &str {
        self.peer.as_deref().unwrap_or(&self.name)
    }

    /// Keys left from before a place was a peer.
    pub fn old_keys(&self) -> Vec<&'static str> {
        [
            ("ssh", self.ssh.is_some()),
            ("host", self.host.is_some()),
            ("work", self.work.is_some()),
            ("docker", self.docker.is_some()),
            ("cores", self.cores.is_some()),
            ("mem", self.mem.is_some()),
            ("max_jobs", self.max_jobs.is_some()),
            ("gpu", self.gpu.is_some()),
            ("volumes", self.volumes.is_some()),
        ]
        .into_iter()
        .filter(|(_, set)| *set)
        .map(|(k, _)| k)
        .collect()
    }

    /// What keeps it from being used, if anything.
    pub fn problem(&self) -> Option<String> {
        let name_ok = !self.name.is_empty() && self.name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
        if !name_ok || self.name == HERE || self.name == SERVED {
            return Some(format!("place \"{}\": a name is letters, digits, '-' and '_', and not \"here\" or \"served\"", self.name));
        }
        None
    }
}

/// This machine as a place: it takes execs its peers send over their
/// attended links, and runs them in Docker in its own `served` lane.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServeConfig {
    /// Where runs keep their trees, caches and held output.
    pub work: String,
    /// How Docker is run.
    #[serde(default = "default_docker")]
    pub docker: Vec<String>,
    /// Who the containers run as; default the daemon's own user.
    #[serde(default)]
    pub uid: Option<u32>,
    /// Cores its jobs may use together; default half of what Docker reports.
    #[serde(default)]
    pub cores: Option<f32>,
    /// Memory its jobs may be capped at together; default half of Docker's.
    #[serde(default)]
    pub mem: Option<String>,
    #[serde(default = "default_place_jobs")]
    pub max_jobs: usize,
    /// What a `gpu = true` job gets ("nvidia"); none: such jobs go elsewhere.
    #[serde(default)]
    pub gpu: Option<String>,
    /// Names a repo asks for, mapped to a path here or an NFS export
    /// (`nfs://host/path`), mounted read only.
    #[serde(default)]
    pub volumes: std::collections::BTreeMap<String, String>,
}

impl ServeConfig {
    pub fn mem_bytes(&self) -> Option<u64> {
        self.mem.as_deref().and_then(parse_size)
    }

    /// What is wrong with it, if anything.
    pub fn problem(&self) -> Option<String> {
        if self.docker.is_empty() {
            return Some("[serve]: docker needs a program".into());
        }
        if !self.work.starts_with('/') {
            return Some("[serve]: work needs an absolute folder".into());
        }
        if self.mem.as_deref().is_some_and(|m| parse_size(m).is_none()) {
            return Some("[serve]: mem: expected a size like 48G".into());
        }
        for (v, src) in &self.volumes {
            if !crate::manifest::valid_volume(v) || !(src.starts_with('/') || src.starts_with("nfs://")) {
                return Some(format!("[serve]: volume {v}: a name maps to an absolute path or nfs://host/path"));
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
    /// When local Roundhouse health enters `act`, changes `act` reasons, or
    /// recovers from `act`, with `YARD_HEALTH_*` and `YARD_MACHINE` set.
    pub on_health: Option<String>,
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
            serve: None,
            here: HereConfig::default(),
            summary: None,
            phone: PhoneConfig::default(),
            roundhouse: RoundhouseConfig::default(),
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

/// A span such as "20m"; "never" or "0" is off, and one that does not
/// parse is `default`.
fn span_or_off(s: &str, default: f64) -> Option<f64> {
    match s.trim() {
        "never" | "0" | "off" => None,
        s => Some(crate::manifest::parse_span(s).filter(|v| *v > 0.0).unwrap_or(default)),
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
    /// Seconds: a job whose usual run is at most this long, and whose memory
    /// is known (learned or asked for), may start past jobs ahead of it that
    /// wait, when a lane has room for it. 0 keeps the queue strictly in order.
    pub quick: f64,
    /// Give every place a card and a track on the main line, idle ones
    /// too. Off: a place shows only while it has jobs, is down, or ran
    /// anything in the last hour.
    pub show_idle_places: bool,
    /// How long a heavy build may go with no new output and no CPU before
    /// it is called stalled: the board says so, and the line counts it at
    /// the cores it uses (none) rather than its usual ones, so a hung test
    /// no longer keeps a place full. "never" or "0" turns it off.
    pub stall: String,
    /// How long a stalled build is left before it is stopped, and fails
    /// saying so. A task with its own `timeout` is held to that instead.
    /// "never" or "0" only ever flags it.
    pub stall_stop: String,
    /// How long a heavy build with active CPU (or missing CPU outside setup)
    /// may go with no new log output before it is called stalled. "never" or
    /// "0" turns it off.
    pub stall_silent: String,
    /// Default wall-clock timeout backstop for `yard exec` runs that do not
    /// pass `--timeout`. "never" or "0" turns it off.
    pub exec_timeout: String,
}

impl Default for MainlineConfig {
    fn default() -> Self {
        MainlineConfig {
            min_free: "8G".into(),
            mem: "16G".into(),
            idle_cpu: true,
            nice: 19,
            share_cores: 4.0,
            max_jobs: 3,
            quick: 300.0,
            show_idle_places: false,
            stall: "20m".into(),
            stall_stop: "2h".into(),
            stall_silent: "1h".into(),
            exec_timeout: "4h".into(),
        }
    }
}

impl MainlineConfig {
    /// `stall` in seconds; None when it is off.
    pub fn stall_secs(&self) -> Option<f64> {
        span_or_off(&self.stall, 20.0 * 60.0)
    }
    /// `stall_stop` in seconds; None when it is off.
    pub fn stall_stop_secs(&self) -> Option<f64> {
        span_or_off(&self.stall_stop, 2.0 * 3600.0)
    }
    /// `stall_silent` in seconds; None when it is off.
    pub fn stall_silent_secs(&self) -> Option<f64> {
        span_or_off(&self.stall_silent, 3600.0)
    }
    /// `exec_timeout` in seconds; None when it is off.
    pub fn exec_timeout_secs(&self) -> Option<f64> {
        span_or_off(&self.exec_timeout, 4.0 * 3600.0)
    }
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
    /// Each is a peer with an attended link: execs go over it.
    pub fn usable_places(&self) -> (Vec<PlaceConfig>, Vec<String>) {
        let (mut ok, mut why) = (vec![], vec![]);
        let (peers, _) = self.usable_peers();
        for p in &self.places {
            let old = p.old_keys();
            if !old.is_empty() {
                why.push(format!(
                    "place \"{}\": {} belong to the peer's own [serve] table now (see Places); remove them here",
                    p.name,
                    old.join(", ")
                ));
            }
            let peer = peers.iter().find(|q| q.name == p.peer_name());
            match p.problem() {
                Some(w) => why.push(w),
                None if ok.iter().any(|o: &PlaceConfig| o.name == p.name) => why.push(format!("place \"{}\" is named twice", p.name)),
                None if peer.is_none() => {
                    why.push(format!("place \"{}\": no [[peer]] named \"{}\" to send its execs to", p.name, p.peer_name()))
                }
                None if peer.is_some_and(|q| q.attended.is_none()) => {
                    why.push(format!("place \"{}\": peer \"{}\" has no attended command, which execs go over", p.name, p.peer_name()))
                }
                None => ok.push(p.clone()),
            }
        }
        (ok, why)
    }

    /// The `[serve]` table when it can be used, and what is wrong with it.
    pub fn usable_serve(&self) -> (Option<ServeConfig>, Option<String>) {
        match &self.serve {
            Some(s) => match s.problem() {
                Some(w) => (None, Some(w)),
                None => (Some(s.clone()), None),
            },
            None => (None, None),
        }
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
            let s = p.to_string_lossy();
            if s.contains(['*', '?', '[']) {
                if let Ok(entries) = glob::glob(s.as_ref()) {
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
    fn places_are_peers_and_serve_is_what_a_place_offers() {
        let c: Config = toml::from_str(
            r#"
            [[place]]
            name = "frost"
            [[place]]
            name = "small"
            peer = "tank"
            unattended = true
            [[place]]
            name = "here"
            [[place]]
            name = "frost"
            [[place]]
            name = "lone"
            [[place]]
            name = "readonly"
            [[place]]
            name = "old"
            host = "yard@10.0.0.2"
            work = "/srv/yard"
            volumes = { roms = "/srv/roms" }
            [[peer]]
            name = "frost"
            host = "yard@10.0.0.2"
            attended = ["ssh"]
            [[peer]]
            name = "tank"
            host = "yard@10.0.0.3"
            attended = ["ssh"]
            [[peer]]
            name = "readonly"
            host = "x"
            [[peer]]
            name = "old"
            host = "x"
            attended = ["ssh"]
            [serve]
            work = "/srv/yard"
            docker = ["sudo", "-n", "docker"]
            uid = 3000
            cores = 12
            mem = "48G"
            volumes = { roms = "nfs://10.0.0.3/roms", art = "/srv/art" }
            [here]
            volumes = { roms = "~/roms" }
        "#,
        )
        .unwrap();
        let (ok, why) = c.usable_places();
        assert_eq!(ok.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["frost", "small", "old"]);
        assert_eq!((ok[1].peer_name(), ok[1].unattended), ("tank", true));
        assert_eq!(why.len(), 5, "{why:?}");
        assert!(why[0].contains("not \"here\""), "{why:?}");
        assert!(why[2].contains("no [[peer]] named \"lone\""), "{why:?}");
        assert!(why[3].contains("no attended command"), "{why:?}");
        assert!(why[4].starts_with("place \"old\": host, work, volumes belong to the peer's own [serve] table"), "{why:?}");
        let (serve, bad) = c.usable_serve();
        let serve = serve.unwrap();
        assert_eq!((serve.mem_bytes(), serve.cores, serve.uid, serve.max_jobs, bad), (Some(48 << 30), Some(12.0), Some(3000), 3, None));
        assert_eq!(c.here.volumes["roms"], "~/roms");
        let c: Config = toml::from_str("[serve]\nwork = \"rel\"\n").unwrap();
        assert!(c.usable_serve().1.unwrap().contains("absolute"));
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(toml::from_str::<Config>("scna = []").is_err());
    }

    #[test]
    fn mainline_stall_silent_and_exec_timeout() {
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c.mainline.stall_silent_secs(), Some(3600.0));
        assert_eq!(c.mainline.exec_timeout_secs(), Some(4.0 * 3600.0));

        let c: Config = toml::from_str("[mainline]\nstall_silent = \"45m\"\nexec_timeout = \"90m\"\n").unwrap();
        assert_eq!(c.mainline.stall_silent_secs(), Some(45.0 * 60.0));
        assert_eq!(c.mainline.exec_timeout_secs(), Some(90.0 * 60.0));

        for off in ["never", "0", "off"] {
            let c: Config = toml::from_str(&format!("[mainline]\nstall_silent = \"{off}\"\nexec_timeout = \"{off}\"\n")).unwrap();
            assert_eq!(c.mainline.stall_silent_secs(), None, "{off}");
            assert_eq!(c.mainline.exec_timeout_secs(), None, "{off}");
        }
    }
}
