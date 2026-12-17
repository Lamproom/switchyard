# Proposal: schedules and monitoring across machines

Status: proposed 2026-12-16, revised the same day with Nate's answers. Every
question is answered (see Decided at the end). Every step of the build
order is done: steps 1 to 7 and 9 on 2026-12-16, released in 0.7.0 and
installed on the desktop and both NAS peers, and step 8's rollout on
2026-12-17.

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
  D["FROSTYARCH peer<br/>+ board"] <-- "read-only link (SSH, dialed by the desktop);<br/>attended link while YARD_SSH_KEY is granted" --> R["rime peer"]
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
- An ordinary link is read-only: a peer offers its snapshot, History since a
  run id and one run's log, nothing more.
- Control (run, stop, acknowledge) goes over an attended link, dialed with
  `YARD_SSH_KEY`, the key Nate already grants with either YubiKey (the remote
  one through the phone, or the one registered at the desk). A board shows
  the whole swarm at all times; its run, stop and acknowledge buttons on
  another machine's tiles work while that grant is live and say "needs a
  grant" otherwise, until step 8 moves the key to the public tier behind
  the peer's container guard. A `confirm` guard still needs its
  confirmation too.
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
- Each key's `authorized_keys` line pins it to one forced command, from the
  dialing machine's address, with no pty and no forwarding: the link keys to
  `yard link` (read-only), `YARD_SSH_KEY` to `yard link --attended` (control
  and exec). Neither runs a command of the caller's choosing outside those
  verbs.
- Nothing crosses machines unattended. Each peer schedules its own tasks; no
  peer starts another's.

### Dispatch through peers

Today a run on a place is driven entirely from the desktop: an SSH call to
read Docker's capacity, `rsync` over SSH, `docker image inspect || docker
build`, `docker run`, `docker logs -f` streamed back, `docker stats` every 5
seconds while it runs, `docker inspect` at the end, the outputs synced back,
a cleanup. That is many SSH connections per run (the UDM's IPS already
blocks SSH bursts), the capacity is guessed from polls, a place gone for ten
minutes loses the run, and the spec's "Guarding a place" is unbuilt because
the calls are shell lines.

With a peer on the place, an exec becomes one request over the attended
link: the tree (rsync over the same SSH transport), the image, argv, the
job's env and caps. The peer then queues it in its own lane with live
knowledge of its cores and memory, runs it, keeps its log, and holds the
outputs until the requester collects them, so the run survives the desktop
sleeping (or the grant lapsing: the outputs wait for the next one). The
desktop picks the place from the peers' live capacity, read over the
ordinary links, instead of polling Docker. The guard comes for free, because
the peer only accepts its own verbs.

Arbitrary Docker options are root on the box, so the peer, not the
requester, builds every `docker run` and `docker build`, and refuses
anything that reaches the host:

- no `--privileged`, added capabilities, devices, or host network, PID or
  IPC namespaces, and `no-new-privileges` on every container;
- no Docker socket, and no host path but the job's own work tree, its
  caches and the volumes named in the peer's own config (never the
  requester's);
- builds get no BuildKit entitlements (`network.host`,
  `security.insecure`);
- the `yard` user's `sudo` narrows to `yard link` and `yard link
  --attended`: the peer runs Docker itself, so nothing else needs it.

With the guard holding, the worst a stolen key does is run jobs and fill
the work dataset, whether or not anyone is at the desk. A YubiKey touch on
a grant that is live most of the day protected little more and stalled
every place after each reboot (2026-12-16), so `YARD_SSH_KEY` moves to
broker's public tier and both places become `unattended = true` in the
same step. Nate treats the machines as one machine: Switchyard limits what
a key can do, not when it can be used.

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
| 32-34 PoS Origins ports | `tcp` probes on hoarfrost (the box is a Linode, so the house is already outside its network) |
| (none) hoarfrost, rime | each probes the other's peer over their link |
| (none) `elvui-status` | `http` probe, `keyword = "Online"` |
| (none) the house's exposure | `nas-check.py exposure` on rime, hourly: see below |

**Nothing in the house is reachable from the internet, and a probe keeps it
that way.** Read from the UDM on 2026-12-16: the one port forward
(`PLEX-PUBLIC`) is disabled, UPnP is off, the WAN has no IPv6, and the only
policies from the internet zone are UniFi's built-in return-traffic and IPv6
control rules. `nas-check.py exposure` reads the same four things
(`rest/portforward`, the UPnP setting, the WAN networks, `firewall-policies`
from the External zone) and goes down when any of them lets traffic in, so a
forward left on by accident reaches `#alerts` within the hour. It signs in
with the login the Wi-Fi guard already keeps on rime, and only reads.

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
  small `watchdog` Worker whose 5-minute cron posts to `#alerts` when a
  machine is quiet for 15 minutes, and again when it is back. That covers
  both boxes down at once, a power cut and the house's internet. The other
  Workers' crons send a beat too, so one that stops firing is noticed.
- **Its own Worker, not the guard.** The `edge-guard` Worker (in
  twinspear-internal) is the circuit breaker for Cloudflare spend: every 5
  minutes it reads the period's use and, near any allowance, turns on the
  redirect that stops every site. It has no route on purpose, so nothing
  from outside can reach it or add to the meters it watches. Beats need a
  route, so they get their own Worker beside it (`watchdog/` in
  twinspear-internal, writing to the same D1), and the killed redirect spares
  that route, as it spares the dashboard, so the house is still watched
  while the sites are stopped. `cf-limits` already notices the guard going
  quiet.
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
| The watchdog's own cron, every 5 min | 8,640 invocations | 0.09% |
| D1 rows written (one per beat) | about 27,000 | 0.05% |
| CPU (a beat is one D1 write, well under 1 ms of CPU) | under 30,000 ms | under 0.1% |

So it costs nothing extra at this use and adds well under 1% to any meter.
What could make it run away is a loop, not the design: a peer that retried a
failed beat once a second, forever, would send 2.6 million requests a month (26%).
Guards: a beat waits for its next slot after a failure, never retries early;
the Worker answers a beat from a machine that beat in the last minute with
429 before touching D1; and `cf-limits` (now on rime, so it watches while
the desk is off) goes red at half of any meter, while the guard pauses sites
at its own thresholds and the spend limit stops Workers at $1.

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
| `YARD_LINK_KEY` (new) | broker, public tier: the desktop's links need no touch | `yard link`: state, History and logs, read-only |
| NAS link keys (new) | rime's and hoarfrost's pools | the same, between the boxes |
| `YARD_SSH_KEY` | broker, private tier until step 8's container guard holds, then public tier | `yard link --attended`: run, stop, acknowledge and exec on another machine |
| UniFi login | rime, the Wi-Fi guard's `config.json`, as now | the exposure probe's reads |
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
  may not use it". With peers, unattended work is scheduled on the machine
  that does it instead.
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

No migration and no side-by-side running. Each piece is built, then swapped
in for what it covers, then the old thing is deleted.

1. **The rule on the desktop.** Done 2026-12-16: `unattended` on
   `[[place]]`, `YARD_TRIGGER` in every run, the `no_grant` message
   (Switchyard `0ff301b`); the nightly `grant-rule` check in dot-files; the
   desktop's alarms to Discord through the batcher's `/yard` route, built
   here rather than in step 4. It takes posts from the three machines'
   addresses with no token, so no hook holds a secret. The check's first run
   found `broker-cert-renew` asking for the private `CLOUDFLARE_API_TOKEN`
   (Waybill f954ea71: a DNS-only token for frosty.house, before renewal
   starts about 2027-01-30). While rime is down the desktop posts its alarms
   straight to Discord through its own webhook ("Frosty", the one plos-drift
   already used), kept as broker's public `DISCORD_FROSTY_WEBHOOK`.
2. **The daemon as a peer.** Done 2026-12-16: headless system scope
   (`c2937e9`), `timeout` (`de07fa4`), `on_missed` (`34920d7`), the musl
   release archive (`f4f6520`), probes with `hooks.on_probe` (`0a7009e`),
   container tasks with `image` (`6ecc6ae`), the read-only summary
   (`27c4b0e`), and links: `yard link` and `--attended` (`139d253`),
   `[[peer]]` with History copied (`4ebaf92`), a peer's tasks run, stopped
   and acknowledged over the attended link (`18bdb62`), and hooks for a
   peer's runs with `hooks = true` (`5e0e2af`; dot-files' `on-finish.sh`
   leaves their Discord posts to the peer). Still owed by later steps: the
   boards' swarm view (step 7) and exec through peers (step 8). Released
   together once step 2 is whole.
3. **hoarfrost's peer.** Done 2026-12-16 with release 0.6.0: the static
   `yard` in dataset `slush/yard-peer`, started as the system unit
   `yard-peer` (`Restart=always`) by TrueNAS init script 1 (POSTINIT); 22
   probes (rime, then Nginx Proxy Manager, then each app Kuma watches; the
   batcher and the Wi-Fi guard; the internet, then the plos box's three
   ports); a hook that posts failures, missed runs and probe changes to the
   batcher's `/yard` route and straight to `#alerts` while rime is away. The
   `yard` user may `sudo -n` only `yard link` and `yard link --attended`
   besides Docker; broker's public `YARD_LINK_KEY` forces `yard link` from
   the desktop, whose `[[peer]]` reads it with no grant and acts over the
   attended link with `YARD_SSH_KEY`. Kuma keeps running until step 4, so a
   rime outage is told by both until then. Its layout and source are in the
   notes repo, `homelab/hoarfrost/yard-peer/`.
4. **rime's peer, and Kuma goes: build, swap, delete.**
   - Build: install; move every cron job in one change (the TrueNAS cron
     entries deleted in the same step, so nothing runs twice);
     `nas-check.py` in place of `kuma-push.py`, with the exposure check.
   - Swap: rime's probes start posting and Kuma's app is stopped in the same
     change (its data kept), so `#alerts` never hears both. Each probe is
     tested by taking its target down on purpose.
   - Delete: once every probe has fired and cleared, one export of Kuma's
     monitors and history to the notes repo, snapshot `Iceberg/ix-apps`,
     delete the app, NPM host `uptime.`, its DNS record and the batcher's
     `/kuma` route.

   Done 2026-12-16. The static `yard` runs from dataset `Iceberg/yard-peer`
   (TrueNAS init script 3) with ten jobs, the TrueNAS cron entries deleted in
   the same change (their definitions kept in
   `scripts/state/cron-retired-20261216.json`), and nine probes:
   `nas-check.py` health, SMART, scrub, cert, offsite and exposure,
   `plos-backups.py cert`, the internet and hoarfrost. `daily-report.py`
   reads `yard summary` for its swarm line; `app-auto-update.py`,
   `d1-backup.py` and `dubweekly.py` lost their Kuma pushes and report by
   their exit code. Three rounds took targets down on purpose: each app
   behind Nginx Proxy Manager by SNI, then every port 443 with the batcher
   and the Wi-Fi guard, then all of rime from hoarfrost. Each probe fired and
   cleared, and the hooks fell back to the webhook while the batcher was
   away. The rounds found one daemon bug, fixed in `49828db`: an app whose
   check finished first could go down while its proxy was one failure short,
   so it now waits behind a proxy that is failing at all. The batcher shows
   probes as down and back up in the same message as jobs. Kuma's export is
   in the notes repo (`homelab/rime/uptime-kuma-export-20261216/`), its
   data in snapshot `Iceberg/ix-apps@pre-delete-uptime-kuma-20261216`.
5. **The moves.** The plos backup pull to rime (backup-only user on the
   Linode; the desktop timer, its `[[timer]]` and `PLOS_BOX_*_PUSH` go);
   `steam-pull` and `cf-limits` to rime with their copied secrets.

   The plos pull is done 2026-12-16: rime's `plos-backups` job rsyncs from
   the Linode with a key forced to `rrsync -ro` on the backups folder
   (plos-origins `ef31c676`, `deploy/backup-keys`); the desktop's timer, its
   `[[timer]]` and the two push URLs are gone. `steam-pull` and `cf-limits`
   followed the same day: rime fetches TwinSpear-Games/internal's `main`
   with a read-only deploy key and runs each script in `node:26-alpine`,
   with the three keys copied by `broker exec --copy-to` (broker 2.12.0,
   which records where each copy went).
6. **The watchdog.** The `watchdog` Worker in twinspear-internal, its route
   spared by the killed redirect; heartbeats from both NAS peers and the
   Workers' beats.

   Done 2026-12-16: `watchdog.twinspear.com` (twinspear-internal `51bc38e`),
   let through the catch-all and the killed redirect (`1b79fcd`). Each NAS
   peer beats every 5 minutes from `tasks.d/watchdog.toml` (notes
   `7d010d0`) with its own token, the Worker secret `BEAT_TOKEN_<BOX>` and
   the box's root-600 `secrets/watchdog-token`, made in one step so it was
   never shown. The edge guard, the dashboard's hourly pull, DET-33
   telemetry and the ElvUI bot beat after every run through a service
   binding to the Worker's `Beats` entrypoint, which the web cannot reach,
   so they hold no token and add no billed request (twinspear-internal
   `64ddc85`, `d2075d9`; det33-godot `8813f2da6`; elvui-discord-bot
   `a92f18e`). Gaps: 15 minutes for the boxes and the guard, 75 for the
   hourly crons, 6 h 15 min for the bot. A beat within a minute of the
   last gets 429 before D1; a labelled test row checked the post to
   `#alerts` and its recovery.
7. **Links and boards.** The desktop dials both peers (read-only links
   always, the attended link while `YARD_SSH_KEY` is granted), rime dials
   hoarfrost; the swarm on the board; Waybill alarms for every machine;
   frosty.house reads rime's summary.

   Done 2026-12-16: the links since steps 3 and 4; each peer's tasks and
   probes kept and its logs read over the link (`45d0ae9`); the swarm on the
   GTK board (`06f8317`) and the tray (`03ef57f`); Waybill alarms for peers'
   runs through `hooks = true` on both `[[peer]]` entries; frosty.house on
   rime's `:7377/summary` (frosty-house `9bf093f`).
8. **Dispatch through peers.** Exec over the attended link, retiring the
   shell-line place driver. The peer's container guard (see Dispatch
   through peers) is part of this step, each refusal tested by a job that
   asks for it. Once it holds on both boxes, in one change: `YARD_SSH_KEY`
   to broker's public tier, `unattended = true` on both `[[place]]`
   entries, the `yard` user's `sudo` narrowed to the link verbs, and the
   boards' "needs a grant" state removed.
   The code is built (not yet released): a `[[place]]` is a peer
   (`peer = "<name>"`), and what it offers moved to the peer's own `[serve]`
   table. The tree goes over the attended link itself, hard-linked against
   the last stage; the peer runs the job in its `served` lane, builds every
   `docker run` itself (`no-new-privileges`, mounts only of the stage, its
   caches and its own volumes) and holds the outputs until they are
   collected; the desktop chooses by each peer's `serve` view. Released in
   0.7.0 on 2026-12-16: `[serve]` on each box and the desktop's `[[place]]`
   tables cut down to `name` (dot-files), an exec tested on each. Left: the
   key, `unattended` and `sudo` change above, once no run started by the old
   driver is still out (Waybill 623f39bf). Done 2026-12-17: `YARD_SSH_KEY`
   in broker's public tier, forced on each box to
   `command="<peer>/yard link --attended",from="192.168.1.55",restrict`; the
   `yard` user's sudo is the two link commands only (Docker dropped); both
   `[[place]]` entries `unattended = true` (dot-files `890fa66`). With no
   grant to ask for, the boards never show the "needs a grant" answer; the
   daemon still gives it for any attended key left in a private tier, so it
   stays in the code.
9. **Paperwork.** The homelab skill (cron and Kuma sections), `health.py`,
   the global rule that NAS jobs stay on TrueNAS cron with `run-logged.py`,
   and this repo's non-goals ("not a system monitor", "runs things on this
   machine").

   Done 2026-12-16: the homelab skill (tasks `75f8772`), `health.py` on
   rime, the global rule, and the non-goals in `docs/design.md`.

## Risks

- **A root daemon on the NAS.** The trust is today's (cron runs as root from
  the pool), but more code. Link keys only read; control and exec need the
  attended key.
- **The attended key goes no-touch (step 8).** Any process on the desktop
  can then run jobs on rime and hoarfrost. The container guard is what
  keeps that short of root on the NAS, so a hole in it is a hole in the
  box: it is tested refusal by refusal, and a new Docker option is refused
  until the guard knows it.
- **The link key is public tier.** Any process on the desktop can read every
  machine's History and logs. Jobs already must not print secrets; a log
  that does is now readable from the desktop without a touch.
- **Exec on the pool.** The binary must be allowed to execute from its
  dataset (`zfs get exec`); otherwise the init script copies it to `/run`.
- **TrueNAS upgrades.** A static binary avoids glibc drift; the system-scope
  calls get re-tested after each release.
- **The batcher is on rime.** When rime is down, peers post direct; the
  `after` chains keep that to one message per incident, under Discord's 5
  posts per 2 seconds.
- **No overlap with Kuma.** Swapping without a side-by-side period means a
  probe that is wrong is found by a missed or false alert, not by
  comparison. Mitigation: each probe is tested by taking its target down on
  purpose before Kuma is deleted, Kuma stays stopped (not deleted) until
  then, and its export stays.
- **Midnight blips.** The UDM's firmware updates drop DNS and routing for 1
  to 3 minutes; `fails = 2` and the Internet root probe absorb it.
- **Switchyard's scope.** "Not a system monitor" and "runs things on this
  machine" stop being true; the spec says so in the same change.

## Decided (2026-12-16)

| Question | Answer |
|---|---|
| Engine on the NAS boxes | Switchyard on each machine, as peers (master-master), not outposts reporting to the desktop |
| Board control | from any board, on `YARD_SSH_KEY`: granted with either YubiKey until step 8, no touch after |
| Exec and control without a touch | yes, once the peer's container guard holds (step 8): the machines are one machine to Nate, so Switchyard limits what a key can do rather than when; a grant live most of the day added friction, not safety |
| Alerts | Discord `#alerts` through the batcher, and Waybill alarms: Discord notifies, Waybill keeps it from being forgotten |
| Desktop key in broker's public tier | yes, read-only |
| Watchdog | its own small Worker beside the guard, its route spared by the killed redirect |
| Probes from off-site | none: the plos box is a Linode, so the house already probes it from outside, and nothing in the house may be reachable from the internet (an exposure probe holds that) |
| `broker copy` | no: once copied the secret is out of broker's hands; a log of where copies are is enough |
| Desktop jobs that move | plos backup pull, `cf-limits` and `steam-pull` to rime |
| `radarr-swap` | dropped (cron 4 and 5 deleted 2026-12-16) |
| NAS scripts and task files | the notes repo |
| Kuma | no migration: build the probes, swap them in, then delete Kuma (step 4) |
