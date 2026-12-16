# Proposal: schedules and monitoring across machines

Status: proposed 2026-12-16, nothing built. Decisions waiting on Nate are
listed at the end.

Scheduled jobs and monitors are spread over four schedulers today: Switchyard
on the desktop, TrueNAS cron on rime, Uptime Kuma on rime, and systemd timers
on the desktop and the Linode. Each reports somewhere different, and some of
them only work while the desktop is up. This proposal puts every machine's
schedules on one engine, gets every machine's state onto the board, and keeps
Discord alerts independent of the desktop.

## The principles

- **Input plane:** FROSTYARCH, where Nate works and the board runs.
- **Output plane:** Discord.
- **Monitoring:** the board shows the state of everything, on every machine.
- **Processing:** jobs run natively on the machine that does the work.
- **Kuma:** retired once Switchyard covers what it does.

Three rules follow from them, and the design holds to each:

1. **Nothing unattended needs a person.** No scheduled, booked or watched job
   may depend on an interactive broker grant. The desktop may dispatch work
   to places while someone is there; work on a timetable lives on the machine
   that does it.
2. **Alerts leave from where the problem is.** A machine posts its own
   failures to Discord. The desktop being off, asleep or logged out changes
   what the board knows, never what Discord hears.
3. **Someone watches the watchers.** Every machine that alerts is itself
   watched from somewhere else, including from outside the house.

## What is true today

Checked on 2026-12-16 against the machines, not the notes. Where the brief
and the machines disagreed:

- **Switchyard does not post to Discord.** Nothing in this repo names Discord
  or a webhook. A failed scheduled run lights the bar, lands in History and,
  through `hooks.on_finish` (`~/.config/switchyard/bin/on-finish.sh`), opens a
  red alarm task in Waybill's `ops` project. The only desktop job that reaches
  Discord is `plos-drift`, whose own script posts to `#plos`.
- **No scheduled task dispatches to a place.** Every scheduled task's steps
  were read: none calls `yard exec`, `lowprio` or `YARD_SSH_KEY`. The two
  things that use places today are `plos-sweep` (started by hand) and
  `exec.picture-disc.picture-disc-batch` (an agent's exec, running on
  hoarfrost at the time of writing). The rule holds today by accident, not
  by design.
- **hoarfrost is not monitored at all.** Kuma has no monitor for it. Its
  TrueNAS alert service posts to Discord; its E-Mail alert service is enabled
  but (per the homelab notes) never configured.
- **Nothing notices rime going down.** Kuma runs on rime, so a dead rime takes
  its monitors with it. The house has no off-box check.
- **Two of Kuma's monitors depend on the desktop.** "PoS Origins backups" and
  "PoS Origins certificate" are push monitors fed by the desktop's
  `plos-origins-pull-backups` timer. A desktop left off for 26 hours turns
  them red with nothing wrong on the box.
- **Kuma's alerts come in bursts.** In the last 30 days its state changes
  cluster: 14 to 28 changes inside one ten-minute window on 2026-11-22,
  11-24, 11-27, 11-29, 12-04 and 12-06, every HTTP monitor going down and up
  together (a network or proxy blip, not 14 broken apps). The Discord batcher
  exists to fold these.
- **`radarr-swap` (cron 4) has nothing left to do.** Its last runs searched
  0 movies; the movie pass finished on 2026-10-30. It still runs nightly.

## Inventory

"Moves to" is the proposed home. An *outpost* is Switchyard running headless
on that machine (see Design).

### Desktop (FROSTYARCH)

Switchyard tasks with a `schedule` (`~/.config/switchyard/tasks.d`):

| Task | When | What | Moves to |
|---|---|---|---|
| `git-notes-auto-update`, `git-tasks-auto-update` | hourly | pull and push the notes and Waybill repos | stays: the working copies are here |
| `pkglist-refresh` | 02:55 | refresh `pkglist/` before the backup | stays |
| `sites-nightly-backup` | 03:00 | push private and work repos to their remotes | stays |
| `home-backup` | 03:10 | restic backup of `$HOME` to `~/Rime` | stays: it backs up this machine |
| `home-backup-verify` | Sun 06:00 | restore a sample and compare | stays (the password lives here) |
| `readme-drift`, `links-drift` | 03:30, 03:35 | dot-files against this machine | stays |
| `platform-sweep` | 04:00, heavy | every app builds for each platform it claims, from local checkouts | stays |
| `plos-drift` | 08:00 | plos-db consumers against master, posts to `#plos` | stays (local checkouts, the box over Nate's ssh) |
| `broker-vulncheck` | Mon 09:30 | govulncheck on credential-broker | stays |
| `launchpad-appready-release` | Mon-Fri 09:00 | work repo tag watch | stays (work access) |
| `daypress-apply`, `daypress-stock` | 05:00, Sun 09:00 | wallpaper | stays |
| `steam-pull` | 09:00 | Steam sales into the dashboard (public-tier secrets) | stays; see decision 7 |
| `cf-limits` | every 15m | Workers Free limits and the edge guard's switches | stays; see decision 7 |
| `elvui-status` | hourly | the ElvUI bot's `/status` says Online | a probe on an outpost |

Watched systemd timers (`[[timer]]` in `config.toml`):

| Timer | When | Moves to |
|---|---|---|
| `plos-origins-pull-backups` (user) | 10:00 UTC | a task on rime's outpost: the box's backups belong on the NAS (in the B2 sync), and Kuma's push monitors stop depending on the desktop |
| `broker-cert-renew` (user) | daily | stays: broker lives here |
| `btrfs-scrub@-`, `btrfs-scrub@data` (system) | monthly | stay |

Not watched and staying that way: the distro's housekeeping timers (snapper,
fstrim, paccache, man-db, shadow, tmpfiles, archlinux-keyring) and the
user's `swaync-popup-watchdog` (every 30 s). The crontab is empty; its jobs
moved to `tasks.d/cron.toml` on 2026-11-23.

### rime (TrueNAS 25.04, 192.168.1.51)

TrueNAS cron, every job wrapped in `run-logged.py` (log, `status.json`, last
25 lines to `#alerts` on failure). All stay on rime; they move from TrueNAS
cron to rime's outpost.

| Cron | When | Job | Reports to |
|---|---|---|---|
| 1 | hourly | `chmod -R 777 /mnt/Iceberg/video` | disabled: delete |
| 2 | every 15m | `kuma-push.py`: NAS health, middlewared fds, SMART, scrub, cert, off-site backup | Kuma push 24-28 |
| 3 | Sun 04:00 | `app-auto-update.py` | Discord, Kuma push 29 |
| 4, 5 | 01:00, 07:00 | `radarr-swap.py`, `--report` | Discord |
| 7, 8 | 01:30, 07:05 | `sonarr-swap.py`, `--report` | Discord |
| 9 | 07:20 | `audio-default-fix.py` | Discord when it fixes something |
| 10 | hourly :45 | `plex-added-guard.py` | Discord summary at 07:45 |
| 11 | 07:25 | `import-check.py` | Discord |
| 6 | 07:30 | `daily-report.py` | Discord, Kuma push 30 |
| 12 | Sat 10:00 | `anime-dub/dubweekly.py` | Discord, Kuma push 37 |
| 13 | 01:45 | `d1-backup.py` | Discord on failure, Kuma push 38 |

TrueNAS's own schedules stay TrueNAS-managed; the outpost only watches their
results (through the checks `kuma-push.py` already makes):

| What | When |
|---|---|
| Init script 2: `middlewared_nofile.py` | at boot |
| Snapshots of `Iceberg/private` | hourly (kept 2 days), daily (kept 30) |
| Cloud Sync 1: `private` to B2 | 02:00 |
| Scrub `Iceberg` | Sat 00:00, threshold 35 days |
| SMART short / long | Wed 03:00 / the 15th 01:00 |
| middlewared's own cron: config backup, boot-pool scrub, update download, drivedb | nightly, weekly |
| Alert services: Discord `#alerts` (Slack type) on, SNMP trap on, E-Mail off | on alert |

Long-running apps with schedules of their own (Liner Notes' write job every
10 minutes, Seerr's scans, the arrs' internal tasks) stay inside their apps;
the outpost probes their health endpoints.

Uptime Kuma (notifications through the batcher, notification 2):

| Monitors | Kind |
|---|---|
| 2, 3, 5, 9, 11, 15-22, 40, 45: Immich, Tautulli, House dashboard, Karakeep, NPM, Plex, Radarr, Prowlarr, SABnzbd, Sonarr, TrueNAS, UniFi, Cameras, Seerr, Liner Notes | HTTP through NPM, every 60 s |
| 36 Alert batcher, 39 Wi-Fi guard | HTTP to rime's ports, 60 s and 120 s |
| 23 Internet | ping 1.1.1.1 |
| 24-28 NAS health, SMART, scrub, SSL certificate, off-site backup | push from `kuma-push.py` |
| 29, 30, 37, 38 | push from the jobs above, "it ran" windows |
| 31, 35 PoS Origins backups, certificate | push from the desktop's timer |
| 32-34 PoS Origins telnet, TLS, WebSocket | TCP to play.plainsofsedia.com, 60 s |

### hoarfrost (TrueNAS 25.04, 192.168.1.14)

No cron jobs, init scripts, snapshot tasks, cloud syncs or apps. TrueNAS runs
a scrub of `slush` (Sun 00:00), SMART tests (short daily 03:00, long Sun
02:00) and middlewared's own cron. Its alerts go to Discord. Its only other
work is Switchyard place runs as `yard`. Nothing watches it.

### Elsewhere

| Where | Schedule | Watched by |
|---|---|---|
| plos Linode | `plos-origins-backup.timer` 09:00 UTC, `certbot.timer` | Kuma 31-35, indirectly |
| Cloudflare Worker `guard` (twinspear-internal) | every 5 min | the desktop's `cf-limits` |
| Cloudflare Worker `twinspear-internal` | hourly | nothing |
| Cloudflare Worker `det33` telemetry | hourly at :17 | nothing |
| Cloudflare Worker `elvui-discord-bot` | every 6 h | `elvui-status` |
| GitHub Actions `dependencies.yml` (layover, tablet, tannoy) | Mon 06:17 UTC | GitHub's own email |
| Spelunkr Pi, Knulli, Steam Deck | none | none, on purpose: they are often off |

## Design

```mermaid
flowchart LR
  subgraph rime
    RO["outpost<br/>tasks, probes"] --> BA["Discord batcher"]
  end
  subgraph hoarfrost
    HO["outpost<br/>tasks, probes"]
  end
  subgraph desktop["FROSTYARCH"]
    YD["yard daemon<br/>own tasks + mirrors"] --> BO["board"]
  end
  HO -- "failures, probe changes" --> BA
  HO -. "rime down: direct webhook" .-> DI["Discord"]
  BA --> DI
  YD -- "own failures" --> BA
  YD -- "pull feed over SSH<br/>(read-only key)" --> RO
  YD -- "pull feed" --> HO
  RO -- "heartbeat" --> WA["watchdog Worker<br/>(Cloudflare)"]
  HO -- "heartbeat" --> WA
  RO <-. "probe each other" .-> HO
  WA -- "a machine went quiet" --> DI
```

### Outposts: Switchyard headless on each machine

The same `yard` binary runs as a headless daemon on rime and hoarfrost: the
schedule clock, the runner, History, error matchers, overdue detection and
hooks that the desktop already trusts, without the board, the main line UI,
Inspection or places.

- **Install.** A static (musl) `yard` in a dataset on the machine's own pool
  (`/mnt/Iceberg/yard-outpost`, `/mnt/slush/yard-outpost`), with its config,
  `tasks.d` and state beside it. A TrueNAS init script (POSTINIT, like
  `middlewared_nofile.py`) starts it as a system unit with `Restart=always`.
  The pool and init scripts survive TrueNAS upgrades; nothing is installed in
  the read-only system image.
- **Scope.** It runs as root, as the cron jobs do now (they call `midclt`,
  `docker` and the arrs' APIs). Tasks run as system units through the
  systemd backend with a system scope added beside the user scope, or the
  process backend where there is no systemd.
- **Manifests.** Each outpost reads only its own `tasks.d` (overlays, so no
  approvals). `run-logged.py` stays as the first step wrapper during the move
  so each job's Discord message and log stay byte-for-byte the same; once a
  job has run on the outpost for a while, its wrapper goes and the outpost's
  own log and hook take over.
- **Missed and hung runs.** Overdue already exists. Two additions: a hook for
  a missed slot (`hooks.on_missed`, so the existing `on_finish` scripts keep
  their meaning), and a `timeout` per task so a hung job ends as a failure
  instead of silently skipping every later slot. This is what replaces Kuma's
  "it ran" push monitors 29, 30, 37 and 38: a job that does not run is an
  overdue task, and its machine says so.

### Probes: uptime checks as Switchyard's own kind

Kuma checks things every minute. As scheduled tasks that would be 1,440
History records a day per check; the desktop's History holds 12,560 runs in
8 MB today, so 30 checks a minute would swamp it within a day. Checks get a
kind of their own:

```toml
# rime outpost: tasks.d/probes.toml (sketch, not final syntax)
[probe.plex]
http = "https://plex.frosty.house/identity"
every = "1m"
fails = 2              # consecutive failures before it is down
after = "npm"          # quiet while the probe it depends on is down

[probe.npm]
http = "https://nginx.frosty.house/"
cert_days = 14         # down when the certificate has less left

[probe.plos-telnet]
tcp = "play.plainsofsedia.com:4000"
after = "internet"

[probe.internet]
ping = "1.1.1.1"

[probe.nas-smart]
cmd = "/mnt/Iceberg/scripts/nas-check.py smart"   # exit code is the verdict
every = "15m"
```

- Kinds: `http` (status, optional `keyword`, `cert_days`), `tcp`, `ping`,
  and `cmd` for anything else. They shell out (`curl`, `ping`), as places
  shell out to `ssh`, so the daemon gains no HTTP stack.
- History records only changes (down with the reason, up with how long it
  was down) and one daily line per probe (uptime, median latency). The board
  shows each probe as a lamp under a Monitors chip, per machine.
- `after` names the probe a check depends on. When NPM or the internet is
  down, the probes behind it stay quiet, so a proxy blip is one alert, not
  fourteen. This is the burst pattern in Kuma's history.
- `kuma-push.py` splits into `nas-check.py <health|smart|scrub|cert|offsite>`,
  each a `cmd` probe; `health` keeps the middlewared open-file guard.

### Alerts: from the machine, through the batcher

- Each outpost's `on_finish`, `on_missed` and probe-change hooks post to
  rime's Discord batcher on a new `/yard` route, which folds bursts the way
  its `/kuma` route does (one message per channel after 3 quiet minutes).
- When the batcher can't be reached (rime is down), hoarfrost's hook posts
  straight to a webhook of its own, one message per incident ("rime
  unreachable since 14:02; 17 probes behind it held"). The `after` chain
  keeps that to one message.
- The desktop's own scheduled failures go to Discord the same way, from its
  `on_finish` hook, beside the Waybill alarm it files now. Today they never
  reach Discord.
- rime keeps its daily all-clear report; it can read the outpost's History
  for the "everything ran" line, so Nate keeps seeing things work.

### Watching the watchers

- **Each other.** rime probes hoarfrost's outpost and hoarfrost probes
  rime's (`yard ping` over the read-only feed, or a health port), so either
  one dying is posted by the other.
- **From outside.** Each outpost sends a heartbeat every 5 minutes to a small
  Cloudflare Worker whose cron (every 5 min) posts to Discord when a machine
  is quiet for 15 minutes, and again when it comes back. That covers both
  NAS boxes down at once, a power cut and the house's internet. The same
  Worker can take a beat from each of the other Workers' crons, so a Worker
  that stops firing is noticed too. About 900 requests a day, well inside
  Workers Free (which `cf-limits` already watches).
- The desktop is not watched: being off is its normal state. Its jobs catch
  up when it is back (`catch_up = true`), as now.

### Getting state onto the board: pull

The desktop pulls; nothing pushes to it.

- The desktop's config names each outpost:

  ```toml
  [[outpost]]
  name = "rime"
  ssh = ["broker", "exec", "YARD_FEED_KEY", "--", "yard-ssh"]
  host = "yard-feed@192.168.1.51"
  ```

- The daemon keeps one SSH session per outpost. The key's `authorized_keys`
  line pins it to one command (`yard feed`), from 192.168.1.55 only, no pty,
  no forwarding. `yard feed` speaks the daemon's own JSON-lines protocol
  over stdio, limited to reading: the snapshot, History since a run id, and
  one run's log.
- The desktop mirrors each outpost's History into
  `history/outposts/<name>/runs.jsonl` and fetches a log when one is opened.
  Task ids on the board are `<machine>.<id>` (`rime.daily-report`), the way
  execs are `exec.<repo>.<name>`.
- **While the desktop is off or asleep** nothing is lost: each outpost keeps
  its own History (400 days), runs its schedules and posts its own alerts.
  When the desktop wakes, it reconnects and catches up from the last run id
  it has. The board shows each machine's lamp with "heard 4s ago" or
  "unreachable since 14:02"; an unreachable outpost dims its tiles rather
  than turning them red, since the watchdog and its peer already alert.
- Acknowledging a remote failure is kept on the desktop, by run id. The
  desktop's `on_finish` hook also runs for mirrored records (with
  `YARD_MACHINE` set), so Waybill alarms cover every machine, filed when the
  desktop hears of them.
- Push was considered and rejected: it needs the desktop to listen on the
  network and an outbox on every outpost for the hours it sleeps, for no gain
  over a cursor.

### Credentials for unattended work

The rule: unattended work uses only credentials that live on the machine
that runs it, scoped to that job. Broker's private tier is for attended work.

| Credential | Where | Scope |
|---|---|---|
| `YARD_FEED_KEY` (new) | broker, public tier, so the board's feed needs no touch | forced command `yard feed`, read only, from the desktop's address, on a `yard-feed` user with no sudo |
| `YARD_SSH_KEY` | broker, private tier, as now | dispatch to places: attended work only |
| Outpost webhook and batcher tokens | each machine, `0600` file on its pool | post to Discord or the batcher |
| Watchdog heartbeat token (new) | one per machine, on its pool | POST its own heartbeat |
| plos backup pull key (new) | rime | a backup-only user on the Linode, forced to read-only rsync of `/srv/plos-origins/backups` |
| Desktop public-tier secrets (`STEAM_FINANCIAL_API_KEY`, `CLOUDFLARE_D1_TOKEN`) | broker, as now | unchanged: public needs no touch |

What broker would need, smallest first:

1. Nothing, to start: the feed key fits the public tier, and the outposts'
   own secrets live on the outposts, as rime's do today.
2. **Copies.** When a secret also lives on a machine (a webhook on rime, a
   token on hoarfrost), broker records where: `broker copy NAME --to
   rime:/mnt/Iceberg/yard-outpost/secrets.env` (Nate's command, one touch)
   writes it through the root key and remembers the copy. `broker ls` shows
   copies, and `broker set` on a copied secret offers to push the new value,
   so a rotation does not leave a stale copy behind.
3. Optional: a lint (a dot-files check, not Switchyard) that reads
   `tasks.d` and `broker ls --json` and fails when a scheduled task names a
   private secret.

### Holding the no-grant rule in Switchyard

- `[[place]]` gains `unattended = true|false` (default false). Scheduled,
  booked and timer-started runs, and execs started from inside them
  (`YARD_TRIGGER` is passed into the task's environment), never take a place
  that isn't `unattended`: they run here when the repo allows it, otherwise
  they fail with "rime needs an attended key: scheduled work may not use it".
  Both places stay attended; this only makes today's accident a rule.
- A scheduled run whose log holds broker's `{"error":"no_grant",...}` line
  ends with that as its error ("needed a broker grant for NAS_ROOT_SSH_KEY:
  scheduled work may not"), through a `broker` error matcher.

### Alternatives considered

- **Keep TrueNAS cron, add a reporter.** `run-logged.py` already writes a log
  and `status.json`; it could also write Switchyard History records for the
  desktop to pull. Least new code, and the schedules stay in the TrueNAS UI.
  Rejected as the end state: two schedule languages, no catch-up, missed runs
  worked out after the fact by `health.py`, and probes would still need a
  home. It is the fallback if the outpost turns out hard to run on TrueNAS.
- **systemd timers plus a reporter on each box.** TrueNAS regenerates its
  system configuration; hand-made units in `/etc` do not survive upgrades,
  and the same reporter problem remains.
- **Switchyard in a TrueNAS custom app (Docker).** The jobs need the host's
  `midclt`, Docker socket and pools, so the container would need privileged
  mode and host mounts: no isolation gained, more to debug.
- **Off-the-shelf (Cronicle, healthchecks.io, Gatus).** Each is one more UI
  that is not the board, and Nate does not look at Kuma for the same reason.
- **Dispatch from the desktop to places.** Ruled out by rule 1.

## Kuma, monitor by monitor

| Kuma | Becomes |
|---|---|
| HTTP app checks (2, 3, 5, 9, 11, 15-22, 40, 45) | `http` probes on hoarfrost's outpost, `after = "npm"`: they test the apps from another box, the way a client reaches them |
| 36 batcher, 39 Wi-Fi guard | `http` probes on hoarfrost |
| 23 Internet | `ping` probe on both outposts; the root of every `after` chain |
| 24-28 NAS health, SMART, scrub, cert, off-site | `nas-check.py` `cmd` probes on rime |
| 29, 30, 37, 38 job windows | overdue on rime's tasks, with `on_missed` |
| 31 PoS Origins backups | the backup pull task on rime (fails when no backup newer than 30 h came) |
| 35 PoS Origins certificate | `http` probe with `cert_days = 20` |
| 32-34 PoS Origins ports | `tcp` probes on hoarfrost (or on the watchdog Worker, decision 3) |
| (none) hoarfrost | rime's probe of hoarfrost's outpost, plus the watchdog |
| (none) rime as a whole | hoarfrost's probe of rime's outpost, plus the watchdog |

## Migration plan

Each step is small, ships on its own, and can be undone by re-enabling what
it replaced. Kuma keeps running until step 9.

1. **The rule, on the desktop.** `unattended` on `[[place]]`, the `no_grant`
   matcher, the lint. Desktop failures to Discord through the batcher.
2. **Headless daemon.** `yard daemon --headless` with explicit config and
   state directories, a system scope for the systemd backend, probes,
   `on_missed`, `timeout`. A musl build in the release workflow. Spec, README
   and skill updated in the same commits.
3. **hoarfrost outpost.** Install on hoarfrost first: it runs nothing today,
   so nothing can break. A heartbeat and a few probes of hoarfrost itself.
4. **Watchdog Worker.** Heartbeats from hoarfrost; a test by stopping the
   outpost and watching Discord.
5. **The feed.** `yard-feed` user and key, `[[outpost]]` on the desktop, the
   board's machine lamp and mirrored History. hoarfrost shows on the board.
6. **Probes beside Kuma.** All of Kuma's HTTP, ping and TCP monitors as
   probes on hoarfrost, posting to the batcher's `/yard` route. Two weeks
   side by side; a script compares the probes' changes with Kuma's
   `heartbeat` table (Kuma keeps 365 days, UTC).
7. **rime outpost, one job at a time.** Install, then move each cron job
   with `run-logged.py` as its step, disabling the TrueNAS cron entry in the
   same change (never two clocks). Order: `plex-added-guard`, the 07:xx
   reports, `d1-backup`, `anime-dub`, `app-auto-update`, the swap jobs.
   Disabled entries stay a week for rollback, then go. `kuma-push.py` splits
   into `nas-check.py` probes last.
8. **The plos backup pull moves to rime.** Backup-only user on the Linode,
   rime's task, the desktop timer and its `[[timer]]` entry removed,
   `PLOS_BOX_*_PUSH` dropped from `box.env`.
9. **Retire Kuma.** Export its monitor list and state changes to a file,
   snapshot `Iceberg/ix-apps`, stop and delete the app, remove NPM host
   `uptime.`, its DNS record and the batcher's `/kuma` route. Update the
   homelab skill and `health.py` (which reads the outpost's state instead).
10. **Clean up.** Drop the `run-logged.py` wrappers once each job's outpost
    log is trusted; delete cron 1 and, if Nate agrees, cron 4.

## Risks

- **A root daemon on the NAS.** A Switchyard bug now runs as root on rime.
  Today's cron jobs already run as root from the pool, so the trust is the
  same, but the code is bigger. The feed key cannot run anything.
- **Exec on the pool.** The binary must be allowed to execute from its
  dataset (`zfs get exec`). Check before step 3; the init script can copy it
  to `/run` at boot otherwise.
- **TrueNAS upgrades.** A static binary avoids glibc drift; the init script
  and pool survive upgrades. The system-scope systemd calls are the part to
  re-test after each TrueNAS release.
- **The batcher is on rime.** When rime is down, alerts go direct and Discord
  allows 5 webhook posts per 2 s; the `after` chain and one-message-per-
  incident keep hoarfrost under that.
- **Double runs during the move.** A job enabled in both clocks runs twice
  (two swap batches in one night). Each move disables the TrueNAS entry in
  the same change, and step 7 checks `status.json` the next morning.
- **False alarms at midnight.** The UDM's firmware updates restart DNS and
  routing for 1 to 3 minutes. `fails = 2` with 60 s probes and the internet
  root probe absorb it.
- **Losing Kuma's history.** One export before deletion keeps it.
- **A public-tier feed key.** Any process on the desktop can read the
  outposts' History and logs (media titles, job output; no secrets by
  design). If the board should also run or stop remote tasks, that needs a
  second, attended key (decision 2).
- **Switchyard's scope.** The spec says "not a system monitor" and "runs
  things on this machine". Outposts and probes change both; the non-goals
  need rewriting with this, not quietly bending.

## Decisions for Nate

1. **Engine on the NAS boxes:** a headless Switchyard outpost (recommended),
   or keep TrueNAS cron and add a reporter to `run-logged.py`?
2. **Remote control from the board:** read-only (recommended to start), or
   also run, stop and acknowledge on outposts, with an attended key?
3. **Off-site watchdog:** a new small Worker, or fold the heartbeats into the
   `guard` Worker that already runs every 5 minutes? And should probes of
   public things (the plos box's ports, theoestudio.com status) run from that
   Worker, outside the house, rather than from hoarfrost?
4. **Discord channels:** everything to `#alerts` through the batcher, or a
   channel of its own for Switchyard (desktop and outposts)?
5. **Feed key in broker's public tier:** OK?
6. **Broker copies:** build `broker copy` and copy tracking, or keep
   per-machine secrets as hand-placed files with a note?
7. **Desktop jobs that could move:** the plos backup pull to rime
   (recommended); `cf-limits` and `steam-pull` to an outpost so they run
   while the desk is off (the Steam key's whitelist is the house's WAN
   address, which every box shares; worth checking), or leave both here?
8. **Waybill alarms for remote failures:** file them when the desktop hears
   of them (recommended), or Discord only?
9. **`radarr-swap` (cron 4):** it searched 0 movies its last runs. Keep it
   for new 1080p imports, or drop it?
10. **NAS scripts in git:** `/mnt/Iceberg/scripts` is versioned by `.bak`
    files today. Put it and the outposts' `tasks.d` in a private repo with a
    `make deploy`?

## What changes where, when built

- `docs/design.md`: outposts, probes, `[[outpost]]`, `unattended`,
  `on_missed`, `timeout`, the feed protocol, mirrored History, rewritten
  non-goals.
- README: the outpost install and the Monitors chip.
- `skills/switchyard/SKILL.md`: probes, outposts, the unattended rule.
- The homelab skill: rime's and hoarfrost's outposts replace the cron and
  Kuma sections.
- dot-files: `[[outpost]]` entries, the lint, the Discord hook.
