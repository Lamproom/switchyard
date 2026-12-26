//! The file the daemon hands to the runner inside a unit.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yard_core::manifest::{Retry, Step, Watch};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSpec {
    pub run: u64,
    /// How many places it was sent to before this one, none of which could be
    /// reached. Part of the unit's name ([`unit_name`]).
    #[serde(default)]
    pub tries: usize,
    pub task: String,
    pub label: String,
    pub steps: Vec<Step>,
    pub run_cmd: Option<String>,
    pub log: PathBuf,
    pub retry: Option<Retry>,
    pub watch: Vec<Watch>,
    pub scratch: PathBuf,
    /// Program and flag that run a command string, e.g. ["bash", "-c"].
    #[serde(default)]
    pub shell: Vec<String>,
    /// The phase's environment is in a file beside this one.
    #[serde(default)]
    pub env_file: bool,
    /// An exec that runs on a place: the one step runs there, in Docker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteSpec>,
    /// A task with `image`: each step runs in a container of it here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerSpec>,
}

/// What a step of a task with `image` runs in.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ContainerSpec {
    pub image: String,
    /// Names of the run's variables the container gets: the task's own `env`
    /// and the `YARD_` ones that mean something inside it. Not the rest of the
    /// daemon's environment, whose PATH and HOME are this machine's.
    pub env: Vec<String>,
    /// The task's `mem`: the container runs under Docker, outside the unit
    /// and its cap, so it gets the cap itself.
    pub mem: Option<u64>,
    /// Marks the containers this daemon started ([`crate::remote::owner`]),
    /// so two daemons on one machine leave each other's alone.
    pub owner: String,
}

/// What the runner needs to run an exec on a place. On the machine that
/// asked for it, `peer` says where to send it; on the place itself, `served`
/// says what runs it here.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RemoteSpec {
    /// The place's name, as the machine that asked for it calls it.
    pub place: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer: Option<PeerDial>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served: Option<Served>,
    /// The repository's root (on the place, the stage's `src`), and the
    /// exec's directory inside it ('/'-separated, empty for the root).
    pub root: PathBuf,
    pub rel: String,
    /// The Dockerfile, relative to the root, and the repository's name.
    pub image: String,
    pub repo: String,
    pub outputs: Vec<String>,
    /// Folders, relative to the root, kept on the place between runs, and the
    /// name of the repository's folder of them there ([`crate::dispatch::cache_key`]).
    pub caches: Vec<String>,
    pub cache_key: String,
    /// Folders outside the repo, relative to the root, sent with the tree and
    /// mounted read only.
    pub also: Vec<String>,
    /// Names of the caller's variables the container gets.
    pub env: Vec<String>,
    /// Volume name and what the place mounts for it (on the machine that
    /// asks, the name alone: the place maps it).
    pub volumes: Vec<(String, String)>,
    pub mem: u64,
    pub gpu: bool,
    /// Marks the containers this daemon started.
    pub owner: String,
    /// The job has another lane to go to: one the place keeps queued past
    /// [`crate::dispatch::HELD_AFTER`] is taken back for it.
    pub recall: bool,
}

/// How the machine that asks reaches the place: its peer's attended link.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PeerDial {
    pub name: String,
    pub attended: Vec<String>,
    pub host: String,
    pub yard: String,
    /// This machine's name, which the place shows the job as coming from.
    pub from: String,
}

/// What the place runs a served exec with: its `[serve]` table, and the
/// stage the link put the tree in.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Served {
    pub work: String,
    pub docker: Vec<String>,
    pub uid: Option<u32>,
    pub gpu: Option<String>,
    pub stage: String,
    pub tag: String,
}

impl RunSpec {
    pub fn shell_command(&self, cmd: &str) -> std::process::Command {
        shell_command(&self.shell, cmd)
    }
}

/// A command string run through a shell such as `["bash", "-c"]`, or the
/// platform's default when `shell` is empty.
pub fn shell_command(shell: &[String], cmd: &str) -> std::process::Command {
    let shell = if shell.is_empty() { crate::supervise::default_shell() } else { shell.to_vec() };
    let mut c = std::process::Command::new(&shell[0]);
    c.args(&shell[1..]);
    #[cfg(windows)]
    {
        // cmd.exe parses its own command line; hand it over untouched.
        use std::os::windows::process::CommandExt;
        let prog = std::path::Path::new(&shell[0]).file_stem().map(|s| s.to_string_lossy().to_lowercase());
        if prog.as_deref() == Some("cmd") {
            c.raw_arg(cmd);
            return c;
        }
    }
    c.arg(cmd);
    c
}

pub fn exit_file(run: u64, phase: &str) -> PathBuf {
    yard_core::paths::runs_dir().join(format!("{run}.{phase}.exit"))
}

/// What a phase is called to the supervisor: its unit's or job's name. A run
/// sent on to another place keeps its number, and the unit of the try before
/// may still be ending, so each further try has a name of its own.
pub fn unit_name(task: &str, run: u64, tries: usize, phase: &str) -> String {
    let again = if tries > 0 { format!(".{}", tries + 1) } else { String::new() };
    format!("switchyard-{}-{run}{again}-{phase}", yard_core::manifest::unit_safe(task))
}

/// A phase's environment: private to the user, read and deleted by the runner
/// before it does anything else. The command line and a unit's properties can
/// be read by others, and an environment is where secrets live.
pub fn env_file(run: u64, phase: &str) -> PathBuf {
    yard_core::paths::runs_dir().join(format!("{run}.{phase}.env"))
}

/// Takes a phase's environment out of its file, next to the spec at `spec`.
pub fn take_env(spec: &Path, run: u64, phase: &str) -> std::io::Result<BTreeMap<String, String>> {
    let path = spec.with_file_name(format!("{run}.{phase}.env"));
    let text = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    serde_json::from_str(&text?).map_err(std::io::Error::other)
}

/// Whether the system can hold this variable at all.
pub fn env_ok(name: &str, value: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0']) && !value.contains('\0')
}

/// Writes a file only the user can read, replacing any old one in one step.
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let done = o.open(&tmp).and_then(|mut f| f.write_all(text.as_bytes())).and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Asks the runner of a run on a place to stop it there: the container is
/// stopped, its output still comes back.
pub fn stop_file(run: u64) -> PathBuf {
    yard_core::paths::runs_dir().join(format!("{run}.stop"))
}

pub fn spec_file(run: u64) -> PathBuf {
    yard_core::paths::runs_dir().join(format!("{run}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_environment_is_private_and_taken_once() {
        let d = std::env::temp_dir().join(format!("yard-env-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let spec = d.join("7.json");
        let env: BTreeMap<String, String> =
            [("PLAIN", "a b"), ("BASH_FUNC_x%%", "() {  echo hi\n}"), ("RAW", "  ~/x $HOME ")].map(|(k, v)| (k.into(), v.into())).into();
        let file = d.join("7.build.env");
        write_private(&file, &serde_json::to_string(&env).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(take_env(&spec, 7, "build").unwrap(), env);
        assert!(!file.exists());
        assert!(take_env(&spec, 7, "build").is_err());
        assert!(env_ok("BASH_FUNC_x%%", "() { :; }") && env_ok("A", ""));
        assert!(!env_ok("", "x") && !env_ok("=C:", "C:\\") && !env_ok("A", "\0"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
