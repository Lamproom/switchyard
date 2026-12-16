# Proposal: schedules and monitoring across machines

Status: proposed 2026-12-16, revised the same day with Nate's answers.
Nothing is built. The questions still open are at the end.

Scheduled jobs and monitors are spread over four schedulers today: Switchyard
on the desktop, TrueNAS cron on rime, Uptime Kuma on rime, and systemd timers
on the desktop and the Linode. Each reports somewhere different, and some
only work while the desktop is up. This proposal puts every machine on one
engine, makes the machines equals that can each show the whole swarm, and
keeps Discord alerts independent of any one of them.

## The principles

- **Input plane:** FROSTYARCH, where Nate works and the board runs.
- **Output plane:** Discord `#alerts`, plus Waybill for what must not be
  forgotten. Discord tells Nate; Waybill holds the work accountable.
- **Monitoring:** any board shows the state of everything, on every machine.
- **Processing:** jobs run natively on the machine that does the work.
- **Kuma:** removed, not migrated. Nate never looks at it.

Three rules follow:

1. **Nothing unattended needs a person.** No scheduled, booked or watched job
   may depend on an interactive broker grant. Work on a timetable lives on
   the machine that does it.
2. **Alerts leave from where the problem is.** A machine posts its own
   failures. One machine being off, asleep or logged out changes what its
   peers know, never what Discord hears.
3. **Someone watches the watchers.** Every machine that alerts is watched
   from somewhere else, including from outside the house.

## What is true today

Checked on 2026-12-16 against the machines:

- **Switchyard does not post to Discord.** A failed scheduled run lights the
  bar, lands in History and, through `hooks.on_finish`
  (`~/.config/switchyard/bin/on-finish.sh`), opens a red alarm task in
  Waybill's `ops` project. Only `plos-drift` reaches Discord, from its own
  script.
- **No scheduled task dispatches to a place.** No scheduled task's steps call
  `yard exec`, `lowprio` or `YARD_SSH_KEY`. Places are used by `plos-sweep`
  (by hand) and agents' execs. The rule holds by accident, not by design.
- **hoarfrost is not monitored.** Kuma has no monitor for it.
- **Nothing notices rime going down.** Kuma runs on rime.
- **Two Kuma monitors depend on the desktop.** "PoS Origins backups" and
  "PoS Origins certificate" are fed by the desktop's
  `plos-origins-pull-backups` timer.
- **Kuma's alerts come in bursts.** 14 to 28 state changes inside one
  ten-minute window on six days in the last 30, every HTTP monitor going down
  and up together: one blip, many messages.
- **`radarr-swap` is gone.** Its nightly runs had searched 0 movies since the
  movie pass finished (2026-10-30). Cron jobs 4 and 5 (the swap and its
  report) were deleted on 2026-12-16 at Nate's word; the script and its state
  stay, since `sonarr-swap.py` reads `pass_complete` from it.

## Inventory

"Goes to" is where each one lives once this is built. A *peer* is Switchyard's
daemon on a machine (see Design).

### Desktop (FROSTYARCH)

| Task | When | What | Goes to |
|---|---|---|---|
| `git-notes-auto-update`, `git-tasks-auto-update` | hourly | pull and push the notes and Waybill repos | stays: the working copies are here |
| `pkglist-refresh` | 02:55 | refresh `pkglist/` before the backup | stays |
| `sites-nightly-backup` | 03:00 | push private and work repos | stays |
| `home-backup` | 03:10 | restic backup of `$HOME` to `~/Rime` | stays: it backs up this machine |
| `home-backup-verify` | Sun 06:00 | restore a sample and compare | stays |
| `readme-drift`, `links-drift` | 03:30, 03:35 | dot-files against this machine | stays |
| `platform-sweep` | 04:00, heavy | each app builds for its platforms, from local checkouts | stays |
| `plos-drift` | 08:00 | plos-db consumers against master, posts `#plos` | stays (local checkouts) |
| `broker-vulncheck` | Mon 09:30 | govulncheck on credential-broker | stays |
| `launchpad-appready-release` | Mon-Fri 09:00 | work repo tag watch | stays (work access) |
| `daypress-apply`, `daypress-stock` | 05:00, Sun 09:00 | wallpaper | stays |
| `steam-pull` | 09:00 | Steam sales into the dashboard | **rime** (see below) |
| `cf-limits` | every 15m | Cloudflare use and the edge guard | **rime** |
| `elvui-status` | hourly | the ElvUI bot's `/status` | **a probe** |
| `[[timer]]` `plos-origins-pull-backups` | 10:00 UTC | the Linode's backups home | **rime**, with its two Kuma monitors |
| `[[timer]]` `broker-cert-renew` | daily | broker's phone page certificate | stays |
| `[[timer]]` `btrfs-scrub@-`, `@data` | monthly | | stay |

The distro's housekeeping timers (snapper, fstrim, paccache, man-db, shadow,
tmpfiles, keyring) and `swaync-popup-watchdog` stay unwatched. The crontab is
empty.

`steam-pull` can leave the desktop: the house has one public address
(216.106.94.148, IPv4 only; no IPv6 egress), shared by every machine behind
the UDM, so rime calls Steam from the address the key is whitelisted to. The
WAN address is DHCP, so it can change under any machine alike.

### rime (TrueNAS 25.04, 192.168.1.51)

TrueNAS cron, each job wrapped in `run-logged.py`. All stay on rime and move
to rime's peer.

| Cron | When | Job | Reports to |
|---|---|---|---|
| 1 | | `chmod -R 777 /mnt/Iceberg/video`, disabled | delete |
| 2 | every 15m | `kuma-push.py`: NAS health, middlewared fds, SMART, scrub, cert, off-site backup | Kuma 24-28 |
| 3 | Sun 04:00 | `app-auto-update.py` | Discord, Kuma 29 |
| 7, 8 | 01:30, 07:05 | `sonarr-swap.py`, `--report` | Discord |
| 9 | 07:20 | `audio-default-fix.py` | Discord when it fixes something |
| 10 | hourly :45 | `plex-added-guard.py` | Discord at 07:45 |
| 11 | 07:25 | `import-check.py` | Discord |
| 6 | 07:30 | `daily-report.py` | Discord, Kuma 30 |
| 12 | Sat 10:00 | `anime-dub/dubweekly.py` | Discord, Kuma 37 |
| 13 | 01:45 | `d1-backup.py` | Discord on failure, Kuma 38 |

TrueNAS keeps its own schedules; the peer watches their results through the
checks `kuma-push.py` makes today: the `middlewared_nofile.py` init script,
`Iceberg/private` snapshots (hourly and daily), Cloud Sync to B2 (02:00), the
Sat 00:00 scrub, SMART (short Wed 03:00, long the 15th 01:00), middlewared's
own cron (config backup, boot-pool scrub, update download), and its Discord
alert service. Apps with schedules of their own (Liner Notes, Seerr, the
arrs) keep them; the peer probes their health.

Uptime Kuma, all to be removed:

| Monitors | Kind |
|---|---|
| 2, 3, 5, 9, 11, 15-22, 40, 45: Immich, Tautulli, House dashboard, Karakeep, NPM, Plex, Radarr, Prowlarr, SABnzbd, Sonarr, TrueNAS, UniFi, Cameras, Seerr, Liner Notes | HTTP through NPM, 60 s |
| 36 Alert batcher, 39 Wi-Fi guard | HTTP to rime's ports |
| 23 Internet | ping 1.1.1.1 |
| 24-28 NAS health, SMART, scrub, certificate, off-site backup | push from `kuma-push.py` |
| 29, 30, 37, 38 | push from jobs: "it ran" windows |
| 31, 35 PoS Origins backups, certificate | push from the desktop's timer |
| 32-34 PoS Origins telnet, TLS, WebSocket | TCP, 60 s |

### hoarfrost (TrueNAS 25.04, 192.168.1.14)

No cron jobs, init scripts, snapshot tasks, cloud syncs or apps. TrueNAS
runs a scrub of `slush` (Sun 00:00), SMART (short daily 03:00, long Sun
02:00) and middlewared's own cron; its alerts go to Discord. Otherwise it
takes Switchyard place runs. Nothing watches it.

### Elsewhere

| Where | Schedule | Watched by, once built |
|---|---|---|
| plos Linode | `plos-origins-backup.timer` 09:00 UTC, `certbot.timer` | rime's backup pull task and a certificate probe |
| Worker `guard` (twinspear-internal) | every 5 min | `cf-limits` |
| Workers `twinspear-internal` (hourly), `det33` telemetry (:17), `elvui-discord-bot` (6 h) | | a beat to the watchdog after each cron |
| GitHub Actions `dependencies.yml` (layover, tablet, tannoy) | Mon 06:17 UTC | GitHub's email, as now |
| Spelunkr Pi, Knulli, Steam Deck | none | none, on purpose: often off |

## Design

```mermaid
flowchart LR
  D["FROSTYARCH peer<br/>+ board"] <-- "link (SSH, dialed by the desktop)" --> R["rime peer"]
  D <-- link --> H["hoarfrost peer"]
  R <-- "link (dialed by rime)" --> H
  R -- "failures, probe changes" --> BA["Discord batcher"] --> DI["Discord #alerts"]
  H -- "failures, probe changes" --> BA
  H -. "rime down: direct webhook" .-> DI
  D -- "own failures" --> BA
  D -- "Waybill alarms<br/>for the whole swarm" --> WB["Waybill"]
  R -- heartbeat --> WA["watchdog<br/>(Cloudflare)"]
  H -- heartbeat --> WA
  WA -- "a machine went quiet" --> DI
  FH["frosty.house"] -- "read-only summary" --> R
```

### Peers: one daemon on every machine, no master

Every machine runs the same `yard` daemon. None is in charge: each runs its
own schedules, keeps its own History and posts its own alerts, and each
knows the others through links. A board can attach to any peer and see the
swarm; the desktop's board is the one Nate uses, and nothing about it is
special except that it has a screen.

- **On TrueNAS.** A static (musl) `yard` in a dataset on the box's own pool
  (`/mnt/Iceberg/yard-peer`, `/mnt/slush/yard-peer`) with its config,
  `tasks.d` and state beside it. A TrueNAS init script (POSTINIT, like
  `middlewared_nofile.py`) starts it as a system unit with `Restart=always`.
  Pools and init scripts survive upgrades; nothing goes into the read-only
  system image. It runs as root, as the cron jobs do now.
- **Tasks on a NAS** run on the host (the stdlib Python scripts that call
  `midclt` and `docker`), or in a container when they need tools the host
  lacks (`steam-pull` needs Node): `image = "node:22-alpine"` on the task,
  reusing the place code that already runs containers.
- **Missed and hung runs.** Overdue detection exists. Added: a hook for a
  missed slot (`hooks.on_missed`, so today's `on_finish` scripts keep their
  meaning) and a `timeout` per task, so a hung job fails instead of quietly
  skipping later slots. These replace Kuma's "it ran" monitors.
- **Cost on the box.** The desktop's daemon, with Inspection, places and a
  busy main line, holds 22 MB and 0.1% of a core. A peer does less.

### Links: how peers see each other

A link is one long-lived SSH session between two peers, speaking the
daemon's JSON-lines protocol both ways. Whoever dials, both ends trade state
over it, so the desktop (no sshd, often asleep) dials out and needs no open
port.

- The desktop dials rime and hoarfrost; rime dials hoarfrost.
- Over a link a peer offers: its snapshot, History since a run id, one run's
  log, and control of its own tasks (run, stop, acknowledge). A `confirm`
  guard still needs its confirmation, from whichever board.
- Each peer mirrors the others' History, so any board shows the swarm and
  any peer can answer for the others while one is away. Task ids are
  `<machine>.<id>` on the boards (`rime.daily-report`).
- A peer that drops off is shown as "unreachable since 14:02", its tiles
  dimmed rather than red; its own alerts, its peers' probes and the watchdog
  cover it. When it is back, the link resumes from the last run id each side
  has. Nothing is lost while the desktop sleeps: each peer keeps 400 days of
  its own History.
- Acknowledging a failure on any board acknowledges it on the peer that owns
  the task, so the lamp goes out everywhere.
- The link key's `authorized_keys` line pins it to `yard link`, from the
  dialing peer's address, with no pty and no forwarding. It allows only the
  verbs above, never a command of the caller's choosing.

### Dispatch through peers

Today a run on a place is driven entirely from the desktop: an SSH call to
read Docker's capacity, `rsync` over SSH, `docker image inspect || docker
build`, `docker run`, `docker logs -f` streamed back, `docker stats` every 5
seconds while it runs, `docker inspect` at the end, the outputs synced back,
a cleanup. That is many SSH connections per run (the UDM's IPS already
blocks SSH bursts), the capacity is guessed from polls, a place gone for ten
minutes loses the run, and the spec's "Guarding a place" is unbuilt because
the calls are shell lines.

With a peer on the place, an exec becomes one request over a link: the tree
(rsync over the same SSH transport), the image, argv, the job's env and
caps. The peer then queues it in its own lane with live knowledge of its
cores and memory, runs it, keeps its log, and holds the outputs until the
requester collects them, so the run survives the desktop sleeping. Peers can
pass work on to each other (rime full, hoarfrost takes it) without the
desktop. The guard comes for free, because the peer only accepts its own
verbs.

Arbitrary commands in Docker are root on the box, so exec stays attended: it
is a separate verb behind `YARD_SSH_KEY` (private tier, as now), with its own
forced command, `yard link --exec`. Unattended work that needs another
machine's cores is a task defined on that machine, which a peer may start
over the ordinary link.

### Probes: uptime checks as their own kind

As scheduled tasks, a 60-second check would be 1,440 History records a day.
The desktop's History holds 12,560 runs in 8 MB today. Checks get a kind of
their own, recording only changes:

```toml
# rime peer, tasks.d/probes.toml (sketch)
[probe.npm]
http = "https://nginx.frosty.house/"
cert_days = 14         # down when the certificate has less left

[probe.plex]
http = "https://plex.frosty.house/identity"
after = "npm"          # quiet while npm is down

[probe.plos-telnet]
tcp = "play.plainsofsedia.com:4000"
after = "internet"

[probe.internet]
ping = "1.1.1.1"
every = "1m"
fails = 2              # consecutive failures before it is down

[probe.nas-smart]
cmd = "/mnt/Iceberg/scripts/nas-check.py smart"   # exit code is the verdict
every = "15m"
```

- Kinds: `http` (status, `keyword`, `cert_days`), `tcp`, `ping`, `cmd`. They
  shell out (`curl`, `ping`), as places shell out to `ssh`.
- History holds changes (down with the reason, up with how long) and one
  daily line per probe (uptime, median latency). Boards show probes as lamps
  under a Monitors chip, per machine.
- `after` names the probe a check depends on, so a proxy blip is one alert,
  not fourteen.
- `kuma-push.py` becomes `nas-check.py <health|smart|scrub|cert|offsite>`,
  one `cmd` probe each; `health` keeps the middlewared open-file guard.

Where they run:

| Kuma | Becomes |
|---|---|
| HTTP app checks, batcher, Wi-Fi guard | `http` probes on hoarfrost's peer, testing rime's apps from another box, `after = "npm"` |
| 23 Internet | `ping` probe on every peer; the root of each `after` chain |
| 24-28 | `nas-check.py` probes on rime |
| 29, 30, 37, 38 | overdue on rime's tasks, through `on_missed` |
| 31 PoS Origins backups | rime's backup pull task fails when no backup under 30 h came |
| 35 PoS Origins certificate | `http` probe, `cert_days = 20` |
| 32-34 PoS Origins ports | `tcp` probes (on hoarfrost, or off-site: see the watchdog) |
| (none) hoarfrost, rime | each probes the other's peer over their link |
| (none) `elvui-status` | `http` probe, `keyword = "Online"` |

### Alerts: Discord to notify, Waybill to remember

- Each peer's `on_finish`, `on_missed` and probe-change hooks post to rime's
  batcher on a new `/yard` route, which folds bursts like its `/kuma` route
  (one message per channel after 3 quiet minutes) into `#alerts`.
- When the batcher can't be reached, a peer posts straight to `#alerts`
  through a webhook of its own, one message per incident ("rime unreachable
  since 14:02; 17 probes behind it held").
- Waybill alarms come from whichever peer can file them, today only the
  desktop (it has Waybill). It files them for the whole swarm when it hears,
  live or on reconnecting, and closes them on the next green run, as
  `on-finish.sh` does now (refs `yard:rime.daily-report`). A failure that
  comes and goes while the desktop is off still gets its task.
- rime's 07:30 daily report reads the swarm from its own peer for an
  "everything ran" line, so Nate keeps seeing things work.

### Watching the watchers

- **Each other.** rime and hoarfrost probe each other over their link.
- **From outside.** Each NAS peer sends a heartbeat every 5 minutes to a
  Cloudflare Worker whose 5-minute cron posts to `#alerts` when a machine is
  quiet for 15 minutes, and again when it is back. That covers both boxes
  down at once, a power cut and the house's internet. The other Workers'
  crons send a beat too, so one that stops firing is noticed.
- The desktop is not watched: off is its normal state, and its jobs catch up
  (`catch_up = true`).

### What the watchdog costs

The account is on Workers Paid; `cf-limits` reads this period's use (from
2026-12-05) against the included amounts, and Cloudflare's spend limits stop
Workers at $1 over. Today: 26,859 requests (0.27% of 10 million), 178,838 CPU
ms (0.6%), 61,677 D1 rows written (0.12%), estimated overage $0.00.

| | Per month | Share of what is included |
|---|---|---|
| Heartbeats, 2 NAS peers every 5 min | 17,280 requests | 0.17% |
| Beats from the 4 other Workers' crons | about 10,200 requests | 0.1% |
| The watchdog's own cron, every 5 min (if a new Worker) | 8,640 invocations | 0.09% |
| D1 rows written (one per beat) | about 27,000 | 0.05% |
| CPU (a beat is one D1 write, well under 1 ms of CPU) | under 30,000 ms | under 0.1% |
| Off-site probes, if used (fetch and TCP subrequests) | no request charge; a few ms CPU each | under 0.1% |

So it costs nothing extra at this use and adds well under 1% to any meter.
What could make it run away is a loop, not the design: a peer that retried a
failed beat once a second, forever, would send 2.6 million requests a month (26%).
Guards: a beat waits for its next slot after a failure, never retries early;
the Worker answers a beat from a machine that beat in the last minute with
429 before touching D1; and `cf-limits` (now on rime, so it watches while
the desk is off) goes red at half of any meter, while the guard pauses sites
at its own thresholds and the spend limit stops Workers at $1.

Folding the beats into the `guard` Worker instead of a new one saves the
extra cron invocations (0.09%) and a deploy; a new Worker keeps the guard
about limits only. Either is cheap.

### The house dashboard

frosty.house (Python stdlib on rime) reads a read-only summary from rime's
peer: each machine's lamp, failing and overdue tasks, probes down, the next
runs. rime's peer already holds the whole swarm, so it is one local call, no
link and no key: the peer serves the summary on a port that answers rime's
containers and the main LAN only, like the dashboard itself. No logs and no
control go over it.

### Credentials for unattended work

Unattended work uses only credentials that live on the machine that runs
it, scoped to its job. Broker's private tier is for attended work.

| Credential | Lives | Allows |
|---|---|---|
| `YARD_LINK_KEY` (new) | broker, public tier: the desktop's links need no touch | `yard link`: state, logs, run, stop and acknowledge defined tasks |
| NAS link keys (new) | rime's and hoarfrost's pools | the same, between the boxes |
| `YARD_SSH_KEY` | broker, private tier, as now | `yard link --exec`: dispatching commands, attended only |
| Discord webhook, batcher token | each peer's pool, mode 600 | posting alerts |
| Watchdog token (new) | each NAS pool | its own heartbeat |
| plos backup key (new) | rime | a backup-only user on the Linode, forced to read-only rsync of the backups |
| `STEAM_FINANCIAL_API_KEY`, `CLOUDFLARE_D1_TOKEN`, `CLOUDFLARE_ACCOUNT_ID` | copied to rime for `steam-pull` and `cf-limits` | as on the desktop |

**Copies.** Once a secret is copied to a machine, broker no longer controls
it, so a `broker copy` command would add no security. What it would add is
knowing where copies are when a secret is rotated, and a log does that.
Broker already logs every `exec` with its reason; a copy made through
`broker exec --copy-to rime:/mnt/Iceberg/yard-peer/secrets.env NAME -- ...`
records the destination as a field of that log line, and `broker ls` lists
each secret's recorded copies, so `broker set` can say "also on rime" when
the value changes. Nothing else changes in broker.

### Holding the no-grant rule in Switchyard

- `[[place]]` gains `unattended = true|false` (default false). Scheduled,
  booked and timer-started runs, and execs started inside them (`YARD_TRIGGER`
  is passed into the task's environment), never take a place that is not
  `unattended`; they fail with "rime needs an attended key: scheduled work
  may not use it". With peers, unattended work uses defined tasks over a
  link instead.
- A scheduled run whose log holds broker's `{"error":"no_grant",...}` line
  ends with that as its error ("needed a broker grant for NAS_ROOT_SSH_KEY:
  scheduled work may not").
- A dot-files check reads `tasks.d` and `broker ls --json` and fails when a
  scheduled task names a private secret.

### Where the code and task files live

The NAS scripts (`/mnt/Iceberg/scripts`, versioned by `.bak` copies today)
and each peer's `tasks.d` go in the private notes repo (`~/Sites/notes`),
deployed to the boxes by a `make deploy` there. The secret files beside them
(each app's `config.json`, the peers' `secrets.env`) stay on the boxes,
outside git, recorded by the copies log.

### Alternatives considered

- **TrueNAS cron plus a reporter.** Two schedule languages, no catch-up,
  missed runs found after the fact, and probes still homeless.
- **systemd timers on the boxes.** TrueNAS regenerates `/etc`; hand-made
  units do not survive upgrades.
- **Switchyard in a TrueNAS custom app.** The jobs need the host's `midclt`,
  Docker socket and pools: privileged and host-mounted, no isolation gained.
- **Off-the-shelf tools (Cronicle, healthchecks.io, Gatus).** One more UI
  that is not the board.
- **A master that pulls from read-only outposts** (this proposal's first
  version). Simpler, but only the desktop would see the swarm, and boards
  could not act on other machines.

## Build order

No migration and no side-by-side running: each piece replaces what it
covers when it lands.

1. **The rule on the desktop.** `unattended` on `[[place]]`, the `no_grant`
   matcher, the dot-files check, the desktop's failures to Discord.
2. **The daemon as a peer.** Headless mode, system scope, probes,
   `on_missed`, `timeout`, container tasks, links, the read-only summary.
   A musl build in the release workflow. Spec, README and skill in the same
   commits.
3. **hoarfrost's peer.** It runs nothing today, so nothing can break. Its
   probes of rime's apps, Internet and the plos box go live here.
4. **rime's peer, and Kuma goes.** Install; move every cron job in one
   change (the TrueNAS cron entries deleted in the same step, so nothing
   runs twice), `nas-check.py` in place of `kuma-push.py`, the batcher's
   `/yard` route. Then delete Kuma: one export of its monitors and history
   to the notes repo, snapshot `Iceberg/ix-apps`, delete the app, NPM host
   `uptime.`, its DNS record and the batcher's `/kuma` route.
5. **The moves.** The plos backup pull to rime (backup-only user on the
   Linode; the desktop timer, its `[[timer]]` and `PLOS_BOX_*_PUSH` go);
   `steam-pull` and `cf-limits` to rime with their copied secrets.
6. **The watchdog.** Heartbeats from both NAS peers and the Workers' beats.
7. **Links and boards.** The desktop dials both peers, rime dials
   hoarfrost; the swarm on the board; Waybill alarms for every machine;
   frosty.house reads rime's summary.
8. **Dispatch through peers.** `yard link --exec`, retiring the shell-line
   place driver.
9. **Paperwork.** The homelab skill (cron and Kuma sections), `health.py`,
   the global rule that NAS jobs stay on TrueNAS cron with `run-logged.py`,
   and this repo's non-goals ("not a system monitor", "runs things on this
   machine").

## Risks

- **A root daemon on the NAS.** The trust is today's (cron runs as root from
  the pool), but more code. Link keys can only run defined tasks; exec needs
  the attended key.
- **The link key is public tier.** Any process on the desktop can read every
  machine's History and logs and start any defined task on the NAS boxes
  (not `confirm`-guarded ones, not arbitrary commands). Nate accepted the
  public tier for the read-only feed; control widens it.
- **Exec on the pool.** The binary must be allowed to execute from its
  dataset (`zfs get exec`); otherwise the init script copies it to `/run`.
- **TrueNAS upgrades.** A static binary avoids glibc drift; the system-scope
  calls get re-tested after each release.
- **The batcher is on rime.** When rime is down, peers post direct; the
  `after` chains keep that to one message per incident, under Discord's 5
  posts per 2 seconds.
- **No overlap with Kuma.** Removing Kuma in the same step means a probe
  that is wrong is found by a missed or false alert, not by comparison.
  Mitigation: each probe is checked once by taking its target down on
  purpose (stop the app) before Kuma goes, and Kuma's export stays.
- **Midnight blips.** The UDM's firmware updates drop DNS and routing for 1
  to 3 minutes; `fails = 2` and the Internet root probe absorb it.
- **Switchyard's scope.** "Not a system monitor" and "runs things on this
  machine" stop being true; the spec says so in the same change.

## Decided (2026-12-16)

| Question | Answer |
|---|---|
| Engine on the NAS boxes | Switchyard on each machine, as peers (master-master), not outposts reporting to the desktop |
| Board control | from any board, over the links |
| Alerts | Discord `#alerts` through the batcher, and Waybill alarms: Discord notifies, Waybill keeps it from being forgotten |
| Desktop key in broker's public tier | yes |
| `broker copy` | no: once copied the secret is out of broker's hands; a log of where copies are is enough |
| Desktop jobs that move | plos backup pull, `cf-limits` and `steam-pull` to rime |
| `radarr-swap` | dropped (cron 4 and 5 deleted 2026-12-16) |
| NAS scripts and task files | the notes repo |
| Kuma | removed, no migration |

## Still open

1. **"Strip Kuma now":** removed in step 4 when rime's probes take over (as
   written), or deleted today, leaving app, NAS-health and plos alerts silent
   until the peers exist?
2. **Watchdog:** fold the beats into the `guard` Worker, or a small Worker of
   its own (costs above)? And should the plos box's ports and other public
   services be probed from the Worker, outside the house, rather than from
   hoarfrost?
3. **Control on a public-tier key:** the link key can start defined NAS tasks
   from any desktop process. Keep control on it, or put control on a second,
   attended key and leave the public one read-only?
