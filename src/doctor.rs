// doctor: checks (and with --repair fixes) the agent-bus wiring of a repo

use serde_json::{Value, json};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use crate::identity::{AGENT_FILE, GUEST_TEAM, discover_identity, file_identity, write_agent_file, is_agentbus_repo, mcp_identity, peer_exists, team_row_exists};
use crate::db::{db_path, now_ms, open_db};
use std::fs;
use crate::{hygiene, release, wake};
use crate::mailbox::unread_count;
use crate::install::{BLOCK_START, add_git_excludes, bootstrap_is_canonical, global_hook_present, is_git_ignored, is_git_tracked, refresh_bootstrap, session_hook_is_canonical, session_hook_polls, wire_session_hook, write_mcp_config};
use crate::cli::plural;

pub(crate) fn cli_doctor(flags: &HashMap<String, String>) {
    let cwd = std::env::current_dir().unwrap_or_default();
    // a global SessionStart hook runs `doctor --quiet` in EVERY repo; stay silent and
    // do nothing in projects that aren't agent-bus repos
    if flags.contains_key("quiet") && !is_agentbus_repo(&cwd) { return; }

    // a project named through the Claude Code plugin has no wiring of its own to check.
    // naming an identity asks for the full wiring, which takes over from the plugin
    if crate::plugin::owns(&cwd) && !flags.contains_key("team") {
        if !flags.contains_key("quiet") {
            let (t, a) = file_identity(&cwd).unwrap_or_default();
            println!("{}/{}: set up by the agent-bus plugin for Claude Code, nothing to check here", t, a);
        }
        return;
    }

    let mut checks: Vec<Value> = vec![];
    let mut all_ok = true;

    // 1. bus.db reachable
    let db = db_path();
    if db.exists() {
        checks.push(json!({"check":"bus.db","status":"ok","path":db.display().to_string()}));
    } else {
        checks.push(json!({"check":"bus.db","status":"warn","note":"not yet created — run 'agent-bus register'"}));
    }

    // 2. binary on PATH
    let on_path = std::process::Command::new("which")
        .arg("agent-bus")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if on_path {
        checks.push(json!({"check":"binary_on_path","status":"ok"}));
    } else {
        checks.push(json!({"check":"binary_on_path","status":"fail","note":"not on PATH — run 'task install' in the agent-bus checkout"}));
        all_ok = false;
    }

    // 3. .mcp.json in CWD
    let mcp = cwd.join(".mcp.json");
    let mcp_has_bus = mcp.exists()
        && fs::read_to_string(&mcp).unwrap_or_default().contains("agent-bus");
    if mcp_has_bus {
        checks.push(json!({"check":".mcp.json","status":"ok","path":mcp.display().to_string()}));
    } else if mcp.exists() {
        checks.push(json!({"check":".mcp.json","status":"warn","note":"exists but agent-bus not configured — run 'agent-bus install'"}));
    } else {
        checks.push(json!({"check":".mcp.json","status":"warn","note":"not found in CWD — run 'agent-bus install'"}));
    }

    // 3b. config drift — the SessionStart hook passes the EXPECTED identity via
    // --team/--as. If the local .mcp.json is missing or pins a different identity,
    // the MCP server silently falls back to a parent-scope config (this is exactly
    // how a session mis-registered as the parent identity after .mcp.json vanished).
    // expected identity: explicit flags win, then durable per-repo evidence. A local
    // MCP identity can rebuild missing hooks and bootstrap files when no other copy remains.
    let expected = flags.get("team").cloned().zip(flags.get("as").cloned())
        .or_else(|| file_identity(&cwd))
        .or_else(|| discover_identity(&cwd))
        .or_else(|| mcp_identity(&mcp));
    // .agent-bus is the source of truth; every copy below is repaired from it
    if let Some((et, ea)) = expected.as_ref() {
        let have = file_identity(&cwd);
        if have.as_ref().map(|(t, a)| t == et && a == ea).unwrap_or(false) {
            checks.push(json!({"check":"agent_file","status":"ok","note":format!("{}/{}", et, ea)}));
        } else if flags.contains_key("repair") {
            match write_agent_file(&cwd, et, ea, None) {
                Ok(_) => {
                    if let Ok(canon) = cwd.canonicalize() { add_git_excludes(&canon); }
                    if let Some((ot, oa)) = have.as_ref() {
                        let by = if flags.contains_key("team") { format!("agent-bus doctor --team {} --as {} --repair", et, ea) }
                                 else { "agent-bus doctor --repair".to_string() };
                        let _ = crate::events::push(&cwd, crate::events::rename_event(ot, oa, et, ea, &by));
                    }
                    checks.push(json!({"check":"agent_file","status":"warn",
                        "note":format!("wrote {} -> {}/{}", AGENT_FILE, et, ea)}));
                }
                Err(e) => {
                    all_ok = false;
                    checks.push(json!({"check":"agent_file","status":"fail",
                        "note":format!("could not write {}: {}", AGENT_FILE, e)}));
                }
            }
        } else {
            let note = match have {
                Some((t, a)) => format!("{} says {}/{} but should be {}/{}: run 'agent-bus doctor --team {} --as {} --repair'", AGENT_FILE, t, a, et, ea, et, ea),
                None => format!("no {} yet (it holds this folder's identity): run 'agent-bus doctor --repair'", AGENT_FILE),
            };
            checks.push(json!({"check":"agent_file","status":"warn","note":note}));
        }
    }
    // pending events reach the agent here: the SessionStart hook prints --quiet warnings
    let pending = crate::events::pending(&cwd).len();
    if pending > 0 {
        checks.push(json!({"check":"events","status":"warn",
            "note":format!("{} pending event{} from agent-bus: run 'agent-bus events' and handle {} before other work",
                pending, if pending == 1 { "" } else { "s" }, if pending == 1 { "it" } else { "them" })}));
    }
    if let Some((et, ea)) = expected.as_ref() {
        let actual = mcp_identity(&mcp);
        let matches = actual.as_ref().map(|(t, a)| t == et && a == ea).unwrap_or(false);
        if matches {
            checks.push(json!({"check":"config","status":"ok","note":format!("{}/{}", et, ea)}));
        } else if flags.contains_key("repair") {
            let exe = release::installed_exe();
            write_mcp_config(&cwd.to_string_lossy(), et, ea, &exe);
            if let Ok(canon) = cwd.canonicalize() { add_git_excludes(&canon); }
            checks.push(json!({"check":"config","status":"warn",
                "note":format!("recreated .mcp.json -> {}/{} — restart the session to bind it (current MCP connection still on the old identity)", et, ea)}));
        } else {
            let was = actual.map(|(t, a)| format!("{}/{}", t, a)).unwrap_or_else(|| "missing".into());
            checks.push(json!({"check":"config","status":"warn",
                "note":format!("local .mcp.json is {} but should be {}/{} — MCP falls back to a parent identity. run 'agent-bus doctor --team {} --as {} --repair' then restart", was, et, ea, et, ea)}));
        }
    }

    // 3c. is the wipe-proof global drift hook installed? (info-level, hidden by --quiet)
    if is_agentbus_repo(&cwd) {
        if global_hook_present() {
            checks.push(json!({"check":"global_hook","status":"ok"}));
        } else {
            checks.push(json!({"check":"global_hook","status":"info",
                "note":"no global drift hook — run 'agent-bus install-hook' to catch config drift even if this repo's .claude/ is wiped"}));
        }
    }

    // 4. MCP auto-approved
    let settings = cwd.join(".claude").join("settings.local.json");
    let approved = settings.exists()
        && fs::read_to_string(&settings).unwrap_or_default().contains("agent-bus");
    checks.push(json!({
        "check":  "mcp_auto_approved",
        "status": if approved { "ok" } else { "warn" },
        "note":   if approved { "" } else { "run 'agent-bus install' to auto-approve" }
    }));

    // shell-hook polling writes receipts before the interactive agent handles the mail
    if let Some((et, ea)) = expected.as_ref() {
        if session_hook_is_canonical(&settings, et, ea) {
            checks.push(json!({"check":"session_hook","status":"ok"}));
        } else if flags.contains_key("repair") {
            let had_poll = session_hook_polls(&settings);
            wire_session_hook(&cwd.to_string_lossy(), et, ea);
            checks.push(json!({"check":"session_hook","status":"warn",
                "note":if had_poll {
                    "removed startup polling; backlog now drains through the interactive MCP poll"
                } else {
                    "installed the canonical SessionStart doctor + doorbell check"
                }}));
        } else {
            let note = if session_hook_polls(&settings) {
                "SessionStart polls and marks mail read before the agent acts — run 'agent-bus doctor --repair'"
            } else {
                "SessionStart hook is missing or stale — run 'agent-bus doctor --repair'"
            };
            checks.push(json!({"check":"session_hook","status":"warn","note":note}));
        }

        // opt-in per repo (agent-bus wake on): absent is info, never repaired into place
        match wake::wired(&cwd, et, ea) {
            wake::Wired::Yes => checks.push(json!({"check":"wake_hook","status":"ok"})),
            wake::Wired::No => checks.push(json!({"check":"wake_hook","status":"info",
                "note":"off: sessions re-arm Monitor doorbells. 'agent-bus wake on' wakes them through hooks instead (docs/wake.md)"})),
            wake::Wired::Stale if flags.contains_key("repair") => {
                let ok = wake::set_hooks(&cwd, et, ea, true).is_ok();
                checks.push(json!({"check":"wake_hook","status":"warn",
                    "note":if ok { "rewired the wait hooks for this identity" } else { "could not rewrite .claude/settings.local.json" }}));
            }
            wake::Wired::Stale => checks.push(json!({"check":"wake_hook","status":"warn",
                "note":"wait hooks are stale (other identity or missing event), run 'agent-bus doctor --repair'"})),
        }

        if bootstrap_is_canonical(&cwd, et, ea) {
            checks.push(json!({"check":"bootstrap","status":"ok"}));
        } else if flags.contains_key("repair") {
            match refresh_bootstrap(&cwd, et, ea) {
                Ok(_) => checks.push(json!({"check":"bootstrap","status":"warn",
                    "note":"updated the agent-bus block in CLAUDE.local.md (restart running sessions to load it)"})),
                Err(e) => {
                    all_ok = false;
                    checks.push(json!({"check":"bootstrap","status":"fail",
                        "note":format!("could not update CLAUDE.local.md: {}", e)}));
                }
            }
        } else {
            checks.push(json!({"check":"bootstrap","status":"warn",
                "note":"CLAUDE.local.md is missing or stale — run 'agent-bus doctor --repair'"}));
        }
    }

    // 4b. agent-bus artifacts must stay local — never pushed to a remote
    let mut leaks: Vec<String> = vec![];
    for art in ["CLAUDE.local.md", ".mcp.json", AGENT_FILE] {
        if !cwd.join(art).exists() { continue; }
        if is_git_tracked(&cwd, art) {
            leaks.push(format!("{} is tracked by git (will be pushed) — should be local-only", art));
        } else if !is_git_ignored(&cwd, art) {
            leaks.push(format!("{} is neither tracked nor excluded — add it to .git/info/exclude", art));
        }
    }
    // the bootstrap block must not sit in a tracked CLAUDE.md
    let cm = cwd.join("CLAUDE.md");
    if cm.exists() && is_git_tracked(&cwd, "CLAUDE.md")
        && fs::read_to_string(&cm).unwrap_or_default().contains(BLOCK_START) {
        leaks.push("CLAUDE.md is tracked and still holds the agent-bus bootstrap block — run 'agent-bus install' to migrate it".into());
    }
    if leaks.is_empty() {
        checks.push(json!({"check":"artifacts_local","status":"ok"}));
    } else {
        checks.push(json!({"check":"artifacts_local","status":"warn","note":leaks.join("; ")}));
    }

    // 5. peer staleness + open tasks (only if db exists)
    if db.exists() {
        let conn = open_db();
        // idle peers are normal; only ones with mail waiting need someone. the
        // SessionStart hook (--quiet) skips this, it can't act on other repos
        if !flags.contains_key("quiet") {
            checks.push(peers_active_check(&conn, now_ms()));
        }

        // running serve/doorbell processes, then the write floor
        checks.extend(release::doctor_checks(
            &conn,
            env!("CARGO_PKG_VERSION"),
            release::pid_alive,
            flags.contains_key("repair"),
        ));
        let floor = release::min_version_check(&conn, env!("CARGO_PKG_VERSION"));
        if floor["status"] == "fail" { all_ok = false; }
        checks.push(floor);

        // fm.task_id must be qualified — bare `task_id` is ambiguous against agg and
        // the resulting SQL error used to be swallowed, always reporting 0 open
        let open: rusqlite::Result<i64> = conn.query_row(
            &format!(
                "SELECT COUNT(DISTINCT fm.task_id) FROM messages fm \
                 INNER JOIN (SELECT task_id, MAX(id) last_id FROM messages GROUP BY task_id) agg ON fm.id=agg.last_id \
                 WHERE fm.state NOT IN ({})",
                hygiene::not_open_sql()
            ),
            [],
            |r| r.get(0),
        );
        match open {
            Ok(n)  => checks.push(json!({"check":"open_tasks","status":"ok","count":n})),
            Err(e) => {
                checks.push(json!({"check":"open_tasks","status":"fail","note":e.to_string()}));
                all_ok = false;
            }
        }

        // 6. is this repo's configured identity still in sync with the bus?
        // env wins (running as the MCP server); else read cwd/.mcp.json
        let identity = std::env::var("AGENT_BUS_TEAM").ok()
            .zip(std::env::var("AGENT_BUS_ALIAS").ok())
            .or_else(|| mcp_identity(&mcp));
        if let Some((t, a)) = identity {
            if !team_row_exists(&conn, &t) {
                checks.push(json!({"check":"identity","status":"warn",
                    "note":format!("{}/{} — team '{}' is not on the bus; a restart recreates it. finish the migration or update this repo's config", t, a, t)}));
            } else if !peer_exists(&conn, &t, &a) {
                checks.push(json!({"check":"identity","status":"warn",
                    "note":format!("{}/{} — configured but not registered yet (registers on next session start)", t, a)}));
            } else {
                checks.push(json!({"check":"identity","status":"ok","note":format!("{}/{}", t, a)}));
            }
        }
    }

    let v = json!({"ok": all_ok, "checks": checks});
    if flags.contains_key("json") { println!("{}", v); return; }

    // --quiet: print only non-ok checks; stay completely silent when healthy
    // (used by the SessionStart hook so a clean start adds no noise)
    let quiet = flags.contains_key("quiet");
    let shown: Vec<&Value> = if quiet {
        // only actionable problems in the session-start context; hide ok + info
        checks.iter().filter(|c| matches!(c["status"].as_str(), Some("warn") | Some("fail"))).collect()
    } else {
        checks.iter().collect()
    };
    if quiet && shown.is_empty() {
        if !all_ok { std::process::exit(1); }
        return;
    }

    let warns = checks.iter().filter(|c| c["status"] == "warn").count();
    let headline = if !all_ok        { "issues found".to_string() }
                   else if warns > 0 { format!("{} warning{}", warns, plural(warns)) }
                   else              { "all checks passed".to_string() };
    if quiet { println!("● agent-bus doctor — {}\n", headline); }
    else     { println!("● doctor — {}\n", headline); }
    let w = shown.iter().filter_map(|c| c["check"].as_str()).map(|s| s.chars().count()).max().unwrap_or(0);
    for c in &shown {
        let sym = match c["status"].as_str().unwrap_or("") {
            "ok"   => "✓",
            "warn" => "!",
            "info" => "·",
            _      => "✗",
        };
        // surface whichever detail this check carries
        let detail = c["note"].as_str().map(String::from)
            .filter(|s| !s.is_empty())
            .or_else(|| c["path"].as_str().map(String::from))
            .or_else(|| c["count"].as_i64().map(|n| format!("{} open", n)))
            .unwrap_or_default();
        let stale = c["stale_1h"].as_array().or_else(|| c["procs"].as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();

        let mut line = format!("  {} {:<w$}", sym, c["check"].as_str().unwrap_or("?"), w = w);
        if !detail.is_empty() { line.push_str(&format!("  {}", detail)); }
        if !stale.is_empty()  { line.push_str(&format!(": {}", stale)); }
        println!("{}", line.trim_end());
    }
    if !all_ok { std::process::exit(1); }
}

// durable peers not seen for an hour that still have unread mail
fn peers_active_check(conn: &Connection, now: i64) -> Value {
    let ids: Vec<(String, String)> = conn
        .prepare("SELECT team, alias FROM peers WHERE last_seen < ?1 AND team != ?2 AND IFNULL(ephemeral,0)=0 ORDER BY team, alias")
        .and_then(|mut st| {
            st.query_map(params![now - 3_600_000, GUEST_TEAM], |r| Ok((r.get(0)?, r.get(1)?)))
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let waiting: Vec<String> = ids.iter()
        .filter_map(|(t, a)| {
            let n = unread_count(conn, t, a);
            (n > 0).then(|| format!("{}/{} ({} unread)", t, a, n))
        })
        .collect();
    if waiting.is_empty() {
        json!({"check":"peers_active","status":"ok"})
    } else {
        json!({"check":"peers_active","status":"warn","stale_1h":waiting,"note":"idle for 1h with mail waiting"})
    }
}
