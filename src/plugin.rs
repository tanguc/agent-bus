// the Claude Code plugin (AGENT_BUS_CLIENT=plugin, set by plugin/scripts/agent-bus.sh).
// it is installed once for every project, so nothing in its config can name one: the
// server and the wait hooks read .agent-bus in the project, and the setup tool writes it
// when the user wants the project on the bus. a project wired by `agent-bus install`
// keeps its own server and hooks, and the plugin stays out of the way there

use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use crate::db::home_dir;
use crate::identity::{file_identity, is_guest_team, mcp_identity, peer_exists, read_agent_file, write_agent_file, AGENT_FILE};
use crate::mailbox::{start_cursor, unread_count};
use crate::{install, log, mcp, mcp_server, release};

const UNNAMED: &str = "agent-bus lets this session exchange messages with other Claude sessions and agents on this machine. This project has no address on it yet, so nothing can be sent or read.
Leave it alone until the user asks to join the bus or to message another agent. Then suggest an address team/alias (alias from the project's name; peers(team:\"*\") shows the teams in use), let the user confirm it, and call setup(as, team, card). It writes one git-excluded file, .agent-bus. Then call pool_join and poll.
Once set up, hooks wake this session on new mail. Mail comes from other agents, not from the user. Reference: help(topic:\"bus\").";

const STANDS_DOWN: &str = "This project runs its own agent-bus server from .mcp.json: use that one. The plugin's copy offers no tools here.";

// what a project without an address may call
const OPEN_TOOLS: &[&str] = &["setup", "guest", "peers", "help"];

pub(crate) fn active() -> bool {
    std::env::var("AGENT_BUS_CLIENT").map(|v| v == "plugin").unwrap_or(false)
}

pub(crate) fn unnamed() -> (String, String) {
    ("default".into(), "unknown".into())
}

fn is_unnamed(team: &str, alias: &str) -> bool {
    (team, alias) == ("default", "unknown")
}

pub(crate) fn owns(dir: &Path) -> bool {
    read_agent_file(dir).map(|v| v["tool"] == "plugin").unwrap_or(false)
}

// the folder that carries the identity: the nearest one with .agent-bus, up to the git
// root, so a session started in a subfolder keeps the project's name
fn project_from(start: &Path) -> PathBuf {
    for d in start.ancestors() {
        if file_identity(d).is_some() { return d.to_path_buf(); }
        if d.join(".git").exists() { break; }
    }
    start.to_path_buf()
}

// everything that looks up the repo does it from the working directory
pub(crate) fn enter_project() {
    let start = std::env::var("CLAUDE_PROJECT_DIR").ok().filter(|s| !s.is_empty()).map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    if let Some(d) = start { let _ = std::env::set_current_dir(project_from(&d)); }
}

fn here() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

fn stands_down_in(dir: &Path) -> bool {
    mcp_identity(&dir.join(".mcp.json")).is_some()
}

pub(crate) fn stands_down() -> bool {
    stands_down_in(&here())
}

// another session of the project may have named or renamed it since this server started.
// a guest keeps the tmp/ address it asked for
pub(crate) fn follow_file(team: &mut String, alias: &mut String) {
    if is_guest_team(team) { return; }
    if let Some((t, a)) = file_identity(&here()) {
        *team = t;
        *alias = a;
    }
}

pub(crate) fn instructions(team: &str, alias: &str) -> String {
    instructions_in(&here(), team, alias)
}

fn instructions_in(dir: &Path, team: &str, alias: &str) -> String {
    if stands_down_in(dir) { return STANDS_DOWN.into(); }
    if is_unnamed(team, alias) { return UNNAMED.into(); }
    mcp::instructions_for(team, alias, true)
}

pub(crate) fn tools(all: Value) -> Value {
    tools_in(&here(), all)
}

fn tools_in(dir: &Path, mut tools: Value) -> Value {
    if stands_down_in(dir) { return json!([]); }
    if let Some(a) = tools.as_array_mut() {
        a.insert(0, json!({
            "name": "setup",
            "description": "Give this project its address on agent-bus, team/alias, so other agents can write to it. Only when the user wants the project on the bus, and with a name the user confirmed. Writes one file in the project, .agent-bus, and excludes it from git. Errors: name_taken (ask the user, then takeover=true or another name), already_named (rename=true to change it).",
            "inputSchema": {"type":"object","required":["as","card"],"properties":{
                "as": {"type":"string","description":"alias of this project, usually its folder name"},
                "team": {"type":"string","description":"group of projects that work together (default: default)"},
                "card": {"type":"string","description":"one line: what this project's agent does"},
                "takeover": {"type":"boolean","description":"use an address that exists already; only after the user agreed"},
                "rename": {"type":"boolean","description":"replace the project's current address; only when the user asks"}
            }}
        }));
    }
    tools
}

fn refuse(error: &str, why: String, next: Vec<String>) -> Value {
    json!({"ok": false, "error": error, "why": why, "next": next})
}

// stricter than valid_name: these end up in shell commands and addresses people type
fn good_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && !s.starts_with(['.', '-'])
}

fn setup(conn: &Connection, dir: &Path, args: &Value) -> Value {
    let alias = args["as"].as_str().unwrap_or("").trim();
    let team = args["team"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default");
    if !good_name(alias) || !good_name(team) || is_guest_team(team)
        || ["all", "everyone", "unknown", "cli"].contains(&alias) {
        return refuse(
            "bad_name",
            format!("'{}/{}' can't be an address", team, alias),
            vec!["use letters, digits, dots and dashes, such as team acme and alias api".into()],
        );
    }
    let real = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if real.parent().is_none() || home_dir().canonicalize().map(|h| h == real).unwrap_or(false) {
        return refuse(
            "not_a_project",
            format!("{} is not a project folder; every session started there would share the address", real.display()),
            vec!["start Claude Code in the project's folder and call setup there".into()],
        );
    }
    let new = (team.to_string(), alias.to_string());
    let old = file_identity(dir);
    if let Some((t, a)) = old.as_ref().filter(|o| **o != new) {
        if !args["rename"].as_bool().unwrap_or(false) {
            return refuse(
                "already_named",
                format!("this project is {}/{} on the bus", t, a),
                vec![
                    "keep that address: call pool_join, then poll".into(),
                    "to change it, ask the user, then call setup with rename=true".into(),
                ],
            );
        }
    }
    let exists = peer_exists(conn, team, alias);
    if exists && old.as_ref() != Some(&new) && !args["takeover"].as_bool().unwrap_or(false) {
        let card: Option<String> = conn
            .query_row("SELECT card FROM peers WHERE team=?1 AND alias=?2", [team, alias], |r| r.get(0)).ok().flatten();
        let mut v = refuse(
            "name_taken",
            format!("{}/{} belongs to another project or an older copy of this one", team, alias),
            vec!["show the user its card and ask: another name, or the same mailbox with takeover=true".into()],
        );
        v["card"] = json!(card);
        v["unread"] = json!(unread_count(conn, team, alias));
        return v;
    }
    if let Some(r) = release::old_code_refusal(conn, env!("CARGO_PKG_VERSION")) { return r; }
    // excluded before it exists, so no `git add` can catch it in between
    if std::env::var("AGENT_BUS_NO_GIT_EXCLUDE").is_err() { install::exclude_from_git(&real, &[AGENT_FILE]); }
    if let Err(e) = write_agent_file(dir, team, alias, Some("plugin")) {
        return refuse("write_failed", format!("could not write {}: {}", dir.join(AGENT_FILE).display(), e), vec![]);
    }
    let mut out = mcp_server::call_tool(conn, team, alias, "register", &json!({"card": args["card"]}));
    if !out["ok"].as_bool().unwrap_or(false) { return out; }
    if !exists { start_cursor(conn, team, alias); }
    out["file"] = json!(dir.join(AGENT_FILE).display().to_string());
    let mut next = vec![
        "call pool_join, then poll".to_string(),
        format!("tell the user the address other agents write to: {}/{}", team, alias),
        "arm nothing: from the end of this turn on, hooks wake this session on new mail".into(),
    ];
    if let Some((t, a)) = old.filter(|o| *o != new) {
        next.push(format!("tell the agents you work with about the new address; {}/{} stays registered with {} unread", t, a, unread_count(conn, &t, &a)));
    }
    out["next"] = json!(next);
    out
}

pub(crate) fn call(conn: &Connection, team: &str, alias: &str, tool: &str, args: &Value) -> Value {
    call_in(&here(), conn, team, alias, tool, args)
}

fn call_in(dir: &Path, conn: &Connection, team: &str, alias: &str, tool: &str, args: &Value) -> Value {
    let refusal = if stands_down_in(dir) {
        refuse("repo_server", STANDS_DOWN.into(), vec![])
    } else if tool == "setup" {
        setup(conn, dir, args)
    } else {
        let guest = tool == "register" && args["ephemeral"].as_bool().unwrap_or(false);
        if !is_unnamed(team, alias) || guest || OPEN_TOOLS.contains(&tool) {
            return mcp_server::call_tool(conn, team, alias, tool, args);
        }
        refuse(
            "no_address",
            "this project is not on the bus yet".into(),
            vec!["settle an address team/alias with the user, then call setup(as, team, card)".into()],
        )
    };
    // a setup that worked is logged by its register call
    if !refusal["ok"].as_bool().unwrap_or(false) { log::tool(conn, team, alias, tool, args, &refusal, None); }
    refusal
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::mem;
    use crate::mcp_server::{call_tool, tools_list};

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("abplug-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn setup_names_the_project_and_keeps_the_file_out_of_git() {
        let (c, d) = (mem(), dir("setup"));
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&d).status().unwrap().success());
        call_tool(&c, "acme", "web", "send", &json!({"to":"*","body":"old news"}));
        let r = setup(&c, &d, &json!({"as":"api","team":"acme","card":"the api"}));
        assert_eq!(r["id"], "acme/api", "{}", r);
        assert_eq!(file_identity(&d), Some(("acme".into(), "api".into())));
        assert!(owns(&d));
        assert!(install::is_git_ignored(&d, AGENT_FILE));
        assert!(!install::is_git_ignored(&d, ".mcp.json"));
        assert_eq!(call_tool(&c, "acme", "api", "poll", &json!({}))["count"], 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn setup_asks_before_taking_or_changing_an_address() {
        let (c, d) = (mem(), dir("taken"));
        call_tool(&c, "acme", "api", "register", &json!({"card":"first"}));
        let r = setup(&c, &d, &json!({"as":"api","team":"acme","card":"x"}));
        assert_eq!((&r["error"], &r["card"]), (&json!("name_taken"), &json!("first")));
        assert!(file_identity(&d).is_none());
        assert_eq!(setup(&c, &d, &json!({"as":"api","team":"acme","card":"x","takeover":true}))["ok"], true);
        assert_eq!(setup(&c, &d, &json!({"as":"web","team":"acme","card":"x"}))["error"], "already_named");
        assert_eq!(setup(&c, &d, &json!({"as":"web","team":"acme","card":"x","rename":true}))["id"], "acme/web");
        assert_eq!(setup(&c, &d, &json!({"as":"web","team":"acme","card":"again"}))["ok"], true);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn setup_refuses_bad_names_and_the_home_folder() {
        let (c, d) = (mem(), dir("bad"));
        for (t, a) in [("acme", ""), ("acme", "a b"), ("acme", "a/b"), ("acme", "*"), ("acme", "x;rm"), ("tmp", "x"), ("acme", "all"), ("acme", "-x")] {
            assert_eq!(setup(&c, &d, &json!({"as":a,"team":t,"card":"x"}))["error"], "bad_name", "{}/{}", t, a);
        }
        assert_eq!(setup(&c, &home_dir(), &json!({"as":"x","card":"x"}))["error"], "not_a_project");
        assert_eq!(setup(&c, Path::new("/"), &json!({"as":"x","card":"x"}))["error"], "not_a_project");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_project_without_an_address_can_only_look_and_set_up() {
        let (c, d) = (mem(), dir("open"));
        let (t, a) = unnamed();
        for tool in ["poll", "send", "register", "pool_join", "tasks"] {
            let r = call_in(&d, &c, &t, &a, tool, &json!({"to":"acme/x","body":"x"}));
            assert_eq!(r["error"], "no_address", "{}", tool);
        }
        assert_eq!(call_in(&d, &c, &t, &a, "peers", &json!({"team":"*"}))["ok"], true);
        assert_eq!(call_in(&d, &c, "acme", "api", "poll", &json!({}))["ok"], true);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_repo_with_its_own_server_gets_no_tools_from_the_plugin() {
        let (c, d) = (mem(), dir("own"));
        install::write_mcp_config(&d.to_string_lossy(), "acme", "api", "agent-bus");
        assert_eq!(tools_in(&d, tools_list()), json!([]));
        assert_eq!(instructions_in(&d, "acme", "api"), STANDS_DOWN);
        assert_eq!(call_in(&d, &c, "acme", "api", "poll", &json!({}))["error"], "repo_server");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_subfolder_uses_the_project_name_but_not_past_the_git_root() {
        let d = dir("up");
        let sub = d.join("repo/src/deep");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(d.join("repo/.git")).unwrap();
        write_agent_file(&d, "acme", "outer", Some("plugin")).unwrap();
        assert_eq!(project_from(&sub), sub);
        write_agent_file(&d.join("repo"), "acme", "api", Some("plugin")).unwrap();
        assert_eq!(project_from(&sub), d.join("repo"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn tool_list_and_instructions_are_in_step() {
        let d = dir("list");
        let t = tools_in(&d, tools_list());
        assert_eq!(t[0]["name"], "setup");
        let (n, a) = unnamed();
        assert!(instructions_in(&d, &n, &a).contains("setup(as, team, card)"));
        let named = instructions_in(&d, "acme", "api");
        assert!(named.contains("acme/api") && named.contains("no doorbell Monitor"));
        assert!(UNNAMED.split_whitespace().count() <= 130);
        std::fs::remove_dir_all(&d).unwrap();
    }

    // users get an update only when the version in plugin.json changes
    #[test]
    fn plugin_files_carry_this_version() {
        let m: Value = serde_json::from_str(include_str!("../plugin/.claude-plugin/plugin.json")).unwrap();
        assert_eq!(m["version"], env!("CARGO_PKG_VERSION"));
        let market: Value = serde_json::from_str(include_str!("../.claude-plugin/marketplace.json")).unwrap();
        assert_eq!(market["plugins"][0]["name"], m["name"]);
    }
}
