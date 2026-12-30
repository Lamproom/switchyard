//! The peer's end of a tree sent with an exec: `yard link --attended` writes
//! it under `[serve].work`, and sends back what the run left. See "A run on a
//! place" in docs/design.md.
//!
//! A stage is `<work>/runs/<stage>`: the tree in `src`, each `[remote].also`
//! folder in `also/<name>`. A file the last tree from the same directory
//! (`<work>/last/<key>`) has with the same size and time is hard-linked from
//! there instead of sent, as rsync's `--link-dest` did. Nothing is written
//! through a symbolic link or outside the stage. The runner marks a stage
//! `run` (its run here) when it starts and `held` when it ends; `serve_release`
//! marks it `collected`. Stages go when a later one is opened: a day after
//! they were collected or never ran, a week after they ended uncollected; the
//! last one from a directory stays two weeks for the next to link to. They
//! go beside the request (through `<work>/gone`), never before its answer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use yard_core::config::ServeConfig;
use yard_core::serve::{rel_ok, stage_ok, Chunk, FileEntry, CHUNK};

const DAY: u64 = 86_400;
/// How long a directory that sends nothing keeps its last tree here: most are
/// worktrees and clones long gone, each with all its last job wrote.
const LAST_KEPT: u64 = 14 * DAY;

/// What a stage needs between the verbs of one link.
#[derive(Default)]
struct Open {
    /// The files still to come, by path.
    want: BTreeSet<String>,
    entries: BTreeMap<String, FileEntry>,
    key: String,
    failed: Option<String>,
    writing: Option<(String, std::fs::File)>,
}

/// The stages one link opened.
pub struct Stager {
    serve: ServeConfig,
    open: BTreeMap<String, Open>,
}

impl Stager {
    pub fn new(serve: ServeConfig) -> Stager {
        Stager { serve, open: BTreeMap::new() }
    }

    fn work(&self) -> PathBuf {
        PathBuf::from(&self.serve.work)
    }

    fn dir(&self, stage: &str) -> Result<PathBuf, String> {
        if !stage_ok(stage) {
            return Err(format!("no stage {stage}"));
        }
        let d = self.work().join("runs").join(stage);
        if !d.is_dir() {
            return Err(format!("no stage {stage}"));
        }
        Ok(d)
    }

    /// Opens a stage: links what the last tree from `key` has, and says which
    /// of `files` to send.
    pub fn stage(&mut self, key: &str, files: Vec<FileEntry>) -> Result<(String, Vec<usize>), String> {
        if !stage_ok(key) {
            return Err(format!("bad key {key}"));
        }
        for f in &files {
            if !entry_ok(&f.path) {
                return Err(format!("{}: a path in a stage is src/... or also/<name>/...", f.path));
            }
        }
        let work = self.work();
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let stage = format!("{secs}-{:08x}", rand());
        let dir = work.join("runs").join(&stage);
        let made = std::fs::create_dir_all(dir.join("src")).and_then(|()| std::fs::create_dir_all(work.join("last")));
        made.map_err(|e| format!("{}: {e}", dir.display()))?;
        // Old trees take minutes to delete on spinning disks, longer than the
        // sender waits for an answer.
        let (w, docker) = (work.clone(), self.serve.docker.clone());
        std::thread::spawn(move || sweep(&w, &docker));
        self.own(&dir);
        self.own(&dir.join("src"));
        let last = work.join("last").join(key);
        let prev = std::fs::read_link(&last).ok().map(|t| work.join("last").join(t));
        let mut want = vec![];
        let mut open = Open { key: key.to_string(), ..Default::default() };
        let mut verified_dirs = std::collections::HashSet::<String>::new();
        for (i, f) in files.into_iter().enumerate() {
            let to = dir.join(&f.path);
            self.parents(&dir, &f.path, &mut verified_dirs)?;
            if let Some(target) = &f.link {
                symlink(target, &to).map_err(|e| format!("{}: {e}", f.path))?;
                self.own(&to);
                continue;
            }
            let same = prev
                .as_ref()
                .and_then(|p| std::fs::symlink_metadata(p.join(&f.path)).ok())
                .is_some_and(|m| m.file_type().is_file() && m.len() == f.size && mtime_ns(&m) == f.mtime && mode(&m) == f.mode & 0o7777);
            if same && std::fs::hard_link(prev.as_ref().unwrap_or(&dir).join(&f.path), &to).is_ok() {
                continue;
            }
            want.push(i);
            open.want.insert(f.path.clone());
            open.entries.insert(f.path.clone(), f);
        }
        self.open.insert(stage.clone(), open);
        Ok((stage, want))
    }

    /// Creates the folders above `path` in `dir`, none of them a link.
    fn parents(&self, dir: &Path, path: &str, verified: &mut std::collections::HashSet<String>) -> Result<(), String> {
        let Some((parent, _)) = path.rsplit_once('/') else { return Ok(()) };
        if verified.contains(parent) {
            return Ok(());
        }
        let mut at = dir.to_path_buf();
        let mut rel = String::with_capacity(parent.len());
        for p in parent.split('/') {
            if !rel.is_empty() {
                rel.push('/');
            }
            rel.push_str(p);
            at.push(p);
            if verified.contains(&rel) {
                continue;
            }
            match std::fs::symlink_metadata(&at) {
                Ok(m) if m.file_type().is_dir() => {}
                Ok(_) => return Err(format!("{path}: {} is not a folder", at.strip_prefix(dir).unwrap_or(&at).display())),
                Err(_) => {
                    std::fs::create_dir(&at).map_err(|e| format!("{path}: {e}"))?;
                    self.own(&at);
                }
            }
            verified.insert(rel.clone());
        }
        Ok(())
    }

    /// Gives what it made to the user the containers run as.
    fn own(&self, _path: &Path) {
        #[cfg(unix)]
        if let Some(uid) = self.serve.uid {
            let _ = std::os::unix::fs::lchown(_path, Some(uid), None);
        }
    }

    /// One piece of a file the stage wants.
    pub fn put(&mut self, stage: &str, path: &str, data: &str, end: bool) {
        let Ok(dir) = self.dir(stage) else { return };
        let Some(open) = self.open.get_mut(stage) else { return };
        if open.failed.is_some() {
            return;
        }
        let r = (|| -> Result<(), String> {
            if !open.want.contains(path) {
                return Err(format!("{path}: not asked for"));
            }
            let bytes = yard_core::serve::unb64(data).ok_or_else(|| format!("{path}: bad data"))?;
            if open.writing.as_ref().is_none_or(|(p, _)| p != path) {
                let f = create(&dir.join(path)).map_err(|e| format!("{path}: {e}"))?;
                open.writing = Some((path.to_string(), f));
            }
            let Some((_, f)) = open.writing.as_mut() else { return Ok(()) };
            use std::io::Write;
            f.write_all(&bytes).map_err(|e| format!("{path}: {e}"))?;
            if end {
                let (_, f) = open.writing.take().unwrap_or_else(|| unreachable!());
                let e = open.entries.get(path).cloned().unwrap_or_default();
                set_mode(&f, e.mode);
                let t = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(e.mtime.max(0) as u64);
                f.set_modified(t).map_err(|err| format!("{path}: {err}"))?;
                open.want.remove(path);
            }
            Ok(())
        })();
        if let Err(e) = r {
            open.failed = Some(e);
        }
        if end {
            self.own(&dir.join(path));
        }
    }

    /// The tree is all there: it becomes the one the next from its directory
    /// links to.
    pub fn staged(&mut self, stage: &str) -> Result<(), String> {
        let dir = self.dir(stage)?;
        let open = self.open.remove(stage).ok_or_else(|| format!("no stage {stage} open on this link"))?;
        if let Some(e) = open.failed {
            return Err(e);
        }
        if let Some(first) = open.want.iter().next() {
            return Err(format!("{} files never came ({first} first)", open.want.len()));
        }
        let last = self.work().join("last").join(&open.key);
        let tmp = last.with_extension(format!("{stage}.tmp"));
        let _ = std::fs::remove_file(&tmp);
        symlink(&format!("../runs/{stage}"), &tmp)
            .and_then(|()| std::fs::rename(&tmp, &last))
            .map_err(|e| format!("{}: {e}", last.display()))?;
        touch(&dir);
        Ok(())
    }

    /// Sends back what a run left at `outputs` (from `rel`), one chunk at a
    /// time; how it went, in a line.
    pub fn collect(&self, stage: &str, rel: &str, outputs: &[String], send: &mut dyn FnMut(Chunk) -> bool) -> Result<String, String> {
        let dir = self.dir(stage)?;
        if !rel.is_empty() && !rel_ok(rel) {
            return Err(format!("bad folder {rel}"));
        }
        let base = if rel.is_empty() { dir.join("src") } else { dir.join("src").join(rel) };
        let (mut n, mut odd) = (0, vec![]);
        for o in outputs {
            let o = o.replace('\\', "/");
            let o = o.trim_start_matches("./").trim_end_matches('/');
            if !rel_ok(o) {
                return Err(format!("bad output {o}"));
            }
            if std::fs::symlink_metadata(base.join(o)).is_err() {
                continue;
            }
            let mut buf = vec![0u8; CHUNK];
            n += walk(&base, o, &mut buf, send, &mut odd)?;
        }
        if odd.is_empty() {
            return Ok(format!("{n} files"));
        }
        let more = if odd.len() > 5 { format!(" and {} more", odd.len() - 5) } else { String::new() };
        odd.truncate(5);
        Ok(format!("{LEFT_OUT}{}{more}, for a name that is not UTF-8 or has a backslash in it", odd.join(", ")))
    }

    /// The requester has what it needs.
    pub fn release(&self, stage: &str) -> Result<(), String> {
        let dir = self.dir(stage)?;
        std::fs::write(dir.join("collected"), "").map_err(|e| e.to_string())
    }
}

/// `src/...` or `also/<name>/...`, staying inside.
fn entry_ok(p: &str) -> bool {
    rel_ok(p) && (p.starts_with("src/") || (p.starts_with("also/") && p.split('/').count() >= 3))
}

/// How the line about a collection starts that names what could not be sent.
pub const LEFT_OUT: &str = "left out: ";

/// Sends `path` under `base`, a file, link or folder, as chunks. What has a
/// name that does not travel is left out, and named in `odd`.
fn walk(base: &Path, path: &str, buf: &mut [u8], send: &mut dyn FnMut(Chunk) -> bool, odd: &mut Vec<String>) -> Result<usize, String> {
    let full = base.join(path);
    let m = std::fs::symlink_metadata(&full).map_err(|e| format!("{path}: {e}"))?;
    let gone = || "the link went away".to_string();
    let t = m.file_type();
    if t.is_symlink() {
        let target = std::fs::read_link(&full).map_err(|e| format!("{path}: {e}"))?;
        let c = Chunk { path: path.into(), link: Some(target.to_string_lossy().into()), end: true, ..Default::default() };
        return if send(c) { Ok(1) } else { Err(gone()) };
    }
    if t.is_dir() {
        let mut names: Vec<String> = vec![];
        for e in std::fs::read_dir(&full).map_err(|e| format!("{path}: {e}"))?.flatten() {
            match e.file_name().into_string() {
                Ok(n) if !n.contains('\\') => names.push(n),
                Ok(n) => odd.push(format!("{path}/{n}")),
                Err(n) => odd.push(format!("{path}/{}", n.to_string_lossy())),
            }
        }
        names.sort();
        if names.is_empty() && !send(Chunk { path: path.into(), dir: true, end: true, ..Default::default() }) {
            return Err(gone());
        }
        let mut n = 0;
        for name in names {
            n += walk(base, &format!("{path}/{name}"), buf, send, odd)?;
        }
        return Ok(n);
    }
    if !t.is_file() {
        return Ok(0);
    }
    use std::io::Read;
    let mut f = std::fs::File::open(&full).map_err(|e| format!("{path}: {e}"))?;
    let (mode, mtime) = (mode(&m), mtime_ns(&m));
    let mut first = true;
    loop {
        let mut got = 0;
        while got < CHUNK {
            match f.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) => return Err(format!("{path}: {e}")),
            }
        }
        let end = got < CHUNK;
        if got > 0 || first || end {
            let c = Chunk { path: path.into(), data: yard_core::serve::b64(&buf[..got]), end, mode, mtime, ..Default::default() };
            if !send(c) {
                return Err(gone());
            }
        }
        first = false;
        if end {
            return Ok(1);
        }
    }
}

/// Removes the stages nobody needs: collected or never run a day on, ended
/// and never collected a week on. A stage some `last` link leads to stays,
/// for the next tree from there to link against.
///
/// One link sweeps at a time. Each stage moves to `<work>/gone` whole before
/// it is deleted, so one whose link ended halfway is finished by the next.
fn sweep(work: &Path, docker: &[String]) {
    let Ok(lock) = std::fs::File::create(work.join("sweep.lock")) else { return };
    if lock.try_lock().is_err() {
        return;
    }
    let trash = work.join("gone");
    let now = std::time::SystemTime::now();
    let age = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|m| now.duration_since(m).ok()).map(|a| a.as_secs());
    let mut kept = BTreeSet::<String>::new();
    for e in std::fs::read_dir(work.join("last")).into_iter().flatten().flatten() {
        let Ok(to) = std::fs::read_link(e.path()) else { continue };
        match to.file_name() {
            Some(n) if age(&e.path()).is_some_and(|a| a <= LAST_KEPT) => {
                kept.insert(n.to_string_lossy().to_string());
            }
            _ => {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    for e in std::fs::read_dir(work.join("runs")).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if kept.contains(&name) {
            continue;
        }
        let d = e.path();
        let Some(age) = age(&d) else { continue };
        let ran = std::fs::read_to_string(d.join("run")).ok().map(|r| r.trim().to_string());
        let done = d.join("collected").exists() || (ran.is_none() && !d.join("held").exists());
        let gone = (age > DAY && done) || (age > 7 * DAY && ran.as_deref().is_none_or(|r| !running(docker, r)));
        if gone && std::fs::create_dir_all(&trash).is_ok() {
            let _ = std::fs::rename(&d, trash.join(&name));
        }
    }
    let _ = std::fs::remove_dir_all(&trash);
}

/// Whether a run's container is still going.
fn running(docker: &[String], run: &str) -> bool {
    let Some((prog, args)) = docker.split_first() else { return false };
    std::process::Command::new(prog)
        .args(args)
        .args(["inspect", "-f", "{{.State.Running}}", &format!("yard-{run}")])
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
}

fn rand() -> u32 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    t ^ std::process::id().rotate_left(16)
}

fn touch(p: &Path) {
    let _ = std::fs::File::open(p).and_then(|f| f.set_modified(std::time::SystemTime::now()));
}

pub fn mtime_ns(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
pub fn mode(m: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o7777
}

/// Windows has no permission bits: a file reads as one anybody may read.
#[cfg(not(unix))]
pub fn mode(_m: &std::fs::Metadata) -> u32 {
    0o644
}

#[cfg(unix)]
fn set_mode(f: &std::fs::File, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = f.set_permissions(std::fs::Permissions::from_mode(mode & 0o777));
}

#[cfg(not(unix))]
fn set_mode(_f: &std::fs::File, _mode: u32) {}

/// A new file, never through a link at its name.
fn create(p: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    o.open(p)
}

#[cfg(unix)]
pub fn symlink(target: &str, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

/// Windows makes links only with a privilege most users lack.
#[cfg(not(unix))]
pub fn symlink(_target: &str, _at: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("symbolic links are not made on Windows"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use yard_core::serve::b64;

    fn serve(work: &Path) -> ServeConfig {
        toml::from_str(&format!("work = \"{}\"\ndocker = [\"false\"]\n", work.display())).unwrap()
    }

    fn entry(path: &str, body: &str, mtime: i64) -> FileEntry {
        FileEntry { path: path.into(), size: body.len() as u64, mtime, mode: 0o644, link: None }
    }

    /// A stage nobody has touched for `days`, with these marks in it.
    fn old_stage(work: &Path, name: &str, days: u64, marks: &[(&str, &str)]) -> PathBuf {
        let d = work.join("runs").join(name);
        std::fs::create_dir_all(d.join("src")).unwrap();
        for (f, text) in marks {
            std::fs::write(d.join(f), text).unwrap();
        }
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(days * DAY + 60);
        std::fs::File::open(&d).unwrap().set_modified(t).unwrap();
        d
    }

    #[test]
    fn a_sweep_takes_what_nobody_needs() {
        let d = std::env::temp_dir().join(format!("yard-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let docker = ["false".to_string()];
        let done = [("run", "1"), ("held", ""), ("collected", "")];
        let collected = old_stage(&d, "1-a", 1, &done);
        let never_ran = old_stage(&d, "1-b", 1, &[]);
        let waiting = old_stage(&d, "1-c", 1, &[("run", "2"), ("held", "")]);
        let last = old_stage(&d, "1-d", 9, &done);
        let fresh = old_stage(&d, "1-e", 0, &done);
        std::fs::create_dir_all(d.join("last")).unwrap();
        symlink("../runs/1-d", &d.join("last/key")).unwrap();
        // One an earlier sweep did not finish.
        std::fs::create_dir_all(d.join("gone/0-z/src")).unwrap();

        // While another link sweeps, this one leaves it alone.
        let lock = std::fs::File::create(d.join("sweep.lock")).unwrap();
        lock.lock().unwrap();
        sweep(&d, &docker);
        assert!(collected.exists() && d.join("gone/0-z").exists());
        // Unlock, not just drop: a child another test forks meanwhile shares
        // this lock's file description until it execs, and would hold it.
        lock.unlock().unwrap();
        drop(lock);

        sweep(&d, &docker);
        assert!(!collected.exists() && !never_ran.exists() && !d.join("gone").exists());
        assert!(waiting.exists() && last.exists() && fresh.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_stage_does_not_wait_for_the_sweep() {
        let d = std::env::temp_dir().join(format!("yard-slow-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // Asking whether this one still runs takes a while.
        old_stage(&d, "1-a", 9, &[("run", "1")]);
        let mut cfg = serve(&d);
        cfg.docker = vec!["sh".into(), "-c".into(), "sleep 5".into()];
        let t = std::time::Instant::now();
        Stager::new(cfg).stage("key", vec![entry("src/a", "a", 1)]).unwrap();
        assert!(t.elapsed().as_secs() < 4, "opened after {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_stage_takes_what_changed_and_links_the_rest() {
        let d = std::env::temp_dir().join(format!("yard-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut s = Stager::new(serve(&d));
        let files = vec![entry("src/a.txt", "aaa", 1_000), entry("src/sub/b.txt", "bb", 2_000), entry("also/db/x", "x", 3_000)];
        let (st, want) = s.stage("key1", files.clone()).unwrap();
        assert_eq!(want, [0, 1, 2]);
        s.put(&st, "src/a.txt", &b64(b"aa"), false);
        s.put(&st, "src/a.txt", &b64(b"a"), true);
        s.put(&st, "src/sub/b.txt", &b64(b"bb"), true);
        assert!(s.staged(&st).unwrap_err().contains("1 files never came"));
        let (st, _) = s.stage("key1", files.clone()).unwrap();
        for (p, b) in [("src/a.txt", "aaa"), ("src/sub/b.txt", "bb"), ("also/db/x", "x")] {
            s.put(&st, p, &b64(b.as_bytes()), true);
        }
        s.staged(&st).unwrap();
        let run = d.join("runs").join(&st);
        assert_eq!(std::fs::read_to_string(run.join("src/a.txt")).unwrap(), "aaa");
        assert_eq!(mtime_ns(&std::fs::metadata(run.join("src/sub/b.txt")).unwrap()), 2_000);

        // The next tree from there sends only what changed.
        let mut next = files.clone();
        next[1] = entry("src/sub/b.txt", "bbb", 2_500);
        next.push(FileEntry { path: "src/ln".into(), link: Some("a.txt".into()), ..Default::default() });
        let (st2, want) = s.stage("key1", next).unwrap();
        assert_eq!(want, [1]);
        s.put(&st2, "src/sub/b.txt", &b64(b"bbb"), true);
        s.staged(&st2).unwrap();
        let run2 = d.join("runs").join(&st2);
        assert_eq!(std::fs::read_to_string(run2.join("src/ln")).unwrap(), "aaa");
        assert_eq!(std::fs::read_to_string(run2.join("src/sub/b.txt")).unwrap(), "bbb");

        // Nothing leaves the stage: no climbing out, no writing through a link.
        assert!(s.stage("key1", vec![entry("src/../x", "", 0)]).is_err());
        assert!(s.stage("key1", vec![entry("other/x", "", 0)]).is_err());
        let evil = vec![FileEntry { path: "src/out".into(), link: Some("/tmp".into()), ..Default::default() }, entry("src/out/x", "x", 0)];
        assert!(s.stage("key2", evil).unwrap_err().contains("is not a folder"));
        let (st3, _) = s.stage("key3", vec![entry("src/w.txt", "w", 0)]).unwrap();
        s.put(&st3, "src/elsewhere.txt", &b64(b"w"), true);
        assert!(s.staged(&st3).unwrap_err().contains("not asked for"));

        // Outputs come back, files, links and empty folders.
        std::fs::create_dir_all(run2.join("src/sub/out/empty")).unwrap();
        std::fs::write(run2.join("src/sub/out/r.txt"), vec![7u8; CHUNK + 5]).unwrap();
        let mut got = vec![];
        let n = s.collect(&st2, "sub", &["out".into(), "missing".into()], &mut |c| {
            got.push(c);
            true
        });
        assert_eq!(n, Ok("1 files".into()));
        let paths: Vec<(&str, bool)> = got.iter().map(|c| (c.path.as_str(), c.end)).collect();
        assert_eq!(paths, [("out/empty", true), ("out/r.txt", false), ("out/r.txt", true)]);
        // A name that does not travel is left out, and the rest comes back.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            for n in [&b"a\xe9.txt"[..], b"a\\b.txt"] {
                std::fs::write(run2.join("src/sub/out").join(std::ffi::OsStr::from_bytes(n)), "x").unwrap();
            }
            let mut n = 0;
            let how = s.collect(&st2, "sub", &["out".into()], &mut |c| {
                n += usize::from(c.path == "out/r.txt" && c.end);
                true
            });
            assert!(how.as_ref().is_ok_and(|h| h.starts_with(LEFT_OUT) && h.contains("a\\b.txt")) && n == 1, "{how:?}");
        }
        assert!(s.collect(&st2, "..", &["out".into()], &mut |_| true).is_err());
        s.release(&st2).unwrap();
        assert!(run2.join("collected").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
