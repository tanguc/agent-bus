// agent-bus: minimal A2A-shaped message bus for coordinating CLI agent sessions.
//
// Run `agent-bus help` for the full command list. Main groups:
//   setup:     (no args) identity or wizard, setup, install, install-hook, doctor [--repair], whoami, version
//   server:    serve (MCP over stdio), doorbell (inbound-mail watcher)
//   mail:      send, poll, peek, tasks, prune
//   identity:  register, guest, unregister, peers/roster, teams, create-team,
//              rename-team, delete-team, sync
//   pools:     pool (join, take, give, release), help pools
//
// Identity = AGENT_BUS_TEAM/AGENT_BUS_ALIAS (MCP serve) or --team/--as (CLI).
// Guests live under team `tmp` (ephemeral, TTL); claim only from default/unknown|cli.
// A2A-shaped: task_id + lifecycle state (submitted→working→completed|failed).
//
// This file only declares the modules and dispatches commands. Layout: db (schema, paths),
// mailbox (send/poll/peek/tasks), identity (peers, teams, guests), mcp_server (stdio loop),
// doorbell, doctor, install (wizard, hooks, bootstrap), cli (args, usage, rendering).

use serde_json::json;

use cli::{
    cli_create_team, cli_delete_team, cli_guest, cli_peek, cli_peers, cli_poll, cli_pool, cli_prune,
    cli_register, cli_rename_team, cli_send, cli_sync, cli_tasks, cli_teams, cli_unregister, cli_whoami,
    guard, parse_args_checked, report_arg_errors, spec, usage, version_string, COMMANDS,
};
use doctor::cli_doctor;
use doorbell::cli_doorbell;
use install::{cli_install_hook, home, wizard};
use mcp_server::serve;

mod cli;
mod db;
#[cfg(target_os = "macos")]
mod ax;
mod app_install;
mod approve;
mod chat_wake;
mod desktop;
mod pair;
mod plugin;
mod doctor;
mod doorbell;
mod events;
mod files;
mod hygiene;
mod identity;
mod install;
mod log;
mod mailbox;
mod mcp;
mod mcp_server;
mod pool;
mod presence;
mod release;
mod stats;
mod tab;
mod wake;
mod watch;
#[cfg(test)]
mod delivery_tests;

// tests that repoint AGENT_BUS_HOME, or read back files under it, hold this lock
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn main() {
    // rust ignores SIGPIPE, so `agent-bus peek | head` would panic on EPIPE mid-print.
    // restore the default handler so we exit quietly like any other unix tool.
    #[cfg(unix)]
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL); }

    let argv: Vec<String> = std::env::args().collect();
    let cmd = argv.get(1).map(|s| s.as_str()).unwrap_or("");
    let (flags, pos, arg_errs) = parse_args_checked(&argv[2.min(argv.len())..]);

    // --help anywhere wins, before any command runs or any prompt opens
    if cmd == "help" && pos.first().is_some() {
        let v = pool::tool_help(&json!({"topic": pos[0]}));
        match v["text"].as_str() {
            Some(t) => println!("{}", t),
            None => { eprintln!("error: no help topic `{}` (try: agent-bus help bus, agent-bus help pools, agent-bus help events)", pos[0]); std::process::exit(2); }
        }
        return;
    }
    if matches!(cmd, "help" | "--help" | "-h") || flags.contains_key("help") || flags.contains_key("h") {
        println!("{}", usage());
        return;
    }

    // reject an unknown command before validating its flags, or the error misleads
    if !COMMANDS.contains(&cmd) {
        eprintln!("error: unknown command `{}`\n", cmd);
        eprintln!("{}", usage());
        std::process::exit(2);
    }

    if !matches!(cmd, "" | "setup" | "version" | "--version" | "-V") {
        let (allowed, max_pos) = spec(cmd);
        guard(cmd, &flags, &pos, allowed, max_pos);
        report_arg_errors(cmd, &arg_errs);
    }

    match cmd {
        "serve"               => { release::guard_long_lived("serve"); serve() }
        "install"             => install::install(&flags),
        "send"                => cli_send(&flags),
        "poll"                => cli_poll(&flags),
        "peek" | "history"    => cli_peek(&flags),
        "tasks"               => cli_tasks(&flags),
        "prune"               => cli_prune(&flags),
        "peers"               => cli_peers(&flags),
        "roster"              => cli_peers(&flags),  // alias: peers scoped to my team (default)
        "teams"               => cli_teams(&flags),
        "create-team"         => cli_create_team(&flags, &pos),
        "delete-team"         => cli_delete_team(&flags, &pos),
        "rename-team"         => cli_rename_team(&flags, &pos),
        "register"            => cli_register(&flags),
        "guest"               => cli_guest(&flags),
        "unregister"          => cli_unregister(&flags, &pos),
        "whoami"              => cli_whoami(&flags),
        "doctor"              => cli_doctor(&flags),
        "doorbell"            => { release::guard_long_lived("doorbell"); cli_doorbell(&flags, &pos) }
        "min-version"         => release::cli_min_version(&flags),
        "wait"                => { release::guard_long_lived("wait"); wake::cli_wait(&flags) }
        "wake"                => wake::cli_wake(&flags, &pos),
        "chat-wake"           => {
            if pos.first().map(|p| p == "on" || p == "run").unwrap_or(false) { release::guard_long_lived("chat-wake"); }
            chat_wake::cli_chat_wake(&flags, &pos)
        }
        "events"              => events::cli_events(&flags, &pos),
        "pool"                => cli_pool(&flags, &pos),
        "install-extension"   => app_install::cli(&flags, &pos),
        "install-hook"        => cli_install_hook(&flags),
        "sync"                => cli_sync(&flags),
        "clean"               => hygiene::cli_clean(&flags),
        "stats"               => stats::cli_stats(&flags),
        "version" | "--version" | "-V" => println!("{}", version_string()),
        ""                    => home(),
        "setup"               => wizard(),
        other => {
            eprintln!("error: unknown command `{}`\n", other);
            eprintln!("{}", usage());
            std::process::exit(2);
        }
    }
}

