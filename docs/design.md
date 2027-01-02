# Switchyard design

Switchyard is a dispatch board for developer tasks on a Wayland desktop. A
task is anything you run on purpose and want to watch: a build that launches a
game, a deploy, a test suite, a one-line script that rotates the wallpaper.
Switchyard runs each one in its own systemd unit, keeps its state and log,
stops heavy jobs from starving the machine, and shows all of it on a panel that
springs out of the bar icon you clicked.

This document is the reference for how it works and why. The README is the
tour; this is the spec.

## Goals

1. **One place for tasks.** Adding a task means writing a few lines of TOML
   next to the code. No bar config edits, no bar reloads.
2. **State you can read at a glance.** Every task has a lamp: idle, queued,
   building, running, ok, failed. The bar icon carries the aggregate.
3. **Failures that explain themselves.** The log opens on the first real error,
   which you can copy or open in your editor.
4. **A machine that stays usable.** Heavy tasks take turns on a "main line",
   only start when enough memory is free, and run capped at idle CPU
   priority. Builds that turn out light share the line instead of making
   the rest wait.
5. **Motion that helps.** The board grows out of the clicked icon, tiles
   arrive in order, and state changes fade instead of jumping.
6. **Know where each project stands.** The optional Inspection tab shows
   what every repo in a folder needs from you (unpushed work, merged
   worktrees, rule breaks) and puts the fix one key away.

## Non-goals

- **Not an app launcher.** Use Concourse, fuzzel, rofi or anything else for that.
- **Not a bar.** Switchyard is one module in your existing bar.
- **Not CI.** It runs things on your own machines (this one, its peers and
  their places) for you to look at.
- **Not a system monitor.** Probes say whether something answers (a page, a
  port, a host, a command) and tell only changes. There are no metrics or
  graphs, and memory shows for its own tasks only.

## Vocabulary

| Term | Meaning |
|---|---|
| Task | A named unit of work with a working directory, optional build steps and an optional long-running `run` command. |
| Steps | Commands run in order before `run`. A failing step stops the task. Steps are the "build" phase. |
| Run | An optional long-running command after the steps succeed, such as the game window or a dev server. |
| Exec | A command run with `yard exec`: a heavy task of its own while it waits and runs. |
| Heavy | A task whose steps need the main line. Heavy builds run one at a time unless the ones running are light. |
| Main line | Where heavy builds take turns, guarded by a free-memory check and a shared core budget. |
| Schedule | When a task runs on its own: `hourly`, `03:00`, five cron fields. |
| Overdue | A scheduled run did not happen, and none has finished since. |
| Approval | Saying a repo's schedule may run unattended as it stands. |
| Target | The place a task delivers its repo to, in one word. |
| Watched timer | A systemd timer someone else installed, shown as a read-only tile. |
| Acknowledge (ack) | Saying you have seen a failure, which puts its red lamp out. |
| Board | The panel window. |
| Overview | The tab the board opens on: the whole main line, what needs you, the next scheduled runs and the pinned tasks. |
| Strip | One task's runs as bars, in History. (Also the row of recent tasks, and the main line above the tiles.) |
| Shelf | A dense list for tasks you rarely run, CLI tools and key binds. |
| Chip | A tag filter on the Tasks tab: a `[[tab]]`, or a tag no `[[tab]]` covers. |
| Inspection | The optional tab with one row per repo under `inspection.roots`. |
| Finding | One thing a repo needs from you, from one rule, at one severity: `act`, `tidy` or `info`. |
| Family | A group of rules that read the same source: git, house rules, releases, disk, custom checks, forge. |

## Architecture

```mermaid
flowchart LR
  M["Manifests<br/>.yard.toml, tasks.d, script headers"] --> D["yard daemon"]
  D -- "supervisor" --> U["systemd units, process groups<br/>or Job Objects, one per phase"]
  U -- "progress, exit" --> D
  D <-- "local socket, JSON lines" --> B["yard-board (GTK4 layer-shell)<br/>or yard-tray (egui + tray icon)"]
  D <-- socket --> C["yard CLI"]
  D -- socket --> W["yard bar<br/>waybar module"]
  B -. "anchor from" .-> H["Gantry · compositor IPC"]
```

There are three binaries:

- **`yard`**: the daemon (`yard daemon`), the CLI, the bar module (`yard bar`),
  `yard setup` and the in-unit runner (`yard __build`, `yard __launch`). No
  GUI dependencies. Runs on Linux, macOS and Windows. On Linux `yard setup`
  writes and enables its systemd user units through bar-anchor's `setup`, as
  every app in the suite does.
- **`yard-board`** (Linux): the GTK4 layer-shell panel. It connects to the
  daemon and stays resident while hidden, so opening it is only an animation.
- **`yard-tray`** (macOS, Windows): one resident process with a tray or menu
  bar icon whose lamp is the aggregate state, and a hidden egui board window
  that opens at the icon, sized to its panel.

### The daemon

A single event loop owns all state. Client connections, runner reports and a
one-second timer push events into one channel, so there are no locks around
task state.

Every task phase runs under a **supervisor**, picked per platform (override
with `SWITCHYARD_BACKEND=process` on Linux):

| Backend | Where | Memory cap | Priority | Usage from |
|---|---|---|---|---|
| systemd | Linux with a user manager | `MemoryMax`, kernel-enforced | `CPUWeight=idle`, nice | the unit's cgroup |
| process | macOS, Linux without systemd | daemon kills the process tree past the cap | macOS background QoS (`taskpolicy -b`), nice | the process tree |
| job | Windows | Job Object `JobMemoryLimit`, kernel-enforced | `IDLE_PRIORITY_CLASS` | job accounting |

Every backend leaves tasks running if the daemon exits, and the daemon picks
them up again from the runs file: by unit name, by process group, or by
reopening the named job (whose name lives as long as a handle to it does, so
the runner holds one). A process group is only taken for ours when the process
that leads it started when the runs file says, in the same boot: its number
alone may belong to something else by then.

When a phase ends, what it left running ends with it: the unit's cgroup, or on
the process backend its process group. Stopping on the process backend also
reaches children that moved to a session of their own, as far as they can be
found (by parentage, or by the run's `YARD_RUN` in their environment).

On Linux with systemd a phase looks like this:

```
systemd-run --user --unit switchyard-<task>-<run>-build \
  -p OOMPolicy=continue -p KillMode=control-group -p TimeoutStopSec=10 \
  -p MemoryMax=12G -p MemorySwapMax=0 -p CPUWeight=idle -p Nice=19 \
  --working-directory <dir> -- yard __build <spec.json>
```

A run sent on to another place because its first could not be reached keeps
its number while its first unit may still be ending, so the second try is
`switchyard-<task>-<run>.2-build`, and so on.

The phase's environment is not on that command line, nor in the unit's
properties, where others can read it: the daemon writes it to a file of mode
0600 next to the spec, and the runner reads and deletes the file before it
does anything else.

Why supervised phases instead of plain child processes:

- A restart of the bar or the daemon never kills a running game. The daemon
  re-adopts live units on start from `$XDG_RUNTIME_DIR/switchyard/runs`.
- Memory caps and CPU weight are the kernel's job, applied to the whole
  process tree.
- Memory and CPU use come straight from the unit's cgroup files, so watching a
  task spawns no processes.

The build phase and the run phase are separate units. The build gets the heavy
limits (idle CPU, nice 19, memory cap). The run phase gets normal priority,
because nobody wants to play a game at idle CPU weight. The main line is
released the moment the build phase ends, so a running game never blocks the
next build.

### The runner

`yard __build` runs the steps in order. For each step it writes a marker line
to the log (`===== step 2/3: import =====`), runs the command through the
configured `shell` (bash on Linux and macOS; pwsh, powershell or cmd on
Windows) with stdout and stderr appended to the log, applies the retry policy
and reports progress over the socket. An exec's command is run directly,
program and arguments as given, with no shell in between. When the runner
finishes it writes an exit file, reports the result and exits 0, so its unit
ends well and systemd forgets it.

With `OOMPolicy=continue` an out-of-memory kill takes the process that ran out
(the compiler, the test), not the runner, which then reports it: that is how
the lamp says "killed: hit 12G memory cap" instead of just turning red. The
steps run with a higher `oom_score_adj` than the runner, so the kernel takes
them first. If the runner itself vanishes without an exit file, the daemon
asks systemd for the unit's `Result` and `OOMKills`. Such a unit stays in the
failed state until then (there is no `--collect`), and the daemon clears it
once it has read why.

`yard __launch` runs the `run` command. It pipes the output through itself so
it can apply **watch rules**: regexes that raise a throttled notification when
a line matches, for runtime errors or anything else you want to hear about
while the window is open.

Both phases share a scratch directory, exported as `$YARD_SCRATCH`, so a build
step can hand a value to the run command (for example a mirror path).

**Containers.** A task with `image = "node:22-alpine"` runs each step in a
container of that image on this machine, for tools the machine lacks (Node on
a NAS, whose system image cannot take packages): `docker run --rm --init`
with the task's directory mounted at the same path and as the working
directory, this user's uid and gid (with `HOME=/tmp`, which the image has no
entry for) unless the daemon runs as root, `sh -c` for a string step and the
argv as given for an exec-style one. The container gets the task's own `env`
and `YARD_TASK`, `YARD_RUN` and `YARD_TRIGGER`, passed by name so no value is
on a command line; not the rest of the daemon's environment, whose `PATH` and
`HOME` are the host's. Docker runs the container outside the unit, so the
task's `mem` goes to `--memory` as well. The image is pulled on first use,
into the log. Each container is named `yard-<owner>-<task>-<run>-<step>-<try>`
and labelled with the daemon's owner (as on places), the run and the task.
Docker hands the unit's stop signal to the container, so a stop or a
timeout stops it; a container that outlives its runner (killed past the
grace) is removed when the daemon hears the run end. `run` is not
containerized (`image` with `run` is a problem on the board): a server
belongs on the host or in an app of its own. Linux and macOS; on Windows a
step with `image` fails saying so.

### State machine

```
idle -> queued -> waiting (memory) -> building -> running -> ok -> idle
                                         |           |
                                         v           v
                                       failed -> idle (acknowledged)
```

- `queued`: a heavy task waiting for the main line.
- `waiting`: at the head of the queue, held because available memory is under
  `mainline.min_free`.
- `ok` is shown for `ok_flash` seconds (default 6), then the tile returns to
  idle with "ok 2m ago" as its last result.
- **Acknowledge.** A failure stays red, on its tile and in the bar, until one
  of these: `a` in its log, `yard ack <id>`, a right click on the signal (`yard
  ack`, every failure at once; on macOS and Windows its menu), a later run that
  passes, or someone opening that task's log on the board: a click, Enter or
  its letter on the red tile, "Open log" in its variants, its job on the main
  line, `t` in the log. Nothing else does. Opening and closing the board is not
  reading a log, nor is the log a board opens by itself on a fresh failure (the
  newest, once), nor `yard log`, nor a rerun that gets stopped. The failure is
  kept in `state.json`, so a restart, a logout or a manifest that is gone for a
  moment does not put the lamp out. An acknowledged tile is idle with "failed
  6m ago" as its last result, and a click runs it again.
- Clicking a task that is building does nothing but say so. Clicking a task
  that is running restarts it, or with `rerun = "ignore"` says that it runs.

### The main line

Heavy builds are scheduled FIFO. Before the head of the queue starts, the
daemon reads `MemAvailable` from `/proc/meminfo` and holds the task while it is
below `mainline.min_free`. Each heavy build gets `MemoryMax` from the task, or
for an exec without `--mem` what it was seen to need (see "What an exec asks
for"), or `mainline.mem`; `MemorySwapMax=0`, `CPUWeight=idle` and nice 19.
Non-heavy tasks never wait.

"Heavy" says what a build might need, not what it does, and every `yard
exec` is heavy. So the line watches each build's CPU (averaged over about
20 seconds) and lets the head of the queue start beside the builds already
running when all of these hold:

- fewer than `mainline.max_jobs` builds are on the line;
- every build there is judged: it has a good build on record, or has run
  for two minutes, long enough to get past a compiler's single-threaded
  start. A build's load is what its recent good builds usually used at their
  busiest (the median), or what it uses now (about 20 seconds' average),
  whichever is higher;
- those loads, plus what the head usually used on its recent good builds
  (none on record counts as nothing), come to at most `mainline.share_cores`
  plus 10% slack. Cores are counted at the usual with that small margin, not
  the most, because cores are shared by weight and a hair over only costs a
  hair of speed, while too much memory kills one: memory below stays strict
  and is counted at its most. Before this, a test suite that once
  filled the cores while compiling counted as a whole-machine job forever,
  and with the default of 4 the line ran one build at a time nearly always
  (2026-12: 222 hours waited for 61 hours built in a week);
- `MemAvailable` covers `min_free`, plus the head's memory cap, plus what each
  build on the line may still grow by: up to half again the most it has used, in
  this run or a recent good one, and never past its cap (the whole cap while
  it has no good build on record and has run under two minutes).

An exec nobody has seen, whose cap is the default, counts as 4 GB here and on
a place, not as its whole cap: of 700 such jobs in four days of 2026-12, nine
in ten stayed under 2.6 GB, and they waited 45 hours between them for 16 GB
each. Its cap stays the default. A clean build that ends within 5 seconds may
be over before it was measured; it goes on record as one core and 256 MB, so
it has a record next time. On a place, whose Docker is asked every 5 seconds,
a command between 5 and 15 seconds that was not measured goes on record as
one core and 1 GB. A place says 0 for a job it has not measured, which is
never taken for a reading.

Heavy builds are FIFO with one exception, the quick lane: a job whose
usual run (the median of its last clean ones, or for an unseen `yard exec`
variant, the slowest sibling's median in the same command family and repo) is
at most `mainline.quick` seconds (default 300) and whose memory is known
(learned from its runs, its siblings, or asked for with `--mem` or `mem`) may
start past jobs that wait ahead of it, whenever a lane has room for it by the
rules above, where a build too new to judge counts at the cores it uses now
instead of closing the lane. A waiting job holds its
lanes against everything else behind it. Before this, a 20-second test suite
could wait five hours behind a batch job that waited for memory; quick jobs
end long before the one they pass would have started, so it loses minutes at
most. `quick = 0` keeps the queue strictly in order.

A newcomer is too new to judge, so longer jobs join one at a time. A single-threaded
test suite no longer holds a four-second test and a release script behind
it, and a build that fills the cores still runs alone. `share_cores = 0`
keeps one build at a time.

Both boards show the line as a strip above the tiles while anything is on
it, and for an hour after the last run so the timeline can look back. On
the Overview (see Board) it is always shown, both views at once. Its
header has the memory the line's builds use against their caps, how many
jobs wait,
when the line should clear and how many of those times are guesses. With
nothing on the line it turns grey and reads "Main line idle" with when the
last run ended, how many ran this hour and the time spent waiting. A switch
at its right (or ctrl+l) picks one of two views, and the board starts on the
train:

- **Train.** Just the header while the line is idle; otherwise one car per job: the builds on the line first (elapsed time, its
  step, a bar against its usual time), then each waiting job in order with
  how long it has waited and how long it usually takes. A car that has
  waited 5 minutes turns red. The repo or agent session an exec came from is
  its second line, without the session folder's date.
- **Timeline.** One row per job over the last hour (at most 10 past runs),
  then the builds on the line and the queue projected past "now": hatched while
  waiting, solid while running (green ok, red failed, grey stopped), dashed
  for what is projected. Its headline is the time waited for the line this
  hour, the worst wait, and when it clears.

With places configured (see Places) the strip changes shape; without any it
is exactly as above:

- **Train: depots.** One small card per place, then one for here (always
  shown). A place has a card while it has jobs, is down, or ran anything in
  the last hour; `[mainline] show_idle_places = true` gives every place one,
  and its track, all the time. Each card lists up to three running jobs
  (name, repo, elapsed, a thin bar against the usual time while within it,
  and amber elapsed time without a clamped bar when overrunning), then
  waiting jobs ("next", "#2 · 4:12"; two when fewer than three run, one
  when three or more do). Clicking "+N running" or "+N waiting" expands the
  card in place until the drawer closes (a hidden waiter past 5 minutes
  turns the count red), and hovering lists the hidden jobs. A load meter
  and active count sit in its corner (its jobs against `max_jobs`, or on a
  place their cores against `cores`, whichever is more; "full" when the
  scheduler found no room there), and when the hour has runs a foot shows
  up to 16 ticks (green ok, red failed) with "N this hour", or "✕ 20m ago"
  when the latest one failed. A down place's card turns red, its reason as
  the body with how long it has been down and when it is tried again. A
  queued job one of whose places is down waits on a red dashed row below
  the cards, with each lane's state ("hoarfrost full · rime down").
- **Timeline: tracks.** One track per card instead of one row per job: solid
  bars for runs, dashed for what is projected (each lane's queue after its
  first job should end), a red ✕ after a failure, red hatching while a place
  was down, and runs that overlap on up to three non-overlapping lines.
  Bars that do not fit on those lines are counted in the track's left
  column ("+N running", "+N run +M", or "+N more", red if any failed), with
  hover listing them, so overlapping bars never paint over each other. Jobs
  waiting for no place get a "waiting" row, hatched red from when they were
  asked for. A place that is down adds a red line under the header with its
  reason. When places are active, the main line header shows the fleet
  running count alongside `here` memory and the projection summary, and
  Overview's timeline header omits the repeated `clears in` and guess
  count.

Everything else (which job, its place, exit code and first error, usual
time, cores in use) is in each job's, bar's and foot's hover, and a click
opens the log as a car's does.

Clicking a car or a row opens that task's log. Projections use each task's
typical run (the median of its last ten clean ones); a job with none counts
as 5 minutes and is marked as a guess. `yard_core::line::plan` computes both
views, so the two boards agree. The snapshot's `mainline` carries what they
need: `asked` (when each job on the line was asked for) and `recent` (heavy
runs that ended in the last hour, kept in memory by the daemon and reloaded
from the history when it starts).

### Schedules

A task with `schedule` also runs on its own. The daemon is the clock: on its
one-second tick it starts every task whose time has come exactly as a click
would, so a scheduled run gets the same unit, log, error matchers, History
record and lamp, and a heavy one queues for the main line like any other.
Building the clock into the daemon keeps one source of truth and works the
same on Linux, macOS and Windows; there are no generated timers or crontab
entries to drift out of step.

| Written | Runs |
|---|---|
| `hourly`, `daily`, `weekly`, `monthly`, `yearly` | at the start of each, as cron's `@hourly` and friends (the `@` is optional) |
| `03:00` | every day at that time |
| `mon-fri 09:00`, `sat,sun 10:30`, `weekdays 08:00`, `weekends 10:00` | on those days at that time |
| `every 15m`, `every 2h` | cron's `*/15` and `0 */2`: counted from the top of the hour or from midnight, so the times are the same every day |
| `30 3 * * *` | five cron fields: minute, hour, day of month, month, day of week, with lists, ranges, steps and names |

Times are local wall-clock times, as in cron. A time that a daylight saving
change skips does not run that day; one it repeats runs once. A schedule that
does not parse, or never comes round (`0 0 31 2 *`), is a problem on the board
and leaves the task runnable by hand.

- **Missed runs.** A slot more than two minutes late (the machine slept
  through it, the daemon was down) is skipped, as cron would. With `catch_up =
  true` it runs once instead, and when the daemon starts, a `catch_up` task
  whose slot came round since its last run (from `state.json`) runs once at
  once. That covers a logged-out night: the default user unit is part of the
  graphical session, so nothing runs while you are logged out, and catch-up
  runs it at your next login.
- **Overlap.** A slot that comes round while the last run is still going, or
  still queued, is skipped. A scheduled run never restarts a running task.
- **Overdue.** A skipped slot is a History record with the outcome `missed`:
  no failure, no hook, no part of any duration or of the week's figures, and
  one per gap, however many slots it took (the 29 an `every 15m` task slept
  through, or all those one long run was in the way of). Its task is overdue:
  an amber triangle for a lamp, "missed 03:00" or "missed 29 runs since 03:00"
  on its tile and in `yard ls` (`overdue` in JSON), and the bar's class is
  `overdue` while nothing failed, builds or waits, its text the icon and `!`.
  (The bar counts more than tasks: a probe that is down makes it `failed`, and
  a file with a problem `overdue`. `yard status --json` has them as `down` and
  `problems`.)
  That lasts until a run of it finishes, ok or failed, or someone acknowledges
  it (`yard ack`, a right click). The slot planned next is kept in
  `state.json`, so the next daemon knows of one that passed while there was
  none, and still runs one that is less than two minutes late.
- **Clocks.** Every slot is worked out again when the timezone changes or the
  clock goes back three hours or more; less than that repeats nothing. A slot
  more than a year back is a clock that was set, and no missed run.
- **Approval.** A schedule in a repo's own `.yard.toml` runs only after `yard
  approve <id>`, once: what it runs while nobody looks came with a clone or a
  pull. The approval is for everything the manifest makes it run (directory,
  shell, `env`, steps, `check`, `run`, `clean`, parameters, variants, the log's
  path), kept in full in `approvals.json`; change any of it and the schedule
  waits again, while another time, label or tag changes nothing. It does not
  cover what is in the files those commands call. Until then the tile says
  "schedule needs approval", a problem and a bare `yard approve` say what would
  run, the slot it would have run in is a missed run, and running it by hand or
  with `--at` works as ever. Overlays, scripts and the config are the user's
  own and need none. An upgrade from a version without approvals takes over
  every schedule there is at its first start (that of a manifest which does not
  parse just then, when it does); a new install takes over none, and neither
  does a file that is lost or damaged later (`approvals.started` tells them
  apart).
- **Noise.** `notify = "auto"` only announces successes of runs you started
  by hand; nobody is waiting on a scheduled one. Failures notify and light the
  bar lamp as usual. On Linux, each task's active failure notification ID is
  stored in `state.json`: repeated failures replace it in place, and passing
  green or acknowledging (`yard ack`) closes it via `CloseNotification`.
- **On the board.** An idle tile's line ends with the next run ("ok 2h ago ·
  next 03:00"), and `yard ls` prints the same. A scheduled task is never
  offered the stale Shelf hint.

**One-off runs.** `yard run <id> --at <when>` books a single run of a task:
`18:00` (the next one), `today 18:00`, `tomorrow 08:00`, `fri 17:30` (the
next Friday), `2026-11-24 08:00` or `in 30m` (also `in 2h`, `in 1d`). The CLI
turns that into unix seconds and sends `run_at`. A task holds one booking at a
time; a new one replaces it, and `yard stop <id>` cancels it while the task is
not running. Bookings live in `state.json`, so they survive a restart, and one
that falls due while the daemon is down runs as soon as it is back, however
late: someone asked for it. At its time the run starts like a click with the
booked params and variant; a task still building or queued then gets it when
that is over, a running one restarts, and one with `rerun = "ignore"` gets it
when its run has ended. The booking stays until the run has started or is in
the queue file, so a daemon killed in between starts it again. It is dropped
only when its task is gone, which a file that does not parse does not mean. It
counts as scheduled (quiet on
success, `trigger: schedule` in History), and the tile reads "next 18:00 once"
until then.

A task with a `confirm` guard is confirmed when it is booked, and then runs
unprompted, as its schedule does.

This is how deferred work belongs on the machine: a check that needs no
judgment ("did last night's backup pass?") is a script run once or on a
schedule, whose result lives on the board, rather than an agent woken later to
look.

`yard adopt cron` reads `crontab -l` (or `--from <file>`) and writes
`tasks.d/cron.toml` with one scheduled task per job, tagged `scheduled`, with
`catch_up = true` in its `[defaults]`. Each task's id comes from its script's
name, its description from the comment above the line. `NAME=value` lines
become the tasks' `env`, except cron's own (`MAILTO`, `SHELL`, `CRON_TZ`).
Lines it cannot carry over (`@reboot`, a `%` in the command) are written as
comments with the reason. It never edits the crontab and never overwrites an
existing `cron.toml`; it prints the lines to remove once the tasks have run,
since until then cron and Switchyard both run them. `--print` shows the file
without writing it.

### Watched timers

Timers that other repos or the distro install (a backup pull, a certificate
renewal, a btrfs scrub) keep their own units; Switchyard only watches them.
Each `[[timer]]` in the config becomes a tile with the same lamp, last result,
next run, log and History as a task, on Linux; elsewhere the entries are a
problem on the board.

- **Reading.** Every 30 seconds (every 2 while one is running) a worker
  thread runs `systemctl show --timestamp=unix` for all watched timers and
  their services at once: the user manager first, the system manager for the
  rest. A name neither knows is a problem on the board.
- **Runs.** A service that is running lights the tile as running. One that
  finished after the last run History knows of becomes a History record
  (`trigger: timer`) whose log is the service's journal for that run, read
  with `journalctl -o cat` so the error matchers find the first real error.
  A failure turns the tile red and lights the bar; it notifies only when it
  finished in the last five minutes, so an old failure found at start does
  not pop up.
- **Since boot.** systemd forgets a service's last run at reboot, so a timer
  that has not fired since shows its next run and whatever History already
  holds.
- **Acting.** Running a watched tile starts its service now with
  `systemctl --user start --no-block`, and stopping stops it. System units
  need root, so for them the board says the command instead. Switchyard never
  edits, enables or disables a unit.
- **One tab.** `[[timer]]` tiles default to the tag `scheduled`, the one
  `yard adopt cron` writes, so everything that runs on its own shares a chip;
  a `systemd` badge marks the ones Switchyard only watches.

### Hooks

`hooks.on_finish` in the config is a command the daemon runs, through the
configured shell, after every run that finished ok or failed (not one that
was stopped, nor one that was missed): tasks, scheduled and one-off runs, `yard
exec` runs, `yard mark`s and watched timers alike. It
is how a result leaves the board, for example to file a todo when a nightly
job fails and close it when the job passes again. Only the global config can
set it, never a repo's manifest.

The command gets the daemon's environment plus:

| Variable | Value |
|---|---|
| `YARD_TASK`, `YARD_LABEL` | the task id and its tile name |
| `YARD_OUTCOME` | `ok` or `failed` |
| `YARD_TRIGGER` | `manual` (the board, the CLI, `yard exec`), `schedule` (a `schedule` or `--at`), `timer` (a watched timer) or `mark` (`yard mark`). An exec's `YARD_TASK` starts with `exec.` |
| `YARD_CODE`, `YARD_MESSAGE`, `YARD_ERROR` | the exit code, the short reason ("exit 3 in step 1 of 1") and the first error line |
| `YARD_LOG` | this run's own copy of its log |
| `YARD_RUN`, `YARD_STARTED`, `YARD_ENDED` | the run id and its times in unix seconds |
| `YARD_TAGS`, `YARD_DIR` | the task's tags (space-separated) and directory |
| `YARD_PEER` | the machine a copied run ended on (see Peers); empty for this machine's own |

`hooks.on_missed` runs the same way for each `missed` record (one per gap,
however many slots it took; see Overdue), with the same variables:
`YARD_OUTCOME` is `missed`, `YARD_TRIGGER` `schedule`, and `YARD_MESSAGE`
says which slots ("the 03:00 run did not happen: the machine was asleep").
A job that must run can tell someone it did not, as `on_finish` tells of a
failure.

**Timeouts.** A task's `timeout` (`"90s"`, `"20m"`, `"2h"`, `"1h30m"`)
limits its steps: past it the run is killed and fails with "ran past its 2h
timeout", so a hung job is a failure the hooks hear of rather than a quiet
run that holds every later slot (a slot finding it still going is missed).
A server's `run` is not limited, only its build.

**Stalls.** A heavy build (every exec among them) that goes
`mainline.stall` (default 20 minutes) with no new line in its log and
smoothed CPU (averaged over the last 20 samples, so a single brief spike does
not wipe quiet time) under 0.02 of a core is stalled: a test waiting on a
socket, a lock or a child that never comes. A setup step on a place (`sync`,
`image`, `output`) with no output and no CPU reading also counts toward
`stall`. A heavy build that keeps burning CPU (or runs outside setup with no
CPU reading on a reachable place) with no new log line for
`mainline.stall_silent` (default 1 hour) is flagged stalled with "no output"
so busy-spinning hangs are caught too. Its tile says "stalled 25m" after its
elapsed time, its message (and so `yard exec`'s stderr) "stalled: no output
or CPU for 25m" (or "stalled: no output for 1h", or "stalled: no output in
sync for 25m"), and `stalled` in the snapshot says since when. The line
counts it at the cores it uses rather than its usual ones, so it no longer
keeps a place full; its memory still counts. After `mainline.stall_stop`
(default 2 hours; at least `stall_silent` for a silent busy-spin) of that it
is stopped and fails saying so, which the hooks hear of, and `yard exec`
exits with the code it was killed by. New output resets both quiet timers,
and sustained CPU resets the idle-CPU timer. Each look counts at most 5
seconds, so a machine that slept adds none; a reading that is missing
outside setup freezes the idle-CPU timer instead of resetting it (and pauses
silent tracking while a remote place's peer is unreachable). A task with its
own `timeout` (including `yard exec --timeout`) is held to that and only
flagged. A place counts its served runs the same way but leaves the stop to
the machine that sent them, which sees the same quiet through the place's
CPU and the log it copies.

Not a timeout learned from a command's usual time: the same `cargo test`
took 6 seconds warm and 70 cold in one evening, and a batch capture runs
for hours while it works. In 2026-12 a `cargo test` hung at 0% CPU on
hoarfrost for 61 hours (a test joined a thread that waited in `accept`);
counted at its usual 1.08 cores it kept the place `full` for a 13-core
capture, and every exec routed there queued for hours.

Each hook runs off the event loop with a minute to finish (past it, the command and
everything it started are killed), in the task's directory, and its output
goes to `~/.local/state/switchyard/hooks.log`. A hook that
exits non-zero or runs past the minute is a problem on the board until a
later one passes, so a broken hook does not fail quietly.

### Probes

A probe checks that something is up: a web page, a port, a host, or a
command's verdict. It is what an uptime monitor does, kept on the board
beside the jobs, so that a machine running Switchyard needs nothing else to
watch its services. Probes live only in files in `tasks.d`: they watch the
machine owner's things, and a repo that wanted one in its manifest is a
problem on the board.

```toml
# ~/.config/switchyard/tasks.d/probes.toml
[probe.proxy]
http = "https://plex.frosty.house"   # a status under 400
keyword = "Plex"                     # and this text in the body (optional)
cert_days = 14                       # and a certificate with more left (https only)

[probe.plex]
tcp = "192.168.1.51:32400"           # a connection to host:port
after = "proxy"                      # held, not reported, while proxy is down
every = "30s"                        # default 1m, at least 10s
timeout = "5s"                       # one check; default 10s, at most every
fails = 3                            # failures in a row before down; default 2

[probe.router]
ping = "192.168.1.1"                 # one echo reply

[probe.backups-fresh]
cmd = "scripts/check-backups.sh"     # exit 0 is up; the last line is the reason
label = "backups are fresh"
tags = ["nas"]
```

Exactly one of `http`, `tcp`, `ping` and `cmd` says what is checked.

- **Clock.** Each probe is checked on its own `every`, in a thread of its
  own, so a slow check never holds the event loop or another probe. A check
  past its `timeout` fails, and a command is killed with everything it
  started.
- **Down.** One failure is not news (a router's firmware update, a dropped
  packet): a probe goes down at its `fails`th failure in a row, and "down
  since" is when that run of failures began. One success brings it back up.
- **Changes only.** Nothing is recorded while all is well. A change (down,
  or up again with how long it was down) is one line in `probes.jsonl` and
  one run of `hooks.on_probe`. Where each probe stands is kept in
  `probes.json`, so a restarted daemon neither says again that a probe is
  down nor forgets that it was.
- **Held.** `after` names the probe this one depends on. While that one is
  down, held or failing at all, this one's failures make it `held`, not
  down, and nothing is told: a proxy that is down is one alert, not one per
  app behind it. Failing at all counts because the checks finish in any
  order: an app can reach its count while the proxy is one failure short.
  If the other has not been checked since this one began failing, this one
  waits, and the other is checked at once. If it still fails once the other
  is back, it goes down then, with its own reason.
- **Changed.** A probe whose check changed starts over as unknown; one whose
  file no longer names it is forgotten.

`hooks.on_probe` runs like `on_finish` (a minute to finish, output in
`hooks.log`, a failure a problem on the board) with:

| Variable | Value |
|---|---|
| `YARD_PROBE`, `YARD_LABEL` | the probe's id and its name |
| `YARD_STATUS` | `down` or `up` |
| `YARD_REASON` | why it failed ("192.168.1.51:32400: Connection refused", "HTTP 502", "no \"Plex\" in the page", "the certificate ends in 9 days", "no answer in 10s"); on `up`, why it had been down |
| `YARD_KIND`, `YARD_TARGET` | `http`, `tcp`, `ping` or `cmd`, and what it points at |
| `YARD_SINCE` | when it went down, in unix seconds |
| `YARD_DOWN_SECS` | on `up`, how long it was down |
| `YARD_TAGS` | its tags, space-separated |

`hooks.on_health` runs the same way when local Roundhouse (`rh.sock`, optional
`[roundhouse].socket`) enters `act`, changes its `act` reasons, or recovers
from `act` (socket loss never fires a recovery), with `YARD_HEALTH_LEVEL`,
`YARD_HEALTH_PREV`, `YARD_HEALTH_REASONS`, `YARD_HEALTH_KEYS` and
`YARD_MACHINE`. When available, the compact Roundhouse lamp view is included as
`health` on snapshots, `PeerView` and `MachineSummary`. On Linux, when
`/sys/class/power_supply` exposes a system battery (first `type=Battery` entry
whose `scope` is not `Device`), it is sent as top-level `Snapshot.battery`
(`{"percent": 0..=100, "charging": bool}`) and attached as
`MachineSummary.health.battery` even without Roundhouse. `Snapshot.health` and
`PeerView.health` stay Roundhouse-only, and both fields are absent when the
host has no system battery.

`yard probes` prints each probe with its lamp ("up since 09:12", "down since
03:40: HTTP 502", "failing since 03:41, held behind proxy") and
exits 1 while any is down; `--json` prints the snapshot's `probes`. A `cmd`
that leaves something running in the background is answered by what it said
half a second after it ended, and what it left is killed.

### Anchoring

Gantry says which edge its bar is on (`bar_anchor::gantry`), so under it the
panel opens at the bar on any compositor. Niri and sway do not say where another
bar is: the board takes the edge a click gives, or assumes one, and
`yard doctor` calls that a guess.

Waybar does not publish module geometry, so under Hyprland Switchyard asks the
compositor.
When `yard toggle` runs from the bar's `on-click`, the cursor is still on the
icon. It queries Hyprland's IPC socket directly (no `hyprctl` processes):

1. `j/cursorpos` gives the click position.
2. `j/monitors` gives the monitor under the cursor and its reserved edges.
3. `j/layers` finds the bar surface on that monitor (namespace `waybar` by
   default, configurable) to tell which edge it is on.

The board then covers the monitor's usable area with a transparent layer
surface and places the panel next to that edge, horizontally centered on the
click and clamped to the screen. The open animation unfolds from the click
point.

A click anywhere outside the panel, on any monitor, closes the board and still
lands where it was aimed (`bar_anchor::outside`). The surface takes the pointer
on the panel only. While the board is open Hyprland binds the mouse buttons to
a non-consuming event, which tells the board about presses elsewhere. Closing
gives up the keyboard and the pointer before the close animation, so the
clicked window has both at once. A press on the bar icon closes the board, and
the toggle the bar then sends for that press is dropped. Without Hyprland's Lua
config (0.55) the surface takes the pointer everywhere: it closes on a click on
its own monitor and that click is spent.

With `yard toggle
--center` the panel opens centered on the monitor the cursor is on, which need
not be the focused one. A compositor that does not say where the cursor
is picks the monitor itself.

### Board

**Linux.** GTK4 with `gtk4-layer-shell` on the overlay layer, keyboard exclusive while
open. The board is bar-anchor's drawer (`drawer`, with its `motion` and
`stage`), as every app's drawer is: it starts the same way (`boot`), follows
the daemon with a subscription that reconnects (`link`), tells the daemon
whether it is open again after a reconnect, runs its clocks only while open,
and gives the mouse binds back on every way out. The panel opens with a
spring-driven offset, opacity and clip out of the click origin, arriving from
the bar's side; opening it again while it is open only re-renders. Tiles run the same spring
with a stagger (`motion::stagger`), offset and fading only. Nothing is scaled: GTK
lays out and rasterizes text afresh at every scale it is drawn at, and Pango
keeps each scaled font for the life of the process, so a scaled open got
slower and bigger with every use. Lamps pulse while building. State colors change through CSS
transitions. All motion follows the GTK `gtk-enable-animations` setting.

Why GTK4 rather than iced: `gtk4-layer-shell` is the reference layer-shell
implementation, the whole look is CSS that users can override, and the frame clock gives smooth
springs. The board is a client of the daemon socket, so it can be replaced
without touching the rest.

**macOS and Windows.** `yard-tray` draws the same board with egui on wgpu
(Metal, DirectX 12). The tray icon reports its own rectangle on click, so the
board opens above a bottom taskbar or below the menu bar, centered on the icon
and clamped to the screen. The window is exactly the size of the panel and
grows away from its anchor. It hides when it loses focus, like any menu, and,
when the system never gave it focus to lose, on a press anywhere else.
One `yard-tray` runs per user: it holds a lock on `tray.lock` in the runtime
directory, and a second launch (a taskbar pin, the Start menu) asks the
daemon to show the running one's board, then exits. On Windows the exe
carries the signal icon and a version resource whose description is
"Switchyard", and `yard setup` adds a Start menu shortcut by that name.

Both boards share, from `yard-core`, what is not drawing: the tile order and
selection (`grid`), the keymap (`keys`), presses and holds (`press`), status
words (`status`) and log reading (`logtail`). Their colors are bar-anchor's
`palette`, which every drawer in the suite shares.

- **Overview.** The first tab, and the one the board opens on each time
  it opens anew (`[board] open_on = "last"` keeps the tab it was left on;
  a fresh failure still opens straight to its log). In one scrolling pane
  it shows what needs you first: each red task, newest first (a click opens
  its log, which acknowledges it), each missed scheduled run (a click runs
  it) and each schedule waiting for `yard approve` (a click copies the
  command). Below that sits the main line whole, the train (or depots) and
  the timeline together with no switch, shown while the line is idle too.
  Under them are the next four scheduled runs and the pinned tasks, each
  with the letter that runs it from the Overview; Shift and the letter open
  its variants. Its tab counts what needs you, with the red "!" while any
  of it failed. A log opened from the Overview goes back to it.
  `yard_core::overview` decides what both boards list.
- **Tasks.** The second tab holds the tiles, under a row of chips: "All",
  each `[[tab]]` with tags in the order written, then each tag of a task on
  the board that no `[[tab]]` covers, by name and dashed (a passing exec's
  tags make none). A click picks one chip, Shift+click adds one or takes it
  away again, so Games and Checks show together; `[` and `]` step through
  the row. Each peer with tasks and the Monitors have chips too (see The
  swarm and Monitors). Each chip counts its tasks and carries the red "!" while one of
  them failed. The board starts on the first `[[tab]]`'s chip (on All with
  none) and keeps what was picked while it runs. The chips wrap onto a
  second line rather than scroll, and give way to the filter, which
  searches every task. `yard_core::grid::chips` decides the row for both
  boards.
- **The swarm.** A board shows every machine at all times: each peer's
  tasks (`rime.daily-report`) come after this machine's, under "All" and
  under a chip of the peer's own, after the `[[tab]]` chips (a peer's tags
  make no chips, and a `[[tab]]` is this machine's). Their tiles say whose
  they are under the name, and the Overview names them "rime · daily
  report" among what needs you and what comes up. Run, stop, a variant and
  acknowledge on a peer's tile go over its attended link: while that needs
  a grant the daemon's answer ("rime: needs a grant for YARD_SSH_KEY") is
  the toast, and a `confirm` guard still asks first. Opening its log reads
  it over the link, a second at a time while it is open; the editor,
  terminal, command and Shelf have nothing to do with another machine and
  are not offered. While a peer is out of reach its tiles and chip are
  dimmed, never red, each saying "unreachable since 14:02", and none of it
  counts as needing you. A peer's fresh failure never opens by itself.
- **Monitors.** After the peers' chips comes Monitors, while any machine
  has probes: every machine's probes as lamps instead of tiles, this
  machine first, then each peer under its name and how its link stands.
  What is down or held comes first, a row each with why; the rest two by
  two with how long they have been up. Its chip counts the probes, with the
  red "!" while one is down on a machine in reach. It is picked alone:
  Shift+click on another chip leaves it.
- **Disconnected.** When the daemon's socket closes the board stays up with a
  banner, dims what it last heard and refuses to run anything until it is
  connected again. A hold in progress ends. A line under the tabs (on the
  Linux board, bar-anchor's notice line, in red) says when the daemon speaks
  another version (see Protocol) and which to restart.
- **Narrow panels.** Tabs that don't fit scroll (by wheel, and to the active
  one), the filter keeps its width, and the main line's stats give way before
  its title does.
- **Color.** Text keeps a contrast of 4.5:1 and lamps and marks 3:1 against
  every background they sit on; tests in bar-anchor's `palette` hold them to
  it, and one in the board holds its stylesheet to the palette's tokens. Amber means building, so letter hints are neutral. History and
  Inspection say a state by shape as well: a cross for failed, a triangle for
  worth a look (a missed run too, also on its tile), a ring for
  stopped or quiet, taller bars for worse runs.
- **Screen readers.** Tiles, tabs, buttons, menu rows and lamps carry names,
  roles and states, through GTK on Linux and AccessKit on macOS and Windows.

## History

Every finished run appends one JSON line to
`~/.local/state/switchyard/history/runs.jsonl` (outcome and exit code, the
first error, each step's time and attempts, time in the main-line queue, peak
memory and the cap, params and variant, the commit and branch at start, and
its `trigger`: `manual`, `schedule`, `timer` or `mark`, the `place` a
run went to when it was not here, and for a failed run `failed_tests`: the
tests its log names as failed, from libtest, unittest, pytest and go test
lines, or else plain `FAIL: <what>` lines, at most 50) and
keeps a copy of the end of its log under `history/logs/<task>/<run>.log`, the
20 written last per task. A run id is the milliseconds since 1970 its daemon
started at, times a million, plus a counter, so ids grow across restarts; ids
from before that scheme are smaller, and stay valid. Records are kept for 400
days. Once the file passes 32 MB the oldest execs go until 24 are left, so that a
desktop's thousands of execs do not push out a nightly job's year; other
records go only when no exec is left to drop. Run logs of execs are kept to
2 GB in all.

The daemon answers `{"cmd":"history"}` with the records, the episode feed and
the week's numbers, computed in its local timezone:

- **Episodes.** Per task and per day, runs fold by outcome. Consecutive passes
  are one line ("9 ok"). A failure streak followed by a pass is one line
  ("broken for 18m, fixed by 3f2a1c"), naming the error code and file. A streak
  with no pass yet, that day or later, stays red ("still red"). A run stopped by
  hand is neither: it ends no streak and is not counted as a pass.
- **Callouts.** A passing episode is compared with the ten passes before it: 20%
  slower or more names the step that grew ("+23% next build"); retries and
  queue waits over a minute get a chip.
- **The week.** Time building, time waiting on the main line, the flakiest
  step (most retries) and the task that slowed down the most. It covers the
  last seven days whatever their number of runs; the feed shows the newest 800.

Both boards show the feed as a History tab and a task's runs as a strip: one
bar per run, height for time, color for outcome, the middle half of passing
runs shaded as "usual". The card for a run shows where its time went, peak
memory, queue time (or "scheduled" for a run its schedule started), the
commit (or the last green commit for a failure), and replays it with the same
params or opens that run's own log. A task with `shot = "path.png"` (relative
to its dir, supporting `{param}` substitution and `~`) sends that file to
Lineside when a run ends `ok` or `failed` (never `stopped` or `missed`, and
never by capturing the live screen): the daemon runs
`lineside add FILE --app <task> --what <label> --from yard:<task>/<run> --json`
off the event loop and stores `shot: {"path": "...", "id": 42}` on the run's
`RunRecord`. History's run card links the picture (with a thumbnail on Linux
when Lineside's cache has one or from the PNG itself), and `s` opens it via
`OpenWhat::Shot`.

## Exec

`yard exec [--mem 4G] [--timeout 20m] [--on <place> | --here] [--once] -- <command>` puts any command on the main line
(`yard exec --help`, `-h` or no command prints the usage and runs nothing), so
heavy work started from a terminal or by a coding agent (a test suite, an
engine export, a release build, a batch sim) takes turns with the board's
builds instead of running beside them. It behaves like running the command
in place: the program is started with its arguments as they are (no shell
reads them again), in the caller's directory and with the caller's
environment, value for value (a manifest's `env` is written with `~` and
`$VAR`; a caller's is not). Variables the protocol cannot carry, those that
are not UTF-8, are left out. A program that is not there is exit 127.
its output (stdout and stderr, from the log) streams to stdout as it comes,
and `yard exec` exits with the command's exit code. Waits for the main line
or for memory are said on stderr. `--timeout` sets a wall-clock limit (`90s`,
`20m`, `2h`, or `never` to opt out of `mainline.exec_timeout`, default 4h).
An interrupt (SIGINT, SIGTERM, SIGHUP:
Ctrl-C, or a tool's timeout) stops the run and exits 128 plus the signal; on
Windows Ctrl-C, Ctrl-Break or a closed console stops it and exits 130. It
exits 130 when the run was stopped from elsewhere (the board, `yard stop`),
and 125 when Switchyard could not run the command at all.

Task ids come free when a run ends and are taken again by the next one, so
nothing about a caller goes by them. The reply to `exec` names the **run**,
and the caller keeps that connection open to follow it: the daemon sends a
line when the run's state changes and one with its outcome and exit code when
it ended. Stopping and the look into History go by the run as well, and each
run has a log file of its own, `logs/exec/<task>.<run>.log`. The connection
is also how the daemon knows someone still wants the run: a queued or running
followed exec whose caller is gone (killed outright with SIGKILL, say) is
dropped from the queue or stopped after ten seconds unless the caller
reconnects. A daemon restart marks followed runs the same way so a caller
that comes back keeps following the same run without interruption.

A daemon that restarts meanwhile is waited for (ten minutes at most): the
caller connects again and follows the same run. What is going on and what
waits is on disk in the runtime directory, private to the user: for each run
its task's definition and all its History record needs (the commit it started
on, its trigger, its steps so far), so a run whose manifest is gone or does
not parse just then is kept too, and for each queued run its parameters,
variant, trigger, and for an exec its environment, which leaves the disk when
the run starts here, or ends on a place (one that hands it back leaves it to
be started again).

Each exec is a task of its own while it is queued or building: heavy, tagged
`exec`, with the memory cap it asks for (below), `notify = "never"`, and
the id `exec.<repo>.<what>`, where `<repo>` is the git repository's folder
(its main checkout's, so a run from a linked worktree such as T3's
`t3-<hash>` ones is named for the repository; the directory's name outside
one) and `<what>` the program and its first argument that isn't a flag
("make test", "cargo build"), and the next one too when that first one only
leads to it ("npm run lint"); a shell's `-c` script is named by its own first
words. It shows on the board while it waits or
runs, leaves when it ends, and its runs share one History strip, log copies
included. Every `yard exec` gets a run of its own, with its own log, output
and exit code: the same command asked for while one is still queued or
building (from another worktree, folder or agent session, or the same one) is
a second job, `exec.<repo>.<what>-2` labelled "<repo> · <what> (2)", taking
the lowest number free, so concurrent copies keep a strip each. Its usual time
and CPU use are kept by the whole command (repo, name and a hash of every
argument), shared by its copies and by nothing else.

What execs leave behind ends: entries in `state.json` after a month unused or
past the best 1000 (commands killed for memory or used again half a day later
first, then those run more than once, then one-offs, so a repo's test suite
keeps its learned memory and usual time), History's log folders after a month
or past the newest 300, live logs after two weeks or past the newest 200.

Stdin does not reach the command (it runs in a unit), so a command fed by a
pipe or a heredoc should run directly. A script that wraps heavy commands
(`lowprio`, say) should call `yard exec` only outside Switchyard runs
(`YARD_TASK` unset): a task's step that queued again would wait behind its
own task.

### Once

`yard exec --once` skips a command that already passed here on the same
files: it says so on stderr ("make check passed on these same files 4m ago;
not run again (--once)") and exits 0 without queueing. The files are git's
view of the working tree: what `git add -A` would stage, uncommitted and
untracked files included and ignored ones not, written as a tree from a
throwaway copy of the index so the real one is untouched. A pass is kept by
folder, arguments and tree in `passed.json` in the state directory (the newest
500); a failure or a stopped run is never kept. The environment is not part of
the key, so a check that varies by a variable takes it as an argument
(`make check PY=python3.11`). Outside a git repository `--once` changes
nothing. Checks take it (pre-push hooks, through `LOWPRIO_ONCE=1 lowprio`):
before it, the same `make check` ran once by hand and once more at push on the
same tree, 2.9 hours of it for liner-notes alone in six weeks.

### What an exec asks for

An exec's memory request is its hard cap (`MemoryMax` here, `--memory` on a
place) and what the line counts it at, so it is learned rather than guessed.
With `--mem` it is that. Without, it comes from History, kept per command
(the repo, the program and a hash of every argument, as its durations are):

- half again the most its last ten good runs used, plus 1 GB, rounded up to
  whole GB, and never under 2 GB;
- with no good run of its own on record, the same from every run of the same
  `exec.<repo>.<what>` with other arguments (a batch's seeds, another test
  filter);
- a run in which the kernel killed anything for memory (the command, or a
  helper it went on without) makes the next ask at least twice that cap, so
  a learned cap never kills a job twice. The kill is forgotten after ten good
  runs, as its peaks would be;
- with nothing to go on, `mainline.mem`.

From History in 2026-12: over 6,000 good exec runs, 0.4% used more than this
rule would have asked of them from the runs before, and the mean request was
3.6 GB against the 16 GB every `lowprio` asked for. A job that goes over is
killed as before ("killed: hit the 3.0 GB memory cap on hoarfrost; its next
run asks for 6.0 GB"), and History keeps how each run's cap came about
(`mem_from`: "learned: most 1.4 GB in its last 6 good runs", "raised: killed
at 3.0 GB last time", "default: nothing like it seen yet"); the History card
says "1.4 GB peak of the 3.0 GB learned cap".

CPU is not capped. A place gives each container `--cpu-shares 2`: under
contention every job gets an equal share of the cores whatever its thread
count, and a host's own containers come first, while an idle core still goes
to whoever can use it. Admission already counts each job's usual cores
against the place's `cores`. A hard `--cpus` would only slow a parallel build
down on a quiet place, and a job over its cores slows others without killing
them, so there is no request to learn.

## Places

A place is another machine that takes heavy work off the one you sit at: a
NAS or a spare box with Docker that runs Switchyard as a peer (see Peers).
Execs from a repo that opts in run there first, and here only when every
place is full or down and the repo allows it. The main line stays one queue;
each place is a lane of it with its own capacity, so the board, History and
`yard exec` work as they do for a build here.

Nothing about any one machine lives in Switchyard, as with targets. A place
says what it offers in its own config (`[serve]`): where runs keep their
files, how Docker runs there, its cores, memory and volumes. The machine that
sends work names each place and the peer that is it; a repo says what its
jobs need. Switchyard never holds a key: the work goes over the peer's
attended link, whose command decides when it may be used (a credential
broker, a hardware key, a plain `ssh` with an agent).

### What a place is

```toml
# The place's own config (on the NAS)
[serve]
work = "/mnt/pool/yard"            # where its runs keep trees and output
docker = ["docker"]                # default ["docker"]
uid = 3000                         # optional: the user its containers run as
cores = 16                         # what its jobs may use together
mem = "48G"
max_jobs = 6                       # default 3
gpu = "nvidia"                     # optional: what `gpu = true` jobs need
volumes = { roms = "nfs://192.168.1.51/mnt/tank/roms" }
```

```toml
# ~/.config/switchyard/config.toml, on the machine that sends work
[[peer]]
name = "frost"
host = "yard@192.168.1.14"
ssh = ["vault", "exec", "NAS_LINK_KEY", "--", "ssh"]
attended = ["vault", "exec", "NAS_KEY", "--", "ssh"]   # a place needs this

[[place]]
name = "frost"                     # its lane here
peer = "frost"                     # default: the place's name
unattended = false                 # default: scheduled work may not use it

[[place]]
name = "tank"

[here]
volumes = { roms = "~/roms" }      # the same names, for a job that runs here
```

Places are filled in the order listed; here is last. A place needs a
`[[peer]]` with an `attended` command; without one, or a peer whose config
has no `[serve]`, it is a problem on the board or down with that reason.
`cores` and `mem` default to half of what the place's Docker reports. A
volume is a name the place maps to something it can mount read only: a path
on it, or `nfs://host/path[?options]`, an NFS export Docker mounts itself (a
named volume `yard-<name>-<hash>` of the local driver, `ro` added to the
options), so no host needs its own mounts. A machine with `[serve]` takes
execs from any peer that dials its attended link; the link's key is what
decides who may.

**Scheduled work never waits on a person.** A place reached through a key
that needs someone's approval (a broker grant, a touch) is no place for work
nobody started. An exec whose caller was started by a schedule (its
`YARD_TRIGGER`, inherited from the task's run, is `schedule` or `timer`) only
takes places marked `unattended = true`; the others are skipped with "frost
needs an attended key: scheduled work may not use it", and with none left
the exec fails at once rather than waiting. Mark a place `unattended` only
when its peer's `attended` command works with nobody there. Work on a
timetable that needs another machine belongs on that machine.

### What a repo opts in with

```toml
# <repo>/.yard.toml
[remote]
image = "docker/yard.Dockerfile"   # what its jobs run in; context is the repo
volumes = ["roms"]                 # needed: a place without them is skipped
outputs = ["work"]                 # relative to the exec's directory, synced back
env = ["PICTURE_DISC_WORK"]        # the caller's variables a job gets; no others
caches = ["target"]                # relative to the repo, kept on each place
also = ["../game-data/database"]   # folders outside the repo a job reads, read only
places = ["frost", "tank"]         # default: every place; add "here" to spill
gpu = false
```

`caches` names folders the tree leaves out because git ignores them, but
that a job is slow without: a Rust `target`, Godot's `.godot`, a downloaded
model. Each place keeps one writable folder per cache and repository, at
`<work>/cache/<key>/<path with / as __>`, where the key is the main
checkout's folder name and a hash of its git folder, so a clone and all its
worktrees share their caches and two unrelated clones of the same name don't.
The folder is mounted over that path in the tree, so a cache that is not
ignored hides what the tree has there. Runs of one repository that are on a
place at the same time share the folder: tools with their own locks (cargo)
are fine, a tool that rewrites it without one may race on a cold start.
Nothing removes a cache; the repository's folder is touched by each run, so
an old one shows its age (`ls -lt <work>/cache`), and deleting it on the
place only makes the next run cold.

`also` names folders outside the repo that its jobs read, as paths from the
repo's root: a sibling repository's data, say. Each goes over with the tree,
as it is on disk (in a repository, what git would send: tracked files and
untracked ones it doesn't ignore; elsewhere every file), to
`<work>/runs/<run>/also/<name>`, hard-linked against the last run's copy, and
is mounted read only where its path leads from `/src`: `../game-data/database`
is `/game-data/database`, so a job that finds it by that relative path finds
it there too. A worktree kept away from its siblings (under the repo, in /tmp)
sends the folder where the path leads from the main checkout instead. A path that stays inside the repo, climbs above `/`, or lands
on a folder the image needs (`/usr`, `/etc`, `/tmp`, `/volumes` and the like)
is a problem with the manifest.

An exec from a directory whose git root holds a `.yard.toml` with `[remote]`
goes to a place; any other exec, and every exec while the config names no
place, runs here as before, so `lowprio` needs no change. `yard exec --on
<place>` asks for one place, `--here` keeps a job home. A `[remote]` table
that cannot be used is a problem on the board, and an exec from its repo
fails with exit 125 and the reason (`--here` still runs it).

An exec that may go to a place also fails at once, exit 125, when its
command names a path the place would not have: an absolute path into one of
this machine's folders (a binary or data copied to /tmp, or the repo by its
path here, which is `/src` there), or a relative one that climbs out of the
repo anywhere but into an `also` folder. The program and each argument are
read whole, and the value of `--flag=path`; an argument with spaces (a
`sh -c` script) is read for absolute paths only. The image's own folders
(`/usr`, `/bin`, `/lib`, `/etc`, `/dev`, `/proc`, `/sys`) and a path whose
top folder this machine lacks (`/^re/` in awk) pass, and so does a path
inside the `[here]` folder of a volume the job asks for, which a tool can map
onto `YARD_VOLUME_<NAME>`. Such a job either died
on the place or, worse, ran and left its output there. `--here` still runs
it.

### A run on a place

The run is driven by the same runner unit as a build here (`yard __build`),
so it is stopped, followed and adopted after a daemon restart like any other
run. The whole run is one attended link to the place's peer, dialed with the
peer's `attended` command; no other connection is made. Its log has a
section per stage, and `yard exec` writes the sections that are about
getting there (`===== sync =====`, `===== image =====`, `===== output =====`)
to stderr, leaving stdout the command's own.

1. **Tree.** The exec's working tree (tracked files and untracked ones git
   doesn't ignore, so uncommitted work goes too) and its `also` folders go
   over the link itself. `serve_stage` lists every file with its size,
   modification time and mode; the place opens a stage,
   `<work>/runs/<stage>/src`, hard-links each file that matches the last
   stage from the same directory (`<work>/last/<hash of the machine and
   directory>`, rsync's quick check) and answers which files it lacks. Only
   those go, in `serve_put` chunks, so a second run sends only what changed;
   `serve_staged` checks that all arrived and makes the stage the last one.
   A file deleted here while it is sent, or an image's source written to,
   starts the listing over, up to four times. The log says "1203 files, 4
   sent to frost (61 KB) in 0.3s". Opening a stage also starts a sweep of the
   old ones, one at a time per place and beside the request: deleting trees
   can take minutes on spinning disks, and the sender takes a place that says
   nothing for five minutes as down.
2. **Hand-over.** `serve_exec` gives the place the job: the stage, the
   command, the folder in the tree, the image, the memory it asks for, its
   caches, `also`, volumes and outputs, and the environment `[remote].env`
   names plus Switchyard's own `YARD_*`. The place's daemon checks it against
   its `[serve]` (the volumes and gpu it has, paths that stay in the stage)
   and queues it in its own `served` lane, a run of its own ("`sh job.sh`
   (from desktop)") in its History and on its board. A place that cannot be
   dialed, or refuses (no grant, no `[serve]`, too old a Switchyard: "update
   it"), sends the run back to the queue here for the next lane. So does one
   that took the job and could not start it (`code` under 0 in `serve_poll`'s
   end: its Docker died since it was last asked). When the link goes before
   `serve_exec` is answered the sender asks `serve_find` which run took the
   stage, and follows that one: a stage is one run, however often it is handed
   over, so nothing runs twice.
3. **Image.** On the place, as part of its run: tagged `yard/<repo>:<hash>`
   from the Dockerfile and the files its `COPY` and `ADD` lines take, their
   modes included; built from the staged tree only when that tag is missing,
   its log in the run's log. `<repo>` is the main checkout's name, so a repo's
   worktrees share its images. The newest six tags of a repo are kept, always
   keeping the tag just built and any tag another live run is starting with.
4. **Container.** `docker run -d --init` named `yard-<run>`, with labels
   `yard.run`, `yard.task` and `yard.owner` (the place's own daemon), the
   tree at `/src` (working directory the exec's own, relative to its root),
   each cache made by `uid` and mounted over its path in the tree, each
   `also` folder read only where its path leads, each volume read only at
   `/volumes/<name>` with `YARD_VOLUME_<NAME>` set to that path (here it is
   the local path), `--user` the `uid`, `--memory` and `--memory-swap` the
   job's cap (never more than the place's `mem`), `--cpu-shares 2`, and only
   the environment the job brought plus `YARD_RUN`, `YARD_PLACE` and
   `HOME=/tmp`. The caller's other variables never leave its machine; the
   ones that do go through an env file that is deleted once the container
   starts, so they are not on a command line.
5. **Follow.** The place's runner follows `docker logs` into its run's log;
   the sender asks after it (`serve_poll`: the log from an offset, and the
   end once all of it is read; from the run's own log while that is there,
   since History's copy of a long one is cut) and copies it into the run's
   log here, and from there to `yard exec`'s stdout as now. `docker inspect`
   gives the exit code and `OOMKilled`, so a job killed for memory ends "killed: hit
   the 12 GB memory cap on frost". `OOMKilled` is set for any process the
   kernel took, so only a command that died by a signal is called killed;
   one that exited on its own ends with its own reason first, "exit 1 in
   step 3 of 3, after a process in it hit the 1.0 GB memory cap on rime" (a
   helper, such as an import in the image's entrypoint, was killed and it
   went on). A run stopped on the place itself (its board, `yard stop`) comes
   back as `stopped`, with code 130, and ends stopped here too.
6. **Output.** When the container ends, the place removes it and holds the
   stage, `held` marked in it. The sender collects `outputs` with
   `serve_collect` into the exec's directory, failed and stopped runs
   included, so an agent reads what a failure left, then `serve_release`
   marks the stage `collected`. Only what `outputs` names is written, whatever
   the place sends: a link is made only when it leads nowhere outside the
   outputs, and a link the job left is never written through. A file whose
   name is not UTF-8 or has a backslash in it is left out, with a line in the
   log.

**A dropped link loses nothing.** The run goes on at the place whatever
happens to the sender: the desktop sleeping, a grant running out, the
network. The sender dials again (after 5 seconds, doubling to a minute),
logs "switchyard: lost frost (no_grant: NAS_KEY), trying again" once, and
picks up the log where it left off and the output when it ends; its runner
keeps where it was in its scratch folder, so a restart
here resumes the same run there. A place out of reach for a day loses the
run here; its stage waits there for a week.

Stopping writes `<runtime>/runs/<run>.stop`; the runner asks the place to
stop its run (`stop_run`, which runs `docker stop -t 10`), still brings the
outputs back, and the run ends stopped. A stop while the place is still
building the image cancels the build: the runner sends SIGTERM to the build's
whole process group (the Docker CLI then cancels it in BuildKit) and SIGKILL
ten seconds later. A runner that has not ended 90
seconds later is stopped as a unit. A container of the place's own that no
run there knows, because its runner died with the machine, is removed when
the place next probes its Docker. A stage goes at a later stage's start once
nothing points at it and it is a day old and collected (or never got a run),
or a week old and its container is gone. The last tree from a directory is
kept for the next to link to until that directory has sent nothing for two
weeks.

### The line with places

The queue is FIFO as before. The head goes to the first of its lanes with
room by the line's own rules: under the place's `max_jobs`, every job there
judged, their cores plus the head's usual cores within `cores` plus 10% slack
(memory stays strict), their memory
plus the head's cap within `mem`. A job there counts at what it may come to
use (as on the main line here, never past its cap) and the head at its whole
cap, which for an exec is what it asks for (see "What an exec asks for").
Else it goes here if it may spill, else it waits. A lane a job ahead of it
waits for is held, so the order holds within each lane; jobs that only run
here pass waiting place jobs, so a full place never holds up a build here.

What a place has comes from its peer's snapshot over the read-only link that
is open anyway: the place's own view of its `served` lane (`serve` in the
snapshot), with every job there whoever sent it, their cores (from `docker
stats`, which the place polls every 5 seconds while it has jobs) and
memory, its volumes and gpu. Jobs of this machine's that the place has not
shown yet count as well. Nothing is polled over SSH.

The place and the machine sending it a job judge its room by the same
rule, so a job sent is one the place takes. The place counts each job at
what it may come to use (its usual cores, or what it uses now when that is
more), and says what that comes to in its snapshot (`cores_load`,
`mem_load`, and `unjudged` while a job there is too new to judge); the
sender adds its unseen jobs and the head to those numbers, not to the cores
`docker stats` shows. Until 0.13.1 the sender counted what the jobs used
that moment: a farm that usually fills 12 of hoarfrost's 14 cores was using
1, so a 13-core check was sent, and hoarfrost, counting the farm at 12, kept
it queued for over an hour. A place that answers without these numbers (an
older Switchyard) is judged by what its jobs use now.

Should they still disagree (the head's usual cores come from each machine's
own History), a place keeps a job queued at most two minutes when the job
has another lane: the sender takes it back (`unqueue`, which removes it only
if it has not started), counts that place full for three minutes, and puts
the job at the head of the queue for its next lane. Its log says
"switchyard: hoarfrost kept it queued for 2 min, full by its own count,
taken back for the next lane", and `yard exec` says `yard: hoarfrost full,
running here`. A place before 0.13.1 has no `unqueue`; it is asked to
stop the run instead, which takes a queued run off its queue the same way.
A job whose only lane is that place waits there as before. A place whose peer is
connecting waits; one whose peer is down, or whose own Docker is down, or
that lacks a volume or gpu the job needs, is skipped with the reason. A
place with no jobs still turns down one whose busiest recent run used more
cores than the place offers plus 10% slack ("rime too small (4 cores)"): the job waits for a
lane that fits, and takes the small one only when none of its other lanes
could (the rest are down or too small as well). A job with no record goes to
any empty place. A run
whose attended link fails before the place took it (SSH fails, the command
exits non-zero, a broker grant is missing) marks the place down with the
first line of stderr ("no_grant: NAS_KEY"; broker's one-line JSON error is
shortened to its code and names) for a minute: nothing ran, so the run goes
back to the head of the queue and tries the next lane. `yard exec` says
where each run went and why on stderr: `yard: frost down (no_grant:
NAS_KEY), running on tank`. When every lane is down or none can take the
job, it exits 125: `yard: nowhere to run it: frost down (...), tank down
(...)`.

On the place, the `served` lane is a lane of its own main line: its jobs
wait behind its own builds' turn and for its memory as any job there does,
and its Docker is reached the first time a job wants it, and after it was
down: CPUs and memory, and the containers it has.

### Seeing it

- The snapshot names each task's place, each line run's place (and, for a
  failed run, its exit code and first error), and lists every place with its
  state, reason, jobs, cores and memory, the cores each job uses
  (`job_cores`), whether it is `full` as the scheduler last found it (at
  `max_jobs`, or a waiting job found no room there), and `downs`: when it was
  down within the hour. A machine with `[serve]` also has `serve`: its
  served lane in the same shape, with `volumes`, `gpu` and `from` (which
  machine and run each job came from), which is what its peers read.
  `mainline` adds here's `max_jobs` and `full`, `show_idle_places`, and
  `waits`: for each queued job, the lanes it may take and what each said on
  the last scheduling pass ("hoarfrost full", "rime down (no_grant:
  NAS_KEY)").
- Both boards draw the main line with places as depots and tracks (see The
  main line): one card and one timeline track per place in use, and here.
- History records `place` on every run (absent means here), and the sync,
  image and output stages as steps of their own around the command's. The
  place's History has the run too, as `served`, labelled with the machine
  that sent it.
- `yard places` lists each place with its state, jobs, cores and memory in use
  against what its jobs asked for, and under it each job's request, use and
  peak (yellow when the peak is within a tenth of the request) and cores
  (`--json` for scripts and agents).

### Guarding a place

A key that may run Docker on a place is root there. Since a place is a
peer, the only key that sends work is its attended link's, and that key's
`authorized_keys` line forces `yard link --attended` (see Links): it can ask
for nothing but the link's verbs. The tree lands only under the stage the
place opened (paths are checked: no `..`, no absolute paths, no symlinked
folders on the way), the image is built from a Dockerfile inside it, and the
container is the place's own `docker run` with Switchyard's labels, no
`--privileged`, no host network, and mounts only of the stage, `work`'s
caches and the place's own `[serve]` volumes. A sender can still run any
command it likes inside that container, as `uid`: set `uid` to a user with
no rights beyond `work`. No guard script of the owner's is needed in front.

## Targets

A task that puts a repo somewhere (a web host, a handheld, a store) names
the place in one word: `target = "web"`, `"deck"`, `"steam"`. The word is
all Switchyard learns; how to reach the place stays in the task's own steps,
so nothing about any one machine lives in Switchyard. A target is lowercase
letters, digits, `-` and `_`, at most 24 characters, and belongs to one task
(it is not taken from `[defaults]`).

What a place has comes from History. A task's last good run with a target
records the commit it started on, and how many uncommitted changes the tree had
then, as **delivered**; a later failure is shown against it until the next good
run, whatever happens to its lamp and to runs that are stopped in between.
`yard mark <id>` records a run that happened outside Switchyard (a deploy by
hand, by an agent, from another tool) as a History record with `trigger:
mark`: ok at the repo's head (and what is uncommitted on it) or at `--commit`,
or failed with `--failed <reason>` (a handheld that was asleep). It moves the
lamp as a run would: ok settles a red one, a failure lights it, and the hook
hears of both. A running task refuses a mark; it records itself.

The daemon counts the commits on the repo's head since each delivered one
(`git rev-list --count <sha>..HEAD`) with its other git reads, every 30
seconds while the board is open and after a target's run or mark; `yard
where` counts fresh each time it runs. A target is then one of:

| State | Meaning |
|---|---|
| `head` | the delivered commit is the repo's head |
| `head+dirty` | it is, but the tree had uncommitted changes: what is there is no commit's |
| `behind` | the head has moved on by `behind` commits |
| `failed` | the latest try failed after the last good one |
| `never` | nothing delivered yet |
| `unknown` | not counted yet, or the delivered commit is no longer in the repo |

Each `TaskView` carries its own `target` and `repo_targets`, the targets of
every task in the same directory. Both boards draw a task's own target as a
chip along the bottom of its tile ("web ●", "web head+dirty", "deck 23▼",
"deck ✕", a dash for nothing yet), with a tooltip naming the commit and its age, and while the task
itself is idle the tile's edge takes its state: amber for behind, red for
failed. A tile without a target shows none, whatever the rest of its repo has.
`yard where` prints one row per repo and one column per target name;
`--json` gives the same rows for scripts and agents.

## Links

Switchyard runs on every machine that has scheduled work (the desktop and
the NAS boxes). No machine is in charge; each daemon knows the others as
peers, through links.

A link is one long-lived SSH session from one daemon to `yard link` on
another, carrying the protocol's JSON lines: requests on its stdin, replies
and subscription events on its stdout, each a whole line. Whoever dials,
the dialer reads the other's state, so a machine with no SSH server (the
desktop) dials out and needs no open port.

`yard link` passes on only what a link may ask, and refuses the rest itself
before this machine's daemon hears of it:

| | Requests |
|---|---|
| Read-only (`yard link`) | `ping`, `snapshot`, `summary` with `"here":true`, `subscribe` with `"kind":"snapshot"`, `history`, `runs`, `log`, `rh_watch`, `rh_call` |
| Attended (`yard link --attended`) | the above, and `run`, `run_at`, `stop`, `stop_run`, `ack`; for a place, `serve_exec`, `serve_find`, `serve_poll` and the stage verbs `serve_stage`, `serve_put`, `serve_staged`, `serve_collect`, `serve_release` (see A run on a place) |
| Never | everything else: `exec`, `reload`, `shutdown`, the board's own requests |

A refused request is answered `{"ok":false,"error":"..."}` and the link goes
on. Which of the two a caller gets is up to the far machine's
`authorized_keys`: each key's line forces one command (`command="yard link"`
for the read-only key, `command="yard link --attended"` for the key that
needs a person), with `from=` the dialing machine and `restrict`, so a key
never runs anything of the caller's choosing. On a machine whose daemon runs
as another user, the forced command reaches it with `sudo -n` and the
daemon's `SWITCHYARD_RUNTIME_DIR`.

`runs` (`{"cmd":"runs","after":1765900000,"limit":500}`) answers the
finished runs that ended at `after` or later, in the order they ended, at
most `limit` (and at most 2000), in `runs`: what a peer copies of another's
History. A record that ended exactly at `after` may come again, so a copy
drops run ids it already has.

### Peers

Each `[[peer]]` in the config is a machine this daemon keeps a link to:

```toml
[[peer]]
name = "rime"                                   # its tasks are rime.<id> here
ssh = ["broker", "exec", "YARD_LINK_KEY", "--", "yard-ssh"]   # the read-only key
host = "yard@192.168.1.51"
yard = "/mnt/Iceberg/yard-peer/yard"            # default "yard"; a forced command overrides it
attended = ["broker", "exec", "YARD_SSH_KEY", "--", "yard-ssh"]  # optional: control
hooks = true                                    # also run hooks.on_finish/on_missed for its runs
```

- **Dialing.** A worker thread runs `ssh host yard link`, subscribes to
  snapshots and asks for the runs since its copy left off. The link stays
  open; each snapshot that says a run finished there (`history_rev` moved)
  asks for the runs again, from ten minutes before the last one copied: a
  watched timer's run is recorded late, under the time its unit ended.
- **What is kept.** The peer's last snapshot, reduced to its summary (see
  Summary), its tasks and its probes, in
  `~/.local/state/switchyard/peers/<name>/copy.json`; and its History,
  copied record by record into `peers/<name>/runs.jsonl` (trimmed like this
  machine's own). A task keeps what a board draws (its id as
  `<peer>.<id>`, label, description, tags, guards, phase and since, step,
  message, error, last run, typical time, variants, schedule, next and
  missed runs) and not what only matters where it runs (paths, command,
  parameters, memory, use); a peer's execs are left out. A probe leaves out
  when it was checked, how long that took and when it is checked next. So
  an unchanged peer changes nothing here, however often its probes run. The
  copy is what lets a board show a peer's tasks, probes and runs while it is
  away, across a restart here too, and keeps the place to resume from.
- **Logs.** `log` for `<peer>.<id>` (`yard log rime.daily-report`, a
  board's log of a peer's tile) goes to the peer over the read-only link
  that is open anyway, and its answer comes back as if the task were here.
  While the link is down the answer is "rime is unreachable since 14:02";
  a peer whose `yard` is too old to send logs says so.
- **Losing it.** When the link ends (the peer is off, its daemon stopped,
  ssh refused), the peer is `down` with the last thing ssh or the far end
  said, and dialed again after 10 seconds, doubling to 5 minutes while it
  stays away. Its last summary stays, so a board shows what it last knew.
- **Changes.** A peer whose table changed is dialed again; a removed one is
  hung up on. Hanging up (at a daemon stop too) closes the link's stdin, which
  ends one that is up. A command still there after 0.8 seconds gets SIGTERM,
  itself and not its group, so a wrapper around `ssh` can put its agent away.
  After 2 seconds whatever is left of the group gets SIGKILL.
- **Acting.** `run`, `run_at`, `stop` and `ack` with an id `<peer>.<id>`
  (`yard run rime.daily-report`, `yard ack rime.daily-report`) go to that
  peer when no task here has that id. They travel over a fresh attended
  link, dialed with the peer's `attended` command for that one request and
  closed after the answer, which comes back as if the task were here. A
  guard is the peer's: `--confirm rime.daily-report` reaches it as
  `daily-report`. Without `attended` the answer is that the peer is only
  read from here; when the command's key needs a broker grant nobody gave,
  "rime: needs a grant for YARD_SSH_KEY". Nothing here starts a peer's
  task on its own: schedules run where they are written.
- **Execs.** A `[[place]]` that names a peer sends execs from repos with
  `[remote]` to it over its attended link, one link for each run, and
  chooses it by the `serve` view in its snapshots (see Places).
- **Hooks.** With `hooks = true` on a peer, `hooks.on_finish` and
  `hooks.on_missed` here also run for that peer's runs as they are copied,
  with `YARD_TASK` `<peer>.<id>`, `YARD_PEER` the peer's name and no
  `YARD_LOG` (the log is there). That is how the one machine that has the
  to-do list files alarms for all of them. A link that was down brings what
  happened meanwhile at once; only each task's latest run goes to the
  hooks, and none of the History copied the first time a peer is linked.

The snapshot lists `peers`, each with `name`, `host`, `state`
(`connecting`, `up` or `down`), `since`, `reason`, `attended` (whether an
`attended` command is set), `summary` (its last `MachineSummary`), `runs`
(records copied), `tasks` (each task as above, with `machine` its name and,
while the link is down, `unreachable` since when) and `probes`. The
snapshot's own `machine` is what this machine is called among its peers
(`[summary] name`, else its host name). `yard peers` prints them and exits 1
while one is unreachable; `yard probes` prints each peer's probes after this
machine's.

## Summary

A dashboard that shows how the house is doing (frosty.house, a wall
display) needs this machine's lamp and what makes it so, not its logs or
its buttons. `[summary]` serves that over HTTP, read-only:

```toml
[summary]
listen = "0.0.0.0:7377"                     # address and port
allow = ["192.168.1.0/24", "172.16.0.0/12"]  # who may ask; this machine always may
name = "rime"                               # default: the host name up to its first dot
```

- **Two requests.** `GET /summary` (or `/`) answers JSON, and `GET
  /log/<machine>/<task>?n=40` the last `n` lines (40 unless asked, at most
  200) of that task's latest log as plain text, without color codes. A
  peer's log is read over its link, as a board reads it; an unknown machine
  or task is 404, a link that is down 503. Any other path is 404, any other
  method 405. There is nothing to change through either.
- **Who.** A peer whose address is not loopback and not in `allow` gets 403
  before its request is read. An IPv4 peer on a dual-stack socket is matched
  as IPv4. A bad `allow` entry is a problem on the board and allows nothing.
- **What.** `{"version":1,"machines":[...]}`, one entry per machine (this
  one first, then each peer): `name`,
  `now`, `lamp` (`red` for a failure or a probe down, `amber` for an
  overdue run, a held probe or a problem in a file, else `green`), `tasks`
  (how many), `failing`, `overdue`, `running`, `next` (the next 8 runs,
  soonest first), `probes` (`total`, `up`, `down`, `held`), `probes_down`
  (down and held ones) and `problems` (how many). Each listed item has
  `id`, `label`, `at` (since when, or when) and, where there is one, `why`
  and a probe's `status`. A peer whose link is down keeps its last summary,
  with `lamp` `grey` and `unreachable_since`.
- **Lists.** Each machine also has, for pages of jobs and monitors:
  - `jobs`: every task, and each exec queued or running on that machine
    (one sent from another machine says so in its `label`, "render (from
    frostyarch)"). Each has `id`, `label`, `kind` (`task` or `exec`),
    `schedule` as a person says it ("daily 01:30", "every 15 min", "hourly
    :45", "Sat 10:00"; a form that fits none is as written; null for a task
    that only runs when asked), `state` (`idle`, `running` or `queued`),
    `next_at`, `last` (`at` it started, `ended`, `ok`, `exit`, `duration_s`
    and `error`, the first error line it printed or why it failed; null
    before its first run) and `runs`, its last 14 (`at`, `ok`,
    `duration_s`), oldest first. A scheduled run that never happened is not
    a run.
  - `probe_list`: every probe, with `id`, `label`, `kind`, `target` (an
    address without user, password or query; the host; or the command
    line), `after`, `every_s`, `fails` (failures in a row that make it
    down), `status` (`up`, `down`, `held`, or `unknown` until its first
    check), `since`, `message` (what its last check said when that was not
    simply fine), `ms` (its last check's time, when it passed) and `hours`:
    24 clock hours, oldest first and the current one last, each with `at`
    (when it began), `worst` (the worst it stood at after a check that
    hour, null when it was not checked), `ms_p50` and `ms_max` (of the
    checks that passed).
  - `probe_changes`: the last 7 days of probes going down and up again,
    newest first, at most 50: `at`, `id`, `label`, `from`, `to`, `message`.
  - `problem_list`: what each of the `problems` is: `file` (the config or
    manifest, `~` for home) and `message`, as the board shows them.

  Times are unix seconds, and a field with nothing to say is null, not left
  out. Each machine works its lists out itself: the runs from its History,
  the hours from its checks (kept in `probe-hours.json`, written each hour
  and when the daemon stops), the changes from `probes.jsonl`. A daemon
  asks each linked peer for its own (`summary` with `here`, over the link
  that is open anyway, all at once, waiting 3 s at most) and keeps the last
  answer, in `peers/<name>/summary.json`, for when it does not come: a peer
  that is away, or one with a yard from before 0.8.0, has the lists it last
  sent, or none.
- **Cost.** It reads the daemon's state through the socket like any
  client, off the event loop, so a slow reader holds nothing; at most 8
  requests are answered at once and the rest are closed. History is read
  once and then only what was added. No polling happens unless someone
  asks, and peers send their lists only when asked.
- **Changes.** `allow` and `name` apply at a reload; a new `listen` waits for
  a restart (the board says so), as does removing the table.

`yard summary` prints the same JSON from the daemon here, whether or not
`[summary]` is set, and exits 1 while the lamp is red.

## The phone

`android/` is a read-only Kotlin and Jetpack Compose viewer app for Android.
It follows one or more machines running `yard serve`, keeping the preferred
hub pinned (or walking the paired list in order) and failing over to any other
awake hub when one goes down.

`yard serve` runs beside `yard daemon` as a normal local socket client (systemd
user unit `packaging/switchyard-serve.service`). Every request is `GET`-only
(other methods return `405`) and requires `Authorization: Bearer <token>` from
`~/.config/switchyard/phone.token` (mode `0600`, opened per request so rotation,
deletion, and `chmod 000` revoke immediately, with a metadata-keyed content
cache, compared in constant time). Connections support HTTP/1.1 keep-alive (idle
or malformed/unauthenticated clients close promptly; `400`/`401`/`405` never
keep alive), `/v1/screen` and `/v1/glance` return `ETag` and honor
`If-None-Match` with `304 Not Modified`, and `/v1/screen`, `/v1/glance`,
`/v1/history`, `/v1/inspection`, and `/v1/log/*` compress responses >= 512 bytes
when the client sends `Accept-Encoding: gzip`.

It follows the daemon only while a phone asks (and for three minutes after),
so an idle viewer costs nothing. When the daemon goes, screen and glance say
`"away": true`, with the lamp `offline` and a notice in front of how things
stood; the app then tries its next hub, and says so when it has none.

| Route | Purpose |
|---|---|
| `GET /v1/hello` | Wire version, current screen version, machine name, `read_only` and `daemon_ok` flags. |
| `GET /v1/screen?after=N` | Pre-digested `yard_core::wire::Screen` (depots, cars, stranded, timeline tracks, recent runs, needs, coming up, tasks with chip names, monitors, machines, battery/health, palette). Long-polls up to 25 s when `after` matches the current version. |
| `GET /v1/glance` | Compact `Glance` payload for the home screen widget, Quick Settings tile, and WorkManager refreshes. |
| `GET /v1/history?task=<id>&limit=<n>` | Folded episodes, week stats, and records (defaults to 150 records when `task` is omitted, capped at 800). |
| `GET /v1/log/<id>?run=<r>&from=<b>` | Incremental ANSI-stripped log chunk with `error_line` and `error_text` resolution, proxied through the daemon (including peer logs over SSH links). |
| `GET /v1/inspection` | Inspection report when `[inspection]` is configured, or `{"configured":false}`. |

Live daemon snapshots are coalesced in `yard serve`: structural changes
(phase, step, queue, failure, probe, place state) bump the version and wake
long-polling clients immediately, while pure memory/CPU ticks while builds are
active are throttled to once every 3 s (idle heartbeat every 60 s). Of a
machine's health the level, which reasons it has and the battery count as
structural; a reading that moves within a reason ("CPU is at 91°C") goes out
with the next version.

`yard pair [--url URL] [--new]` creates or rotates `phone.token` and prints
`switchyard://pair?url=<url>&token=<token>&name=<machine>` (plus an ANSI QR
code when `qrencode` is installed). Opening that link on Android asks for
confirmation and adds the hub alongside any existing paired hubs.

**Watch this run.** Tapping Watch on an active job or the main line starts a
foreground service (`RunWatchService`) that shows an ongoing progress
notification and sends a high-priority alert when the watched job completes or
fails (checking `screen.recent` so ephemeral `yard exec` jobs are caught as
soon as they finish) or when the main line clears. A run that was taken off
the queue before it started is said to be that, not finished. What is watched
is kept with the hub it is on, so a notice opens the log there, and opening the
app starts the service again when the phone or an update had ended it.

## Inspection

An optional tab with one row per repo under the folders in
`inspection.roots`. Each row has a lamp and one line: the single thing that
most needs you ("2 worktrees merged and clean", "github-actions[bot] wrote 14
commits this month"). A click or Enter opens the row on its details and the
actions that apply. With no `[inspection]` table the tab, the scanning and the
state file do not exist.

The git signals start from the six commands in "Git commands before reading
code" (piechowski.io): churn hotspots, bug clusters, bus factor, recent
contributors, monthly rhythm and firefighting. Each is tuned for repos you
own alone or join partway through, and paired with the state of the working
tree, which those commands do not look at.

### Repos and tags

- **Discovery.** Every directory matched by `roots` (a trailing `/*` means
  each child; hidden folders are skipped) that holds a `.git` directory is a
  repo. A directory whose
  `.git` is a file (`gitdir: ...`) is a worktree and folds into the row of
  the repo it belongs to. Nested repos and submodules are not rows.
- **Tags.** Each repo gets tags from its `origin` URL: the owner (the first
  path segment, lowercased: `digitalturbine`, `twinspear-games`,
  `nathanielinman`) and the host's short name (`github`, `gitlab`, or the
  host itself). Groups that hold `mine` repos come first. `inspection.tags` renames tags. A repo whose owner is listed in
  `mine` also gets the tag `mine`. A repo without `origin` gets `local`.
- **Filter.** `/` filters by name; a `#tag` term keeps only repos with that
  tag. A row of tag chips above the list does the same with a click. The
  CLI takes `--tag`.
- **Groups.** Rows group by owner (`group_by = "owner"`), by host, or not at
  all. Within a group: act, then tidy, then clear, then quiet, then by name.

### Findings and severity

Every rule yields findings at a default severity that
`[inspection.severity]` overrides by rule name. A row's lamp is its worst
finding. `info` never lights a row.

| Rule | Family | Default | Fires when |
|---|---|---|---|
| `unpushed` | git | act | a local branch has commits on no remote for more than 3 days |
| `stale_dirty` | git | act | the oldest uncommitted change (by file mtime) is more than 7 days old |
| `temp_worktree` | git | act | a linked worktree with uncommitted files sits in a folder the OS cleans (`/tmp`, `/var/tmp`, the temp dir) while its repo does not |
| `dirty` | git | info | anything is uncommitted |
| `foreign_author` | git | tidy | on a `mine` repo, a commit in the last 30 days is authored by anyone not in `me` |
| `foreign_history` | git | tidy | on a `mine` repo, anyone not in `me` authored a commit in the history, and none in the last 30 days (`foreign_author` covers that) |
| `merged_worktree` | git | tidy | a linked worktree's branch is an ancestor of the default branch and the worktree is clean |
| `merged_branches` | git | tidy | local branches (not checked out anywhere) are ancestors of the default branch |
| `behind` | git | tidy | the current branch is behind its upstream as of the last fetch |
| `old_stash` | git | tidy | a stash is more than 14 days old |
| `big_output` | disk | tidy | `target/`, `node_modules/` or `.godot/` exceeds `big_output` in a repo with no commits for 30 days |
| `quiet` | git | info | no commits for `quiet_after`; the row dims and sinks |

Lamps: `act` uses the stop color, `tidy` caution, a repo with no findings
above `info` is clear (go), and a quiet repo is idle. Inspection lamps never
change the bar icon or the board's aggregate phase; they move on a scale of
days, and the bar is for tasks that need you now. The tab label carries the
act count.

### Details

A row's card has these sections, each left out when it has nothing to say:

- **Now.** Branch, uncommitted count, ahead and behind, stashes, each
  worktree with its branch and state (marked when it sits in a temp
  folder), build output size.
- **Hotspots.** The files changed most in the window (`window`, default one
  year) next to the number of fix commits that touched them. Files high on
  both are marked. Paths matching `ignore` are left out. A commit counts as a
  fix when its subject starts with `fix` as a conventional commit type; in a
  repo where under half of the window's subjects are conventional commits,
  the match falls back to the words fix, bug or broken.
- **Rhythm.** Commits per month for the last 14 months, as a sparkline.
- **People.** Authors by commit count through `.mailmap` (`%aN`), with every
  identity in `me` folded into one. Shown only when the repo has two or more
  human authors; names ending in `[bot]` or `-bot` are marked as bots. The
  card flags a top author with no commits in six months. In a repo that
  squash-merges, these counts are who merged, not who wrote.
- **Contributors.** On `mine` repos, every identity outside `me`, with its
  count and latest date. This is where older `foreign_author` commits stay
  visible after the 30 days; `foreign_history` keeps the row lit until the
  history is rewritten.
- **Firefighting.** Commits in the window whose subject mentions revert,
  hotfix, emergency or rollback, as a count that expands to the list.
- **Actions.** The actions the findings allow, each with its key.

### Actions

| Action | Offered when | Does | Confirm |
|---|---|---|---|
| Remove worktrees | `merged_worktree` | `git worktree remove <path>` for each merged, clean worktree | hold |
| Delete merged branches | `merged_branches` | lists them, then `git branch -d` each (never `-D`) | hold |
| Terminal here | always | the configured `terminal` in the repo or worktree | none |
| Open in editor | always | the configured `editor` on the repo | none |

The daemon checks the condition again just before it acts (still merged,
still clean), and refuses with the reason if it no longer holds. Every action
is a `git` or file command run in the repo; none rewrites history, force
pushes or touches a remote.

### Cost and caching

- **Status.** `git status --porcelain=v2 --branch`, the stash list, unpushed
  commits, worktrees and merged branches, per repo: once a minute while the
  board is open, every ten minutes while it is hidden, and on board open when
  the last sweep is older than 30 seconds. Git runs with
  `GIT_OPTIONAL_LOCKS=0`, so a sweep never takes the index lock from the
  user's own git.
- **History.** Two `git log --no-merges` passes per repo (the window with
  file names, and every commit's author for people) yield all the history
  signals, plus a walk of the build output folders. Results are kept per repo
  in `~/.local/state/switchyard/inspection.json` with the HEAD they were read
  at. A repo is read again when its HEAD moves or its read is a day old, so
  the window rolls forward daily. `yard inspect --refresh` reads every repo
  again. A first pass over a hundred repos takes under half a minute, and
  rows fill in as each repo finishes.
- **Priority.** Sweeps and history passes run on worker threads, one of each
  at a time. On Linux the thread drops to nice 19, which git and the size
  walk inherit. The event loop never waits on git.

### Families to come

The name leaves room for more than git. Later families add findings to the
same rows, lamps and actions:

- **House rules** (v2). Patterns checked against the last 30 days of commit
  messages on `mine` repos, each with a severity: a co-author trailer, an
  attribution footer, an em or en dash.
- **Releases** (v2). Commits since the last `v*` tag and how many are `feat`
  or `fix`, as `info` ("25 since v0.2.0, 18 feat or fix").
- **Custom checks** (v2). `[[inspection.check]]` names a command, the tags it
  runs on, an optional file that must exist, an interval, a `capture` regex
  and a finding template. Checks run through the task runner at heavy-build
  priority, one at a time, and never on board open.
- **Forge** (v3). Pipeline status, open PRs and MRs, and squash-merge
  detection through `gh` and `glab`, with tokens from the environment the
  daemon passes through. Opt-in, since it is the only family that uses the
  network.

### Non-goals

- No fetch, pull or push. "Behind" means behind the last fetch you ran.
- No history rewrites. Old bot commits stay until you rewrite them yourself.
- No code-quality grades or linting beyond what a custom check runs.

## Files and paths

On Linux and macOS (XDG layout on both, since that is where developers keep
their dot-files). On Windows the config lives in `%APPDATA%\switchyard` and
state, logs and run files in `%LOCALAPPDATA%\switchyard`.

| Path | Contents |
|---|---|
| `~/.config/switchyard/config.toml` | Global config. |
| `~/.config/switchyard/phone.token` | Bearer token shared with paired Android viewers (mode 0600). |
| `~/.config/switchyard/tasks.d/*.toml` | Manifests that live outside any repo. |
| `~/.config/switchyard/style.css` | Board style overrides, after `~/.config/bar-anchor/style.css` (every drawer's). Both reload live when saved. |
| `<repo>/.yard.toml` | A repo's own manifest, found through `scan`. |
| `~/.local/state/switchyard/state.json` | History: last results, durations, parameter history, frecency, shelf choices, failures nobody has acknowledged, active Linux failure notification IDs, each schedule's next run and what it missed, bookings. Written whole, at once for results and choices and within seconds for the rest. |
| `~/.local/state/switchyard/state.json.bad` | One that could not be read, kept when the daemon started empty instead (then `.bad.2` and so on). A problem on the board until it is gone. |
| `~/.local/state/switchyard/last-good.json` | What the config and each manifest said when it last parsed. Mode 0600. |
| `~/.local/state/switchyard/approvals.json` | What approved repo schedules run. `approvals.started` marks that they are asked for. |
| `~/.local/state/switchyard/logs/<task>.log` | Default log location. The previous run is kept as `<task>.log.1`. |
| `~/.local/state/switchyard/logs/exec/<task>.<run>.log` | One log per `yard exec` run. |
| `~/.local/state/switchyard/timers/<id>.log` | A watched timer's last run, from the journal. |
| `~/.local/state/switchyard/hooks.log` | What `hooks.on_finish`, `hooks.on_missed`, `hooks.on_probe` and `hooks.on_health` printed, run by run. |
| `~/.local/state/switchyard/peers/<name>/runs.jsonl` | A peer's History, copied over its link. |
| `~/.local/state/switchyard/peers/<name>/copy.json` | A peer's last summary, tasks and probes, as its link last showed them. |
| `~/.local/state/switchyard/peers/<name>/summary.json` | The last summary a peer sent of itself with its lists (jobs, probes, changes), written at most every 10 minutes. |
| `~/.local/state/switchyard/probes.json` | Where each probe stands: up or down since when, failures in a row, its last check. |
| `~/.local/state/switchyard/probes.jsonl` | Every probe change, one JSON line each (`at`, `probe`, `label`, `status`, `from`, `reason`, `down_secs`). |
| `~/.local/state/switchyard/probe-hours.json` | Each probe's last 24 clock hours: the worst it stood at and how long its checks took. |
| `~/.local/state/switchyard/inspection.json` | Inspection cache: per repo, the HEAD it was read at and per-month counts. Only with `[inspection]`. |
| `$XDG_RUNTIME_DIR/switchyard/yard.sock` | Daemon socket (macOS: under `$TMPDIR`; Windows: `yard.port`, a localhost port and token). |
| `$XDG_RUNTIME_DIR/switchyard/daemon.lock` | Held by the running daemon, so two started at once cannot both serve. |
| `~/.local/state/switchyard/daemon.lock` | Held by the running daemon too, so one started with another `XDG_RUNTIME_DIR` (a sandbox, a nested session) cannot run the same schedules a second time. |
| `$XDG_RUNTIME_DIR/switchyard/runs/` | Run specs, exit files, scratch directories, and a phase's environment until its runner takes it. Mode 0700, the files that hold definitions or environments 0600. |
| `$XDG_RUNTIME_DIR/switchyard/runs/active.json` | The runs going on (and a run being launched, written here before its unit starts), for the next daemon. |
| `$XDG_RUNTIME_DIR/switchyard/runs/queue.json` | The main line's queue, for the next daemon. A run leaves this file only after it is written to `active.json`, so an abrupt kill neither drops it nor runs it twice. |
| `$XDG_RUNTIME_DIR/switchyard/runs/<run>.stop` | Asks the runner of a run on a place to stop its container and bring the outputs back. |
| `<serve work>/runs/<stage>/src` | On a place: a run's tree, and its outputs until the sender collects them. Beside it `run`, `held` and `collected` mark how far it got. |
| `<serve work>/runs/<stage>/also/<name>` | On a place: a run's copy of each `[remote].also` folder, kept with its tree. |
| `<serve work>/gone/` | On a place: stages on their way out, until the sweep has deleted them. |
| `<serve work>/last/<hash>` | On a place: a link to the last stage from one machine and directory, which the next stage hard-links unchanged files against. |
| `<serve work>/cache/<repo>-<hash>/` | On a place: a repository's `[remote].caches`, one folder each, kept until removed by hand. |
| `$XDG_RUNTIME_DIR/switchyard/tray.lock` | Held by the running `yard-tray`, so a second launch opens its board instead. |

An isolated Switchyard (a demo, a test, a development build) moves all of it:
`SWITCHYARD_CONFIG_DIR`, `SWITCHYARD_STATE_DIR` and `SWITCHYARD_RUNTIME_DIR`.
With the last one set nothing starts, stops or installs the user's own
services: `yard setup` refuses, and a missing daemon or board is started
directly. An isolated daemon hands that on to its tasks, so `yard` inside one
talks to it; a normal daemon's tasks are not marked so. Inside a task (`YARD_TASK`
set) `yard` never starts a daemon of its own, which would end with the task's
unit.

**Headless, as a system service.** A machine with no desktop (a NAS, a
server) runs the daemon as a system service, as root, with the three
directories above pointing beside the binary (a pool dataset that survives
system upgrades) and `SWITCHYARD_SCOPE=system`: its runs are then units of
systemd's system manager (`systemd-run` and `systemctl` without `--user`),
since no user manager runs there. Nothing in it needs a display: no board is
started, and notifications that cannot be sent are dropped. `yard` on that
machine finds the daemon given the same variables.

## Config reference

```toml
# ~/.config/switchyard/config.toml

# Directories that may contain a .yard.toml. A trailing /* means "each child",
# except linked git worktrees, whose manifest is a copy of their repo's: name
# one outright to have it too.
scan = ["~/code/*"]

# Directories scanned for scripts with @yard header comments.
scripts = ["~/.local/bin"]

# Extra entries for PATH inside task units, and variables passed through from
# the daemon's environment (a sensible desktop set is always passed).
path_prepend = ["~/.local/bin", "~/.cargo/bin"]
env_passthrough = ["SSH_AUTH_SOCK"]

log_dir = "~/.local/state/switchyard/logs"
ok_flash = 6                                   # seconds

# How steps, checks, `run` and hooks run: a program and its "run this string"
# flag. Default: bash -c; on Windows pwsh, powershell or cmd, as installed.
shell = ["bash", "-c"]

terminal = ["kitty", "--class", "float-term", "--hold", "-e"]
editor = ["kitty", "--class", "float-term", "-e", "nvim", "+{line}", "{file}"]

[mainline]
min_free = "16G"      # MemAvailable required before a heavy build starts
mem = "16G"           # default MemoryMax for heavy builds, and for an exec nothing like it has run before
idle_cpu = true       # CPUWeight=idle for heavy builds
nice = 19
share_cores = 4       # builds share the line while together under this many cores; 0: one at a time
quick = 300           # seconds: a job usually done this fast, with known memory, passes jobs that wait; 0: strict order
max_jobs = 3          # most builds on the line at once
show_idle_places = false  # true: every place keeps its card and track while idle
stall = "20m"         # a heavy build this long with no output and no CPU is stalled: flagged, counted at no cores; "never" turns it off
stall_silent = "1h"   # a heavy build this long with no output (even with CPU) is stalled; "never" turns it off
stall_stop = "2h"     # stopped and failed after this long stalled; "never" only flags it
exec_timeout = "4h"   # default wall-clock backstop for `yard exec` without `--timeout`; "never" turns it off

[board]
width = 640
font = "monospace"
bar_namespace = "waybar"
max_height = 0.8      # how much of the monitor's height the panel may take
gap = 8               # pixels between the bar and the panel
open_on = "overview"  # or "last": the tab it was left on

[[tab]]                  # a chip on the Tasks tab
name = "Games"
tags = ["games"]

[[tab]]
name = "Deploys"
tags = ["deploy"]

[shelf]
stale_days = 30       # unpinned tasks unused this long get a Shelf suggestion
tools = "pacman"      # list installed programs with descriptions; or "none"
binds = true          # list niri or Hyprland key binds by title ("Label · search tags")

[[shelf.tool]]
name = "didyoumean"
desc = "spell checker"
cmd = "dym"           # what to run when it is not the name

# Places: peers with Docker that take execs from repos with a [remote]
# table, over their attended link. Filled in the order listed; see Places.
[[place]]
name = "frost"
peer = "frost"                    # the [[peer]] it is (default: its name)
unattended = false                # true: scheduled work may run here (its attended command needs nobody)

# This machine as a place: what it offers its peers' execs; see Places.
[serve]
work = "/mnt/pool/yard"           # where runs keep their trees on it
docker = ["docker"]               # how Docker runs here (default)
uid = 3000                        # optional: the user containers run as
cores = 8                         # default: half of Docker's CPUs
mem = "24G"                       # default: half of Docker's memory
max_jobs = 3
gpu = "nvidia"                    # optional: it can take `gpu = true` jobs
volumes = { roms = "nfs://192.168.1.51/mnt/tank/roms" }   # name -> path or nfs://

[here]
volumes = { roms = "~/roms" }     # the same names, for jobs that spill here

[bar]
icon = "●"            # text shown by `yard bar`; the CSS class carries state
show_count = true     # "● 2" when two failed, build, wait or are overdue

[bar.format]          # text per state instead; {icon} and {count} are replaced
failed = "{icon} {count}"

# Other machines running Switchyard, read over a link; see Peers.
[[peer]]
name = "rime"
ssh = ["broker", "exec", "YARD_LINK_KEY", "--", "yard-ssh"]
host = "yard@192.168.1.51"
yard = "/mnt/Iceberg/yard-peer/yard"   # default "yard"
attended = ["broker", "exec", "YARD_SSH_KEY", "--", "yard-ssh"]  # optional
hooks = false                          # true: hooks here also run for its runs

[roundhouse]
# socket = "/run/rh-peer/rh.sock"   # default: $ROUNDHOUSE_RUNTIME_DIR/rh.sock or $XDG_RUNTIME_DIR/roundhouse/rh.sock

# Optional. Serve the read-only summary over HTTP; see Summary.
[summary]
listen = "0.0.0.0:7377"
allow = ["192.168.1.0/24"]  # who may ask besides this machine
name = "rime"               # default: the host name up to its first dot

# Optional. Read-only phone viewer server (`yard serve` and `yard pair`).
[phone]
listen = "0.0.0.0:8447"     # address and port
url = ""                    # URL written into pair links; empty picks LAN IP
cert = ""                   # PEM certificate (enables HTTPS with key)
key = ""                    # PEM private key

# Optional. Without this table there is no Inspection tab and no scanning.
[inspection]
roots = ["~/code/*"]  # each child holding a .git is a repo; worktrees fold in
mine = ["octocat"]    # remote owners that are yours: tagged `mine`, house rules apply
me = ["Mona Lisa", "octocat"]   # author names that are you (after .mailmap)
group_by = "owner"    # "owner", "host" or "none"
window = "1y"         # history read for hotspots, fixes and firefighting
ignore = ["*.lock", "CHANGELOG.md", "package.json", "*.d.ts"]  # left out of hotspots
quiet_after = "90d"   # no commits this long: the row dims and sinks
big_output = "5G"     # build output size that counts as a finding

[inspection.tags]     # rename tags derived from remotes
"twinspear-games" = "twinspear"

[inspection.severity] # "act", "tidy", "info" or "off" per rule
foreign_author = "act"
```

The tab row is fixed: Overview, Tasks, History, Inspection when
configured, Shelf. Each `[[tab]]` is a chip on the Tasks tab, in the order
written; one with no tags is everything, which the "All" chip always is.

A command run after every finished run; see Hooks:

```toml
[hooks]
on_finish = "~/.config/switchyard/bin/on-finish.sh"
on_missed = "~/.config/switchyard/bin/on-missed.sh"   # a scheduled slot that did not happen
on_probe = "~/.config/switchyard/bin/on-probe.sh"     # a probe went down or came back; see Probes
```

Watched timers, one table each (Linux):

```toml
[[timer]]
unit = "plos-origins-pull-backups"   # the timer, with or without .timer
label = "plos backups pull"          # tile name; defaults to the unit name
description = "copy the Linode's backups"  # defaults to the unit's Description
id = "plos-backups"                  # defaults to the name, '@' and the like as '-'
tags = ["scheduled"]                 # the default, shared with yard adopt cron
```

## Manifest reference

```toml
# <repo>/.yard.toml

[defaults]            # merged into every task in this file
tags = ["games"]
heavy = true

[task.lanternfall]
label = "lanternfall"                 # tile name; defaults to the id
description = "Boot.tscn"             # tile subtitle
dir = "."                             # relative to this file
tags = ["games"]
pin = 1                               # fixed position among its tiles, and a letter on the Overview
heavy = true                          # build takes the main line
mem = "12G"                           # MemoryMax for the build unit
idle_cpu = true                       # CPUWeight=idle + nice for the build unit
env = { GAME_HITCH_DIR = "~/Downloads/hitches" }
steps = [
  "dotnet build",
  { name = "import", cmd = "godot --headless --import" },
]
run = "godot --path . res://Scenes/Main/Boot.tscn"
log = "~/Downloads/lanternfall.log"   # default: log_dir/<id>.log
clean = "rm -rf .godot/mono"          # makes a "Clean build" variant
check = "curl -fsS localhost:8080/health"  # runs after the steps
errors = ["csharp", "godot"]          # error matchers; default: all built in
error_regex = 'FATAL: (?P<msg>.*)'    # extra matcher
confirm = "none"                      # "hold" or "type" for dangerous tasks
notify = "auto"                       # "auto", "always", "failure", "never"
notify_tail = 0                       # include the last N log lines on success
shelf = false                         # start on the Shelf
rerun = "restart"                     # a click while it runs; "ignore" leaves it running
schedule = "03:00"                    # also run on its own; see Schedules
catch_up = true                       # run a missed slot once the daemon is back
timeout = "2h"                        # kill the steps past this and fail; "90s", "20m", "1h30m"
image = "node:22-alpine"              # run the steps in a container of this; see The runner
target = "deck"                       # what this task delivers the repo to; see Targets
shot = "work/frame.png"               # picture sent to Lineside when a run ends ok or failed

[task.lanternfall.retry]              # retry a step that crashed
step = 2                              # 1-based; omit for every step
on = "signal"                         # "signal" (exit >= 128) or "failure"
attempts = 3

[task.hollowdeep.params.seed]
default = "random:u30"                # literal, or random:u16 / u30 / u32
history = 10                          # remembered values in the variants menu
choices = ["small", "large"]          # shown beside it; the first is the default when none is given
capture = 'Floor .* seed (\d+)'       # read the used value back from the log

[[task.hollowdeep.variants]]
name = "small"
label = "Small floor"
params = { size = "small" }           # or run/steps overrides
confirm = "hold"                      # its own guard instead of the task's

[[task.lanternfall.watch]]            # applies to the run phase output
match = '^(SCRIPT )?ERROR:'
title = "runtime error"
urgency = "critical"
throttle = 15                         # seconds between notifications

[remote]                              # execs from this repo run on places; see Places
image = "docker/yard.Dockerfile"      # relative to the repo, which is its context
volumes = ["roms"]                    # needed; a place without them is skipped
outputs = ["work"]                    # relative to the exec's directory, synced back
env = ["SEED"]                        # the caller's variables that go along; no others
caches = ["target", ".godot"]         # relative to the repo; kept on each place between runs
also = ["../game-data/database"]      # folders outside the repo, sent along, read only
places = ["frost", "here"]            # in order; default every place; "here" spills
gpu = false
```

Commands may use `{param}` placeholders and these environment variables:
`YARD_TASK`, `YARD_RUN`, `YARD_SCRATCH` (shared by both phases), `YARD_LOG`,
`YARD_TRIGGER` (`schedule` for a `schedule` or `--at` run, else `manual`; an
exec gets its caller's).

`[defaults]` passes every key on to the file's tasks except `pin`, `schedule`
and `target`, which belong to one task each: a shared time would start the
whole file at once. `env` and `params` are merged by name, every other key is
the task's own or else the default.

### A file that does not parse

The daemon looks at the config, the manifests and the scripts every three
seconds and loads a change once it looks the same a second later, so a save in
progress is not read halfway. A config or manifest that does not parse (or
cannot be read, or is a link whose target is away) is a problem on the board,
and until it does the last version that did counts: its tasks, schedules,
hooks, timers and tabs go on, also after a restart (`last-good.json`). Only a
file that is gone takes its tasks with it. `yard reload` looks at once.

### Guarded tasks

`confirm = "hold"` or `"type"` (on a task, or on one variant) is the daemon's to
keep: it refuses to run, restart or book a guarded task, or to stop one that is
building or running, unless the request carries `confirm` with the task's id.
Leaving the queue and cancelling a booking take nothing. Clients send it only
once the guard was passed:

- A board after the hold, or after the id was typed.
- The CLI after asking on a terminal (y/N for `hold`, typing the id for
  `type`). Without a terminal it refuses, and `--confirm <id>` is the way to
  say that whoever owns the task said yes.
- A `schedule` and a booking that was confirmed run on their own. `yard exec`
  has no guard.

A variant's own `confirm`, lighter or heavier, replaces the task's for what the
variant sets. A run that overrides one of those parameters, or cleans first,
goes through the heavier of the two. A stop goes through the guard the run in
flight did, and so does a run that would replace it. A board or `yard` from before this is refused with a message that
says so.

### Overlays

Files in `~/.config/switchyard/tasks.d/` use the same format. A task there may
set `dir` to any path, which is how you add tasks for repos you cannot commit
to. If the same id is defined twice, an overlay replaces a script's or a repo's
task and a script a repo's, and the board shows a note. Only overlays
hold `[probe.<id>]` tables; see Probes. Of two repos (or two
scripts) the first by path keeps the id, and a problem names the file whose
task is left out.

### Script headers

Any executable in a `scripts` directory becomes a task when it contains
`@yard.` header comments:

```bash
#!/bin/bash
# @yard.label  rotate wallpaper
# @yard.tags   desk
# @yard.alt    pkill -USR2 -f wallpaper.sh
pkill -USR1 -f wallpaper.sh
```

Recognized keys: `id`, `label`, `desc`, `tags`, `alt` (adds a variant),
`heavy`, `confirm`, `pin`, `shelf`, `schedule`, `catch_up`, `timeout`, `shot`.

## Error matchers

Built-in matchers find the first real error after the last run marker:
`csharp` (`CS0103`), `rust`, `go`, `typescript`, `gradle` (Kotlin, Java,
"What went wrong"), `godot` (`ERROR:`, `SCRIPT ERROR:`, `res://` locations),
`python` (tracebacks) and `generic` (`error:`, `fatal:`). A matcher can supply
a file and line, which the board's "open in editor" uses. Godot `res://` paths
resolve against the task directory.

A scheduled run (`YARD_TRIGGER` `schedule` or `timer`) whose failing output
holds broker's refusal, `{"error":"no_grant","names":[...]}`, says so in its
message: "exited with 77: needed a broker grant for NAS_KEY, and scheduled
work may not use one". Scheduled work uses credentials that need no person;
a run by hand that is refused says only how it exited, since its starter is
there to grant it.

## Ordering

- Pinned tiles keep the position given by `pin` and never move.
- Unpinned tiles follow in alphabetical order. Nothing in the grid reorders
  because of use.
- A `yard exec` run's tile comes after every configured task's, so it takes no
  other tile's letter while it is there.
- A tab or chip counts its tasks and marks one holding a failure with a red
  "!" ("5 !"; the tray board's tabs still count them, "5 ✕1"). The
  Overview counts what needs you.
- The Overview's letters go to the pinned tasks, in `pin` order.
- The recent strip shows the five most recently run tasks that are not pinned
  under the chips picked.
- Search ranks by frecency: each run adds weight that halves every 7 days.
- Unpinned, unscheduled tasks unused for `shelf.stale_days` are stale: they keep
  their place among the tiles, dimmed and with a quiet "Shelf?" hint, and the
  Shelf lists them too. Moving one there is explicit (variants menu),
  remembered in `state.json`, and reversible.

## Protocol

The socket speaks newline-delimited JSON. Each request is one line and gets one
reply line, except `subscribe` and `follow`, which keep the connection open
and stream events.

```json
{"cmd":"ping"}
{"cmd":"status"}
{"cmd":"run","id":"hollowdeep","params":{"seed":"7731904"},"variant":null}
{"cmd":"run_at","id":"hollowdeep","at":1795500000,"params":{}}
{"cmd":"run","id":"storefront-deploy","confirm":"storefront-deploy"}
{"cmd":"stop","id":"undertow"}
{"cmd":"stop_run","run":1796234567890123000}
{"cmd":"follow","run":1796234567890123000}
{"cmd":"approve","id":"storefront-nightly"}
{"cmd":"mark","id":"kepler-deck","commit":"ad6132a","failed":null}
{"cmd":"exec","dir":"/home/me/code/kepler","argv":["make","test"],"env":{"PATH":"..."},"mem":"4G","timeout":"20m","follow":true}
{"cmd":"ack","phase":"all","id":"undertow"}
{"cmd":"log","id":"rime.daily-report","from":48113}
{"cmd":"summary","here":true}
{"cmd":"rh_call","req":{"cmd":"snapshot","full":true}}
{"cmd":"rh_watch","on":true}
{"cmd":"peer_rh_call","peer":"rime","req":{"cmd":"trend","span":3600}}
{"cmd":"peer_rh_watch","peer":"rime"}
{"cmd":"toggle","anchor":{"monitor":"DP-2","edge":"bottom","x":2310,"y":1428,"reserved":[0,0,0,24]}}
{"cmd":"subscribe","kind":"board"}
{"cmd":"subscribe","kind":"peers"}
```

Every reply and every snapshot carries `version`, the protocol the daemon
speaks (`yard_core::protocol::VERSION`; a daemon from before it counts as 0).
`status` returns only `aggregate` (used by the bar module instead of requesting
a full snapshot).
The CLI says on stderr, `yard doctor` fails and a board's banner says which of
the two to restart when it is not the client's own. Fields either side does not
know are ignored and missing ones take their default, a state it does not know
reads as idle and a guard as the strictest, so most changes need no new
version. A board passes over an event it cannot read and stays connected; when
that was a snapshot its banner says so.

Events on a subscription are `{"event":"snapshot",...}` (full state),
`{"event":"show","anchor":...}`, `{"event":"hide"}` and
`{"event":"toggle","anchor":...}`. A watched peer's live Roundhouse stream
sends `{"event":"rh_snapshot","snap":{...}}`. The bar subscription receives only
`{"event":"bar",...}` lines, already in waybar's JSON format. A `peers`
subscription receives only `{"event":"peers","peers":[...]}`, each peer's
`name`, `host`, `state`, `reason` and Roundhouse `health` (the last two left
out when empty): at once, when any of those changes (a health that only moved
its `now` has not), and again at least every 30 seconds. It is local, not for
`yard link`. A daemon older than 0.17 answers it with an error.

`exec` answers with the `task` and the `run` it started; every request is a
run of its own. `follow`, and `exec` with `"follow":true` after its reply,
keep the connection open and stream that one run:

```json
{"event":"run","run":1796234567890123000,"task":"exec.kepler.make-test","phase":"queued","message":"queued on the main line behind lanternfall","log":"..."}
{"event":"run","run":1796234567890123000,"task":"exec.kepler.make-test","phase":"idle","log":"...","ended":{"outcome":"failed","code":2,"message":"exit 2 in step 1 of 1","log":"..."}}
```

A run that has already ended is answered from the history; one nobody knows
is an error reply.

`log` reads a task's log (or, with `"run":<id>`, that run's copy in
History) from byte `from` on, or its last 768 KB from a whole line without
it, and answers `{"ok":true,"log":{"from":n,"end":n,"text":"...","head":n}}`.
The next read asks from `end`; an answer whose `from` is not what was asked
means the log started over (a new run) or was cut, and its text is all
there is now. `head` names the run the log is of (a hash of its first line,
0 while unknown): when it changes, the log is another run's that is already
past `end`, to be read anew. A task with no log yet answers an empty `log`
and a `message`. An exec is no task any more once it has ended: its last run's
copy answers, so who follows it still reads its end. It is how a board reads a
log that is on another machine, and the one log request a read-only link passes
on.

`exec` takes `"on":"<place>"` (or `"here"`) for `--on` and `--here`. A run on
a place says where it went in its `queued` and `building` messages ("frost
down (...), running on tank"). The snapshot lists `places` (each with `name`,
`host`, `state`: `unknown`, `checking`, `up` or `down`, `reason`, `until`,
`jobs`, `max_jobs`, `cores`, `cores_used`, `mem`, `mem_used`, `mem_asked`,
`job_cores`, and `job_mem`: each job's `asked`, `used` and `peak` bytes), and each task
and each run on the line carries its `place` while it has one, so a board can
draw a lane per place. A runner's `finished` carries `down` (why it lost the
place) and `again` (true when nothing ran there, so the run is queued again).

With `[inspection]` configured:

```json
{"cmd":"inspection"}
{"cmd":"inspect","dir":"/home/me/code/storefront"}
{"cmd":"inspect_act","dir":"/home/me/code/storefront","action":"remove_worktrees"}
```

`inspection` answers with every row, its findings, actions and details, and
the tags with their counts. `inspect` takes a directory or a repo name and
answers with that one row. `inspect_act` (`remove_worktrees` or
`delete_branches`) answers once the action finishes, with its outcome or the
reason it was refused. `{"cmd":"inspect_refresh"}` reads every repo again.
The snapshot lists `probes`, each with `id`, `label`, `kind`, `target`,
`status` (`unknown`, `up`, `down` or `held`), `since`, `reason`, `fails`
(failures in a row), `fails_down` (how many make it down), `checked`, `ms`,
`next`, `after` and `tags`.

The snapshot carries `inspection: {"repos":n,"act":n,"tidy":n,"rev":n}`
while Inspection is configured; a board refetches when `rev` moves, as it
does for History. `Open` takes a `dir`, so the terminal and editor keys work
on any repo. The CLI has `yard inspect [repo] [--tag <tag>] [--json]
[--refresh]` and `yard inspect <repo> --remove-worktrees | --delete-branches`.

## Keyboard

| Where | Key | Action |
|---|---|---|
| Overview | letter hint | run that pinned task (hold it for guarded tasks) |
| Overview | Shift + hint | open that pinned task's variants |
| Grid | letter hint | run that tile (hold it for guarded tasks) |
| Grid | Shift + hint | open that tile's variants |
| Grid | `[`, `]` | the chip before or after (through All) |
| Grid | arrows, Enter | move, run the selected tile (hold Enter for guarded tasks) |
| Grid | Space | variants for the selected tile |
| Every tab | `/` | filter (not in a task's strip) |
| Every tab | Tab, Shift+Tab, 1-5 | switch tabs: 1 Overview, 2 Tasks, then History, Inspection (when configured) and Shelf (Tab from the filter and a menu too; digits in a log too) |
| Filter | Enter | what Enter does on the tab: run the outlined tile or Shelf row, open the selected episode or repo |
| Filter | Down | leave the filter for the tab (in the Shelf: move) |
| Menu | arrows or `j` `k`, Enter | move, choose; hold Enter (or the row's own key, or the mouse on it) for a guarded row |
| Menu | its keys, `s` | choose that row; star the selected parameter value |
| Any but the Overview | ctrl+l | switch the main line between train and timeline |
| Log | `y` | copy the error with context, else the end of the log |
| Log | ctrl+c | copy the text selected with the mouse |
| Log | `e` | open the error location in the editor |
| Log | `r` | run again (not an exec: its caller runs it) |
| Log | `f` | follow output |
| Log | `a` | acknowledge (clear the red lamp) |
| Log | `t` | the log in a terminal |
| Log | arrows, Page Up, Page Down, Space | scroll |
| History | arrows or `j` `k`, Enter | move, expand the selected episode |
| History | `o` or Right | open the selected task's runs |
| Strip | Left, Right | step through runs |
| Strip | `r`, `l`, `s`, `y` | replay the run, open its log, open its shot, copy its error |
| Shelf | arrows, Enter | move, run the selected task or tool |
| Shelf | Shift+Enter | the selected tool's man page |
| Shelf | any letter | filter, starting with it |
| Inspection | arrows or `j` `k`, Enter | move, open the selected row's details |
| Inspection | `#` | filter by tag |
| Inspection | `w`, `b` | hold to remove merged worktrees or delete merged branches (the open card's) |
| Inspection | `t`, `e` | terminal or editor in the selected repo |
| Inspection | `r` | read every repo again |
| Any | Esc | back, then close |

Both boards take the table from `yard_core::keys`, which also says:

- A key acts once per press. Only moving, scrolling and typing repeat. The
  Linux board follows bar-anchor's convention, where a held letter or Space
  never repeats, so there `j`, `k` and Space move or scroll once per press.
- With Ctrl, Alt or Super down a letter does nothing but ctrl+l and, in a log,
  ctrl+c; on the Linux board every other chord goes to GTK, and while the
  filter has the keyboard ctrl+l is the filter's too. Shift, not the letter's case, opens variants, so Caps Lock changes
  nothing.
- Enter with nothing selected runs nothing. The selection is a task's, stays
  with it when the grid changes, and is scrolled into view.
- A log that opened by itself (opening the board on a fresh failure, or a
  press on a tile that failed within the last two seconds) acknowledges nothing,
  and ignores its letters for 600 ms, so a finger aimed at the grid does not
  either.

A mouse press runs its tile when the left button comes up over it without
having left it; right opens the variants and the middle button does nothing. A
hold ends when its key or button comes up, the pointer leaves, the tab or page
changes, a menu opens, or the board hides or loses the keyboard. A guarded run
asked for where there is nothing to hold (the recent strip, a Shelf row, a
replay, a typed parameter) opens a menu with one row that can be held.

## Security notes

- The socket is created with mode 0600 inside `$XDG_RUNTIME_DIR`. On Windows
  the daemon listens on 127.0.0.1 only, and every connection must first send a
  random token from a file in the user's own `%LOCALAPPDATA%`.
- Manifests run commands. Switchyard only reads manifests from paths you list
  in `scan`, `scripts` and `tasks.d`; a cloned repo's `.yard.toml` does
  nothing until its directory matches a `scan` entry. Then its tasks are on the
  board, where someone has to run them, and its schedules wait for `yard
  approve` (see Schedules).
- A `confirm` guard is kept by the daemon (see Guarded tasks). It stands
  between a task and a slip or a script, not between you and your own user: any
  process of yours can send the confirmation.
- Inspection only reads repos. It runs `git` with `-c core.fsmonitor=false`
  and without hooks, so a cloned repo's config cannot make a scan run code.
  Custom checks (v2) come only from the global config, never from a repo.
