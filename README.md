<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/switchyard-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/switchyard-light.svg">
    <img alt="Switchyard" src="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/switchyard-dark.svg" height="64">
  </picture>
</p>

<p align="center">
  <img src="docs/assets/hero.svg" width="100%" alt="A dark desktop under a floating Gantry bar of frosted pills, with Neovide open on ledger-api's invoice.ts. Switchyard's 3-aspect signal is amber: storefront is building on the main line. A click springs the board out of it on its Overview tab: the main line with storefront on it and ledger-api and android queued behind, their train of cars over an hour's timeline, then the pinned tasks with their letters. storefront finishes and ledger-api takes the line, then fails in tsc: the signal turns red, the editor underlines minimumCharge on line 212, android takes the line, and ledger-api waits under Needs you. A click on it opens its log on the TypeScript error, which acknowledges the failure: the signal is amber again, for android. The error is copied with its context and a click outside closes the board.">
</p>

<!-- docs -->
<p align="center"><a href="https://lamproom.github.io/switchyard/"><b>Docs</b></a>: setup, every command and every config key, on one page.</p>
<!-- /docs -->

<p align="center">
  <b>A dispatch board for the scripts you keep writing.</b><br>
  Builds, launches, deploys and one-off scripts, one click from your bar, menu bar or tray.<br>
  Live state on every task, logs that open on the first real error,<br>
  and a queue that keeps heavy builds from freezing your machine.
</p>

<p align="center">
  <a href="https://github.com/Lamproom/switchyard/releases/latest"><img src="https://img.shields.io/github/v/release/Lamproom/switchyard?color=88c0d0&amp;label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-a3be8c" alt="Linux, macOS and Windows">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-b48ead" alt="MIT license"></a>
</p>

<table>
  <tr>
    <td width="52%" valign="bottom"><img src="docs/assets/screens/history-feed.png" alt="The History tab: this week's numbers, then today's runs folded into episodes: storefront 9 ok and 23% slower in next build, ledger-api broken for 18 minutes and fixed by a commit, a deploy, and yesterday's failed load test."></td>
    <td width="48%" valign="bottom"><img src="docs/assets/screens/history-strip.png" alt="One task's strip: a bar per run over six days against its usual time, three red failures this morning, and the card for one of them with its TypeScript error, the last green commit and a copy button."></td>
  </tr>
  <tr>
    <td colspan="2" align="center"><sub><b>History.</b> Every run folds into episodes, so you read your week instead of its logs: what broke, what fixed it, what got slower and what you waited on.</sub></td>
  </tr>
</table>

<table align="center">
  <tr>
    <th></th>
    <th>🐧 Linux</th>
    <th>🍎 macOS</th>
    <th>🪟 Windows</th>
  </tr>
  <tr>
    <td><b>Install</b></td>
    <td colspan="2" align="center"><code>curl -fsSL https://raw.githubusercontent.com/Lamproom/switchyard/main/install.sh | sh</code></td>
    <td><code>irm https://raw.githubusercontent.com/Lamproom/switchyard/main/install.ps1 | iex</code></td>
  </tr>
  <tr>
    <td><b>Or with</b></td>
    <td><code>paru -S lamproom-switchyard-bin</code> (<a href="https://github.com/Lamproom/pkgbuilds#install">setup</a>)</td>
    <td><code>brew tap lamproom/switchyard https://github.com/Lamproom/switchyard</code><br><code>brew install switchyard</code></td>
    <td><code>scoop bucket add switchyard https://github.com/Lamproom/switchyard</code><br><code>scoop install switchyard</code></td>
  </tr>
  <tr>
    <td><b>The board</b></td>
    <td>A layer-shell panel that grows out of your bar icon</td>
    <td>A menu bar icon that opens the board</td>
    <td>A tray icon that opens the board</td>
  </tr>
  <tr>
    <td><b>Tasks run in</b></td>
    <td>systemd user units, kernel memory caps</td>
    <td>background-priority process groups, memory cap enforced by the daemon</td>
    <td>Job Objects, hard memory cap, idle priority</td>
  </tr>
</table>

<p align="center"><sub>The one-liners finish with <code>yard setup</code>, which starts Switchyard at login and writes a starter config. After paru, brew or scoop, run it once yourself.</sub></p>

---

## Why

Every developer desktop grows a pile of little launchers: a bar button that
builds the app, a script that deploys the API, a keybind that rotates the
wallpaper. Each one starts as five lines of bash. A year later they are a
drawer of icons with no memory of what happened, logs you open in a terminal
and scroll by hand, and builds that can take the whole machine down if two of
them start at once.

Switchyard replaces that pile with one small daemon and one panel:

- **Tasks live next to the code.** A `.yard.toml` in a repo is all it takes. No
  bar config edits, no bar reloads, and anyone who clones the repo gets the same
  tasks.
- **Every task has a lamp.** Idle, queued, building, running, ok, failed. The
  bar icon shows the one that needs you.
- **Failures explain themselves.** The log opens on the first real error, with
  a key to copy it and a key to jump to the line in your editor. A lamp stays
  red, across restarts too, until you open that log, acknowledge the failure
  or the task passes.
- **Heavy builds take turns.** On the "main line", started only when enough
  memory is free, capped and at idle CPU priority so your browser, music and
  calls keep running. A build that turns out to use a core or two shares the
  line instead of holding the rest behind it.
- **It opens from where you clicked.** The board springs out of the bar icon,
  wherever your bar is.

## The real thing

These are screenshots of the board running against the fake projects in
[`examples/demo`](examples/demo), which you can try without touching your own
setup. Two fake peers come with it: rime, a second daemon with scheduled jobs
and probes, and hoarfrost, which never answers:

```sh
cargo build && examples/demo/run-demo.sh
```

<table>
  <tr>
    <td width="33%" valign="top"><img src="docs/assets/screens/grid-shot.png" alt="The board: one heavy build on the main line with another waiting, two dev servers running with memory sparklines, a failed build in red."><br><sub>One heavy build on the main line, the next one queued, two servers running, a failure waiting to be read.</sub></td>
    <td width="33%" valign="top"><img src="docs/assets/screens/log-shot.png" alt="The failed task's log with the TypeScript error highlighted and action buttons."><br><sub>A failure opens on its first real error.</sub></td>
    <td width="33%" valign="top"><img src="docs/assets/screens/menu-shot.png" alt="A task's variants menu: restart, a variant, recent branches to replay, and built-in actions."><br><sub>Shift plus a letter: variants, recent branches to replay, and everything else a task can do.</sub></td>
  </tr>
</table>

## A closer look

<table>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/assets/log.svg" alt="A failed task's log with the TypeScript error line highlighted and action buttons below."><br>
      <b>Logs that open on the error.</b> Built-in matchers for C#, Rust, Go,
      TypeScript, Gradle, Godot and Python find the first real failure. Press
      <kbd>y</kbd> to copy it with context, <kbd>e</kbd> to open the file at
      that line.
    </td>
    <td width="50%" valign="top">
      <img src="docs/assets/mainline.svg" alt="The main line: one heavy build running, two waiting, a light task running beside them, and a memory bar with a start limit."><br>
      <b>The main line.</b> Tasks marked <code>heavy</code> build one at a
      time. The next one starts by itself when the slot frees up and memory
      allows. Each build runs in its own capped systemd unit. The strip
      shows the line as a train of waiting jobs with their waits and usual
      times; its <b>Timeline</b> switch (or <kbd>ctrl</kbd>+<kbd>l</kbd>)
      draws the last hour of builds and the projected queue instead. It
      stays for an hour after the line goes idle, so you can look back.
      With places, the train is a card per machine (its jobs, load, the
      hour's runs, and why it is down) and the timeline a track per machine.
    </td>
  </tr>
</table>

### Everything else it does

| | |
|---|---|
| **Overview** | The board opens on it: the main line whole (its cars or places and the hour's timeline), every red task, missed run and unapproved schedule with one click to its log or a rerun, the next scheduled runs, and your pinned tasks with their letters. `[board] open_on = "last"` opens on the tab you left instead. |
| **Tasks and chips** | The Tasks tab holds every tile under a row of chips: each `[[tab]]` you configure, then any tag none of them covers. Click one, or Shift+click to add more (games and checks together); <kbd>[</kbd> and <kbd>]</kbd> step through them. The tab row itself stays put (Overview, Tasks, History, Inspection, Shelf), so it always fits. |
| **History** | Every run is recorded with its step times, retries, queue wait, peak memory and commit, and folded into episodes by day: "broken for 18m, fixed by 3f2a1c", "9 ok, 23% slower in next build". Open a task's strip to see every run as a bar against its usual time, and any past run's own log. `yard history` prints the same in a terminal. |
| **Schedules** | `schedule = "03:00"` (or `hourly`, `mon-fri 09:00`, `every 15m`, five cron fields) runs a task on its own, with the same log, lamp and History as a click. `catch_up = true` runs a slot missed while you were logged out once you are back; any other slot that passes without a run marks its tile and the bar overdue. A schedule in a repo's own manifest waits for one `yard approve <id>`, and for another when its commands change; your overlays and scripts need none. `yard run <id> --at 18:00` (or `tomorrow 08:00`, `in 30m`) books a single run instead. `yard adopt cron` turns your crontab into scheduled tasks and tells you which lines to remove. |
| **Watched timers** | On Linux, list systemd timers you did not write as `[[timer]]` entries in the config and each gets a read-only tile: last result with its journal as the log, next run, History, and a red lamp when its service fails. Running a user timer's tile starts it now. Switchyard never edits the units. |
| **Exec** | `yard exec -- make test` (or any command) takes a turn on the main line like a heavy task: queued behind other builds, held until memory is free, capped at what that command was seen to need (or `--mem`), bounded by `--timeout` (or `[mainline] exec_timeout`, default 4 hours), and kept in History with its log. Its output and exit code come back as if it ran in place, also across a restart of the daemon, so a wrapper script or a coding agent can use it instead of running heavy work beside everything else. If a followed caller dies outright (SIGKILL), its queued or running exec is stopped after a 10-second reconnect grace. `--once` skips a command that already passed on the same files (the git working tree, uncommitted changes included), so a check run while working is not run again by the pre-push hook. A command that usually ends in under five minutes and whose memory is known passes jobs that wait ahead of it, and starts beside a build too new to judge (`[mainline] quick`). A build with no output and smoothed CPU below 2% for 20 minutes (or no output regardless of CPU for 1 hour, `[mainline] stall_silent`) is flagged stalled and stops holding cores, and after 2 hours it is stopped and fails saying so (`[mainline] stall`, `stall_stop`). |
| **Places** | Give a peer with Docker (a NAS or spare box running Switchyard) a `[serve]` table saying what it offers, name it in a `[[place]]` here, and add a `[remote]` table in a repo: that repo's execs run there, each over one attended link to the peer. The working tree (uncommitted changes too) goes over, only the files that changed, the image built once per Dockerfile change, output streamed back live with the real exit code, named output folders synced back, failed runs included, named build caches (`target`, `.godot`) kept on each place so runs start warm, and folders outside the repo a job reads (a sibling repository's data) sent along read only. Places are filled in order, each with its own cores, memory and job limits, read live from the peer (a job that has used more cores than a place offers waits for one that fits); one that cannot be reached is skipped for a minute with the reason, and the job goes on to the next. A run goes on at the place while this machine sleeps or its grant runs out, and its output waits there until it is collected. The main line strip shows a card per place with its jobs and load, and a red one with the reason when it is down; an idle place drops off after an hour unless `[mainline] show_idle_places = true`. `yard exec --on <place>` or `--here` picks; `yard places` shows each one. Scheduled work only goes to places marked `unattended = true`, so nothing on a timetable waits on a key that needs you. |
| **Targets** | `target = "deck"` (or `web`, `steam`, any word) on a task that puts a repo somewhere makes its last good run's commit "what the deck has". The task's tile shows its place as a chip, amber when it is behind the repo's head or was built from uncommitted changes, and red when the last try failed; `yard where` prints the table. A deploy done by hand is recorded with `yard mark <id>` (or `--failed "deck asleep"`). Switchyard only learns the word; the task's own script knows where the place is. |
| **Hooks** | `hooks.on_finish` runs your command after every finished run with `YARD_TASK`, `YARD_OUTCOME`, `YARD_TRIGGER`, `YARD_ERROR` and the run's log in its environment: file a todo when a nightly job fails, close it when the job passes. `hooks.on_missed` runs the same way when a scheduled slot did not happen. A hook that fails shows on the board. |
| **Probes** | `[probe.<id>]` tables in `tasks.d` check that something is up: `http` (status, a keyword, days left on the certificate), `tcp`, `ping`, or a `cmd` whose exit code decides. Two failures in a row make one down, `after = "proxy"` holds an app's alert while the proxy in front of it is down, and only changes are recorded and handed to `hooks.on_probe`, so a check every minute costs nothing while all is well. `yard probes` shows each one. |
| **Peers** | Run Switchyard on each machine and add a `[[peer]]` (its name, the ssh that reaches it, the host) for each other one: the daemon keeps a link to `yard link` there, shows its lamp and failures, copies its History, says when it went away and links again when it is back. `yard peers` lists them; the summary covers them all. The boards show the whole swarm: each peer's tiles under a chip of its own (dimmed, "unreachable since 14:02", while it is away), every machine's probes under Monitors, and a peer's log read over the link. A read-only link's key needs nobody; running or stopping a peer's tasks takes its `attended` key. |
| **Summary** | `[summary] listen = "0.0.0.0:7377"` with `allow = ["192.168.1.0/24"]` serves `GET /summary`: each machine's lamp, failing and overdue tasks, probes down and next runs as JSON, for a house dashboard, with every job's last runs and every probe's last day hour by hour, and `GET /log/<machine>/<task>` the end of a task's latest log. Read-only, refused to anyone not allowed. `yard summary` prints the same JSON. |
| **Inspection** | Optional: add `[inspection]` with `roots = ["~/code/*"]` and a tab lists every repo there with one lamp and the thing that most needs you: commits on no remote, old uncommitted work, merged worktrees and branches, bots committing to your repos. A card shows churn and bug hotspots, monthly rhythm, who writes the code and build output size, and holding <kbd>w</kbd> or <kbd>b</kbd> clears merged worktrees or branches. Tags from each remote (`github`, your org) filter the list. `yard inspect` prints the same in a terminal. |
| **Anchoring** | The panel grows out of the icon you clicked, on any edge. [Gantry](https://github.com/Lamproom/gantry) says which edge it sits on, on any compositor; under another bar the click comes from Hyprland's IPC, and niri and sway get the panel at the bar's usual edge. `yard doctor` says which of these it found. |
| **Variants** | Hold a tile (or <kbd>Shift</kbd> + its letter) for its variants: clean build, typed parameters with history (rerun yesterday's branch), open the log, open in your editor, a terminal in the repo, copy the exact command. |
| **Guarded tasks** | `confirm = "hold"` makes a task fire only after a 1.2 second hold, of its tile, its letter or a row of its variants. `confirm = "type"` asks you to type its name. The daemon refuses anyone who did neither: `yard run` asks in a terminal and, without one, wants `--confirm <id>`. For deploys that drop users. |
| **Keyboard** | Open it with a keybind and every tile has a letter. Two keystrokes run anything. `/` filters every task, ranked by how often and how recently you used each task. |
| **Survives restarts** | Every phase runs in a systemd transient unit. Restarting your bar or the daemon never kills a running app or dev server, and the daemon picks running tasks back up. |
| **Runtime watch rules** | Regexes on a running task's output raise throttled notifications, for errors that only show up 20 minutes in. |
| **The Shelf** | A dense list for tasks you rarely run, your installed CLI tools with their descriptions, and your compositor key binds. Stale tasks get a quiet suggestion to move there. |
| **Waybar module** | `yard bar` streams the aggregate state as waybar JSON. No polling: one idle process instead of a script per button per second. |
| **Script headers** | Any script with `# @yard.label ...` comments becomes a task without a manifest. |

## On your phone

Switchyard includes a read-only Android viewer app (`android/`) that follows one
or more hosts running `yard serve`, failing over automatically when a hub or its
daemon goes down. Add `[phone]` to `config.toml` (optional `cert` and `key` for HTTPS),
enable `packaging/switchyard-serve.service`, and run `yard pair` to print the
pairing link and QR code.

<table>
  <tr>
    <td width="25%" valign="top"><img src="docs/assets/screens/android/live.png" alt="Live view on Android: main line status, Watch line toggle, depot cards with running builds and queued jobs, and a 1-hour projected timeline."><br><sub><b>Live</b>: active builds, places, ETAs, timeline, and Watch toggles.</sub></td>
    <td width="25%" valign="top"><img src="docs/assets/screens/android/tasks.png" alt="Tasks view on Android: filter chips, search box, task rows with status lamps and target badges."><br><sub><b>Tasks</b>: chips, filter, targets and status across peers.</sub></td>
    <td width="25%" valign="top"><img src="docs/assets/screens/android/history.png" alt="History view on Android: weekly build/wait/failure totals and day-grouped episode cards."><br><sub><b>History</b>: weekly stats, episodes and per-task run strips.</sub></td>
    <td width="25%" valign="top"><img src="docs/assets/screens/android/fleet.png" alt="Fleet view on Android: machine health cards, battery badge, paired hubs button and probes."><br><sub><b>Fleet</b>: machine health, battery, probes and paired hubs.</sub></td>
  </tr>
</table>

## Install

**On Arch**, add [Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds#install) to your paru config once, then:

```sh
paru -Sy --pkgbuilds && paru -S lamproom-switchyard-bin
yard setup
```

The one-liners at the top download the latest prebuilt release for `x86_64`
Linux or Windows (macOS and `aarch64` Linux build from source via `cargo`),
put `yard` and its board in `~/.local/bin` (or `%LOCALAPPDATA%\Programs\switchyard`
on Windows) and run `yard setup`. Nothing needs an app store, and nothing is
quarantined: files fetched by `curl`, `brew` or `scoop` are not flagged the way
browser downloads are.

| Platform | Needs | Starts at login through |
|---|---|---|
| Linux | GTK 4.12+ and `gtk4-layer-shell` 1.0+ for the board (packaged on Arch, Fedora, Debian 13 and Ubuntu 25.04 or newer); systemd for kernel-enforced caps, other inits get daemon-enforced caps | systemd user units |
| macOS | macOS 11 or newer | LaunchAgents |
| Windows | Windows 10 or newer | the `Run` key in your user registry, plus a Start menu entry to pin |

```sh
# Arch: the board's libraries
sudo pacman -S --needed gtk4 gtk4-layer-shell libnotify
# Debian and Ubuntu
sudo apt install libgtk-4-1 libgtk4-layer-shell0 libnotify-bin
```

**From source** (any platform with Rust):

```sh
git clone https://github.com/Lamproom/switchyard
cd switchyard
./install.sh            # builds, installs to ~/.local/bin, runs `yard setup`
```

`yard doctor` checks the setup; `yard setup --uninstall` removes the login
items and leaves your config alone.

**On a server or NAS** (no desktop): each release also has
`switchyard-x86_64-unknown-linux-musl.tar.gz`, a static `yard` with no board
that runs on any x86-64 Linux, old glibc or none. Run its daemon as a system
service; see "Headless, as a system service" in
[docs/design.md](docs/design.md).

## Quick start

On **macOS and Windows** there is nothing to wire up: the signal is in your
menu bar or tray after `yard setup`. Skip to step 3.

On **Linux**:

**1. Put the signal in your bar.** [Gantry](https://github.com/Lamproom/gantry) shows it by itself. In a waybar config:

```jsonc
"custom/switchyard": {
  "exec": "~/.local/bin/yard bar",
  "return-type": "json",
  "on-click": "~/.local/bin/yard toggle",
  "on-click-right": "~/.local/bin/yard ack"
}
```

Use the full path: a waybar started by systemd usually does not have
`~/.local/bin` on its `PATH`.

The module's CSS class is the aggregate state (`idle`, `building`, `queued`,
`running`, `ok`, `overdue`, `failed`), so you can color it in `style.css`.
`failed` includes a probe that is down, and `overdue` a file with a problem:

```css
#custom-switchyard.building { color: #ebcb8b; }
#custom-switchyard.failed   { color: #bf616a; }
#custom-switchyard.overdue  { color: #ebcb8b; }
#custom-switchyard.ok       { color: #a3be8c; }
```

**2. Bind a key.** In niri's `config.kdl`:

```kdl
Mod+Y hotkey-overlay-title="Switchyard board" { spawn "yard" "toggle" "--center"; }
```

In Hyprland's Lua config:

```lua
hl.bind("SUPER + Y", hl.dsp.exec_cmd("~/.local/bin/yard toggle --center"))
```

or the classic syntax: `bind = SUPER, Y, exec, ~/.local/bin/yard toggle --center`.

The Shelf lists your niri or Hyprland binds by their titles or descriptions, and its filter
searches them. Words after a ` · ` are search tags, shown dimmer, so a bind
you've forgotten turns up under what you'd type for it:

```lua
hl.bind("SUPER + ALT + V", hl.dsp.exec_cmd("concourse clip"),
  { description = "Clipboard history · paste copy yank" })
```

(`bindd = SUPER ALT, V, Clipboard history · paste copy yank, exec, ...` in
the classic syntax.) Under the Lua config Hyprland can't say what a bind
without a description runs, so the Shelf shows only its dispatcher, such as
`exec_cmd`.

**3. Tell it where your code is.** `~/.config/switchyard/config.toml`
(`%APPDATA%\switchyard\config.toml` on Windows):

```toml
scan = ["~/code/*"]

[[tab]]                # a chip on the Tasks tab
name = "Projects"
tags = ["projects"]
```

**4. Add a task.** In a repo, run `yard add` to scaffold a manifest from what it
finds (Godot, Cargo, npm, Make), or write one:

```toml
# ~/code/storefront/.yard.toml
[task.storefront]
tags  = ["projects"]
heavy = true
steps = ["pnpm install", "pnpm build"]
run   = "pnpm start"
pin   = 1

[task.storefront.retry]
step = 2
on = "signal"        # the bundler gets OOM-killed now and then on a cold cache
attempts = 3
```

The tile appears within a few seconds. Click it.

## Manifests

A manifest holds one or more tasks. The common keys:

| Key | What it does |
|---|---|
| `steps` | Build commands, run in order. A failing step stops the task. |
| `run` | A long-running command after the steps, at normal priority. |
| `heavy` | The steps take the main line. One heavy build at a time. |
| `mem` | Memory cap for the build unit, like `"12G"`. |
| `pin` | Fixed position on the board. Unpinned tiles never reorder. |
| `params.<name>` | A typed parameter with `default`, `history` and a `capture` regex. Use it as `{name}` in commands. |
| `variants` | Named alternatives with their own params or commands. |
| `retry` | Retry a step on a crash signal or on any failure. |
| `watch` | Notify on matching lines from the running task. |
| `confirm` | `"hold"` or `"type"` for tasks you should not fire by reflex. |
| `check` | A command that must pass after the steps, such as a health check. |
| `schedule` | Also run on its own: `"03:00"`, `"hourly"`, `"mon-fri 09:00"`, `"every 15m"` or five cron fields. Add `catch_up = true` to run a missed slot later. |
| `timeout` | Kill the steps past this time and fail, saying so: `"90s"`, `"20m"`, `"2h"`. |
| `image` | Run the steps in a Docker container of this image (`"node:22-alpine"`), the task's directory mounted where it is, as you, with only the task's `env`: for tools a machine lacks. Linux and macOS. |
| `target` | Where the task puts the repo, in one word (`"web"`, `"deck"`): its last good run's commit is what that place has. See `yard where`. |
| `shot` | Picture produced by the run (relative to the task dir, `{param}` and `~` supported): sent to Lineside via `lineside add` when a run ends `ok` or `failed`, and linked on its History card. |

The full reference, with every key and the config file, is in
[docs/design.md](docs/design.md#manifest-reference). Example manifests live in
[`examples/`](examples).

Tasks for repos you cannot commit to go in `~/.config/switchyard/tasks.d/` with
an explicit `dir`.

## CLI

```text
yard toggle [--center]     show or hide the board (what the bar click runs)
yard ls                    list tasks with their state
yard run <id> [-p k=v]     run a task, with parameters or --variant
yard run <id> --at 18:00   run it once later (tomorrow 08:00, fri 17:30, in 30m)
yard stop <id>             stop a task or cancel its --at run
yard log <id> [-f]         print or follow a task's log (a peer's too: rime.<id>)
yard history [id]          what ran, folded into episodes by day
yard inspect [repo]        what each repo needs from you (with [inspection])
yard ack [id]              acknowledge failures: clear the red lamps
yard approve [id]          let a repo's schedule run; list those that wait
yard exec [--timeout 20m] -- <command>  run a heavy command on the main line, output here (--help: flags;
                                          --once skips one that passed on these same files)
yard places [--json]       each place: up or down and why, its jobs, load and memory asked
yard where                 what each target has: at head, behind or failed
yard probes [--json]       each probe: up, down or held, since when and why; then each peer's
yard summary               the read-only summary as JSON: lamps, jobs and their runs, probes by the hour
yard peers [--json]        each linked machine: linked or unreachable since when, and its lamp
yard link [--attended]     the far end of a link from another machine (an ssh key's forced command)
yard mark <id>             record a deploy done outside Switchyard
yard add                   scaffold a .yard.toml in the current repo
yard adopt cron            turn your crontab into scheduled tasks
yard bar                   waybar module: stream the aggregate state
yard status [--json]       one line: the state the bar shows, and why
yard doctor [--json]       check the setup; exits 1 when something is broken
yard restart               restart the daemon; what runs goes on
yard daemon                run the daemon (the user unit does this)
```

### For coding agents

[`skills/switchyard`](skills/switchyard/SKILL.md) is an agent skill that writes
and fixes `.yard.toml` manifests and chases down a failed task from its log.
Copy the folder into your agent's skills directory, then ask it to add
Switchyard tasks to a repo.

## Keyboard

| Key | In the grid | In a log |
|---|---|---|
| letter | run that tile (on the Overview, that pinned task) | |
| <kbd>Shift</kbd> + letter | its variants | |
| <kbd>/</kbd> | filter | |
| arrows, <kbd>Enter</kbd> | move, run the selected tile | scroll |
| <kbd>Tab</kbd>, <kbd>1</kbd>-<kbd>5</kbd> | switch tabs (<kbd>1</kbd> Overview, <kbd>2</kbd> Tasks) | switch tabs |
| <kbd>[</kbd> <kbd>]</kbd> | the chip before or after | |
| <kbd>ctrl</kbd>+<kbd>l</kbd> | main line: train or timeline | |
| <kbd>y</kbd> | | copy the error with context |
| <kbd>ctrl</kbd>+<kbd>c</kbd> | | copy the selected text |
| <kbd>e</kbd> | | open the error in your editor |
| <kbd>r</kbd> | | run again |
| <kbd>a</kbd> | | acknowledge |
| <kbd>o</kbd> (History) | open a task's runs | |
| <kbd>←</kbd> <kbd>→</kbd> (a strip) | step through runs; <kbd>r</kbd> replay, <kbd>l</kbd> its log, <kbd>s</kbd> its shot | |
| letters, <kbd>Shift</kbd>+<kbd>Enter</kbd> (Shelf) | filter it; the selected tool's man page | |
| <kbd>w</kbd> <kbd>b</kbd> (Inspection) | hold to clear an open repo's merged worktrees or branches | |
| <kbd>t</kbd> <kbd>e</kbd> (Inspection) | a terminal or your editor in the selected repo | |
| <kbd>Esc</kbd> | back (clear the filter), then close | back |

## Theming

The board wears the look every drawer in the suite shares (bar-anchor's
`look`): the same palette, panel, tabs, tiles and footer as the other apps'
drawers, whatever your bar's colors. It is plain GTK CSS, with every color an
`@ba_` token. Overrides for every drawer go in
`~/.config/bar-anchor/style.css`, and for the board alone in
`~/.config/switchyard/style.css`. The board reloads both as soon as you
save one, so no restart is needed. For example:

```css
@define-color ba_accent #88c0d0;
@define-color ba_panel  rgba(30, 32, 36, 0.94);
window.switchyard .tile { border-radius: 6px; }
```

The font is `[board] font` in `config.toml`.

## How it works

```mermaid
flowchart LR
  M["Manifests"] --> D["yard daemon"]
  D -- "supervisor" --> U["systemd units · process groups · Job Objects"]
  U -- "progress, exit" --> D
  D <-- "local socket" --> B["yard-board (Linux) · yard-tray (macOS, Windows)"]
  D -- "socket" --> W["yard bar (waybar)"]
  B -. "anchor" .-> H["Hyprland IPC · tray icon position"]
```

The daemon owns all state in one event loop. Each task phase runs under the
platform's own supervisor: a transient systemd user unit on Linux, a process
group at background priority on macOS, a Job Object on Windows. Each keeps the
task alive if the daemon restarts and reports its memory use without spawning
anything. The board is a separate client that stays resident while hidden, so
opening it is only an animation. Design notes and the protocol are in
[docs/design.md](docs/design.md).

## Status

Switchyard is young and built for one person's desktop first: Arch, niri and
Gantry. Hyprland and waybar work as well, and other layer-shell compositors
get the board without the anchoring. Issues and pull requests are welcome.
There is no hosted CI: `.githooks/pre-push` (turn it on with
`git config core.hooksPath .githooks`) runs `cargo fmt`, clippy for Linux,
macOS and Windows, and the end-to-end tests on Linux and, under wine, for
Windows. macOS is compiled and linted, not tested.

## License

[MIT](LICENSE)
