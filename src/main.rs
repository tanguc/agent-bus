// agent-bus: minimal A2A-shaped message bus for coordinating CLI agent sessions.
//
// Run `agent-bus help` for the full command list. Main groups:
//   setup:     (no args) wizard, install, install-hook, doctor [--repair], whoami, version
//   server:    serve (MCP over stdio), doorbell (inbound-mail watcher)
//   mail:      send, poll, peek, tasks, prune
//   identity:  register, guest, unregister, peers/roster, teams, create-team,
//              rename-team, delete-team, sync
//   pools:     pool (join, take, give, release), help pools
//
// Identity = AGENT_BUS_TEAM/AGENT_BUS_ALIAS (MCP serve) or --team/--as (CLI).
// Guests live under team `tmp` (ephemeral, TTL); claim only from default/unknown|cli.
// A2A-shaped: task_id + lifecycle state (submitted→working→completed|failed).

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use crate::db::{bus_home, db_path, now_ms, open_db};
use crate::identity::{cli_alias, cli_identity_sources, cli_team, cwd_identity, ensure_team, list_aliases, list_teams, peer_exists, tool_register, valid_name};
use crate::mcp_server::{call_tool, serve};
use crate::doorbell::cli_doorbell;
use crate::doctor::cli_doctor;
use crate::install::{ask_select, ask_text, basename, cli_install_hook, guess_identity, is_tty, wizard};

mod db;
mod mailbox;
mod identity;
mod mcp_server;
mod doorbell;
mod doctor;
mod install;
mod hygiene;
mod log;
mod mcp;
mod pool;
mod release;
mod stats;
mod wake;
#[cfg(test)]
mod delivery_tests;

// tests that repoint AGENT_BUS_HOME, or read back files under it, hold this lock
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn version_string() -> String {
    format!(
        "agent-bus {} (git {}, built {})",
        env!("CARGO_PKG_VERSION"),
        env!("AGENT_BUS_GIT"),
        env!("AGENT_BUS_BUILD")
    )
}

// ---------------------------------------------------------------- pretty CLI output
// every cli command renders human-readable by default; --json restores the raw object
const PAD: &str = "         "; // aligns continuation lines under "  #1234  "

fn ago(at_ms: i64) -> String {
    let d = (now_ms() - at_ms).max(0) / 1000;
    match d {
        0..=4        => "just now".to_string(),
        5..=59       => format!("{}s ago", d),
        60..=3599    => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _            => format!("{}d ago", d / 86400),
    }
}

fn ellipsis(s: &str, max: usize) -> String {
    let flat = s.replace('\n', " ");
    if flat.chars().count() <= max { return flat; }
    let head: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

fn body_block(body: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut out: Vec<String> = lines.iter().take(max_lines).map(|l| format!("{}{}", PAD, l)).collect();
    if lines.len() > max_lines {
        out.push(format!("{}… (+{} more lines)", PAD, lines.len() - max_lines));
    }
    out.join("\n")
}

fn plural(n: usize) -> &'static str { if n == 1 { "" } else { "s" } }

fn print_msgs(msgs: &[Value]) {
    for m in msgs {
        println!(
            "  #{:<6} {} → {}",
            m["id"].as_i64().unwrap_or(0),
            m["from"].as_str().unwrap_or("?"),
            m["to"].as_str().unwrap_or("?")
        );
        let mut meta = vec![m["type"].as_str().unwrap_or("message").to_string()];
        if let Some(c) = m["channel"].as_str() { meta.insert(0, c.to_string()); }
        if let Some(s) = m["state"].as_str()   { if !s.is_empty() { meta.push(s.into()); } }
        if let Some(t) = m["task_id"].as_str() { if !t.is_empty() { meta.push(format!("task {}", t)); } }
        meta.push(ago(m["at"].as_i64().unwrap_or(0)));
        if let Some(rb) = m["read_by"].as_array() {
            let readers: Vec<&str> = rb.iter().filter_map(|v| v.as_str()).collect();
            if !readers.is_empty() { meta.push(format!("read by {}", readers.join(", "))); }
        }
        println!("{}{}", PAD, meta.join(" · "));
        let b = m["body"].as_str().unwrap_or("");
        if !b.trim().is_empty() { println!("{}", body_block(b, 6)); }
        println!();
    }
}

fn emit(cmd: &str, v: &Value, flags: &HashMap<String, String>) {
    if flags.contains_key("json") { println!("{}", v); return; }
    if !v["ok"].as_bool().unwrap_or(true) {
        eprintln!("✗ {}", v["error"].as_str().unwrap_or("unknown error"));
        if let Some(w) = v["why"].as_str() { eprintln!("  why:  {}", w); }
        if let Some(n) = v["next"].as_array() {
            for (i, x) in n.iter().filter_map(|x| x.as_str()).enumerate() {
                eprintln!("  {} {}", if i == 0 { "next:" } else { "     " }, x);
            }
        }
        if let Some(r) = v["read"].as_str() { eprintln!("  read: {}", r); }
        // delete-team refusal lists the agents that block it
        if let Some(a) = v["agents"].as_array() {
            let ids: Vec<&str> = a.iter().filter_map(|x| x.as_str()).collect();
            if !ids.is_empty() { eprintln!("  agents: {}", ids.join(", ")); }
        }
        std::process::exit(1);
    }
    match cmd {
        "poll" | "peek" => {
            if let Some(rc) = v.get("role_changed") {
                println!("! role changed: {} -> {}", rc["from"].as_str().unwrap_or("?"), rc["to"].as_str().unwrap_or("?"));
                if let Some(w) = rc["why"].as_str() { println!("  {}", w); }
                if let Some(n) = rc["handover_note"].as_str() { println!("  handover note: {}", n); }
                for x in rc["next"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) { println!("  - {}", x); }
                println!();
            }
            if let Some(n) = v["external_withheld"].as_i64() {
                println!("○ {} external message{} waiting for the master (you are a worker)", n, plural(n as usize));
            }
            let msgs = v["messages"].as_array().cloned().unwrap_or_default();
            if msgs.is_empty() {
                println!("○ no {}messages", if cmd == "poll" { "new " } else { "" });
                return;
            }
            let kind = if cmd == "poll" { "new message" } else { "message" };
            println!("● {} {}{}\n", msgs.len(), kind, plural(msgs.len()));
            print_msgs(&msgs);
        }
        "send" => {
            println!("● sent #{} → {}", v["id"].as_i64().unwrap_or(0), v["to"].as_str().unwrap_or("?"));
            if let Some(t) = v["task_id"].as_str() { println!("  task {}", t); }
            if let Some(w) = v["warning"].as_str() {
                println!("! {}", w);
                if let Some(k) = v["known_peers"].as_array() {
                    let ids: Vec<&str> = k.iter().filter_map(|x| x.as_str()).collect();
                    if !ids.is_empty() { println!("  registered peers: {}", ids.join(", ")); }
                }
            }
        }
        "sync" => {
            let ot = v["orphaned_tasks"].as_array().cloned().unwrap_or_default();
            let dc = v["dead_cursors"].as_array().cloned().unwrap_or_default();
            let fixed = v["fixed"].as_bool().unwrap_or(false);
            if ot.is_empty() && dc.is_empty() { println!("● bus in sync — no orphans"); return; }
            let mark = if fixed { "●" } else { "!" };
            if !ot.is_empty() {
                println!("{} {} orphaned open task{} (recipient no longer registered):", mark, ot.len(), plural(ot.len()));
                for t in &ot {
                    println!("  {}  {} → {}  [{}]",
                        t["task_id"].as_str().unwrap_or("?"), t["from"].as_str().unwrap_or("?"),
                        t["to"].as_str().unwrap_or("?"), t["state"].as_str().unwrap_or("?"));
                }
            }
            if !dc.is_empty() {
                println!("{} {} dead cursor{} (peer gone):", mark, dc.len(), plural(dc.len()));
                for d in &dc { println!("  {}/{}", d["team"].as_str().unwrap_or("?"), d["alias"].as_str().unwrap_or("?")); }
            }
            if fixed {
                println!("\n● reconciled: {} task{} failed, {} cursor{} pruned",
                    v["failed_tasks"].as_i64().unwrap_or(0), plural(v["failed_tasks"].as_i64().unwrap_or(0) as usize),
                    v["pruned_cursors"].as_i64().unwrap_or(0), plural(v["pruned_cursors"].as_i64().unwrap_or(0) as usize));
            } else {
                println!("\n  run `agent-bus sync --fix` to fail these tasks and prune the cursors");
            }
        }
        "create-team" => println!("● created team '{}'", v["team"].as_str().unwrap_or("?")),
        "delete-team" => {
            let n = v["removed_agents"].as_i64().unwrap_or(0);
            let tail = if n > 0 { format!(" and {} agent{}", n, plural(n as usize)) } else { String::new() };
            println!("● deleted team '{}'{}", v["team"].as_str().unwrap_or("?"), tail);
        }
        "rename-team" => {
            let n = v["agents"].as_i64().unwrap_or(0);
            let tail = if n > 0 { format!("  ({} agent{} moved)", n, plural(n as usize)) } else { String::new() };
            println!("● renamed team '{}' → '{}'{}", v["from"].as_str().unwrap_or("?"), v["to"].as_str().unwrap_or("?"), tail);
        }
        "register" => println!("● registered {}", v["id"].as_str().unwrap_or("?")),
        "pool" => {
            if let Some(y) = v["you"].as_str() { println!("● you are {}  ({})", y, v["role"].as_str().unwrap_or("?")); }
            else if let Some(r) = v["role"].as_str() { println!("● role: {}", r); }
            if let Some(m) = v["master"].as_object() {
                println!("  master: {}  (epoch {}, {}, {})", m["name"].as_str().unwrap_or("?"),
                    m["epoch"].as_i64().unwrap_or(0), m["via"].as_str().unwrap_or("?"), ago(m["since"].as_i64().unwrap_or(0)));
            } else if let Some(m) = v["master"].as_str() {
                println!("  master: {}", m);
            } else if v.get("master").is_some() {
                println!("  master: none (external mail goes to whichever session polls)");
            }
            if let Some(ms) = v["members"].as_array() {
                println!("  members:");
                for m in ms {
                    println!("    {}{:<24} {:<10} seen {}", if m["you"].as_bool().unwrap_or(false) { "*" } else { " " },
                        m["name"].as_str().unwrap_or("?"), m["role"].as_str().unwrap_or("?"), ago(m["last_seen"].as_i64().unwrap_or(0)));
                }
            }
            if let Some(n) = v["handover_note"].as_str() { println!("  handover note: {}", n); }
            if let Some(n) = v["external_waiting"].as_i64() { println!("  external mail waiting: {}", n); }
            if let Some(d) = v["doorbells"].as_array() {
                println!("  doorbells to arm:");
                for x in d.iter().filter_map(|x| x.as_str()) { println!("    {}", x); }
            }
            for key in ["how", "next"] {
                for x in v[key].as_array().into_iter().flatten().filter_map(|x| x.as_str()) { println!("  - {}", x); }
            }
            if let Some(n) = v["note"].as_str() { println!("  {}", n); }
        }
        "guest" => {
            if v["ok"].as_bool().unwrap_or(false) {
                println!("● claimed guest {}", v["id"].as_str().unwrap_or("?"));
                if let Some(e) = v["exports"].as_str() { println!("  {}", e); }
                if let Some(d) = v["doorbell"].as_str() { println!("  doorbell: {}", d); }
                if let Some(n) = v["note"].as_str() { println!("  note: {}", n); }
            } else {
                println!("✗ guest claim failed: {}", v["error"].as_str().unwrap_or("?"));
            }
        }
        "unregister" => {
            let id = v["id"].as_str().unwrap_or("?");
            if v["removed"].as_bool().unwrap_or(false) { println!("● removed {}", id); }
            else                                       { println!("○ {} was not registered", id); }
        }
        "prune" => {
            if v["guests"].as_bool().unwrap_or(false) {
                println!(
                    "● pruned {} expired guest{}",
                    v["deleted_guests"].as_i64().unwrap_or(0),
                    plural(v["deleted_guests"].as_i64().unwrap_or(0) as usize)
                );
            } else {
                println!(
                    "● pruned {} message{} older than {}d",
                    v["deleted"].as_i64().unwrap_or(0),
                    plural(v["deleted"].as_i64().unwrap_or(0) as usize),
                    v["days"].as_i64().unwrap_or(0)
                );
                let g = v["deleted_guests"].as_i64().unwrap_or(0);
                if g > 0 {
                    println!("  (+{} expired guest{})", g, plural(g as usize));
                }
            }
        }
        "peers" => {
            let peers = v["peers"].as_array().cloned().unwrap_or_default();
            if peers.is_empty() { println!("○ no peers registered"); return; }
            let scope = v["scope"].as_str().unwrap_or("");
            let suffix = if scope.is_empty() { String::new() } else { format!("  (scope: {})", scope) };
            println!("● {} peer{}{}\n", peers.len(), plural(peers.len()), suffix);
            let w = peers.iter().filter_map(|p| p["id"].as_str()).map(|s| s.chars().count()).max().unwrap_or(0);
            for p in &peers {
                let mut line = format!(
                    "  {:<w$}  seen {}",
                    p["id"].as_str().unwrap_or("?"),
                    ago(p["last_seen"].as_i64().unwrap_or(0)),
                    w = w
                );
                if p["ephemeral"].as_bool().unwrap_or(false) {
                    line.push_str("  ·  guest");
                }
                if let Some(u) = p["unread"].as_i64() {
                    if u > 0 { line.push_str(&format!("  ·  {} unread", u)); }
                }
                println!("{}", line);
                if let Some(c) = p["card"].as_str() {
                    if !c.trim().is_empty() { println!("    {}", ellipsis(c, 96)); }
                }
            }
        }
        "tasks" => {
            let tasks = v["tasks"].as_array().cloned().unwrap_or_default();
            let filter = v["filter"].as_str().unwrap_or("all");
            if tasks.is_empty() { println!("○ no tasks  (filter: {})", filter); return; }
            println!("● {} task{}  (filter: {})\n", tasks.len(), plural(tasks.len()), filter);
            for t in &tasks {
                println!("  {}  [{}]", t["task_id"].as_str().unwrap_or("?"), t["state"].as_str().unwrap_or("?"));
                println!(
                    "    {} → {}  ·  {}",
                    t["from"].as_str().unwrap_or("?"),
                    t["to"].as_str().unwrap_or("?"),
                    ago(t["at"].as_i64().unwrap_or(0))
                );
                let b = t["body"].as_str().unwrap_or("");
                if !b.trim().is_empty() { println!("    {}", ellipsis(b, 96)); }
                println!();
            }
        }
        _ => println!("{}", serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())),
    }
}

fn cli_send(flags: &HashMap<String, String>) {
    let conn = open_db();
    let mut args = json!({});
    for (k, j) in [("to","to"),("body","body"),("type","type"),("state","state"),("task-id","task_id")] {
        if let Some(v) = flags.get(k) { args[j] = json!(v); }
    }
    emit("send", &call_tool(&conn, &cli_team(flags), &cli_alias(flags), "send", &args), flags);
}
fn cli_poll(flags: &HashMap<String, String>) {
    let conn = open_db();
    emit("poll", &call_tool(&conn, &cli_team(flags), &cli_alias(flags), "poll", &json!({})), flags);
}
fn cli_peek(flags: &HashMap<String, String>) {
    let conn = open_db();
    let mut args = json!({});
    if let Some(v) = flags.get("limit") {
        if let Ok(n) = v.parse::<i64>() { args["limit"] = json!(n); }
    }
    if let Some(v) = flags.get("task-id")  { args["task_id"]  = json!(v); }
    if let Some(v) = flags.get("since-id") {
        if let Ok(n) = v.parse::<i64>() { args["since_id"] = json!(n); }
    }
    emit("peek", &call_tool(&conn, &cli_team(flags), &cli_alias(flags), "peek", &args), flags);
}
fn cli_tasks(flags: &HashMap<String, String>) {
    let conn = open_db();
    let mut args = json!({});
    if let Some(v) = flags.get("filter") { args["filter"] = json!(v); }
    if let Some(v) = flags.get("limit") { if let Ok(n) = v.parse::<i64>() { args["limit"] = json!(n); } }
    emit("tasks", &call_tool(&conn, &cli_team(flags), &cli_alias(flags), "tasks", &args), flags);
}
fn cli_peers(flags: &HashMap<String, String>) {
    let conn = open_db();
    let mut args = json!({});
    if let Some(t) = flags.get("team")  { args["team"]   = json!(t); }
    if flags.get("unread").is_some()     { args["unread"] = json!(true); }
    emit("peers", &call_tool(&conn, &cli_team(flags), "cli", "peers", &args), flags);
}
fn cli_guest(flags: &HashMap<String, String>) {
    let conn = open_db();
    let mut args = json!({});
    if let Some(c) = flags.get("card") { args["card"] = json!(c); }
    // --as / --alias is the guest mailbox suggestion, NOT the boot identity
    if let Some(a) = flags.get("as").or_else(|| flags.get("alias")) { args["as"] = json!(a); }
    if let Some(t) = flags.get("ttl") {
        if let Ok(n) = t.parse::<i64>() { args["ttl"] = json!(n); }
    }
    // boot: env, then cwd durable evidence, else default/cli. never reuse --as as boot
    // (that flag names the guest). durable cwd correctly refuses via tool_guest.
    let boot_team = std::env::var("AGENT_BUS_TEAM")
        .ok()
        .or_else(|| cwd_identity().map(|(t, _)| t))
        .unwrap_or_else(|| "default".into());
    let boot_alias = std::env::var("AGENT_BUS_ALIAS")
        .ok()
        .or_else(|| cwd_identity().map(|(_, a)| a))
        .unwrap_or_else(|| "cli".into());
    emit("guest", &call_tool(&conn, &boot_team, &boot_alias, "guest", &args), flags);
}

fn cli_register(flags: &HashMap<String, String>) {
    let conn = open_db();
    let mut args = json!({});
    if let Some(v) = flags.get("card") { args["card"] = json!(v); }
    if flags.contains_key("ephemeral") {
        args["ephemeral"] = json!(true);
        // --as is the guest suggestion; boot comes from env/cwd, not --as
        if let Some(a) = flags.get("as").or_else(|| flags.get("alias")) { args["as"] = json!(a); }
        if let Some(t) = flags.get("ttl") {
            if let Ok(n) = t.parse::<i64>() { args["ttl"] = json!(n); }
        }
        let boot_team = std::env::var("AGENT_BUS_TEAM")
            .ok()
            .or_else(|| cwd_identity().map(|(t, _)| t))
            .unwrap_or_else(|| "default".into());
        let boot_alias = std::env::var("AGENT_BUS_ALIAS")
            .ok()
            .or_else(|| cwd_identity().map(|(_, a)| a))
            .unwrap_or_else(|| "cli".into());
        emit("register", &call_tool(&conn, &boot_team, &boot_alias, "register", &args), flags);
        return;
    }
    emit("register", &call_tool(&conn, &cli_team(flags), &cli_alias(flags), "register", &args), flags);
}

fn print_teams(conn: &Connection, teams: &[(String, i64)]) {
    if teams.is_empty() { println!("○ no teams yet — create one below"); return; }
    println!("● {} team{}\n", teams.len(), plural(teams.len()));
    let w = teams.iter().map(|(t, _)| t.chars().count()).max().unwrap_or(0);
    for (t, n) in teams {
        let members = if *n == 0 { "(empty)".to_string() } else { ellipsis(&list_aliases(conn, t).join(", "), 72) };
        println!("  {:<w$}  {:>2} agent{}   {}", t, n, if *n == 1 { " " } else { "s" }, members, w = w);
    }
    println!();
}

fn create_team_interactive(conn: &Connection, existing: &[(String, i64)]) {
    let cwd_base = std::env::current_dir()
        .map(|p| basename(&p.to_string_lossy()))
        .unwrap_or_else(|_| "agent".into());
    let (guess_team, guess_alias) = guess_identity(&cwd_base);

    // prefill from the cwd, unless that team already exists
    let team_default = if existing.iter().any(|(t, _)| t == &guess_team) { String::new() } else { guess_team };

    let name = loop {
        let n = ask_text("New team name", &team_default, Some("lowercase, no spaces (e.g. astrub)")).trim().to_string();
        if !valid_name(&n)                       { eprintln!("  team name must be non-empty, no spaces or '/'"); continue; }
        if existing.iter().any(|(t, _)| t == &n) { eprintln!("  team '{}' already exists", n); continue; }
        break n;
    };

    // an empty team is legal — it just has no agents yet
    let add_now = "add its first agent now".to_string();
    let empty    = "create it empty".to_string();
    let with_agent = ask_select(
        "Add an agent?",
        &[add_now.clone(), empty],
        &add_now,
        Some("a team can stay empty and have agents join later"),
    ) == add_now;

    if !with_agent {
        println!("\n  team:  {}  (empty)\n", name);
        if ask_select("Create?", &["Yes".into(), "No — cancel".into()], "Yes", None).starts_with("No") {
            println!("canceled — nothing written.");
            return;
        }
        match ensure_team(conn, &name) {
            Ok(())  => println!("● created empty team '{}' — agents can join with --team {}", name, name),
            Err(e)  => { eprintln!("✗ failed to create team: {}", e); std::process::exit(1); }
        }
        return;
    }

    // "astrub-classic" under team "astrub" -> alias "classic"; else fall back to the folder name
    let alias_default = if guess_identity(&cwd_base).0 == name { guess_alias } else { cwd_base.clone() };

    let alias = loop {
        let a = ask_text("First agent alias", &alias_default, Some("this agent's name inside the team")).trim().to_string();
        if !valid_name(&a) { eprintln!("  alias must be non-empty, no spaces or '/'"); continue; }
        break a;
    };

    let card = ask_text("Capability card (optional)", "", Some("shown in the peers roster"));
    let mut args = json!({});
    if !card.trim().is_empty() { args["card"] = json!(card.trim()); }

    println!("\n  team:   {}\n  agent:  {}/{}\n", name, name, alias);
    if ask_select("Create?", &["Yes".into(), "No — cancel".into()], "Yes", None).starts_with("No") {
        println!("canceled — nothing written.");
        return;
    }

    match tool_register(conn, &name, &alias, &args) {
        Ok(v)  => println!("● created team '{}' with agent {}", name, v["id"].as_str().unwrap_or("?")),
        Err(e) => { eprintln!("✗ failed to create team: {}", e); std::process::exit(1); }
    }
}

fn cli_teams(flags: &HashMap<String, String>) {
    let conn  = open_db();
    let teams = list_teams(&conn);

    if flags.contains_key("json") {
        let t: Vec<Value> = teams.iter().map(|(t, n)| json!({"team":t,"agents":n})).collect();
        println!("{}", json!({"ok":true,"teams":t}));
        return;
    }

    print_teams(&conn, &teams);

    // interactive menu only on a real terminal; piped/scripted use stays a plain listing
    if !is_tty() || flags.contains_key("no-interactive") { return; }

    let create = "+ create a new team".to_string();
    if ask_select("What next?", &[create.clone(), "exit".into()], "exit", None) == create {
        create_team_interactive(&conn, &teams);
    }
}
fn cli_prune(flags: &HashMap<String, String>) {
    let conn = open_db();
    let mut args = json!({});
    if flags.contains_key("guests") {
        args["guests"] = json!(true);
        if flags.contains_key("all") { args["all"] = json!(true); }
    } else if let Some(d) = flags.get("days") {
        if let Ok(n) = d.parse::<i64>() { args["days"] = json!(n); }
    }
    emit("prune", &call_tool(&conn, &cli_team(flags), &cli_alias(flags), "prune", &args), flags);
}

fn need_pos(cmd: &str, pos: &[String], usage: &str) -> String {
    match pos.first() {
        Some(p) => p.clone(),
        None => { eprintln!("error: `agent-bus {}` needs {}", cmd, usage); std::process::exit(2); }
    }
}

// agent-bus pool [join [--name n] | take | give <name> | release] [--note ..]
fn cli_pool(flags: &HashMap<String, String>, pos: &[String]) {
    let conn = open_db();
    let (team, alias) = (cli_team(flags), cli_alias(flags));
    let sub = pos.first().map(|s| s.as_str()).unwrap_or("");
    let mut args = json!({});
    if let Some(n) = flags.get("note") { args["note"] = json!(n); }
    let v = match sub {
        "" | "show" => call_tool(&conn, &team, &alias, "pool", &args),
        "join" => {
            if let Some(n) = flags.get("name") { args["name"] = json!(n); }
            call_tool(&conn, &team, &alias, "pool_join", &args)
        }
        "take" | "release" => {
            args["action"] = json!(sub);
            call_tool(&conn, &team, &alias, "pool_role", &args)
        }
        "give" => {
            args["action"] = json!("give");
            args["to"] = json!(pos.get(1).cloned().unwrap_or_default());
            call_tool(&conn, &team, &alias, "pool_role", &args)
        }
        other => {
            eprintln!("error: unknown pool action `{}` (show, join, take, give <name>, release)", other);
            std::process::exit(2);
        }
    };
    emit("pool", &v, flags);
}

fn cli_sync(flags: &HashMap<String, String>) {
    let conn = open_db();
    let args = json!({"fix": flags.contains_key("fix")});
    emit("sync", &call_tool(&conn, "cli", "cli", "sync", &args), flags);
}

fn cli_create_team(flags: &HashMap<String, String>, pos: &[String]) {
    let name = need_pos("create-team", pos, "a team name");
    let conn = open_db();
    emit("create-team", &call_tool(&conn, "cli", "cli", "create-team", &json!({"name": name})), flags);
}

fn cli_delete_team(flags: &HashMap<String, String>, pos: &[String]) {
    let name = need_pos("delete-team", pos, "a team name");
    let conn = open_db();
    let args = json!({"name": name, "force": flags.contains_key("force")});
    emit("delete-team", &call_tool(&conn, "cli", "cli", "delete-team", &args), flags);
}

fn cli_rename_team(flags: &HashMap<String, String>, pos: &[String]) {
    let from = need_pos("rename-team", pos, "<old> <new>");
    let to   = match pos.get(1) {
        Some(t) => t.clone(),
        None => { eprintln!("error: `agent-bus rename-team` needs <old> <new>"); std::process::exit(2); }
    };
    let conn = open_db();
    emit("rename-team", &call_tool(&conn, "cli", "cli", "rename-team", &json!({"from": from, "to": to})), flags);
}

fn cli_unregister(flags: &HashMap<String, String>, pos: &[String]) {
    let conn = open_db();
    let mut args = json!({});
    // positional target: `alias` or `team/alias`; explicit flags win over it
    if let Some(p) = pos.first() {
        match p.split_once('/') {
            Some((t, a)) => { args["team"] = json!(t); args["alias"] = json!(a); }
            None         => { args["alias"] = json!(p); }
        }
    }
    if let Some(t) = flags.get("team")  { args["team"]  = json!(t); }
    if let Some(a) = flags.get("as").or_else(|| flags.get("alias")) { args["alias"] = json!(a); }
    emit("unregister", &call_tool(&conn, &cli_team(flags), &cli_alias(flags), "unregister", &args), flags);
}
fn cli_whoami(flags: &HashMap<String, String>) {
    let team  = cli_team(flags);
    let alias = cli_alias(flags);
    let (team_src, alias_src) = cli_identity_sources(flags);
    let v = json!({
        "ok":       true,
        "identity": format!("{}/{}", team, alias),
        "team":     {"value": team,  "source": team_src},
        "alias":    {"value": alias, "source": alias_src},
        "db":       db_path().display().to_string(),
        "bus_home": bus_home().display().to_string(),
    });
    if flags.contains_key("json") { println!("{}", v); return; }

    println!("● {}/{}\n", team, alias);
    println!("  team      {}  ({})", team, team_src);
    println!("  alias     {}  ({})", alias, alias_src);
    println!("  db        {}", db_path().display());
    println!("  bus home  {}", bus_home().display());
}
// ---------------------------------------------------------------- arg parsing
// positionals used to be silently discarded, so `unregister foo --team t` dropped
// `foo` and fell back to the caller's own alias — deleting the wrong peer
// valueless flags must not swallow the next token, or `--unread foo` eats `foo`
const BOOL_FLAGS: &[&str] = &["json", "help", "h", "unread", "no-interactive", "force", "fix", "quiet", "repair", "once", "all", "guests", "ephemeral"];

#[cfg(test)]
fn parse_args(args: &[String]) -> (HashMap<String, String>, Vec<String>) {
    let (m, pos, _) = parse_args_checked(args);
    (m, pos)
}

#[derive(Debug, PartialEq)]
enum ArgErr { Repeated(String), MissingValue(String), BoolWithValue(String) }

// a flag that takes a value always eats the next token, even one starting with
// `--`, so `send --body "--x"` sends "--x" instead of body="true". `--flag=value`
// works too. problems are collected, not fatal here: main reports them after
// guard() so an unknown flag still gets the unknown-flag message first
fn parse_args_checked(args: &[String]) -> (HashMap<String, String>, Vec<String>, Vec<ArgErr>) {
    let mut m = HashMap::new();
    let mut pos = Vec::new();
    let mut errs = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if let Some(raw) = args[i].strip_prefix("--") {
            let (key, inline) = match raw.split_once('=') {
                Some((k, v)) => (k, Some(v.to_string())),
                None => (raw, None),
            };
            let val = if BOOL_FLAGS.contains(&key) {
                if inline.is_some() { errs.push(ArgErr::BoolWithValue(key.into())); }
                "true".to_string()
            } else if let Some(v) = inline {
                v
            } else if i + 1 < args.len() {
                i += 1;
                args[i].clone()
            } else {
                errs.push(ArgErr::MissingValue(key.into()));
                "true".to_string()
            };
            if m.insert(key.to_string(), val).is_some() {
                errs.push(ArgErr::Repeated(key.into()));
            }
        } else {
            pos.push(args[i].clone());
        }
        i += 1;
    }
    (m, pos, errs)
}

fn report_arg_errors(cmd: &str, errs: &[ArgErr]) {
    let Some(e) = errs.first() else { return };
    match e {
        ArgErr::Repeated(k) => {
            eprintln!("error: flag `--{}` given more than once for `agent-bus {}`", k, cmd);
            eprintln!("       pass it once; repeated flags are not merged");
        }
        ArgErr::MissingValue(k) => {
            eprintln!("error: flag `--{}` for `agent-bus {}` needs a value", k, cmd);
            eprintln!("       try `agent-bus {} --help`", cmd);
        }
        ArgErr::BoolWithValue(k) => {
            eprintln!("error: flag `--{}` for `agent-bus {}` takes no value", k, cmd);
            eprintln!("       pass `--{}` alone", k);
        }
    }
    std::process::exit(2);
}

#[cfg(test)]
mod arg_tests {
    use super::*;

    fn parse(s: &[&str]) -> (HashMap<String, String>, Vec<String>, Vec<ArgErr>) {
        parse_args_checked(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn value_flags_take_a_dash_dash_value() {
        let (f, p, e) = parse(&["--to", "b", "--body", "--x"]);
        assert_eq!(f["body"], "--x");
        assert_eq!(f["to"], "b");
        assert!(p.is_empty() && e.is_empty());
        let (f, _, e) = parse(&["--body=--x", "--to=a=b"]);
        assert_eq!(f["body"], "--x");
        assert_eq!(f["to"], "a=b");
        assert!(e.is_empty());
    }

    #[test]
    fn repeated_flag_is_an_error() {
        let (f, _, e) = parse(&["--body", "a", "--body", "b"]);
        assert_eq!(e, vec![ArgErr::Repeated("body".into())]);
        assert_eq!(f["body"], "b");
        let (_, _, e) = parse(&["--json", "--json"]);
        assert_eq!(e, vec![ArgErr::Repeated("json".into())]);
    }

    #[test]
    fn bool_flags_do_not_eat_the_next_token() {
        let (f, p, e) = parse(&["--unread", "extra", "--force", "--team", "t"]);
        assert_eq!(f["unread"], "true");
        assert_eq!(f["force"], "true");
        assert_eq!(f["team"], "t");
        assert_eq!(p, vec!["extra".to_string()]);
        assert!(e.is_empty());
        let (_, _, e) = parse(&["--json=yes"]);
        assert_eq!(e, vec![ArgErr::BoolWithValue("json".into())]);
    }

    #[test]
    fn trailing_value_flag_needs_a_value() {
        let (_, _, e) = parse(&["--to", "b", "--body"]);
        assert_eq!(e, vec![ArgErr::MissingValue("body".into())]);
    }
}

// reject typo'd flags and stray arguments rather than acting on a wrong target
fn guard(cmd: &str, flags: &HashMap<String, String>, pos: &[String], allowed: &[&str], max_pos: usize) {
    for k in flags.keys() {
        if k == "json" { continue; }
        if !allowed.contains(&k.as_str()) {
            eprintln!("error: unknown flag `--{}` for `agent-bus {}`", k, cmd);
            eprintln!("       try `agent-bus {} --help`", cmd);
            std::process::exit(2);
        }
    }
    if pos.len() > max_pos {
        eprintln!("error: unexpected argument `{}` for `agent-bus {}`", pos[max_pos], cmd);
        eprintln!("       try `agent-bus {} --help`", cmd);
        std::process::exit(2);
    }
}

// (allowed flags, max positional args) per command
fn spec(cmd: &str) -> (&'static [&'static str], usize) {
    match cmd {
        "serve"                => (&[], 0),
        "install"              => (&["tool", "team", "alias", "repo", "card"], 0),
        "send"                 => (&["to", "body", "type", "state", "task-id", "team", "as"], 0),
        "poll"                 => (&["team", "as"], 0),
        "peek" | "history"     => (&["limit", "task-id", "since-id", "team", "as"], 0),
        "tasks"                => (&["filter", "limit", "team", "as"], 0),
        "prune"                => (&["days", "team", "as", "guests", "all"], 0),
        "peers" | "roster"     => (&["team", "unread"], 0),
        "teams"                => (&["no-interactive"], 0),
        "create-team"          => (&[], 1),          // positional: name
        "delete-team"          => (&["force"], 1),   // positional: name
        "rename-team"          => (&[], 2),          // positionals: old new
        "register"             => (&["card", "team", "as", "ephemeral", "ttl"], 0),
        "guest"                => (&["card", "as", "alias", "ttl"], 0),
        "unregister"           => (&["team", "as", "alias"], 1), // positional: alias or team/alias
        "whoami"               => (&["team", "as"], 0),
        "doctor"               => (&["team", "as", "quiet", "repair"], 0),
        "install-hook"         => (&[], 0),
        "doorbell"             => (&["team", "as", "once", "session"], 1), // positional: "check"
        "wait"                 => (&["team", "as", "session"], 0),
        "wake"                 => (&["team", "as", "json"], 1), // positional: on | off | status
        "pool"                 => (&["team", "as", "name", "note"], 2), // positionals: action [name]
        "sync"                 => (&["fix"], 0),
        "clean"                => (&["fix"], 0),
        "stats"                => (&["since", "team"], 0),
        "min-version"          => (&["set"], 0),
        _                      => (&[], 0),
    }
}

fn usage() -> &'static str {
    "agent-bus <command>\n\
     \n\
     setup / (no args)             interactive first-time setup\n\
     serve                         MCP stdio server\n\
     install [--tool --team --alias --repo [--card ..]]\n\
     send --to X --body Y [--type task] [--state s] [--task-id id] [--team t] [--as a]\n\
     poll [--team t] [--as a]\n\
     peek [--limit N] [--task-id id] [--since-id N]   read-only; no cursor advance\n\
     tasks [--filter open|all|mine|for-me] [--limit N]   bounded rollup (default open, 50)\n\
     doorbell [--team t --as a] [--once] [--session id]   self-healing inbound-mail watcher;\n\
     \x20                            --session watches one session's pool mailbox\n\
     wait [--team t --as a] [--session id]   asyncRewake hook: exits 2 with a BUS: line on new mail\n\
     wake [on|off|status]          wire the wait hooks into this repo (docs/wake.md)\n\
     pool [join [--name n] | take | give <name> | release] [--note ..]\n\
     \x20                            sessions of one repo: members, roles, master swap\n\
     help bus                      session protocol reference (start, doorbells, sending)\n\
     help pools                    manual for pools (master/worker, tickets, errors)\n\
     help release                  installs, running binaries, min-version\n\
     prune [--days N] [--guests [--all]]\n\
     peers [--team t|*] [--unread]\n\
     roster                        alias for peers (my team)\n\
     teams [--no-interactive]      list teams; on a tty, offers to create one\n\
     create-team <name>            create an empty team\n\
     rename-team <old> <new>       rename a team (cascades across the bus)\n\
     delete-team <name> [--force]  delete a team; --force also removes its agents\n\
     register [--card ..] [--team t] [--as a] [--ephemeral] [--ttl hours]\n\
     guest [--card ..] [--as slug] [--ttl hours]   claim ephemeral tmp/ mailbox\n\
     unregister [alias | team/alias]    defaults to self if no target given\n\
     whoami\n\
     doctor [--team t --as a] [--quiet] [--repair]   per-agent health + config drift;\n\
     \x20                            --repair recreates a missing/mismatched .mcp.json\n\
     install-hook                  add a global SessionStart drift-check to ~/.claude/settings.json\n\
     sync [--fix]                  find bus-wide orphans (dead recipients/cursors); --fix reconciles\n\
     clean [--fix]                 remove inbox leftovers (orphan flags, dead watcher pid files, empty\n\
     \x20                            dirs); dry run unless --fix, never touches messages\n\
     stats [--since DAYS] [--team T]   read-only bus statistics (volume, latency, tasks, backlog)\n\
     min-version                   the oldest agent-bus allowed to write (agent-bus help release)\n\
     version\n\
     \n\
     --help    show this message           --json    print the raw JSON object\n\
     \n\
     install writes the bootstrap to CLAUDE.local.md and adds\n\
     .mcp.json/CLAUDE.local.md/.claude to the repo's .git/info/exclude;\n\
     set AGENT_BUS_NO_GIT_EXCLUDE=1 to skip that"
}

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
            None => { eprintln!("error: no help topic `{}` (try: agent-bus help bus, agent-bus help pools)", pos[0]); std::process::exit(2); }
        }
        return;
    }
    if matches!(cmd, "help" | "--help" | "-h") || flags.contains_key("help") || flags.contains_key("h") {
        println!("{}", usage());
        return;
    }

    // reject an unknown command before validating its flags, or the error misleads
    const COMMANDS: &[&str] = &[
        "", "setup", "serve", "install", "send", "poll", "peek", "history", "tasks",
        "prune", "peers", "roster", "teams", "create-team", "delete-team",
        "rename-team", "register", "guest", "unregister", "whoami",
        "doctor", "doorbell", "install-hook", "sync", "version", "--version", "-V",
        "pool", "clean", "stats", "min-version", "wait", "wake",
    ];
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
        "pool"                => cli_pool(&flags, &pos),
        "install-hook"        => cli_install_hook(&flags),
        "sync"                => cli_sync(&flags),
        "clean"               => hygiene::cli_clean(&flags),
        "stats"               => stats::cli_stats(&flags),
        "version" | "--version" | "-V" => println!("{}", version_string()),
        "" | "setup"          => wizard(),
        other => {
            eprintln!("error: unknown command `{}`\n", other);
            eprintln!("{}", usage());
            std::process::exit(2);
        }
    }
}

// ---------------------------------------------------------------- tests
#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::mem;
    use crate::identity::tool_unregister;
    

    fn argv(s: &[&str]) -> Vec<String> { s.iter().map(|x| x.to_string()).collect() }

    #[test]
    fn parse_args_keeps_positionals() {
        let (f, p) = parse_args(&argv(&["infra-repo", "--team", "home-infra"]));
        assert_eq!(p, vec!["infra-repo"]);
        assert_eq!(f.get("team").map(String::as_str), Some("home-infra"));

        // flag-before-positional, and valueless flags
        let (f, p) = parse_args(&argv(&["--team", "t", "--unread", "extra"]));
        assert_eq!(p, vec!["extra"]);
        assert_eq!(f.get("unread").map(String::as_str), Some("true"));
    }

    #[test]
    fn unregister_targets_the_named_peer_not_self() {
        // `unregister infra-repo --team home-infra` must delete home-infra/infra-repo,
        // never the caller's own identity (the positional used to be discarded)
        let c = mem();
        tool_register(&c, "home-infra", "infra-repo", &json!({})).unwrap();
        tool_register(&c, "home-infra", "me", &json!({})).unwrap();

        let (_, pos) = parse_args(&argv(&["infra-repo", "--team", "home-infra"]));
        let mut args = json!({});
        if let Some(p) = pos.first() { args["alias"] = json!(p); }
        args["team"] = json!("home-infra");

        let r = tool_unregister(&c, "home-infra", "me", &args).unwrap();
        assert_eq!(r["id"], "home-infra/infra-repo");
        assert_eq!(r["removed"], true);
        assert!(peer_exists(&c, "home-infra", "me"), "caller must survive");

        // team/alias form
        let (_, pos) = parse_args(&argv(&["home-infra/me"]));
        let (t, a) = pos[0].split_once('/').unwrap();
        let r = tool_unregister(&c, "x", "y", &json!({"team":t,"alias":a})).unwrap();
        assert_eq!(r["id"], "home-infra/me");
        assert_eq!(r["removed"], true);
    }

}
