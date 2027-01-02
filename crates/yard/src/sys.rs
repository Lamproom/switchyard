//! Small things the daemon asks of the system: memory, notifications, git,
//! systemd and the installed-tools list.

#[allow(unused_imports)]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use yard_core::model::{GitInfo, ShelfItem};

/// What this machine is called to others: `[summary].name`, else its host
/// name up to the first dot, in lowercase.
pub fn machine_name(cfg: &yard_core::config::Config) -> String {
    if let Some(n) = cfg.summary.as_ref().and_then(|s| s.name.clone()).filter(|n| !n.trim().is_empty()) {
        return n.trim().to_string();
    }
    let host = sysinfo::System::host_name().unwrap_or_else(|_| "host".into());
    host.split('.').next().unwrap_or("host").to_lowercase()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MemInfo {
    pub total: u64,
    pub available: u64,
}

#[cfg(target_os = "linux")]
pub fn meminfo() -> MemInfo {
    use std::io::Read;
    let mut m = MemInfo::default();
    let mut got_total = false;
    let mut got_avail = false;
    let Ok(mut f) = std::fs::File::open("/proc/meminfo") else { return m };
    let mut buf = [0u8; 512];
    let Ok(n) = f.read(&mut buf) else { return m };
    let text = std::str::from_utf8(&buf[..n]).unwrap_or("");
    for l in text.lines() {
        let mut it = l.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else { continue };
        match k {
            "MemTotal:" => {
                m.total = v.parse::<u64>().unwrap_or(0) * 1024;
                got_total = true;
            }
            "MemAvailable:" => {
                m.available = v.parse::<u64>().unwrap_or(0) * 1024;
                got_avail = true;
            }
            _ => {}
        }
        if got_total && got_avail {
            break;
        }
    }
    m
}

#[cfg(not(target_os = "linux"))]
pub fn meminfo() -> MemInfo {
    use std::sync::{Mutex, OnceLock};
    static SYS: OnceLock<Mutex<Option<sysinfo::System>>> = OnceLock::new();
    let cell = SYS.get_or_init(|| Mutex::new(sysinfo::System::new().ok()));
    let Ok(mut guard) = cell.lock() else { return MemInfo::default() };
    let Some(s) = guard.as_mut() else { return MemInfo::default() };
    s.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
    MemInfo { total: s.total_memory(), available: s.available_memory() }
}

/// Runs a command without waiting for it, and reaps it on a thread so it does
/// not linger as a zombie.
pub fn spawn_detached(mut cmd: Command) -> std::io::Result<()> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Makes a child outlive us: its own session on Unix, a detached process
/// group on Windows.
pub fn detach(c: &mut Command) {
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        keep_own_output();
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        c.creation_flags(0x0000_0008 | 0x0000_0200 | 0x0800_0000);
    }
}

/// A Windows child gets every inheritable handle, not only the output it is
/// given. One that outlives us would hold our caller's pipe open, and a caller
/// reading our output to its end would wait for as long as the child lives.
#[cfg(windows)]
fn keep_own_output() {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // Without a console there may be no handle; that is refused, harmlessly.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Like [`spawn_detached`] but keeps whatever stdout and stderr the command
/// was given.
pub fn spawn_detached_keep_output(mut cmd: Command) -> std::io::Result<()> {
    cmd.stdin(Stdio::null());
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Opens a file with the desktop's default handler.
#[cfg(target_os = "linux")]
pub fn open_file(path: &Path) -> std::io::Result<()> {
    let mut c = Command::new("xdg-open");
    c.arg(path);
    spawn_detached(c)
}

/// Opens a file with the desktop's default handler.
#[cfg(target_os = "macos")]
pub fn open_file(path: &Path) -> std::io::Result<()> {
    let mut c = Command::new("open");
    c.arg(path);
    spawn_detached(c)
}

/// Opens a file with the desktop's default handler.
#[cfg(windows)]
pub fn open_file(path: &Path) -> std::io::Result<()> {
    let mut c = Command::new("explorer");
    c.arg(path);
    spawn_detached(c)
}

#[cfg(target_os = "linux")]
pub fn notify(title: &str, body: &str, urgency: &str) {
    let mut c = Command::new("notify-send");
    c.args(["-a", "Switchyard", "-u", urgency]);
    let icon = match urgency {
        "critical" => "dialog-error",
        _ => "dialog-information",
    };
    // A title may be a line of a log, such as Go's "--- FAIL: TestX".
    c.args(["-i", icon, "--", title, &escape_markup(body)]);
    let _ = spawn_detached(c);
}

#[cfg(target_os = "linux")]
pub fn notify_replace(title: &str, body: &str, urgency: &str, replace_id: Option<u32>) -> Option<u32> {
    let mut c = Command::new("notify-send");
    c.args(["-p", "-a", "Switchyard", "-u", urgency]);
    let icon = match urgency {
        "critical" => "dialog-error",
        _ => "dialog-information",
    };
    c.args(["-i", icon]);
    if let Some(id) = replace_id.filter(|&id| id != 0) {
        c.args(["-r", &id.to_string()]);
    }
    // A title may be a line of a log, such as Go's "--- FAIL: TestX".
    c.args(["--", title, &escape_markup(body)]);
    let out = c.stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<u32>().ok().filter(|&id| id != 0)
}

#[cfg(not(target_os = "linux"))]
pub fn notify_replace(title: &str, body: &str, urgency: &str, replace_id: Option<u32>) -> Option<u32> {
    // macOS osascript and Windows notify-rust have no cross-process notification ID replace/close API; degrade to fire-and-forget.
    let _ = replace_id;
    notify(title, body, urgency);
    None
}

#[cfg(target_os = "linux")]
pub fn close_notification(id: u32) {
    if id == 0 {
        return;
    }
    let id_str = id.to_string();
    let res = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
            "--method",
            "org.freedesktop.Notifications.CloseNotification",
            &id_str,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if matches!(res, Err(ref e) if e.kind() == std::io::ErrorKind::NotFound) {
        let _ = Command::new("busctl")
            .args([
                "--user",
                "call",
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "CloseNotification",
                "u",
                &id_str,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(not(target_os = "linux"))]
pub fn close_notification(id: u32) {
    // Only Linux freedesktop.org notifications expose CloseNotification by ID.
    let _ = id;
}

#[cfg(target_os = "macos")]
pub fn notify(title: &str, body: &str, _urgency: &str) {
    // osascript needs no app bundle and no Objective-C build step.
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("display notification \"{}\" with title \"Switchyard\" subtitle \"{}\"", q(body), q(title));
    let mut c = Command::new("osascript");
    c.args(["-e", &script]);
    let _ = spawn_detached(c);
}

#[cfg(windows)]
pub fn notify(title: &str, body: &str, _urgency: &str) {
    let (title, body) = (title.to_string(), body.to_string());
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new().appname("Switchyard").summary(&title).body(&body).show();
    });
}

/// Notification bodies are Pango markup; a stray `&` or `<` breaks them.
pub fn escape_markup(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn git_info(dir: &Path) -> Option<GitInfo> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain=v2", "--branch", "--untracked-files=normal"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut g = GitInfo::default();
    for l in text.lines() {
        if let Some(b) = l.strip_prefix("# branch.head ") {
            g.branch = b.to_string();
        } else if let Some(o) = l.strip_prefix("# branch.oid ") {
            // "(initial)" before the first commit.
            g.head = if o.starts_with('(') { String::new() } else { o.chars().take(7).collect() };
        } else if let Some(ab) = l.strip_prefix("# branch.ab ") {
            for part in ab.split_whitespace() {
                if let Some(a) = part.strip_prefix('+') {
                    g.ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = part.strip_prefix('-') {
                    g.behind = b.parse().unwrap_or(0);
                }
            }
        } else if !l.starts_with('#') && !l.is_empty() {
            g.dirty += 1;
        }
    }
    Some(g)
}

/// The name of the repository whose checkout `root` is: the main checkout's
/// folder, so a linked worktree (T3 names its own `t3-<hash>`) answers with
/// the repository's name, or `root`'s own name when there is no main
/// checkout to find.
pub fn repo_name(root: &Path) -> String {
    let main = crate::dispatch::main_root(root);
    let at = main.as_deref().unwrap_or(root);
    at.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "root".into())
}

/// Resolves `(gitdir, commondir)` for a checkout root `dir` (normal repo,
/// linked worktree, or submodule) without spawning `git`.
pub(crate) fn resolve_git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = dir.join(".git");
    let gitdir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let raw = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            dir.join(p)
        }
    } else {
        return None;
    };
    if !gitdir.is_dir() {
        return None;
    }
    let commondir = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(t) => {
            let raw = t.trim();
            if raw.is_empty() {
                gitdir.clone()
            } else {
                let p = PathBuf::from(raw);
                if p.is_absolute() {
                    p
                } else {
                    gitdir.join(p)
                }
            }
        }
        Err(_) => gitdir.clone(),
    };
    commondir.is_dir().then_some((gitdir, commondir))
}

/// Looks up `target_ref` (e.g. `"refs/stash"` or `"refs/heads/main"`) in
/// `<commondir>/packed-refs`.
pub(crate) fn packed_ref(commondir: &Path, target_ref: &str) -> Option<String> {
    let file = std::fs::File::open(commondir.join("packed-refs")).ok()?;
    let reader = std::io::BufReader::new(file);
    for line in std::io::BufRead::lines(reader).map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        if let Some((sha, name)) = line.split_once(char::is_whitespace) {
            if name.trim() == target_ref {
                return Some(sha.to_string());
            }
        }
    }
    None
}

/// Reads HEAD's abbreviated commit and branch straight from resolved `.git` dirs.
pub(crate) fn git_head_from_dirs(gitdir: &Path, commondir: &Path) -> Option<yard_core::history::GitRef> {
    let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(target) = head.strip_prefix("ref:") {
        let target = target.trim();
        if target.is_empty() || target.starts_with('/') || target.contains("..") {
            return None;
        }
        let branch = target.strip_prefix("refs/heads/").unwrap_or(target).to_string();
        let sha = std::fs::read_to_string(gitdir.join(target))
            .ok()
            .or_else(|| (gitdir != commondir).then(|| std::fs::read_to_string(commondir.join(target)).ok()).flatten())
            .or_else(|| packed_ref(commondir, target))?;
        let sha = sha.trim();
        if sha.len() < 7 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return Some(yard_core::history::GitRef { sha: sha[..7].to_string(), branch, dirty: 0 });
    }
    if head.len() >= 7 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(yard_core::history::GitRef { sha: head[..7].to_string(), branch: "detached".into(), dirty: 0 });
    }
    None
}

/// Finds `(root, gitdir, commondir)` in-process without spawning `git`,
/// returning `None` if `dir` is inside a `.git` metadata directory.
pub(crate) fn git_root_dirs_fast(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
    if dir.components().any(|c| c.as_os_str() == ".git") {
        return None;
    }
    for anc in dir.ancestors() {
        if let Some((gitdir, commondir)) = resolve_git_dirs(anc) {
            return Some((anc.to_path_buf(), gitdir, commondir));
        }
    }
    None
}

/// Reads HEAD's abbreviated commit and branch straight from `.git` files
/// without spawning `git`, walking ancestors so subdirectories work too.
pub(crate) fn git_head_fast(dir: &Path) -> Option<yard_core::history::GitRef> {
    let (gitdir, commondir) = dir.ancestors().find_map(resolve_git_dirs)?;
    git_head_from_dirs(&gitdir, &commondir)
}

/// The git repository `dir` is in: its top folder.
pub fn git_root(dir: &Path) -> Option<PathBuf> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
}

/// Commits on `dir`'s HEAD since `sha`, or None when `sha` isn't in the repo.
pub fn commits_since(dir: &Path, sha: &str) -> Option<u32> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-list", "--count", &format!("{sha}..HEAD")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// `rev` in `dir` as an abbreviated commit, or None when git doesn't know it.
pub fn short_sha(dir: &Path, rev: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--short", &format!("{rev}^{{commit}}")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

/// Explicitly installed packages that ship a program in /usr/bin, with their
/// descriptions. Two pacman calls in total.
#[cfg(target_os = "linux")]
pub fn pacman_tools() -> Vec<ShelfItem> {
    let mut bins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Ok(out) = Command::new("pacman").args(["-Qel"]).stderr(Stdio::null()).output() else {
        return vec![];
    };
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((pkg, path)) = l.split_once(' ') else { continue };
        if let Some(bin) = path.strip_prefix("/usr/bin/") {
            if !bin.is_empty() && !bin.contains('/') {
                bins.entry(pkg.to_string()).or_default().push(bin.to_string());
            }
        }
    }
    let Ok(info) = Command::new("pacman").args(["-Qei"]).stderr(Stdio::null()).output() else {
        return vec![];
    };
    let mut descs: BTreeMap<String, String> = BTreeMap::new();
    let mut name = String::new();
    for l in String::from_utf8_lossy(&info.stdout).lines() {
        if let Some(v) = l.strip_prefix("Name") {
            name = v.trim_start_matches([' ', ':']).trim().to_string();
        } else if let Some(v) = l.strip_prefix("Description") {
            descs.insert(name.clone(), v.trim_start_matches([' ', ':']).trim().to_string());
        }
    }
    let mut out = vec![];
    for (pkg, list) in bins {
        let desc = descs.get(&pkg).cloned().unwrap_or_default();
        // Prefer the binary named like the package; otherwise list them all.
        if list.contains(&pkg) {
            out.push(ShelfItem { name: pkg.clone(), desc, cmd: None });
        } else {
            for b in list.into_iter().take(4) {
                out.push(ShelfItem { name: b, desc: desc.clone(), cmd: None });
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
pub fn systemctl_scoped(args: &[&str]) -> Option<String> {
    let out = Command::new("systemctl").args(scope_args()).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether this daemon's runs are units of systemd's system manager rather
/// than the user's: `SWITCHYARD_SCOPE=system`, for a headless daemon run as
/// a system service (a NAS, a server) where no user manager runs.
#[cfg(target_os = "linux")]
pub fn system_scope() -> bool {
    static SYSTEM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SYSTEM.get_or_init(|| std::env::var("SWITCHYARD_SCOPE").is_ok_and(|v| v == "system"))
}

/// What `systemctl` and `systemd-run` are given for this daemon's manager.
#[cfg(target_os = "linux")]
pub fn scope_args() -> &'static [&'static str] {
    if system_scope() {
        &[]
    } else {
        &["--user"]
    }
}

#[cfg(target_os = "linux")]
pub fn unit_properties(unit: &str, props: &[&str]) -> BTreeMap<String, String> {
    let mut args = vec!["show", unit];
    let joined = props.join(",");
    let p = format!("--property={joined}");
    args.push(&p);
    let text = systemctl_scoped(&args).unwrap_or_default();
    text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[cfg(target_os = "linux")]
pub fn cgroup_path(unit: &str) -> Option<PathBuf> {
    let props = unit_properties(unit, &["ControlGroup"]);
    let cg = props.get("ControlGroup")?;
    if cg.is_empty() {
        return None;
    }
    Some(PathBuf::from(format!("/sys/fs/cgroup{cg}")))
}

#[cfg(target_os = "linux")]
pub fn read_u64(p: &Path) -> Option<u64> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

#[cfg(target_os = "linux")]
pub fn cpu_usage_usec(cg: &Path) -> Option<u64> {
    let t = std::fs::read_to_string(cg.join("cpu.stat")).ok()?;
    t.lines().find_map(|l| l.strip_prefix("usage_usec ")).and_then(|v| v.trim().parse().ok())
}

/// The kernel has killed something in the cgroup for passing its cap.
#[cfg(target_os = "linux")]
pub fn cgroup_oom(cg: &Path) -> bool {
    std::fs::read_to_string(cg.join("memory.events"))
        .is_ok_and(|t| t.lines().any(|l| l.strip_prefix("oom_kill ").and_then(|n| n.trim().parse::<u64>().ok()).is_some_and(|n| n > 0)))
}

/// True when the cgroup still has processes in it.
#[cfg(target_os = "linux")]
pub fn cgroup_alive(cg: &Path) -> bool {
    match std::fs::read_to_string(cg.join("cgroup.procs")) {
        Ok(t) => !t.trim().is_empty(),
        Err(_) => false,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn pacman_tools() -> Vec<ShelfItem> {
    vec![]
}

/// Reads the first system battery (`type == "Battery"`, `scope != "Device"`)
/// from a Linux `/sys/class/power_supply`-shaped directory.
#[cfg(any(target_os = "linux", test))]
pub fn read_battery_in(dir: &Path) -> Option<yard_core::model::HostBattery> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(kind) = std::fs::read_to_string(path.join("type")) else { continue };
        if kind.trim() != "Battery" {
            continue;
        }
        if let Ok(scope) = std::fs::read_to_string(path.join("scope")) {
            if scope.trim() == "Device" {
                continue;
            }
        }
        let Ok(cap_raw) = std::fs::read_to_string(path.join("capacity")) else { continue };
        let Ok(cap) = cap_raw.trim().parse::<u32>() else { continue };
        let charging = std::fs::read_to_string(path.join("status")).is_ok_and(|s| s.trim() == "Charging");
        return Some(yard_core::model::HostBattery { percent: cap.min(100) as u8, charging });
    }
    None
}

/// Reads this host's system battery when present.
#[cfg(target_os = "linux")]
pub fn host_battery() -> Option<yard_core::model::HostBattery> {
    let dir = if yard_core::paths::isolated() {
        std::env::var_os("SWITCHYARD_POWER_SUPPLY_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/sys/class/power_supply"))
    } else {
        PathBuf::from("/sys/class/power_supply")
    };
    read_battery_in(&dir)
}

// Host battery reads Linux /sys/class/power_supply only; macOS and Windows peers report none.
#[cfg(not(target_os = "linux"))]
pub fn host_battery() -> Option<yard_core::model::HostBattery> {
    None
}

/// Finds a binary next to the running executable, then on PATH.
pub fn sibling_binary(name: &str) -> PathBuf {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join(&name);
            if p.exists() {
                return p;
            }
        }
    }
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup() {
        assert_eq!(escape_markup("a & <b>"), "a &amp; &lt;b&gt;");
    }

    #[test]
    fn meminfo_reads() {
        let m = meminfo();
        assert!(m.total > 0);
        assert!(m.available <= m.total);
    }

    #[test]
    fn a_worktree_is_named_by_its_repository() {
        let d = std::env::temp_dir().join(format!("yard-repo-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let main = d.join("kepler");
        std::fs::create_dir_all(main.join(".git/worktrees/t3-8db853b5")).unwrap();
        std::fs::write(main.join(".git/worktrees/t3-8db853b5/commondir"), "../..\n").unwrap();
        let wt = d.join("t3-8db853b5");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", main.join(".git/worktrees/t3-8db853b5").display())).unwrap();
        assert_eq!(repo_name(&main), "kepler");
        assert_eq!(repo_name(&wt), "kepler");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn read_battery_filters_and_clamps() {
        use yard_core::model::HostBattery;
        let d = std::env::temp_dir().join(format!("yard-battery-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(read_battery_in(&d), None);

        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(read_battery_in(&d), None);

        let write_ps = |name: &str, kind: &str, scope: Option<&str>, cap: Option<&str>, status: Option<&str>| {
            let p = d.join(name);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("type"), format!("{kind}\n")).unwrap();
            if let Some(s) = scope {
                std::fs::write(p.join("scope"), format!("{s}\n")).unwrap();
            }
            if let Some(c) = cap {
                std::fs::write(p.join("capacity"), format!("{c}\n")).unwrap();
            }
            if let Some(st) = status {
                std::fs::write(p.join("status"), format!("{st}\n")).unwrap();
            }
        };

        // Mains and peripheral batteries are ignored.
        write_ps("AC", "Mains", None, None, None);
        write_ps("hidpp_battery_0", "Battery", Some("Device"), Some("45"), Some("Charging"));
        assert_eq!(read_battery_in(&d), None);

        // Missing or unparseable capacity skips to the next valid battery.
        write_ps("BAT_BAD", "Battery", Some("System"), Some("not-a-num"), Some("Charging"));
        write_ps("BAT_EMPTY", "Battery", None, None, Some("Charging"));
        assert_eq!(read_battery_in(&d), None);

        // Deterministic ordering picks BAT0 before BAT1 and clamps capacity to 100.
        write_ps("BAT1", "Battery", Some("System"), Some("50"), Some("Discharging"));
        write_ps("BAT0", "Battery", Some("System"), Some("105"), Some("Charging"));
        assert_eq!(read_battery_in(&d), Some(HostBattery { percent: 100, charging: true }));

        for st in ["Discharging", "Full", "Not charging"] {
            std::fs::write(d.join("BAT0/status"), format!("{st}\n")).unwrap();
            std::fs::write(d.join("BAT0/capacity"), "63\n").unwrap();
            assert_eq!(read_battery_in(&d), Some(HostBattery { percent: 63, charging: false }), "{st}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
