//! This machine as a place: execs its peers send over their attended links
//! (`serve_exec`), queued in the `served` lane and run here in Docker, and
//! what the sender asks after them (`serve_poll`). The tree is already staged
//! by `yard link --attended` (see `crate::stage`). See "A run on a place" in
//! docs/design.md.

use super::*;
use yard_core::config::SERVED;
use yard_core::manifest::{Placement, Remote};
use yard_core::serve::{rel_ok, stage_ok, ServeJob, ServedEnd, ServedPoll, CHUNK};

/// The most log one poll carries.
const LOG_CHUNK: u64 = CHUNK as u64;
/// The code a sender gets for a run stopped here: a command ended by Ctrl-C.
const STOPPED_CODE: i32 = 130;
/// How many stages' runs are remembered for `serve_find`.
const SERVED_RUNS: usize = 200;

impl Daemon {
    /// Takes an exec another machine sent: a run of its own in the served
    /// lane, its tree where the link staged it.
    pub(super) fn serve_exec(&mut self, mut job: ServeJob) -> Reply {
        let Some(cfg) = self.serve.clone() else {
            return Reply::err("this machine takes no execs: its config has no [serve] table");
        };
        if job.argv.is_empty() {
            return Reply::err("nothing to run");
        }
        let stage = PathBuf::from(&cfg.work).join("runs").join(&job.stage);
        if !stage_ok(&job.stage) || !stage.join("src").is_dir() {
            return Reply::err(format!("no stage {} here", job.stage));
        }
        if !job.rel.is_empty() && !rel_ok(&job.rel) {
            return Reply::err(format!("bad folder {}", job.rel));
        }
        if !rel_ok(&job.image) {
            return Reply::err(format!("bad image {}", job.image));
        }
        if let Some(v) = job.volumes.iter().find(|v| !cfg.volumes.contains_key(*v)) {
            return Reply::err(format!("no volume {v} here"));
        }
        // Paths it names stay in its stage and its own cache folder.
        let key_ok = !job.cache_key.is_empty() && !job.cache_key.starts_with('.') && crate::remote::slug(&job.cache_key) == job.cache_key;
        if !job.caches.is_empty() && !key_ok {
            return Reply::err(format!("bad cache key {}", job.cache_key));
        }
        let cache_ok = |c: &String| rel_ok(c.replace('\\', "/").trim_matches('/').trim_start_matches("./"));
        if let Some(c) = job.caches.iter().find(|c| !cache_ok(c)) {
            return Reply::err(format!("bad cache {c}"));
        }
        if let Some(a) = job.also.iter().find(|a| crate::remote::also_name(a).is_none()) {
            return Reply::err(format!("bad also {a}"));
        }
        if job.gpu && cfg.gpu.is_none() {
            return Reply::err("no gpu here");
        }
        let root = stage.join("src");
        let dir = if job.rel.is_empty() { root.clone() } else { root.join(&job.rel) };
        // A folder with nothing tracked in it is in no tree.
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Reply::err(format!("{}: {e}", dir.display()));
        }
        // The same hand-over again (its answer was lost on the way): one stage
        // is one run.
        if let Some((task, run)) = self.served_run(&job.stage) {
            return Reply { task: Some(task), run: Some(run), ..Reply::ok() };
        }
        let env = std::mem::take(&mut job.env);
        let remote = Remote {
            image: job.image.clone(),
            volumes: job.volumes.clone(),
            outputs: job.outputs.clone(),
            env: env.keys().cloned().collect(),
            caches: job.caches.clone(),
            also: job.also.clone(),
            places: None,
            gpu: job.gpu,
        };
        let repo = job.repo.clone();
        let taken = |id: &str| self.def(id).is_some() || self.rt.get(id).is_some_and(|r| r.phase.active());
        let copy = (1..).find(|n| !taken(&manifest::exec_id(&job.argv, &repo, *n))).unwrap_or(1);
        let stage_name = job.stage.clone();
        let run = self.take_run_id();
        let x = manifest::Exec { dir, argv: job.argv.clone(), repo, copy, run, mem: Some(job.mem), env, timeout: None, no_timeout: false };
        let mut def = manifest::exec_def(x, &self.cfg.log_dir());
        def.label = format!("{} (from {})", def.label, job.from);
        def.description = format!("{} · from {}", def.description, job.from);
        def.place = Some(Placement { lanes: vec![SERVED.into()], remote, root, skipped: vec![], served: Some(Box::new(job)) });
        let id = def.id.clone();
        self.served_runs.push_back((stage_name, id.clone(), run));
        while self.served_runs.len() > SERVED_RUNS {
            self.served_runs.pop_front();
        }
        self.push_task(def);
        self.rt.insert(id.clone(), TaskRt { since: now(), ..Default::default() });
        // Nobody here follows it: the sender asks after it, and it goes on
        // whether or not the sender is there.
        let r = self.request_run(&id, Pending { run: Some(run), ..Default::default() });
        self.drop_exec(&id);
        Reply { task: Some(id), run: Some(run), ..r }
    }

    /// The run that took a stage, if one did: what a sender asks when the
    /// link went before the answer to its `serve_exec` came, so that a job
    /// that did start is followed and not run a second time elsewhere.
    pub(super) fn served_run(&self, stage: &str) -> Option<(String, u64)> {
        if let Some((_, task, run)) = self.served_runs.iter().rev().find(|(s, _, _)| s == stage) {
            return Some((task.clone(), *run));
        }
        // Taken before this daemon started: it is still on its way, or it
        // left its run's id beside its tree.
        let here = self.tasks.iter().find(|d| d.place.as_ref().and_then(|p| p.served.as_ref()).is_some_and(|j| j.stage == stage));
        if let Some(d) = here {
            let r = self.rt.get(&d.id)?;
            return Some((d.id.clone(), r.run.or_else(|| r.pending.as_ref()?.run)?));
        }
        let file = PathBuf::from(&self.serve.as_ref()?.work).join("runs").join(stage).join("run");
        let run = std::fs::read_to_string(file).ok()?.trim().parse().ok()?;
        Some((String::new(), run))
    }

    pub(super) fn serve_find(&self, stage: &str) -> Reply {
        if !stage_ok(stage) {
            return Reply::err(format!("bad stage {stage}"));
        }
        match self.served_run(stage) {
            Some((task, run)) => Reply { task: Some(task), run: Some(run), ..Reply::ok() },
            None => Reply::ok(),
        }
    }

    /// How a served run stands: its log from `offset`, and its end once that
    /// is all read. Runs file I/O, `runlog::find` fallback, and base64
    /// encoding on the worker pool so the event loop is never stalled.
    ///
    /// Read from the run's own log for as long as that is there: History's
    /// copy holds only the end of a long one, where `offset` means nothing.
    pub(super) fn serve_poll(&self, run: u64, offset: u64, mut stream: Stream) {
        let live = self.live_view(run);
        let logs = self.cfg.log_dir();
        let oom_hint = self.served_oom.contains(&run);
        self.workers.spawn(move || {
            let Some(view) = live.or_else(|| {
                let rec = crate::runlog::find(run)?;
                Some(RunView {
                    run,
                    log: manifest::exec_log(&logs, &rec.task, run).to_string_lossy().to_string(),
                    task: rec.task,
                    phase: Phase::Idle,
                    message: None,
                    ended: Some(RunEnd { outcome: rec.outcome, code: rec.code, message: rec.message, log: rec.log }),
                })
            }) else {
                write_reply(&mut stream, Reply::err(format!("no run {run} here")));
                return;
            };
            let copy = view.ended.as_ref().and_then(|e| e.log.as_deref());
            let (bytes, len) =
                read_from(Path::new(&view.log), offset).or_else(|| read_from(Path::new(copy?), offset)).unwrap_or((vec![], 0));
            let next = offset + bytes.len() as u64;
            let end = view.ended.as_ref().filter(|_| next >= len).map(|e| ServedEnd {
                code: if e.outcome == Outcome::Stopped { STOPPED_CODE } else { e.code },
                stopped: e.outcome == Outcome::Stopped,
                oom: oom_hint || e.message.as_deref().is_some_and(|m| m.contains("memory cap")),
                message: e.message.clone(),
            });
            let phase = match (&view.ended, view.phase) {
                (Some(_), _) => "done",
                (None, Phase::Queued) => "queued",
                (None, Phase::Waiting) => "waiting",
                (None, _) => "building",
            };
            let served = ServedPoll { phase: phase.into(), message: view.message, log: yard_core::serve::b64(&bytes), offset: next, end };
            write_reply(&mut stream, Reply { served: Some(Box::new(served)), ..Reply::ok() });
        });
    }
}

/// Up to `LOG_CHUNK` bytes of `path` from `offset`, and how long it is; None
/// when it is not there.
fn read_from(path: &Path, offset: u64) -> Option<(Vec<u8>, u64)> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if offset >= len || f.seek(SeekFrom::Start(offset)).is_err() {
        return Some((vec![], len));
    }
    let cap = (len - offset).min(LOG_CHUNK) as usize;
    let mut buf = Vec::with_capacity(cap);
    let _ = f.take(LOG_CHUNK).read_to_end(&mut buf);
    Some((buf, len))
}
