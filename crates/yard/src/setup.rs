//! `yard setup`: starts Switchyard at login and writes a starter config.
//!
//! - Linux: systemd user units for the daemon and the board.
//! - macOS: LaunchAgents for the daemon and the menu bar app.
//! - Windows: a Run key that starts the tray app, which starts the daemon.

use anyhow::Result;
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::process::Command;
use yard_core::paths;

const STARTER: &str = r#"# Switchyard config. Reference:
# https://github.com/Lamproom/switchyard/blob/main/docs/design.md#config-reference

# Folders whose children may hold a .yard.toml. A trailing /* means each child.
scan = ["~/code/*"]

# Run `yard add` inside a repo to scaffold its tasks, or put task files for
# repos you do not own in tasks.d/ next to this file.

[mainline]
min_free = "8G"   # free memory needed before a heavy build starts
mem = "12G"       # memory cap for each heavy build
"#;

fn bin_dir() -> PathBuf {
    let dir =
        std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| paths::home().join(".local/bin"));
    stable_dir(&dir)
}

/// Package managers install into versioned directories that the next upgrade
/// deletes. Login items must point at the stable link instead:
/// Homebrew's `<prefix>/bin`, Scoop's `apps/switchyard/current`.
fn stable_dir(dir: &Path) -> PathBuf {
    let s = dir.to_string_lossy().to_string();
    if let Some(i) = s.find("/Cellar/") {
        return PathBuf::from(format!("{}/bin", &s[..i]));
    }
    let lower = s.to_lowercase().replace('/', "\\");
    if let Some(i) = lower.find("\\apps\\switchyard\\") {
        let base = &s[..i + "\\apps\\switchyard\\".len()];
        return PathBuf::from(format!("{base}current"));
    }
    dir.to_path_buf()
}

fn bin(name: &str) -> PathBuf {
    bin_dir().join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

pub fn run(args: &[String]) -> Result<i32> {
    if paths::isolated() {
        anyhow::bail!(
            "SWITCHYARD_RUNTIME_DIR is set, so this is an isolated Switchyard: setup would change the installed one. Unset it first"
        );
    }
    let uninstall = args.iter().any(|a| a == "--uninstall");
    let no_start = args.iter().any(|a| a == "--no-start");
    if uninstall {
        remove()?;
        println!("removed the login items; your config and history are untouched");
        return Ok(0);
    }
    let cfg = paths::config_file();
    if !cfg.exists() {
        std::fs::create_dir_all(paths::config_dir())?;
        std::fs::create_dir_all(paths::overlay_dir())?;
        std::fs::write(&cfg, STARTER)?;
        println!("wrote a starter config: {}", paths::tilde(&cfg));
    } else {
        println!("config: {}", paths::tilde(&cfg));
    }
    install(no_start)?;
    hints();
    Ok(0)
}

// ------------------------------------------------------------------ Linux

#[cfg(target_os = "linux")]
use bar_anchor::setup::{self as units, KillMode, Start, Unit, SESSION};

#[cfg(target_os = "linux")]
const DOCS: &str = "https://github.com/Lamproom/switchyard";
#[cfg(target_os = "linux")]
const DAEMON_UNIT: &str = "switchyard.service";
#[cfg(target_os = "linux")]
const BOARD_UNIT: &str = "switchyard-board.service";

/// The daemon's unit. Tasks run in units of their own, so stopping the
/// daemon stops only the daemon.
#[cfg(target_os = "linux")]
fn daemon_unit(yard: &Path) -> Unit {
    Unit {
        documentation: Some(DOCS.into()),
        kill_note: Some("Tasks run in their own units; only the daemon stops here.".into()),
        kill_mode: Some(KillMode::Process),
        ..Unit::new(DAEMON_UNIT, "Switchyard daemon: runs and watches your tasks", units::command(yard, &["daemon"]))
    }
}

/// The board's unit: after the daemon, and only inside a graphical session.
#[cfg(target_os = "linux")]
fn board_unit(board: &Path) -> Unit {
    Unit {
        documentation: Some(DOCS.into()),
        after: vec![SESSION.into(), DAEMON_UNIT.into()],
        wants: vec![DAEMON_UNIT.into()],
        requisite_session: true,
        ..Unit::new(BOARD_UNIT, "Switchyard board: the panel your bar opens", units::command(board, &[]))
    }
}

#[cfg(target_os = "linux")]
fn install(no_start: bool) -> Result<()> {
    if !units::user_manager() {
        println!("no systemd user manager: start `{} daemon` from your session's autostart", bin("yard").display());
        return Ok(());
    }
    let mut list = vec![daemon_unit(&bin("yard"))];
    if bin("yard-board").exists() {
        list.push(board_unit(&bin("yard-board")));
    }
    units::install(&list, if no_start { Start::Enable } else { Start::Restart })?;
    let names: Vec<&str> = list.iter().map(|u| u.name.as_str()).collect();
    println!("enabled {} (systemd user units in {})", names.join(" and "), paths::tilde(&units::unit_dir()));
    Ok(())
}

#[cfg(target_os = "linux")]
fn remove() -> Result<()> {
    units::remove(&[DAEMON_UNIT, BOARD_UNIT])?;
    Ok(())
}

/// Starts the installed service, if there is one. False when the caller
/// should start the daemon itself.
#[cfg(target_os = "linux")]
pub fn start_service() -> bool {
    has_service() && units::systemctl(&["start", DAEMON_UNIT]).unwrap_or(false)
}

/// Restarts the installed service. False when there is none to restart.
#[cfg(target_os = "linux")]
pub fn restart_service() -> bool {
    !paths::isolated() && has_service() && units::systemctl(&["restart", DAEMON_UNIT]).unwrap_or(false)
}

/// Whether systemd runs the daemon: a unit `yard setup` wrote, or the
/// package's own, enabled.
#[cfg(target_os = "linux")]
fn has_service() -> bool {
    units::installed(DAEMON_UNIT).is_some() || bar_anchor::systemd::owns(DAEMON_UNIT)
}

/// Elsewhere the caller stops the daemon and starts it again.
#[cfg(not(target_os = "linux"))]
pub fn restart_service() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn hints() {
    println!(
        "\nnext:\n  1. Gantry shows the lamp by itself. waybar: add \"custom/switchyard\" to a modules list and define it as\n       \"custom/switchyard\": {{ \"exec\": \"{0} bar\", \"return-type\": \"json\", \"on-click\": \"{0} toggle\", \"on-click-right\": \"{0} ack\" }}\n  2. a key: niri: Mod+Y {{ spawn \"{0}\" \"toggle\" \"--center\"; }}\n            Hyprland: hl.bind(\"SUPER + Y\", hl.dsp.exec_cmd(\"{0} toggle --center\"))\n  3. in a repo: yard add",
        bin("yard").display()
    );
}

// ------------------------------------------------------------------ macOS

#[cfg(target_os = "macos")]
const LABEL: &str = "io.github.nathanielinman.switchyard";

#[cfg(target_os = "macos")]
fn agent(name: &str) -> PathBuf {
    paths::home().join("Library/LaunchAgents").join(format!("{name}.plist"))
}

#[cfg(target_os = "macos")]
fn uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(target_os = "macos")]
fn plist(label: &str, args: &[String], keep_alive: bool) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let args: String = args.iter().map(|a| format!("    <string>{}</string>\n", esc(a))).collect();
    let log = paths::state_dir().join(format!("{label}.log"));
    // launchd starts agents with a bare PATH; keep the one setup ran with.
    let path = std::env::var("PATH").unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{args}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <{keep}/>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path}</string>
  </dict>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
        keep = if keep_alive { "true" } else { "false" },
        path = esc(&path),
        log = esc(&log.to_string_lossy()),
    )
}

#[cfg(target_os = "macos")]
fn install(no_start: bool) -> Result<()> {
    std::fs::create_dir_all(paths::home().join("Library/LaunchAgents"))?;
    std::fs::create_dir_all(paths::state_dir())?;
    let daemon = LABEL.to_string();
    let tray = format!("{LABEL}.tray");
    std::fs::write(agent(&daemon), plist(&daemon, &[bin("yard").to_string_lossy().into(), "daemon".into()], true))?;
    let mut labels = vec![daemon];
    if bin("yard-tray").exists() {
        std::fs::write(agent(&tray), plist(&tray, &[bin("yard-tray").to_string_lossy().into()], true))?;
        labels.push(tray);
    }
    if !no_start {
        for l in &labels {
            let domain = format!("gui/{}", uid());
            let _ = Command::new("launchctl").args(["bootout", &domain, &agent(l).to_string_lossy()]).status();
            let _ = Command::new("launchctl").args(["bootstrap", &domain, &agent(l).to_string_lossy()]).status();
        }
    }
    println!("installed LaunchAgents: {}", labels.join(", "));
    Ok(())
}

#[cfg(target_os = "macos")]
fn remove() -> Result<()> {
    for l in [LABEL.to_string(), format!("{LABEL}.tray")] {
        let _ = Command::new("launchctl").args(["bootout", &format!("gui/{}", uid()), &agent(&l).to_string_lossy()]).status();
        let _ = std::fs::remove_file(agent(&l));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn start_service() -> bool {
    if !agent(LABEL).exists() {
        return false;
    }
    Command::new("launchctl").args(["kickstart", &format!("gui/{}/{LABEL}", uid())]).status().is_ok_and(|s| s.success())
}

#[cfg(target_os = "macos")]
fn hints() {
    println!("\nnext:\n  1. the signal is in your menu bar; click it to open the board\n  2. in a repo: yard add");
}

// ------------------------------------------------------------------ Windows

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn install(no_start: bool) -> Result<()> {
    let tray = bin("yard-tray");
    let target = if tray.exists() { format!("\"{}\"", tray.display()) } else { format!("\"{}\" daemon", bin("yard").display()) };
    let status = Command::new("reg").args(["add", RUN_KEY, "/v", "Switchyard", "/t", "REG_SZ", "/d", &target, "/f"]).status();
    match status {
        Ok(s) if s.success() => println!("Switchyard will start at login ({RUN_KEY}\\Switchyard)"),
        _ => println!("could not write the Run key; start {target} yourself at login"),
    }
    if tray.exists() {
        match shortcut(&tray) {
            Ok(()) => println!("added Switchyard to the Start menu (pin it from there)"),
            Err(e) => println!("could not add the Start menu shortcut: {e:#}"),
        }
    }
    if !no_start {
        let mut c = if tray.exists() {
            Command::new(&tray)
        } else {
            let mut c = Command::new(bin("yard"));
            c.arg("daemon");
            c
        };
        crate::sys::detach(&mut c);
        let _ = crate::sys::spawn_detached(c);
    }
    Ok(())
}

#[cfg(windows)]
fn remove() -> Result<()> {
    let _ = Command::new("reg").args(["delete", RUN_KEY, "/v", "Switchyard", "/f"]).status();
    let _ = std::fs::remove_file(shortcut_path());
    let _ = yard_core::protocol::request(&yard_core::protocol::Request::Shutdown);
    Ok(())
}

/// The Start menu entry, so Switchyard is in Start search and pins from there
/// under its own name.
#[cfg(windows)]
fn shortcut_path() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home().join("AppData/Roaming"))
        .join(r"Microsoft\Windows\Start Menu\Programs\Switchyard.lnk")
}

/// Writes the .lnk through PowerShell and WScript.Shell, which every Windows
/// has, rather than a COM dependency.
#[cfg(windows)]
fn shortcut(tray: &Path) -> Result<()> {
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "''"));
    let lnk = shortcut_path();
    let script = format!(
        "$s = (New-Object -ComObject WScript.Shell).CreateShortcut({}); $s.TargetPath = {}; $s.WorkingDirectory = {}; $s.Description = 'Switchyard'; $s.Save()",
        q(&lnk),
        q(tray),
        q(tray.parent().unwrap_or(tray)),
    );
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    let out = c.output()?;
    anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

#[cfg(windows)]
pub fn start_service() -> bool {
    false
}

#[cfg(windows)]
fn hints() {
    println!("\nnext:\n  1. the signal is in your system tray; click it to open the board\n  2. in a repo: yard add");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_dirs() {
        assert_eq!(stable_dir(Path::new("/opt/homebrew/Cellar/switchyard/0.1.0/bin")), PathBuf::from("/opt/homebrew/bin"));
        assert_eq!(
            stable_dir(Path::new("/home/linuxbrew/.linuxbrew/Cellar/switchyard/0.2.0/bin")),
            PathBuf::from("/home/linuxbrew/.linuxbrew/bin")
        );
        assert_eq!(
            stable_dir(Path::new(r"C:\Users\n\scoop\apps\switchyard\0.1.0")),
            PathBuf::from(r"C:\Users\n\scoop\apps\switchyard\current")
        );
        assert_eq!(stable_dir(Path::new("/home/n/.local/bin")), PathBuf::from("/home/n/.local/bin"));
    }

    /// The units as setup wrote them by hand before bar-anchor wrote them,
    /// but for KillMode and its comment, which now come before Restart.
    #[cfg(target_os = "linux")]
    #[test]
    fn writes_the_same_units() {
        let daemon = "[Unit]\nDescription=Switchyard daemon: runs and watches your tasks\nDocumentation=https://github.com/Lamproom/switchyard\nPartOf=graphical-session.target\nAfter=graphical-session.target\n\n[Service]\nExecStart=/home/u/.local/bin/yard daemon\n# Tasks run in their own units; only the daemon stops here.\nKillMode=process\nRestart=on-failure\nRestartSec=2\n\n[Install]\nWantedBy=graphical-session.target\n";
        assert_eq!(units::render(&daemon_unit(Path::new("/home/u/.local/bin/yard"))), daemon);
        let board = "[Unit]\nDescription=Switchyard board: the panel your bar opens\nDocumentation=https://github.com/Lamproom/switchyard\nPartOf=graphical-session.target\nAfter=graphical-session.target switchyard.service\nWants=switchyard.service\nRequisite=graphical-session.target\n\n[Service]\nExecStart=/home/u/.local/bin/yard-board\nRestart=on-failure\nRestartSec=2\n\n[Install]\nWantedBy=graphical-session.target\n";
        assert_eq!(units::render(&board_unit(Path::new("/home/u/.local/bin/yard-board"))), board);
    }
}
