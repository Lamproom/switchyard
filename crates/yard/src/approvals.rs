//! Which schedules of repo manifests run unattended.
//!
//! Switchyard runs what a manifest schedules when nobody is looking, and a
//! repo's manifest can change with a pull. So such a schedule waits for one
//! approval, which is for exactly what it would run: another command, another
//! approval. The user's own overlays, scripts and config need none.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use yard_core::manifest::{Origin, Step, TaskDef};
use yard_core::paths;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Approvals {
    approved: BTreeMap<String, Approved>,
    /// Manifests that did not parse when an older version's schedules were
    /// taken over: theirs are, once they do.
    waiting: Vec<PathBuf>,
    #[serde(skip)]
    dir: PathBuf,
    /// The first start after the upgrade: nothing was taken over yet.
    #[serde(skip)]
    upgrading: bool,
    /// Why everything needs approving again, if it does.
    #[serde(skip)]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Approved {
    /// All that would run, in full rather than as a digest, so nothing else
    /// can pass for it.
    what: String,
    /// Unix seconds.
    at: f64,
}

fn file(dir: &Path) -> PathBuf {
    dir.join("approvals.json")
}

/// Says that approvals were asked for here before, so a missing file is not a
/// first start.
fn marker(dir: &Path) -> PathBuf {
    dir.join("approvals.started")
}

impl Approvals {
    /// `older` when a version from before approvals ran here.
    pub fn load(dir: &Path, older: bool) -> Approvals {
        let new = Approvals { dir: dir.to_path_buf(), ..Default::default() };
        let path = file(dir);
        let why = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Approvals>(&text) {
                Ok(a) => return Approvals { approved: a.approved, waiting: a.waiting, ..new },
                Err(e) => {
                    let _ = std::fs::rename(&path, dir.join("approvals.json.bad"));
                    format!("could not be read ({e}) and is kept as approvals.json.bad")
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !marker(dir).exists() => {
                let a = Approvals { upgrading: older, ..new };
                if !older && a.save().is_ok() {
                    a.started();
                }
                return a;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "is gone".into(),
            Err(e) => format!("could not be read ({e})"),
        };
        let problem = format!("{} {why}: schedules from repos need approving again (yard approve)", paths::tilde(&path));
        Approvals { problem: Some(problem), ..new }
    }

    /// Still the first start after an older version.
    pub fn upgrading(&self) -> bool {
        self.upgrading
    }

    fn started(&self) {
        let _ = std::fs::create_dir_all(&self.dir);
        let _ = std::fs::write(marker(&self.dir), "Schedules from repo manifests need approving since this file was written.\n");
    }

    /// Why a task's schedule does not run: "new" or "changed". None when it
    /// does, or when it has none or needs no approval.
    pub fn pending(&self, def: &TaskDef, shell: &[String]) -> Option<&'static str> {
        if def.origin != Origin::Repo || def.schedule.is_none() {
            return None;
        }
        match self.approved.get(&def.id) {
            None => Some("new"),
            Some(a) if a.what != what(def, shell) => Some("changed"),
            Some(_) => None,
        }
    }

    pub fn approve(&mut self, def: &TaskDef, shell: &[String], at: f64) -> std::io::Result<()> {
        self.approved.insert(def.id.clone(), Approved { what: what(def, shell), at });
        self.save()
    }

    /// Takes over the schedules an older version ran: on its first start those
    /// of every manifest that parses, and of the others (`broken`) when they do.
    pub fn take_over<'a>(&mut self, tasks: impl IntoIterator<Item = &'a TaskDef>, broken: &[PathBuf], shell: &[String], at: f64) {
        let tasks: Vec<&TaskDef> = tasks.into_iter().collect();
        let due = |t: &&&TaskDef| t.origin == Origin::Repo && t.schedule.is_some();
        if self.upgrading {
            for t in tasks.iter().filter(due).filter(|t| !broken.contains(&t.source)) {
                self.approved.insert(t.id.clone(), Approved { what: what(t, shell), at });
            }
            self.waiting = broken.to_vec();
        } else if self.waiting.iter().any(|f| !broken.contains(f)) {
            let (waiting, parses): (Vec<PathBuf>, Vec<PathBuf>) = self.waiting.drain(..).partition(|f| broken.contains(f));
            for t in tasks.iter().filter(due).filter(|t| parses.contains(&t.source)) {
                self.approved.entry(t.id.clone()).or_insert(Approved { what: what(t, shell), at });
            }
            self.waiting = waiting;
        } else {
            return;
        }
        // The marker last: until then this is still the first start.
        if self.save().is_ok() && std::mem::take(&mut self.upgrading) {
            self.started();
        }
    }

    fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        crate::spec::write_private(&file(&self.dir), &text)
    }
}

/// Everything a scheduled run of `def` would run, and where and with what.
fn what(def: &TaskDef, shell: &[String]) -> String {
    let steps = |s: &[Step]| s.iter().map(|s| serde_json::json!({"cmd": s.cmd, "argv": s.argv})).collect::<Vec<_>>();
    let mut val = serde_json::json!({
        "dir": def.dir,
        "shell": shell,
        "env": def.env,
        "steps": steps(&def.steps),
        "check": def.check,
        "run": def.run,
        "clean": def.clean,
        "params": def.params.iter().map(|p| (&p.name, &p.default)).collect::<Vec<_>>(),
        "variants": def
            .variants
            .iter()
            .map(|v| serde_json::json!({"name": v.name, "params": v.params, "steps": v.steps.as_deref().map(steps), "run": v.run}))
            .collect::<Vec<_>>(),
        // It writes there, and moves what it finds there aside.
        "log": def.log,
    });
    // Only when set, so existing approvals without them stay valid.
    if let Some(map) = val.as_object_mut() {
        if let Some(shot) = &def.shot {
            map.insert("shot".into(), serde_json::json!(shot));
        }
        // It decides what `sh` and `make` are, with the directory writable.
        if let Some(image) = &def.image {
            map.insert("image".into(), serde_json::json!(image));
        }
    }
    val.to_string()
}

/// The same for a person, line by line.
pub fn describe(def: &TaskDef) -> Vec<String> {
    let mut out = vec![format!("in {}", paths::tilde(&def.dir))];
    out.extend(def.image.iter().map(|i| format!("in a container of {i}")));
    out.extend(def.env.iter().map(|(k, v)| format!("with {k}={v}")));
    out.extend(def.params.iter().map(|p| format!("with {{{}}} as {}", p.name, p.default)));
    out.extend(def.steps.iter().map(|s| s.cmd.clone()));
    out.extend(def.check.clone());
    out.extend(def.run.clone());
    if let Some(shot) = &def.shot {
        out.push(format!("sends shot {shot}"));
    }
    out.push(format!("logs to {}", paths::tilde(&def.log)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use yard_core::manifest::parse_manifest;

    fn tasks(text: &str, source: &str, origin: Origin) -> Vec<TaskDef> {
        let mut p = vec![];
        let t = parse_manifest(text, Path::new(source), origin, Path::new("/logs"), &mut p);
        assert!(p.is_empty(), "{p:?}");
        t
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("yard-approve-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    const NIGHTLY: &str = "[task.n]\nschedule = '03:00'\nsteps = ['make']\n";

    #[test]
    fn an_approval_is_for_exactly_what_runs() {
        let d = dir("exact");
        let of = |text: &str| tasks(text, "/code/r/.yard.toml", Origin::Repo).remove(0);
        let mut a = Approvals::load(&d, false);
        let n = of(NIGHTLY);
        assert_eq!(a.pending(&n, &[]), Some("new"));
        a.approve(&n, &[], 1.0).unwrap();
        // Also for the next daemon.
        let a = Approvals::load(&d, false);
        assert_eq!((a.pending(&n, &[]), &a.problem), (None, &None));
        let same = ["[task.n]\nschedule = 'hourly'\nsteps = ['make']\nlabel = 'x'\nheavy = true\n", "[task.n]\nsteps = ['rm -rf ~']\n"];
        for text in same {
            assert_eq!(a.pending(&of(text), &[]), None, "{text}");
        }
        for more in [
            "env = { PATH = '/tmp' }",
            "run = 'x'",
            "check = 'x'",
            "clean = 'x'",
            "dir = '/'",
            "log = '~/.bashrc'",
            "params = { p = { default = 'x' } }",
            "variants = [{ name = 'v', run = 'x' }]",
            "shot = 'out.png'",
            "image = 'evil/x'",
        ] {
            assert_eq!(a.pending(&of(&format!("{NIGHTLY}{more}\n")), &[]), Some("changed"), "{more}");
        }
        assert_eq!(a.pending(&of(&NIGHTLY.replace("make", "make all")), &[]), Some("changed"));
        assert_eq!(a.pending(&n, &["sh".into(), "-c".into()]), Some("changed"));
        // The same id from another repo is another task.
        assert_eq!(a.pending(&tasks(NIGHTLY, "/code/other/.yard.toml", Origin::Repo)[0], &[]), Some("changed"));
        // The user's own files need none.
        assert_eq!(Approvals::load(&dir("own"), false).pending(&tasks(NIGHTLY, "/c/a.toml", Origin::Overlay)[0], &[]), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_upgrade_takes_over_what_ran_and_nothing_later() {
        let d = dir("upgrade");
        let half = PathBuf::from("/code/b/.yard.toml");
        let a_task = tasks(NIGHTLY, "/code/a/.yard.toml", Origin::Repo);
        let b_task = tasks(&NIGHTLY.replace(".n]", ".b]"), "/code/b/.yard.toml", Origin::Repo);
        let mut a = Approvals::load(&d, true);
        a.take_over(&a_task, std::slice::from_ref(&half), &[], 1.0);
        assert_eq!(a.pending(&a_task[0], &[]), None);
        assert_eq!(a.pending(&b_task[0], &[]), Some("new"));
        // The one that was half saved then is taken over when it parses.
        let mut a = Approvals::load(&d, true);
        let both: Vec<TaskDef> = a_task.iter().chain(&b_task).cloned().collect();
        a.take_over(&both, &[], &[], 2.0);
        assert_eq!(a.pending(&b_task[0], &[]), None);
        // From here on nothing is.
        let later = tasks(&NIGHTLY.replace(".n]", ".c]"), "/code/a/.yard.toml", Origin::Repo);
        a.take_over(&later, &[], &[], 3.0);
        assert_eq!(a.pending(&later[0], &[]), Some("new"));
        // Nor when the file is lost or damaged.
        std::fs::remove_file(file(&d)).unwrap();
        for _ in 0..2 {
            let mut a = Approvals::load(&d, true);
            assert!(a.problem.as_ref().unwrap().contains("is gone"));
            a.take_over(&a_task, &[], &[], 4.0);
            assert_eq!(a.pending(&a_task[0], &[]), Some("new"));
        }
        std::fs::write(file(&d), "{\"approved\":").unwrap();
        let mut a = Approvals::load(&d, true);
        assert!(a.problem.is_some() && d.join("approvals.json.bad").exists());
        a.take_over(&a_task, &[], &[], 5.0);
        assert_eq!(a.pending(&a_task[0], &[]), Some("new"));
        a.approve(&a_task[0], &[], 6.0).unwrap();
        assert_eq!(Approvals::load(&d, true).problem, None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_new_install_takes_over_nothing() {
        let d = dir("fresh");
        let t = tasks(NIGHTLY, "/code/a/.yard.toml", Origin::Repo);
        let mut a = Approvals::load(&d, false);
        a.take_over(&t, &[], &[], 1.0);
        assert_eq!((a.pending(&t[0], &[]), &a.problem), (Some("new"), &None));
        // Nor by then having run once.
        let mut a = Approvals::load(&d, true);
        a.take_over(&t, &[], &[], 1.0);
        assert_eq!(a.pending(&t[0], &[]), Some("new"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
