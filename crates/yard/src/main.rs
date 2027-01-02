//! `yard`: the Switchyard daemon, CLI, waybar module and in-unit runner.

mod adopt;
mod agent_storage;
mod approvals;
mod cli;
mod daemon;
mod dispatch;
mod history;
mod inspect;
mod link;
mod once;
mod phone;
mod remote;
mod runlog;
mod runner;
mod setup;
mod spec;
mod stage;
mod supervise;
mod sys;
mod timers;
mod watch;

use anyhow::Result;

const HELP: &str = "\
yard: a dispatch board for the scripts you keep writing

usage: yard <command> [args]

  toggle [--center]        show or hide the board (what the bar click runs)
  show [--center] | hide   show or hide the board explicitly
  ls [--json]              list tasks with their state
  run <id> [-p k=v]... [--variant name] [--clean] [--at when]
                           run a task, now or once later (--at 18:00,
                           tomorrow 08:00, fri 17:30, in 30m). A guarded
                           one asks first, or takes --confirm <id>
  stop <id>                stop a task, take it out of the queue or
                           cancel its --at run
  log <id> [-f] [-n N]     print or follow a task's log
  ack [id]                 acknowledge failures and missed runs
  approve [id]             let a repo's schedule run unattended; without an
                           id, list the ones that wait and what they run
  exec [--mem 16G] [--timeout 20m] [--on <place> | --here] -- <command>
                           run a command on the main line (queued, memory
                           checked, capped) with its output here and its
                           exit code; kept in History. From a repo with
                           [remote] it runs on a place, in Docker
  places [--json]          each place: up or down and why, its jobs, cores
                           and memory
  probes [--json]          each probe ([probe.<id>] in tasks.d): up, down
                           or held behind another, since when and why
  summary                  the read-only summary [summary] serves, as JSON:
                           lamps, failing, jobs and their runs, probes by hour
  peers [--json]           each other machine this one links to: linked or
                           unreachable since when, and its own lamp
  link [--attended]        the far end of a link from another machine's
                           daemon (an ssh key's forced command): JSON lines
                           on stdin and stdout, read-only unless --attended
  mark <id> [--commit sha] [--failed reason]
                           record a run done outside Switchyard (a deploy
                           by hand): ok at head or sha, or failed
  where [--json]           what each task's target has: at head, behind or
                           failed, by repo
  status [--json]          one-line summary
  history [id] [--json]    what ran, folded into episodes by day
  inspect [repo] [--tag t] [--json] [--refresh]
                           what each repo needs from you (needs [inspection])
  inspect <repo> --remove-worktrees | --delete-branches
                           clear merged worktrees or branches
  agent-storage [--json] [--cold-days N] [--db-warn-gb F] [--apply --safe-only]
                           scan agent worktrees, cold transcripts and DB bloat
  add [dir]                scaffold a .yard.toml for a repo
  adopt cron [--from file] [--print]
                           turn your crontab into scheduled tasks
  reload                   re-read config and manifests now
  serve [--listen ADDR] [--demo]
                           serve read-only viewer API for the phone app
  pair [--url URL] [--new] print pairing link and QR code for the phone app
  bar                      waybar module: stream the aggregate state
  setup [--uninstall]      start Switchyard at login, write a starter config
  doctor [--json]          check the setup; 1 when something is broken
  restart                  restart the daemon; what runs goes on
  daemon                   run the daemon (the user unit does this)
  version

config: ~/.config/switchyard/config.toml, tasks in tasks.d beside it and in
each repo's .yard.toml
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(unix)]
    if !matches!(args.first().map(String::as_str), Some("daemon" | "serve" | "__build" | "__launch")) {
        // Behave like a normal CLI when piped into `head`. Not the daemon or
        // a runner: a runner writes to links and containers that may be gone
        // (a place's ssh that refused at once), and SIGPIPE would kill it
        // before it hands its result over. What they spawn starts with the
        // default again.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let code = match dispatch(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("yard: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn dispatch(args: &[String]) -> Result<i32> {
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    let rest = &args[args.len().min(1)..];
    match cmd {
        "daemon" => daemon::run().map(|_| 0),
        "__build" => runner::build(rest.first().map(String::as_str).unwrap_or("")),
        "__launch" => runner::launch(rest.first().map(String::as_str).unwrap_or("")),
        "toggle" => cli::board(cli::BoardCmd::Toggle, rest),
        "show" => cli::board(cli::BoardCmd::Show, rest),
        "hide" => cli::board(cli::BoardCmd::Hide, rest),
        "ls" | "list" => cli::ls(rest),
        "run" => cli::run(rest),
        "stop" => cli::stop(rest),
        "log" | "logs" => cli::log(rest),
        "ack" => cli::ack(rest),
        "approve" => cli::approve(rest),
        "mark" => cli::mark(rest),
        "exec" => cli::exec(rest),
        "where" => cli::where_(rest),
        "places" => cli::places(rest),
        "probes" => cli::probes(rest),
        "summary" => cli::summary(rest),
        "peers" => cli::peers(rest),
        "link" => link::serve(rest),
        "status" => cli::status(rest),
        "history" => cli::history(rest),
        "inspect" | "inspection" => cli::inspect(rest),
        "agent-storage" => agent_storage::run(rest),
        "add" => cli::add(rest),
        "adopt" => adopt::run(rest),
        "reload" => cli::simple(yard_core::protocol::Request::Reload),
        "serve" => phone::serve(rest),
        "pair" => phone::pair(rest),
        "bar" => cli::bar(),
        "doctor" => cli::doctor(rest),
        "restart" => cli::restart(),
        "setup" => setup::run(rest),
        // Sends one raw JSON request and prints the reply (tests, debugging).
        "__request" => {
            let req: yard_core::protocol::Request = serde_json::from_str(rest.first().map(String::as_str).unwrap_or(""))?;
            println!("{}", serde_json::to_string(&yard_core::protocol::request(&req)?)?);
            Ok(0)
        }
        "version" | "--version" | "-V" => {
            println!("yard {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "help" | "--help" | "-h" => {
            print!("{HELP}");
            Ok(0)
        }
        other => {
            eprint!("yard: unknown command \"{other}\"\n\n{HELP}");
            Ok(2)
        }
    }
}
