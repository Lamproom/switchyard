//! Watches config, `tasks.d`, repo manifests and script directories so the
//! daemon stays asleep while nothing changes. On Linux this uses `inotify`
//! plus a self-pipe that also wakes the event loop on termination signals;
//! elsewhere it reports inactive and the daemon falls back to polling.

use std::sync::mpsc::Sender;
use yard_core::config::Config;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::ffi::{CString, OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use yard_core::manifest::MANIFEST_NAME;
    use yard_core::paths;

    /// Write end of the process-lifetime signal self-pipe, published once so
    /// the signal handler stays strictly async-signal-safe.
    static SIG_WR: AtomicI32 = AtomicI32::new(-1);

    /// Process-lifetime self-pipe so the async-signal-safe handler never writes
    /// to a closed or reused file descriptor.
    fn sig_pipe() -> Option<(i32, i32)> {
        static PIPE: OnceLock<Option<(i32, i32)>> = OnceLock::new();
        *PIPE.get_or_init(|| {
            let pair = pipe_nonblock();
            if let Some((_, wr)) = pair {
                SIG_WR.store(wr, Ordering::Release);
            }
            pair
        })
    }

    pub fn wake_on_signal() {
        let wr = SIG_WR.load(Ordering::Acquire);
        if wr >= 0 {
            let b: u8 = 1;
            unsafe {
                let _ = libc::write(wr, (&b as *const u8).cast::<libc::c_void>(), 1);
            }
        }
    }

    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    struct DirRule {
        any: bool,
        toml: bool,
        dirs: bool,
        names: HashSet<OsString>,
    }

    impl DirRule {
        fn merge(&mut self, other: DirRule) {
            self.any |= other.any;
            self.toml |= other.toml;
            self.dirs |= other.dirs;
            self.names.extend(other.names);
        }

        /// `entry`: something of this name came or went, rather than changed.
        /// A repo may come as a link to a folder, which is no folder itself.
        fn matches(&self, name: &OsStr, entry: bool) -> bool {
            if self.any {
                return true;
            }
            if self.dirs && entry {
                return true;
            }
            if self.toml && Path::new(name).extension().is_some_and(|e| e == "toml") {
                return true;
            }
            self.names.contains(name)
        }
    }

    fn add_rule(map: &mut HashMap<PathBuf, DirRule>, dir: PathBuf, rule: DirRule) {
        map.entry(dir).or_default().merge(rule);
    }

    /// Watches the nearest existing ancestor for creation/rename of the next
    /// path segment when `path` does not exist yet.
    fn watch_missing_ancestor(map: &mut HashMap<PathBuf, DirRule>, path: &Path) {
        let mut child = path;
        while let Some(parent) = child.parent() {
            if parent.is_dir() {
                if let Some(name) = child.file_name() {
                    let mut names = HashSet::new();
                    names.insert(name.to_owned());
                    add_rule(map, parent.to_path_buf(), DirRule { names, ..Default::default() });
                }
                return;
            }
            child = parent;
        }
    }

    fn watch_file(map: &mut HashMap<PathBuf, DirRule>, file: &Path) {
        let mut add = |p: &Path| {
            let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else { return };
            if parent.is_dir() {
                let mut names = HashSet::new();
                names.insert(name.to_owned());
                add_rule(map, parent.to_path_buf(), DirRule { names, ..Default::default() });
            } else {
                watch_missing_ancestor(map, parent);
            }
        };
        add(file);
        if let Some(target) = link_target(file) {
            if target != file {
                add(&target);
            }
        }
    }

    /// Where `file` really is. For a link whose target is away for a moment
    /// (a branch switched in the repo it was stowed from) that is where it will
    /// be back.
    fn link_target(file: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(file).ok().or_else(|| Some(file.parent()?.join(std::fs::read_link(file).ok()?)))
    }

    fn scan_base(pattern: &str) -> PathBuf {
        let p = paths::expand(pattern);
        let s = p.to_string_lossy();
        let Some(pos) = s.find(['*', '?', '[']) else {
            return p;
        };
        let prefix = Path::new(&s[..pos]);
        if s.as_bytes().get(pos.saturating_sub(1)) == Some(&b'/') {
            prefix.to_path_buf()
        } else {
            prefix.parent().unwrap_or(Path::new("/")).to_path_buf()
        }
    }

    /// Watches the real targets of symlinked entries inside `dir` when their
    /// parent differs from `dir` (matching `manifest::fingerprint`).
    fn watch_symlink_targets(map: &mut HashMap<PathBuf, DirRule>, dir: &Path, only_toml: bool) {
        let dir_canon = std::fs::canonicalize(dir).ok();
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if only_toml && p.extension().is_none_or(|ext| ext != "toml") {
                continue;
            }
            if !p.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                continue;
            }
            if let Some(target) = link_target(&p) {
                let same_parent = target.parent() == Some(dir) || (dir_canon.is_some() && target.parent() == dir_canon.as_deref());
                if (target.is_file() || !target.exists()) && !same_parent {
                    watch_file(map, &target);
                }
            }
        }
    }

    fn build_plan(cfg: &Config) -> HashMap<PathBuf, DirRule> {
        let mut map = HashMap::new();
        watch_file(&mut map, &paths::config_file());

        let od = paths::overlay_dir();
        if od.is_dir() {
            watch_symlink_targets(&mut map, &od, true);
            add_rule(&mut map, od, DirRule { toml: true, ..Default::default() });
        } else {
            watch_missing_ancestor(&mut map, &od);
        }

        for d in cfg.scan_dirs() {
            watch_file(&mut map, &d.join(MANIFEST_NAME));
        }

        for pat in &cfg.scan {
            let base = scan_base(pat);
            if base.is_dir() {
                add_rule(&mut map, base, DirRule { dirs: true, ..Default::default() });
            } else {
                watch_missing_ancestor(&mut map, &base);
            }
        }

        for s in &cfg.scripts {
            let dir = paths::expand(s);
            if dir.is_dir() {
                watch_symlink_targets(&mut map, &dir, false);
                add_rule(&mut map, dir, DirRule { any: true, ..Default::default() });
            } else {
                watch_missing_ancestor(&mut map, &dir);
            }
        }
        map
    }

    fn pipe_nonblock() -> Option<(i32, i32)> {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc == 0 {
            Some((fds[0], fds[1]))
        } else {
            None
        }
    }

    fn drain_fd(fd: i32) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    fn signal_fd(fd: i32) {
        let b: u8 = 1;
        unsafe {
            let _ = libc::write(fd, (&b as *const u8).cast::<libc::c_void>(), 1);
        }
    }

    /// What each watched folder is watched for, by inotify's number for it.
    type Watches = HashMap<i32, DirRule>;

    /// Watches what `plan` names and nothing else: whether that added any
    /// folder, or None when inotify has no more room.
    ///
    /// Every folder is asked for each time. One that is watched gets the number
    /// it has, and one made anew at an old path gets a new number, also while
    /// something still sits in the old one, which then says nothing of its end.
    /// Two paths to one folder share its number, so their rules go together.
    fn sync_watches(inotify_fd: i32, plan: &HashMap<PathBuf, DirRule>, cur: &mut Watches) -> Option<bool> {
        let mut next = Watches::new();
        let mask = libc::IN_CLOSE_WRITE
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_ATTRIB
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF;
        for (dir, rule) in plan {
            let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else { continue };
            let wd = unsafe { libc::inotify_add_watch(inotify_fd, cpath.as_ptr(), mask) };
            if wd < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if matches!(err, libc::ENOSPC | libc::EMFILE | libc::ENFILE) {
                    eprintln!("switchyard: inotify limit reached (errno {err}); falling back to polling");
                    return None;
                }
                continue;
            }
            next.entry(wd).or_default().merge(rule.clone());
        }
        for wd in cur.keys().filter(|wd| !next.contains_key(wd)) {
            unsafe {
                libc::inotify_rm_watch(inotify_fd, *wd);
            }
        }
        let added = next.keys().any(|wd| !cur.contains_key(wd));
        *cur = next;
        Some(added)
    }

    #[repr(C, align(8))]
    struct EventBuf([u8; 8192]);

    pub struct ConfigWatch {
        active: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        plan_cfg: Arc<Mutex<Option<Config>>>,
        cmd_wr: i32,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl ConfigWatch {
        pub fn start(on_change: impl Fn() + Send + 'static, on_signal: impl Fn() + Send + 'static) -> ConfigWatch {
            let active = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let plan_cfg = Arc::new(Mutex::new(None::<Config>));
            let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if inotify_fd < 0 {
                return ConfigWatch { active, stop, plan_cfg, cmd_wr: -1, thread: None };
            }
            let (Some((cmd_rd, cmd_wr)), Some((sig_rd, _sig_wr))) = (pipe_nonblock(), sig_pipe()) else {
                unsafe {
                    libc::close(inotify_fd);
                }
                return ConfigWatch { active, stop, plan_cfg, cmd_wr: -1, thread: None };
            };
            active.store(true, Ordering::Release);
            let (active_t, stop_t, plan_t) = (active.clone(), stop.clone(), plan_cfg.clone());
            let thread = std::thread::Builder::new().name("yard-watch".into()).spawn(move || {
                let mut cur = Watches::new();
                let mut buf = EventBuf([0u8; 8192]);
                loop {
                    let mut fds = [
                        libc::pollfd { fd: inotify_fd, events: libc::POLLIN, revents: 0 },
                        libc::pollfd { fd: cmd_rd, events: libc::POLLIN, revents: 0 },
                        libc::pollfd { fd: sig_rd, events: libc::POLLIN, revents: 0 },
                    ];
                    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        active_t.store(false, Ordering::Release);
                        on_change();
                        break;
                    }
                    if fds[2].revents & libc::POLLIN != 0 {
                        drain_fd(sig_rd);
                        on_signal();
                    }
                    if fds[0].revents & libc::POLLIN != 0 {
                        let mut changed = false;
                        loop {
                            let n = unsafe { libc::read(inotify_fd, buf.0.as_mut_ptr().cast::<libc::c_void>(), buf.0.len()) };
                            if n <= 0 {
                                break;
                            }
                            let n = n as usize;
                            let mut off = 0usize;
                            let hdr = std::mem::size_of::<libc::inotify_event>();
                            while off + hdr <= n {
                                let ev = unsafe { std::ptr::read_unaligned(buf.0[off..].as_ptr().cast::<libc::inotify_event>()) };
                                let name_start = off + hdr;
                                let name_end = (name_start + ev.len as usize).min(n);
                                off = name_end;
                                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                                    changed = true;
                                    continue;
                                }
                                if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_UNMOUNT) != 0 {
                                    cur.remove(&ev.wd);
                                    if ev.mask & libc::IN_MOVE_SELF != 0 {
                                        unsafe {
                                            libc::inotify_rm_watch(inotify_fd, ev.wd);
                                        }
                                    }
                                    changed = true;
                                    continue;
                                }
                                if ev.mask & libc::IN_IGNORED != 0 {
                                    cur.remove(&ev.wd);
                                    continue;
                                }
                                let Some(rule) = cur.get(&ev.wd) else { continue };
                                let raw = &buf.0[name_start..name_end];
                                let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                                let name = OsStr::from_bytes(&raw[..nul]);
                                let entry = ev.mask & (libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO) != 0;
                                if rule.matches(name, entry) {
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            on_change();
                        }
                    }
                    if fds[1].revents & libc::POLLIN != 0 {
                        drain_fd(cmd_rd);
                        if stop_t.load(Ordering::Acquire) {
                            break;
                        }
                        if let Some(cfg) = plan_t.lock().ok().and_then(|mut g| g.take()) {
                            let next = build_plan(&cfg);
                            match sync_watches(inotify_fd, &next, &mut cur) {
                                // What changed in a folder before it was
                                // watched sent no event: look once more.
                                Some(true) => on_change(),
                                Some(false) => {}
                                None => {
                                    active_t.store(false, Ordering::Release);
                                    on_change();
                                    break;
                                }
                            }
                        }
                    }
                }
                unsafe {
                    libc::close(inotify_fd);
                    libc::close(cmd_rd);
                }
            });
            match thread {
                Ok(h) => ConfigWatch { active, stop, plan_cfg, cmd_wr, thread: Some(h) },
                Err(_) => {
                    active.store(false, Ordering::Release);
                    unsafe {
                        libc::close(inotify_fd);
                        libc::close(cmd_rd);
                        libc::close(cmd_wr);
                    }
                    ConfigWatch { active, stop, plan_cfg, cmd_wr: -1, thread: None }
                }
            }
        }

        pub fn update(&self, cfg: &Config) {
            if !self.is_active() {
                return;
            }
            if let Ok(mut g) = self.plan_cfg.lock() {
                *g = Some(cfg.clone());
            }
            if self.cmd_wr >= 0 {
                signal_fd(self.cmd_wr);
            }
        }

        pub fn is_active(&self) -> bool {
            self.active.load(Ordering::Acquire)
        }
    }

    impl Drop for ConfigWatch {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if self.cmd_wr >= 0 {
                signal_fd(self.cmd_wr);
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            if self.cmd_wr >= 0 {
                unsafe {
                    libc::close(self.cmd_wr);
                }
                self.cmd_wr = -1;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn watch_symlink_targets_tracks_external_overlay_and_script_links() {
            let root = std::env::temp_dir().join(format!("yard-watch-sym-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let watched = root.join("watched");
            let ext = root.join("ext");
            std::fs::create_dir_all(&watched).unwrap();
            std::fs::create_dir_all(&ext).unwrap();
            let toml_target = ext.join("job.toml");
            let script_target = ext.join("tool");
            let ignored_target = ext.join("notes.txt");
            std::fs::write(&toml_target, "").unwrap();
            std::fs::write(&script_target, "#!/bin/sh\n").unwrap();
            std::fs::write(&ignored_target, "skip").unwrap();
            std::os::unix::fs::symlink(&toml_target, watched.join("job.toml")).unwrap();
            std::os::unix::fs::symlink(&ignored_target, watched.join("notes.txt")).unwrap();
            std::os::unix::fs::symlink(&script_target, watched.join("tool")).unwrap();

            let mut toml_map = HashMap::new();
            watch_symlink_targets(&mut toml_map, &watched, true);
            assert!(toml_map[&ext].matches(OsStr::new("job.toml"), false));
            assert!(!toml_map[&ext].matches(OsStr::new("notes.txt"), false));
            assert!(!toml_map[&ext].matches(OsStr::new("tool"), false));

            // Its target goes and comes back, as in a branch switch.
            std::fs::remove_file(&toml_target).unwrap();
            let mut away = HashMap::new();
            watch_symlink_targets(&mut away, &watched, true);
            assert!(away[&ext].matches(OsStr::new("job.toml"), false));

            let mut script_map = HashMap::new();
            watch_symlink_targets(&mut script_map, &watched, false);
            assert!(script_map[&ext].matches(OsStr::new("tool"), false));

            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn atomic_dir_replace_re_arms_watch() {
            let root = std::env::temp_dir().join(format!("yard-watch-mv-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let dir = root.join("d");
            let moved = root.join("d.old");
            std::fs::create_dir_all(&dir).unwrap();
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            assert!(fd >= 0);
            let mut cur = Watches::new();
            let mut plan = HashMap::new();
            plan.insert(dir.clone(), DirRule { toml: true, ..Default::default() });
            assert_eq!(sync_watches(fd, &plan, &mut cur), Some(true));
            assert_eq!(sync_watches(fd, &plan, &mut cur), Some(false));
            assert_eq!(cur.len(), 1);
            let old_wd = *cur.keys().next().unwrap();

            // Move the watched directory aside and recreate a new inode at `dir`.
            std::fs::rename(&dir, &moved).unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            // Nothing said so yet: the new one is watched all the same.
            assert_eq!(sync_watches(fd, &plan, &mut cur), Some(true));
            assert_eq!(cur.len(), 1);
            let new_wd = *cur.keys().next().unwrap();
            assert_ne!(new_wd, old_wd);

            unsafe {
                libc::close(fd);
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod fallback {
    use super::*;

    #[cfg(unix)]
    pub fn wake_on_signal() {}

    pub struct ConfigWatch;

    impl ConfigWatch {
        pub fn start(_on_change: impl Fn() + Send + 'static, _on_signal: impl Fn() + Send + 'static) -> ConfigWatch {
            ConfigWatch
        }

        pub fn update(&self, _cfg: &Config) {}

        pub fn is_active(&self) -> bool {
            false
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{wake_on_signal, ConfigWatch};

#[cfg(all(not(target_os = "linux"), unix))]
pub use fallback::wake_on_signal;
#[cfg(not(target_os = "linux"))]
pub use fallback::ConfigWatch;

/// Convenience helper for sending change notifications on a daemon channel.
pub fn start<M: Send + 'static>(
    tx: Sender<M>,
    changed: impl Fn() -> M + Send + 'static,
    wake: impl Fn() -> M + Send + 'static,
) -> ConfigWatch {
    let tx2 = tx.clone();
    ConfigWatch::start(
        move || {
            let _ = tx.send(changed());
        },
        move || {
            let _ = tx2.send(wake());
        },
    )
}
