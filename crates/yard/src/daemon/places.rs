//! The main line's lanes on places: where an exec may run, which lane a job
//! takes, what is known of each place, and what a runner gets to run a job
//! there. See "Places" in docs/design.md.

use super::*;
use crate::remote::{self, Load, Probe};
use crate::spec::RemoteSpec;
use yard_core::config::{PlaceConfig, HERE};
use yard_core::manifest::{Placement, Remote};
use yard_core::model::{JobMem, PlaceView};

/// How long a place that could not be reached is skipped.
const DOWN_SECS: f64 = 60.0;
/// How often a place with jobs is asked how busy they are.
const POLL_EVERY: Duration = Duration::from_secs(5);
/// Polls in a row a place that is up may miss and stay up. One blip (broker
/// answering EOF, a dropped ssh) benched hoarfrost for a minute while its
/// next poll, 5 s on, would have worked; a place that is really gone misses
/// the next one too and goes down then.
const MISSES_FORGIVEN: u8 = 1;
/// How long a runner asked to stop its run on a place has before its unit is
/// stopped (`docker stop` waits 10 seconds, then the output comes back).
const STOP_GRACE: Duration = Duration::from_secs(90);

/// Where an exec came from, worked out off the event loop: its repository and
/// that repository's `[remote]` table.
pub struct ExecFrom {
    pub repo: String,
    pub root: Option<PathBuf>,
    pub remote: Result<Option<Remote>, String>,
}

impl ExecFrom {
    pub fn of(dir: &Path) -> ExecFrom {
        let root = sys::git_root(dir);
        let repo = match &root {
            Some(r) => sys::repo_name(r),
            None => dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "root".into()),
        };
        let remote = match &root {
            Some(r) => manifest::read_remote(r),
            None => Ok(None),
        };
        ExecFrom { repo, root, remote }
    }
}

/// What is known of a place.
#[derive(Default)]
pub struct PlaceState {
    check: Check,
    /// When `check` was learned.
    since: f64,
    /// A probe or a poll is on its way.
    busy: bool,
    polled: Option<Instant>,
    /// Cores and memory per run, from its last `docker stats`.
    usage: BTreeMap<u64, (f32, u64)>,
    /// When it was down within the last hour, for the boards' timelines.
    downs: Vec<(f64, f64)>,
    /// Polls missed in a row since it was last reached.
    missed: u8,
}

/// Whether a missed poll leaves a place up: only one that is up, and only
/// for its first `MISSES_FORGIVEN` misses in a row.
fn forgive(check: &Check, missed: u8) -> bool {
    matches!(check, Check::Up(_)) && missed <= MISSES_FORGIVEN
}

/// How many down stretches a place remembers.
const DOWNS_KEPT: usize = 12;

/// Notes a place found down at `t` and skipped until `until`: the stretch
/// it is in goes on when it was down a minute ago too, else a new one starts.
fn note_down(downs: &mut Vec<(f64, f64)>, t: f64, until: f64) {
    match downs.last_mut() {
        Some(last) if last.1 >= t - DOWN_SECS => last.1 = last.1.max(until),
        _ => downs.push((t, until)),
    }
    downs.retain(|d| d.1 >= t - yard_core::line::WINDOW_SECS);
    let extra = downs.len().saturating_sub(DOWNS_KEPT);
    downs.drain(..extra);
}

/// Ends the stretch a place was down in when it is reached at `t`.
fn note_up(downs: &mut [(f64, f64)], t: f64) {
    if let Some(last) = downs.last_mut().filter(|d| d.1 > t) {
        last.1 = t.max(last.0);
    }
}

#[derive(Default, Clone)]
enum Check {
    /// Not reached since the daemon started, or long enough since it was down.
    #[default]
    Unknown,
    Checking,
    Up(Probe),
    Down {
        reason: String,
        until: f64,
    },
}

/// Whether a lane can take a job now.
pub enum Room {
    Go,
    Full,
    /// Here, with nothing on it, but short of memory.
    Memory(String),
    Down(String),
    /// Being reached: the job waits rather than pass it over.
    Checking,
}

/// What the main line does with a job.
pub enum Pick {
    /// Start it on this lane, saying where and why.
    Go(String, Option<String>),
    /// Wait; with why, when it is memory, and what each lane said for the
    /// boards ("hoarfrost full", "rime down (no_grant: KEY)").
    Wait(Option<String>, Vec<String>),
    /// None of its lanes can be used.
    Nowhere(String),
}

/// What a place offers its jobs together: what the config says, or half of
/// what its Docker has.
fn capacity(p: &PlaceConfig, probe: &Probe) -> (f32, u64) {
    (p.cores.unwrap_or((probe.cpus / 2.0).max(1.0)), p.mem_bytes().unwrap_or(probe.mem / 2))
}

impl Daemon {
    pub(super) fn reload_places(&mut self) {
        let (ok, why) = self.cfg.usable_places();
        let file = paths::tilde(&paths::config_file());
        self.problems.extend(why.into_iter().map(|message| Problem { file: file.clone(), message }));
        // A place whose config changed is reached again.
        for p in &ok {
            if self.places.iter().find(|o| o.name == p.name).is_some_and(|o| o != p) {
                self.pstate.remove(&p.name);
            }
        }
        self.pstate.retain(|k, _| ok.iter().any(|p| &p.name == k));
        self.places = ok;
    }

    /// Where an exec may run: None for here as always; the lanes it may take
    /// when its repo has a `[remote]` table, or `--on` names a place. An
    /// `unattended` exec (inside a scheduled run) only takes places marked
    /// `unattended`: the rest are reached with a person's grant.
    pub(super) fn placement(&self, from: &ExecFrom, dir: &Path, on: Option<&str>, unattended: bool) -> Result<Option<Placement>, String> {
        let file =
            || from.root.as_ref().map(|r| paths::tilde(&r.join(manifest::MANIFEST_NAME))).unwrap_or_else(|| manifest::MANIFEST_NAME.into());
        let remote = match (&from.remote, on) {
            (_, Some(HERE)) => return Ok(None),
            (Err(e), Some(_)) => return Err(e.clone()),
            (Err(e), None) if !self.places.is_empty() => return Err(format!("{e} (fix it, or run it with --here)")),
            (Ok(Some(r)), _) if !self.places.is_empty() || on.is_some() => r.clone(),
            (Ok(None), Some(name)) => {
                let at = if from.root.is_some() { file() } else { format!("{} is not in a git repository, so", paths::tilde(dir)) };
                return Err(format!("--on {name}: {at} has no [remote] table to say what the job runs in"));
            }
            // No places, or a repo that did not opt in: here, as always.
            _ => return Ok(None),
        };
        let root = from.root.clone().unwrap_or_else(|| dir.to_path_buf());
        let names: Vec<String> = match on {
            Some(n) if self.places.iter().any(|p| p.name == n) => vec![n.to_string()],
            Some(n) => {
                let known: Vec<&str> = self.places.iter().map(|p| p.name.as_str()).collect();
                let known = if known.is_empty() { "none in the config".to_string() } else { known.join(", ") };
                return Err(format!("--on {n}: no such place ({known})"));
            }
            None => remote.places.clone().unwrap_or_else(|| self.places.iter().map(|p| p.name.clone()).collect()),
        };
        let (mut lanes, mut skipped) = (vec![], vec![]);
        for n in names {
            if lanes.contains(&n) {
                continue;
            }
            if n == HERE {
                match remote.volumes.iter().find(|v| !self.cfg.here.volumes.contains_key(*v)) {
                    Some(v) => skipped.push(format!("here: no volume {v} in [here]")),
                    None => lanes.push(n),
                }
                continue;
            }
            let Some(p) = self.places.iter().find(|p| p.name == n) else {
                skipped.push(format!("{n}: no such place"));
                continue;
            };
            if unattended && !p.unattended {
                skipped.push(format!("{n} needs an attended key: scheduled work may not use it"));
            } else if let Some(v) = remote.volumes.iter().find(|v| !p.volumes.contains_key(*v)) {
                skipped.push(format!("{n}: no volume {v}"));
            } else if remote.gpu && p.gpu.is_none() {
                skipped.push(format!("{n}: no gpu"));
            } else {
                lanes.push(n);
            }
        }
        if lanes.is_empty() {
            return Err(format!("nowhere to run it: {}", skipped.join("; ")));
        }
        if lanes.iter().any(|l| l != HERE) && !root.join(&remote.image).is_file() {
            return Err(format!("{}: [remote] image {} is not there", file(), remote.image));
        }
        Ok(Some(Placement { lanes, remote, root, skipped }))
    }

    /// The first of a job's lanes with room. One a job ahead waits for is
    /// held; a place being reached makes it wait rather than pass it over.
    /// A lane found full (not held) is noted in `full`, for the boards.
    pub(super) fn pick_lane(&mut self, def: &TaskDef, lanes: &[String], held: &std::collections::HashSet<String>) -> Pick {
        let mut said: Vec<String> = def.place.as_ref().map(|p| p.skipped.clone()).unwrap_or_default();
        let (mut usable, mut memory) = (false, None);
        let mut seen: Vec<String> = vec![];
        for lane in lanes {
            let held = held.contains(lane);
            let room = if held {
                Room::Full
            } else if lane == HERE {
                self.here_room(def)
            } else {
                self.place_room(lane, def)
            };
            seen.push(match &room {
                Room::Go => format!("{lane} free"),
                Room::Full if held => format!("{lane} held for a job ahead"),
                Room::Full => {
                    self.full.insert(lane.clone());
                    format!("{lane} full")
                }
                Room::Memory(m) => format!("{lane} {m}"),
                Room::Down(why) => format!("{lane} down ({why})"),
                Room::Checking => format!("{lane} being reached"),
            });
            match room {
                Room::Go => {
                    let to = if lane == HERE { "running here".to_string() } else { format!("running on {lane}") };
                    let note = def.place.is_some().then(|| if said.is_empty() { to.clone() } else { format!("{}, {to}", said.join(", ")) });
                    return Pick::Go(lane.clone(), note);
                }
                Room::Full => {
                    usable = true;
                    if lane != HERE {
                        said.push(format!("{lane} full"));
                    }
                }
                Room::Memory(m) => {
                    usable = true;
                    memory = Some(m);
                }
                Room::Down(why) => said.push(format!("{lane} down ({why})")),
                Room::Checking => return Pick::Wait(None, seen),
            }
        }
        if usable {
            Pick::Wait(memory, seen)
        } else {
            Pick::Nowhere(said.join(", "))
        }
    }

    /// Whether a place can take `head` now, by the line's own rules: under
    /// its `max_jobs`, every job there judged, their cores (from `docker
    /// stats`) and memory with the head's under what it offers.
    fn place_room(&mut self, name: &str, head: &TaskDef) -> Room {
        let Some(cfg) = self.places.iter().find(|p| p.name == name).cloned() else {
            return Room::Down("not in the config".into());
        };
        let probe = match self.pstate.get(name).map(|s| s.check.clone()).unwrap_or_default() {
            Check::Up(p) => p,
            Check::Checking => return Room::Checking,
            Check::Down { reason, until } if now() < until => return Room::Down(reason),
            _ => {
                self.check_place(&cfg);
                return Room::Checking;
            }
        };
        let jobs = self.lanes.get(name).cloned().unwrap_or_default();
        if jobs.len() >= cfg.max_jobs.max(1) {
            return Room::Full;
        }
        if jobs.is_empty() {
            return Room::Go;
        }
        let (cores, mem) = capacity(&cfg, &probe);
        let mut load = 0.0;
        for j in &jobs {
            match self.line_load(j) {
                Some(l) => load += l,
                None => return Room::Full,
            }
        }
        if load + self.history.busiest(&self.stats_of(&head.id)).unwrap_or(0.0) > cores {
            return Room::Full;
        }
        // Each job counts at what it may come to use, which is never past
        // its cap: the head at its whole request.
        let used: u64 = jobs.iter().map(|j| self.line_mem(j).0).sum();
        let cap = self.mem_ask(head).0.min(mem);
        if used.saturating_add(cap) > mem {
            return Room::Full;
        }
        Room::Go
    }

    /// Reaches a place, off the event loop.
    fn check_place(&mut self, cfg: &PlaceConfig) {
        let st = self.pstate.entry(cfg.name.clone()).or_default();
        if st.busy {
            return;
        }
        st.busy = true;
        st.check = Check::Checking;
        self.dirty = true;
        let (tx, cfg, owner) = (self.tx.clone(), cfg.clone(), self.owner.clone());
        std::thread::spawn(move || {
            let r = remote::probe(&cfg, &owner);
            let _ = tx.send(Msg::PlaceChecked(cfg.name.clone(), r));
        });
    }

    pub(super) fn place_checked(&mut self, name: &str, r: Result<Probe, String>) {
        let Some(st) = self.pstate.get_mut(name) else { return };
        st.busy = false;
        st.since = now();
        match r {
            Ok(p) => {
                let orphans = p.containers.clone();
                st.check = Check::Up(p);
                note_up(&mut st.downs, st.since);
                self.sweep(name, &orphans);
            }
            Err(why) => {
                eprintln!("switchyard: place {name} is down: {why}");
                st.check = Check::Down { reason: why, until: st.since + DOWN_SECS };
                note_down(&mut st.downs, st.since, st.since + DOWN_SECS);
            }
        }
        self.dirty = true;
        self.schedule();
    }

    pub(super) fn place_load(&mut self, name: &str, r: Result<Load, String>) {
        let Some(st) = self.pstate.get_mut(name) else { return };
        st.busy = false;
        st.polled = Some(Instant::now());
        match r {
            Ok(load) => {
                st.missed = 0;
                st.usage = load.runs;
                self.sweep(name, &load.containers);
            }
            Err(why) => {
                st.missed = st.missed.saturating_add(1);
                if forgive(&st.check, st.missed) {
                    eprintln!("switchyard: place {name} missed a poll, still up: {why}");
                } else {
                    self.mark_down(name, &why);
                }
            }
        }
        self.dirty = true;
    }

    /// Removes this daemon's containers on a place that no run of it knows:
    /// left by a runner that died, or that could not remove its own.
    fn sweep(&mut self, name: &str, containers: &[(String, String)]) {
        let gone: Vec<String> = containers
            .iter()
            .filter(|(c, _)| remote::run_of(c).is_none_or(|run| !self.runs.contains_key(&run)))
            .map(|(c, _)| c.clone())
            .collect();
        let Some(cfg) = self.places.iter().find(|p| p.name == name).cloned() else { return };
        if !gone.is_empty() {
            eprintln!("switchyard: removing {} from {name}: no run follows them", gone.join(", "));
            std::thread::spawn(move || remote::remove(&cfg, &gone));
        }
    }

    /// A place could not be reached: it is skipped for a minute.
    pub(super) fn mark_down(&mut self, name: &str, why: &str) {
        eprintln!("switchyard: place {name} is down: {why}");
        let st = self.pstate.entry(name.to_string()).or_default();
        st.since = now();
        st.missed = 0;
        st.check = Check::Down { reason: why.to_string(), until: st.since + DOWN_SECS };
        note_down(&mut st.downs, st.since, st.since + DOWN_SECS);
        self.dirty = true;
    }

    /// A run whose place could not be reached before anything of it ran goes
    /// back to the head of the queue, for the next lane.
    pub(super) fn requeue(&mut self, rec: RunRec, place: &str, why: &str) {
        let task = rec.task.clone();
        self.release_mainline(&task);
        self.cleanup_run(rec.id);
        let r = self.rt(&task);
        let m = r.meta.take().unwrap_or_default();
        r.clear_live();
        let mut tried = m.tried.clone();
        tried.push(format!("{place} down ({why})"));
        r.requested = Some(m.requested);
        r.set(Phase::Queued);
        r.note = Some(format!("{place} down ({why})"));
        r.pending = Some(Pending {
            run: Some(rec.id),
            followed: m.followed,
            scheduled: m.scheduled,
            params: m.params,
            variant: m.variant,
            tried,
            ..Default::default()
        });
        self.queue.push_front(task);
        self.queue_dirty = true;
    }

    /// A queued job none of whose lanes can be used ends here, and says why.
    pub(super) fn nowhere(&mut self, id: &str, why: String) {
        let pending = self.rt(id).pending.take();
        self.rt(id).requested = None;
        self.rest(id);
        if let Some(run) = pending.and_then(|p| p.run) {
            let end = RunEnd { outcome: Outcome::Failed, code: -1, message: Some(format!("nowhere to run it: {why}")), log: None };
            self.end_run(run, id, String::new(), end);
        }
        self.drop_exec(id);
        self.dirty = true;
    }

    /// Why a job waits, for whoever follows it.
    pub(super) fn queued_why(&self, id: &str) -> String {
        if let Some(pl) = self.def(id).and_then(|d| d.place.as_ref()) {
            let wait = format!("queued for {}", pl.lanes.join(", "));
            return match self.rt.get(id).and_then(|r| r.note.clone()) {
                Some(n) => format!("{n}; {wait}"),
                None => wait,
            };
        }
        match self.mainline.first() {
            Some(cur) => format!("queued on the main line behind {cur}"),
            None => "queued on the main line".into(),
        }
    }

    /// Asks each place with jobs how busy they are, and stops the units of
    /// runners that did not stop their run when asked.
    pub(super) fn tick_places(&mut self) {
        let late: Vec<Handle> = self
            .runs
            .values_mut()
            .filter(|r| r.stop_asked.is_some_and(|t| t.elapsed() > STOP_GRACE))
            .map(|r| {
                r.stop_asked = None;
                r.handle.clone()
            })
            .collect();
        for h in late {
            self.sup.stop(&h);
        }
        for p in self.places.clone() {
            if self.lanes.get(&p.name).is_none_or(|j| j.is_empty()) {
                continue;
            }
            let st = self.pstate.entry(p.name.clone()).or_default();
            if st.busy || st.polled.is_some_and(|t| t.elapsed() < POLL_EVERY) {
                continue;
            }
            st.busy = true;
            let (tx, owner) = (self.tx.clone(), self.owner.clone());
            std::thread::spawn(move || {
                let r = remote::poll(&p, &owner);
                let _ = tx.send(Msg::PlaceLoad(p.name.clone(), r));
            });
        }
    }

    /// A run's cores and memory on its place, as last read.
    pub(super) fn place_usage(&self, place: &str, run: u64) -> (Option<f32>, Option<u64>) {
        match self.pstate.get(place).and_then(|s| s.usage.get(&run)) {
            Some((cpu, mem)) => (Some(*cpu), Some(*mem)),
            None => (None, None),
        }
    }

    pub(super) fn place_views(&self) -> Vec<PlaceView> {
        self.places
            .iter()
            .map(|p| {
                let st = self.pstate.get(&p.name);
                let check = st.map(|s| s.check.clone()).unwrap_or_default();
                let (state, reason, until, probe) = match check {
                    Check::Unknown => ("unknown", None, None, None),
                    Check::Checking => ("checking", None, None, None),
                    Check::Up(probe) => ("up", None, None, Some(probe)),
                    Check::Down { reason, until } if until > now() => ("down", Some(reason), Some(until), None),
                    Check::Down { reason, .. } => ("unknown", Some(reason), None, None),
                };
                let ours: Vec<u64> = self.runs.values().filter(|r| r.place.as_deref() == Some(&p.name)).map(|r| r.id).collect();
                let job_cores = self
                    .runs
                    .values()
                    .filter(|r| r.place.as_deref() == Some(&p.name))
                    .filter_map(|r| Some((r.task.clone(), st?.usage.get(&r.id)?.0)))
                    .collect();
                let jobs = self.lanes.get(&p.name).cloned().unwrap_or_default();
                let t = now();
                // From 0.0: an empty float sum is -0.0.
                let usage = |f: &dyn Fn(&(f32, u64)) -> f64| -> f64 {
                    st.map(|s| ours.iter().filter_map(|r| s.usage.get(r)).map(f).fold(0.0, |a, b| a + b)).unwrap_or(0.0)
                };
                let cap = probe.as_ref().map(|pr| capacity(p, pr));
                let job_mem: BTreeMap<String, JobMem> = jobs
                    .iter()
                    .filter_map(|j| {
                        let r = self.rt.get(j)?;
                        let m = r.meta.as_ref()?;
                        Some((j.clone(), JobMem { asked: m.mem_cap.unwrap_or(0), used: r.mem.unwrap_or(0), peak: m.peak.unwrap_or(0) }))
                    })
                    .collect();
                PlaceView {
                    name: p.name.clone(),
                    host: p.host.clone(),
                    state: state.into(),
                    reason,
                    since: st.map(|s| s.since).unwrap_or(0.0),
                    until,
                    full: jobs.len() >= p.max_jobs.max(1) || (!self.queue.is_empty() && self.full.contains(&p.name)),
                    jobs,
                    max_jobs: p.max_jobs,
                    job_cores,
                    downs: st
                        .map(|s| s.downs.iter().filter(|d| d.1 >= t - yard_core::line::WINDOW_SECS).map(|d| (d.0, d.1.min(t))).collect())
                        .unwrap_or_default(),
                    cores: cap.map(|c| c.0).or(p.cores),
                    cores_used: usage(&|u| u.0 as f64) as f32,
                    mem: cap.map(|c| c.1).or(p.mem_bytes()),
                    mem_used: usage(&|u| u.1 as f64) as u64,
                    mem_asked: job_mem.values().map(|m| m.asked).sum(),
                    job_mem,
                }
            })
            .collect()
    }

    /// What the runner gets to run `def` on `place`.
    pub(super) fn remote_spec(&self, def: &TaskDef, place: &str) -> Option<RemoteSpec> {
        let cfg = self.places.iter().find(|p| p.name == place)?;
        let pl = def.place.as_ref()?;
        let probe = match self.pstate.get(place).map(|s| &s.check) {
            Some(Check::Up(p)) => Some(p.clone()),
            _ => None,
        };
        let mem = probe.as_ref().map(|p| capacity(cfg, p).1).or(cfg.mem_bytes()).unwrap_or(u64::MAX);
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let rel = real(&def.dir)
            .strip_prefix(real(&pl.root))
            .map(|r| r.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect::<Vec<_>>().join("/"))
            .unwrap_or_default();
        Some(RemoteSpec {
            place: place.to_string(),
            ssh: cfg.ssh.clone(),
            host: cfg.host.clone(),
            work: cfg.work.clone(),
            docker: cfg.docker.clone(),
            uid: probe.as_ref().and_then(|p| p.uid),
            rsync: probe.as_ref().is_some_and(|p| p.rsync) && supervise::which("rsync").is_some(),
            root: pl.root.clone(),
            rel,
            image: pl.remote.image.clone(),
            repo: pl.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "repo".into()),
            outputs: pl.remote.outputs.clone(),
            caches: pl.remote.caches.clone(),
            also: pl.remote.also.clone(),
            cache_key: if pl.remote.caches.is_empty() { String::new() } else { remote::cache_key(&pl.root) },
            env: pl.remote.env.clone(),
            volumes: pl.remote.volumes.iter().filter_map(|v| Some((v.clone(), cfg.volumes.get(v)?.clone()))).collect(),
            mem: self.mem_ask(def).0.min(mem),
            gpu: pl.remote.gpu,
            owner: self.owner.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_down_again_within_a_minute_is_one_stretch() {
        let mut downs = vec![];
        note_down(&mut downs, 1000.0, 1060.0);
        // Skipped a minute, tried again, still down.
        note_down(&mut downs, 1065.0, 1125.0);
        assert_eq!(downs, vec![(1000.0, 1125.0)]);
        note_up(&mut downs, 1100.0);
        assert_eq!(downs, vec![(1000.0, 1100.0)]);
        // Down again much later: a new stretch; an hour on, the first is gone.
        note_down(&mut downs, 3000.0, 3060.0);
        assert_eq!(downs.len(), 2);
        note_down(&mut downs, 5000.0, 5060.0);
        assert_eq!(downs, vec![(3000.0, 3060.0), (5000.0, 5060.0)]);
        // Reached while it was not down changes nothing.
        note_up(&mut downs, 6000.0);
        assert_eq!(downs[1], (5000.0, 5060.0));
    }

    #[test]
    fn one_missed_poll_keeps_a_place_up_and_the_second_takes_it_down() {
        let up = Check::Up(Probe::default());
        assert!(forgive(&up, 1));
        assert!(!forgive(&up, 2));
        // A place not known to be up is never kept up by a miss.
        assert!(!forgive(&Check::Checking, 1));
        assert!(!forgive(&Check::Down { reason: "EOF".into(), until: 0.0 }, 1));
    }
}
