//! The main line's lanes on places: where an exec may run, which lane a job
//! takes, what is known of each place, and what a runner gets to run a job
//! there. See "Places" in docs/design.md.
//!
//! A place is a peer: what it offers and how busy it is come from its own
//! snapshot, read over the ordinary link (its `serve` view), and a job goes
//! to it over the attended link. A machine with `[serve]` has a lane of its
//! own, `served`, that runs what its peers send in Docker here: that lane is
//! the one whose Docker this daemon asks after.

use super::*;
use crate::remote::{self, Load, Probe};
use crate::spec::{PeerDial, RemoteSpec, Served};
use yard_core::config::{PlaceConfig, ServeConfig, HERE, SERVED};
use yard_core::manifest::{Placement, Remote};
use yard_core::model::{JobMem, PlaceView, ServedFrom};

/// How long a place that could not be reached is skipped.
const DOWN_SECS: f64 = 60.0;
/// How long a place that gave a held job back counts as full.
const HELD_SECS: f64 = 180.0;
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

/// Where an exec came from, worked out off the event loop: its repository,
/// and that repository's `[remote]` table.
pub struct ExecFrom {
    pub repo: String,
    pub root: Option<PathBuf>,
    pub remote: Result<Option<Remote>, String>,
}

impl ExecFrom {
    pub fn of(dir: &Path, skip_remote: bool) -> ExecFrom {
        let root = sys::git_root_dirs_fast(dir).map(|(r, _, _)| r).or_else(|| sys::git_root(dir));
        let repo = match &root {
            Some(r) => sys::repo_name(r),
            None => dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "root".into()),
        };
        let remote = if skip_remote {
            Ok(None)
        } else {
            match &root {
                Some(r) => manifest::read_remote(r),
                None => Ok(None),
            }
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
    /// Until when it counts as full: it kept a job of this machine's queued
    /// after this machine judged it had room, and gave it back.
    full_until: f64,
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
#[derive(Debug, PartialEq)]
pub enum Room {
    Go,
    Full,
    /// Here, with nothing on it, but short of memory.
    Memory(String),
    Down(String),
    /// Being reached: the job waits rather than pass it over.
    Checking,
    /// Empty, but offering fewer cores than the job has used at its busiest.
    /// It takes the job only when none of the job's other lanes could.
    Small(f32),
}

/// Cores may run this much over a lane's budget: they are shared by weight, so
/// a hair over only costs a hair of speed, unlike memory which stays strict.
/// Both a place and its sender judge by this same rule.
pub(super) const CORE_SLACK: f32 = 1.1;

/// Whether `load + head_cores` fits within `cores` allowing [`CORE_SLACK`].
pub(super) fn cores_fit(cores: f32, load: f32, head_cores: f32) -> bool {
    load + head_cores <= cores * CORE_SLACK
}

/// Whether a lane offering `cores` is too small for a job that used `busiest`
/// cores at its busiest. A job with no record fits anywhere.
pub fn too_small(busiest: Option<f32>, cores: Option<f32>) -> bool {
    matches!((busiest, cores), (Some(b), Some(c)) if b > c * CORE_SLACK)
}

/// What [`Daemon::pick_lane`] makes of its lanes' rooms, taken in order:
/// the pick, what each lane said, and the lanes found full.
fn settle(mut said: Vec<String>, rooms: impl Iterator<Item = (String, bool, Room)>) -> (Pick, Vec<String>) {
    let (mut usable, mut memory, mut small) = (false, None, None);
    let mut seen: Vec<String> = vec![];
    let mut hold: Vec<String> = vec![];
    let mut full: Vec<String> = vec![];
    for (lane, held, room) in rooms {
        seen.push(match &room {
            Room::Go => format!("{lane} free"),
            Room::Full if held => format!("{lane} held for a job ahead"),
            Room::Full => {
                full.push(lane.clone());
                format!("{lane} full")
            }
            Room::Memory(m) => format!("{lane} {m}"),
            Room::Down(why) => format!("{lane} down ({why})"),
            Room::Checking => format!("{lane} being reached"),
            Room::Small(c) => format!("{lane} too small ({c} cores)"),
        });
        match room {
            Room::Go => {
                let note = going(&lane, &said);
                return (Pick::Go(lane, Some(note)), full);
            }
            Room::Full => {
                usable = true;
                hold.push(lane.clone());
                if lane != HERE {
                    said.push(format!("{lane} full"));
                }
            }
            Room::Memory(m) => {
                usable = true;
                memory = Some(m);
                hold.push(lane);
            }
            Room::Down(why) => said.push(format!("{lane} down ({why})")),
            Room::Checking => {
                hold.push(lane);
                return (Pick::Wait(None, seen, hold), full);
            }
            Room::Small(c) => {
                said.push(format!("{lane} too small ({c} cores)"));
                small.get_or_insert(lane);
            }
        }
    }
    if usable {
        return (Pick::Wait(memory, seen, hold), full);
    }
    // Nothing bigger can take it, now or later: the first small lane does.
    if let Some(lane) = small {
        let note = going(&lane, &said);
        return (Pick::Go(lane, Some(note)), full);
    }
    (Pick::Nowhere(said.join(", ")), full)
}

/// "hoarfrost full, running on rime".
fn going(lane: &str, said: &[String]) -> String {
    let to = if lane == HERE { "running here".to_string() } else { format!("running on {lane}") };
    if said.is_empty() {
        to
    } else {
        format!("{}, {to}", said.join(", "))
    }
}

/// What the main line does with a job.
#[derive(Debug)]
pub enum Pick {
    /// Start it on this lane, saying where and why.
    Go(String, Option<String>),
    /// Wait; with why, when it is memory, what each lane said for the
    /// boards ("hoarfrost full", "rime down (no_grant: KEY)"), and the lanes
    /// held for this job (not lanes it skipped as too small or down).
    Wait(Option<String>, Vec<String>, Vec<String>),
    /// None of its lanes can be used.
    Nowhere(String),
}

/// What the served lane offers its jobs together: what `[serve]` says, or
/// half of what Docker has.
fn capacity(p: &ServeConfig, probe: &Probe) -> (f32, u64) {
    (p.cores.unwrap_or((probe.cpus / 2.0).max(1.0)), p.mem_bytes().unwrap_or(probe.mem / 2))
}

/// Whether a place offering `cores` and `mem` has room for a job that
/// usually uses `head_cores` and asks for `head_mem`, beside jobs that may
/// come to use `load` cores (None: one is too new to judge) and `used`
/// memory. The one rule the place judges its served lane by and a machine
/// sending it a job judges it by, so a job sent is one the place takes.
fn fits(cores: Option<f32>, mem: Option<u64>, load: Option<f32>, used: u64, head_cores: f32, head_mem: u64) -> Room {
    match (cores, load) {
        (_, None) => return Room::Full,
        (Some(c), Some(l)) if !cores_fit(c, l, head_cores) => return Room::Full,
        _ => {}
    }
    match mem {
        Some(m) if used.saturating_add(head_mem) > m => Room::Full,
        _ => Room::Go,
    }
}

/// What a place's jobs may come to use together as it judges them, with
/// this machine's that it has not shown yet (None: one has no record).
fn place_load(v: &PlaceView, unseen_cores: Option<f32>, unseen_mem: u64) -> (Option<f32>, u64) {
    let (load, used) = match v.cores_load {
        Some(l) => (Some(l), v.mem_load.unwrap_or(v.mem_asked)),
        None if v.unjudged => (None, v.mem_asked),
        // A Switchyard before 0.13.1 says only what its jobs use now.
        None => (Some(v.cores_used), v.mem_asked),
    };
    (load.zip(unseen_cores).map(|(a, b)| a + b), used.saturating_add(unseen_mem))
}

impl Daemon {
    pub(super) fn reload_places(&mut self) {
        let (ok, mut why) = self.cfg.usable_places();
        let (serve, bad) = self.cfg.usable_serve();
        why.extend(bad);
        let file = paths::tilde(&paths::config_file());
        self.problems.extend(why.into_iter().map(|message| Problem { file: file.clone(), message }));
        // A place whose config changed is reached again.
        for p in &ok {
            if self.places.iter().find(|o| o.name == p.name).is_some_and(|o| o != p) {
                self.pstate.remove(&p.name);
            }
        }
        if serve != self.serve {
            self.pstate.remove(SERVED);
        }
        self.pstate.retain(|k, _| k == SERVED || ok.iter().any(|p| &p.name == k));
        self.places = ok;
        self.serve = serve;
    }

    /// Every lane but here, in the order they are shown: the served one,
    /// then each place.
    pub(super) fn lane_names(&self) -> Vec<String> {
        self.serve.iter().map(|_| SERVED.to_string()).chain(self.places.iter().map(|p| p.name.clone())).collect()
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
            } else if let Some(why) = self.peer_serve(p).and_then(|v| lacks(v, &remote)) {
                // What it offers is known while its link is up; else its
                // lane says so when the job comes to it.
                skipped.push(format!("{n}: {why}"));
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
        Ok(Some(Placement { lanes, remote, root, skipped, served: None }))
    }

    /// The first of a job's lanes with room. One a job ahead waits for is
    /// held; a place being reached makes it wait rather than pass it over.
    /// A lane found full (not held) is noted in `full`, for the boards.
    pub(super) fn pick_lane(
        &mut self,
        def: &TaskDef,
        lanes: &[String],
        held: &std::collections::HashSet<String>,
        mem_cache: &mut Option<sys::MemInfo>,
    ) -> Pick {
        let said: Vec<String> = def.place.as_ref().map(|p| p.skipped.clone()).unwrap_or_default();
        let placed = def.place.is_some();
        // Taken in order and only as far as needed: asking a lane may start
        // reaching it.
        let (pick, full) = {
            let this = &mut *self;
            let it = lanes.iter().map(|lane| {
                let held = held.contains(lane);
                let room = if held {
                    Room::Full
                } else if lane == HERE {
                    let mem = *mem_cache.get_or_insert_with(sys::meminfo);
                    this.here_room(def, mem)
                } else {
                    this.place_room(lane, def)
                };
                (lane.clone(), held, room)
            });
            settle(said, it)
        };
        self.full.extend(full);
        match pick {
            // A job without a place says nothing of where it runs.
            Pick::Go(lane, _) if !placed => Pick::Go(lane, None),
            p => p,
        }
    }

    /// Whether a lane other than here can take `head` now.
    fn place_room(&mut self, name: &str, head: &TaskDef) -> Room {
        if name == SERVED {
            self.served_room(head)
        } else {
            self.peer_room(name, head)
        }
    }

    /// What a place's peer says of itself as a place: its served lane, read
    /// over the ordinary link. None while that is not known.
    fn peer_serve(&self, p: &PlaceConfig) -> Option<&PlaceView> {
        self.peers.iter().find(|q| q.cfg.name == p.peer_name())?.serve()
    }

    /// Whether a place can take `head` now, from what its peer last said: its
    /// link is up, it takes execs, it has what the job needs, and by the
    /// line's own rules its jobs (with this machine's that it has not shown
    /// yet) and the head fit its `max_jobs`, cores and memory.
    fn peer_room(&self, name: &str, head: &TaskDef) -> Room {
        let Some(cfg) = self.places.iter().find(|p| p.name == name) else {
            return Room::Down("not in the config".into());
        };
        // Its attended link failed a moment ago (no grant, say).
        if let Some(Check::Down { reason, until }) = self.pstate.get(name).map(|s| &s.check) {
            if now() < *until {
                return Room::Down(reason.clone());
            }
        }
        // It gave back a job it kept queued a moment ago.
        if self.pstate.get(name).is_some_and(|s| now() < s.full_until) {
            return Room::Full;
        }
        let Some(peer) = self.peers.iter().find(|q| q.cfg.name == cfg.peer_name()) else {
            return Room::Down(format!("no peer {}", cfg.peer_name()));
        };
        match peer.state() {
            ("connecting", _) => return Room::Checking,
            ("up", _) => {}
            (_, why) => return Room::Down(if why.is_empty() { "unreachable".into() } else { why.to_string() }),
        }
        let Some(v) = peer.serve() else {
            return Room::Down("takes no execs: no [serve] in its config".into());
        };
        if v.state == "down" {
            return Room::Down(v.reason.clone().unwrap_or_else(|| "its Docker is down".into()));
        }
        if let Some(why) = head.place.as_ref().and_then(|p| lacks(v, &p.remote)) {
            return Room::Down(why);
        }
        // This machine's jobs it has not shown yet: started since it last said.
        let unseen: Vec<String> = self
            .lanes
            .get(name)
            .into_iter()
            .flatten()
            .filter(|j| {
                let run = self.rt.get(*j).and_then(|r| r.run);
                !v.from.values().any(|f| f.owner == self.owner && Some(f.run) == run)
            })
            .cloned()
            .collect();
        let jobs = v.jobs.len() + unseen.len();
        if jobs >= v.max_jobs.max(1) {
            return Room::Full;
        }
        if jobs == 0 {
            let head_busiest = self.history.busiest(&self.stats_of(&head.id));
            return match v.cores {
                Some(c) if too_small(head_busiest, Some(c)) => Room::Small(c),
                _ => Room::Go,
            };
        }
        // Its jobs as it judges them, and this machine's unseen ones as the
        // place will once they show: a job too new to judge there takes the
        // place's room until it is, so one with no record here does too.
        let typical = |id: &str| self.history.typical_cores(&self.stats_of(id));
        let unseen_cores = unseen.iter().map(|j| typical(j)).sum::<Option<f32>>();
        let unseen_mem = unseen.iter().map(|j| self.line_mem(j).0).sum::<u64>();
        let (load, used) = place_load(v, unseen_cores, unseen_mem);
        let ask = self.mem_need(head);
        // A quick job counts what is too new to judge there at what it uses now.
        let load = load.or_else(|| self.is_quick(head).then_some(v.cores_used));
        fits(v.cores, v.mem, load, used, typical(&head.id).unwrap_or(0.0), v.mem.map_or(ask, |m| ask.min(m)))
    }

    /// What the served lane's jobs may come to use together, by the line's
    /// own rules: their cores (None while one is too new to judge) and
    /// memory. What it judges its room by and tells the machines that send
    /// it jobs.
    fn served_load(&self, jobs: &[String]) -> (Option<f32>, u64) {
        (self.lane_load(jobs, false), jobs.iter().map(|j| self.line_mem(j).0).sum())
    }

    /// Whether the served lane can take `head` now, by the line's own rules:
    /// under its `max_jobs`, every job there judged, their cores (from
    /// `docker stats`) and memory with the head's under what it offers.
    fn served_room(&mut self, head: &TaskDef) -> Room {
        let Some(cfg) = self.serve.clone() else {
            return Room::Down("no [serve] in the config".into());
        };
        let probe = match self.pstate.get(SERVED).map(|s| s.check.clone()).unwrap_or_default() {
            Check::Up(p) => p,
            Check::Checking => return Room::Checking,
            Check::Down { reason, until } if now() < until => return Room::Down(reason),
            _ => {
                self.check_served(&cfg);
                return Room::Checking;
            }
        };
        let jobs = self.lanes.get(SERVED).cloned().unwrap_or_default();
        if jobs.len() >= cfg.max_jobs.max(1) {
            return Room::Full;
        }
        if jobs.is_empty() {
            return Room::Go;
        }
        let (cores, mem) = capacity(&cfg, &probe);
        let (load, used) = self.served_load(&jobs);
        let load = load.or_else(|| self.is_quick(head).then(|| self.lane_load(&jobs, true)).flatten());
        let head_cores = self.history.typical_cores(&self.stats_of(&head.id)).unwrap_or(0.0);
        fits(Some(cores), Some(mem), load, used, head_cores, self.mem_need(head).min(mem))
    }

    /// Asks this machine's Docker what it has for the served lane, off the
    /// event loop.
    fn check_served(&mut self, cfg: &ServeConfig) {
        let st = self.pstate.entry(SERVED.to_string()).or_default();
        if st.busy {
            return;
        }
        st.busy = true;
        st.check = Check::Checking;
        self.dirty = true;
        let (tx, cfg, owner) = (self.tx.clone(), cfg.clone(), self.owner.clone());
        std::thread::spawn(move || {
            let r = remote::probe(&cfg, &owner);
            let _ = tx.send(Msg::PlaceChecked(SERVED.to_string(), r));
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

    /// Removes the served lane's containers that no run here knows: left by
    /// a runner that died, or that could not remove its own.
    fn sweep(&mut self, name: &str, containers: &[(String, String)]) {
        let gone: Vec<String> = containers
            .iter()
            .filter(|(c, _)| remote::run_of(c).is_none_or(|run| !self.runs.contains_key(&run)))
            .map(|(c, _)| c.clone())
            .collect();
        let Some(cfg) = self.serve.clone().filter(|_| name == SERVED) else { return };
        if !gone.is_empty() {
            eprintln!("switchyard: removing {} from the served lane: no run follows them", gone.join(", "));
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

    /// A place kept a job queued past `HELD_AFTER` and gave it back: it
    /// counts as full for a while, so the job and the ones after it go to
    /// their next lane instead of back to it.
    pub(super) fn mark_held(&mut self, name: &str, why: &str) {
        eprintln!("switchyard: place {name} {why}: counted full for {HELD_SECS:.0}s");
        self.pstate.entry(name.to_string()).or_default().full_until = now() + HELD_SECS;
        self.dirty = true;
    }

    /// A run whose place could not be reached before anything of it ran, or
    /// that it gave back, goes back to the head of the queue, for the next
    /// lane.
    pub(super) fn requeue(&mut self, rec: RunRec, place: &str, why: &str) {
        let task = rec.task.clone();
        self.release_mainline(&task);
        self.cleanup_run(rec.id);
        let r = self.rt(&task);
        let m = r.meta.take().unwrap_or_default();
        r.clear_live();
        let mut tried = m.tried.clone();
        let said = if why.starts_with(crate::dispatch::HELD) { format!("{place} full ({why})") } else { format!("{place} down ({why})") };
        tried.push(said.clone());
        r.requested = Some(m.requested);
        r.set(Phase::Queued);
        r.note = Some(said);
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
        // A place's load is its peer's to read; only the served lane is
        // this machine's own Docker.
        let Some(p) = self.serve.clone() else { return };
        if self.lanes.get(SERVED).is_none_or(|j| j.is_empty()) {
            return;
        }
        let st = self.pstate.entry(SERVED.to_string()).or_default();
        if st.busy || st.polled.is_some_and(|t| t.elapsed() < POLL_EVERY) {
            return;
        }
        st.busy = true;
        let (tx, owner) = (self.tx.clone(), self.owner.clone());
        std::thread::spawn(move || {
            let r = remote::poll(&p, &owner);
            let _ = tx.send(Msg::PlaceLoad(SERVED.to_string(), r));
        });
    }

    /// A run's cores and memory on its place, as last read: here for the
    /// served lane, from the peer's own view for a place.
    pub(super) fn place_usage(&self, place: &str, run: u64) -> PlaceUsage {
        if place == SERVED {
            return match self.pstate.get(place).and_then(|s| s.usage.get(&run)) {
                // A container still starting shows "0B".
                Some((cpu, mem)) => PlaceUsage { cpu: Some(*cpu), mem: Some(*mem), peak: (*mem > 0).then_some(*mem) },
                None => PlaceUsage::default(),
            };
        }
        let Some(v) = self.places.iter().find(|p| p.name == place).and_then(|p| self.peer_serve(p)) else {
            return PlaceUsage::default();
        };
        let Some(task) = v.from.iter().find(|(_, f)| f.owner == self.owner && f.run == run).map(|(t, _)| t) else {
            return PlaceUsage::default();
        };
        let (mem, peak) = v.job_mem.get(task).map(measured).unwrap_or_default();
        PlaceUsage { cpu: v.job_cores.get(task).copied(), mem, peak }
    }

    pub(super) fn place_views(&self) -> Vec<PlaceView> {
        self.serve_view().into_iter().chain(self.places.iter().map(|p| self.peer_place_view(p))).collect()
    }

    /// The memory each job on a lane asked for and uses, by task.
    fn job_mem(&self, jobs: &[String]) -> BTreeMap<String, JobMem> {
        jobs.iter()
            .filter_map(|j| {
                let r = self.rt.get(j)?;
                let m = r.meta.as_ref()?;
                Some((j.clone(), JobMem { asked: m.mem_cap.unwrap_or(0), used: r.mem.unwrap_or(0), peak: m.peak.unwrap_or(0) }))
            })
            .collect()
    }

    /// The served lane as this machine's peers read it, and its own board.
    pub(super) fn serve_view(&self) -> Option<PlaceView> {
        let p = self.serve.as_ref()?;
        let st = self.pstate.get(SERVED);
        let check = st.map(|s| s.check.clone()).unwrap_or_default();
        let (state, reason, until, probe) = match check {
            Check::Unknown => ("unknown", None, None, None),
            Check::Checking => ("checking", None, None, None),
            Check::Up(probe) => ("up", None, None, Some(probe)),
            Check::Down { reason, until } if until > now() => ("down", Some(reason), Some(until), None),
            Check::Down { reason, .. } => ("unknown", Some(reason), None, None),
        };
        let ours: Vec<&RunRec> = self.runs.values().filter(|r| r.place.as_deref() == Some(SERVED)).collect();
        let job_cores = ours.iter().filter_map(|r| Some((r.task.clone(), st?.usage.get(&r.id)?.0))).collect();
        let jobs = self.lanes.get(SERVED).cloned().unwrap_or_default();
        let t = now();
        // From 0.0: an empty float sum is -0.0.
        let usage = |f: &dyn Fn(&(f32, u64)) -> f64| -> f64 {
            st.map(|s| ours.iter().filter_map(|r| s.usage.get(&r.id)).map(f).fold(0.0, |a, b| a + b)).unwrap_or(0.0)
        };
        let cap = probe.as_ref().map(|pr| capacity(p, pr));
        let job_mem = self.job_mem(&jobs);
        let (cores_load, mem_load) = self.served_load(&jobs);
        let from = jobs
            .iter()
            .filter_map(|j| {
                let s = self.def(j)?.place.as_ref()?.served.as_ref()?;
                Some((j.clone(), ServedFrom { owner: s.from_owner.clone(), run: s.from_run }))
            })
            .collect();
        Some(PlaceView {
            name: SERVED.into(),
            host: String::new(),
            state: state.into(),
            reason,
            since: st.map(|s| s.since).unwrap_or(0.0),
            until,
            full: jobs.len() >= p.max_jobs.max(1) || (!self.queue.is_empty() && self.full.contains(SERVED)),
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
            cores_load,
            mem_load: Some(mem_load),
            unjudged: cores_load.is_none(),
            job_mem,
            volumes: p.volumes.keys().cloned().collect(),
            gpu: p.gpu.clone(),
            from,
        })
    }

    /// A place as its peer says it stands, with this machine's own jobs on it.
    fn peer_place_view(&self, p: &PlaceConfig) -> PlaceView {
        let peer = self.peers.iter().find(|q| q.cfg.name == p.peer_name());
        let st = self.pstate.get(&p.name);
        let t = now();
        let jobs = self.lanes.get(&p.name).cloned().unwrap_or_default();
        let theirs = peer.and_then(|q| q.serve());
        let (mut state, mut reason, mut until) = match (peer.map(|q| q.state()), theirs) {
            (None, _) => ("down".to_string(), Some(format!("no peer {}", p.peer_name())), None),
            (Some(("connecting", _)), _) => ("checking".into(), None, None),
            (Some(("up", _)), None) => ("down".into(), Some("takes no execs: no [serve] in its config".into()), None),
            (Some(("up", _)), Some(v)) => (if v.state == "down" { "down" } else { "up" }.to_string(), v.reason.clone(), v.until),
            (Some((_, why)), _) => ("down".into(), Some(why.to_string()), None),
        };
        if let Some(Check::Down { reason: why, until: u }) = st.map(|s| &s.check) {
            if *u > t {
                (state, reason, until) = ("down".into(), Some(why.clone()), Some(*u));
            }
        }
        // Its numbers are the peer's, every machine's jobs together; the
        // cores and memory by task are this machine's own jobs there.
        let mine = |task: &str| -> Option<&String> {
            let run = self.rt.get(task).and_then(|r| r.run)?;
            theirs?.from.iter().find(|(_, f)| f.owner == self.owner && f.run == run).map(|(k, _)| k)
        };
        let job_cores = jobs.iter().filter_map(|j| Some((j.clone(), *theirs?.job_cores.get(mine(j)?)?))).collect();
        let mut job_mem = self.job_mem(&jobs);
        for (j, m) in job_mem.iter_mut() {
            if let Some(used) = mine(j).and_then(|k| theirs?.job_mem.get(k)) {
                m.used = used.used;
            }
        }
        PlaceView {
            name: p.name.clone(),
            host: peer.map(|q| q.cfg.host.clone()).unwrap_or_default(),
            state,
            reason,
            since: st.map(|s| s.since).filter(|_| until.is_some()).or(peer.map(|q| q.state_since())).unwrap_or(0.0),
            until,
            full: theirs.is_some_and(|v| v.full)
                || jobs.len() >= theirs.map(|v| v.max_jobs.max(1)).unwrap_or(usize::MAX)
                || (!self.queue.is_empty() && self.full.contains(&p.name)),
            max_jobs: theirs.map(|v| v.max_jobs).unwrap_or(0),
            job_cores,
            downs: st
                .map(|s| s.downs.iter().filter(|d| d.1 >= t - yard_core::line::WINDOW_SECS).map(|d| (d.0, d.1.min(t))).collect())
                .unwrap_or_default(),
            cores: theirs.and_then(|v| v.cores),
            cores_used: theirs.map(|v| v.cores_used).unwrap_or(0.0),
            mem: theirs.and_then(|v| v.mem),
            mem_used: theirs.map(|v| v.mem_used).unwrap_or(0),
            mem_asked: theirs.map(|v| v.mem_asked).unwrap_or_else(|| job_mem.values().map(|m| m.asked).sum()),
            cores_load: theirs.and_then(|v| v.cores_load),
            mem_load: theirs.and_then(|v| v.mem_load),
            unjudged: theirs.is_some_and(|v| v.unjudged),
            job_mem,
            jobs,
            volumes: theirs.map(|v| v.volumes.clone()).unwrap_or_default(),
            gpu: theirs.and_then(|v| v.gpu.clone()),
            from: BTreeMap::new(),
        }
    }

    /// What the runner gets to run `def` on `place`: for a place, its peer
    /// to send it to; for the served lane, what this machine runs it with.
    pub(super) fn remote_spec(&self, def: &TaskDef, place: &str) -> Option<RemoteSpec> {
        let pl = def.place.as_ref()?;
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let rel = real(&def.dir)
            .strip_prefix(real(&pl.root))
            .map(|r| r.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect::<Vec<_>>().join("/"))
            .unwrap_or_default();
        let mut spec = RemoteSpec {
            place: place.to_string(),
            root: pl.root.clone(),
            rel,
            image: pl.remote.image.clone(),
            repo: pl.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "repo".into()),
            outputs: pl.remote.outputs.clone(),
            caches: pl.remote.caches.clone(),
            also: pl.remote.also.clone(),
            env: pl.remote.env.clone(),
            gpu: pl.remote.gpu,
            owner: self.owner.clone(),
            ..Default::default()
        };
        if place == SERVED {
            let cfg = self.serve.as_ref()?;
            let job = pl.served.as_ref()?;
            let probe = match self.pstate.get(SERVED).map(|s| &s.check) {
                Some(Check::Up(p)) => Some(p.clone()),
                _ => None,
            };
            let mem = probe.as_ref().map(|p| capacity(cfg, p).1).or(cfg.mem_bytes()).unwrap_or(u64::MAX);
            spec.place = job.place.clone();
            spec.repo = job.repo.clone();
            spec.rel = job.rel.clone();
            spec.cache_key = job.cache_key.clone();
            spec.volumes = pl.remote.volumes.iter().filter_map(|v| Some((v.clone(), cfg.volumes.get(v)?.clone()))).collect();
            spec.mem = self.mem_ask(def).0.min(mem);
            spec.served = Some(Served {
                work: cfg.work.clone(),
                docker: cfg.docker.clone(),
                uid: cfg.uid,
                gpu: cfg.gpu.clone(),
                stage: job.stage.clone(),
                tag: job.tag.clone(),
            });
            return Some(spec);
        }
        let cfg = self.places.iter().find(|p| p.name == place)?;
        let peer = self.peers.iter().find(|q| q.cfg.name == cfg.peer_name())?;
        let mem = self.peer_serve(cfg).and_then(|v| v.mem).unwrap_or(u64::MAX);
        spec.cache_key = if pl.remote.caches.is_empty() { String::new() } else { crate::dispatch::cache_key(&pl.root) };
        spec.volumes = pl.remote.volumes.iter().map(|v| (v.clone(), String::new())).collect();
        spec.mem = self.mem_ask(def).0.min(mem);
        spec.recall = pl.lanes.iter().any(|l| l != place);
        spec.peer = Some(PeerDial {
            name: peer.cfg.name.clone(),
            attended: peer.cfg.attended.clone()?,
            host: peer.cfg.host.clone(),
            yard: peer.cfg.yard.clone(),
            from: self.machine.clone(),
        });
        Some(spec)
    }
}

/// Why a place that offers `v` cannot take a job with `remote`, if it can't.
fn lacks(v: &PlaceView, remote: &Remote) -> Option<String> {
    if let Some(vol) = remote.volumes.iter().find(|n| !v.volumes.contains(n)) {
        return Some(format!("no volume {vol}"));
    }
    (remote.gpu && v.gpu.is_none()).then(|| "no gpu".to_string())
}

/// What a run on a place uses, as far as the place has measured it.
#[derive(Debug, Default)]
pub(super) struct PlaceUsage {
    pub cpu: Option<f32>,
    pub mem: Option<u64>,
    /// The most it has used: the place sees every sample, this machine only
    /// the ones a summary carried.
    pub peak: Option<u64>,
}

/// A job's use and peak as its place tells them. It writes 0 for a job it has
/// not measured yet, which is no reading: taken for one, a `cargo test` that
/// ended between two samples was on record as needing no memory at all.
fn measured(m: &JobMem) -> (Option<u64>, Option<u64>) {
    let peak = m.used.max(m.peak);
    if peak == 0 {
        return (None, None);
    }
    (Some(m.used), Some(peak))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_its_place_has_not_measured_has_no_reading() {
        assert_eq!(measured(&JobMem { asked: 9, used: 0, peak: 0 }), (None, None));
        assert_eq!(measured(&JobMem { asked: 9, used: 2, peak: 5 }), (Some(2), Some(5)));
        assert_eq!(measured(&JobMem { asked: 9, used: 3, peak: 0 }), (Some(3), Some(3)));
    }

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

    fn lanes(rooms: Vec<(&str, Room)>) -> std::vec::IntoIter<(String, bool, Room)> {
        rooms.into_iter().map(|(l, r)| (l.to_string(), false, r)).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn an_empty_lane_too_small_waits_for_one_that_fits() {
        assert!(too_small(Some(8.0), Some(4.0)));
        assert!(!too_small(Some(4.0), Some(4.0)));
        assert!(!too_small(None, Some(4.0)), "a job with no record goes anywhere");
        assert!(!too_small(Some(8.0), None));

        // hoarfrost (12 cores) busy, rime (4) empty: the 8-core job waits without holding rime.
        let (p, _) = settle(vec![], lanes(vec![("hoarfrost", Room::Full), ("rime", Room::Small(4.0))]));
        assert!(
            matches!(p, Pick::Wait(None, ref seen, ref hold) if seen.contains(&"rime too small (4 cores)".to_string()) && hold == &vec!["hoarfrost".to_string()]),
            "{p:?}"
        );
        // Held for a job ahead counts the same.
        let held = vec![("hoarfrost".to_string(), true, Room::Full), ("rime".to_string(), false, Room::Small(4.0))];
        assert!(matches!(settle(vec![], held.into_iter()).0, Pick::Wait(None, _, ref hold) if hold == &vec!["hoarfrost".to_string()]));
        // A lane after it that fits takes it.
        let (p, _) = settle(vec![], lanes(vec![("rime", Room::Small(4.0)), ("here", Room::Go)]));
        assert!(matches!(p, Pick::Go(ref l, Some(ref n)) if l == "here" && n == "rime too small (4 cores), running here"), "{p:?}");
        // Nothing bigger can ever take it: the small lane does rather than nothing.
        let (p, _) = settle(vec![], lanes(vec![("hoarfrost", Room::Down("EOF".into())), ("rime", Room::Small(4.0))]));
        assert!(
            matches!(p, Pick::Go(ref l, Some(ref n)) if l == "rime" && n == "hoarfrost down (EOF), rime too small (4 cores), running on rime"),
            "{p:?}"
        );
        // A small lane before a down lane still reports the down lane too.
        let (p, _) = settle(vec![], lanes(vec![("rime", Room::Small(4.0)), ("hoarfrost", Room::Down("EOF".into()))]));
        assert!(
            matches!(p, Pick::Go(ref l, Some(ref n)) if l == "rime" && n == "rime too small (4 cores), hoarfrost down (EOF), running on rime"),
            "{p:?}"
        );
    }

    #[test]
    fn a_place_and_its_sender_judge_its_room_alike() {
        // 2026-12-25: hoarfrost (14 cores) ran a picture-disc farm that usually
        // fills 12 cores but used 1 just then. The desktop counted the farm
        // at the 1 core docker stats showed, so a 13-core pre-push fit and
        // was sent; hoarfrost counted the farm at its usual 12 and kept the
        // pre-push queued for over an hour.
        const G: u64 = 1 << 30;
        let place = fits(Some(14.0), Some(48 * G), Some(12.0), 24 * G, 13.0, 2 * G);
        assert_eq!(place, Room::Full);
        let mut v = PlaceView {
            cores: Some(14.0),
            mem: Some(48 * G),
            cores_used: 1.0,
            mem_asked: 24 * G,
            cores_load: Some(12.0),
            mem_load: Some(22 * G),
            jobs: vec!["exec.picture-disc.rm-pd-farm".into()],
            ..Default::default()
        };
        let (load, used) = place_load(&v, Some(0.0), 0);
        assert_eq!(fits(v.cores, v.mem, load, used, 13.0, 2 * G), place);
        // Room for a lighter job on both sides.
        assert_eq!(fits(v.cores, v.mem, load, used, 2.0, 2 * G), Room::Go);
        // A job of this machine's it has not shown yet counts as well, and
        // one with no record leaves no room, as it does there.
        let (load, used) = place_load(&v, Some(0.5), 2 * G);
        assert_eq!(fits(v.cores, v.mem, load, used, 1.0, 2 * G), Room::Go);
        assert_eq!(fits(v.cores, v.mem, load, used, 1.0, 25 * G), Room::Full, "22 + 2 + 25 GB is past 48");
        let (load, _) = place_load(&v, None, 0);
        assert_eq!(load, None);
        // A job there too new to judge: no room there, none here either.
        v.cores_load = None;
        v.unjudged = true;
        let (load, used) = place_load(&v, Some(0.0), 0);
        assert_eq!(fits(v.cores, v.mem, load, used, 1.0, G), Room::Full);
        // An older place says only what its jobs use now.
        v.unjudged = false;
        let (load, used) = place_load(&v, Some(0.0), 0);
        assert_eq!((load, used), (Some(1.0), 24 * G));
    }

    #[test]
    fn core_slack_lets_a_hair_over_start_while_memory_stays_strict() {
        const G: u64 = 1 << 30;
        // 12.1 + 2.0 = 14.1 fits within 14 * 1.1 = 15.4.
        assert_eq!(fits(Some(14.0), Some(48 * G), Some(2.0), 10 * G, 12.1, 4 * G), Room::Go);
        // 12.0 + 12.0 = 24.0 does not fit.
        assert_eq!(fits(Some(14.0), Some(48 * G), Some(12.0), 10 * G, 12.0, 4 * G), Room::Full);
        // 13.5 + 2.0 = 15.5 is past 14 * 1.1 = 15.4.
        assert_eq!(fits(Some(14.0), Some(48 * G), Some(2.0), 10 * G, 13.5, 4 * G), Room::Full);
        // Memory stays strict even when cores fit.
        assert_eq!(fits(Some(14.0), Some(48 * G), Some(2.0), 40 * G, 2.0, 8 * G + 1), Room::Full);
        assert_eq!(fits(Some(14.0), Some(48 * G), Some(2.0), 40 * G, 2.0, 8 * G), Room::Go);
        assert!(!too_small(Some(14.5), Some(14.0)));
        assert!(too_small(Some(12.0), Some(10.0)));
        assert!(too_small(Some(8.0), Some(4.0)));
        assert!(cores_fit(16.0, 4.0, 12.1));
        assert!(!cores_fit(16.0, 12.0, 12.0));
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
