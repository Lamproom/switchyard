//! End to end: a real daemon in a throwaway directory, driven through the
//! CLI. Runs on Linux, macOS and Windows with each platform's native shell.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const YARD: &str = env!("CARGO_BIN_EXE_yard");

/// How many times longer than usual a wait may take before a test gives up:
/// `YARD_E2E_SLOW` when set (the pre-push hook's wine suite sets it), else
/// more as the load average passes the core count, where it can be read.
/// Only limits grow: a test that passes takes as long as it did.
fn slow() -> u64 {
    static SLOW: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SLOW.get_or_init(|| {
        if let Some(n) = std::env::var("YARD_E2E_SLOW").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
            return n.clamp(1, 10);
        }
        let load = std::fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|t| t.split_whitespace().next().and_then(|l| l.parse::<f64>().ok()))
            .unwrap_or(0.0);
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
        (1 + (load / cores) as u64).min(4)
    })
}

/// A wait's limit of `secs`, scaled by [`slow`].
fn limit(secs: u64) -> Duration {
    Duration::from_secs(secs * slow())
}

struct Sandbox {
    root: PathBuf,
    daemon: Option<Child>,
    /// A PATH of the test's own, for the daemon too.
    path: Option<String>,
    env: Vec<(String, String)>,
}

#[cfg(windows)]
mod cmds {
    pub const SHELL: &str = r#"["cmd", "/C"]"#;
    pub const OK: &str = "echo hello";
    pub const FAIL: &str = "echo error: the build broke & exit /b 3";
    pub const SH: [&str; 2] = ["cmd", "/C"];
    pub fn sleep(s: u32) -> String {
        format!("ping -n {} 127.0.0.1 > nul", s + 1)
    }
    /// A long run that says it is alive, line by line in `beat`.
    pub const BEAT: &str = "for /L %i in (1,1,120) do (echo x>> beat& ping -n 2 127.0.0.1 > nul)";
    /// A long run that prints, line by line, to its log.
    pub const CHATTER: &str = "for /L %i in (1,1,120) do (echo x& ping -n 2 127.0.0.1 > nul)";
    /// The script for this platform's shell.
    pub fn pick(_unix: &str, windows: &str) -> String {
        windows.into()
    }
    pub fn sleep_argv(s: u32) -> Vec<String> {
        ["ping", "-n", &(s + 1).to_string(), "127.0.0.1"].map(String::from).into()
    }
}

#[cfg(not(windows))]
mod cmds {
    pub const SHELL: &str = r#"["sh", "-c"]"#;
    pub const OK: &str = "echo hello";
    pub const FAIL: &str = "echo 'error: the build broke'; exit 3";
    pub const SH: [&str; 2] = ["sh", "-c"];
    pub fn sleep(s: u32) -> String {
        format!("sleep {s}")
    }
    /// A long run that says it is alive, line by line in `beat`.
    pub const BEAT: &str = "while :; do echo x >> beat; sleep 0.5; done";
    /// A long run that prints, line by line, to its log.
    pub const CHATTER: &str = "while :; do echo x; sleep 0.5; done";
    /// The script for this platform's shell.
    pub fn pick(unix: &str, _windows: &str) -> String {
        unix.into()
    }
    pub fn sleep_argv(s: u32) -> Vec<String> {
        ["sleep", &s.to_string()].map(String::from).into()
    }
}

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        let root = std::env::temp_dir().join(format!("yard-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["config/tasks.d", "state", "run", "work"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let toml_path = |p: &Path| p.to_string_lossy().replace('\\', "/");
        std::fs::write(
            root.join("config/config.toml"),
            format!(
                "shell = {}\nlog_dir = \"{}\"\nok_flash = 1\n[mainline]\nmin_free = \"1M\"\nmem = \"2G\"\n[shelf]\nbinds = false\n",
                cmds::SHELL,
                toml_path(&root.join("state/logs"))
            ),
        )
        .unwrap();
        let work = toml_path(&root.join("work"));
        std::fs::write(
            root.join("config/tasks.d/e2e.toml"),
            format!(
                r#"
[defaults]
dir = "{work}"

[task.good]
steps = ["{ok}"]

[task.bad]
steps = ["{fail}"]
errors = ["generic"]
notify = "never"

[task.heavy-a]
heavy = true
steps = ["{s6}"]

[task.heavy-b]
heavy = true
steps = ["{s2}"]

[task.light-a]
heavy = true
mem = "200M"
steps = ["{s6}"]

[task.light-b]
heavy = true
mem = "200M"
steps = ["{s2}"]

[task.light-c]
heavy = true
mem = "200M"
steps = ["{s2}"]

[task.huge]
heavy = true
mem = "100000G"
steps = ["{s2}"]

[task.server]
run = "{s60}"

[task.beat]
run = "{beat}"
"#,
                ok = cmds::OK,
                fail = cmds::FAIL.replace('"', "\\\""),
                s2 = cmds::sleep(2),
                s6 = cmds::sleep(6 * slow() as u32),
                s60 = cmds::sleep(60),
                beat = cmds::BEAT,
            ),
        )
        .unwrap();
        let mut sb = Sandbox { root, daemon: None, path: None, env: vec![] };
        sb.start();
        sb
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(YARD);
        // A run of the suite inside a Switchyard task (the scheduled platform
        // sweep) must not hand that run's YARD_TRIGGER or YARD_TASK to the
        // sandbox: an exec would count as scheduled work and refuse places.
        for (k, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("YARD_")) {
            c.env_remove(k);
        }
        c.env("SWITCHYARD_CONFIG_DIR", self.root.join("config"))
            .env("SWITCHYARD_STATE_DIR", self.root.join("state"))
            .env("SWITCHYARD_RUNTIME_DIR", self.root.join("run"));
        // The sandbox daemon shares the desktop's session bus, so a stub
        // notify-send keeps its runs off the real notification daemon.
        #[cfg(unix)]
        {
            let path = self.path.clone().or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
            c.env("PATH", format!("{}:{path}", self.quiet_bin().display()));
        }
        #[cfg(windows)]
        if let Some(p) = &self.path {
            c.env("PATH", p);
        }
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c
    }

    /// A folder holding no-op `notify-send`, `gdbus`, and `busctl` stubs.
    #[cfg(unix)]
    fn quiet_bin(&self) -> PathBuf {
        let bin = self.root.join("quiet-bin");
        std::fs::create_dir_all(&bin).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for name in ["notify-send", "gdbus", "busctl"] {
            let stub = bin.join(name);
            if !stub.exists() {
                std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
                std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        bin
    }

    fn start(&mut self) {
        let child = self.cmd().arg("daemon").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        self.daemon = Some(child);
        let start = Instant::now();
        while start.elapsed() < limit(10) {
            // Not `yard status`, which would start a daemon of its own.
            if self.request(r#"{"cmd":"ping"}"#).is_some_and(|r| r.contains("\"ok\":true")) {
                let gone = self.daemon.as_mut().unwrap().try_wait().unwrap();
                assert!(gone.is_none(), "another daemon answered: {gone:?}");
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("daemon did not come up");
    }

    fn stop_daemon(&mut self) {
        let _ = self.request(r#"{"cmd":"shutdown"}"#);
        if let Some(mut d) = self.daemon.take() {
            let start = Instant::now();
            while start.elapsed() < limit(5) {
                if d.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = d.kill();
            let _ = d.wait();
        }
    }

    fn request(&self, json: &str) -> Option<String> {
        let o = self.cmd().args(["__request", json]).output().ok()?;
        Some(String::from_utf8_lossy(&o.stdout).to_string())
    }

    fn run(&self, id: &str) -> String {
        let o = self.cmd().args(["run", id]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).to_string()
    }

    fn task(&self, id: &str) -> Value {
        let o = self.cmd().args(["ls", "--json"]).output().unwrap();
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        v.as_array().and_then(|a| a.iter().find(|t| t["id"] == id).cloned()).unwrap_or(Value::Null)
    }

    fn wait_for(&self, id: &str, phases: &[&str], secs: u64) -> Value {
        let start = Instant::now();
        loop {
            let t = self.task(id);
            if phases.iter().any(|p| t["phase"] == *p) {
                return t;
            }
            if start.elapsed() > limit(secs) {
                panic!("{id} never reached {phases:?}: {t}");
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        for id in ["server", "beat"] {
            let _ = self.cmd().args(["stop", id]).output();
        }
        self.stop_daemon();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn tasks_run_fail_queue_and_survive_a_restart() {
    let mut sb = Sandbox::new("main");

    // A passing task flashes ok, then goes idle with an ok result.
    sb.run("good");
    sb.wait_for("good", &["ok", "idle"], 30);
    let t = sb.wait_for("good", &["idle"], 30);
    assert_eq!(t["last"]["outcome"], "ok");

    // A failing task finds its error line.
    sb.run("bad");
    let t = sb.wait_for("bad", &["failed"], 30);
    assert!(t["error"]["text"].as_str().unwrap_or("").contains("the build broke"), "{t}");
    assert!(t["message"].as_str().unwrap_or("").contains("exit 3"), "{t}");

    // Two heavy tasks share the main line: the second waits for the first.
    sb.run("heavy-a");
    let out = sb.run("heavy-b");
    assert!(out.contains("queued"), "{out}");
    assert_eq!(sb.task("heavy-b")["phase"], "queued");
    sb.wait_for("heavy-b", &["building"], 30);
    assert_ne!(sb.task("heavy-a")["phase"], "building");
    sb.wait_for("heavy-b", &["ok", "idle"], 30);

    // A long run survives a daemon restart and can still be stopped.
    let beats = |sb: &Sandbox| std::fs::metadata(sb.root.join("work/beat")).map(|m| m.len()).unwrap_or(0);
    let beating = |sb: &Sandbox| {
        let before = beats(sb);
        std::thread::sleep(Duration::from_millis(2600));
        beats(sb) > before
    };
    sb.run("beat");
    sb.wait_for("beat", &["running"], 30);
    sb.stop_daemon();
    assert!(beating(&sb), "the run ended with the daemon");
    sb.start();
    sb.wait_for("beat", &["running"], 15);
    // Long enough for a daemon that cannot find it to have given it up.
    assert!(beating(&sb), "the run ended when the daemon came back");
    assert_eq!(sb.task("beat")["phase"], "running");
    sb.cmd().args(["stop", "beat"]).output().unwrap();
    let t = sb.wait_for("beat", &["idle"], 30);
    assert_eq!(t["last"]["outcome"], "stopped");
    assert!(!beating(&sb), "the run went on after it was stopped");

    // Every finished run is in the history, with its own log kept.
    let o = sb.cmd().args(["history", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&o.stdout).unwrap();
    let recs = h["records"].as_array().unwrap();
    assert!(recs.len() >= 5, "{h}");
    let bad = recs.iter().find(|r| r["task"] == "bad").unwrap();
    assert_eq!(bad["outcome"], "failed");
    assert!(bad["error"]["text"].as_str().unwrap_or("").contains("the build broke"));
    assert!(std::path::Path::new(bad["log"].as_str().unwrap()).exists());
    assert!(!h["days"].as_array().unwrap().is_empty());
}

fn git(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn inspection_reads_repos_and_clears_merged_branches() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let sb = Sandbox::new("inspect");
    let repo = sb.root.join("repos/app");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&repo, &["init", "-q"]));
    std::fs::write(repo.join("a.txt"), "a").unwrap();
    assert!(git(&repo, &["add", "."]));
    assert!(git(&repo, &["commit", "-q", "-m", "fix: start"]));
    assert!(git(&repo, &["branch", "done"]));

    // Off until configured.
    let off = sb.cmd().args(["inspect"]).output().unwrap();
    assert!(!off.status.success());
    assert!(String::from_utf8_lossy(&off.stderr).contains("Inspection is off"));

    let cfg = sb.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!("[inspection]\nroots = [\"{}/*\"]\n", sb.root.join("repos").to_string_lossy().replace('\\', "/")));
    std::fs::write(&cfg, text).unwrap();
    sb.cmd().arg("reload").output().unwrap();

    let read = || -> Value {
        let o = sb.cmd().args(["inspect", "--json"]).output().unwrap();
        serde_json::from_slice(&o.stdout).unwrap_or(Value::Null)
    };
    let start = Instant::now();
    let app = loop {
        let v = read();
        let app = v["repos"].as_array().and_then(|a| a.iter().find(|r| r["name"] == "app").cloned());
        if let Some(app) = app.filter(|a| !a["signals"].is_null()) {
            break app;
        }
        assert!(start.elapsed() < limit(30), "app never appeared: {v}");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(app["tags"], serde_json::json!(["local"]));
    assert_eq!(app["status"]["merged_branches"], serde_json::json!(["done"]));
    assert_eq!(app["lamp"], "tidy");
    assert_eq!(app["signals"]["hotspots"][0]["file"], "a.txt");
    assert_eq!(app["signals"]["hotspots"][0]["fixes"], 1);

    let o = sb.cmd().args(["inspect", "app", "--delete-branches"]).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stdout).contains("Deleted 1 merged branch"), "{o:?}");
    let start = Instant::now();
    loop {
        let v = read();
        let app = v["repos"].as_array().and_then(|a| a.iter().find(|r| r["name"] == "app").cloned()).unwrap_or(Value::Null);
        if app["status"]["merged_branches"] == serde_json::json!([]) {
            assert_eq!(app["lamp"], "clear");
            break;
        }
        assert!(start.elapsed() < limit(30), "the branch stayed: {app}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn schedules_catch_up_and_adopt_cron() {
    let mut sb = Sandbox::new("schedule");
    // Both tasks last ran two hours ago, so a slot came round since. The
    // strict one's time is an hour ago, so it cannot come round mid-test.
    sb.stop_daemon();
    let past = chrono::Local::now() - chrono::TimeDelta::hours(1);
    let strict = format!("{} {} * * *", chrono::Timelike::minute(&past), chrono::Timelike::hour(&past));
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/sched.toml"),
        format!(
            r#"
[defaults]
dir = "{work}"
notify = "never"

[task.nightly]
schedule = "hourly"
catch_up = true
steps = ["{ok}"]

[task.strict]
schedule = "{strict}"
steps = ["{ok}"]
"#,
            ok = cmds::OK
        ),
    )
    .unwrap();
    let then = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() - 7200.0;
    std::fs::write(
        sb.root.join("state/state.json"),
        format!(r#"{{"tasks":{{"nightly":{{"runs":[{then}]}},"strict":{{"runs":[{then}]}}}}}}"#),
    )
    .unwrap();
    sb.start();

    // The catch_up task runs by itself; the other waits for its next slot.
    let start = Instant::now();
    let t = loop {
        let t = sb.task("nightly");
        if t["last"]["outcome"] == "ok" {
            break t;
        }
        assert!(start.elapsed() < limit(30), "nightly never caught up: {t}");
        std::thread::sleep(Duration::from_millis(150));
    };
    assert_eq!(t["schedule"], "hourly");
    let strict = sb.task("strict");
    assert!(strict["last"].is_null(), "{strict}");
    // Nothing says a daemon had planned that slot: it is not known as missed.
    assert!(strict["overdue"].is_null(), "{strict}");
    assert!(strict["next_run"].as_f64().unwrap() > then + 7200.0, "{strict}");
    assert!(strict["next_label"].as_str().unwrap().contains(':'), "{strict}");

    let o = sb.cmd().args(["history", "nightly", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(h["records"][0]["trigger"], "schedule", "{h}");

    // A crontab becomes an overlay of scheduled tasks; cron itself is not touched.
    let tab = sb.root.join("crontab.txt");
    std::fs::write(
        &tab,
        "MAILTO=\"\"\n# sync the notes repo\n@hourly /home/u/bin/cron-notes-sync.sh\n0 3 * * * $HOME/bin/backup.sh --all\n@reboot /usr/bin/thing\n",
    )
    .unwrap();
    let o = sb.cmd().args(["adopt", "cron", "--from"]).arg(&tab).output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{o:?}");
    assert!(out.contains("with 2 tasks"), "{out}");
    assert!(out.contains("left out: @reboot"), "{out}");
    assert!(out.contains("  0 3 * * * $HOME/bin/backup.sh --all"), "{out}");
    sb.cmd().arg("reload").output().unwrap();
    let t = sb.task("notes-sync");
    assert_eq!(t["schedule"], "hourly", "{t}");
    assert_eq!(t["description"], "sync the notes repo", "{t}");
    assert_eq!(sb.task("backup")["schedule"], "0 3 * * *");

    // A second adopt never overwrites the first.
    let o = sb.cmd().args(["adopt", "cron", "--from"]).arg(&tab).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("already exists"));
}

#[test]
fn one_off_runs_fire_survive_restarts_and_cancel() {
    let mut sb = Sandbox::new("once");
    let at = |id: &str, when: &str| {
        let o = sb.cmd().args(["run", id, "--at", when]).output().unwrap();
        assert!(o.status.success(), "{o:?}");
        String::from_utf8_lossy(&o.stdout).to_string()
    };

    // A run booked two seconds out happens by itself and counts as scheduled.
    let out = at("good", "in 2s");
    assert!(out.contains("runs once at"), "{out}");
    let start = Instant::now();
    loop {
        let t = sb.task("good");
        if t["last"]["outcome"] == "ok" {
            assert!(t["next_run"].is_null(), "{t}");
            break;
        }
        assert!(start.elapsed() < limit(30), "the one-off never ran: {t}");
        std::thread::sleep(Duration::from_millis(150));
    }
    let o = sb.cmd().args(["history", "good", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(h["records"][0]["trigger"], "schedule", "{h}");

    // A booking survives a restart, and stop cancels it.
    at("bad", "in 1h");
    sb.stop_daemon();
    sb.start();
    assert!(sb.task("bad")["next_label"].as_str().unwrap_or("").ends_with(" once"), "{}", sb.task("bad"));
    let o = sb.cmd().args(["stop", "bad"]).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stdout).contains("cancelled"), "{o:?}");
    assert!(sb.task("bad")["next_run"].is_null());
    assert!(sb.task("bad")["last"].is_null());

    // Nonsense and the past are refused before they reach the daemon.
    assert!(!sb.cmd().args(["run", "good", "--at", "whenever"]).output().unwrap().status.success());
    assert!(!sb.cmd().args(["run", "good", "--at", "2001-01-01 00:00"]).output().unwrap().status.success());
}

#[test]
fn a_run_past_its_timeout_fails_saying_so() {
    let sb = Sandbox::new("timeout");
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/slow.toml"),
        format!("[task.slow]\ndir = \"{work}\"\nnotify = \"never\"\ntimeout = \"2s\"\nsteps = [\"{}\"]\n", cmds::sleep(60)),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let start = Instant::now();
    sb.run("slow");
    until("the timeout", 30, || outcomes(&sb, "slow") == ["failed"]);
    assert!(start.elapsed() < limit(25), "{:?}", start.elapsed());
    let o = sb.cmd().args(["history", "slow", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&o.stdout).unwrap();
    let message = h["records"][0]["message"].as_str().unwrap_or("").to_string();
    assert!(message.contains("ran past its 2s timeout"), "{h}");

    // A timeout that is not a time is a problem, and the task still runs.
    std::fs::write(
        sb.root.join("config/tasks.d/slow.toml"),
        format!("[task.slow]\ndir = \"{work}\"\ntimeout = \"soon\"\nsteps = [\"{}\"]\n", cmds::OK),
    )
    .unwrap();
    let o = sb.cmd().arg("reload").output().unwrap();
    let ls = sb.cmd().arg("ls").output().unwrap();
    assert!(String::from_utf8_lossy(&ls.stderr).contains("timeout \"soon\""), "{o:?} {ls:?}");
}

/// A heavy build with no new output and no CPU is called stalled, then
/// stopped, and fails saying so; one that prints is left alone. A hung
/// test kept a place full for 61 hours in 2026-12.
#[test]
fn a_stalled_build_is_flagged_then_stopped() {
    let mut sb = Sandbox::new("stall");
    sb.stop_daemon();
    let cfg = sb.root.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap().replace("[mainline]\n", "[mainline]\nstall = \"2s\"\nstall_stop = \"6s\"\n");
    std::fs::write(&cfg, text).unwrap();
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/quiet.toml"),
        format!(
            "[task.quiet]\ndir = \"{work}\"\nheavy = true\nnotify = \"never\"\nsteps = [\"{}\"]\n\n\
             [task.chatty]\ndir = \"{work}\"\nheavy = true\nnotify = \"never\"\nsteps = [{}]\n",
            cmds::sleep(60),
            toml_str(cmds::CHATTER),
        ),
    )
    .unwrap();
    sb.start();
    let start = Instant::now();
    sb.run("quiet");
    sb.run("chatty");
    until("the stall", 30, || sb.task("quiet")["stalled"].is_number());
    assert!(sb.task("quiet")["message"].as_str().unwrap_or("").starts_with("stalled: no output or CPU for"), "{}", sb.task("quiet"));
    until("the stop", 30, || outcomes(&sb, "quiet") == ["failed"]);
    assert!(start.elapsed() < limit(30), "{:?}", start.elapsed());
    let o = sb.cmd().args(["history", "quiet", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&o.stdout).unwrap();
    let message = h["records"][0]["message"].as_str().unwrap_or("").to_string();
    assert!(message.starts_with("stalled: no output or CPU for") && message.ends_with("; stopped"), "{h}");
    // Its output keeps the other one a build.
    let chatty = sb.task("chatty");
    assert_eq!(chatty["phase"], "building", "{chatty}");
    assert!(chatty["stalled"].is_null(), "{chatty}");
    sb.cmd().args(["stop", "chatty"]).output().unwrap();
}

/// A task with `image` runs its steps in a container of it: the task's
/// directory mounted where it is, this user's ids, the task's own variables
/// and not the daemon's; a stopped run leaves no container behind. Skipped
/// where Docker or a small image is not at hand (nothing is pulled).
#[test]
#[cfg(target_os = "linux")]
fn a_task_with_an_image_runs_its_steps_in_a_container() {
    let image = "busybox:1.37";
    let have = Command::new("docker").args(["image", "inspect", image]).output().is_ok_and(|o| o.status.success());
    if !have {
        eprintln!("skipped: no docker or no {image} here");
        return;
    }
    let sb = Sandbox::new("container");
    let work = sb.root.join("work");
    let w = work.to_string_lossy();
    std::fs::write(
        sb.root.join("config/tasks.d/boxed.toml"),
        format!(
            "[task.boxed]\ndir = \"{w}\"\nnotify = \"never\"\nimage = \"{image}\"\nenv = {{ GREETING = \"from the box\" }}\n\
             steps = ['echo \"$GREETING $YARD_TRIGGER [$SWITCHYARD_STATE_DIR]\" > said.txt', 'id -u > uid.txt', 'test -e /.dockerenv']\n\n\
             [task.boxed-slow]\ndir = \"{w}\"\nnotify = \"never\"\nimage = \"{image}\"\nsteps = [\"sleep 300\"]\n\n\
             [task.boxed-server]\ndir = \"{w}\"\nimage = \"{image}\"\nrun = \"sleep 1\"\n"
        ),
    )
    .unwrap();
    let o = sb.cmd().arg("reload").output().unwrap();
    let ls = sb.cmd().arg("ls").output().unwrap();
    assert!(String::from_utf8_lossy(&ls.stderr).contains("image is for its steps"), "{o:?} {ls:?}");

    sb.run("boxed");
    until("the boxed run", 60, || outcomes(&sb, "boxed") == ["ok"]);
    let said = std::fs::read_to_string(work.join("said.txt")).unwrap();
    assert_eq!(said.trim(), "from the box manual []", "the task's own variables, not the daemon's");
    let uid = std::fs::read_to_string(work.join("uid.txt")).unwrap();
    let me = unsafe { libc::getuid() };
    assert_eq!(uid.trim(), me.to_string());

    // Stopped, it leaves nothing running.
    sb.run("boxed-slow");
    sb.wait_for("boxed-slow", &["building"], 30);
    let mine = || {
        let o = Command::new("docker").args(["ps", "-aq", "--filter", "label=yard.task=boxed-slow"]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    until("its container", 30, || !mine().is_empty());
    assert!(sb.cmd().args(["stop", "boxed-slow"]).output().unwrap().status.success());
    until("no container", 40, || mine().is_empty());
}

/// The read-only summary: one GET, JSON, only to the networks allowed (and
/// this machine); nothing else is served.
#[test]
fn the_summary_answers_only_what_it_should_to_whom_it_should() {
    let mut sb = Sandbox::new("summary");
    sb.stop_daemon();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let cfg = sb.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!("[summary]\nlisten = \"0.0.0.0:{port}\"\nallow = [\"203.0.113.0/24\", \"the lan\"]\nname = \"testbox\"\n"));
    std::fs::write(&cfg, text).unwrap();
    sb.start();
    let ls = sb.cmd().arg("ls").output().unwrap();
    assert!(String::from_utf8_lossy(&ls.stderr).contains("summary.allow \"the lan\""), "{ls:?}");
    let ask = |host: &str, req: &str| -> String {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect((host, port)).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };
    let get = |path: &str| ask("127.0.0.1", &format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n"));
    until("the listener", 10, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());

    let r = get("/summary");
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let body: Value = serde_json::from_str(r.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let m = &body["machines"][0];
    assert_eq!(m["name"], "testbox");
    assert_eq!(m["lamp"], "amber", "a problem in a file: {body}");

    // A failure turns it red, here and in `yard summary`.
    sb.run("bad");
    until("bad fails", 20, || outcomes(&sb, "bad") == ["failed"]);
    let body: Value = serde_json::from_str(get("/").split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["machines"][0]["lamp"], "red");
    assert_eq!(body["machines"][0]["failing"][0]["id"], "bad", "{body}");
    let o = sb.cmd().arg("summary").output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    let cli: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(cli["machines"][0]["failing"][0]["id"], "bad");

    // Every task with its last runs, for a page of jobs.
    sb.run("good");
    until("good ran", 20, || outcomes(&sb, "good") == ["ok"]);
    let body = |path: &str| -> Value { serde_json::from_str(get(path).split("\r\n\r\n").nth(1).unwrap_or("")).unwrap_or(Value::Null) };
    let m = body("/summary")["machines"][0].clone();
    let job = |m: &Value, id: &str| m["jobs"].as_array().and_then(|j| j.iter().find(|j| j["id"] == id).cloned()).unwrap_or(Value::Null);
    let good = job(&m, "good");
    assert_eq!((good["kind"].as_str(), good["state"].as_str()), (Some("task"), Some("idle")), "{m}");
    assert!(good["schedule"].is_null() && good["next_at"].is_null(), "{good}");
    assert_eq!((good["last"]["ok"].as_bool(), good["last"]["exit"].as_i64()), (Some(true), Some(0)), "{good}");
    assert!(good["last"]["ended"].as_f64() >= good["last"]["at"].as_f64() && good["last"]["error"].is_null(), "{good}");
    assert_eq!(good["runs"].as_array().map(Vec::len), Some(1), "{good}");
    let bad = job(&m, "bad");
    assert_eq!((bad["last"]["ok"].as_bool(), bad["last"]["exit"].as_i64()), (Some(false), Some(3)), "{bad}");
    assert!(bad["last"]["error"].as_str().unwrap_or("").contains("the build broke"), "{bad}");
    assert_eq!(bad["runs"][0]["ok"], false, "{bad}");
    assert!(job(&m, "server")["last"].is_null(), "never run: {m}");

    // Every probe with its last day, and the changes of the last week.
    std::fs::write(
        sb.root.join("config/tasks.d/probes.toml"),
        format!(
            "[probe.alive]\ncmd = {}\nevery = \"10s\"\n\n[probe.broken]\ncmd = {}\nevery = \"10s\"\nfails = 1\n",
            toml_str(cmds::OK),
            toml_str(cmds::FAIL)
        ),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let probe =
        |m: &Value, id: &str| m["probe_list"].as_array().and_then(|j| j.iter().find(|j| j["id"] == id).cloned()).unwrap_or(Value::Null);
    until("the probes checked", 20, || {
        let m = &body("/summary")["machines"][0];
        probe(m, "alive")["status"] == "up" && probe(m, "broken")["status"] == "down"
    });
    let m = body("/summary")["machines"][0].clone();
    let alive = probe(&m, "alive");
    assert_eq!((alive["kind"].as_str(), alive["target"].as_str()), (Some("cmd"), Some(cmds::OK)), "{alive}");
    assert_eq!((alive["every_s"].as_f64(), alive["fails"].as_u64()), (Some(10.0), Some(2)), "{alive}");
    assert!(alive["ms"].is_number() && alive["after"].is_null() && alive["message"].is_null(), "{alive}");
    let hours = alive["hours"].as_array().unwrap();
    assert_eq!(hours.len(), 24, "{alive}");
    assert_eq!(hours[23]["worst"], "up", "{alive}");
    assert!(hours[23]["ms_p50"].is_number() && hours[0]["worst"].is_null(), "{alive}");
    let broken = probe(&m, "broken");
    assert!(broken["message"].as_str().unwrap_or("").contains("the build broke"), "{broken}");
    assert_eq!(broken["hours"][23]["worst"], "down", "{broken}");
    let c = &m["probe_changes"][0];
    assert_eq!((c["id"].as_str(), c["from"].as_str(), c["to"].as_str()), (Some("broken"), Some("unknown"), Some("down")), "{m}");
    // The hours outlive a restart.
    sb.stop_daemon();
    sb.start();
    until("the listener again", 10, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
    let m = body("/summary")["machines"][0].clone();
    assert_eq!(probe(&m, "alive")["hours"][23]["worst"], "up", "{m}");
    assert_eq!(m["probe_changes"][0]["id"], "broken", "{m}");

    // The end of a task's log, as text.
    let r = get("/log/testbox/good?n=2");
    assert!(r.starts_with("HTTP/1.1 200") && r.contains("text/plain"), "{r}");
    let lines: Vec<&str> = r.split("\r\n\r\n").nth(1).unwrap().lines().collect();
    assert_eq!((lines.len(), lines[0]), (2, "hello"), "{r}");
    assert!(get("/log/testbox/bad").contains("the build broke"));
    assert!(get("/log/testbox/nothing").starts_with("HTTP/1.1 404"));
    assert!(get("/log/elsewhere/good").starts_with("HTTP/1.1 404"));
    assert!(get("/log/testbox").starts_with("HTTP/1.1 404"));

    // Nothing else, and nothing but a GET.
    assert!(get("/logs/bad").starts_with("HTTP/1.1 404"));
    assert!(ask("127.0.0.1", "POST /summary HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 405"));
    assert!(ask("127.0.0.1", "POST /log/testbox/good HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 405"));

    // From another address, not on the list: refused. Skipped where this
    // machine has no address but loopback.
    let mine = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|u| u.connect("192.0.2.1:9").and_then(|()| u.local_addr()));
    let other = mine.ok().map(|a| a.ip().to_string()).filter(|ip| ip != "0.0.0.0" && !ip.starts_with("127."));
    if let Some(a) = other {
        let r = ask(&a, "GET /summary HTTP/1.1\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 403"), "from {a}: {r}");
    }
}

/// `yard link`, the far end of a link: requests in, whole lines out. It
/// reads state and History, refuses control unless attended, and refuses the
/// rest outright, before the daemon hears of it.
#[test]
fn a_link_reads_and_only_an_attended_one_acts() {
    let sb = Sandbox::new("link");
    sb.run("good");
    until("good ran", 20, || outcomes(&sb, "good") == ["ok"]);
    let talk = |args: &[&str], lines: &[&str]| -> Vec<Value> {
        use std::io::Write;
        let mut c = sb.cmd();
        c.arg("link").args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        let mut child = c.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        for l in lines {
            writeln!(stdin, "{l}").unwrap();
        }
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    };
    let o = sb.cmd().args(["history", "good", "--json"]).output().unwrap();
    let run = serde_json::from_slice::<Value>(&o.stdout).unwrap()["records"][0]["run"].as_u64().unwrap();
    let past = format!(r#"{{"cmd":"log","id":"good","run":{run}}}"#);
    let r = talk(
        &[],
        &[
            r#"{"cmd":"snapshot"}"#,
            r#"{"cmd":"runs","after":0}"#,
            r#"{"cmd":"run","id":"good"}"#,
            r#"{"cmd":"reload"}"#,
            r#"not json"#,
            r#"{"cmd":"log","id":"good"}"#,
            &past,
        ],
    );
    assert_eq!(r.len(), 7, "{r:?}");
    // Its log, and one run's copy of it.
    assert!(r[5]["log"]["text"].as_str().unwrap_or("").contains("hello"), "{}", r[5]);
    assert!(r[6]["log"]["text"].as_str().unwrap_or("").contains("hello"), "{}", r[6]);
    assert!(r[0]["snapshot"]["tasks"].as_array().is_some_and(|t| t.iter().any(|t| t["id"] == "good")), "{}", r[0]);
    assert!(r[1]["runs"].as_array().is_some_and(|a| a.iter().any(|x| x["task"] == "good")), "{}", r[1]);
    assert!(r[2]["error"].as_str().unwrap_or("").contains("attended"), "{}", r[2]);
    assert!(r[3]["error"].as_str().unwrap_or("").contains("may not"), "{}", r[3]);
    assert!(r[4]["error"].as_str().unwrap_or("").contains("bad request"), "{}", r[4]);
    // Nothing reached the daemon: good ran once.
    assert_eq!(outcomes(&sb, "good"), ["ok"]);

    // Attended, the same run goes through.
    let r = talk(&["--attended"], &[r#"{"cmd":"run","id":"good"}"#]);
    assert_eq!(r[0]["ok"], true, "{:?}", r);
    until("good ran again", 20, || outcomes(&sb, "good").len() == 2);
}

/// Two daemons linked: A dials B through its `ssh` (here a script that runs
/// `yard link` with B's folders), shows B's state, tasks and probes, copies
/// its History, reads its logs, says when B goes away (keeping what it last
/// showed, across a restart too) and links again when it is back.
#[test]
#[cfg(unix)]
fn a_peer_is_linked_copied_lost_and_found_again() {
    let mut b = Sandbox::new("peer-b");
    let mut a = Sandbox::new("peer-a");
    a.stop_daemon();
    b.run("good");
    until("good ran on b", 20, || outcomes(&b, "good") == ["ok"]);
    std::fs::write(b.root.join("config/tasks.d/probes.toml"), "[probe.itself]\ncmd = \"true\"\nevery = \"10s\"\nfails = 1\n").unwrap();
    b.cmd().arg("reload").output().unwrap();
    let fake = a.root.join("fake-ssh");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nshift\nexport SWITCHYARD_CONFIG_DIR='{}' SWITCHYARD_STATE_DIR='{}' SWITCHYARD_RUNTIME_DIR='{}'\nexec sh -c \"$1\"\n",
            b.root.join("config").display(),
            b.root.join("state").display(),
            b.root.join("run").display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = a.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    let heard = a.root.join("heard.txt");
    let hook = format!("echo \"$YARD_TASK $YARD_OUTCOME $YARD_PEER\" >> '{}'", heard.display());
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    text.push_str(&format!(
        "[hooks]\non_finish = {}\n\n[summary]\nlisten = \"127.0.0.1:{port}\"\nname = \"ay\"\n\n[[peer]]\nname = \"bee\"\nssh = [{}]\nhost = \"b.example\"\nyard = {}\nhooks = true\n",
        toml_str(&hook),
        toml_str(&fake.to_string_lossy()),
        toml_str(YARD)
    ));
    std::fs::write(&cfg, text).unwrap();
    a.start();
    let get = |path: &str| -> String {
        use std::io::{Read, Write};
        let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else { return String::new() };
        let _ = s.write_all(format!("GET {path} HTTP/1.1\r\n\r\n").as_bytes());
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };
    let peer = |a: &Sandbox| -> Value {
        let o = a.cmd().args(["peers", "--json"]).output().unwrap();
        serde_json::from_slice::<Value>(&o.stdout).ok().and_then(|v| v.get(0).cloned()).unwrap_or(Value::Null)
    };
    until("bee linked", 20, || peer(&a)["state"] == "up" && peer(&a)["runs"].as_u64().unwrap_or(0) >= 1);
    let p = peer(&a);
    assert_eq!(p["summary"]["lamp"], "green", "{p}");
    assert!(p["summary"]["tasks"].as_u64().unwrap_or(0) > 0, "{p}");
    let copied = std::fs::read_to_string(a.root.join("state/peers/bee/runs.jsonl")).unwrap();
    assert!(copied.contains("\"task\":\"good\""), "{copied}");
    // Its tasks, as a board here shows them, and its probes.
    let task = |p: &Value, id: &str| p["tasks"].as_array().and_then(|t| t.iter().find(|t| t["id"] == id).cloned()).unwrap_or(Value::Null);
    assert_eq!(task(&p, "bee.good")["machine"], "bee", "{p}");
    assert_eq!(task(&p, "bee.good")["last"]["outcome"], "ok", "{p}");
    until("bee's probe", 20, || {
        peer(&a)["probes"].as_array().is_some_and(|v| v.iter().any(|x| x["id"] == "itself" && x["status"] == "up"))
    });
    // Its jobs and probes in the summary, with their runs and hours as it
    // keeps them, and a log read over the link.
    let summary =
        |a: &Sandbox| -> Value { serde_json::from_slice(&a.cmd().arg("summary").output().unwrap().stdout).unwrap_or(Value::Null) };
    let sum = summary(&a);
    let bee = &sum["machines"][1];
    let good = bee["jobs"].as_array().and_then(|j| j.iter().find(|j| j["id"] == "good").cloned()).unwrap_or(Value::Null);
    assert_eq!((good["last"]["ok"].as_bool(), good["runs"].as_array().map(Vec::len)), (Some(true), Some(1)), "{sum}");
    let itself = bee["probe_list"].as_array().and_then(|p| p.iter().find(|p| p["id"] == "itself").cloned()).unwrap_or(Value::Null);
    assert_eq!((itself["status"].as_str(), itself["hours"].as_array().map(Vec::len)), (Some("up"), Some(24)), "{sum}");
    assert_eq!(itself["hours"][23]["worst"], "up", "{sum}");
    let r = get("/log/bee/good");
    assert!(r.starts_with("HTTP/1.1 200") && r.contains("\nhello\n"), "{r}");
    assert!(get("/log/bee/nothing").starts_with("HTTP/1.1 404"));
    let o = a.cmd().args(["log", "bee.good"]).output().unwrap();
    assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("hello"), "{o:?}");
    let o = a.cmd().args(["log", "bee.nothing"]).output().unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("no task named"), "{o:?}");

    // A run that fails there turns its lamp red here, and is copied once.
    b.run("bad");
    until("bee red", 20, || peer(&a)["summary"]["lamp"] == "red");
    until("bad copied", 20, || peer(&a)["runs"].as_u64() == Some(2));
    let sum: Value = serde_json::from_slice(&a.cmd().arg("summary").output().unwrap().stdout).unwrap();
    assert_eq!(sum["machines"][1]["name"], "bee", "{sum}");
    assert_eq!(sum["machines"][1]["failing"][0]["id"], "bad", "{sum}");
    // The hooks here heard of the new run, not of what was copied at first.
    until("the hook", 10, || std::fs::read_to_string(&heard).is_ok_and(|t| !t.is_empty()));
    assert_eq!(std::fs::read_to_string(&heard).unwrap().trim(), "bee.bad failed bee");

    // A client that follows only the peers is told at once and on a change.
    let peers = {
        use std::io::{BufRead, Write};
        let mut s = std::os::unix::net::UnixStream::connect(a.root.join("run/yard.sock")).unwrap();
        s.set_read_timeout(Some(limit(20))).unwrap();
        s.write_all(b"{\"cmd\":\"subscribe\",\"kind\":\"peers\"}\n").unwrap();
        let mut lines = std::io::BufReader::new(s).lines();
        move || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() }
    };
    let mut peers = peers;
    assert_eq!(peers(), serde_json::json!({"event": "peers", "peers": [{"name": "bee", "host": "b.example", "state": "up"}]}));

    // Gone, then back.
    b.stop_daemon();
    until("bee unreachable", 20, || peer(&a)["state"] == "down");
    let said = peers();
    assert!(said["peers"][0]["state"] == "down" && said["peers"][0]["reason"].is_string(), "{said}");
    let o = a.cmd().arg("peers").output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stdout).contains("unreachable since"), "{o:?}");
    let sum: Value = serde_json::from_slice(&a.cmd().arg("summary").output().unwrap().stdout).unwrap();
    assert_eq!(sum["machines"][1]["lamp"], "grey", "{sum}");
    // Its lists as it last sent them.
    assert!(sum["machines"][1]["jobs"].as_array().is_some_and(|j| j.iter().any(|j| j["id"] == "bad")), "{sum}");
    assert!(get("/log/bee/good").starts_with("HTTP/1.1 503"));
    // Its tiles stay, dimmed, and its log is out of reach.
    assert!(task(&peer(&a), "bee.bad")["unreachable"].is_number(), "{}", peer(&a));
    let o = a.cmd().args(["log", "bee.good"]).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("bee is unreachable since"), "{o:?}");
    // What it last showed outlives a restart here.
    a.stop_daemon();
    a.start();
    assert_eq!(task(&peer(&a), "bee.bad")["phase"], "failed", "{}", peer(&a));
    assert_eq!(peer(&a)["probes"][0]["id"], "itself", "{}", peer(&a));
    // A record it wrote late, under a time before the last one copied, as a
    // watched timer's is.
    let theirs = b.root.join("state/history/runs.jsonl");
    let text = std::fs::read_to_string(&theirs).unwrap();
    let mut late: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    late["task"] = "late".into();
    late["run"] = 1.into();
    late["ended"] = (late["ended"].as_f64().unwrap() - 30.0).into();
    std::fs::write(&theirs, format!("{text}{late}\n")).unwrap();
    b.start();
    until("bee linked again", 40, || peer(&a)["state"] == "up");
    until("the late one copied", 20, || peer(&a)["runs"].as_u64() == Some(3));
    // Nothing copied twice.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(peer(&a)["runs"].as_u64(), Some(3));

    // Its tasks run from here only over an attended link, which needs a grant.
    let run_good = |a: &Sandbox| a.cmd().args(["run", "bee.good"]).output().unwrap();
    let o = run_good(&a);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("only read from here"), "{o:?}");
    let refused = a.root.join("no-grant");
    std::fs::write(
        &refused,
        "#!/bin/sh\necho '{\"error\":\"no_grant\",\"names\":[\"YARD_SSH_KEY\"],\"ask_human\":\"broker grant YARD_SSH_KEY --for 1h\"}' >&2\nexit 77\n",
    )
    .unwrap();
    std::fs::set_permissions(&refused, std::fs::Permissions::from_mode(0o755)).unwrap();
    let with_attended = |cmd: &Path| {
        let text = std::fs::read_to_string(&cfg).unwrap();
        let text = text.split("attended = ").next().unwrap().trim_end().to_string();
        std::fs::write(&cfg, format!("{text}\nattended = [{}]\n", toml_str(&cmd.to_string_lossy()))).unwrap();
        a.cmd().arg("reload").output().unwrap();
    };
    with_attended(&refused);
    let o = run_good(&a);
    assert!(String::from_utf8_lossy(&o.stderr).contains("bee: needs a grant for YARD_SSH_KEY"), "{o:?}");
    with_attended(&fake);
    let o = run_good(&a);
    assert!(o.status.success(), "{o:?}");
    until("good ran again on bee", 20, || outcomes(&b, "good").len() == 2);
    assert!(a.cmd().args(["ack", "bee.bad"]).output().unwrap().status.success());
    until("bad acknowledged on bee", 10, || b.task("bad")["phase"] != "failed");
}

/// Probes record only changes: down once, held behind what they depend on,
/// up again, each change told to `hooks.on_probe`.
#[test]
fn probes_say_when_something_goes_down_and_comes_back() {
    let mut sb = Sandbox::new("probes");
    sb.stop_daemon();
    // A port nothing listens on yet.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::fs::write(
        sb.root.join("config/tasks.d/probes.toml"),
        format!(
            "[probe.port]\ntcp = \"127.0.0.1:{port}\"\nevery = \"10s\"\nfails = 2\n\n\
             [probe.behind]\ncmd = \"exit 3\"\nevery = \"10s\"\nfails = 1\nafter = \"port\"\n\n\
             [probe.broken]\nping = \"a\"\ntcp = \"b:1\"\n"
        ),
    )
    .unwrap();
    let heard = sb.root.join("probes.txt");
    let heard_s = heard.to_string_lossy().replace('\\', "/");
    let hook = if cfg!(windows) {
        format!("echo %YARD_PROBE% %YARD_STATUS% >> \"{heard_s}\"")
    } else {
        format!("echo \"$YARD_PROBE $YARD_STATUS\" >> '{heard_s}'")
    };
    let cfg = sb.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!("[hooks]\non_probe = {}\n", toml_str(&hook)));
    std::fs::write(&cfg, text).unwrap();
    sb.start();
    let probes = |sb: &Sandbox| -> Value {
        let o = sb.cmd().args(["probes", "--json"]).output().unwrap();
        serde_json::from_slice(&o.stdout).unwrap_or(Value::Null)
    };
    let status = |v: &Value, id: &str| {
        v.as_array()
            .and_then(|a| a.iter().find(|p| p["id"] == id))
            .map(|p| p["status"].as_str().unwrap_or("").to_string())
            .unwrap_or_default()
    };
    let ls = sb.cmd().arg("ls").output().unwrap();
    assert!(String::from_utf8_lossy(&ls.stderr).contains("probe \"broken\": needs exactly one of"), "{ls:?}");

    // Down at its second failure. The one behind it counts as down at its
    // first, before the port is down, and is held all the same: the port is
    // failing, so the failure is the port's news.
    until("port down", 25, || status(&probes(&sb), "port") == "down");
    until("behind held", 25, || status(&probes(&sb), "behind") == "held");
    let o = sb.cmd().arg("probes").output().unwrap();
    assert_eq!(o.status.code(), Some(1), "a probe is down: {o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("held behind port"), "{out}");

    // Up again when the port answers. The one behind it, still failing, is
    // news only now: down, after the port's own changes. Each change is told
    // once.
    let _listening = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    until("port up", 25, || status(&probes(&sb), "port") == "up");
    until("behind down", 25, || status(&probes(&sb), "behind") == "down");
    until("the hooks", 10, || std::fs::read_to_string(&heard).unwrap_or_default().lines().count() >= 3);
    let lines: Vec<String> = std::fs::read_to_string(&heard).unwrap().lines().map(|l| l.trim().to_string()).collect();
    assert_eq!(lines, ["port down", "port up", "behind down"]);
    let changes = std::fs::read_to_string(sb.root.join("state/probes.jsonl")).unwrap();
    assert_eq!(changes.lines().count(), 3, "{changes}");
    assert!(changes.contains("\"down_secs\""), "{changes}");

    // A restart neither says again that it is down nor forgets that it was.
    sb.stop_daemon();
    sb.start();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(status(&probes(&sb), "behind"), "down");
    assert_eq!(std::fs::read_to_string(&heard).unwrap().lines().count(), 3);
}

/// The bar is red for a probe that is down and says a broken file, and a check
/// that leaves something running goes on being checked.
#[test]
#[cfg(unix)]
fn the_bar_counts_probes_and_broken_files_and_a_check_outlives_what_it_left() {
    let sb = Sandbox::new("beside");
    let status =
        || -> Value { serde_json::from_slice(&sb.cmd().args(["status", "--json"]).output().unwrap().stdout).unwrap_or(Value::Null) };
    let flag = sb.root.join("up");
    std::fs::write(&flag, "").unwrap();
    std::fs::write(
        sb.root.join("config/tasks.d/leaves.toml"),
        format!("[probe.leaves]\ncmd = \"sleep 300 & test -e '{}'\"\nevery = \"10s\"\nfails = 1\n", flag.display()),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let probe = || -> String {
        let v: Value = serde_json::from_slice(&sb.cmd().args(["probes", "--json"]).output().unwrap().stdout).unwrap_or(Value::Null);
        v[0]["status"].as_str().unwrap_or("").to_string()
    };
    until("it up", 20, || probe() == "up");
    assert_eq!(status()["class"], "idle", "{}", status());

    let broken = sb.root.join("config/tasks.d/broken.toml");
    std::fs::write(&broken, "[task.x\n").unwrap();
    until("the file to count", 20, || {
        sb.cmd().arg("reload").output().unwrap();
        status()["class"] == "overdue"
    });
    assert_eq!(status()["problems"].as_array().map(Vec::len), Some(1), "{}", status());
    let o = sb.cmd().args(["doctor", "--json"]).output().unwrap();
    let said: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((o.status.code(), said["ok"].as_bool()), (Some(1), Some(false)), "{said}");
    std::fs::remove_file(&broken).unwrap();
    sb.cmd().arg("reload").output().unwrap();

    std::fs::remove_file(&flag).unwrap();
    until("it down", 40, || probe() == "down");
    until("the bar red", 10, || status()["class"] == "failed");
    assert_eq!(status()["down"][0], "leaves", "{}", status());
}

/// Scheduled work may not lean on a person's broker grant: a scheduled run
/// that broker refused says so, one started by hand does not, and each run
/// knows what started it.
#[test]
#[cfg(unix)]
fn a_scheduled_run_refused_a_grant_says_so() {
    let sb = Sandbox::new("no-grant");
    let work = sb.root.join("work").to_string_lossy().to_string();
    std::fs::write(
        sb.root.join("config/tasks.d/grant.toml"),
        format!(
            r#"
[task.pull]
dir = "{work}"
notify = "never"
steps = ["echo trigger=$YARD_TRIGGER; echo '{{\"error\":\"no_grant\",\"names\":[\"NAS_ROOT_SSH_KEY\"],\"ask_human\":\"broker grant NAS_ROOT_SSH_KEY --for 1h\"}}' >&2; exit 77"]
"#
        ),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let last = |sb: &Sandbox| {
        let o = sb.cmd().args(["history", "pull", "--json"]).output().unwrap();
        let h: Value = serde_json::from_slice(&o.stdout).unwrap();
        h["records"].as_array().unwrap().last().cloned().unwrap_or(Value::Null)
    };

    sb.run("pull");
    until("the run by hand", 30, || outcomes(&sb, "pull").len() == 1);
    let r = last(&sb);
    assert_eq!(r["trigger"], "manual", "{r}");
    assert!(!r["message"].as_str().unwrap_or("").contains("grant"), "{r}");

    book(&sb, "pull", "in 1s");
    until("the scheduled run", 30, || outcomes(&sb, "pull").len() == 2);
    let r = last(&sb);
    assert_eq!(r["trigger"], "schedule", "{r}");
    let message = r["message"].as_str().unwrap_or("");
    assert!(message.contains("needed a broker grant for NAS_ROOT_SSH_KEY, and scheduled work may not use one"), "{r}");
    let log = std::fs::read_to_string(sb.root.join("state/logs/pull.log")).unwrap_or_default();
    assert!(log.contains("trigger=schedule"), "{log}");
}

#[test]
fn watched_timers_name_what_they_cannot_find() {
    let sb = Sandbox::new("timers");
    let cfg = sb.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str("[[timer]]\nunit = \"yard-e2e-no-such-unit.timer\"\nlabel = \"missing\"\n");
    std::fs::write(&cfg, text).unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let want = if cfg!(target_os = "linux") { "no such timer" } else { "Linux only" };
    let start = Instant::now();
    loop {
        let o = sb.cmd().arg("ls").output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr).to_string();
        if err.contains(want) {
            break;
        }
        assert!(start.elapsed() < limit(20), "no problem about the timer: {err}");
        std::thread::sleep(Duration::from_millis(200));
    }
    if cfg!(target_os = "linux") {
        let t = sb.task("yard-e2e-no-such-unit");
        assert_eq!(t["watched"], true, "{t}");
        assert_eq!(t["label"], "missing");
        assert_eq!(t["tags"], serde_json::json!(["scheduled"]));
    }
}

#[test]
fn the_finish_hook_hears_every_finished_run() {
    let sb = Sandbox::new("hooks");
    let out = sb.root.join("hook.txt");
    let out_s = out.to_string_lossy().replace('\\', "/");
    let hook = if cfg!(windows) {
        // A digit right before >> would be read as a handle number: keep a space.
        format!("echo %YARD_TASK% %YARD_OUTCOME% %YARD_TRIGGER% %YARD_CODE% >> \"{out_s}\"")
    } else {
        format!("echo \"$YARD_TASK $YARD_OUTCOME $YARD_TRIGGER $YARD_CODE $YARD_ERROR\" >> '{out_s}'")
    };
    let cfg = sb.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!("[hooks]\non_finish = {}\n", toml_str(&hook)));
    std::fs::write(&cfg, text).unwrap();
    sb.cmd().arg("reload").output().unwrap();

    sb.run("good");
    sb.wait_for("good", &["ok", "idle"], 30);
    sb.run("bad");
    sb.wait_for("bad", &["failed"], 30);
    let start = Instant::now();
    let lines = loop {
        let t = std::fs::read_to_string(&out).unwrap_or_default();
        if t.lines().count() >= 2 {
            break t;
        }
        let log = std::fs::read_to_string(sb.root.join("state/hooks.log")).unwrap_or_default();
        assert!(start.elapsed() < limit(20), "the hook did not run twice: {t:?}\nhooks.log:\n{log}");
        std::thread::sleep(Duration::from_millis(150));
    };
    assert!(lines.lines().any(|l| l.trim() == "good ok manual 0"), "{lines}");
    let bad = lines.lines().find(|l| l.starts_with("bad ")).unwrap_or_default();
    assert!(bad.starts_with("bad failed manual 3"), "{lines}");
    if !cfg!(windows) {
        assert!(bad.contains("the build broke"), "{lines}");
    }

    // A failing hook is a problem on the board, not a silent one.
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text = text.replace(&format!("on_finish = {}", toml_str(&hook)), "on_finish = \"exit 7\"");
    std::fs::write(&cfg, text).unwrap();
    sb.cmd().arg("reload").output().unwrap();
    sb.run("good");
    let start = Instant::now();
    loop {
        let o = sb.cmd().arg("ls").output().unwrap();
        if String::from_utf8_lossy(&o.stderr).contains("hooks.on_finish failed") {
            break;
        }
        assert!(start.elapsed() < limit(20), "no hook problem: {o:?}");
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[test]
fn targets_say_what_each_place_has() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let sb = Sandbox::new("targets");
    let repo = sb.root.join("repos/game");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&repo, &["init", "-q"]));
    let commit = |n: &str| {
        std::fs::write(repo.join("f.txt"), n).unwrap();
        assert!(git(&repo, &["add", "."]));
        assert!(git(&repo, &["commit", "-q", "-m", n]));
    };
    commit("one");
    let dir = repo.to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/targets.toml"),
        format!(
            "[task.ship]\ndir = \"{dir}\"\nsteps = [\"{ok}\"]\ntarget = \"deck\"\n\n[task.web]\ndir = \"{dir}\"\nsteps = [\"{ok}\"]\ntarget = \"web\"\n\n[task.odd]\ndir = \"{dir}\"\nsteps = [\"{ok}\"]\ntarget = \"Steam Deck\"\n\n[task.slow]\ndir = \"{dir}\"\nsteps = [\"{slow}\"]\ntarget = \"slow\"\n",
            ok = cmds::OK,
            slow = cmds::sleep(30)
        ),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let ls = sb.cmd().arg("ls").output().unwrap();
    assert!(String::from_utf8_lossy(&ls.stderr).contains("target \"Steam Deck\""), "{ls:?}");

    // `yard where --json`: the repo's row and one target's state, once it settles.
    let target = |name: &str, want: &str| -> Value {
        let start = Instant::now();
        loop {
            let o = sb.cmd().args(["where", "--json"]).output().unwrap();
            let v: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
            let t = v[0]["targets"].as_array().and_then(|a| a.iter().find(|t| t["name"] == name).cloned()).unwrap_or(Value::Null);
            if t["state"] == want {
                return t;
            }
            assert!(start.elapsed() < limit(20), "{name} never became {want}: {v}");
            std::thread::sleep(Duration::from_millis(150));
        }
    };
    target("web", "never");

    // A good run puts its commit there.
    sb.run("ship");
    sb.wait_for("ship", &["ok", "idle"], 30);
    let t = target("deck", "head");
    assert_eq!(t["task"], "ship");
    assert!(t["sha"].as_str().is_some_and(|s| !s.is_empty()), "{t}");

    // A failure after it shows until the next good one, which `yard mark` can record.
    let o = sb.cmd().args(["mark", "ship", "--failed", "deck offline"]).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    assert_eq!(target("deck", "failed")["failed"], "deck offline");
    // A mark moves the lamp as a run would.
    let t = sb.wait_for("ship", &["failed"], 5);
    assert_eq!(t["message"], "deck offline", "{t}");
    assert!(sb.cmd().args(["mark", "ship"]).output().unwrap().status.success());
    sb.wait_for("ship", &["ok"], 5);
    sb.wait_for("ship", &["idle"], 20);
    assert!(sb.cmd().args(["mark", "ship", "--failed", "deck offline"]).output().unwrap().status.success());
    sb.wait_for("ship", &["failed"], 5);
    // A rerun that is stopped does not undo the failure.
    sb.run("slow");
    sb.wait_for("slow", &["building"], 20);
    assert!(sb.cmd().args(["stop", "slow"]).output().unwrap().status.success());
    sb.wait_for("slow", &["idle"], 20);
    assert!(sb.cmd().args(["mark", "slow", "--failed", "asleep"]).output().unwrap().status.success());
    sb.run("slow");
    sb.wait_for("slow", &["building"], 20);
    assert!(sb.cmd().args(["stop", "slow"]).output().unwrap().status.success());
    sb.wait_for("slow", &["failed"], 20);
    assert!(sb.cmd().args(["ack", "slow"]).output().unwrap().status.success());
    assert_eq!(target("slow", "failed")["failed"], "asleep");
    commit("two");
    commit("three");
    let o = sb.cmd().args(["mark", "ship", "--commit", "HEAD~1"]).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    assert_eq!(target("deck", "behind")["behind"], 1);
    let o = sb.cmd().args(["mark", "ship"]).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    target("deck", "head");
    // What is there is not the head when the tree had more than it.
    std::fs::write(repo.join("f.txt"), "not committed").unwrap();
    sb.run("ship");
    let t = target("deck", "head+dirty");
    assert_eq!(t["dirty"], 1, "{t}");
    let table = String::from_utf8_lossy(&sb.cmd().arg("where").output().unwrap().stdout).to_string();
    assert!(table.contains("head+dirty (1 uncommitted") && !table.contains("at head"), "{table}");
    assert!(sb.cmd().args(["mark", "ship"]).output().unwrap().status.success());
    target("deck", "head+dirty");
    assert!(sb.cmd().args(["mark", "ship", "--commit", "HEAD"]).output().unwrap().status.success());
    target("deck", "head");
    let bad = sb.cmd().args(["mark", "ship", "--commit", "nope"]).output().unwrap();
    assert!(!bad.status.success());

    // The table names the repo and each target's column.
    let table = String::from_utf8_lossy(&sb.cmd().arg("where").output().unwrap().stdout).to_string();
    assert!(table.contains("game") && table.contains("deck") && table.contains("at head") && table.contains("never"), "{table}");
}

/// An exec is gone from the board as it ends, and its next run has a log file
/// of its own; a watched timer's log is written over the last one. Who follows
/// one reads it to its end and then on into the next run.
#[test]
#[cfg(unix)]
fn a_followed_log_goes_on_into_the_next_run() {
    let sb = Sandbox::new("follow-log");
    let work = sb.root.join("work");
    let follow = |id: &str, to: &str| {
        let out = std::fs::File::create(work.join(to)).unwrap();
        sb.cmd().args(["log", id, "-f"]).stdout(out).spawn().unwrap()
    };
    let read = |from: &str| std::fs::read_to_string(work.join(from)).unwrap();
    let ran = |says: &str, then: &mut dyn FnMut(&str)| {
        let _ = std::fs::remove_file(work.join("go"));
        let job = ["exec", "--", "sh", "-c", "echo begun; while ! [ -e go ]; do sleep 0.05; done; cat go; exit 3"];
        let mut run = sb.cmd().current_dir(&work).args(job).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let mut id = String::new();
        until("the exec started", 20, || {
            let ls = sb.cmd().args(["ls", "--json"]).output().unwrap();
            let ls: Value = serde_json::from_slice(&ls.stdout).unwrap_or(Value::Null);
            let t = ls.as_array().and_then(|a| a.iter().find(|t| t["id"].as_str().is_some_and(|i| i.starts_with("exec.")))).cloned();
            id = t.as_ref().and_then(|t| t["id"].as_str()).unwrap_or_default().to_string();
            t.is_some_and(|t| t["phase"] == "building")
        });
        then(&id);
        std::fs::write(work.join("go.new"), says).unwrap();
        std::fs::rename(work.join("go.new"), work.join("go")).unwrap();
        assert_eq!(run.wait().unwrap().code(), Some(3));
        id
    };
    let mut reader = None;
    let id = ran("the first end\n", &mut |id| {
        reader = Some(follow(id, "exec.out"));
        until("the follower began", 10, || read("exec.out").contains("begun"));
    });
    let o = sb.cmd().args(["__request", &format!(r#"{{"cmd":"log","id":"{id}"}}"#)]).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stdout).contains("the first end"), "{o:?}");
    assert_eq!(ran("the second end\n", &mut |_| {}), id);
    until("the follower went on", 15, || read("exec.out").contains("the second end"));
    let mut reader = reader.unwrap();
    let _ = reader.kill();
    let _ = reader.wait();
    let all = read("exec.out");
    let at = |what: &str| all.find(what).unwrap_or_else(|| panic!("no {what} in {all}"));
    assert!(at("the first end") < at("----- new run -----") && at("----- new run -----") < at("the second end"), "{all}");

    sb.run("good");
    sb.wait_for("good", &["ok", "idle"], 30);
    let log = sb.task("good")["log"].as_str().unwrap().to_string();
    let mut reader = follow("good", "good.out");
    until("the follower began", 10, || read("good.out").contains("hello"));
    std::fs::write(&log, format!("another run\n{}", "a longer line\n".repeat(500))).unwrap();
    until("the follower went on", 10, || read("good.out").matches("a longer line").count() == 500);
    let _ = reader.kill();
    let _ = reader.wait();
    assert!(read("good.out").contains("----- new run -----\nanother run\n"));
}

#[test]
fn exec_help_prints_usage_and_runs_nothing() {
    let mut sb = Sandbox::new("exechelp");
    sb.stop_daemon();
    let work = sb.root.join("work");
    for args in [&["--help"][..], &["-h"], &["--mem", "1G", "--help"], &[]] {
        let o = sb.cmd().current_dir(&work).arg("exec").args(args).output().unwrap();
        assert_eq!(o.status.code(), Some(0), "{args:?}: {o:?}");
        assert!(String::from_utf8_lossy(&o.stdout).contains("usage: yard exec"), "{args:?}: {o:?}");
    }
    let ping = sb.cmd().args(["__request", r#"{"cmd":"ping"}"#]).output().unwrap();
    assert!(!ping.status.success(), "help contacted or started the daemon: {ping:?}");
}

#[test]
fn exec_runs_a_command_on_the_main_line_like_running_it_here() {
    let sb = Sandbox::new("exec");
    let work = sb.root.join("work");
    let exec = |opts: &[&str], script: &str| {
        sb.cmd().current_dir(&work).arg("exec").args(opts).arg("--").args(cmds::SH).arg(script).output().unwrap()
    };

    // Output comes back on stdout and the command's own exit code is ours.
    let o = exec(&[], &cmds::pick("echo out-line; echo err-line >&2; exit 0", "echo out-line& echo err-line 1>&2& exit /b 0"));
    let stdout = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(stdout.contains("out-line") && stdout.contains("err-line"), "{stdout}");
    let o = exec(&[], &cmds::pick("echo broken; exit 3", "echo broken& exit /b 3"));
    assert_eq!(o.status.code(), Some(3), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("broken"));

    // It takes its turn on the main line behind a heavy build.
    sb.run("heavy-a");
    sb.wait_for("heavy-a", &["building"], 30);
    let o = exec(&["--mem", "1G"], "echo after-the-build");
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("queued on the main line"), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("after-the-build"));
    assert_ne!(sb.task("heavy-a")["phase"], "building");

    // Gone from the board once done; its runs share one History strip.
    let ls = sb.cmd().args(["ls", "--json"]).output().unwrap();
    assert!(!String::from_utf8_lossy(&ls.stdout).contains("exec."), "an exec stayed on the board");
    let h = sb.cmd().args(["history", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap_or(Value::Null);
    let runs: Vec<&Value> = h["records"]
        .as_array()
        .map(|a| a.iter().filter(|r| r["task"].as_str().is_some_and(|t| t.starts_with("exec.work.echo-"))).collect())
        .unwrap_or_default();
    assert_eq!(runs.len(), 3, "{h}");
    assert!(runs.iter().any(|r| r["outcome"] == "failed" && r["code"] == 3 && r["label"] == "work · echo broken"), "{h}");
    // A command never seen asks for the default; --mem is taken as it is.
    assert!(runs.iter().any(|r| r["mem_from"].as_str().is_some_and(|f| f.starts_with("default"))), "{h}");
    assert!(runs.iter().any(|r| r["mem_cap"] == 1u64 << 30 && r.get("mem_from").is_none()), "{h}");

    // No shell comes between: arguments reach the program as they are, and a
    // program that is not there is exit 127.
    #[cfg(unix)]
    {
        let odd = ["it's", "a b", "$HOME", "%PATH%", "*", "\\", "semi;colon", "{x}"];
        let o = sb.cmd().current_dir(&work).args(["exec", "--", "printf", "[%s]"]).args(odd).output().unwrap();
        let want: String = odd.iter().map(|a| format!("[{a}]")).collect();
        assert_eq!(String::from_utf8_lossy(&o.stdout), want, "{o:?}");
    }
    let o = sb.cmd().current_dir(&work).args(["exec", "--", "no-such-program-here"]).output().unwrap();
    assert_eq!(o.status.code(), Some(127), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("no-such-program-here"), "{o:?}");

    // Killing the waiting command (a tool's timeout) stops the run too.
    #[cfg(unix)]
    a_terminated_exec_stops_its_run(&sb, &work);
}

#[cfg(unix)]
fn a_terminated_exec_stops_its_run(sb: &Sandbox, work: &Path) {
    let mut child = sb
        .cmd()
        .current_dir(work)
        .args(["exec", "--", "sh", "-c", &cmds::sleep(60)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    sb.wait_for("exec.work.sleep-60", &["building"], 30);
    assert!(Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
    assert_eq!(child.wait().unwrap().code(), Some(128 + 15));
    let start = Instant::now();
    while sb.task("exec.work.sleep-60") != Value::Null {
        assert!(start.elapsed() < limit(20), "the stopped exec stayed: {}", sb.task("exec.work.sleep-60"));
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[test]
fn identical_execs_queued_together_each_get_their_own_run() {
    let sb = Sandbox::new("exec-twins");
    // Two folders with the same name (two worktrees of one repo) and one of
    // them used twice: the same command from three callers.
    let a = sb.root.join("a/proj");
    let b = sb.root.join("b/proj");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    sb.run("light-a");
    sb.wait_for("light-a", &["building"], 30);
    let spawn = |dir: &Path, who: &str, code: &str| {
        sb.cmd()
            .current_dir(dir)
            .env("WHO", who)
            .env("CODE", code)
            .args(["exec", "--"])
            .args(cmds::SH)
            .arg(cmds::pick("echo caller-$WHO; pwd; exit $CODE", "echo caller-%WHO%& cd& exit /b %CODE%"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = spawn(&a, "first", "0");
    sb.wait_for("exec.proj.echo-caller-who", &["queued", "waiting"], 30);
    let same_dir = spawn(&a, "same-dir", "4");
    sb.wait_for("exec.proj.echo-caller-who-2", &["queued", "waiting"], 30);
    let other_dir = spawn(&b, "other-dir", "5");
    sb.wait_for("exec.proj.echo-caller-who-3", &["queued", "waiting"], 30);
    assert_eq!(sb.task("light-a")["phase"], "building", "the line freed before all three queued");

    for (child, who, code, dir) in
        [(first, "first", 0, "a/proj"), (same_dir, "same-dir", 4, "a/proj"), (other_dir, "other-dir", 5, "b/proj")]
    {
        let o = child.wait_with_output().unwrap();
        let out = String::from_utf8_lossy(&o.stdout).to_string();
        assert_eq!(o.status.code(), Some(code), "{who}: {o:?}");
        assert!(out.contains(&format!("caller-{who}")), "{who} lost its own output: {out}");
        assert_eq!(out.matches("caller-").count(), 1, "{who} got another caller's output: {out}");
        assert!(out.replace('\\', "/").contains(dir), "{who} ran elsewhere: {out}");
    }

    // Three runs in History, one per caller, each under its own name.
    let h = sb.cmd().args(["history", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap_or(Value::Null);
    let mut runs: Vec<(String, String)> = h["records"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|r| r["task"].as_str().is_some_and(|t| t.starts_with("exec.proj.")))
                .map(|r| (r["task"].as_str().unwrap().to_string(), r["label"].as_str().unwrap_or("").to_string()))
                .collect()
        })
        .unwrap_or_default();
    runs.sort();
    let label = format!("proj · {}", cmds::pick("echo caller-$WHO", "echo caller-%WHO%"));
    assert_eq!(
        runs,
        vec![
            ("exec.proj.echo-caller-who".into(), label.clone()),
            ("exec.proj.echo-caller-who-2".into(), format!("{label} (2)")),
            ("exec.proj.echo-caller-who-3".into(), format!("{label} (3)")),
        ],
        "{h}"
    );
}

fn toml_str(s: &str) -> String {
    format!("'''{s}'''")
}

#[test]
fn a_light_build_shares_the_main_line() {
    let mut sb = Sandbox::new("share");
    // light-a's good builds have used a tenth of a core.
    sb.stop_daemon();
    std::fs::write(sb.root.join("state/state.json"), r#"{"tasks":{"light-a":{"cpus":[0.1]}}}"#).unwrap();
    sb.start();
    sb.run("light-a");
    sb.wait_for("light-a", &["building"], 10);
    let out = sb.run("light-b");
    assert!(out.contains("building"), "{out}");
    assert_eq!(sb.task("light-a")["phase"], "building");
    sb.wait_for("light-b", &["ok", "idle"], 30);
    sb.wait_for("light-a", &["ok", "idle"], 30);
}

#[test]
fn a_quick_job_passes_one_that_waits_and_an_unknown_one_does_not() {
    let mut sb = Sandbox::new("quick");
    // light-b usually takes 2 s; light-c has never run. Both ask 200M.
    sb.stop_daemon();
    std::fs::write(
        sb.root.join("state/state.json"),
        r#"{"tasks":{"light-a":{"cpus":[0.1]},"light-b":{"cpus":[0.1],"durations":[2.0]},"light-c":{"cpus":[0.1]}}}"#,
    )
    .unwrap();
    sb.start();
    sb.run("light-a");
    sb.wait_for("light-a", &["building"], 10);
    // huge could share by cores but no machine has its memory: it waits and
    // holds the line against what comes after it.
    sb.run("huge");
    sb.wait_for("huge", &["queued", "waiting"], 10);
    sb.run("light-c");
    sb.run("light-b");
    sb.wait_for("light-b", &["building", "ok"], 10);
    assert!(["queued", "waiting"].contains(&sb.task("light-c")["phase"].as_str().unwrap_or("")), "{}", sb.task("light-c"));
    assert!(["queued", "waiting"].contains(&sb.task("huge")["phase"].as_str().unwrap_or("")), "{}", sb.task("huge"));
    assert_eq!(sb.task("light-a")["phase"], "building");
    // Once the line is empty huge runs alone, then light-c.
    sb.wait_for("light-c", &["ok", "idle"], 60);
    sb.wait_for("huge", &["ok", "idle"], 60);
}

/// A quick job does not wait for a build to be old enough to judge, and one
/// that is over before it was measured has a record all the same.
#[test]
fn a_quick_job_starts_beside_a_build_too_new_to_judge() {
    let mut sb = Sandbox::new("unjudged");
    sb.stop_daemon();
    std::fs::write(sb.root.join("state/state.json"), r#"{"tasks":{"light-b":{"cpus":[0.1],"durations":[2.0]}}}"#).unwrap();
    sb.start();
    sb.run("light-a");
    sb.wait_for("light-a", &["building"], 10);
    sb.run("light-c");
    sb.run("light-b");
    sb.wait_for("light-b", &["building", "ok"], 10);
    assert_eq!(sb.task("light-a")["phase"], "building");
    assert!(["queued", "waiting"].contains(&sb.task("light-c")["phase"].as_str().unwrap_or("")), "{}", sb.task("light-c"));
    sb.wait_for("light-c", &["ok", "idle"], 60);

    let argv = [cmds::SH[0], cmds::SH[1], "echo brief"].map(String::from);
    let o = sb.cmd().current_dir(sb.root.join("work")).args(["exec", "--"]).args(&argv).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    sb.stop_daemon();
    let state: Value = serde_json::from_str(&std::fs::read_to_string(sb.root.join("state/state.json")).unwrap()).unwrap();
    let seen = &state["tasks"][yard_core::manifest::exec_stats(&argv, "work")];
    assert_eq!((seen["mems"].as_array().map(Vec::len), seen["cpus"].as_array().map(Vec::len)), (Some(1), Some(1)), "{state}");
}

/// A task its manifest no longer has goes when its run ends, its schedule
/// with it.
#[test]
fn a_task_deleted_while_it_runs_goes_when_it_ends() {
    let sb = Sandbox::new("leaving");
    let file = sb.root.join("config/tasks.d/gone.toml");
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    std::fs::write(&file, format!("[task.gone]\ndir = \"{work}\"\nschedule = \"every 1h\"\nsteps = [\"{}\"]\n", cmds::sleep(4))).unwrap();
    sb.cmd().arg("reload").output().unwrap();
    sb.run("gone");
    sb.wait_for("gone", &["building"], 10);
    std::fs::remove_file(&file).unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let t = sb.task("gone");
    assert_eq!((t["phase"].as_str(), t["schedule"].as_str()), (Some("building"), None), "{t}");
    until("it to go", 20, || sb.task("gone").is_null());
    assert_eq!(outcomes(&sb, "gone"), ["ok"]);
}

#[test]
fn an_unseen_exec_variant_passes_using_its_siblings_history() {
    let mut sb = Sandbox::new("quick-sib");
    let work = sb.root.join("work");
    let argv_for = |script: &str| {
        let mut a: Vec<String> = cmds::SH.iter().map(|s| s.to_string()).collect();
        a.push(script.to_string());
        a
    };
    let quick_a = argv_for("echo quick A");
    let slow_a = argv_for("echo slow A");
    let slow_b = argv_for("echo slow B");
    let quick_b = argv_for("echo quick B");
    let quick_stats = yard_core::manifest::exec_stats(&quick_a, "work");
    let slow_stats = yard_core::manifest::exec_stats(&slow_a, "work");
    let slow_id = yard_core::manifest::exec_id(&slow_b, "work", 1);

    sb.stop_daemon();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let mut tasks = serde_json::Map::new();
    tasks.insert("light-a".into(), serde_json::json!({"cpus": [0.1]}));
    tasks.insert(quick_stats, serde_json::json!({"runs": [now], "cpus": [0.1], "durations": [2.0], "mems": [104_857_600]}));
    tasks.insert(slow_stats, serde_json::json!({"runs": [now], "cpus": [0.1], "durations": [600.0], "mems": [104_857_600]}));
    std::fs::write(sb.root.join("state/state.json"), serde_json::json!({ "tasks": tasks }).to_string()).unwrap();
    sb.start();

    sb.run("light-a");
    sb.wait_for("light-a", &["building"], 10);
    sb.run("huge");
    sb.wait_for("huge", &["queued", "waiting"], 10);

    let mut slow_child =
        sb.cmd().current_dir(&work).args(["exec", "--"]).args(&slow_b).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    sb.wait_for(&slow_id, &["queued", "waiting"], 10);

    let quick_at = Instant::now();
    let quick_out = sb.cmd().current_dir(&work).args(["exec", "--"]).args(&quick_b).output().unwrap();
    let quick_elapsed = quick_at.elapsed();
    let light_a = sb.task("light-a");
    let huge = sb.task("huge");
    assert!(quick_out.status.success(), "{quick_out:?}");
    assert!(String::from_utf8_lossy(&quick_out.stdout).contains("quick B"), "{quick_out:?}");
    assert_eq!(
        light_a["phase"],
        "building",
        "quick took {quick_elapsed:?}; stderr={}; light-a={light_a}; huge={huge}",
        String::from_utf8_lossy(&quick_out.stderr)
    );
    assert!(["queued", "waiting"].contains(&huge["phase"].as_str().unwrap_or("")), "{huge}");
    assert!(slow_child.try_wait().unwrap().is_none(), "slow sibling should still be waiting");

    sb.wait_for("huge", &["ok", "idle"], 60);
    let slow_out = slow_child.wait_with_output().unwrap();
    assert!(slow_out.status.success(), "{slow_out:?}");
    assert!(String::from_utf8_lossy(&slow_out.stdout).contains("slow B"), "{slow_out:?}");
}

#[test]
fn an_exec_with_once_skips_what_passed_on_the_same_files() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let sb = Sandbox::new("once");
    let repo = sb.root.join("work/oncerepo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&repo, &["init", "-q"]));
    std::fs::write(repo.join("a.txt"), "one").unwrap();
    let once = |script: &str| {
        let o = sb.cmd().current_dir(&repo).args(["exec", "--once", "--"]).args(cmds::SH).arg(script).output().unwrap();
        (o.status.code(), String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string())
    };
    let (code, out, _) = once("echo ran");
    assert_eq!((code, out.contains("ran")), (Some(0), true), "{out}");
    // The same files, uncommitted as they are: not run again.
    let (code, out, err) = once("echo ran");
    assert_eq!((code, out.contains("ran")), (Some(0), false), "{out}");
    assert!(err.contains("not run again"), "{err}");
    // Another command, or a changed file, runs.
    assert!(once("echo other").1.contains("other"));
    std::fs::write(repo.join("a.txt"), "two").unwrap();
    assert!(once("echo ran").1.contains("ran"));
    // Files that changed while it ran are not the ones it passed on.
    let touch = cmds::pick("echo ran; echo more >> a.txt", "echo ran& echo more>> a.txt");
    assert!(once(&touch).1.contains("ran"));
    std::fs::write(repo.join("a.txt"), "two").unwrap();
    assert!(once(&touch).1.contains("ran"));
    // A failure is never kept as a pass.
    let fail = cmds::pick("echo failing; exit 3", "echo failing& exit /b 3");
    assert_eq!(once(&fail).0, Some(3));
    let (code, out, _) = once(&fail);
    assert_eq!((code, out.contains("failing")), (Some(3), true), "{out}");
}

#[test]
fn an_isolated_yard_never_sets_up_or_takes_down_the_installed_one() {
    let sb = Sandbox::new("isolated");
    // A manager it may not reach either, should the check be gone.
    for args in [&["setup", "--no-start"][..], &["setup", "--uninstall"]] {
        let o = sb
            .cmd()
            .args(args)
            .env("XDG_CONFIG_HOME", sb.root.join("xdg"))
            .env("APPDATA", sb.root.join("appdata"))
            .env("HOME", sb.root.join("home"))
            .env("XDG_RUNTIME_DIR", sb.root.join("no-bus"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .output()
            .unwrap();
        assert!(!o.status.success(), "{args:?}: {o:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("SWITCHYARD_RUNTIME_DIR is set"), "{o:?}");
    }
    assert!(!sb.root.join("xdg").exists());
}

/// A one-off `id` booked `when`, without asking how it went.
fn book(sb: &Sandbox, id: &str, when: &str) {
    let o = sb.cmd().args(["run", id, "--at", when]).output().unwrap();
    assert!(o.status.success(), "{o:?}");
}

/// Outcomes of `id`'s runs, oldest first.
fn outcomes(sb: &Sandbox, id: &str) -> Vec<String> {
    let o = sb.cmd().args(["history", id, "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&o.stdout).unwrap();
    h["records"].as_array().unwrap().iter().map(|r| r["outcome"].as_str().unwrap_or("").to_string()).collect()
}

fn until(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < limit(secs), "{what} never happened");
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[test]
fn a_half_saved_file_takes_nothing_with_it() {
    let mut sb = Sandbox::new("half-saved");
    let overlay = sb.root.join("config/tasks.d/e2e.toml");
    let config = sb.root.join("config/config.toml");
    let (good_overlay, good_config) = (std::fs::read_to_string(&overlay).unwrap(), std::fs::read_to_string(&config).unwrap());
    let reload = |sb: &Sandbox| {
        sb.cmd().arg("reload").output().unwrap();
    };
    sb.run("bad");
    sb.wait_for("bad", &["failed"], 30);
    book(&sb, "good", "in 2s");
    book(&sb, "heavy-a", "in 1h");
    // Both are broken, one like a save in progress and one like a slip.
    let half = good_overlay.split_once("[task.server]").unwrap().0;
    std::fs::write(&overlay, format!("{half}[task.ser")).unwrap();
    std::fs::write(&config, good_config.replace("ok_flash", "ok_falsh")).unwrap();
    reload(&sb);
    let o = sb.cmd().arg("ls").output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(err.contains("ok_falsh") && err.matches("the last version that did counts").count() == 2, "{err}");
    assert_eq!(sb.task("bad")["phase"], "failed");
    // A due booking runs all the same, and one further off stays.
    until("the booked run", 30, || outcomes(&sb, "good") == ["ok"]);
    assert!(sb.task("heavy-a")["next_label"].as_str().unwrap_or("").ends_with("once"));
    // So it does for a daemon that starts on them.
    sb.stop_daemon();
    sb.start();
    assert_eq!(sb.task("bad")["phase"], "failed");
    assert!(sb.task("heavy-a")["next_label"].as_str().unwrap_or("").ends_with("once"));
    // One that knows no last version of them keeps the booking for later.
    sb.stop_daemon();
    std::fs::remove_file(sb.root.join("state/last-good.json")).unwrap();
    let state = sb.root.join("state/state.json");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    v["later"]["heavy-a"]["at"] = serde_json::json!(1000);
    std::fs::write(&state, v.to_string()).unwrap();
    sb.start();
    assert_eq!(sb.task("heavy-a"), Value::Null);
    std::thread::sleep(Duration::from_secs(3));
    std::fs::write(&overlay, &good_overlay).unwrap();
    std::fs::write(&config, &good_config).unwrap();
    reload(&sb);
    until("the kept booking", 30, || outcomes(&sb, "heavy-a") == ["ok"]);
    // A file that is whole and has no such task is another matter.
    book(&sb, "light-b", "in 2s");
    std::fs::write(&overlay, good_overlay.replace("[task.light-b]", "[task.light-c]")).unwrap();
    reload(&sb);
    std::thread::sleep(Duration::from_secs(4));
    std::fs::write(&overlay, &good_overlay).unwrap();
    reload(&sb);
    assert!(sb.task("light-b")["next_run"].is_null(), "{}", sb.task("light-b"));
}

#[test]
fn a_file_is_read_once_it_stopped_changing() {
    let sb = Sandbox::new("settle");
    let overlay = sb.root.join("config/tasks.d/e2e.toml");
    let text = std::fs::read_to_string(&overlay).unwrap();
    // An editor that truncates and takes a while: no tile blinks.
    let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let editor = {
        let (busy, overlay, text) = (busy.clone(), overlay.clone(), text.clone());
        std::thread::spawn(move || {
            while busy.load(std::sync::atomic::Ordering::SeqCst) {
                for (t, ms) in [("", 150), (text.as_str(), 30)] {
                    std::fs::write(&overlay, t).unwrap();
                    std::thread::sleep(Duration::from_millis(ms));
                }
            }
        })
    };
    let start = Instant::now();
    while start.elapsed() < limit(8) {
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(sb.task("good")["id"], "good", "after {:?}", start.elapsed());
    }
    busy.store(false, std::sync::atomic::Ordering::SeqCst);
    editor.join().unwrap();
    std::fs::write(&overlay, text + "\n[task.added]\nsteps = [\"true\"]\n").unwrap();
    until("the new tile", 15, || sb.task("added")["id"] == "added");
}

#[test]
fn a_booking_waits_for_a_task_that_ignores_reruns() {
    let sb = Sandbox::new("rerun-ignore");
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/app.toml"),
        format!(
            "[task.app]\ndir = \"{work}\"\nrerun = \"ignore\"\nnotify = \"never\"\nrun = {}\n",
            toml_str(&cmds::sleep(4 * slow() as u32))
        ),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    sb.run("app");
    sb.wait_for("app", &["running"], 30);
    book(&sb, "app", "in 1s");
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(outcomes(&sb, "app").len(), 0, "the run in flight was not left alone");
    assert!(sb.task("app")["next_label"].as_str().unwrap_or("").ends_with("once"), "{}", sb.task("app"));
    until("the booked run", 40 + 8 * slow(), || outcomes(&sb, "app") == ["ok", "ok"]);
    assert!(sb.task("app")["next_run"].is_null());
}

#[test]
#[cfg(target_os = "linux")]
fn a_booking_outlives_a_daemon_killed_while_it_starts() {
    use std::os::unix::fs::PermissionsExt;
    let mut sb = Sandbox::new("booked-kill");
    sb.stop_daemon();
    let bin = sb.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let f = bin.join("git");
    std::fs::write(&f, "#!/bin/sh\ncase \"$*\" in *'log -1'*) sleep 2;; esac; exit 1\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    sb.path = Some(format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
    sb.start();
    // Asked for, and no unit yet: it is neither running nor queued anywhere.
    book(&sb, "good", "in 1s");
    sb.wait_for("good", &["building"], 20);
    sb.kill_daemon();
    sb.start();
    until("the booked run", 30, || outcomes(&sb, "good") == ["ok"]);
    // Queued, which is on disk: once is enough.
    sb.run("heavy-a");
    sb.wait_for("heavy-a", &["building"], 20);
    book(&sb, "heavy-b", "in 1s");
    sb.wait_for("heavy-b", &["queued"], 20);
    sb.kill_daemon();
    sb.start();
    until("the queued booked run", 40, || outcomes(&sb, "heavy-b") == ["ok"]);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(outcomes(&sb, "heavy-b"), ["ok"]);
    assert_eq!(outcomes(&sb, "good"), ["ok"]);
}

#[test]
fn a_missed_run_is_recorded_and_shown_until_one_finishes() {
    let mut sb = Sandbox::new("missed");
    sb.stop_daemon();
    let secs = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let now = secs();
    // Hourly, half an hour from now and half an hour ago.
    let half = chrono::Local::now() - chrono::TimeDelta::minutes(30);
    let hourly = format!("{} * * * *", chrono::Timelike::minute(&half));
    let last_slot = (half.timestamp() - chrono::Timelike::second(&half) as i64) as f64;
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/sched.toml"),
        format!(
            r#"
[defaults]
dir = "{work}"
notify = "never"
steps = ["{ok}"]

[task.often]
schedule = "{hourly}"
[task.nightly]
schedule = "0 0 1 1 *"
[task.caught]
schedule = "0 0 1 1 *"
catch_up = true
[task.changed]
schedule = "0 0 1 1 *"
[task.just]
schedule = "0 0 1 1 *"
[task.long]
schedule = "0 0 1 1 *"
steps = ["{s30}"]
"#,
            ok = cmds::OK,
            s30 = cmds::sleep(30 * slow() as u32),
        ),
    )
    .unwrap();
    // What the last daemon had planned when it went: hours ago, or seconds.
    let due =
        |id: &str, schedule: &str, at: f64| format!(r#""{id}":{{"runs":[{}],"due":{{"schedule":"{schedule}","at":{at}}}}}"#, at - 900.0);
    let yearly = "0 0 1 1 *";
    std::fs::write(
        sb.root.join("state/state.json"),
        format!(
            r#"{{"tasks":{{{},{},{},{},{}}}}}"#,
            due("often", &hourly, last_slot - 8.0 * 3600.0),
            due("nightly", yearly, now - 7200.0),
            due("caught", yearly, now - 7200.0),
            due("changed", "hourly", now - 7200.0),
            due("just", yearly, now - 30.0),
        ),
    )
    .unwrap();
    // `on_missed` hears of each gap once. Each task's hook writes a file of
    // its own: the hooks run at once, and cmd's `>>` into a file another hook
    // has open fails on Windows, losing the line.
    let heard = sb.root.join("missed");
    std::fs::create_dir_all(&heard).unwrap();
    let heard_s = heard.to_string_lossy().replace('\\', "/");
    let hook = if cfg!(windows) {
        format!("echo %YARD_TASK% %YARD_OUTCOME% %YARD_TRIGGER% >> \"{heard_s}/%YARD_TASK%.txt\"")
    } else {
        format!("echo \"$YARD_TASK $YARD_OUTCOME $YARD_TRIGGER\" >> '{heard_s}/'\"$YARD_TASK\".txt")
    };
    let heard_lines = || -> String {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&heard).unwrap().filter_map(|e| e.ok().map(|e| e.path())).collect();
        files.sort();
        files.iter().map(|f| std::fs::read_to_string(f).unwrap_or_default()).collect()
    };
    let cfg = sb.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!("[hooks]\non_missed = {}\n", toml_str(&hook)));
    std::fs::write(&cfg, text).unwrap();
    sb.start();
    let missed = |sb: &Sandbox, id: &str| outcomes(sb, id).iter().filter(|o| *o == "missed").count();
    // One record for the gap, however many slots it took.
    until("the missed runs", 15, || missed(&sb, "often") == 1 && missed(&sb, "nightly") == 1);
    until("the on_missed hooks", 20, || heard_lines().lines().count() >= 2);
    let lines = heard_lines();
    assert!(lines.contains("often missed schedule") && lines.contains("nightly missed schedule"), "{lines}");
    let t = sb.task("often");
    assert_eq!(t["overdue"]["runs"], 9, "{t}");
    assert_eq!(t["phase"], "idle");
    let t = sb.task("nightly");
    assert_eq!(t["overdue"]["runs"], 1, "{t}");
    assert!(t["last"].is_null(), "a run that did not happen is no result: {t}");
    assert!(t["typical"].is_null(), "{t}");
    // A moment late is not late, catching up is not missing, and another
    // schedule is another one.
    until("the others", 30, || outcomes(&sb, "caught") == ["ok"] && outcomes(&sb, "just") == ["ok"]);
    assert_eq!(missed(&sb, "changed"), 0);
    for id in ["caught", "just", "changed"] {
        assert!(sb.task(id)["overdue"].is_null(), "{}", sb.task(id));
    }
    let text = |args: &[&str]| String::from_utf8_lossy(&sb.cmd().args(args).output().unwrap().stdout).to_string();
    let ls = text(&["ls"]);
    let line = ls.lines().find(|l| l.contains("nightly")).unwrap();
    assert!(line.contains("missed") && !line.contains("failed"), "{line}");
    assert!(text(&["status"]).starts_with("overdue: overdue: "), "{}", text(&["status"]));
    assert!(text(&["history", "nightly"]).contains("did not happen"), "{}", text(&["history", "nightly"]));
    let h: Value = serde_json::from_slice(&sb.cmd().args(["history", "--json"]).output().unwrap().stdout).unwrap();
    assert_eq!(h["week"]["failures"], 0, "{}", h["week"]);
    assert_eq!(h["week"]["runs"], 2, "{}", h["week"]);
    // Not again for the next daemon, which still shows it.
    sb.stop_daemon();
    sb.start();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!((missed(&sb, "nightly"), missed(&sb, "often")), (1, 1));
    assert_eq!(sb.task("nightly")["overdue"]["runs"], 1);
    // A run that finishes makes up for it, and so does saying you know.
    sb.run("nightly");
    until("nightly's run", 30, || outcomes(&sb, "nightly") == ["missed", "ok"]);
    assert!(sb.task("nightly")["overdue"].is_null());
    sb.cmd().args(["ack", "often"]).output().unwrap();
    assert!(sb.task("often")["overdue"].is_null());
    // A slot that finds the last run still going is missed too.
    sb.run("long");
    sb.wait_for("long", &["building"], 20);
    sb.stop_daemon();
    let state = sb.root.join("state/state.json");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    v["tasks"]["long"]["due"] = serde_json::json!({"schedule": yearly, "at": secs() - 1.0});
    v["tasks"]["long"]["runs"] = serde_json::json!([]);
    std::fs::write(&state, v.to_string()).unwrap();
    sb.start();
    until("the overlap", 15, || missed(&sb, "long") == 1);
    let t = sb.task("long");
    assert_eq!(t["phase"], "building", "{t}");
    assert!(t["overdue"]["why"].as_str().unwrap().contains("still going"), "{t}");
    sb.cmd().args(["stop", "long"]).output().unwrap();
    sb.wait_for("long", &["idle"], 30);
}

#[test]
fn a_repos_schedule_waits_for_one_approval() {
    let mut sb = Sandbox::new("approve");
    sb.stop_daemon();
    let toml_path = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let repo = sb.root.join("code/app");
    std::fs::create_dir_all(&repo).unwrap();
    let manifest = repo.join(".yard.toml");
    let text = |cmd: &str| format!("[task.nightly]\nnotify = \"never\"\nschedule = \"0 0 1 1 *\"\nsteps = [{}]\n", toml_str(cmd));
    std::fs::write(&manifest, text("echo one")).unwrap();
    let cfg = sb.root.join("config/config.toml");
    let before = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("scan = [\"{}/*\"]\n{before}", toml_path(&sb.root.join("code")))).unwrap();
    let overlay =
        format!("[task.mine]\ndir = \"{}\"\nschedule = \"0 0 1 1 *\"\nsteps = [\"echo mine\"]\n", toml_path(&sb.root.join("work")));
    std::fs::write(sb.root.join("config/tasks.d/mine.toml"), overlay).unwrap();
    // As if the slot came round `id` was planned for, the next time a daemon starts.
    let due_now = |sb: &Sandbox, ids: &[&str]| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let state = sb.root.join("state/state.json");
        let mut v: Value =
            std::fs::read_to_string(&state).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::json!({}));
        for id in ids {
            v["tasks"][*id] = serde_json::json!({"due": {"schedule": "0 0 1 1 *", "at": now - 1.0}});
        }
        std::fs::write(&state, v.to_string()).unwrap();
    };
    let err = |sb: &Sandbox| String::from_utf8_lossy(&sb.cmd().arg("ls").output().unwrap().stderr).to_string();
    let reload = |sb: &Sandbox| {
        sb.cmd().arg("reload").output().unwrap();
    };
    // An older version ran here: what it ran goes on.
    let _ = std::fs::remove_file(sb.root.join("state/approvals.json"));
    let _ = std::fs::remove_file(sb.root.join("state/approvals.started"));
    due_now(&sb, &["nightly", "mine"]);
    sb.start();
    until("the runs taken over", 30, || outcomes(&sb, "nightly") == ["ok"] && outcomes(&sb, "mine") == ["ok"]);
    assert!(!err(&sb).contains("yard approve"), "{}", err(&sb));
    // A pull changes the command: it waits, and everything says so.
    sb.stop_daemon();
    std::fs::write(&manifest, text("echo two")).unwrap();
    due_now(&sb, &["nightly", "mine"]);
    sb.start();
    until("the slot that waits", 30, || outcomes(&sb, "nightly") == ["ok", "missed"] && outcomes(&sb, "mine") == ["ok", "ok"]);
    let t = sb.task("nightly");
    assert_eq!(
        (t["approval"]["state"].as_str(), t["overdue"]["why"].as_str()),
        (Some("changed"), Some("its schedule is not approved")),
        "{t}"
    );
    assert!(t["next_run"].is_null(), "{t}");
    let e = err(&sb);
    assert!(e.contains("yard approve nightly") && e.contains("echo two"), "{e}");
    let list = String::from_utf8_lossy(&sb.cmd().arg("approve").output().unwrap().stdout).to_string();
    assert!(list.contains("nightly") && list.contains("echo two") && !list.contains("mine"), "{list}");
    // By hand it runs as ever.
    sb.run("nightly");
    until("the run by hand", 30, || outcomes(&sb, "nightly").last().map(String::as_str) == Some("ok"));
    assert_eq!(sb.task("nightly")["approval"]["state"], "changed");
    // Approved, for the next daemon too.
    assert!(sb.cmd().args(["approve", "nightly"]).output().unwrap().status.success());
    assert!(sb.task("nightly")["approval"].is_null() && !sb.task("nightly")["next_run"].is_null());
    assert!(!sb.cmd().args(["approve", "nightly"]).output().unwrap().status.success());
    sb.stop_daemon();
    due_now(&sb, &["nightly"]);
    sb.start();
    until("the approved run", 30, || outcomes(&sb, "nightly").iter().filter(|o| *o == "ok").count() == 3);
    // A new one waits from the start, and losing the file approves nothing.
    std::fs::write(&manifest, format!("{}{}", text("echo two"), text("echo new").replace("nightly", "second"))).unwrap();
    reload(&sb);
    assert_eq!(sb.task("second")["approval"]["state"], "new");
    sb.stop_daemon();
    std::fs::remove_file(sb.root.join("state/approvals.json")).unwrap();
    sb.start();
    assert_eq!(sb.task("nightly")["approval"]["state"], "new");
    assert!(err(&sb).contains("approvals.json is gone"), "{}", err(&sb));
}

#[test]
fn a_guarded_task_runs_only_when_confirmed() {
    let mut sb = Sandbox::new("confirm");
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/guarded.toml"),
        format!(
            r#"
[defaults]
dir = "{work}"
notify = "never"
confirm = "hold"

[task.deploy]
steps = ["{ok}"]
clean = "{ok}"
[task.deploy.params.env]
default = "staging"
[[task.deploy.variants]]
name = "dry"
confirm = "none"
params = {{ env = "dry" }}
[[task.deploy.variants]]
name = "prod"
confirm = "type"
params = {{ env = "prod" }}

[task.serve]
run = "{s60}"
[[task.serve.variants]]
name = "quiet"
confirm = "none"

[task.plain]
confirm = "none"
steps = ["{ok}"]
[[task.plain.variants]]
name = "wipe"
confirm = "type"
"#,
            ok = cmds::OK,
            s60 = cmds::sleep(60)
        ),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let ask = |json: &str| -> Value { serde_json::from_str(&sb.request(json).unwrap()).unwrap() };
    let refused = |json: &str| {
        let r = ask(json);
        assert_eq!(r["ok"], false, "{json}: {r}");
        let e = r["error"].as_str().unwrap().to_string();
        assert!(e.contains("is guarded") && e.contains("yard run"), "{json}: {e}");
    };
    // As an older client asks, however it dresses it up.
    for json in [
        r#"{"cmd":"run","id":"deploy"}"#,
        r#"{"cmd":"run","id":"deploy","clean":true}"#,
        r#"{"cmd":"run","id":"deploy","variant":"prod"}"#,
        r#"{"cmd":"run","id":"deploy","params":{"env":"prod"}}"#,
        // The harmless variant is only harmless with what it sets.
        r#"{"cmd":"run","id":"deploy","variant":"dry","params":{"env":"prod"}}"#,
        r#"{"cmd":"run","id":"plain","variant":"wipe"}"#,
        r#"{"cmd":"run_at","id":"deploy","at":4000000000}"#,
    ] {
        refused(json);
    }
    let r = ask(r#"{"cmd":"run","id":"deploy","confirm":"plain"}"#);
    assert!(r["error"].as_str().unwrap_or("").contains("is not plain"), "{r}");
    assert_eq!(sb.task("deploy")["phase"], "idle");
    assert!(sb.task("deploy")["last"].is_null() && sb.task("deploy")["next_run"].is_null());
    assert_eq!(ask(r#"{"cmd":"run","id":"plain"}"#)["ok"], true);
    assert_eq!(ask(r#"{"cmd":"run","id":"deploy","variant":"dry","params":{"env":"dry"}}"#)["ok"], true);
    sb.wait_for("deploy", &["ok"], 30);
    sb.wait_for("deploy", &["idle"], 30);
    // The CLI without a terminal.
    let run = |args: &[&str]| sb.cmd().args(args).stdin(Stdio::null()).output().unwrap();
    let o = run(&["run", "deploy"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("--confirm deploy"), "{o:?}");
    assert!(!run(&["run", "deploy", "--confirm", "yes"]).status.success());
    assert!(!run(&["run", "good", "--confirm", "bad"]).status.success());
    assert!(!run(&["run", "deploy", "--at", "in 1h"]).status.success());
    assert!(run(&["run", "deploy", "--confirm", "deploy", "--at", "in 1s"]).status.success());
    // A booking was confirmed when it was made.
    let start = Instant::now();
    loop {
        let h: Value = serde_json::from_slice(&run(&["history", "deploy", "--json"]).stdout).unwrap();
        if h["records"].as_array().unwrap().iter().any(|r| r["trigger"] == "schedule" && r["outcome"] == "ok") {
            break;
        }
        assert!(start.elapsed() < limit(30), "{h}");
        std::thread::sleep(Duration::from_millis(150));
    }
    // Restarting and stopping what is guarded is guarded too.
    assert!(run(&["run", "serve", "--confirm", "serve"]).status.success());
    sb.wait_for("serve", &["running"], 30);
    assert_eq!(sb.task("serve")["stop_confirm"], "hold");
    refused(r#"{"cmd":"run","id":"serve"}"#);
    // Nor does a lighter variant get to replace it.
    refused(r#"{"cmd":"run","id":"serve","variant":"quiet"}"#);
    let r = ask(r#"{"cmd":"stop","id":"serve"}"#);
    assert!(r["error"].as_str().unwrap_or("").contains("yard stop serve"), "{r}");
    assert!(!run(&["stop", "serve"]).status.success());
    assert_eq!(sb.task("serve")["phase"], "running");
    assert!(run(&["stop", "serve", "--confirm", "serve"]).status.success());
    sb.wait_for("serve", &["idle"], 30);
    // Taking a booking back is not.
    assert!(run(&["run", "deploy", "--confirm", "deploy", "--at", "in 1h"]).status.success());
    assert!(run(&["stop", "deploy"]).status.success());
    sb.stop_daemon();
}

#[test]
fn a_failure_stays_until_it_is_acknowledged_or_passes() {
    let mut sb = Sandbox::new("ack");
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    let script = cmds::pick(
        "if [ -f pass ]; then exit 0; fi; if [ -f wait ]; then sleep 60; fi; echo 'error: not yet'; exit 3",
        "(if exist pass exit /b 0)& (if exist wait ping -n 61 127.0.0.1 > nul)& echo error: not yet& exit /b 3",
    );
    std::fs::write(
        sb.root.join("config/tasks.d/flaky.toml"),
        format!("[task.flaky]\ndir = \"{work}\"\nnotify = \"never\"\nsteps = [{}]\n", toml_str(&script)),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    sb.run("flaky");
    let red = |sb: &Sandbox, why: &str| {
        let t = sb.task("flaky");
        assert_eq!(t["phase"], "failed", "{why}: {t}");
        assert!(t["message"].as_str().unwrap_or("").contains("exit 3"), "{why}: {t}");
        assert_eq!(t["error"]["text"], "error: not yet", "{why}: {t}");
    };
    sb.wait_for("flaky", &["failed"], 30);
    // Looking at the board, as older boards say it, and reading the log here.
    for r in [r#"{"cmd":"ack","phase":"open"}"#, r#"{"cmd":"ack","phase":"close"}"#, r#"{"cmd":"board_visible","visible":true}"#] {
        assert!(sb.request(r).unwrap().contains("\"ok\":true"));
    }
    assert!(sb.cmd().args(["log", "flaky"]).output().unwrap().status.success());
    red(&sb, "after a look");
    let since = sb.task("flaky")["since"].clone();
    // However the daemon went.
    sb.stop_daemon();
    sb.start();
    red(&sb, "after a restart");
    assert_eq!(sb.task("flaky")["since"], since);
    sb.kill_daemon();
    sb.start();
    red(&sb, "after a kill");
    // A rerun that is stopped settles nothing, nor does one that never starts.
    std::fs::write(sb.root.join("work/wait"), "").unwrap();
    sb.run("flaky");
    sb.wait_for("flaky", &["building"], 10);
    sb.cmd().args(["stop", "flaky"]).output().unwrap();
    sb.wait_for("flaky", &["failed"], 30);
    red(&sb, "after a stopped rerun");
    // Its manifest goes and comes back.
    let file = sb.root.join("config/tasks.d/flaky.toml");
    std::fs::rename(&file, sb.root.join("flaky.toml")).unwrap();
    sb.cmd().arg("reload").output().unwrap();
    assert_eq!(sb.task("flaky"), Value::Null);
    std::fs::rename(sb.root.join("flaky.toml"), &file).unwrap();
    sb.cmd().arg("reload").output().unwrap();
    red(&sb, "after its manifest came back");
    // Acknowledged, also for the next daemon.
    sb.cmd().args(["ack", "flaky"]).output().unwrap();
    assert_eq!(sb.task("flaky")["phase"], "idle");
    sb.stop_daemon();
    sb.start();
    assert_eq!(sb.task("flaky")["phase"], "idle");
    // A pass settles it too.
    std::fs::remove_file(sb.root.join("work/wait")).unwrap();
    sb.run("flaky");
    sb.wait_for("flaky", &["failed"], 30);
    std::fs::write(sb.root.join("work/pass"), "").unwrap();
    sb.run("flaky");
    sb.wait_for("flaky", &["ok", "idle"], 30);
    sb.stop_daemon();
    sb.start();
    assert_eq!(sb.task("flaky")["phase"], "idle");
}

#[test]
fn a_state_file_that_does_not_parse_is_kept_and_said() {
    let mut sb = Sandbox::new("bad-state");
    sb.stop_daemon();
    let state = sb.root.join("state/state.json");
    std::fs::write(&state, "{\"tasks\": {\"good\": {\"runs\"").unwrap();
    sb.start();
    sb.run("good");
    sb.wait_for("good", &["ok", "idle"], 30);
    sb.stop_daemon();
    let kept = sb.root.join("state/state.json.bad");
    assert!(std::fs::read_to_string(&kept).unwrap().ends_with("\"runs\""));
    assert!(std::fs::read_to_string(&state).unwrap().contains("\"good\""));
    // Said until somebody deals with the copy.
    sb.start();
    let o = sb.cmd().arg("ls").output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("state.json.bad"), "{o:?}");
    std::fs::remove_file(&kept).unwrap();
    let o = sb.cmd().arg("ls").output().unwrap();
    assert!(!String::from_utf8_lossy(&o.stderr).contains(".bad"), "{o:?}");
}

#[test]
fn clients_learn_the_daemons_protocol_version() {
    let sb = Sandbox::new("version");
    let reply: Value = serde_json::from_str(&sb.request(r#"{"cmd":"ping"}"#).unwrap()).unwrap();
    let v = reply["version"].as_u64().expect("no version in a reply");
    let snap: Value = serde_json::from_str(&sb.request(r#"{"cmd":"snapshot"}"#).unwrap()).unwrap();
    assert_eq!(snap["snapshot"]["version"].as_u64(), Some(v));
    let o = sb.cmd().arg("doctor").output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(out.lines().any(|l| l.contains("ok") && l.contains("this yard")), "{out}");
}

/// A daemon of another version, as far as a client can tell: it answers every
/// request with `reply` and a subscription with `events`.
#[cfg(unix)]
fn fake_daemon(root: &Path, reply: &'static str) -> std::thread::JoinHandle<()> {
    use std::io::{BufRead, BufReader, Write};
    std::fs::create_dir_all(root.join("run")).unwrap();
    let l = std::os::unix::net::UnixListener::bind(root.join("run/yard.sock")).unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let mut line = String::new();
            let _ = BufReader::new(s.try_clone().unwrap()).read_line(&mut line);
            if line.contains("shutdown") {
                return;
            }
            let _ = writeln!(s, "{reply}");
        }
    })
}

#[test]
#[cfg(unix)]
fn a_client_says_when_the_daemon_is_of_another_version() {
    for (name, reply, want) in [
        (
            "older",
            r#"{"ok":true,"message":"hi","snapshot":{"tasks":[],"mainline":{},"aggregate":{},"tabs":[],"problems":[],"now":1}}"#,
            "restart the daemon",
        ),
        ("newer", r#"{"ok":true,"message":"hi","version":99,"flavor":"mint","snapshot":{"version":99}}"#, "older than the running daemon"),
    ] {
        let root = std::env::temp_dir().join(format!("yard-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sb = Sandbox { root: root.clone(), daemon: None, path: None, env: vec![] };
        let t = fake_daemon(&root, reply);
        let o = sb.cmd().args(["ls", "--json"]).output().unwrap();
        assert!(o.status.success(), "{o:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains(want), "{o:?}");
        let o = sb.cmd().arg("doctor").output().unwrap();
        assert!(String::from_utf8_lossy(&o.stdout).contains(want), "{o:?}");
        let _ = sb.request(r#"{"cmd":"shutdown"}"#);
        t.join().unwrap();
        // Dropping it would start a real daemon to stop its tasks with.
        std::mem::forget(sb);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn only_one_of_many_daemons_started_at_once_runs() {
    let mut sb = Sandbox::new("twins");
    for round in 0..3 {
        sb.stop_daemon();
        let mut all: Vec<Child> =
            (0..8).map(|_| sb.cmd().arg("daemon").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()).collect();
        // The losers give up by themselves; exactly one stays and answers.
        let start = Instant::now();
        loop {
            all.retain_mut(|c| c.try_wait().ok().flatten().is_none());
            if all.len() == 1 {
                break;
            }
            assert!(start.elapsed() < limit(20), "round {round}: {} daemons run at once", all.len());
            std::thread::sleep(Duration::from_millis(100));
        }
        sb.daemon = all.pop();
        std::thread::sleep(Duration::from_millis(300));
        assert!(sb.daemon.as_mut().unwrap().try_wait().unwrap().is_none(), "round {round}: the last daemon left too");
        assert!(sb.request(r#"{"cmd":"ping"}"#).is_some_and(|r| r.contains("switchyard")), "round {round}");
    }
}

#[test]
fn a_daemon_with_another_runtime_dir_leaves_state_in_use_alone() {
    let mut sb = Sandbox::new("same-state");
    let other = sb.root.join("other-run");
    let second = |sb: &Sandbox| {
        let mut c = sb.cmd();
        c.env("SWITCHYARD_RUNTIME_DIR", &other).arg("daemon").stdout(Stdio::null()).stderr(Stdio::piped());
        c.spawn().unwrap()
    };
    let mut c = second(&sb);
    let start = Instant::now();
    while c.try_wait().unwrap().is_none() {
        if start.elapsed() > limit(20) {
            let _ = c.kill();
            let _ = c.wait();
            panic!("a second daemon runs on the first one's state");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let o = c.wait_with_output().unwrap();
    assert!(!o.status.success(), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("SWITCHYARD_STATE_DIR"), "{o:?}");
    assert!(sb.request(r#"{"cmd":"ping"}"#).is_some_and(|r| r.contains("switchyard")));

    // With the first one gone the state is free again.
    sb.stop_daemon();
    let mut c = second(&sb);
    let start = Instant::now();
    let up = loop {
        let o = sb.cmd().env("SWITCHYARD_RUNTIME_DIR", &other).args(["__request", r#"{"cmd":"ping"}"#]).output().unwrap();
        if String::from_utf8_lossy(&o.stdout).contains("switchyard") {
            break true;
        }
        if start.elapsed() > limit(10) {
            break false;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = c.kill();
    let _ = c.wait();
    assert!(up, "the state stayed locked after its daemon left");
}

#[test]
fn every_exec_caller_gets_its_own_exit_code_however_many_there_are() {
    let sb = Sandbox::new("exec-many");
    let work = sb.root.join("work");
    // The same command from six callers, each asking again the moment it has
    // its answer: ids come free and are taken again between one caller's look
    // and the next.
    std::thread::scope(|s| {
        for who in 0..6u32 {
            let (sb, work) = (&sb, &work);
            s.spawn(move || {
                for round in 0..5u32 {
                    let code = who * 10 + round;
                    let o = sb
                        .cmd()
                        .current_dir(work)
                        .env("WHO", format!("{round}-{who}"))
                        .env("CODE", code.to_string())
                        .args(["exec", "--"])
                        .args(cmds::SH)
                        .arg(cmds::pick("echo caller-$WHO; sleep 0.1; exit $CODE", "echo caller-%WHO%& exit /b %CODE%"))
                        .output()
                        .unwrap();
                    let out = String::from_utf8_lossy(&o.stdout).to_string();
                    assert_eq!(o.status.code(), Some(code as i32), "round {round} caller {who}: {o:?}");
                    assert_eq!(out.trim(), format!("caller-{round}-{who}"), "round {round} caller {who}: {o:?}");
                }
            });
        }
    });
    // One History record per run, each with its own log.
    let h = sb.cmd().args(["history", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap();
    let recs = h["records"].as_array().unwrap();
    assert_eq!(recs.len(), 30, "{h}");
    let logs: std::collections::BTreeSet<&str> = recs.iter().filter_map(|r| r["log"].as_str()).collect();
    assert_eq!(logs.len(), 30);
}

#[test]
fn stopping_a_queued_task_forgets_when_it_was_asked_for() {
    let sb = Sandbox::new("stop-queued");
    sb.run("heavy-a");
    sb.wait_for("heavy-a", &["building"], 30);
    sb.run("heavy-b");
    assert_eq!(sb.task("heavy-b")["phase"], "queued");
    std::thread::sleep(Duration::from_millis(1200 * slow()));
    sb.cmd().args(["stop", "heavy-b"]).output().unwrap();
    assert_eq!(sb.task("heavy-b")["phase"], "idle");
    sb.wait_for("heavy-a", &["ok", "idle"], 30);
    sb.run("heavy-b");
    sb.wait_for("heavy-b", &["ok"], 30);
    let h = sb.cmd().args(["history", "heavy-b", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap();
    let waited = h["records"][0]["queued_secs"].as_f64().unwrap();
    assert!(waited < 1.0 * slow() as f64, "the wait before it was stopped counted: {waited}");
}

#[test]
fn a_queued_exec_leaves_when_stopped_or_when_its_caller_dies() {
    let sb = Sandbox::new("exec-queued");
    let work = sb.root.join("work");
    let spawn = |what: &str| {
        sb.cmd()
            .current_dir(&work)
            .args(["exec", "--"])
            .args(cmds::SH)
            .arg(format!("mkdir ran-{what}"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let gone = |id: &str, secs: u64| {
        let start = Instant::now();
        while sb.task(id) != Value::Null {
            assert!(start.elapsed() < limit(secs), "{id} stayed: {}", sb.task(id));
            std::thread::sleep(Duration::from_millis(150));
        }
    };
    let blocker = sb.cmd().current_dir(&work).args(["exec", "--"]).args(cmds::sleep_argv(120)).stdout(Stdio::null()).spawn().unwrap();
    let blocking = cmds::pick("exec.work.sleep-120", "exec.work.ping-121");
    sb.wait_for(&blocking, &["building"], 30);

    // Stopped from the board: the caller hears it, and nothing is left behind.
    let stopped = spawn("stopped");
    sb.wait_for("exec.work.mkdir-ran-stopped", &["queued", "waiting"], 30);
    sb.cmd().args(["stop", "exec.work.mkdir-ran-stopped"]).output().unwrap();
    gone("exec.work.mkdir-ran-stopped", 5);
    let o = stopped.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(130), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("removed from the queue"), "{o:?}");

    // Its caller killed outright, with no chance to say so.
    let mut killed = spawn("killed");
    sb.wait_for("exec.work.mkdir-ran-killed", &["queued", "waiting"], 30);
    killed.kill().unwrap();
    killed.wait().unwrap();
    gone("exec.work.mkdir-ran-killed", 30);

    sb.cmd().args(["stop", &blocking]).output().unwrap();
    assert_eq!(blocker.wait_with_output().unwrap().status.code(), Some(130));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!work.join("ran-stopped").exists() && !work.join("ran-killed").exists());
}

#[test]
#[cfg(unix)]
fn detached_exec_waits_while_queued() {
    use std::os::unix::process::CommandExt;
    let mut sb = Sandbox::new("exec-detached");
    sb.stop_daemon();
    let cfg = sb.root.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap().replace("min_free = \"1M\"\n", "share_cores = 0\nmax_jobs = 1\nmin_free = \"0\"\n");
    std::fs::write(&cfg, text).unwrap();
    sb.start();
    let work = sb.root.join("work");
    let release = work.join("release");

    let blocker_cmd =
        format!("i=0; while [ ! -e '{}' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done; echo blocker", release.display());
    let blocker = sb
        .cmd()
        .current_dir(&work)
        .args(["exec", "--here", "--", "sh", "-c", &blocker_cmd])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until("blocker building", 20, || {
        let ls = sb.cmd().args(["ls", "--json"]).output().unwrap();
        serde_json::from_slice::<Value>(&ls.stdout)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .is_some_and(|a| a.iter().any(|t| t["phase"] == "building" && t["id"].as_str().is_some_and(|id| id.starts_with("exec."))))
    });

    let mut cmd = sb.cmd();
    cmd.current_dir(&work)
        .args(["exec", "--here", "--", "sh", "-c", "echo detached_ran; exit 7"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut detached = cmd.spawn().unwrap();
    until("detached exec queued", 20, || {
        let ls = sb.cmd().args(["ls", "--json"]).output().unwrap();
        serde_json::from_slice::<Value>(&ls.stdout).ok().and_then(|v| v.as_array().cloned()).is_some_and(|a| {
            a.iter().any(|t| {
                matches!(t["phase"].as_str(), Some("queued" | "waiting")) && t["id"].as_str().is_some_and(|id| id.starts_with("exec."))
            })
        })
    });

    // Ignored SIGHUP must not abort the detached exec while it waits.
    unsafe {
        libc::kill(detached.id() as i32, libc::SIGHUP);
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(detached.try_wait().unwrap().is_none(), "detached exec exited while still queued");

    std::fs::write(&release, "").unwrap();
    let bo = blocker.wait_with_output().unwrap();
    assert_eq!(bo.status.code(), Some(0), "{bo:?}");
    let out = detached.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("detached_ran"), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("queued on the main line"), "{out:?}");
}

#[test]
#[cfg(unix)]
fn an_exec_gets_its_callers_environment_as_it_is_and_nobody_else_does() {
    use std::os::unix::ffi::OsStrExt;
    let sb = Sandbox::new("exec-env");
    let work = sb.root.join("work");
    let exec = || {
        let mut c = sb.cmd();
        c.current_dir(&work).stdout(Stdio::piped()).stderr(Stdio::piped()).arg("exec").arg("--");
        c
    };
    // Verbatim: not trimmed, no ~ and no $VAR expanded. An exported bash
    // function comes along; a value that is not UTF-8 is left out.
    let o = exec()
        .args(["sh", "-c", "printf '[%s]' \"$TILDE\" \"$DOLLAR\" \"$SPACES\" \"$RAW\""])
        .env("TILDE", "~")
        .env("DOLLAR", "$HOME/${USER}")
        .env("SPACES", "  two  ")
        .env("RAW", std::ffi::OsStr::from_bytes(b"\xff\xfe"))
        .env("BASH_FUNC_greet%%", "() {  echo hi\n}")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(out.contains("[~][$HOME/${USER}][  two  ][]"), "{out}");
    // Asked of env itself: dash passes on no name it could not have set.
    let o = exec().arg("env").env("BASH_FUNC_greet%%", "() {  echo hi\n}").output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(out.contains("BASH_FUNC_greet%%=() {  echo hi"), "{out}");

    // A manifest's values are still written with ~ and $VAR.
    std::fs::write(
        sb.root.join("config/tasks.d/env.toml"),
        "[task.env]\nsteps = ['echo \"home=$WHERE\"']\nenv = { WHERE = \"$HOME/x\" }\n",
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    sb.run("env");
    sb.wait_for("env", &["ok", "idle"], 30);
    let log = sb.cmd().args(["log", "env"]).output().unwrap();
    let home = std::env::var("HOME").unwrap();
    assert!(String::from_utf8_lossy(&log.stdout).contains(&format!("home={home}/x")), "{log:?}");

    // While it runs, its secret is in no file of ours, no command line and no unit.
    let secret = format!("s3cret-{}", std::process::id());
    let child = exec().args(["sh", "-c", "test -n \"$TOKEN\" && sleep 4"]).env("TOKEN", &secret).spawn().unwrap();
    sb.wait_for("exec.work.test-token", &["building"], 30);
    std::thread::sleep(Duration::from_millis(500));
    let mut found = vec![];
    let mut dirs = vec![sb.root.clone()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if std::fs::read(&p).is_ok_and(|b| String::from_utf8_lossy(&b).contains(&secret)) {
                found.push(p.display().to_string());
            }
        }
    }
    assert!(found.is_empty(), "the secret is in {found:?}");
    if cfg!(target_os = "linux") {
        for e in std::fs::read_dir("/proc").unwrap().flatten() {
            let line = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
            assert!(!String::from_utf8_lossy(&line).contains(&secret), "the secret is on the command line of {:?}", e.path());
        }
        let units = Command::new("systemctl").args(["--user", "show", "switchyard-exec_work_test-token-*"]).output();
        if let Ok(u) = units {
            assert!(!String::from_utf8_lossy(&u.stdout).contains(&secret), "the secret is in the unit's properties");
        }
    }
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(0), "the command saw no TOKEN: {o:?}");
}

impl Sandbox {
    /// `yard exec` of a script, in the background.
    fn spawn_exec(&self, script: &str, env: &[(&str, &str)]) -> Child {
        self.cmd()
            .current_dir(self.root.join("work"))
            .envs(env.iter().copied())
            .args(["exec", "--"])
            .args(cmds::SH)
            .arg(script)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Ends the daemon the hard way.
    fn kill_daemon(&mut self) {
        let mut d = self.daemon.take().unwrap();
        d.kill().unwrap();
        d.wait().unwrap();
    }
}

#[test]
fn a_restart_leaves_a_daemon_running() {
    let mut sb = Sandbox::new("restart");
    let o = sb.cmd().arg("restart").output().unwrap();
    assert!(o.status.success(), "{o:?}");
    // The new one, once the old one is gone for good.
    sb.daemon.take().unwrap().wait().unwrap();
    let up = sb.request(r#"{"cmd":"ping"}"#).unwrap_or_default();
    assert!(up.contains("\"ok\":true"), "{up}");
}

#[test]
fn execs_wait_through_a_daemon_restart() {
    let mut sb = Sandbox::new("exec-restart");
    // One runs, two wait behind it, each with an environment of its own.
    // Long enough to still be running after two restarts on a slow machine.
    let secs = 7 * slow();
    let running = sb.spawn_exec(
        &cmds::pick(
            &format!("echo run-$WHO; sleep {secs}; echo done-$WHO; exit 7"),
            &format!("echo run-%WHO%& ping -n {} 127.0.0.1 > nul& echo done-%WHO%& exit /b 7", secs + 1),
        ),
        &[("WHO", "one")],
    );
    sb.wait_for("exec.work.echo-run-who", &["building"], 30);
    let script = cmds::pick("echo got-$WHO; exit $CODE", "echo got-%WHO%& exit /b %CODE%");
    let a = sb.spawn_exec(&script, &[("WHO", "a ~ $X"), ("CODE", "4")]);
    sb.wait_for("exec.work.echo-got-who", &["queued", "waiting"], 30);
    let b = sb.spawn_exec(&script, &[("WHO", "b"), ("CODE", "5")]);
    sb.wait_for("exec.work.echo-got-who-2", &["queued", "waiting"], 30);

    // What waits is on disk with its environment, for the user's eyes only.
    let queue = sb.root.join("run/runs/queue.json");
    assert!(std::fs::read_to_string(&queue).unwrap().contains("a ~ $X"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in std::fs::read_dir(sb.root.join("run/runs")).unwrap().flatten().filter(|f| f.path().is_file()) {
            assert_eq!(f.metadata().unwrap().permissions().mode() & 0o077, 0, "{:?} is not private", f.path());
        }
    }

    // Once killed outright and once shut down, with a moment of nobody there.
    sb.kill_daemon();
    std::thread::sleep(Duration::from_millis(600));
    sb.start();
    assert_eq!(sb.task("exec.work.echo-run-who")["phase"], "building");
    assert_eq!(sb.task("exec.work.echo-got-who")["queue_pos"], 0);
    assert_eq!(sb.task("exec.work.echo-got-who-2")["queue_pos"], 1);
    std::thread::sleep(Duration::from_millis(600));
    sb.stop_daemon();
    sb.start();

    for (child, code, want) in [(running, 7, "done-one"), (a, 4, "got-a ~ $X"), (b, 5, "got-b")] {
        let o = child.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(code), "{want}: {o:?}");
        assert!(String::from_utf8_lossy(&o.stdout).contains(want), "{want}: {o:?}");
    }
    let start = Instant::now();
    while std::fs::read_to_string(&queue).unwrap().contains("a ~ $X") {
        assert!(start.elapsed() < limit(5), "the environment stayed in queue.json");
        std::thread::sleep(Duration::from_millis(100));
    }
    // One record each, the running one with its step.
    let h = sb.cmd().args(["history", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap();
    let recs = h["records"].as_array().unwrap();
    assert_eq!(recs.len(), 3, "{h}");
    let first = recs.iter().find(|r| r["task"] == "exec.work.echo-run-who").unwrap();
    assert_eq!(first["message"], "exit 7 in step 1 of 1", "{first}");
    assert_eq!(first["steps"].as_array().unwrap().len(), 1, "{first}");
}

#[test]
fn a_caller_that_does_not_come_back_after_a_restart_loses_its_place() {
    let mut sb = Sandbox::new("exec-orphan");
    let secs = 14 * slow() as u32;
    let running = sb.spawn_exec(&cmds::sleep(secs), &[]);
    sb.wait_for(&cmds::pick(&format!("exec.work.sleep-{secs}"), &format!("exec.work.ping-{}", secs + 1)), &["building"], 30);
    let mut dead = sb.spawn_exec("mkdir ran-dead", &[]);
    let mut live = sb.spawn_exec("mkdir ran-live", &[]);
    sb.wait_for("exec.work.mkdir-ran-dead", &["queued", "waiting"], 30);
    sb.wait_for("exec.work.mkdir-ran-live", &["queued", "waiting"], 30);
    sb.stop_daemon();
    dead.kill().unwrap();
    dead.wait().unwrap();
    sb.start();
    assert_eq!(sb.task("exec.work.mkdir-ran-dead")["phase"], "queued");
    let start = Instant::now();
    while sb.task("exec.work.mkdir-ran-dead") != Value::Null {
        assert!(start.elapsed() < limit(30), "the orphan stayed queued");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(live.wait().unwrap().success());
    running.wait_with_output().unwrap();
    assert!(sb.root.join("work/ran-live").exists() && !sb.root.join("work/ran-dead").exists());
}

#[test]
fn a_delivery_that_spans_a_restart_is_recorded() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let mut sb = Sandbox::new("restart-deploy");
    let repo = sb.root.join("repos/game");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&repo, &["init", "-q"]));
    std::fs::write(repo.join("f.txt"), "one").unwrap();
    assert!(git(&repo, &["add", "."]));
    assert!(git(&repo, &["commit", "-q", "-m", "one"]));
    std::fs::write(
        sb.root.join("config/tasks.d/ship.toml"),
        format!(
            "[task.ship]\ndir = \"{}\"\nsteps = [\"{}\"]\ntarget = \"deck\"\n",
            repo.to_string_lossy().replace('\\', "/"),
            cmds::sleep(4 * slow() as u32)
        ),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let o = sb.cmd().args(["run", "ship", "--at", "in 1s"]).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    sb.wait_for("ship", &["building"], 20);
    sb.kill_daemon();
    sb.start();
    sb.wait_for("ship", &["building"], 10);
    sb.wait_for("ship", &["ok", "idle"], 30);
    let o = sb.cmd().args(["where", "--json"]).output().unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v[0]["targets"][0]["state"], "head", "{v}");
    let h = sb.cmd().args(["history", "ship", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap();
    assert_eq!(h["records"][0]["trigger"], "schedule", "{h}");
    assert_eq!(h["records"][0]["git"]["branch"], "main", "{h}");
}

#[test]
fn a_broken_config_at_start_keeps_what_runs_and_waits() {
    let mut sb = Sandbox::new("broken-config");
    sb.run("server");
    sb.wait_for("server", &["running"], 30);
    sb.run("light-a");
    sb.wait_for("light-a", &["building"], 30);
    sb.run("heavy-b");
    assert_eq!(sb.task("heavy-b")["phase"], "queued");
    sb.stop_daemon();
    let overlay = sb.root.join("config/tasks.d/e2e.toml");
    let good = std::fs::read_to_string(&overlay).unwrap();
    std::fs::write(&overlay, "[task.oops\n").unwrap();
    sb.start();
    // The last version that parsed counts, and the board says so.
    assert_eq!(sb.task("good")["phase"], "idle");
    let o = sb.cmd().arg("ls").output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("the last version that did counts"), "{o:?}");
    assert_eq!(sb.task("server")["phase"], "running");
    assert_eq!(sb.task("light-a")["phase"], "building");
    assert_eq!(sb.task("heavy-b")["phase"], "queued");
    sb.wait_for("heavy-b", &["building"], 30);
    sb.wait_for("heavy-b", &["ok", "idle"], 30);
    sb.cmd().args(["stop", "server"]).output().unwrap();
    sb.wait_for("server", &["idle"], 30);
    std::fs::write(&overlay, good).unwrap();
    sb.cmd().arg("reload").output().unwrap();
    assert_eq!(sb.task("good")["phase"], "idle");
    let h = sb.cmd().args(["history", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap();
    let outcome = |id: &str| h["records"].as_array().unwrap().iter().find(|r| r["task"] == id).map(|r| r["outcome"].clone());
    assert_eq!(outcome("server"), Some("stopped".into()), "{h}");
    assert_eq!(outcome("light-a"), Some("ok".into()), "{h}");
    assert_eq!(outcome("heavy-b"), Some("ok".into()), "{h}");
}

#[test]
fn runs_an_older_daemon_left_are_picked_up() {
    let mut sb = Sandbox::new("old-runs");
    let secs = 5 * slow();
    let child = sb.spawn_exec(
        &cmds::pick(
            &format!("echo old-one; sleep {secs}; exit 6"),
            &format!("echo old-one& ping -n {} 127.0.0.1 > nul& exit /b 6", secs + 1),
        ),
        &[],
    );
    sb.wait_for("exec.work.echo-old-one", &["building"], 30);
    sb.stop_daemon();
    // Older daemons wrote neither a run's definition nor its meta, and no queue.
    let active = sb.root.join("run/runs/active.json");
    let mut recs: Value = serde_json::from_str(&std::fs::read_to_string(&active).unwrap()).unwrap();
    for r in recs.as_array_mut().unwrap() {
        for k in ["meta", "def"] {
            r.as_object_mut().unwrap().remove(k).unwrap();
        }
    }
    std::fs::write(&active, recs.to_string()).unwrap();
    std::fs::remove_file(sb.root.join("run/runs/queue.json")).unwrap();
    sb.start();
    let t = sb.task("exec.work.echo-old-one");
    assert_eq!((t["phase"].as_str(), t["label"].as_str()), (Some("building"), Some("work · echo old-one")), "{t}");
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(6), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("old-one"), "{o:?}");
}

#[test]
fn a_killed_daemon_never_runs_a_job_twice() {
    let mut sb = Sandbox::new("kill-no-dup");
    let runs_dir = sb.root.join("run/runs");
    let active_path = runs_dir.join("active.json");
    let queue_path = runs_dir.join("queue.json");
    let work = sb.root.join("work");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();

    // Case 1: unlaunched `launching` record in active.json (env file still
    // present, no unit, no exit file) duplicated in queue.json runs exactly once.
    sb.run("heavy-a");
    sb.wait_for("heavy-a", &["building"], 30);
    let c1 = sb.spawn_exec("echo unlaunched >> unlaunched.tok", &[]);
    let t1 = "exec.work.echo-unlaunched";
    sb.wait_for(t1, &["queued", "waiting"], 30);
    sb.stop_daemon();
    let q: Value = serde_json::from_str(&std::fs::read_to_string(&queue_path).unwrap()).unwrap();
    let q1 = q["queue"].as_array().unwrap().iter().find(|x| x["task"] == t1).unwrap().clone();
    let r1 = q1["pending"]["run"].as_u64().unwrap();
    std::fs::write(runs_dir.join(format!("{r1}.build.env")), "{}").unwrap();
    let mut active: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&active_path).unwrap()).unwrap();
    active.push(serde_json::json!({
        "id": r1,
        "tries": 0,
        "task": t1,
        "phase": "build",
        "handle": { "name": format!("switchyard-fake-{r1}-build") },
        "started": now,
        "run_cmd": null,
        "heavy": true,
        "build_secs": 0.0,
        "had_steps": true,
        "stopping": false,
        "launching": q1["pending"],
        "meta": { "run": r1, "requested": now, "started": now, "followed": true },
        "def": q1["def"],
    }));
    std::fs::write(&active_path, serde_json::to_string(&active).unwrap()).unwrap();
    sb.start();
    let o1 = c1.wait_with_output().unwrap();
    assert_eq!(o1.status.code(), Some(0), "case 1: {o1:?}");
    let lines1 = std::fs::read_to_string(work.join("unlaunched.tok")).unwrap_or_default();
    assert_eq!(lines1.lines().count(), 1, "unlaunched job ran {} times", lines1.lines().count());

    // Case 2: `launching` record whose phase already finished (exit file
    // present, env file gone) duplicated in queue.json is NOT run again.
    sb.run("light-a");
    sb.wait_for("light-a", &["building"], 30);
    let c2 = sb.spawn_exec("echo launched >> launched.tok", &[]);
    let t2 = "exec.work.echo-launched";
    sb.wait_for(t2, &["queued", "waiting"], 30);
    sb.stop_daemon();
    let q: Value = serde_json::from_str(&std::fs::read_to_string(&queue_path).unwrap()).unwrap();
    let q2 = q["queue"].as_array().unwrap().iter().find(|x| x["task"] == t2).unwrap().clone();
    let r2 = q2["pending"]["run"].as_u64().unwrap();
    let _ = std::fs::remove_file(runs_dir.join(format!("{r2}.build.env")));
    std::fs::write(runs_dir.join(format!("{r2}.build.exit")), "0 0\n").unwrap();
    let mut active: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&active_path).unwrap()).unwrap();
    active.push(serde_json::json!({
        "id": r2,
        "tries": 0,
        "task": t2,
        "phase": "build",
        "handle": { "name": format!("switchyard-fake-{r2}-build") },
        "started": now,
        "run_cmd": null,
        "heavy": true,
        "build_secs": 0.0,
        "had_steps": true,
        "stopping": false,
        "launching": q2["pending"],
        "meta": { "run": r2, "requested": now, "started": now, "followed": true },
        "def": q2["def"],
    }));
    std::fs::write(&active_path, serde_json::to_string(&active).unwrap()).unwrap();
    sb.start();
    let o2 = c2.wait_with_output().unwrap();
    assert_eq!(o2.status.code(), Some(0), "case 2: {o2:?}");
    assert!(!work.join("launched.tok").exists(), "already-launched job ran a second time");
    sb.wait_for("light-a", &["ok", "idle"], 30);

    // Case 3: live SIGKILL rounds with 4 parallel short execs queued behind a
    // blocker in a fresh single-lane sandbox (max_jobs = 1) so every child is
    // past ensure_daemon() and queued before SIGKILL hits the launch window.
    let mut sb = Sandbox::new("kill-no-dup-live");
    let cfg_path = sb.root.join("config/config.toml");
    let cfg_text = std::fs::read_to_string(&cfg_path).unwrap().replace("[mainline]\n", "[mainline]\nmax_jobs = 1\n");
    std::fs::write(&cfg_path, cfg_text).unwrap();
    sb.cmd().arg("reload").output().unwrap();
    let work = sb.root.join("work");
    let rounds = if cfg!(windows) { 3u64 } else { 6u64 };
    for round in 0..rounds {
        sb.run("heavy-a");
        sb.wait_for("heavy-a", &["building"], 30);
        let mut children = Vec::new();
        for j in 0..4u64 {
            let name = format!("tok_{round}_{j}");
            let script = format!("echo {name} >> {name}");
            let id = format!("exec.work.echo-tok-{round}-{j}");
            children.push((name, id, sb.spawn_exec(&script, &[])));
        }
        for (_, id, _) in &children {
            sb.wait_for(id, &["queued", "waiting"], 30);
        }
        let _ = sb.cmd().args(["stop", "heavy-a"]).output();
        let delay = (20 + (round * 47) % 160) * slow();
        std::thread::sleep(Duration::from_millis(delay));
        sb.kill_daemon();
        sb.start();
        for (name, _, child) in children {
            let o = child.wait_with_output().unwrap();
            assert_eq!(o.status.code(), Some(0), "{name}: {o:?}");
            let body = std::fs::read_to_string(work.join(&name)).unwrap_or_default();
            assert_eq!(body.lines().count(), 1, "{name} ran {} times", body.lines().count());
        }
        sb.wait_for("heavy-a", &["idle", "ok", "failed"], 30);
    }
}

/// Units of this sandbox's daemon the user manager still knows, whatever
/// their state. Other tests' units are told apart by the task's name.
#[cfg(target_os = "linux")]
fn units_of(task: &str) -> Vec<String> {
    let o = Command::new("systemctl")
        .args(["--user", "list-units", "--all", "--plain", "--no-legend", &format!("switchyard-{task}-*")])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).lines().map(String::from).collect()
}

#[test]
#[cfg(target_os = "linux")]
fn an_out_of_memory_kill_says_so_and_leaves_no_unit() {
    let sb = Sandbox::new("oom");
    let doctor = sb.cmd().arg("doctor").output().unwrap();
    if !String::from_utf8_lossy(&doctor.stdout).contains("task backend: systemd") {
        return;
    }
    let tag = format!("oom{}", std::process::id());
    let work = sb.root.join("work").to_string_lossy().to_string();
    std::fs::write(
        sb.root.join("config/tasks.d/oom.toml"),
        format!(
            r#"
[defaults]
dir = "{work}"
notify = "never"
mem = "48M"
[task.{tag}-step]
steps = ["head -c 400M /dev/zero | tail > /dev/null"]
[task.{tag}-runner]
steps = ["kill -9 $PPID; sleep 5"]
[task.{tag}-fail]
steps = ["exit 3"]
[task.{tag}-ok]
steps = ["true"]
"#
        ),
    )
    .unwrap();
    sb.cmd().arg("reload").output().unwrap();
    for (what, phases, message) in [
        // The step is killed, the runner lives to tell.
        ("step", vec!["failed"], "killed: hit the 48 MB memory cap"),
        // The runner is killed: systemd knows.
        ("runner", vec!["failed"], "step 1 of 1 crashed (signal 9)"),
        ("fail", vec!["failed"], "exit 3 in step 1 of 1"),
        ("ok", vec!["ok"], ""),
    ] {
        let id = format!("{tag}-{what}");
        sb.run(&id);
        let t = sb.wait_for(&id, &phases, 30);
        assert!(t["message"].as_str().unwrap_or("").starts_with(message), "{what}: {t}");
    }
    let start = Instant::now();
    while !units_of(&tag).is_empty() {
        assert!(start.elapsed() < limit(10), "units pile up: {:?}", units_of(&tag));
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn slow_tools_do_not_hold_up_the_daemon() {
    use std::os::unix::fs::PermissionsExt;
    let mut sb = Sandbox::new("slow");
    sb.stop_daemon();
    // A git that takes its time over a run's commit, and a pacman that does too.
    let bin = sb.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (name, script) in
        [("git", "case \"$*\" in *'log -1'*) sleep 3; printf 'abc1234\\nHEAD -> main\\n'; exit;; esac; exit 1"), ("pacman", "sleep 3")]
    {
        let f = bin.join(name);
        std::fs::write(&f, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    sb.path = Some(format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
    let cfg = sb.root.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap().replace("[shelf]\n", "[shelf]\ntools = \"pacman\"\n");
    std::fs::write(&cfg, text).unwrap();
    sb.start();
    let quick = |what: &str| {
        let start = Instant::now();
        assert!(sb.request(r#"{"cmd":"ping"}"#).is_some_and(|r| r.contains("switchyard")));
        assert!(start.elapsed() < Duration::from_millis(1500), "{what}: the daemon took {:?} to answer", start.elapsed());
    };
    let begun = Instant::now();
    sb.run("good");
    quick("a start");
    assert_eq!(sb.task("good")["phase"], "building");
    let mut shelf = sb.cmd().args(["__request", r#"{"cmd":"shelf"}"#]).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    quick("the shelf");
    // Stopped before its unit is there: it never runs.
    sb.run("heavy-a");
    sb.wait_for("heavy-a", &["building"], 5);
    sb.cmd().args(["stop", "heavy-a"]).output().unwrap();
    quick("a stop");
    // The commit still comes first.
    sb.wait_for("good", &["ok", "idle"], 30);
    assert!(begun.elapsed() >= Duration::from_secs(3));
    let t = sb.wait_for("heavy-a", &["idle"], 30);
    assert_eq!(t["last"]["outcome"], "stopped", "{t}");
    assert!(shelf.wait().unwrap().success());
    let h = sb.cmd().args(["history", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap();
    let rec = |id: &str| h["records"].as_array().unwrap().iter().find(|r| r["task"] == id).unwrap().clone();
    assert_eq!(rec("good")["git"]["sha"], "abc1234");
    assert!(rec("heavy-a")["steps"].as_array().unwrap().is_empty(), "a stopped start ran: {h}");
    // A run that had no unit when the daemon was killed starts with the next one.
    sb.run("heavy-b");
    sb.wait_for("heavy-b", &["building"], 5);
    sb.kill_daemon();
    sb.start();
    sb.wait_for("heavy-b", &["ok", "idle"], 30);
    assert_eq!(sb.task("heavy-b")["last"]["outcome"], "ok");
}

/// A daemon a command starts must not keep that command's output open.
#[test]
fn a_command_that_starts_the_daemon_still_ends() {
    let mut sb = Sandbox::new("autostart");
    sb.stop_daemon();
    // The gate runs inside a task, which is no place to start a daemon from.
    let child = sb.cmd().arg("ls").env_remove("YARD_TASK").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    let out = rx.recv_timeout(limit(30));
    let _ = sb.request(r#"{"cmd":"shutdown"}"#);
    let out = out.expect("its output never ended").unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("good"), "{out:?}");
}

/// Docker as far as the served lane needs it: containers are process trees under
/// `S`, their logs timestamped as `docker logs --timestamps` has them. A
/// container that exits 137 with a cap under 100 MB was killed for memory.
#[cfg(target_os = "linux")]
const FAKE_DOCKER: &str = r#"#!/bin/sh
S=@STATE@
mkdir -p "$S/images" "$S/c"
cmd="$1"; shift
img() { echo "$1" | tr '/:' '__'; }
state() { if [ -f "$S/c/$1/code" ]; then echo exited; else echo running; fi; }
mine() { for d in "$S"/c/*/; do [ -d "$d" ] || continue; n=$(basename "$d"); grep -q "^$1\$" "$d/labels" && echo "$n"; done; }
case "$cmd" in
info)
  case "$*" in *ServerVersion*) if [ -e "$S/dead" ]; then echo "Cannot connect to the Docker daemon" >&2; exit 1; fi ;; esac
  echo "8 17179869184" ;;
image) [ -e "$S/images/$(img "$2")" ] ;;
images|rmi|volume) exit 0 ;;
build)
  while [ $# -gt 0 ]; do case "$1" in -t) tag="$2"; shift 2;; -f) f="$2"; shift 2;; *) shift;; esac; done
  [ -f "$f" ] || { echo "no Dockerfile at $f" >&2; exit 1; }
  if grep -q '^# SLOW_BUILD$' "$f"; then
    sleep 30 & pid=$!; echo $pid > "$S/build.pid.tmp" && mv "$S/build.pid.tmp" "$S/build.pid"
    trap 'kill -TERM $pid 2>/dev/null; exit 143' TERM
    wait $pid
  fi
  echo "built $tag"; echo "$tag" >> "$S/builds"; touch "$S/images/$(img "$tag")" ;;
run)
  name=""; src=""; wd=/src; envf=""; mem=0; labels=""
  while [ $# -gt 0 ]; do case "$1" in
    -d|--init) shift ;;
    --name) name="$2"; shift 2 ;;
    --label) labels="$labels$2
"; shift 2 ;;
    --memory) mem="$2"; shift 2 ;;
    -v) case "$2" in *:/src) src="${2%:/src}" ;; esac; shift 2 ;;
    -w) wd="$2"; shift 2 ;;
    --env-file) envf="$2"; shift 2 ;;
    -*) shift 2 ;;
    *) break ;;
  esac; done
  shift
  d="$S/c/$name"; mkdir -p "$d"; printf '%s' "$labels" > "$d/labels"; cp "$envf" "$d/env"
  [ "$mem" -lt 100000000 ] && touch "$d/oomable"
  printf '%s\n' "$@" > "$d/argv"
  cat > "$d/body.sh" <<BODY
{ sh -c 'echo \$\$ > "$d/cpid"; cd "$src${wd#/src}" && exec env -i PATH="\$PATH" \$(cat "$d/env") "\$@"' sh "\$@" 2>&1; echo \$? > "$d/rc"; } |
  while IFS= read -r l; do printf '%s %s\n' "\$(date -u +%Y-%m-%dT%H:%M:%S.%NZ)" "\$l"; done >> "$d/log"
mv "$d/rc" "$d/code"
BODY
  touch "$d/log"
  setsid sh "$d/body.sh" "$@" >/dev/null 2>&1 </dev/null &
  echo "$name" ;;
inspect)
  name=""; fmt=""
  while [ $# -gt 0 ]; do case "$1" in --type) shift 2 ;; -f|--format) fmt="$2"; shift 2 ;; *) name="$1"; shift ;; esac; done
  d="$S/c/$name"
  [ -d "$d" ] || { echo "Error: No such container: $name" >&2; exit 1; }
  if [ -n "$fmt" ]; then
    code=0; [ -f "$d/code" ] && code=$(cat "$d/code")
    oom=false; [ "$code" = 137 ] && [ -f "$d/oomable" ] && oom=true
    [ -f "$d/oomable" ] && grep -q ' child-oom$' "$d/log" && oom=true
    echo "$(state "$name") $code $oom"
  fi ;;
logs)
  since=""; name=""
  while [ $# -gt 0 ]; do case "$1" in -f|--timestamps) shift ;; --since) since="$2"; shift 2 ;; *) name="$1"; shift ;; esac; done
  d="$S/c/$name"; i=0
  while :; do
    done=0; [ -f "$d/code" ] && done=1
    n=$(wc -l < "$d/log")
    if [ "$n" -gt "$i" ]; then sed -n "$((i+1)),${n}p" "$d/log" | awk -v s="$since" 's == "" || $1 >= s'; i=$n; fi
    [ $done = 1 ] && break
    sleep 0.2
  done ;;
stop)
  name="$3"; [ -f "$S/c/$name/cpid" ] && kill -TERM "$(cat "$S/c/$name/cpid")" 2>/dev/null; sleep 0.5 ;;
rm)
  for name in "$@"; do [ "$name" = -f ] && continue
    [ -f "$S/c/$name/cpid" ] && kill -KILL "$(cat "$S/c/$name/cpid")" 2>/dev/null
    rm -rf "$S/c/$name"; echo "$name" >> "$S/removed"; done ;;
ps)
  q=0; owner=""; fmt=""
  while [ $# -gt 0 ]; do case "$1" in -q) q=1; shift ;; -a) shift ;; --filter) owner="${2#label=}"; shift 2 ;; -f|--format) fmt="$2"; shift 2 ;; *) shift 2 ;; esac; done
  for n in $(mine "$owner"); do
    if [ $q = 1 ]; then
      [ "$(state "$n")" = running ] && echo "$n"
    else
      case "$fmt" in
        *".ID"*) echo "$n $n $(state "$n")" ;;
        *) echo "$n $(state "$n")" ;;
      esac
    fi
  done ;;
stats)
  for a in "$@"; do case "$a" in yard-*) echo "$a 50.00% 10MiB / 1GiB" ;; esac; done ;;
*) echo "fake docker: $cmd?" >&2; exit 1 ;;
esac
"#;

#[cfg(target_os = "linux")]
fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A link's `ssh` that runs `yard link` with `to`'s folders, as a forced
/// command on that machine would.
#[cfg(target_os = "linux")]
fn link_to(from: &Sandbox, to: &Sandbox, name: &str) -> PathBuf {
    let fake = from.root.join(name);
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nshift\nexport SWITCHYARD_CONFIG_DIR='{}' SWITCHYARD_STATE_DIR='{}' SWITCHYARD_RUNTIME_DIR='{}'\nexec sh -c \"$1\"\n",
            to.root.join("config").display(),
            to.root.join("state").display(),
            to.root.join("run").display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    fake
}

/// Two daemons: A sends execs from a repo with `[remote]` to its place
/// `frost`, which is B, over B's attended link. B stages the tree, runs the
/// job in its served lane (Docker here is a fake), keeps its log in its own
/// History and holds its outputs until A collects them. On A it behaves as a
/// run here would.
#[test]
#[cfg(target_os = "linux")]
fn an_exec_from_a_repo_with_remote_runs_on_a_peer() {
    let mut b = Sandbox::new("serve-b");
    let mut a = Sandbox::new("serve-a");
    let bin = b.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let docker_state = b.root.join("docker");
    write_script(&bin.join("fake-docker"), &FAKE_DOCKER.replace("@STATE@", &docker_state.to_string_lossy()));
    let config = b.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "[serve]\nwork = \"{}\"\ndocker = [\"{}\"]\ncores = 4\nmem = \"1G\"\nvolumes = {{ roms = \"/srv/roms\" }}\n",
        b.root.join("served").display(),
        bin.join("fake-docker").display()
    ));
    std::fs::write(&config, text).unwrap();
    b.stop_daemon();
    b.start();

    // A sender may name nothing outside the stage it opened and its own
    // cache folder: B refuses such a job before anything runs.
    {
        use std::io::{BufRead, Write};
        let mut c = b.cmd().args(["link", "--attended"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut stdin = c.stdin.take().unwrap();
        let mut out = std::io::BufReader::new(c.stdout.take().unwrap()).lines();
        let mut ask = |line: String| -> Value {
            writeln!(stdin, "{line}").unwrap();
            serde_json::from_str(&out.next().unwrap().unwrap()).unwrap()
        };
        let r = ask(r#"{"cmd":"serve_stage","key":"probe","files":[]}"#.into());
        let stage = r["stage"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
        assert_eq!(ask(format!(r#"{{"cmd":"serve_staged","stage":"{stage}"}}"#))["ok"], true);
        let job = |extra: Value| {
            let mut j = serde_json::json!({"stage": stage, "argv": ["true"], "image": "Dockerfile", "tag": "yard/x:1", "mem": 1000000});
            for (k, v) in extra.as_object().unwrap() {
                j[k] = v.clone();
            }
            serde_json::json!({"cmd": "serve_exec", "job": j}).to_string()
        };
        use serde_json::json;
        for (extra, why) in [
            (json!({"stage": "../x"}), "no stage"),
            (json!({"rel": "../.."}), "bad folder"),
            (json!({"image": "/etc/passwd"}), "bad image"),
            (json!({"caches": ["target"], "cache_key": ".."}), "bad cache key"),
            (json!({"caches": ["../../etc"], "cache_key": "k"}), "bad cache"),
            (json!({"also": ["inside"]}), "bad also"),
            (json!({"volumes": ["root"]}), "no volume root"),
            (json!({"gpu": true}), "no gpu"),
        ] {
            let r = ask(job(extra.clone()));
            assert!(r["error"].as_str().unwrap_or("").contains(why), "{extra}: {r}");
        }
        drop(stdin);
        let _ = c.wait();
    }

    let to_b = link_to(&a, &b, "to-b");
    let to_a = link_to(&a, &a, "to-a");
    // It leaves something that outlasts SIGTERM, so the first try's unit is
    // still there when the run starts again for the next place.
    let refused = a.root.join("no-grant");
    write_script(
        &refused,
        "#!/bin/sh\n(trap '' TERM; sleep 4) >/dev/null 2>&1 &\necho '{\"error\":\"no_grant\",\"names\":[\"YARD_SSH_KEY\"],\"ask_human\":\"broker grant YARD_SSH_KEY --for 1h\"}' >&2\nexit 77\n",
    );
    let peer = |name: &str, ssh: &Path, attended: &Path| {
        format!(
            "[[peer]]\nname = \"{name}\"\nssh = [\"{}\"]\nhost = \"{name}.example\"\nyard = \"{YARD}\"\nattended = [\"{}\"]\n\n",
            ssh.display(),
            attended.display()
        )
    };
    let config = a.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    // `bad` is B too, but its attended key needs a grant nobody gave;
    // `plain` is A itself, which takes no execs.
    text.push_str(&peer("bee", &to_b, &to_b));
    text.push_str(&peer("bad", &to_b, &refused));
    text.push_str(&peer("plain", &to_a, &to_a));
    text.push_str("[[place]]\nname = \"bad\"\n\n[[place]]\nname = \"frost\"\npeer = \"bee\"\n\n[[place]]\nname = \"plain\"\n");
    std::fs::write(&config, text).unwrap();
    a.stop_daemon();
    a.start();
    let places = |a: &Sandbox| -> Value {
        let o = a.cmd().args(["places", "--json"]).output().unwrap();
        serde_json::from_slice(&o.stdout).unwrap_or(Value::Null)
    };
    until("the places' peers linked", 30, || {
        let p = places(&a);
        p[1]["state"] == "up" && p[2]["reason"].as_str().is_some_and(|r| r.contains("takes no execs"))
    });

    // A repo that runs its execs on a place.
    let repo = a.root.join("work/game");
    std::fs::create_dir_all(repo.join("tools")).unwrap();
    std::fs::write(
        repo.join(".yard.toml"),
        "[remote]\nimage = \"Dockerfile\"\noutputs = [\"out\"]\nenv = [\"WANTED\"]\nvolumes = [\"roms\"]\nplaces = [\"bad\", \"frost\"]\n",
    )
    .unwrap();
    std::fs::write(repo.join("Dockerfile"), "FROM alpine\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "out/\n").unwrap();
    std::fs::write(
        repo.join("tools/job.sh"),
        "echo \"in $(basename \"$PWD\") on $YARD_PLACE\"\necho \"WANTED=$WANTED SECRET=${SECRET:-none} ROMS=$YARD_VOLUME_ROMS\"\n\
         cat ../note.txt\nmkdir -p out && echo result > out/r.txt\necho to-stderr >&2\nexit 3\n",
    )
    .unwrap();
    assert!(git(&repo, &["init"]) && git(&repo, &["add", "."]) && git(&repo, &["commit", "-m", "init"]));
    std::fs::write(repo.join("note.txt"), "first note\n").unwrap();
    let exec = |args: &[&str]| {
        a.cmd().current_dir(repo.join("tools")).env("WANTED", "yes").env("SECRET", "s").arg("exec").args(args).output().unwrap()
    };

    // It goes to the first place that can be reached, says so, and behaves
    // as if it ran here: its output on stdout, its exit code, and its
    // outputs back in the directory it ran from.
    let o = exec(&["--", "sh", "job.sh"]);
    let (out, err) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert_eq!(o.status.code(), Some(3), "{o:?}");
    assert!(err.contains("bad down (no_grant: YARD_SSH_KEY), running on frost"), "{err}");
    assert!(out.contains("in tools on frost"), "{out}");
    assert!(out.contains("WANTED=yes SECRET=none ROMS=/volumes/roms"), "{out}");
    assert!(out.contains("first note") && out.contains("to-stderr"), "{out}");
    assert!(!out.contains("=====") && err.contains("===== image =====") && err.contains("sent to frost"), "{out}\n{err}");
    assert_eq!(std::fs::read_to_string(repo.join("tools/out/r.txt")).unwrap(), "result\n");

    // B keeps it in its own History, from A.
    let h: Value = serde_json::from_slice(&b.cmd().args(["history", "--json"]).output().unwrap().stdout).unwrap();
    let theirs = &h["records"][0];
    assert_eq!((theirs["place"].as_str(), theirs["code"].as_i64()), (Some("served"), Some(3)), "{h}");
    assert!(theirs["label"].as_str().unwrap_or_default().contains("(from "), "{h}");

    // An exec inside a scheduled run never takes a place reached with a
    // person's key: none of these is marked `unattended`.
    let o = a.cmd().current_dir(repo.join("tools")).env("YARD_TRIGGER", "schedule").args(["exec", "--", "true"]).output().unwrap();
    assert_ne!(o.status.code(), Some(0), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("frost needs an attended key: scheduled work may not use it"), "{o:?}");

    // What was changed and not committed is what the next run sees, only
    // that goes over, and the image is built once.
    std::fs::write(repo.join("note.txt"), "second note\n").unwrap();
    let o = exec(&["--", "sh", "job.sh"]);
    assert!(String::from_utf8_lossy(&o.stdout).contains("second note"), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains(", 1 sent to frost"), "{o:?}");
    assert_eq!(std::fs::read_to_string(docker_state.join("builds")).unwrap().lines().count(), 1);

    // Killed for memory, and said so.
    let o = exec(&["--mem", "50M", "--", "sh", "-c", "echo filling; kill -9 $$"]);
    assert_eq!(o.status.code(), Some(137), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("yard: killed: hit the 50 MB memory cap on frost"), "{o:?}");
    // A helper killed for memory while the command went on to fail on its
    // own: its exit comes first, the cap after.
    let o = exec(&["--mem", "50M", "--", "sh", "-c", "echo child-oom; exit 3"]);
    assert_eq!(o.status.code(), Some(3), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("exit 3") && err.contains("after a process in it hit the 50 MB memory cap on frost"), "{o:?}");
    assert!(!err.contains("killed: hit"), "{o:?}");
    // --here runs it here; --on a place that is down, or takes no execs,
    // says why.
    let o = exec(&["--here", "--", "sh", "-c", "echo \"here:${YARD_PLACE:-none}\""]);
    assert!(String::from_utf8_lossy(&o.stdout).contains("here:none"), "{o:?}");
    let o = exec(&["--on", "bad", "--", "true"]);
    assert_eq!(o.status.code(), Some(125), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("bad down (no_grant: YARD_SSH_KEY)"), "{o:?}");
    let o = exec(&["--on", "plain", "--", "true"]);
    assert_eq!(o.status.code(), Some(125), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("plain down (takes no execs: no [serve] in its config)"), "{o:?}");

    // History knows where each ran; `yard places` what each place is.
    let h: Value = serde_json::from_slice(&a.cmd().args(["history", "--json"]).output().unwrap().stdout).unwrap();
    let recs = h["records"].as_array().unwrap();
    let oom = recs.iter().find(|r| r["code"] == 137).unwrap();
    assert_eq!(oom["message"], "killed: hit the 50 MB memory cap on frost", "{oom}");
    assert_eq!(recs.iter().filter(|r| r["place"] == "frost").count(), 4, "{h}");
    let steps: Vec<&str> = recs[0]["steps"].as_array().unwrap().iter().filter_map(|s| s["name"].as_str()).collect();
    assert_eq!(steps, ["sync", "image", "sh job.sh", "output"], "{h}");
    let p = places(&a);
    let states: Vec<&str> = p.as_array().unwrap().iter().filter_map(|p| p["state"].as_str()).collect();
    assert_eq!(states, ["down", "up", "down"], "{p}");
    assert_eq!(p[0]["reason"], "no_grant: YARD_SSH_KEY");
    assert_eq!(p[1]["volumes"][0], "roms", "{p}");
    // The boards' timelines learn when a place was down.
    assert_eq!(p[0]["downs"].as_array().map(|d| d.len()), Some(1), "{p}");
    assert!(p[1].get("downs").is_none(), "{p}");

    // A run goes on while the place's daemon restarts, and while this one
    // does, and is followed to its end.
    let child = a
        .cmd()
        .current_dir(&repo)
        .args(["exec", "--", "sh", "-c", "echo before; sleep 6; echo after"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    a.wait_for("exec.game.echo-before", &["building"], 30);
    std::thread::sleep(Duration::from_millis(1500));
    b.stop_daemon();
    b.start();
    a.stop_daemon();
    a.start();
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("before") && out.contains("after"), "{o:?}");
    assert_eq!(out.matches("before").count(), 1, "{o:?}");

    // Stopping one stops its container there, and what it left still comes
    // back.
    let child = a
        .cmd()
        .current_dir(&repo)
        .args(["exec", "--", "sh", "-c", "mkdir -p out; echo partial > out/p.txt; sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let t = a.wait_for("exec.game.mkdir-out", &["building"], 30);
    until("the container to start", 20, || std::fs::read_dir(docker_state.join("c")).is_ok_and(|d| d.count() > 0));
    // The snapshot has the cores it uses there, from B's `docker stats`.
    let id = t["id"].as_str().unwrap().to_string();
    until("its cores on frost", 30, || {
        let snap: Value = serde_json::from_str(&a.request(r#"{"cmd":"snapshot"}"#).unwrap()).unwrap_or(Value::Null);
        snap["snapshot"]["places"][1]["job_cores"][&id].as_f64() == Some(0.5)
    });
    std::thread::sleep(Duration::from_millis(500));
    let _ = a.cmd().args(["stop", &id]).output();
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(130), "{o:?}");
    assert_eq!(std::fs::read_to_string(repo.join("out/p.txt")).unwrap(), "partial\n");
    // Every container it started is gone, and what was collected is let go.
    until("the containers to go", 10, || std::fs::read_dir(docker_state.join("c")).is_ok_and(|d| d.count() == 0));
    let collected =
        std::fs::read_dir(b.root.join("served/runs")).unwrap().flatten().filter(|e| e.path().join("collected").exists()).count();
    assert!(collected >= 6, "{collected}");

    // Stopped on the place itself, by someone there: stopped here too, not a
    // pass.
    let child = a
        .cmd()
        .current_dir(&repo)
        .args(["exec", "--", "sh", "-c", "echo sleeper; sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until("the container to start", 20, || std::fs::read_dir(docker_state.join("c")).is_ok_and(|d| d.count() > 0));
    std::thread::sleep(Duration::from_millis(500));
    let theirs: Value = serde_json::from_slice(&b.cmd().args(["ls", "--json"]).output().unwrap().stdout).unwrap();
    let theirs = theirs.as_array().unwrap().iter().find(|t| t["phase"] == "building").unwrap()["id"].as_str().unwrap().to_string();
    let _ = b.cmd().args(["stop", &theirs]).output();
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(130), "{o:?}");
    let h: Value = serde_json::from_slice(&a.cmd().args(["history", "--json"]).output().unwrap().stdout).unwrap();
    let last = h["records"].as_array().unwrap().last().unwrap();
    assert_eq!(last["outcome"], "stopped", "{last}");

    // A stage is one run, however often it is handed over, and a sender whose
    // link went at that moment can ask for it.
    {
        use std::io::{BufRead, Write};
        let mut c = b.cmd().args(["link", "--attended"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut stdin = c.stdin.take().unwrap();
        let mut out = std::io::BufReader::new(c.stdout.take().unwrap()).lines();
        let mut ask = |line: String| -> Value {
            writeln!(stdin, "{line}").unwrap();
            serde_json::from_str(&out.next().unwrap().unwrap()).unwrap()
        };
        let stage = ask(r#"{"cmd":"serve_stage","key":"twice","files":[]}"#.into())["stage"].as_str().unwrap().to_string();
        assert_eq!(ask(format!(r#"{{"cmd":"serve_staged","stage":"{stage}"}}"#))["ok"], true);
        let find = format!(r#"{{"cmd":"serve_find","stage":"{stage}"}}"#);
        let r = ask(find.clone());
        assert!(r["ok"] == true && r.get("run").is_none(), "{r}");
        let tag = std::fs::read_to_string(docker_state.join("builds")).unwrap().lines().last().unwrap().to_string();
        let job = serde_json::json!({"cmd": "serve_exec", "job": {"stage": stage, "argv": ["true"], "image": "Dockerfile", "tag": tag, "mem": 1000000}});
        let first = ask(job.to_string());
        assert!(first["run"].is_number(), "{first}");
        assert_eq!(ask(job.to_string())["run"], first["run"]);
        assert_eq!(ask(find)["run"], first["run"]);
        drop(stdin);
        let _ = c.wait();
    }

    // Docker there died since it was last asked: the job goes to the next
    // lane, and nothing is said to have failed.
    std::fs::write(repo.join("Dockerfile"), "FROM alpine\n# another image\n").unwrap();
    let manifest = std::fs::read_to_string(repo.join(".yard.toml")).unwrap();
    std::fs::write(
        repo.join(".yard.toml"),
        manifest.replace("volumes = [\"roms\"]\n", "").replace("[\"bad\", \"frost\"]", "[\"frost\", \"here\"]"),
    )
    .unwrap();
    std::fs::write(docker_state.join("dead"), "").unwrap();
    let o = a.cmd().current_dir(&repo).args(["exec", "--", "sh", "-c", "echo \"on ${YARD_PLACE:-here}\""]).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("on here"), "{o:?}");
    std::fs::remove_file(docker_state.join("dead")).unwrap();
    std::fs::write(repo.join(".yard.toml"), manifest).unwrap();
    until("frost back up", 90, || places(&a)[1]["state"] == "up");

    // Stopping a run while the place is still building its image cancels the build.
    let builds_before = std::fs::read_to_string(docker_state.join("builds")).unwrap_or_default().lines().count();
    std::fs::write(repo.join("Dockerfile"), "FROM alpine\n# SLOW_BUILD\n").unwrap();
    let child = a.cmd().current_dir(&repo).args(["exec", "--", "true"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let t = a.wait_for("exec.game.true", &["building"], 30);
    let build_id = t["id"].as_str().unwrap().to_string();
    let build_pid_file = docker_state.join("build.pid");
    until("the image build to start", 20, || std::fs::read_to_string(&build_pid_file).is_ok_and(|s| s.trim().parse::<i32>().is_ok()));
    let build_pid: i32 = std::fs::read_to_string(&build_pid_file).unwrap().trim().parse().unwrap();
    let stop_started = Instant::now();
    let _ = a.cmd().args(["stop", &build_id]).output();
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(130), "{o:?}");
    assert!(stop_started.elapsed() < Duration::from_secs(15), "stop took {:?}", stop_started.elapsed());
    let builds_after = std::fs::read_to_string(docker_state.join("builds")).unwrap_or_default().lines().count();
    assert_eq!(builds_after, builds_before, "cancelled build finished");
    unsafe {
        assert_ne!(libc::kill(build_pid, 0), 0, "image build process {build_pid} survived stop");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn peer_exposes_host_battery_in_peers_json() {
    use std::os::unix::fs::PermissionsExt;

    let mut deck = Sandbox::new("bat-deck");
    let mut nobat = Sandbox::new("bat-none");
    let mut a = Sandbox::new("bat-host");
    deck.stop_daemon();
    nobat.stop_daemon();
    a.stop_daemon();

    let deck_ps = deck.root.join("power_supply");
    let nobat_ps = nobat.root.join("power_supply");
    std::fs::create_dir_all(deck_ps.join("AC")).unwrap();
    std::fs::write(deck_ps.join("AC/type"), "Mains\n").unwrap();
    std::fs::create_dir_all(deck_ps.join("hidpp_battery_0")).unwrap();
    std::fs::write(deck_ps.join("hidpp_battery_0/type"), "Battery\n").unwrap();
    std::fs::write(deck_ps.join("hidpp_battery_0/scope"), "Device\n").unwrap();
    std::fs::write(deck_ps.join("hidpp_battery_0/capacity"), "15\n").unwrap();
    std::fs::write(deck_ps.join("hidpp_battery_0/status"), "Discharging\n").unwrap();
    std::fs::create_dir_all(deck_ps.join("BAT0")).unwrap();
    std::fs::write(deck_ps.join("BAT0/type"), "Battery\n").unwrap();
    std::fs::write(deck_ps.join("BAT0/scope"), "System\n").unwrap();
    std::fs::write(deck_ps.join("BAT0/capacity"), "82\n").unwrap();
    std::fs::write(deck_ps.join("BAT0/status"), "Charging\n").unwrap();
    std::fs::create_dir_all(&nobat_ps).unwrap();

    deck.env.push(("SWITCHYARD_POWER_SUPPLY_DIR".into(), deck_ps.to_string_lossy().into()));
    nobat.env.push(("SWITCHYARD_POWER_SUPPLY_DIR".into(), nobat_ps.to_string_lossy().into()));
    deck.start();
    nobat.start();

    let write_fake_ssh = |name: &str, peer: &Sandbox| -> PathBuf {
        let p = a.root.join(format!("fake-ssh-{name}"));
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nshift\nexport SWITCHYARD_CONFIG_DIR='{}' SWITCHYARD_STATE_DIR='{}' SWITCHYARD_RUNTIME_DIR='{}'\nexec sh -c \"$1\"\n",
                peer.root.join("config").display(),
                peer.root.join("state").display(),
                peer.root.join("run").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    let ssh_deck = write_fake_ssh("deck", &deck);
    let ssh_nobat = write_fake_ssh("nobat", &nobat);

    let cfg = a.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!(
        "\n[[peer]]\nname = \"deck\"\nssh = [{}]\nhost = \"deck.example\"\nyard = {}\n\n[[peer]]\nname = \"nobat\"\nssh = [{}]\nhost = \"nobat.example\"\nyard = {}\n",
        toml_str(&ssh_deck.to_string_lossy()),
        toml_str(YARD),
        toml_str(&ssh_nobat.to_string_lossy()),
        toml_str(YARD),
    ));
    std::fs::write(&cfg, text).unwrap();
    a.start();

    let peers = |a: &Sandbox| -> Vec<Value> {
        let o = a.cmd().args(["peers", "--json"]).output().unwrap();
        serde_json::from_slice::<Value>(&o.stdout).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
    };
    until("both peers linked", 20, || {
        let ps = peers(&a);
        ps.len() == 2 && ps.iter().all(|p| p["state"] == "up" && p.get("summary").is_some_and(|s| !s.is_null()))
    });

    let ps = peers(&a);
    let d = ps.iter().find(|p| p["name"] == "deck").unwrap();
    assert_eq!(d["summary"]["health"]["battery"], serde_json::json!({ "percent": 82, "charging": true }), "{d}");
    assert!(d.get("health").is_none_or(Value::is_null), "PeerView.health must stay absent without Roundhouse: {d}");

    let n = ps.iter().find(|p| p["name"] == "nobat").unwrap();
    assert!(n["summary"].get("health").is_none_or(Value::is_null), "{n}");
    assert!(n.get("health").is_none_or(Value::is_null), "{n}");
}

#[test]
#[cfg(unix)]
fn shot_sends_run_picture_to_lineside() {
    use std::os::unix::fs::PermissionsExt;
    let mut sb = Sandbox::new("shot");
    sb.stop_daemon();

    let bin = sb.root.join("bin");
    let shelf = sb.root.join("shelf");
    let calls_log = sb.root.join("lineside-calls.log");
    let work = sb.root.join("work");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&shelf).unwrap();

    let fake_lineside = bin.join("lineside");
    let script = format!(
        r#"#!/bin/sh
set -eu
[ "$1" = "add" ]
file="$2"
[ -f "$file" ]
shift 2
app=""
what=""
from=""
json=0
while [ $# -gt 0 ]; do
  case "$1" in
    --app) app="$2"; shift 2 ;;
    --what) what="$2"; shift 2 ;;
    --from) from="$2"; shift 2 ;;
    --json) json=1; shift ;;
    *) echo "unexpected arg: $1" >&2; exit 2 ;;
  esac
done
[ -n "$app" ] && [ -n "$what" ] && [ -n "$from" ] && [ "$json" = "1" ]
count_file='{shelf}/count'
n=$(cat "$count_file" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$count_file"
dest="{shelf}/$n.png"
cp "$file" "$dest"
printf '%s|%s|%s|%s|%s\n' "$file" "$app" "$what" "$from" "$dest" >> '{calls}'
printf '{{"id":%d,"path":"%s","from":"%s"}}\n' "$n" "$dest" "$from"
"#,
        shelf = shelf.display(),
        calls = calls_log.display(),
    );
    std::fs::write(&fake_lineside, script).unwrap();
    std::fs::set_permissions(&fake_lineside, std::fs::Permissions::from_mode(0o755)).unwrap();

    let work_toml = work.to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/shot.toml"),
        format!(
            r#"
[defaults]
dir = "{work_toml}"
notify = "never"

[task.cap-ok]
label = "Boss Frame"
shot = "out/frame.png"
steps = ["mkdir -p out && printf png > out/frame.png"]

[task.cap-fail]
label = "Fail Frame"
shot = "out/fail.png"
steps = ["mkdir -p out && printf png > out/fail.png && exit 3"]

[task.cap-missing]
shot = "out/missing.png"
steps = ["echo no-file"]

[task.cap-param]
label = "Scene Frame"
shot = "out/{{scene}}.png"
steps = ["mkdir -p out && printf png > out/{{scene}}.png"]
[task.cap-param.params.scene]
default = "intro"

[task.cap-stop]
shot = "out/stop.png"
run = "mkdir -p out && printf png > out/stop.png && sleep 60"
"#
        ),
    )
    .unwrap();

    sb.path = Some(format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
    sb.start();

    let latest_rec = |task: &str| -> Option<Value> {
        let o = sb.cmd().args(["history", task, "--json"]).output().unwrap();
        let v: Value = serde_json::from_slice(&o.stdout).ok()?;
        v["records"].as_array()?.last().cloned()
    };
    let wait_rec = |task: &str, need_shot: bool| -> Value {
        let start = Instant::now();
        loop {
            if let Some(r) = latest_rec(task) {
                if !need_shot || r.get("shot").is_some_and(|s| !s.is_null()) {
                    return r;
                }
            }
            if start.elapsed() > limit(20) {
                panic!("timed out waiting for {task} record (need_shot={need_shot}): {:?}", latest_rec(task));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    sb.run("cap-ok");
    let r_ok = wait_rec("cap-ok", true);
    let ok_run = r_ok["run"].as_u64().unwrap();
    assert_eq!(r_ok["outcome"], "ok");
    assert_eq!(r_ok["shot"], serde_json::json!({ "id": 1, "path": format!("{}/1.png", shelf.display()) }));

    sb.run("cap-fail");
    let r_fail = wait_rec("cap-fail", true);
    let fail_run = r_fail["run"].as_u64().unwrap();
    assert_eq!(r_fail["outcome"], "failed");
    assert_eq!(r_fail["shot"], serde_json::json!({ "id": 2, "path": format!("{}/2.png", shelf.display()) }));

    sb.run("cap-missing");
    let r_miss = wait_rec("cap-missing", false);
    assert_eq!(r_miss["outcome"], "ok");
    assert!(r_miss.get("shot").is_none_or(Value::is_null), "{r_miss}");

    let out = sb.cmd().args(["run", "cap-param", "-p", "scene=boss"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let r_param = wait_rec("cap-param", true);
    let param_run = r_param["run"].as_u64().unwrap();
    assert_eq!(r_param["outcome"], "ok");
    assert_eq!(r_param["shot"], serde_json::json!({ "id": 3, "path": format!("{}/3.png", shelf.display()) }));

    sb.run("cap-stop");
    sb.wait_for("cap-stop", &["running"], 20);
    let stop_file = work.join("out/stop.png");
    let start = Instant::now();
    while !stop_file.is_file() && start.elapsed() < limit(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(stop_file.is_file(), "cap-stop did not create out/stop.png");
    let _ = sb.cmd().args(["stop", "cap-stop"]).output().unwrap();
    let r_stop = wait_rec("cap-stop", false);
    assert_eq!(r_stop["outcome"], "stopped");
    std::thread::sleep(Duration::from_millis(500));
    let r_stop_after = latest_rec("cap-stop").unwrap();
    assert!(r_stop_after.get("shot").is_none_or(Value::is_null), "{r_stop_after}");

    let lines: Vec<String> = std::fs::read_to_string(&calls_log).unwrap().lines().map(String::from).collect();
    assert_eq!(
        lines,
        vec![
            format!("{}/out/frame.png|cap-ok|Boss Frame|yard:cap-ok/{ok_run}|{}/1.png", work.display(), shelf.display()),
            format!("{}/out/fail.png|cap-fail|Fail Frame|yard:cap-fail/{fail_run}|{}/2.png", work.display(), shelf.display()),
            format!("{}/out/boss.png|cap-param|Scene Frame|yard:cap-param/{param_run}|{}/3.png", work.display(), shelf.display()),
        ]
    );
}

/// A heavy build that burns CPU with zero log output is still flagged stalled
/// by `mainline.stall_silent` and stopped after `mainline.stall_stop`.
#[test]
#[cfg(not(windows))]
fn a_spinning_silent_build_is_flagged_then_stopped() {
    let mut sb = Sandbox::new("stall-spin");
    sb.stop_daemon();
    let cfg = sb.root.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("[mainline]\n", "[mainline]\nstall = \"2s\"\nstall_silent = \"2s\"\nstall_stop = \"5s\"\n");
    std::fs::write(&cfg, text).unwrap();
    let work = sb.root.join("work").to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/spin.toml"),
        format!("[task.spin]\ndir = \"{work}\"\nheavy = true\nnotify = \"never\"\nsteps = [\"while :; do :; done\"]\n"),
    )
    .unwrap();
    sb.start();
    let start = Instant::now();
    sb.run("spin");
    until("the silent stall", 30, || sb.task("spin")["stalled"].is_number());
    assert!(sb.task("spin")["message"].as_str().unwrap_or("").starts_with("stalled: no output for"), "{}", sb.task("spin"));
    until("the silent stop", 30, || outcomes(&sb, "spin") == ["failed"]);
    assert!(start.elapsed() < limit(30), "{:?}", start.elapsed());
    let o = sb.cmd().args(["history", "spin", "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&o.stdout).unwrap();
    let message = h["records"][0]["message"].as_str().unwrap_or("").to_string();
    assert!(message.starts_with("stalled: no output for") && message.ends_with("; stopped"), "{h}");
}

/// A running `yard exec` whose caller dies outright (SIGKILL) is stopped after
/// the reconnect grace period instead of wedging the main line indefinitely.
#[test]
fn a_killed_running_exec_stops_its_run() {
    let sb = Sandbox::new("exec-killed-running");
    let mut child = sb.spawn_exec(&cmds::sleep(120), &[]);
    let id = cmds::pick("exec.work.sleep-120", "exec.work.ping-121");
    sb.wait_for(&id, &["building"], 30);
    let start = Instant::now();
    child.kill().unwrap();
    child.wait().unwrap();
    until("killed running exec stopped", 30, || sb.task(&id) == Value::Null);
    assert!(start.elapsed() < limit(30), "{:?}", start.elapsed());
    let o = sb.cmd().args(["history", &id, "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&o.stdout).unwrap();
    let rec = &h["records"][0];
    assert_eq!(rec["outcome"], "stopped", "{h}");
    assert!(rec["message"].as_str().unwrap_or("").contains("its caller is gone"), "{h}");
}

/// `yard exec` honors `--timeout` (including `never` opt-out) and falls back
/// to `[mainline].exec_timeout` when omitted.
#[test]
fn exec_respects_timeout_flag_and_mainline_default() {
    let mut sb = Sandbox::new("exec-timeout");
    sb.stop_daemon();
    let cfg = sb.root.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap().replace("[mainline]\n", "[mainline]\nexec_timeout = \"3s\"\n");
    std::fs::write(&cfg, text).unwrap();
    sb.start();
    let work = sb.root.join("work");

    // Bad --timeout is rejected cleanly.
    let bad = sb
        .cmd()
        .current_dir(&work)
        .args(["exec", "--timeout", "soon", "--"])
        .arg(cmds::SH[0])
        .arg(cmds::SH[1])
        .arg(cmds::OK)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(125), "{bad:?}");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("--timeout soon"), "{bad:?}");

    // Explicit --timeout 2s overrides exec_timeout.
    let start = Instant::now();
    let o = sb.cmd().current_dir(&work).args(["exec", "--timeout", "2s", "--"]).args(cmds::sleep_argv(60)).output().unwrap();
    assert_ne!(o.status.code(), Some(0), "{o:?}");
    assert!(start.elapsed() < limit(20), "{:?}", start.elapsed());
    assert!(String::from_utf8_lossy(&o.stderr).contains("ran past its 2s timeout"), "{o:?}");

    // Default exec_timeout = 3s fires when --timeout is omitted.
    let start = Instant::now();
    let o = sb.cmd().current_dir(&work).args(["exec", "--"]).args(cmds::sleep_argv(60)).output().unwrap();
    assert_ne!(o.status.code(), Some(0), "{o:?}");
    assert!(start.elapsed() < limit(20), "{:?}", start.elapsed());
    assert!(String::from_utf8_lossy(&o.stderr).contains("ran past its 3s timeout"), "{o:?}");

    // --timeout never opts out of mainline.exec_timeout.
    let o = sb.cmd().current_dir(&work).args(["exec", "--timeout", "never", "--"]).args(cmds::sleep_argv(5)).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
}

/// A remote `sync` stuck talking to a wedged peer (ignoring stdin with >64 KB
/// of staged file metadata) aborts promptly when `yard stop` is called.
#[test]
#[cfg(target_os = "linux")]
fn a_remote_sync_stuck_on_a_wedged_place_stops_promptly() {
    let mut b = Sandbox::new("wedged-b");
    let mut a = Sandbox::new("wedged-a");
    let bin = b.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let docker_state = b.root.join("docker");
    write_script(&bin.join("fake-docker"), &FAKE_DOCKER.replace("@STATE@", &docker_state.to_string_lossy()));
    let config = b.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "[serve]\nwork = \"{}\"\ndocker = [\"{}\"]\ncores = 4\nmem = \"1G\"\n",
        b.root.join("served").display(),
        bin.join("fake-docker").display()
    ));
    std::fs::write(&config, text).unwrap();
    b.stop_daemon();
    b.start();

    let to_b = link_to(&a, &b, "to-b");
    let wedged = a.root.join("wedged-link");
    write_script(&wedged, "#!/bin/sh\nexec sleep 300\n");
    let config = a.root.join("config/config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "[[peer]]\nname = \"wedged\"\nssh = [\"{}\"]\nhost = \"wedged.example\"\nyard = \"{YARD}\"\nattended = [\"{}\"]\n\n\
         [[place]]\nname = \"wedged\"\n",
        to_b.display(),
        wedged.display()
    ));
    std::fs::write(&config, text).unwrap();
    a.stop_daemon();
    a.start();
    until("wedged peer linked", 30, || {
        let o = a.cmd().args(["places", "--json"]).output().unwrap();
        let p: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        p[0]["state"] == "up"
    });

    // Enough files that ServeStage exceeds the 64 KB pipe buffer.
    let repo = a.root.join("work/bigrepo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".yard.toml"), "[remote]\nimage = \"Dockerfile\"\nplaces = [\"wedged\"]\n").unwrap();
    std::fs::write(repo.join("Dockerfile"), "FROM alpine\n").unwrap();
    for i in 0..800 {
        std::fs::write(repo.join(format!("file_{i:04}_padding_name.txt")), "x").unwrap();
    }
    assert!(git(&repo, &["init"]) && git(&repo, &["add", "."]) && git(&repo, &["commit", "-m", "init"]));

    let child = a
        .cmd()
        .current_dir(&repo)
        .args(["exec", "--on", "wedged", "--", "true"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let id = "exec.bigrepo.true";
    until("sync started", 30, || {
        let t = a.task(id);
        t["phase"] == "building" && t["step"]["name"] == "sync"
    });
    let start = Instant::now();
    a.cmd().args(["stop", id]).output().unwrap();
    until("sync stopped promptly", 15, || a.task(id) == Value::Null);
    assert!(start.elapsed() < Duration::from_secs(10), "yard stop took {:?}", start.elapsed());
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(130), "{o:?}");
    let h = a.cmd().args(["history", id, "--json"]).output().unwrap();
    let h: Value = serde_json::from_slice(&h.stdout).unwrap();
    assert_eq!(h["records"][0]["outcome"], "stopped", "{h}");
}

/// On Linux, failure notifications track their desktop ID in `state.json`,
/// replace it in place across repeat failures and restarts, and close it via
/// `CloseNotification` when the task passes green or is acknowledged.
#[test]
#[cfg(target_os = "linux")]
fn failure_notification_replaces_on_repeat_and_closes_on_pass_or_ack() {
    let mut sb = Sandbox::new("notify-clear");
    let bin = sb.quiet_bin();
    let events = sb.root.join("notify-events.log");
    let counter = sb.root.join("notify-counter");
    let open = sb.root.join("notify-open");
    let ev_str = events.to_string_lossy();
    let ctr_str = counter.to_string_lossy();
    let open_str = open.to_string_lossy();

    write_script(
        &bin.join("notify-send"),
        &format!(
            r#"#!/usr/bin/env python3
import os, sys
events, counter, open_file = {ev_str:?}, {ctr_str:?}, {open_str:?}
print_id = False
replace = None
i = 1
while i < len(sys.argv):
    a = sys.argv[i]
    if a == "--":
        break
    if a in ("-p", "--print-id"):
        print_id = True
        i += 1
    elif a in ("-r", "--replace-id"):
        replace = int(sys.argv[i + 1])
        i += 2
    elif a.startswith("--replace-id="):
        replace = int(a.split("=", 1)[1])
        i += 1
    elif a in ("-a", "-u", "-i"):
        i += 2
    else:
        i += 1
open_ids = set()
if os.path.exists(open_file):
    open_ids = {{int(x) for x in open(open_file).read().split() if x.strip()}}
if replace is not None and replace in open_ids:
    nid = replace
else:
    n = int(open(counter).read().strip()) if os.path.exists(counter) else 0
    nid = n + 1
    open(counter, "w").write(str(nid))
open_ids.add(nid)
open(open_file, "w").write("\n".join(str(x) for x in sorted(open_ids)) + "\n")
rep_str = str(replace) if replace is not None else "none"
with open(events, "a") as f:
    f.write(f"send id={{nid}} replace={{rep_str}}\n")
if print_id:
    print(nid)
"#
        ),
    );
    write_script(
        &bin.join("gdbus"),
        &format!(
            r#"#!/usr/bin/env python3
import os, sys
events, open_file = {ev_str:?}, {open_str:?}
if any("CloseNotification" in a for a in sys.argv[1:]):
    nid = int(sys.argv[-1])
    if os.path.exists(open_file):
        open_ids = {{int(x) for x in open(open_file).read().split() if x.strip()}}
        open_ids.discard(nid)
        open(open_file, "w").write("\n".join(str(x) for x in sorted(open_ids)) + "\n")
    with open(events, "a") as f:
        f.write(f"close id={{nid}}\n")
"#
        ),
    );

    let work = sb.root.join("work");
    let work_str = work.to_string_lossy().replace('\\', "/");
    let missing_str = sb.root.join("missing-dir").to_string_lossy().replace('\\', "/");
    std::fs::write(
        sb.root.join("config/tasks.d/notify.toml"),
        format!(
            "[task.flaky]\ndir = \"{work_str}\"\nnotify = \"failure\"\nsteps = [\"test ! -f fail\"]\n\n\
             [task.broken]\ndir = \"{missing_str}\"\nnotify = \"failure\"\nsteps = [\"true\"]\n"
        ),
    )
    .unwrap();
    sb.stop_daemon();
    sb.start();

    let state_path = sb.root.join("state/state.json");
    let state_nid = |task: &str| -> Option<u64> {
        let text = std::fs::read_to_string(&state_path).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        v["tasks"][task]["notify_id"].as_u64()
    };
    let ev_lines = || -> Vec<String> { std::fs::read_to_string(&events).unwrap_or_default().lines().map(|s| s.to_string()).collect() };

    // 1. Initial failure allocates ID 1 and persists notify_id.
    std::fs::write(work.join("fail"), "").unwrap();
    sb.run("flaky");
    until("first failure notification", 15, || ev_lines().iter().any(|l| l == "send id=1 replace=none") && state_nid("flaky") == Some(1));

    // 2. Repeated failure replaces ID 1 in place.
    sb.run("flaky");
    until("replaced failure notification", 15, || ev_lines().iter().any(|l| l == "send id=1 replace=1"));
    assert_eq!(state_nid("flaky"), Some(1));

    // 3. Persisted notify_id survives daemon restart.
    sb.stop_daemon();
    sb.start();
    assert_eq!(state_nid("flaky"), Some(1));

    // 4. Passing green closes ID 1 and clears notify_id.
    std::fs::remove_file(work.join("fail")).unwrap();
    sb.run("flaky");
    until("notification closed on pass", 15, || ev_lines().iter().any(|l| l == "close id=1") && state_nid("flaky").is_none());

    // 5. Failing again allocates ID 2.
    std::fs::write(work.join("fail"), "").unwrap();
    sb.run("flaky");
    until("second failure notification", 15, || ev_lines().iter().any(|l| l == "send id=2 replace=none") && state_nid("flaky") == Some(2));

    // 6. Acknowledging the task closes ID 2 and clears notify_id.
    sb.cmd().args(["ack", "flaky"]).output().unwrap();
    until("notification closed on ack task", 15, || ev_lines().iter().any(|l| l == "close id=2") && state_nid("flaky").is_none());

    // 7. fail_now path allocates ID 3.
    sb.run("broken");
    until("fail_now notification", 15, || ev_lines().iter().any(|l| l == "send id=3 replace=none") && state_nid("broken") == Some(3));

    // 8. Acknowledging all tasks closes ID 3 and clears notify_id.
    sb.cmd().args(["ack"]).output().unwrap();
    until("notification closed on ack all", 15, || ev_lines().iter().any(|l| l == "close id=3") && state_nid("broken").is_none());
}
