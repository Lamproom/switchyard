---
name: switchyard
description: Switchyard tasks and `.yard.toml` manifests. Use when adding, changing or fixing tasks for a repo on the Switchyard board, when a Switchyard task failed (red lamp) and needs diagnosing, or when work should happen later or on a schedule (a check tonight, a recurring job) instead of in this session or a scheduled agent.
---

Switchyard runs a repo's builds, launches and deploys from a board on the
user's desktop. Tasks live in a `.yard.toml` beside the code; the `yard` CLI
talks to the daemon that runs them. The full key reference is the manifest
section of
https://github.com/Lamproom/switchyard/blob/main/docs/design.md#manifest-reference
(or `docs/design.md` in a Switchyard checkout). Read it before using a key
that is not in the example below.

## Add or change tasks

1. Learn how the repo is really built and run: `package.json` scripts,
   `Makefile`, `Cargo.toml`, `project.godot`, the README, CI config.
2. No `.yard.toml` yet: run `yard add <repo dir>` to scaffold one from what it
   detects, then edit it. One already there: edit it in place.
3. Shape each task:
   - `steps` are the build, run in order; a failing step stops the task.
     A long-lived process (dev server, game window) goes in `run`, which
     starts after the steps succeed.
   - `heavy = true` for builds that eat memory or every core (compilers,
     bundlers, Gradle, engine imports). Heavy builds queue for one main line
     and run at idle priority. Add `mem` when the build has a known ceiling.
   - `confirm = "hold"` for deploys and anything that touches shared state;
     `"type"` for the destructive ones.
   - `check` for services that should answer after they start.
   - `retry` only for a step with a known crash (OOM kill, flaky importer),
     with a comment naming the cause.
   - `params` with `{name}` placeholders replace near-duplicate tasks.
   - `schedule` for jobs that should also run on their own (`"03:00"`,
     `"hourly"`, `"mon-fri 09:00"`, `"every 15m"` or five cron fields), with
     `catch_up = true` when a missed run should still happen, and
     `timeout = "20m"` (or `"90s"`, `"2h"`) when a hung run should fail
     instead of holding later slots. `image = "node:22-alpine"` runs the
     steps in a container of that image (task directory mounted in place,
     only the task's `env` passed) where the machine lacks a tool. Steps that
     must run in order belong in one task, not two schedules a few minutes
     apart. To move cron jobs over, `yard adopt cron` writes
     `tasks.d/cron.toml`; ask before the user's crontab lines are removed.
   - `target = "web"` (or `"deck"`, `"steam"`, any short lowercase word)
     on a task that deploys or installs the repo somewhere: its last good
     run's commit becomes what that place has. The word is all Switchyard
     learns; hosts and paths stay in the task's steps.
   - `shot = "out/frame.png"` for a task that produces a picture (relative
     to its dir, `{param}` and `~` supported): when a run finishes `ok` or
     `failed` and the file exists, Switchyard runs `lineside add` with
     `--from yard:<task>/<run>` and links the shot on its History card.
     Switchyard never grabs the live screen.
   - `errors` names the matchers for the toolchain (`rust`, `typescript`,
     `go`, `csharp`, `gradle`, `godot`, `python`, `generic`) so the log opens
     on the first real error.
   - Ids are the TOML keys (`[task.<id>]`) and unique across every manifest
     the user has.
4. Load and verify: `yard reload`, then `yard ls`. Done when every new or
   changed task is listed and `yard ls` prints no `!` problem line for this
   file (problems go to stderr).
5. A task missing with no problem line usually means the repo is outside the
   user's `scan` list. `yard add` says so when it is. Ask before editing their
   `config.toml`; a repo they cannot commit to takes an overlay in
   `tasks.d/` with an explicit `dir` instead.

Run a new task to prove it only when the user asks, and never a task with
`confirm` set. A guarded task is its owner's call: the daemon refuses to run,
book, restart or stop it unconfirmed, and `--confirm <id>` on `yard run` and
`yard stop` says they decided. Pass it only when the user told you, in this
conversation, to run that task; otherwise tell them it is ready and leave it.

```toml
[task.storefront]
tags  = ["projects"]
heavy = true
steps = ["pnpm install", "pnpm build"]
run   = "pnpm start"
check = "curl -fsS localhost:3000/health"
errors = ["typescript", "generic"]

[task.storefront.retry]
step = 2
on = "signal"        # the bundler gets OOM-killed on a cold cache
attempts = 3

[task.storefront-deploy]
label   = "storefront deploy"
confirm = "hold"
steps   = ["./scripts/deploy.sh {env}"]

[task.storefront-deploy.params.env]
default = "staging"
```

## Run something later or on a schedule

The user wants boring deferred and recurring work on Switchyard, where its
health and history stay on their board, and never on a scheduled agent:
agents run only while someone is talking to them. So when a plan says "check
tonight" or "every morning", and the check needs no judgment:

1. Write the check as a script or a task step that exits non-zero when
   something is wrong and prints the reason. If its result should become a
   todo, the script files it (for Waybill, `waybill add`).
2. Give it a task (an overlay in `tasks.d/` with an explicit `dir` works for
   anything outside a repo), then either:
   - once: `yard run <id> --at <when>`, where when is `18:00`,
     `tomorrow 08:00`, `fri 17:30`, `2026-11-24 08:00` or `in 30m`. A new
     `--at` replaces the old one; `yard stop <id>` cancels it.
   - repeatedly: `schedule = "03:00"` (or `"hourly"`, `"mon-fri 09:00"`,
     `"every 15m"`, five cron fields), plus `catch_up = true` when a missed
     run should still happen.
3. Verify: `yard ls` shows the task with `next <time>` (`once` for a
   one-off). A schedule in a repo's own `.yard.toml` shows "schedule is new:
   yard approve <id>" instead, and "changed" after you edit what it runs:
   approving is the user's call, so tell them what it runs and leave `yard
   approve` to them. Overlays in `tasks.d/` need none. Tell the user what will
   run and when.

Scheduled work may not need a person: no `broker exec --request` and no
secret that needs a grant (a touch, a phone approval) in its steps, since
nobody is there to give one. A scheduled run broker refuses fails with
"needed a broker grant for NAME, and scheduled work may not use one". Use
credentials that need nobody, or leave the job unscheduled and run it by
hand. Likewise an exec inside a scheduled run only goes to places marked
`unattended = true`; elsewhere it fails with "<place> needs an attended key:
scheduled work may not use it".

A failed run lights the user's bar and stays in History, and a slot that
passed without a run marks the task overdue there (`overdue` in `yard ls
--json`, outcome `missed` in `yard history`), so nobody has to look for it, and the user's `hooks.on_finish` (in `config.toml`, if set) may
file it as a todo; read that hook before promising what a failure does.

A systemd timer that already exists needs no task: a `[[timer]] unit =
"<name>"` entry in the user's `config.toml` (ask first) puts its health on
the board. A task on another machine running Switchyard (a `[[peer]]` in
the user's config) is `<peer>.<id>` here: `yard peers` shows each machine,
`yard log rime.<id>` reads its log over the link, and `yard run rime.<id>`
works only while the user's attended key is granted; schedule work on the
machine that does it, never from here. A check that something is up (a site, a port, a host, a script's
verdict) is a probe, not a scheduled task: a `[probe.<id>]` table in a file
in `tasks.d` with one of `http`, `tcp`, `ping` or `cmd` (and `every`,
`fails`, `after`, `keyword`, `cert_days`). It records only changes, hands
them to the user's `hooks.on_probe`, and `yard probes` shows where each
stands. Only work that needs judgment at that later time belongs to an
agent, and then the user starts it.

## Heavy commands: yard exec

Run heavy one-off work (test suites, engine exports, release builds, batch
sims) with `yard exec -- <command>` instead of running it directly: it
queues on the main line, waits for free memory, runs capped, and lands in
History with its log. Leave out `--mem`: the cap is learned per command from
its recent peaks (half again the most plus 1 GB, 2 GB at least; 16 GB for a
command never seen), and a memory kill doubles the next run's. A smaller cap
lets more jobs share a place, so pass `--mem` only for a run you know needs
more than its history says. Output and exit code come back as if the
command ran in place, also when the daemon restarts meanwhile; an interrupt or
timeout stops the run, and a caller killed outright (SIGKILL) loses its place
in the queue or has its running exec stopped after a 10-second reconnect grace.
Pass `-t, --timeout <span>` (`90s`, `20m`, `2h`, or `never` to opt out) to set
a wall-clock limit; otherwise `[mainline].exec_timeout` (default `4h`) applies.
A run with no output and smoothed CPU below 2% for 20 minutes (or no output
in a remote `sync`/`image`/`output` step) shows as stalled, and a run with no
output for 1 hour (`[mainline].stall_silent`) shows as stalled even while
burning CPU; after 2 hours it is stopped and fails ("stalled: ...; stopped"):
look for a test waiting on a socket, lock, child, or busy loop. The arguments reach the program as they are, so a pipeline or `&&`
needs `-- sh -c '...'`. Exit 125 means Switchyard could not run it, 130 that
it was stopped. Stdin is not passed through, so commands fed by a pipe or
heredoc run directly. Inside a Switchyard task's steps (`YARD_TASK` set) run
commands directly: queuing again would wait behind your own task.

A check (a test suite, `make check`, a pre-push hook's checks) takes
`--once`: it is skipped, exit 0, when the same command already passed in the
same folder on the same files (git's working tree, uncommitted and untracked
files included), so a check run while working is not run again at push.
Leave it off anything whose output is the point (an export, a sim). A job
whose usual run is under five minutes and whose memory is learned passes
jobs waiting ahead of it, so short checks rarely wait.

## Heavy commands on places

A repo whose `.yard.toml` has a `[remote]` table sends its execs to places
(peers with Docker, listed as `[[place]]` in the user's config, with a
`[serve]` table in their own): the working tree, uncommitted changes
included, goes there over the peer's attended link, the command runs
in the repo's image, its output streams back with its exit code, and
`[remote].outputs` come back into the exec's directory, failed runs included.
Sync, image and output notes go to stderr in `===== sync =====` style
sections; stdout is the command's own. Only the variables `[remote].env`
names reach the job, so pass settings through those; volumes are read only
at `$YARD_VOLUME_<NAME>`. The stderr line `yard: <place> down (<why>),
running on <other>` says where it went; `yard: nowhere to run it: ...` with
exit 125 means no place could take it (`yard places` shows why, and
`--here` runs it on this machine; `--json` adds whether each is `full`, the
cores each job uses and when it was down this hour). A job killed for memory says `killed: hit
the <cap> memory cap on <place>; its next run asks for <more>`: rerun it as is, the next
cap is raised already (with an explicit `--mem`, raise that instead). `exit N ..., after a process
in it hit the <cap> memory cap` means a helper was killed and the command failed on its own:
read its log for the real failure; the next cap is raised too. `yard places` shows each job's
cap against its use and peak.
A command that names a path a place lacks (a binary or data copied to /tmp, the repo by its
absolute path, `../elsewhere` outside `[remote].also`; a volume's `[here]` folder passes) fails at
once with exit 125 and the path:
move the file into the repo or an `also` folder, give repo paths relative to it, or run it with
`--here`. `--on <place>` picks one place. The tree leaves out what git ignores, so a
build cache starts cold on a place unless `[remote].caches` names it: each
listed folder is kept on every place between runs and shared by the repo's
clone and worktrees (cargo's `target` is safe to share; check a tool's
locking before sharing its cache between parallel runs). A job that reads a
folder outside the repo (a sibling repository's data) gets it through
`[remote].also`: the folder goes along as it is on disk and is mounted read
only where its relative path leads from the tree, so `../data` still works.

```toml
[remote]
image = "docker/yard.Dockerfile"   # relative to the repo, its build context
outputs = ["work"]                 # relative to the exec's directory
env = ["SEED"]                     # caller variables the job gets
caches = ["target"]                # relative to the repo, kept on each place
also = ["../other-repo/data"]      # folders outside the repo, sent along, read only
volumes = ["roms"]                 # each place must offer these
places = ["frost", "here"]         # order; "here" lets it spill to this machine
```

Places and their limits are the user's config (`[[place]]` here, `[serve]`
on the place): ask before adding one. A run there goes on while the link is
down; `switchyard: lost <place> (<why>), trying again` in the log means the
exec is waiting to reach it again, not that the job failed.

## Where each build is

Tasks with a `target` say what each place has. To answer "is the deck
current?" or to catch places up:

1. `yard where --json`: one row per repo, each target with `state` (`head`,
   `head+dirty`, `behind`, `failed`, `never`), `sha`, `dirty` (uncommitted
   changes it was built with), `behind` (commits), `at` and `failed` (the
   message). Only `head` is current.
2. To catch a place up, `yard run` its task (the `task` field) and poll
   `yard ls --json` as below. A task with `confirm` set waits for the user.
3. A deploy you did outside Switchyard (a script by hand): record it with
   `yard mark <task>` (head) or `yard mark <task> --commit <sha>`; a try that
   could not reach the place with `yard mark <task> --failed "<why>"`.

## Diagnose a failed task

1. `yard ls --json` and find the task with `"phase": "failed"`. Its `error`
   field holds the first real error, with file and line when the matcher
   found them.
2. `yard log <id> -n 200` for the context around it. `yard history <id>
   --json` shows whether it failed the same way before; exits at 128 or above
   are signals (an OOM kill shows up this way).
3. Fix the cause in the code or the manifest. A build killed for memory
   wants `mem` raised or `heavy = true`, not a retry.
   The lamp stays red until the user opens that log on the board or
   acknowledges it, or the task passes; reading it with `yard log` clears
   nothing. Leave `yard ack` to the user.
4. Rerun with `yard run <id>`. It returns at once; poll `yard ls --json` until
   the task's `phase` is `ok`, `running` or `failed`. Done when it is `ok` or
   `running`, or when a failure is explained to the user with the error line.
