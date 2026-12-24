// who is who: peers, teams, guests, the registry tools, and how a process or a shell
// finds its team/alias

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use crate::db::{flag_path, now_ms, short_id};
use std::fs;
use std::path::Path;
use std::collections::HashMap;
use crate::mailbox::unread_count;
use crate::install::{BLOCK_END, BLOCK_START};

pub(crate) fn team_env() -> String {
    std::env::var("AGENT_BUS_TEAM").unwrap_or_else(|_| "default".into())
}

pub(crate) fn alias_env() -> String {
    std::env::var("AGENT_BUS_ALIAS").unwrap_or_else(|_| "unknown".into())
}

pub(crate) const GUEST_TEAM: &str = "tmp";

const DEFAULT_GUEST_TTL_HOURS: i64 = 4;

const MAX_GUEST_TTL_HOURS: i64 = 168; // 7d

pub(crate) fn is_guest_team(team: &str) -> bool {
    team == GUEST_TEAM
}

// boot identities allowed to mint a guest mailbox (no durable project identity)
pub(crate) fn is_claimable_boot_identity(team: &str, alias: &str) -> bool {
    if is_guest_team(team) {
        return true; // already a guest — refresh / re-claim ok
    }
    matches!(
        (team, alias),
        ("default", "unknown") | ("default", "cli") | ("", _) | (_, "")
    )
}

pub(crate) fn peer_is_ephemeral(conn: &Connection, team: &str, alias: &str) -> bool {
    // only true for a row that exists; missing peers are not "ephemeral recipients"
    conn.query_row(
        "SELECT ephemeral FROM peers WHERE team=?1 AND alias=?2",
        params![team, alias],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .map(|v| v != 0)
    .unwrap_or(false)
}

fn sanitize_guest_alias(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() || s == "cli" || s == "unknown" {
        String::new()
    } else {
        s.chars().take(48).collect()
    }
}

fn mint_guest_alias(conn: &Connection, suggest: Option<&str>) -> String {
    if let Some(raw) = suggest {
        let base = sanitize_guest_alias(raw);
        if !base.is_empty() {
            if !peer_exists(conn, GUEST_TEAM, &base) {
                return base;
            }
            // live guest with this name: reclaim / refresh the same mailbox
            if peer_is_ephemeral(conn, GUEST_TEAM, &base) {
                return base;
            }
            for n in 2..1000 {
                let cand = format!("{}-{}", base, n);
                if !peer_exists(conn, GUEST_TEAM, &cand) {
                    return cand;
                }
            }
        }
    }
    // server-assigned; short_id is 8 hex chars
    for _ in 0..32 {
        let cand = format!("g-{}", short_id());
        if !peer_exists(conn, GUEST_TEAM, &cand) {
            return cand;
        }
    }
    format!("g-{}", now_ms())
}

// drop expired guest peers + their cursors; leave message history alone
pub(crate) fn expire_guests(conn: &Connection) -> rusqlite::Result<u64> {
    let now = now_ms();
    let expired: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT team, alias FROM peers              WHERE ephemeral != 0 AND expires_at IS NOT NULL AND expires_at < ?1",
        )?;
        let rows = stmt
            .query_map(params![now], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        rows
    };
    let mut n = 0u64;
    for (t, a) in expired {
        n += conn.execute(
            "DELETE FROM peers WHERE team=?1 AND alias=?2",
            params![t, a],
        )? as u64;
        let _ = conn.execute(
            "DELETE FROM cursors WHERE team=?1 AND alias=?2",
            params![t, a],
        );
        // clear flag file if present
        let fp = flag_path(&t, &a);
        let _ = fs::remove_file(fp);
    }
    Ok(n)
}

fn guest_doorbell_cmd(alias: &str) -> String {
    format!("agent-bus doorbell --team {} --as {}", GUEST_TEAM, alias)
}

// claim an ephemeral tmp/<alias> mailbox. rebinds only via MCP serve after ok.
// refuse when the process already has a durable boot identity.
pub(crate) fn tool_guest(
    conn: &Connection,
    boot_team: &str,
    boot_alias: &str,
    args: &Value,
) -> rusqlite::Result<Value> {
    let _ = expire_guests(conn);

    if !is_claimable_boot_identity(boot_team, boot_alias) {
        return Ok(json!({
            "ok": false,
            "error": format!(
                "guest claim refused: boot identity '{}/{}' is durable — refuse to rebind a project mailbox to tmp/",
                boot_team, boot_alias
            ),
            "boot": format!("{}/{}", boot_team, boot_alias),
        }));
    }

    let ttl_hours = args["ttl"]
        .as_i64()
        .or_else(|| args["ttl_hours"].as_i64())
        .unwrap_or(DEFAULT_GUEST_TTL_HOURS)
        .clamp(1, MAX_GUEST_TTL_HOURS);
    let expires_at = now_ms() + ttl_hours * 3_600_000;

    let suggest = args["as"]
        .as_str()
        .or_else(|| args["alias"].as_str())
        .filter(|s| !s.is_empty());

    // refresh path: already on a live guest identity in this process and no new suggestion
    let alias = if is_guest_team(boot_team)
        && !boot_alias.is_empty()
        && peer_exists(conn, boot_team, boot_alias)
        && suggest.is_none()
    {
        boot_alias.to_string()
    } else {
        mint_guest_alias(conn, suggest)
    };

    let card = args["card"].as_str().unwrap_or("ephemeral session; do not rely on long presence");
    ensure_team(conn, GUEST_TEAM)?;
    conn.execute(
        "INSERT INTO peers(team, alias, card, last_seen, ephemeral, expires_at)          VALUES(?1, ?2, ?3, ?4, 1, ?5)          ON CONFLICT(team, alias) DO UPDATE SET            card=COALESCE(?3, peers.card), last_seen=?4, ephemeral=1, expires_at=?5",
        params![GUEST_TEAM, alias, card, now_ms(), expires_at],
    )?;

    Ok(json!({
        "ok": true,
        "ephemeral": true,
        "team": GUEST_TEAM,
        "alias": alias,
        "id": format!("{}/{}", GUEST_TEAM, alias),
        "expires_at": expires_at,
        "ttl_hours": ttl_hours,
        "doorbell": guest_doorbell_cmd(&alias),
        "exports": format!("export AGENT_BUS_TEAM={} AGENT_BUS_ALIAS={}", GUEST_TEAM, alias),
        "note": "claim first, then poll, then arm the doorbell command above; guests must address durable peers as team/alias",
    }))
}

// touch presence only — never create the peer. inserting here conjured card-less ghost
// peers from a single poll, which made uninstalled identities look registered and
// defeated the recipient check in send()
pub(crate) fn mark_seen(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE peers SET last_seen=?3 WHERE team=?1 AND alias=?2",
        params![team, alias, now_ms()],
    )?;
    Ok(())
}

// ---------------------------------------------------------------- tools
pub(crate) fn tool_register(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let card = args["card"].as_str();
    ensure_team(conn, team)?; // registering into a new team creates it
    conn.execute(
        "INSERT INTO peers(team, alias, card, last_seen) VALUES(?1, ?2, ?3, ?4) \
         ON CONFLICT(team, alias) DO UPDATE SET card=COALESCE(?3, peers.card), last_seen=?4",
        params![team, alias, card, now_ms()],
    )?;
    Ok(json!({"ok": true, "team": team, "alias": alias, "id": format!("{}/{}", team, alias)}))
}

// ---------------------------------------------------------------- .agent-bus
// the folder's identity lives in one file agent-bus owns. .mcp.json env, the hooks'
// --team/--as and older bootstrap blocks are copies derived from it, kept so older
// binaries and running sessions still resolve the same name
pub(crate) const AGENT_FILE: &str = ".agent-bus";
const AGENT_FILE_NOTE: &str = "agent-bus identity for this folder. Change it with `agent-bus doctor --team T --as A --repair`, not by hand";

pub(crate) fn read_agent_file(dir: &Path) -> Option<Value> {
    let v: Value = serde_json::from_str(&fs::read_to_string(dir.join(AGENT_FILE)).ok()?).ok()?;
    v.is_object().then_some(v)
}

// temp file + rename, so a reader never sees half a file
pub(crate) fn write_json_atomic(path: &Path, v: &Value) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, serde_json::to_string_pretty(v).unwrap() + "\n")?;
    fs::rename(&tmp, path)
}

pub(crate) fn file_identity(dir: &Path) -> Option<(String, String)> {
    let v = read_agent_file(dir)?;
    let (t, a) = (v["team"].as_str()?, v["alias"].as_str()?);
    if !valid_name(t) || !valid_name(a) { return None; }
    Some((t.to_string(), a.to_string()))
}

// writes team/alias (and tool on first write), keeping any other keys; true if changed
pub(crate) fn write_agent_file(dir: &Path, team: &str, alias: &str, tool: Option<&str>) -> std::io::Result<bool> {
    let path = dir.join(AGENT_FILE);
    let old = fs::read_to_string(&path).unwrap_or_default();
    let mut v: Value = serde_json::from_str(&old).unwrap_or(json!({}));
    if !v.is_object() { v = json!({}); }
    v["_"] = json!(AGENT_FILE_NOTE);
    v["version"] = json!(1);
    v["team"] = json!(team);
    v["alias"] = json!(alias);
    if let Some(t) = tool { v["tool"] = json!(t); }
    else if v.get("tool").is_none() { v["tool"] = json!("claude"); }
    let next = serde_json::to_string_pretty(&v).unwrap() + "\n";
    if next == old { return Ok(false); }
    write_json_atomic(&path, &v)?;
    Ok(true)
}

// the identity a repo's .mcp.json configures the agent-bus server to run as
pub(crate) fn mcp_identity(mcp_path: &Path) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(&fs::read_to_string(mcp_path).ok()?).ok()?;
    let env = &v["mcpServers"]["agent-bus"]["env"];
    Some((env["AGENT_BUS_TEAM"].as_str()?.to_string(),
          env["AGENT_BUS_ALIAS"].as_str()?.to_string()))
}

fn value_after(tokens: &[&str], flag: &str) -> Option<String> {
    tokens.iter().position(|t| *t == flag)
        .and_then(|i| tokens.get(i + 1))
        .map(|v| v.trim_matches(|c| c == '"' || c == '\'' || c == ';').to_string())
}

// pull --team/--as out of the agent-bus SessionStart hook command, if present.
// parse the JSON and read the command string — never whitespace-split the raw file,
// or the next token picks up JSON punctuation (e.g. `agent-bus-repo",`).
fn identity_from_settings(cwd: &Path) -> Option<(String, String)> {
    let s = fs::read_to_string(cwd.join(".claude/settings.local.json")).ok()?;
    let v: Value = serde_json::from_str(&s).ok()?;
    for e in v["hooks"]["SessionStart"].as_array()? {
        for h in e["hooks"].as_array().into_iter().flatten() {
            let cmd = h["command"].as_str().unwrap_or("");
            if !cmd.contains("agent-bus") { continue; }
            let toks: Vec<&str> = cmd.split_whitespace().collect();
            if let (Some(t), Some(a)) = (value_after(&toks, "--team"), value_after(&toks, "--as")) {
                return Some((t, a));
            }
        }
    }
    None
}

fn identity_from_bootstrap(cwd: &Path) -> Option<(String, String)> {
    let file = fs::read_to_string(cwd.join("CLAUDE.local.md")).ok()?;
    // only inside our managed block, so a user note mentioning an identity cannot win.
    // current blocks name no identity (it lives in .agent-bus): they give None
    let s = match file.find(BLOCK_START) {
        Some(b) => {
            let rest = &file[b..];
            &rest[..rest.find(BLOCK_END).unwrap_or(rest.len())]
        }
        None => file.as_str(),
    };
    let i = s.find("identity `")?;
    let rest = &s[i + "identity `".len()..];
    let end = rest.find('`')?;
    let (t, a) = rest[..end].split_once('/')?;
    Some((t.to_string(), a.to_string()))
}

// the EXPECTED identity, recovered from durable per-repo evidence when .mcp.json is
// gone: the SessionStart hook's --team/--as, else the CLAUDE.local.md bootstrap line
pub(crate) fn discover_identity(cwd: &Path) -> Option<(String, String)> {
    identity_from_settings(cwd).or_else(|| identity_from_bootstrap(cwd))
}

// is this dir actually an agent-bus repo? judged by real config (an agent-bus
// .mcp.json entry, or a recoverable identity), NOT a stray "agent-bus" substring —
// so a global `doctor --quiet` stays silent in unrelated projects (e.g. a home dir
// whose settings just allow the agent-bus MCP tools)
pub(crate) fn is_agentbus_repo(cwd: &Path) -> bool {
    file_identity(cwd).is_some() || mcp_identity(&cwd.join(".mcp.json")).is_some() || discover_identity(cwd).is_some()
}

pub(crate) fn tool_unregister(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let target_team  = args["team"].as_str().unwrap_or(team);
    let target_alias = args["alias"].as_str()
        .or_else(|| args["as"].as_str())
        .unwrap_or(alias);
    let n = conn.execute(
        "DELETE FROM peers WHERE team=?1 AND alias=?2",
        params![target_team, target_alias],
    )?;
    crate::pair::drop_pairs(conn, target_team, target_alias)?;
    Ok(json!({"ok": true, "removed": n > 0, "id": format!("{}/{}", target_team, target_alias)}))
}

pub(crate) fn tool_peers(conn: &Connection, my_team: &str, args: &Value) -> rusqlite::Result<Value> {
    let filter     = args["team"].as_str().unwrap_or(my_team);
    let show_unread = args["unread"].as_bool().unwrap_or(false);

    let (sql, p): (&str, Vec<String>) = if filter == "*" {
        ("SELECT team, alias, card, last_seen FROM peers ORDER BY team, alias", vec![])
    } else {
        (
            "SELECT team, alias, card, last_seen FROM peers WHERE team=?1 ORDER BY alias",
            vec![filter.to_string()],
        )
    };
    let mut stmt = conn.prepare(sql)?;
    let peer_data: Vec<(String, String, Option<String>, i64)> = stmt
        .query_map(rusqlite::params_from_iter(p.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt); // release conn borrow before using conn in closure

    let peers: Vec<Value> = peer_data
        .into_iter()
        .map(|(t, a, card, ls)| {
            let mut obj = json!({
                "id":        format!("{}/{}", t, a),
                "team":      t.clone(),
                "alias":     a.clone(),
                "card":      card,
                "last_seen": ls,
            });
            if is_guest_team(&t) || peer_is_ephemeral(conn, &t, &a) {
                obj["ephemeral"] = json!(true);
            }
            if show_unread {
                // mirror the flag/poll watermark, not receipts (see unread_count)
                obj["unread"] = json!(unread_count(conn, &t, &a));
            }
            obj
        })
        .collect();

    Ok(json!({"ok": true, "scope": filter, "peers": peers}))
}

// ---------------------------------------------------------------- registry helpers
// teams live in their own table, so a team with zero agents still lists (count 0)
pub(crate) fn list_teams(conn: &Connection) -> Vec<(String, i64)> {
    let mut stmt = match conn.prepare(
        "SELECT t.name, COUNT(p.alias) FROM teams t \
         LEFT JOIN peers p ON p.team = t.name \
         GROUP BY t.name ORDER BY t.name",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

pub(crate) fn peer_exists(conn: &Connection, team: &str, alias: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM peers WHERE team=?1 AND alias=?2",
        params![team, alias],
        |_| Ok(()),
    )
    .optional()
    .map(|o| o.is_some())
    .unwrap_or(false)
}

pub(crate) fn all_peer_ids(conn: &Connection) -> Vec<String> {
    let mut stmt = match conn.prepare("SELECT team || '/' || alias FROM peers ORDER BY team, alias") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map([], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

pub(crate) fn peer_ids_for_alias(conn: &Connection, alias: &str) -> Vec<String> {
    let mut stmt = match conn.prepare(
        "SELECT team || '/' || alias FROM peers WHERE alias=?1 ORDER BY team",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(params![alias], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

pub(crate) fn ensure_team(conn: &Connection, name: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO teams(name, created_at) VALUES(?1, ?2)",
        params![name, now_ms()],
    )?;
    Ok(())
}

pub(crate) fn team_row_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row("SELECT 1 FROM teams WHERE name=?1", params![name], |_| Ok(()))
        .optional().map(|o| o.is_some()).unwrap_or(false)
}

// team CRUD: create/read(=peers,teams)/update(rename)/delete
pub(crate) fn tool_create_team(conn: &Connection, name: &str) -> rusqlite::Result<Value> {
    if !valid_name(name) {
        return Ok(json!({"ok": false, "error": "team name must be non-empty, no spaces or '/'"}));
    }
    if team_row_exists(conn, name) {
        return Ok(json!({"ok": false, "error": format!("team '{}' already exists", name)}));
    }
    ensure_team(conn, name)?;
    Ok(json!({"ok": true, "created": true, "team": name}))
}

pub(crate) fn tool_delete_team(conn: &Connection, name: &str, force: bool) -> rusqlite::Result<Value> {
    if !team_row_exists(conn, name) {
        return Ok(json!({"ok": false, "error": format!("no such team '{}'", name)}));
    }
    let members = list_aliases(conn, name);
    if !members.is_empty() && !force {
        return Ok(json!({
            "ok": false, "needs_force": true, "team": name, "agents": members,
            "error": format!("team '{}' has {} agent(s) — re-run with --force to remove them too", name, members.len())
        }));
    }
    // message history is an append-only log; leave it, but drop live state
    conn.execute("DELETE FROM peers   WHERE team=?1", params![name])?;
    conn.execute("DELETE FROM cursors WHERE team=?1", params![name])?;
    conn.execute("DELETE FROM teams   WHERE name=?1", params![name])?;
    Ok(json!({"ok": true, "deleted": true, "team": name, "removed_agents": members.len()}))
}

pub(crate) fn tool_rename_team(conn: &Connection, from: &str, to: &str) -> rusqlite::Result<Value> {
    if !team_row_exists(conn, from) {
        return Ok(json!({"ok": false, "error": format!("no such team '{}'", from)}));
    }
    if !valid_name(to) {
        return Ok(json!({"ok": false, "error": "new team name must be non-empty, no spaces or '/'"}));
    }
    if team_row_exists(conn, to) {
        return Ok(json!({"ok": false, "error": format!("team '{}' already exists", to)}));
    }
    // cascade the rename across every table that stores a team, atomically. exact
    // matches only — '*' broadcasts and other teams are untouched
    let tx = conn.unchecked_transaction()?;
    tx.execute("UPDATE teams    SET name=?2           WHERE name=?1",           params![from, to])?;
    let n = tx.execute("UPDATE peers SET team=?2      WHERE team=?1",           params![from, to])?;
    tx.execute("UPDATE cursors  SET team=?2           WHERE team=?1",           params![from, to])?;
    tx.execute("UPDATE messages SET sender_team=?2    WHERE sender_team=?1",    params![from, to])?;
    tx.execute("UPDATE messages SET recipient_team=?2 WHERE recipient_team=?1", params![from, to])?;
    tx.execute("UPDATE receipts SET reader_team=?2    WHERE reader_team=?1",    params![from, to])?;
    tx.execute("UPDATE pairs SET chat_team=?2         WHERE chat_team=?1",      params![from, to])?;
    tx.execute("UPDATE pairs SET agent_team=?2        WHERE agent_team=?1",     params![from, to])?;
    tx.commit()?;
    Ok(json!({"ok": true, "renamed": true, "from": from, "to": to, "agents": n}))
}

pub(crate) fn list_aliases(conn: &Connection, team: &str) -> Vec<String> {
    let mut stmt = match conn.prepare("SELECT alias FROM peers WHERE team=?1 ORDER BY alias") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(params![team], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- CLI client
// bare CLI (no --team/--as, no env) still has to find the repo's identity: MCP tools
// get env from .mcp.json at spawn time, but `agent-bus whoami` / poll / send from a shell
// do not. fall through to cwd evidence so a shell in the repo is not silently default/cli.
pub(crate) fn cwd_identity() -> Option<(String, String)> {
    let cwd = std::env::current_dir().ok()?;
    file_identity(&cwd)
        .or_else(|| mcp_identity(&cwd.join(".mcp.json")))
        .or_else(|| discover_identity(&cwd))
}

pub(crate) fn cli_team(flags: &HashMap<String, String>) -> String {
    if let Some(t) = flags.get("team") { return t.clone(); }
    if let Ok(t) = std::env::var("AGENT_BUS_TEAM") { return t; }
    if let Some((t, _)) = cwd_identity() { return t; }
    "default".into()
}

pub(crate) fn cli_alias(flags: &HashMap<String, String>) -> String {
    if let Some(a) = flags.get("as").or_else(|| flags.get("alias")) { return a.clone(); }
    if let Ok(a) = std::env::var("AGENT_BUS_ALIAS") { return a; }
    if let Some((_, a)) = cwd_identity() { return a; }
    "cli".into()
}

pub(crate) fn cli_identity_sources(flags: &HashMap<String, String>) -> (&'static str, &'static str) {
    let team_src = if flags.contains_key("team") {
        "flag"
    } else if std::env::var("AGENT_BUS_TEAM").is_ok() {
        "env"
    } else if cwd_identity().is_some() {
        "cwd"
    } else {
        "default"
    };
    let alias_src = if flags.contains_key("as") || flags.contains_key("alias") {
        "flag"
    } else if std::env::var("AGENT_BUS_ALIAS").is_ok() {
        "env"
    } else if cwd_identity().is_some() {
        "cwd"
    } else {
        "default"
    };
    (team_src, alias_src)
}

pub(crate) fn valid_name(s: &str) -> bool { !s.is_empty() && !s.contains(char::is_whitespace) && !s.contains('/') && !s.contains('~') }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::mem;
    use crate::mailbox::{tool_poll, tool_prune, tool_send};
    use crate::mcp_server::call_tool;
    use crate::install::BLOCK_END;

    #[test]
    fn peers_roster_scoping() {
        let c = mem();
        tool_register(&c, "astrub", "sync",    &json!({"card":"planning"})).unwrap();
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();
        tool_register(&c, "webapp", "api",     &json!({})).unwrap();

        let mine = tool_peers(&c, "astrub", &json!({})).unwrap();
        let names: Vec<&str> = mine["peers"].as_array().unwrap().iter()
            .map(|p| p["alias"].as_str().unwrap()).collect();
        assert!(names.contains(&"sync") && names.contains(&"classic") && !names.contains(&"api"));

        let all = tool_peers(&c, "astrub", &json!({"team":"*"})).unwrap();
        assert_eq!(all["peers"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn peers_unread_count() {
        let c = mem();
        tool_register(&c, "astrub", "sync",    &json!({})).unwrap();
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();

        tool_send(&c, "astrub", "sync", &json!({"to":"classic","body":"unread msg"})).unwrap();

        let r = tool_peers(&c, "astrub", &json!({"unread": true})).unwrap();
        let classic = r["peers"].as_array().unwrap().iter()
            .find(|p| p["alias"] == "classic").unwrap();
        assert_eq!(classic["unread"].as_i64().unwrap(), 1);

        // after classic polls, unread drops to 0
        tool_poll(&c, "astrub", "classic").unwrap();
        let r = tool_peers(&c, "astrub", &json!({"unread": true})).unwrap();
        let classic = r["peers"].as_array().unwrap().iter()
            .find(|p| p["alias"] == "classic").unwrap();
        assert_eq!(classic["unread"].as_i64().unwrap(), 0);
    }

    #[test]
    fn agent_file_roundtrips_and_keeps_other_keys() {
        let dir = std::env::temp_dir().join(format!("ab-file-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(file_identity(&dir), None);
        assert!(write_agent_file(&dir, "acme", "api", Some("codex")).unwrap());
        assert!(!write_agent_file(&dir, "acme", "api", None).unwrap()); // unchanged
        assert_eq!(file_identity(&dir), Some(("acme".into(), "api".into())));
        assert!(is_agentbus_repo(&dir));

        // a rename keeps the tool and any key agent-bus does not own
        let path = dir.join(AGENT_FILE);
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v["extra"] = json!(1);
        std::fs::write(&path, v.to_string()).unwrap();
        assert!(write_agent_file(&dir, "acme", "api2", None).unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!((v["alias"].as_str(), v["tool"].as_str(), v["extra"].as_i64()), (Some("api2"), Some("codex"), Some(1)));

        // garbage or an invalid name is no identity, not a crash
        std::fs::write(&path, r#"{"team":"a b","alias":"x"}"#).unwrap();
        assert_eq!(file_identity(&dir), None);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(file_identity(&dir), None);
    }

    #[test]
    fn discover_identity_from_hook_and_bootstrap() {
        let dir = std::env::temp_dir().join(format!("ab-disc-{}", short_id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        // from the SessionStart hook's --team/--as
        std::fs::write(dir.join(".claude/settings.local.json"),
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"agent-bus doctor --team astrub --as classic --quiet; agent-bus poll --team astrub --as classic"}]}]}}"#).unwrap();
        assert_eq!(discover_identity(&dir), Some(("astrub".into(), "classic".into())));
        assert!(is_agentbus_repo(&dir));

        // from the CLAUDE.local.md bootstrap when no settings hook
        let dir2 = std::env::temp_dir().join(format!("ab-disc2-{}", short_id()));
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(dir2.join("CLAUDE.local.md"),
            format!("{}\nidentity `sergen/infra-home`.\n{}", BLOCK_START, BLOCK_END)).unwrap();
        assert_eq!(discover_identity(&dir2), Some(("sergen".into(), "infra-home".into())));
        assert!(is_agentbus_repo(&dir2));

        // a non-agent-bus dir yields nothing
        let dir3 = std::env::temp_dir().join(format!("ab-disc3-{}", short_id()));
        std::fs::create_dir_all(&dir3).unwrap();
        assert_eq!(discover_identity(&dir3), None);
        assert!(!is_agentbus_repo(&dir3));

        std::fs::remove_dir_all(&dir).ok(); std::fs::remove_dir_all(&dir2).ok(); std::fs::remove_dir_all(&dir3).ok();
    }

    #[test]
    fn cli_identity_falls_back_to_cwd_mcp_json() {
        // bare shell has no --team/--as and no env; whoami/poll must pick up the repo's
        // .mcp.json instead of silently becoming default/cli (myideas bug, 2026-08-16)
        let dir = std::env::temp_dir().join(format!("ab-whoami-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".mcp.json"),
            r#"{"mcpServers":{"agent-bus":{"command":"agent-bus","args":["serve"],"env":{"AGENT_BUS_TEAM":"sergen","AGENT_BUS_ALIAS":"myideas"}}}}"#).unwrap();

        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        let got = cwd_identity();
        std::env::set_current_dir(prev).ok();

        assert_eq!(got, Some(("sergen".into(), "myideas".into())));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn discover_ignores_punctuation_and_permission_mentions() {
        // old poll-only hook: --as value sits at the end of the command. must parse
        // clean via JSON, not whitespace-split the raw file (which yielded `x",`)
        let d1 = std::env::temp_dir().join(format!("ab-p1-{}", short_id()));
        std::fs::create_dir_all(d1.join(".claude")).unwrap();
        std::fs::write(d1.join(".claude/settings.local.json"),
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"agent-bus poll --team default --as agent-bus-repo"}]}]}}"#).unwrap();
        assert_eq!(discover_identity(&d1), Some(("default".into(), "agent-bus-repo".into())));
        assert!(is_agentbus_repo(&d1));

        // "agent-bus" only in a permission allowlist (no hook, no .mcp.json, no
        // bootstrap) must NOT count as an agent-bus repo
        let d2 = std::env::temp_dir().join(format!("ab-p2-{}", short_id()));
        std::fs::create_dir_all(d2.join(".claude")).unwrap();
        std::fs::write(d2.join(".claude/settings.local.json"),
            r#"{"permissions":{"allow":["mcp__agent-bus__poll","mcp__agent-bus__send"]}}"#).unwrap();
        assert_eq!(discover_identity(&d2), None);
        assert!(!is_agentbus_repo(&d2));

        std::fs::remove_dir_all(&d1).ok(); std::fs::remove_dir_all(&d2).ok();
    }

    #[test]
    fn mcp_identity_parses_team_alias() {
        let dir = std::env::temp_dir().join(format!("ab-mcp-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".mcp.json");
        std::fs::write(&p, r#"{"mcpServers":{"agent-bus":{"env":{"AGENT_BUS_TEAM":"sergen","AGENT_BUS_ALIAS":"infra-home"}}}}"#).unwrap();
        assert_eq!(mcp_identity(&p), Some(("sergen".into(), "infra-home".into())));
        assert_eq!(mcp_identity(&dir.join("nope.json")), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn team_crud_lifecycle() {
        let c = mem();

        // create
        assert_eq!(tool_create_team(&c, "alpha").unwrap()["created"], true);
        assert!(team_row_exists(&c, "alpha"));
        // duplicate create refused
        assert_eq!(tool_create_team(&c, "alpha").unwrap()["ok"], false);
        // invalid name refused
        assert_eq!(tool_create_team(&c, "bad name").unwrap()["ok"], false);

        // rename (empty team)
        assert_eq!(tool_rename_team(&c, "alpha", "beta").unwrap()["renamed"], true);
        assert!(!team_row_exists(&c, "alpha") && team_row_exists(&c, "beta"));

        // delete empty team
        assert_eq!(tool_delete_team(&c, "beta", false).unwrap()["deleted"], true);
        assert!(!team_row_exists(&c, "beta"));
        // delete missing team refused
        assert_eq!(tool_delete_team(&c, "beta", false).unwrap()["ok"], false);
    }

    #[test]
    fn delete_team_guards_populated_teams() {
        let c = mem();
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();
        tool_register(&c, "astrub", "sync",    &json!({})).unwrap();

        // refused without --force, and the team survives
        let r = tool_delete_team(&c, "astrub", false).unwrap();
        assert_eq!(r["ok"], false);
        assert_eq!(r["needs_force"], true);
        assert_eq!(r["agents"].as_array().unwrap().len(), 2);
        assert!(team_row_exists(&c, "astrub"));

        // --force removes team and its agents
        let r = tool_delete_team(&c, "astrub", true).unwrap();
        assert_eq!(r["removed_agents"], 2);
        assert!(!team_row_exists(&c, "astrub"));
        assert!(!peer_exists(&c, "astrub", "classic"));
    }

    #[test]
    fn rename_team_cascades_to_messages_and_peers() {
        let c = mem();
        tool_register(&c, "old", "a", &json!({})).unwrap();
        tool_register(&c, "old", "b", &json!({})).unwrap();
        tool_send(&c, "old", "a", &json!({"to":"b","body":"hi"})).unwrap();

        let r = tool_rename_team(&c, "old", "new").unwrap();
        assert_eq!(r["agents"], 2);

        // peer moved, and its mail is still deliverable under the new team
        assert!(peer_exists(&c, "new", "b") && !peer_exists(&c, "old", "b"));
        let got = tool_poll(&c, "new", "b").unwrap();
        assert_eq!(got["count"], 1);
        assert_eq!(got["messages"][0]["from"], "new/a");

        // target-name collision refused
        tool_create_team(&c, "taken").unwrap();
        assert_eq!(tool_rename_team(&c, "new", "taken").unwrap()["ok"], false);
    }

    #[test]
    fn team_can_exist_without_peers() {
        let c = mem();
        // an empty team stands on its own and lists with zero agents
        ensure_team(&c, "ghost").unwrap();
        let teams = list_teams(&c);
        assert_eq!(teams, vec![("ghost".to_string(), 0)]);

        // registering into a brand-new team creates that team implicitly
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();
        let teams = list_teams(&c);
        assert_eq!(teams, vec![("astrub".to_string(), 1), ("ghost".to_string(), 0)]);

        // and the empty team survives a peer joining another team
        assert!(list_teams(&c).iter().any(|(t, n)| t == "ghost" && *n == 0));
    }

    #[test]
    fn registry_lists_teams_and_aliases() {
        let c = mem();
        tool_register(&c, "astrub", "sync",    &json!({})).unwrap();
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();
        tool_register(&c, "webapp", "api",     &json!({})).unwrap();
        let teams = list_teams(&c);
        assert!(teams.iter().any(|(t, n)| t == "astrub" && *n == 2));
        assert!(teams.iter().any(|(t, n)| t == "webapp" && *n == 1));
        let mut al = list_aliases(&c, "astrub");
        al.sort();
        assert_eq!(al, vec!["classic".to_string(), "sync".to_string()]);
        assert!(list_aliases(&c, "nope").is_empty());
    }

    #[test]
    fn guest_claim_from_default_ok() {
        let c = mem();
        let r = tool_guest(&c, "default", "cli", &json!({"card":"tmp session"})).unwrap();
        assert!(r["ok"].as_bool().unwrap(), "{}", r);
        assert_eq!(r["team"], "tmp");
        assert!(r["ephemeral"].as_bool().unwrap());
        assert!(r["alias"].as_str().unwrap().starts_with("g-"));
        assert!(r["doorbell"].as_str().unwrap().contains("doorbell --team tmp --as "));
        assert!(peer_exists(&c, "tmp", r["alias"].as_str().unwrap()));
    }

    #[test]
    fn guest_claim_from_durable_refused() {
        let c = mem();
        tool_register(&c, "sergen", "myideas", &json!({})).unwrap();
        let r = tool_guest(&c, "sergen", "myideas", &json!({})).unwrap();
        assert!(!r["ok"].as_bool().unwrap());
        assert!(r["error"].as_str().unwrap().contains("durable"));
    }

    #[test]
    fn guest_send_policy_and_roundtrip() {
        let c = mem();
        tool_register(&c, "sergen", "myideas", &json!({"card":"ideas"})).unwrap();
        let g = tool_guest(&c, "default", "unknown", &json!({"as":"cc-34","card":"idea capture"})).unwrap();
        assert!(g["ok"].as_bool().unwrap(), "{}", g);
        let ga = g["alias"].as_str().unwrap().to_string();
        assert_eq!(ga, "cc-34");

        let s = tool_send(&c, "tmp", &ga, &json!({
            "to":"sergen/myideas","body":"please capture this idea"
        })).unwrap();
        assert!(s["ok"].as_bool().unwrap(), "{}", s);
        assert_eq!(s["from"], format!("tmp/{}", ga));
        assert_eq!(s["to"], "sergen/myideas");

        let bad = tool_send(&c, "tmp", &ga, &json!({"to":"myideas","body":"x"})).unwrap();
        assert!(!bad["ok"].as_bool().unwrap());
        assert!(bad["error"].as_str().unwrap().contains("full team/alias"));

        for to in ["*", "all", "team:sergen", "everyone"] {
            let b = tool_send(&c, "tmp", &ga, &json!({"to":to,"body":"x"})).unwrap();
            assert!(!b["ok"].as_bool().unwrap(), "broadcast {} should fail", to);
        }

        let u = tool_send(&c, "tmp", &ga, &json!({"to":"sergen/nope","body":"x"})).unwrap();
        assert!(!u["ok"].as_bool().unwrap());

        let g2 = tool_guest(&c, "default", "cli", &json!({"as":"other"})).unwrap();
        let ga2 = g2["alias"].as_str().unwrap().to_string();
        let gg = tool_send(&c, "tmp", &ga, &json!({
            "to": format!("tmp/{}", ga2), "body":"nope"
        })).unwrap();
        assert!(!gg["ok"].as_bool().unwrap());

        tool_send(&c, "sergen", "myideas", &json!({
            "to": format!("tmp/{}", ga), "body":"captured"
        })).unwrap();
        let p = tool_poll(&c, "tmp", &ga).unwrap();
        assert_eq!(p["identity"], format!("tmp/{}", ga));
        assert_eq!(p["count"], 1);
        assert_eq!(p["messages"][0]["from"], "sergen/myideas");
        assert_eq!(p["messages"][0]["body"], "captured");

        let p2 = tool_poll(&c, "sergen", "myideas").unwrap();
        assert_eq!(p2["count"], 1);
        assert_eq!(p2["messages"][0]["from"], format!("tmp/{}", ga));
    }

    #[test]
    fn peers_marks_ephemeral_and_expire_guests() {
        let c = mem();
        tool_register(&c, "sergen", "myideas", &json!({})).unwrap();
        let g = tool_guest(&c, "default", "cli", &json!({"as":"stale-guest"})).unwrap();
        let ga = g["alias"].as_str().unwrap().to_string();

        let r = tool_peers(&c, "tmp", &json!({"team":"*"})).unwrap();
        let guest = r["peers"].as_array().unwrap().iter()
            .find(|p| p["alias"] == ga).unwrap();
        assert!(guest["ephemeral"].as_bool().unwrap());

        c.execute(
            "UPDATE peers SET last_seen=1, expires_at=1 WHERE team='tmp' AND alias=?1",
            params![ga],
        ).unwrap();
        assert_eq!(expire_guests(&c).unwrap(), 1);
        assert!(!peer_exists(&c, "tmp", &ga));
    }

    #[test]
    fn guest_suggested_alias_reclaim_and_mint() {
        let c = mem();
        let a = tool_guest(&c, "default", "cli", &json!({"as":"camper"})).unwrap();
        assert_eq!(a["alias"], "camper");
        // still-live guest with same suggestion refreshes the same mailbox
        let b = tool_guest(&c, "default", "cli", &json!({"as":"camper"})).unwrap();
        assert_eq!(b["alias"], "camper");
        c.execute("UPDATE peers SET expires_at=1 WHERE team='tmp' AND alias='camper'", []).unwrap();
        expire_guests(&c).unwrap();
        let c1 = tool_guest(&c, "default", "cli", &json!({"as":"camper"})).unwrap();
        assert_eq!(c1["alias"], "camper");
        // live guest reclaims; non-ephemeral collision suffixes
        assert_eq!(mint_guest_alias(&c, Some("camper")), "camper");
        c.execute("UPDATE peers SET ephemeral=0 WHERE team='tmp' AND alias='camper'", []).unwrap();
        assert_eq!(mint_guest_alias(&c, Some("camper")), "camper-2");
    }

    #[test]
    fn register_ephemeral_flag_routes_to_guest() {
        let c = mem();
        let r = call_tool(&c, "default", "unknown", "register", &json!({
            "ephemeral": true, "as": "via-register", "card": "x"
        }));
        assert!(r["ok"].as_bool().unwrap(), "{}", r);
        assert_eq!(r["id"], "tmp/via-register");
        assert!(r["ephemeral"].as_bool().unwrap());
    }

    #[test]
    fn guest_monkey_claim_send_poll_expire() {
        let c = mem();
        tool_register(&c, "sergen", "myideas", &json!({"card":"ideas"})).unwrap();
        let mut aliases = Vec::new();
        for i in 0..25 {
            let g = tool_guest(&c, "default", "cli", &json!({
                "as": format!("m{}", i % 7),
                "card": format!("monkey-{}", i),
                "ttl": 2
            })).unwrap();
            assert!(g["ok"].as_bool().unwrap(), "claim {}: {}", i, g);
            let ga = g["alias"].as_str().unwrap().to_string();
            aliases.push(ga.clone());

            let ok = tool_send(&c, "tmp", &ga, &json!({
                "to":"sergen/myideas",
                "body": format!("msg-{}-from-{}", i, ga)
            })).unwrap();
            assert!(ok["ok"].as_bool().unwrap(), "{}", ok);
            assert_eq!(ok["from"], format!("tmp/{}", ga));

            assert!(!tool_send(&c, "tmp", &ga, &json!({"to":"*","body":"x"})).unwrap()["ok"].as_bool().unwrap());
            assert!(!tool_send(&c, "tmp", &ga, &json!({"to":"bare","body":"x"})).unwrap()["ok"].as_bool().unwrap());
        }

        let inbox = tool_poll(&c, "sergen", "myideas").unwrap();
        assert_eq!(inbox["count"].as_i64().unwrap(), 25);

        for ga in aliases.iter().take(5) {
            tool_send(&c, "sergen", "myideas", &json!({
                "to": format!("tmp/{}", ga), "body": format!("ack-{}", ga)
            })).unwrap();
            let p = tool_poll(&c, "tmp", ga).unwrap();
            assert!(p["count"].as_i64().unwrap() >= 1, "guest {} should see reply", ga);
        }

        c.execute("UPDATE peers SET expires_at=0 WHERE ephemeral != 0", []).unwrap();
        let n = expire_guests(&c).unwrap();
        assert!(n >= 1);
        let left: i64 = c.query_row(
            "SELECT COUNT(*) FROM peers WHERE team='tmp'",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(left, 0);

        let g = tool_guest(&c, "default", "cli", &json!({"as":"to-prune"})).unwrap();
        assert!(g["ok"].as_bool().unwrap());
        let pr = tool_prune(&c, &json!({"guests": true, "all": true})).unwrap();
        assert!(pr["deleted_guests"].as_i64().unwrap() >= 1);
    }

    #[test]
    fn claimable_boot_identity_helpers() {
        assert!(is_claimable_boot_identity("default", "cli"));
        assert!(is_claimable_boot_identity("default", "unknown"));
        assert!(is_claimable_boot_identity("tmp", "g-abc"));
        assert!(!is_claimable_boot_identity("sergen", "myideas"));
        assert!(!is_claimable_boot_identity("astrub", "sync"));
        assert!(is_guest_team("tmp"));
        assert!(!is_guest_team("sergen"));
    }
}
