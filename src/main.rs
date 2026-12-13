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

use inquire::{InquireError, Select, Text};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS messages (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id         TEXT,
    sender_team     TEXT,
    sender_alias    TEXT,
    recipient_team  TEXT,
    recipient_alias TEXT,
    type            TEXT,
    state           TEXT,
    body            TEXT,
    created_at      INTEGER
);
CREATE TABLE IF NOT EXISTS cursors (
    team    TEXT,
    alias   TEXT,
    last_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(team, alias)
);
CREATE TABLE IF NOT EXISTS peers (
    team      TEXT,
    alias     TEXT,
    card      TEXT,
    last_seen INTEGER,
    PRIMARY KEY(team, alias)
);
CREATE TABLE IF NOT EXISTS receipts (
    message_id   INTEGER,
    reader_team  TEXT,
    reader_alias TEXT,
    read_at      INTEGER,
    PRIMARY KEY(message_id, reader_team, reader_alias)
);
CREATE TABLE IF NOT EXISTS teams (
    name       TEXT PRIMARY KEY,
    created_at INTEGER
);
-- teams used to be derived from peers; backfill so existing ones survive the migration
INSERT OR IGNORE INTO teams(name, created_at) SELECT DISTINCT team, 0 FROM peers;
";

// ---------------------------------------------------------------- paths/util
fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
}
fn bus_home() -> PathBuf {
    let p = std::env::var("AGENT_BUS_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".agent-bus"));
    #[cfg(test)]
    refuse_real_home(&p);
    p
}
fn db_path() -> PathBuf {
    let p = std::env::var("AGENT_BUS_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| bus_home().join("bus.db"));
    #[cfg(test)]
    refuse_real_home(&p);
    p
}

// a test that reaches the live bus (db, flags, pid files) is a bug: stop it right there
#[cfg(test)]
fn refuse_real_home(p: &Path) {
    let real = home_dir().join(".agent-bus");
    let canon = |x: &Path| fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
    if p.starts_with(&real) || canon(p).starts_with(canon(&real)) {
        panic!(
            "test resolved the bus home to the real {}; set AGENT_BUS_HOME to a temp dir first",
            real.display()
        );
    }
}
fn inbox_dir() -> PathBuf {
    bus_home().join("inbox")
}
fn flag_path(team: &str, alias: &str) -> PathBuf {
    inbox_dir().join(team).join(format!("{}.flag", alias))
}
fn team_env() -> String {
    std::env::var("AGENT_BUS_TEAM").unwrap_or_else(|_| "default".into())
}
fn alias_env() -> String {
    std::env::var("AGENT_BUS_ALIAS").unwrap_or_else(|_| "unknown".into())
}
fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}
fn short_id() -> String {
    let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
    format!("{:08x}", n.wrapping_mul(2654435761) as u32)
}

// ---------------------------------------------------------------- storage
// schema history is PRAGMA user_version: step N of MIGRATIONS brings the db to version N+1.
// init_schema applies the missing steps in one IMMEDIATE transaction and writes nothing
// once the db is current. to add tables (procs, meta, ...) append a new step at the end;
// never edit or reorder a shipped one. keep steps additive: binaries up to 0.2.21 ignore
// user_version and run their own CREATE IF NOT EXISTS batch on every open of the same db
type Migration = fn(&Connection) -> rusqlite::Result<()>;
const MIGRATIONS: &[Migration] = &[migrate_baseline, migrate_indexes, migrate_release];

// v1: the shape 0.2.21 built on every open. idempotent, so it also lifts any older db
// (pre-teams, pre-guests, pre-pools) that never had a user_version
fn migrate_baseline(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch(pool::POOL_SCHEMA)?;
    add_column(conn, "peers", "ephemeral", "INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "peers", "expires_at", "INTEGER")?;
    add_column(conn, "pool_tickets", "msg_id", "INTEGER")?;
    add_column(conn, "pool_tickets", "delivered_at", "INTEGER")?;
    Ok(())
}

// v2: indexes for the mailbox, pool doorbell, ticket sweep and task rollup queries,
// which otherwise scan all of messages (kept forever) on every poll and doorbell tick
fn migrate_indexes(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_recipient ON messages(recipient_team, recipient_alias, id);
         CREATE INDEX IF NOT EXISTS idx_messages_task ON messages(task_id, id);
         CREATE INDEX IF NOT EXISTS idx_pool_tickets_session ON pool_tickets(pool, session_id);",
    )
}

// v3: procs (running serve/doorbell processes) and meta (min_version), see release.rs
fn migrate_release(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(release::RELEASE_SCHEMA)
}

fn add_column(conn: &Connection, table: &str, col: &str, decl: &str) -> rusqlite::Result<()> {
    let has = conn
        .prepare(&format!("SELECT 1 FROM pragma_table_info('{}') WHERE name=?1", table))?
        .exists(params![col])?;
    if !has {
        conn.execute(&format!("ALTER TABLE {} ADD COLUMN {} {}", table, col, decl), [])?;
    }
    Ok(())
}

fn schema_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    let target = MIGRATIONS.len() as i64;
    // a newer binary may have migrated further; its steps are additive, so carry on
    if schema_version(conn)? >= target {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // re-read under the lock: another process may have migrated while we waited
    let from = schema_version(&tx)?;
    for step in MIGRATIONS.iter().skip(from.max(0) as usize) {
        step(&tx)?;
    }
    if from < target {
        tx.pragma_update(None, "user_version", target)?;
    }
    tx.commit()
}

const GUEST_TEAM: &str = "tmp";
const DEFAULT_GUEST_TTL_HOURS: i64 = 4;
const MAX_GUEST_TTL_HOURS: i64 = 168; // 7d

fn is_guest_team(team: &str) -> bool {
    team == GUEST_TEAM
}

// boot identities allowed to mint a guest mailbox (no durable project identity)
fn is_claimable_boot_identity(team: &str, alias: &str) -> bool {
    if is_guest_team(team) {
        return true; // already a guest — refresh / re-claim ok
    }
    matches!(
        (team, alias),
        ("default", "unknown") | ("default", "cli") | ("", _) | (_, "")
    )
}

fn peer_is_ephemeral(conn: &Connection, team: &str, alias: &str) -> bool {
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
fn expire_guests(conn: &Connection) -> rusqlite::Result<u64> {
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
fn tool_guest(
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
fn open_db() -> Connection {
    fs::create_dir_all(bus_home()).ok();
    fs::create_dir_all(inbox_dir()).ok();
    match open_db_at(&db_path()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("agent-bus: cannot open {}: {}", db_path().display(), e);
            std::process::exit(1);
        }
    }
}

fn open_db_at(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").ok();
    init_schema(&conn)?;
    Ok(conn)
}

// touch presence only — never create the peer. inserting here conjured card-less ghost
// peers from a single poll, which made uninstalled identities look registered and
// defeated the recipient check in send()
fn mark_seen(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE peers SET last_seen=?3 WHERE team=?1 AND alias=?2",
        params![team, alias, now_ms()],
    )?;
    Ok(())
}

// recipient addressing: `to` -> (recipient_team, recipient_alias)
//   "all"          -> (my_team, "*")   team broadcast
//   "*"|"everyone" -> ("*", "*")       global broadcast
//   "team:NAME"    -> (NAME, "*")      named-team broadcast
//   "team/alias"   -> (team, alias)    cross-team direct
//   "alias"        -> (my_team, alias) same-team direct
fn resolve_to(to: &str, my_team: &str) -> (String, String) {
    if to == "all" {
        (my_team.to_string(), "*".into())
    } else if to == "*" || to == "everyone" {
        ("*".into(), "*".into())
    } else if let Some(t) = to.strip_prefix("team:") {
        (t.to_string(), "*".into())
    } else if let Some((t, a)) = to.split_once('/') {
        (t.to_string(), a.to_string())
    } else {
        (my_team.to_string(), to.to_string())
    }
}

// the mailbox of team/alias past its cursor: direct mail plus team and global broadcasts,
// minus its own broadcast echo. poll() delivers these rows and unread_count() counts
// them from this one text. they once had separate copies and a receipt-based count,
// which drifted from the cursor, stuck the flag positive and looped the doorbell.
// ?1 team, ?2 alias, ?3 cursor
const MAILBOX_WHERE: &str = "id > ?3 AND ( \
       (recipient_team=?1 AND recipient_alias=?2) \
       OR (recipient_alias='*' AND (recipient_team=?1 OR recipient_team='*') \
           AND NOT (sender_team=?1 AND sender_alias=?2)) \
     )";

fn read_cursor(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            "SELECT last_id FROM cursors WHERE team=?1 AND alias=?2",
            params![team, alias],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

// actionable unread for a peer: exactly the rows poll() would return next
fn unread_count(conn: &Connection, team: &str, alias: &str) -> i64 {
    let last = read_cursor(conn, team, alias).unwrap_or(0);
    conn.query_row(
        &format!("SELECT COUNT(*) FROM messages WHERE {}", MAILBOX_WHERE),
        params![team, alias, last],
        |r| r.get(0),
    ).unwrap_or(0)
}

// the flag's CONTENT is the recipient's actionable-unread count. A watcher compares
// content, not mtime — so it never fires on a receipt/self-write (count unchanged) and
// never misses a same-second recreation (count differs). Fixes the whole-second race.
fn write_flag(conn: &Connection, team: &str, alias: &str) {
    let fp = flag_path(team, alias);
    if let Some(parent) = fp.parent() { fs::create_dir_all(parent).ok(); }
    let _ = fs::write(fp, unread_count(conn, team, alias).to_string());
}

fn touch_doorbell(conn: &Connection, rt: &str, ra: &str, my_team: &str, my_alias: &str) {
    let targets: Vec<(String, String)> = if ra == "*" {
        let (sql, p): (&str, Vec<String>) = if rt == "*" {
            ("SELECT team, alias FROM peers", vec![])
        } else {
            ("SELECT team, alias FROM peers WHERE team=?1", vec![rt.to_string()])
        };
        let mut v = vec![];
        if let Ok(mut s) = conn.prepare(sql) {
            let rows = s.query_map(rusqlite::params_from_iter(p.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            });
            if let Ok(rows) = rows {
                for t in rows.flatten() {
                    v.push(t);
                }
            }
        }
        v
    } else {
        vec![(rt.to_string(), ra.to_string())]
    };
    for (t, a) in targets {
        if t == my_team && a == my_alias {
            continue;
        }
        write_flag(conn, &t, &a);
    }
}

// ---------------------------------------------------------------- row helpers
fn row_to_msg(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let st = r.get::<_, String>(2)?;
    let sa = r.get::<_, String>(3)?;
    let rt = r.get::<_, String>(4)?;
    let ra = r.get::<_, String>(5)?;
    Ok(json!({
        "id":      r.get::<_, i64>(0)?,
        "task_id": r.get::<_, String>(1)?,
        "from":    format!("{}/{}", st, sa),
        "to":      format!("{}/{}", rt, ra),
        "type":    r.get::<_, String>(6)?,
        "state":   r.get::<_, String>(7)?,
        "body":    r.get::<_, String>(8)?,
        "at":      r.get::<_, i64>(9)?,
    }))
}

fn task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    // columns: task_id(0), type(1), state(2), sender_team(3), sender_alias(4),
    //          recipient_team(5), recipient_alias(6), body(7), created_at(8)
    let ft = r.get::<_, String>(3)?;
    let fa = r.get::<_, String>(4)?;
    let tt = r.get::<_, String>(5)?;
    let ta = r.get::<_, String>(6)?;
    Ok(json!({
        "task_id": r.get::<_, String>(0)?,
        "type":    r.get::<_, String>(1)?,
        "state":   r.get::<_, String>(2)?,
        "from":    format!("{}/{}", ft, fa),
        "to":      format!("{}/{}", tt, ta),
        "body":    r.get::<_, String>(7)?,
        "at":      r.get::<_, i64>(8)?,
    }))
}

// the one writer of message rows. state defaults to submitted for a task and info for
// anything else; no task_id starts a new thread. returns (id, task_id)
fn insert_message(
    conn: &Connection,
    from: (&str, &str),
    to: (&str, &str),
    task_id: Option<&str>,
    mtype: &str,
    state: Option<&str>,
    body: &str,
) -> rusqlite::Result<(i64, String)> {
    let state = state.unwrap_or(if mtype == "task" { "submitted" } else { "info" });
    let task_id = task_id.map(|s| s.to_string()).unwrap_or_else(short_id);
    conn.execute(
        "INSERT INTO messages(task_id, sender_team, sender_alias, recipient_team, recipient_alias, type, state, body, created_at) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![task_id, from.0, from.1, to.0, to.1, mtype, state, body, now_ms()],
    )?;
    Ok((conn.last_insert_rowid(), task_id))
}

// ---------------------------------------------------------------- tools
fn tool_register(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let card = args["card"].as_str();
    ensure_team(conn, team)?; // registering into a new team creates it
    conn.execute(
        "INSERT INTO peers(team, alias, card, last_seen) VALUES(?1, ?2, ?3, ?4) \
         ON CONFLICT(team, alias) DO UPDATE SET card=COALESCE(?3, peers.card), last_seen=?4",
        params![team, alias, card, now_ms()],
    )?;
    Ok(json!({"ok": true, "team": team, "alias": alias, "id": format!("{}/{}", team, alias)}))
}

fn tool_send(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let to = match args["to"].as_str() {
        Some(s) => s,
        None => return Ok(json!({"ok": false, "error": "missing 'to'"})),
    };
    let sender_guest = peer_is_ephemeral(conn, team, alias) || is_guest_team(team);
    if sender_guest {
        // broadcasts never from guests
        if to == "all" || to == "*" || to == "everyone" || to.starts_with("team:") {
            return Ok(json!({
                "ok": false,
                "error": "guests cannot broadcast; send a direct team/alias message to a durable peer",
            }));
        }
        // bare alias resolves to tmp/<alias> — always require full team/alias
        if !to.contains('/') {
            return Ok(json!({
                "ok": false,
                "error": format!(
                    "guests must use full team/alias addressing (got '{}') — bare aliases resolve under tmp/",
                    to
                ),
            }));
        }
    }
    let (rt, ra) = resolve_to(to, team);
    if sender_guest {
        if ra == "*" {
            return Ok(json!({
                "ok": false,
                "error": "guests cannot broadcast; send a direct team/alias message to a durable peer",
            }));
        }
        if is_guest_team(&rt) || peer_is_ephemeral(conn, &rt, &ra) {
            return Ok(json!({
                "ok": false,
                "error": "guests cannot message other guests — only durable registered peers",
            }));
        }
        if !peer_exists(conn, &rt, &ra) {
            return Ok(json!({
                "ok": false,
                "error": format!(
                    "no durable peer '{}/{}' is registered — guests may only send to existing agent-bus mailboxes",
                    rt, ra
                ),
                "known_peers": all_peer_ids(conn).into_iter().filter(|id| !id.starts_with("tmp/")).collect::<Vec<_>>(),
            }));
        }
    }
    let body  = args["body"].as_str().unwrap_or("");
    let mtype = args["type"].as_str().unwrap_or("message");
    let (id, task_id) = insert_message(
        conn, (team, alias), (&rt, &ra), args["task_id"].as_str(), mtype, args["state"].as_str(), body,
    )?;
    mark_seen(conn, team, alias)?;
    touch_doorbell(conn, &rt, &ra, team, alias);

    let mut out = json!({
        "ok": true,
        "id": id,
        "task_id": task_id,
        "from": format!("{}/{}", team, alias),
        "to": format!("{}/{}", rt, ra),
    });
    // agent-bus stores the full body (verified: TEXT column, no cap), but the MCP
    // transport can truncate a large tool argument ABOVE agent-bus. we can't stop that,
    // but we can tell the sender the byte size so it knows to chunk a huge message.
    let bytes = body.len();
    out["bytes"] = json!(bytes);
    if bytes > 32_768 {
        out["large"] = json!(true);
        out["note"] = json!(format!(
            "body is {} bytes — the MCP transport may truncate very large messages; consider splitting into numbered chunks",
            bytes
        ));
    }
    // a direct send to an unregistered identity is still delivered if that agent later
    // registers under it (poll matches on recipient, cursor starts at 0) — but a typo'd
    // alias is a silent black hole, so surface the ambiguity instead of hiding it
    if ra != "*" && !peer_exists(conn, &rt, &ra) {
        out["recipient_registered"] = json!(false);
        out["warning"] = json!(format!(
            "no peer '{}/{}' is registered — delivered only if an agent later registers under that exact identity",
            rt, ra
        ));
        out["known_peers"] = json!(all_peer_ids(conn));
    } else if ra != "*" {
        let variants = peer_ids_for_alias(conn, &ra);
        if variants.len() > 1 {
            out["identity_variants"] = json!(variants);
            out["warning"] = json!(format!(
                "alias '{}' is registered in multiple teams — confirm the intended full identity",
                ra
            ));
        }
    }
    Ok(out)
}

fn tool_poll(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<Value> {
    let msgs = immediate(conn, || {
        mark_seen(conn, team, alias)?;
        let last = read_cursor(conn, team, alias)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id, task_id, sender_team, sender_alias, recipient_team, recipient_alias, type, state, body, created_at \
             FROM messages WHERE {} ORDER BY id",
            MAILBOX_WHERE
        ))?;
        let msgs: Vec<Value> = stmt
            .query_map(params![team, alias, last], row_to_msg)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let ids: Vec<i64> = msgs.iter().filter_map(|m| m["id"].as_i64()).collect();
        if let Some(&top) = ids.last() {
            advance_cursor(conn, team, alias, top)?;
        }
        write_receipts(conn, &ids, team, alias)?;
        Ok(msgs)
    })?;

    // refresh the flag to the post-drain count (0 once caught up), so a watcher
    // that reads the flag sees the drop instead of a stale positive
    write_flag(conn, team, alias);

    Ok(json!({
        "ok": true,
        "identity": format!("{}/{}", team, alias),
        "count": msgs.len(),
        "messages": msgs,
    }))
}

// run f in one BEGIN IMMEDIATE transaction, or in the caller's if one is already open.
// taking the write lock before reading the cursor is what stops two pollers of one
// mailbox from both reading the same cursor and getting the same messages
fn immediate<T>(conn: &Connection, f: impl FnOnce() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    if !conn.is_autocommit() {
        return f();
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let out = f()?;
    tx.commit()?;
    Ok(out)
}

// a cursor only moves forward, whatever order concurrent writers commit in
fn advance_cursor(conn: &Connection, team: &str, alias: &str, id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO cursors(team, alias, last_id) VALUES(?1, ?2, ?3) \
         ON CONFLICT(team, alias) DO UPDATE SET last_id=MAX(last_id, excluded.last_id)",
        params![team, alias, id],
    )?;
    Ok(())
}

fn write_receipts(conn: &Connection, ids: &[i64], team: &str, alias: &str) -> rusqlite::Result<()> {
    let now = now_ms();
    for id in ids {
        conn.execute(
            "INSERT OR IGNORE INTO receipts(message_id, reader_team, reader_alias, read_at) \
             VALUES(?1, ?2, ?3, ?4)",
            params![id, team, alias, now],
        )?;
    }
    Ok(())
}

// read-only view — does NOT advance cursor or write receipts
fn tool_peek(conn: &Connection, args: &Value) -> rusqlite::Result<Value> {
    let limit   = args["limit"].as_i64().unwrap_or(50).clamp(1, 1000);
    let task_id = args["task_id"].as_str();
    let since_id = args["since_id"].as_i64();

    let mut msgs: Vec<Value> = if let Some(tid) = task_id {
        let mut stmt = conn.prepare(
            "SELECT id, task_id, sender_team, sender_alias, recipient_team, recipient_alias, \
             type, state, body, created_at FROM messages WHERE task_id=?1 ORDER BY id",
        )?;
        let x = stmt.query_map(params![tid], row_to_msg)?.collect::<rusqlite::Result<Vec<_>>>()?; x
    } else if let Some(sid) = since_id {
        let mut stmt = conn.prepare(
            "SELECT id, task_id, sender_team, sender_alias, recipient_team, recipient_alias, \
             type, state, body, created_at FROM messages WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
        )?;
        let x = stmt.query_map(params![sid, limit], row_to_msg)?.collect::<rusqlite::Result<Vec<_>>>()?; x
    } else {
        let mut stmt = conn.prepare(
            "SELECT id, task_id, sender_team, sender_alias, recipient_team, recipient_alias, \
             type, state, body, created_at FROM messages ORDER BY id DESC LIMIT ?1",
        )?;
        let mut v: Vec<Value> = stmt.query_map(params![limit], row_to_msg)?.collect::<rusqlite::Result<Vec<_>>>()?;
        v.reverse();
        v
    };

    // annotate with read_by (bulk fetch to avoid N+1)
    if !msgs.is_empty() {
        let ids: Vec<i64> = msgs.iter().filter_map(|m| m["id"].as_i64()).collect();
        let placeholders = (1..=ids.len())
            .map(|i| format!("?{}", i))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT message_id, reader_team || '/' || reader_alias FROM receipts \
             WHERE message_id IN ({}) ORDER BY message_id, read_at",
            placeholders
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            }) {
                let receipts: Vec<(i64, String)> = rows.flatten().collect();
                let mut by_id: HashMap<i64, Vec<String>> = HashMap::new();
                for (mid, reader) in receipts {
                    by_id.entry(mid).or_default().push(reader);
                }
                for msg in &mut msgs {
                    let mid = msg["id"].as_i64().unwrap_or(0);
                    if let Some(readers) = by_id.get(&mid) {
                        msg["read_by"] = json!(readers);
                    }
                }
            }
        }
    }

    Ok(json!({"ok": true, "count": msgs.len(), "messages": msgs}))
}

// task rollup — latest state per task_id, using first message for from/to/type.
// bounded: default filter is 'open' + a row LIMIT + a per-task body preview, so the
// result stays small (the old default returned every task, all teams — a 2.2M blob).
// first and last message of every thread; the GROUP BY reads idx_messages_task
const TASKS_BASE: &str = "SELECT fm.task_id, fm.type, lm.state, \
            fm.sender_team, fm.sender_alias, fm.recipient_team, fm.recipient_alias, \
            lm.body, lm.created_at \
            FROM messages fm \
            INNER JOIN (SELECT task_id, MIN(id) first_id, MAX(id) last_id \
                        FROM messages GROUP BY task_id) agg ON fm.id = agg.first_id \
            INNER JOIN messages lm ON lm.id = agg.last_id";

fn tool_tasks(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let filter = args["filter"].as_str().unwrap_or("open"); // was "all"
    let limit  = args["limit"].as_i64().unwrap_or(50).clamp(1, 1000);
    let base = TASKS_BASE;

    let mut tasks: Vec<Value> = match filter {
        "open" => {
            // 'info' is a status state, not open work — must match doctor's open_tasks count
            let sql = format!("{} WHERE lm.state NOT IN ({}) ORDER BY lm.created_at DESC LIMIT ?1", base, hygiene::not_open_sql());
            let mut stmt = conn.prepare(&sql)?;
            let x = stmt.query_map(params![limit], task_row)?.collect::<rusqlite::Result<Vec<_>>>()?; x
        }
        "mine" => {
            let sql = format!("{} WHERE fm.sender_team=?1 AND fm.sender_alias=?2 ORDER BY lm.created_at DESC LIMIT ?3", base);
            let mut stmt = conn.prepare(&sql)?;
            let x = stmt.query_map(params![team, alias, limit], task_row)?.collect::<rusqlite::Result<Vec<_>>>()?; x
        }
        "for-me" | "for_me" => {
            let sql = format!(
                "{} WHERE (fm.recipient_team=?1 AND (fm.recipient_alias=?2 OR fm.recipient_alias='*')) \
                 OR fm.recipient_team='*' ORDER BY lm.created_at DESC LIMIT ?3",
                base
            );
            let mut stmt = conn.prepare(&sql)?;
            let x = stmt.query_map(params![team, alias, limit], task_row)?.collect::<rusqlite::Result<Vec<_>>>()?; x
        }
        _ => { // "all"
            let sql = format!("{} ORDER BY lm.created_at DESC LIMIT ?1", base);
            let mut stmt = conn.prepare(&sql)?;
            let x = stmt.query_map(params![limit], task_row)?.collect::<rusqlite::Result<Vec<_>>>()?; x
        }
    };

    // keep each rollup row compact — the full thread is available via peek --task-id
    for t in &mut tasks {
        if let Some(b) = t["body"].as_str() {
            if b.chars().count() > 200 { t["body"] = json!(ellipsis(b, 200)); }
        }
    }

    Ok(json!({"ok": true, "count": tasks.len(), "filter": filter, "limit": limit, "tasks": tasks}))
}

fn tool_prune(conn: &Connection, args: &Value) -> rusqlite::Result<Value> {
    let guests_only = args["guests"].as_bool().unwrap_or(false);
    if guests_only {
        // force-expire: treat all guests as past TTL, or only those already expired
        if args["all"].as_bool().unwrap_or(false) {
            conn.execute(
                "UPDATE peers SET expires_at=0 WHERE ephemeral != 0 OR team=?1",
                params![GUEST_TEAM],
            )?;
        }
        let n = expire_guests(conn)?;
        return Ok(json!({"ok": true, "deleted_guests": n, "guests": true}));
    }
    let days   = args["days"].as_i64().unwrap_or(30).max(1);
    let cutoff = now_ms() - days * 86_400_000;
    let n = conn.execute("DELETE FROM messages WHERE created_at < ?1", params![cutoff])?;
    conn.execute(
        "DELETE FROM receipts WHERE message_id NOT IN (SELECT id FROM messages)",
        [],
    )?;
    let gone = expire_guests(conn).unwrap_or(0);
    Ok(json!({"ok": true, "deleted": n, "days": days, "deleted_guests": gone}))
}

// the identity a repo's .mcp.json configures the agent-bus server to run as
fn mcp_identity(mcp_path: &Path) -> Option<(String, String)> {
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
    // prefer our managed block, so a user note mentioning an identity cannot win
    let s = match file.find(BLOCK_START) {
        Some(b) => &file[b..],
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
fn discover_identity(cwd: &Path) -> Option<(String, String)> {
    identity_from_settings(cwd).or_else(|| identity_from_bootstrap(cwd))
}

fn session_hook_polls(path: &Path) -> bool {
    let Ok(s) = fs::read_to_string(path) else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return false };
    v["hooks"]["SessionStart"].as_array().map(|entries| entries.iter().any(|entry| {
        entry["hooks"].as_array().map(|hooks| hooks.iter().any(|hook| {
            hook["command"].as_str().map(|cmd| cmd.contains("agent-bus poll")).unwrap_or(false)
        })).unwrap_or(false)
    })).unwrap_or(false)
}

fn session_hook_is_canonical(path: &Path, team: &str, alias: &str) -> bool {
    let Ok(s) = fs::read_to_string(path) else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return false };
    let expected = repo_hook_command(team, alias);
    let commands: Vec<&str> = v["hooks"]["SessionStart"].as_array().into_iter()
        .flatten()
        .flat_map(|entry| entry["hooks"].as_array().into_iter().flatten())
        .filter_map(|hook| hook["command"].as_str())
        .filter(|command| is_repo_bus_hook(command))
        .collect();
    commands.len() == 1 && commands[0] == expected
}

// is this dir actually an agent-bus repo? judged by real config (an agent-bus
// .mcp.json entry, or a recoverable identity), NOT a stray "agent-bus" substring —
// so a global `doctor --quiet` stays silent in unrelated projects (e.g. a home dir
// whose settings just allow the agent-bus MCP tools)
fn is_agentbus_repo(cwd: &Path) -> bool {
    mcp_identity(&cwd.join(".mcp.json")).is_some() || discover_identity(cwd).is_some()
}

fn global_settings_path() -> PathBuf { home_dir().join(".claude").join("settings.json") }

// merge a "agent-bus doctor --quiet" SessionStart hook into a global settings file,
// preserving every other setting and hook. returns false if it was already there.
fn add_global_hook(path: &Path) -> bool {
    let cmd = "agent-bus doctor --quiet";
    let mut root: Value = fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    if !root.is_object() { root = json!({}); }
    let present = root["hooks"]["SessionStart"].as_array().map(|arr| arr.iter().any(|e| {
        e["hooks"].as_array().map(|h| h.iter().any(|hk|
            hk["command"].as_str().map(|c| c.contains("agent-bus doctor")).unwrap_or(false)
        )).unwrap_or(false)
    })).unwrap_or(false);
    if present { return false; }

    if !root["hooks"].is_object() { root["hooks"] = json!({}); }
    let mut starts = root["hooks"]["SessionStart"].as_array().cloned().unwrap_or_default();
    starts.push(json!({"hooks": [{"type": "command", "command": cmd}]}));
    root["hooks"]["SessionStart"] = json!(starts);
    if path.exists() { let _ = fs::copy(path, path.with_extension("json.bak")); }
    if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
    fs::write(path, serde_json::to_string_pretty(&root).unwrap() + "\n").expect("write global settings.json");
    true
}

fn global_hook_present() -> bool {
    let Ok(s) = fs::read_to_string(global_settings_path()) else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return false };
    v["hooks"]["SessionStart"].as_array().map(|arr| arr.iter().any(|e| {
        e["hooks"].as_array().map(|h| h.iter().any(|hk|
            hk["command"].as_str().map(|c| c.contains("agent-bus doctor")).unwrap_or(false)
        )).unwrap_or(false)
    })).unwrap_or(false)
}

// detect (and with fix, reconcile) bus state left dangling by deletions/renames:
//   - open tasks addressed to a recipient that is no longer a registered peer
//   - cursors belonging to a peer that no longer exists
fn tool_sync(conn: &Connection, fix: bool) -> rusqlite::Result<Value> {
    let mut orphans: Vec<Value> = vec![];
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT a.task_id, fm.recipient_team, fm.recipient_alias, \
                    fm.sender_team, fm.sender_alias, lm.state \
             FROM messages fm \
             JOIN (SELECT task_id, MIN(id) fid, MAX(id) lid FROM messages GROUP BY task_id) a ON fm.id=a.fid \
             JOIN messages lm ON lm.id=a.lid \
             WHERE lm.state NOT IN ({}) AND fm.recipient_alias<>'*'",
            hygiene::not_open_sql()
        ))?;
        let rows = stmt.query_map([], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?,
        )))?;
        for (task_id, rt, ra, st, sa, state) in rows.flatten() {
            // ticket addresses (alias~t-id) are answered through a pool, not a registered peer
            if !pool::is_pool_team(&rt) && !ra.contains('~') && !peer_exists(conn, &rt, &ra) {
                orphans.push(json!({
                    "task_id": task_id, "to": format!("{}/{}", rt, ra),
                    "from": format!("{}/{}", st, sa), "state": state,
                    "_st": st, "_sa": sa,
                }));
            }
        }
    }

    let mut dead: Vec<Value> = vec![];
    {
        let mut stmt = conn.prepare("SELECT team, alias FROM cursors")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for (t, a) in rows.flatten() {
            // pool cursors belong to sessions, not peers (pool members expire on their own)
            if !pool::is_pool_team(&t) && !peer_exists(conn, &t, &a) {
                dead.push(json!({"team": t, "alias": a}));
            }
        }
    }

    let (mut failed, mut pruned) = (0u64, 0u64);
    let mut expired_guests = 0u64;
    if fix {
        expired_guests = expire_guests(conn).unwrap_or(0);
        for o in &orphans {
            // append a terminal 'failed' back to the sender so they stop waiting
            insert_message(
                conn,
                ("bus", "sync"),
                (o["_st"].as_str().unwrap_or(""), o["_sa"].as_str().unwrap_or("")),
                Some(o["task_id"].as_str().unwrap_or("")),
                "task",
                Some("failed"),
                &format!("auto-failed by sync: recipient {} is no longer registered", o["to"].as_str().unwrap_or("?")),
            )?;
            // a ring for a sender that is not registered would only leave an orphan flag file
            if peer_exists(conn, o["_st"].as_str().unwrap_or(""), o["_sa"].as_str().unwrap_or("")) {
                touch_doorbell(conn, o["_st"].as_str().unwrap_or(""), o["_sa"].as_str().unwrap_or(""), "bus", "sync");
            }
            failed += 1;
        }
        for d in &dead {
            pruned += conn.execute(
                "DELETE FROM cursors WHERE team=?1 AND alias=?2",
                params![d["team"].as_str().unwrap_or(""), d["alias"].as_str().unwrap_or("")],
            )? as u64;
        }
    }

    // strip internal fields from the reported orphans
    let orphans_out: Vec<Value> = orphans.iter().map(|o| json!({
        "task_id": o["task_id"], "to": o["to"], "from": o["from"], "state": o["state"]
    })).collect();

    Ok(json!({
        "ok": true, "fixed": fix,
        "orphaned_tasks": orphans_out, "dead_cursors": dead,
        "failed_tasks": failed, "pruned_cursors": pruned,
        "expired_guests": expired_guests,
    }))
}

fn tool_unregister(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let target_team  = args["team"].as_str().unwrap_or(team);
    let target_alias = args["alias"].as_str()
        .or_else(|| args["as"].as_str())
        .unwrap_or(alias);
    let n = conn.execute(
        "DELETE FROM peers WHERE team=?1 AND alias=?2",
        params![target_team, target_alias],
    )?;
    Ok(json!({"ok": true, "removed": n > 0, "id": format!("{}/{}", target_team, target_alias)}))
}

fn tool_peers(conn: &Connection, my_team: &str, args: &Value) -> rusqlite::Result<Value> {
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
fn list_teams(conn: &Connection) -> Vec<(String, i64)> {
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

fn peer_exists(conn: &Connection, team: &str, alias: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM peers WHERE team=?1 AND alias=?2",
        params![team, alias],
        |_| Ok(()),
    )
    .optional()
    .map(|o| o.is_some())
    .unwrap_or(false)
}

fn all_peer_ids(conn: &Connection) -> Vec<String> {
    let mut stmt = match conn.prepare("SELECT team || '/' || alias FROM peers ORDER BY team, alias") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map([], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

fn peer_ids_for_alias(conn: &Connection, alias: &str) -> Vec<String> {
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

fn ensure_team(conn: &Connection, name: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO teams(name, created_at) VALUES(?1, ?2)",
        params![name, now_ms()],
    )?;
    Ok(())
}

fn team_row_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row("SELECT 1 FROM teams WHERE name=?1", params![name], |_| Ok(()))
        .optional().map(|o| o.is_some()).unwrap_or(false)
}

// team CRUD: create/read(=peers,teams)/update(rename)/delete
fn tool_create_team(conn: &Connection, name: &str) -> rusqlite::Result<Value> {
    if !valid_name(name) {
        return Ok(json!({"ok": false, "error": "team name must be non-empty, no spaces or '/'"}));
    }
    if team_row_exists(conn, name) {
        return Ok(json!({"ok": false, "error": format!("team '{}' already exists", name)}));
    }
    ensure_team(conn, name)?;
    Ok(json!({"ok": true, "created": true, "team": name}))
}

fn tool_delete_team(conn: &Connection, name: &str, force: bool) -> rusqlite::Result<Value> {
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

fn tool_rename_team(conn: &Connection, from: &str, to: &str) -> rusqlite::Result<Value> {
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
    tx.commit()?;
    Ok(json!({"ok": true, "renamed": true, "from": from, "to": to, "agents": n}))
}
fn list_aliases(conn: &Connection, team: &str) -> Vec<String> {
    let mut stmt = match conn.prepare("SELECT alias FROM peers WHERE team=?1 ORDER BY alias") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(params![team], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

fn call_tool(conn: &Connection, team: &str, alias: &str, name: &str, args: &Value) -> Value {
    if release::is_write_tool(name, args) {
        if let Some(r) = release::old_code_refusal(conn, env!("CARGO_PKG_VERSION")) { return r; }
    }
    let before = (log::enabled() && name == "poll").then(|| log::cursors(conn, team, alias));
    let r: rusqlite::Result<Value> = match name {
        "guest"             => tool_guest(conn, team, alias, args),
        "register" if args["ephemeral"].as_bool().unwrap_or(false)
                            => tool_guest(conn, team, alias, args),
        "register"          => tool_register(conn, team, alias, args),
        "send"              => match hygiene::validate_send(args) {
                                   Some(refusal) => Ok(refusal),
                                   None          => pool::send(conn, team, alias, args),
                               },
        "poll"              => pool::poll(conn, team, alias),
        "pool_join"         => pool::tool_pool_join(conn, team, alias, args),
        "pool"              => pool::tool_pool(conn, team, alias),
        "pool_role"         => pool::tool_pool_role(conn, team, alias, args),
        "help"              => Ok(pool::tool_help(args)),
        "peek" | "history"  => tool_peek(conn, args),
        "tasks"             => tool_tasks(conn, team, alias, args),
        "peers"             => tool_peers(conn, team, args),
        "prune"             => tool_prune(conn, args),
        "unregister"        => tool_unregister(conn, team, alias, args),
        "sync"              => tool_sync(conn, args["fix"].as_bool().unwrap_or(false)),
        "create-team"       => tool_create_team(conn, args["name"].as_str().unwrap_or("")),
        "delete-team"       => tool_delete_team(conn, args["name"].as_str().unwrap_or(""), args["force"].as_bool().unwrap_or(false)),
        "rename-team"       => tool_rename_team(conn, args["from"].as_str().unwrap_or(""), args["to"].as_str().unwrap_or("")),
        _ => return json!({"ok": false, "error": format!("unknown tool: {}", name)}),
    };
    let mut out = match r {
        Ok(v)  => v,
        Err(e) => json!({"ok": false, "error": e.to_string()}),
    };
    wake::annotate(name, &mut out);
    log::tool(conn, team, alias, name, args, &out, before.as_ref());
    out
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

fn tools_list() -> Value {
    json!([
        {
            "name": "register",
            "description": "Register/refresh THIS agent in the bus. Call once at session start, then immediately call poll to drain backlog. Set ephemeral=true to claim a tmp/ guest identity instead (only when boot identity is default/unknown or default/cli).",
            "inputSchema": {"type":"object","properties":{
                "card": {"type":"string","description":"capability blurb (Agent Card)"},
                "ephemeral": {"type":"boolean","description":"if true, claim a tmp/ guest mailbox (same as the guest tool)"},
                "as": {"type":"string","description":"optional guest alias suggestion when ephemeral=true"},
                "ttl": {"type":"integer","description":"guest TTL hours when ephemeral=true (default 4, max 168)"}
            }}
        },
        {
            "name": "guest",
            "description": "Claim an ephemeral tmp/<alias> mailbox for this session. Only when boot identity is default/unknown, default/cli, or already tmp/*. Rebinds the MCP process identity on success. Guests may DM durable peers with full team/alias addressing; no broadcast, no guest-to-guest. Returns doorbell command + shell exports.",
            "inputSchema": {"type":"object","properties":{
                "card": {"type":"string","description":"capability blurb"},
                "as": {"type":"string","description":"optional alias suggestion (server uniques on conflict)"},
                "alias": {"type":"string","description":"alias for 'as'"},
                "ttl": {"type":"integer","description":"TTL hours (default 4, max 168)"}
            }}
        },
        {
            "name": "send",
            "description": "Send a message: the text goes in body (there is no message parameter). to: alias (same team), 'team/alias' (cross-team), 'team:NAME' (broadcast), 'all' (my team), '*' (global). Pool addresses (sessions of this same repo, see pool_join): 'pool:<name>' for one session, 'pool:*' for all the others. A message that ends with a reply line gives a ticket address ('team/alias~t-<id>'); send your answer there, once. Anything sent after the first reply goes to the sender's repo instead. If this session is a pool worker (another session is master), an external send carries a one-shot ticket so the reply comes back to you; workers can't broadcast. type='task' for work requests with lifecycle tracking. If the recipient is not a registered peer the reply carries recipient_registered=false plus known_peers — re-check peers before assuming an agent is absent, since agents join dynamically. A refusal carries why, next (what to call) and read (manual section).",
            "inputSchema": {"type":"object","required":["to","body"],"properties":{
                "to":      {"type":"string"},
                "body":    {"type":"string"},
                "type":    {"type":"string","enum":["task","status","message"]},
                "state":   {"type":"string","enum":["submitted","working","completed","failed","info"]},
                "task_id": {"type":"string","description":"reuse to update an existing task"}
            }}
        },
        {
            "name": "poll",
            "description": "Fetch new messages since last poll; advances cursor. Call it after pool_join at session start, on every BUS: or POOL: ping, and once when a doorbell Monitor expires (repos without wake hooks). Excludes broadcast self-echo. Writes receipts. After pool_join each message has a channel: external (repo mail, master only), pool (other sessions of this repo) or ticket (a one-shot reply to you). A worker never gets external mail; external_withheld says how much waits for the master. If role_changed is present, your role just changed: follow its next list.",
            "inputSchema": {"type":"object","properties":{
                "ack": {"type":"string","description":"optional, ignored — reserved; lets clients emit a well-formed arg"}
            }}
        },
        {
            "name": "peek",
            "description": "Read-only view of recent messages or a task thread. Does NOT advance cursor or write receipts. Shows read_by list per message.",
            "inputSchema": {"type":"object","properties":{
                "limit":    {"type":"integer","description":"max messages (default 50, max 1000)"},
                "task_id":  {"type":"string","description":"return full thread for this task_id"},
                "since_id": {"type":"integer","description":"return messages with id > since_id"}
            }}
        },
        {
            "name": "tasks",
            "description": "Task rollup: one row per task_id showing latest state, newest first. Bounded (default filter=open, limit=50, bodies previewed) — use peek(task_id) for a full thread. filter: all|open|mine|for-me",
            "inputSchema": {"type":"object","properties":{
                "filter": {"type":"string","enum":["all","open","mine","for-me"],"description":"default: open"},
                "limit":  {"type":"integer","description":"max task rows (default 50, max 1000)"}
            }}
        },
        {
            "name": "peers",
            "description": "List agents in my team (default), a named team, or everyone (team='*'). unread=true adds unread count per peer. Agents join at any time, so an earlier roster is stale: re-call with team='*' before deciding a peer is absent. Mail to an identity nobody holds yet is delivered once an agent registers under it.",
            "inputSchema": {"type":"object","properties":{
                "team":   {"type":"string","description":"team name or '*' for all"},
                "unread": {"type":"boolean","description":"include unread message count per peer"}
            }}
        },
        {
            "name": "prune",
            "description": "Delete messages older than N days (default 30). Also drops expired guest peers. Pass guests=true to only prune guests (all=true force-expires every guest).",
            "inputSchema": {"type":"object","properties":{
                "days": {"type":"integer","description":"messages older than this many days are deleted"},
                "guests": {"type":"boolean","description":"if true, only expire guest peers"},
                "all": {"type":"boolean","description":"with guests=true, force-expire every guest"}
            }}
        },
        {
            "name": "pool_join",
            "description": "Join the pool of this repo: the private channel shared by every Claude session running in this repo or its worktrees. Call it at session start, after register. Returns your name (from the session title set with /rename, or a short id), your role and the exact doorbell commands to arm. Roles: master (the one session that reads and answers the repo's external mail), worker (sees only the pool) or unassigned (no master set; the repo behaves like before pools). Arm every command in doorbells (the server instructions say how). Call again after the user renames the session.",
            "inputSchema": {"type":"object","properties":{
                "name": {"type":"string","description":"optional fixed name; overrides the session title until another name is given"}
            }}
        },
        {
            "name": "pool",
            "description": "Show this repo's pool: members, their roles, who is master and since when. Read-only.",
            "inputSchema": {"type":"object","properties":{}}
        },
        {
            "name": "pool_role",
            "description": "Change who is master of this repo's pool. ONLY call this when the user explicitly asks in this session (e.g. 'become master', 'give master to api'); never decide it yourself. take: this session becomes master. give: the current master hands the role to the session named in to, with an optional note for it. release: the master steps down and the repo goes back to no master. Every change is announced to the whole pool; the old master's external doorbell stops on its own.",
            "inputSchema": {"type":"object","required":["action"],"properties":{
                "action": {"type":"string","enum":["take","give","release"]},
                "to":     {"type":"string","description":"session name, for give"},
                "note":   {"type":"string","description":"handover note for the new master (open threads, waiting replies)"}
            }}
        },
        {
            "name": "help",
            "description": "The agent-bus manual for a topic (default: pools). bus: the session protocol in full (start, doorbells, addressing, tickets, peers). pools: master/worker roles and errors. release: installs, running binaries, min-version. Errors point at it with read: agent-bus help <topic>#<section>.",
            "inputSchema": {"type":"object","properties":{
                "topic": {"type":"string","description":"bus, pools or release"}
            }}
        },
        {
            "name": "unregister",
            "description": "Remove a peer from the registry. Defaults to self. Specify team/alias to remove another agent.",
            "inputSchema": {"type":"object","properties":{
                "team":  {"type":"string","description":"team of the peer to remove (default: my team)"},
                "alias": {"type":"string","description":"alias of the peer to remove (default: me)"}
            }}
        }
    ])
}

// ---------------------------------------------------------------- MCP stdio server
// team/alias are process-local and may rebind after a successful guest claim.
fn handle(conn: &Connection, team: &mut String, alias: &mut String, req: &Value) -> Option<Value> {
    let method = req["method"].as_str().unwrap_or("");
    let id     = req.get("id").cloned();
    let params = &req["params"];
    match method {
        "initialize" => {
            let proto = mcp::negotiate(params["protocolVersion"].as_str());
            Some(json!({"jsonrpc":"2.0","id":id,"result":{
                "protocolVersion": proto,
                "capabilities":    {"tools":{}},
                "serverInfo":      {"name":"agent-bus","version":env!("CARGO_PKG_VERSION")},
                "instructions":    mcp::instructions_for(team, alias, wake::wired_here())
            }}))
        }
        "notifications/initialized" | "initialized" => None,
        "ping" => Some(json!({"jsonrpc":"2.0","id":id,"result":{}})),
        "tools/list" => Some(json!({"jsonrpc":"2.0","id":id,"result":{"tools":tools_list()}})),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            pool::note_session(conn, team, alias);
            let out  = call_tool(conn, team, alias, name, &args);
            // successful guest claim rebinds this MCP process identity
            let is_guest_claim = name == "guest"
                || (name == "register" && args["ephemeral"].as_bool().unwrap_or(false));
            if is_guest_claim && out["ok"].as_bool().unwrap_or(false) {
                if let (Some(t), Some(a)) = (out["team"].as_str(), out["alias"].as_str()) {
                    *team = t.to_string();
                    *alias = a.to_string();
                    eprintln!("[agent-bus] guest claim rebind -> {}/{}", team, alias);
                }
            }
            let is_err = !out["ok"].as_bool().unwrap_or(true);
            Some(json!({"jsonrpc":"2.0","id":id,"result":{
                "content": [{"type":"text","text":out.to_string()}],
                "isError": is_err
            }}))
        }
        _ => {
            if id.is_some() {
                Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("method not found: {}",method)}}))
            } else {
                None
            }
        }
    }
}

fn serve() {
    let mut team = team_env();
    let mut alias = alias_env();
    let conn = open_db();
    eprintln!("[agent-bus] serve {}/{} db={}", team, alias, db_path().display());
    let me = release::ProcInfo::current("serve", &format!("{}/{}", team, alias));
    release::serve_heartbeat(me.clone());
    let stdin = io::stdin();
    let mut out = io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l)  => l,
            Err(_) => break,
        };
        let line = line.trim();
        if line.is_empty() { continue; }
        if let Some(mut resp) = mcp::respond(line, |req| handle(&conn, &mut team, &mut alias, req)) {
            if let Some(note) = release::serve_stale_note(&me) { release::annotate_stale(&mut resp, &note); }
            let _ = writeln!(out, "{}", resp);
            let _ = out.flush();
        }
    }
    release::remove_proc(&conn, me.pid);
}

// ---------------------------------------------------------------- CLI client
// bare CLI (no --team/--as, no env) still has to find the repo's identity: MCP tools
// get env from .mcp.json at spawn time, but `agent-bus whoami` / poll / send from a shell
// do not. fall through to cwd evidence so a shell in the repo is not silently default/cli.
fn cwd_identity() -> Option<(String, String)> {
    let cwd = std::env::current_dir().ok()?;
    mcp_identity(&cwd.join(".mcp.json")).or_else(|| discover_identity(&cwd))
}

fn cli_team(flags: &HashMap<String, String>) -> String {
    if let Some(t) = flags.get("team") { return t.clone(); }
    if let Ok(t) = std::env::var("AGENT_BUS_TEAM") { return t; }
    if let Some((t, _)) = cwd_identity() { return t; }
    "default".into()
}
fn cli_alias(flags: &HashMap<String, String>) -> String {
    if let Some(a) = flags.get("as").or_else(|| flags.get("alias")) { return a.clone(); }
    if let Ok(a) = std::env::var("AGENT_BUS_ALIAS") { return a; }
    if let Some((_, a)) = cwd_identity() { return a; }
    "cli".into()
}

fn cli_identity_sources(flags: &HashMap<String, String>) -> (&'static str, &'static str) {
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

fn valid_name(s: &str) -> bool { !s.is_empty() && !s.contains(char::is_whitespace) && !s.contains('/') && !s.contains('~') }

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

fn cli_install_hook(_flags: &HashMap<String, String>) {
    let path = global_settings_path();
    let existed = path.exists();
    if add_global_hook(&path) {
        println!("● installed global SessionStart hook → {}", path.display());
        println!("  runs `agent-bus doctor --quiet` at every session start — silent unless it finds config drift");
        if existed { println!("  backup: {}", path.with_extension("json.bak").display()); }
    } else {
        println!("• global drift hook already present in {}", path.display());
    }
}

fn lock_path(team: &str, alias: &str) -> PathBuf {
    inbox_dir().join(team).join(format!("{}.watcher.pid", alias))
}

fn read_flag_count(path: &Path) -> i64 {
    fs::read_to_string(path).ok()
        .and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0)
}

fn watcher_pid(path: &Path) -> Option<i32> {
    fs::read_to_string(path).ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
}

fn ring_doorbell(team: &str, alias: &str) {
    println!("BUS: new mail for {}/{} — call agent-bus poll()", team, alias);
}

#[cfg(test)]
fn watch_doorbell<F: FnMut()>(
    flag: &Path,
    lock: &Path,
    pid: i32,
    tick: std::time::Duration,
    ring: F,
) {
    watch_doorbell_guarded(flag, lock, pid, tick, ring, || None)
}

// stop() returning Some(line) ends the watch after printing that line; it runs before
// the lock check so a replaced master learns why, even if the new master already took
// over the external doorbell lock
fn watch_doorbell_guarded<F: FnMut(), G: FnMut() -> Option<String>>(
    flag: &Path,
    lock: &Path,
    pid: i32,
    tick: std::time::Duration,
    ring: F,
    stop: G,
) {
    watch_count(lock, pid, tick, || read_flag_count(flag), ring, stop)
}

fn watch_count<C: FnMut() -> i64, F: FnMut(), G: FnMut() -> Option<String>>(
    lock: &Path,
    pid: i32,
    tick: std::time::Duration,
    mut count: C,
    mut ring: F,
    mut stop: G,
) {
    let _ = fs::write(lock, pid.to_string());
    let mut last = count();
    if last > 0 { ring(); }

    loop {
        std::thread::sleep(tick);
        if let Some(line) = stop() {
            println!("{}", line);
            if watcher_pid(lock) == Some(pid) { let _ = fs::remove_file(lock); }
            return;
        }
        if watcher_pid(lock) != Some(pid) { return; }
        let cur = count();
        if cur > last { ring(); }
        last = cur;
    }
}

// one watcher owns each identity. takeover changes the lock owner; the old watcher sees
// that on its next tick and exits 0 instead of turning normal replacement into exit 143
fn cli_doorbell(flags: &HashMap<String, String>, pos: &[String]) {
    let team  = cli_team(flags);
    let alias = cli_alias(flags);
    let once  = flags.contains_key("once") || pos.first().map(|s| s == "check").unwrap_or(false);
    let tick  = std::time::Duration::from_millis(2000);

    // pool doorbell: one per session, keyed by session id under the repo's pool
    if let Some(sid) = flags.get("session") {
        // counted from the db, not a flag file: a ticket reply sent by an older
        // agent-bus rings the wrong flag, so only the db sees it
        let pk = pool::pool_key(&team, &alias);
        if let Some(p) = lock_path(&pk, sid).parent() { fs::create_dir_all(p).ok(); }
        let conn = open_db();
        let ring = || println!("POOL: new message in the pool of {}/{} — call agent-bus poll()", team, alias);
        if once {
            if pool::session_unread(&conn, &team, &alias, sid) > 0 { ring(); }
            return;
        }
        let mut hb = release::Heartbeat::start("doorbell", &format!("{}/{}", team, alias));
        watch_count(
            &lock_path(&pk, sid),
            std::process::id() as i32,
            tick,
            || pool::session_unread(&conn, &team, &alias, sid),
            ring,
            || hb.tick(),
        );
        return;
    }

    let flag = flag_path(&team, &alias);
    if let Some(p) = flag.parent() { fs::create_dir_all(p).ok(); }

    // external mail belongs to the pool's master once one is set
    if let Some(line) = pool::external_fence(&team, &alias) {
        if !once { println!("{}", line); }
        return;
    }

    // startup checks must not displace the persistent watcher
    if once {
        if read_flag_count(&flag) > 0 { ring_doorbell(&team, &alias); }
        return;
    }

    let lock = lock_path(&team, &alias);
    let (t, a) = (team.clone(), alias.clone());
    let mut hb = release::Heartbeat::start("doorbell", &format!("{}/{}", team, alias));
    watch_doorbell_guarded(
        &flag,
        &lock,
        std::process::id() as i32,
        tick,
        || ring_doorbell(&team, &alias),
        move || pool::external_fence(&t, &a).or_else(|| hb.tick()),
    );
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
fn cli_doctor(flags: &HashMap<String, String>) {
    let cwd = std::env::current_dir().unwrap_or_default();
    // a global SessionStart hook runs `doctor --quiet` in EVERY repo; stay silent and
    // do nothing in projects that aren't agent-bus repos
    if flags.contains_key("quiet") && !is_agentbus_repo(&cwd) { return; }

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
        .or_else(|| discover_identity(&cwd))
        .or_else(|| mcp_identity(&mcp));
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
    for art in ["CLAUDE.local.md", ".mcp.json"] {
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

// ---------------------------------------------------------------- installer / wizard
fn prompt(label: &str, default: &str) -> String {
    print!("{} [{}]: ", label, default);
    io::stdout().flush().ok();
    let mut s = String::new();
    io::stdin().read_line(&mut s).ok();
    let s = s.trim();
    if s.is_empty() { default.to_string() } else { s.to_string() }
}
fn choose(label: &str, options: &[&str], default: &str) -> String {
    println!("{}:", label);
    for (i, o) in options.iter().enumerate() {
        println!("  {}. {}{}", i + 1, o, if *o == default { " (default)" } else { "" });
    }
    let pick = prompt("  choose", default);
    if let Ok(n) = pick.parse::<usize>() {
        if n >= 1 && n <= options.len() {
            return options[n - 1].to_string();
        }
    }
    pick
}

fn is_tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}
// ctrl-c / esc must leave the wizard, not silently accept the default
fn abort_prompt(err: &InquireError) -> ! {
    match err {
        InquireError::OperationInterrupted => eprintln!("\naborted (ctrl-c) — nothing written."),
        _                                  => eprintln!("\ncanceled — nothing written."),
    }
    std::process::exit(130);
}
fn is_abort(e: &InquireError) -> bool {
    matches!(e, InquireError::OperationInterrupted | InquireError::OperationCanceled)
}

fn ask_select(label: &str, options: &[String], default: &str, help: Option<&str>) -> String {
    if is_tty() {
        let start = options.iter().position(|o| o == default).unwrap_or(0);
        let mut s = Select::new(label, options.to_vec()).with_starting_cursor(start);
        if let Some(h) = help { s = s.with_help_message(h); }
        match s.prompt() {
            Ok(v)                    => v,
            Err(e) if is_abort(&e)   => abort_prompt(&e),
            Err(_)                   => default.to_string(),
        }
    } else {
        let refs: Vec<&str> = options.iter().map(|s| s.as_str()).collect();
        choose(label, &refs, default)
    }
}
fn ask_text(label: &str, default: &str, help: Option<&str>) -> String {
    if is_tty() {
        let mut t = Text::new(label).with_default(default);
        if let Some(h) = help { t = t.with_help_message(h); }
        match t.prompt() {
            Ok(s) if !s.trim().is_empty() => s,
            Ok(_)                         => default.to_string(),
            Err(e) if is_abort(&e)        => abort_prompt(&e),
            Err(_)                        => default.to_string(),
        }
    } else {
        prompt(label, default)
    }
}

fn guess_identity(name: &str) -> (String, String) {
    match name.split_once('-') {
        Some((t, a)) if !t.is_empty() && !a.is_empty() => (t.to_string(), a.to_string()),
        _ => ("default".to_string(), name.to_string()),
    }
}
fn basename(path: &str) -> String {
    PathBuf::from(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "agent".into())
}

fn choose_team(conn: &Connection, default: &str) -> String {
    let teams = list_teams(conn);
    if teams.is_empty() {
        return ask_text("Team (logical group)", default, Some("first team — pick a name (e.g. astrub)"));
    }
    let counts = teams.iter().map(|(t, n)| format!("{}:{}", t, n)).collect::<Vec<_>>().join("  ");
    let create = "+ create a new team".to_string();
    let mut opts: Vec<String> = teams.iter().map(|(t, _)| t.clone()).collect();
    opts.push(create.clone());
    let start = if teams.iter().any(|(t, _)| t == default) { default } else { &create };
    let chosen = ask_select("Team", &opts, start, Some(&format!("existing: {}", counts)));
    if chosen == create {
        ask_text("New team name", default, None)
    } else {
        chosen
    }
}
fn choose_alias(conn: &Connection, team: &str, default: &str) -> String {
    let al = list_aliases(conn, team);
    let help = if al.is_empty() {
        format!("first agent in '{}'", team)
    } else {
        format!("already in '{}': {}", team, al.join(", "))
    };
    let a = ask_text("Alias (this agent's name)", default, Some(&help));
    if al.iter().any(|x| x == &a) {
        println!("note: {}/{} already exists — installing reuses that identity", team, a);
    }
    a
}

fn wizard() {
    println!("◆ agent-bus setup — {}\n", version_string());
    let tool = ask_select(
        "Which tool is this for?",
        &["claude".into(), "codex".into(), "copilot".into()],
        "claude",
        Some("the agent CLI that will run this bus"),
    );
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".into());
    let repo = if tool == "claude" {
        ask_text("Target repo path", &cwd, Some("where to write .mcp.json + CLAUDE.md"))
    } else {
        cwd.clone()
    };
    let (gt, ga) = guess_identity(&basename(&repo));
    let conn = open_db();
    let team  = choose_team(&conn, &gt);
    let alias = choose_alias(&conn, &team, &ga);
    let card_raw = ask_text(
        "Capability card (optional)",
        "",
        Some("describe what this agent does — shown in 'peers' roster"),
    );
    let card: Option<String> = if card_raw.trim().is_empty() { None } else { Some(card_raw) };

    // confirm screen
    println!("\n  tool:  {}", tool);
    println!("  repo:  {}", repo);
    println!("  id:    {}/{}", team, alias);
    if let Some(ref c) = card { println!("  card:  {}", c); }
    println!();
    let confirm = ask_select(
        "Apply?",
        &["Yes — write config files".into(), "No — cancel".into()],
        "Yes — write config files",
        None,
    );
    if confirm.starts_with("No") {
        println!("aborted — no files written.");
        return;
    }

    apply_install(&tool, &team, &alias, &repo, card.as_deref());
}

fn install(flags: &HashMap<String, String>) {
    if flags.is_empty() { return wizard(); }
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".into());
    let tool = flags.get("tool").cloned().unwrap_or_else(|| {
        ask_select("Which tool is this for?", &["claude".into(), "codex".into(), "copilot".into()], "claude", None)
    });
    let repo = flags.get("repo").cloned().unwrap_or_else(|| {
        if tool == "claude" { ask_text("Target repo path", &cwd, None) } else { cwd.clone() }
    });
    let (gt, ga) = guess_identity(&basename(&repo));
    let conn  = open_db();
    let team  = flags.get("team").cloned().unwrap_or_else(|| choose_team(&conn, &gt));
    let alias = flags.get("alias").cloned().unwrap_or_else(|| choose_alias(&conn, &team, &ga));
    let card  = flags.get("card").map(|s| s.as_str());
    apply_install(&tool, &team, &alias, &repo, card);
}

// .git is a directory in a normal clone, but a file in a worktree or submodule
fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut p = start.canonicalize().ok()?;
    loop {
        if p.join(".git").exists() { return Some(p); }
        if !p.pop() { return None; }
    }
}

// config may live in any directory inside a worktree, not just the repo root —
// nothing install writes depends on .git being a sibling
fn validate_install_target(repo: &str) {
    let canon = PathBuf::from(repo).canonicalize().unwrap_or_else(|_| {
        eprintln!("error: {} does not exist", repo);
        std::process::exit(1);
    });

    if let Ok(home) = std::env::var("HOME") {
        if let Ok(home_canon) = PathBuf::from(home).canonicalize() {
            if canon == home_canon {
                eprintln!("error: refusing to write config files into your home directory");
                eprintln!("       target a specific project repo instead");
                std::process::exit(1);
            }
        }
    }

    match find_git_root(&canon) {
        None => {
            // non-git workspace: still install but warn loudly so .mcp.json / CLAUDE.local.md
            // / .claude/ aren't accidentally committed if the user git-inits this directory
            // later. AGENT_BUS_ALLOW_NO_GIT=1 silences the warning for scripting.
            let silent = std::env::var("AGENT_BUS_ALLOW_NO_GIT").ok().as_deref() == Some("1");
            if !silent {
                eprintln!("warning: {} is not inside a git repository", canon.display());
                eprintln!("         (.mcp.json / CLAUDE.local.md / .claude/ will be written here;");
                eprintln!("          if you `git init` later, exclude them or commit only manually.)");
            }
        }
        Some(root) if root != canon => {
            println!("note: installing into a subdirectory of the repo at {}", root.display());
            println!("      launch Claude Code from {} for this identity to apply", canon.display());
        }
        Some(_) => {}
    }
}

const EXCLUDE_MARK: &str = "# agent-bus (local-only, not committed)";

// resolves through worktrees/submodules, where .git is a file rather than a directory
fn git_exclude_path(root: &Path) -> Option<PathBuf> {
    let out = std::process::Command::new("git")
        .arg("-C").arg(root)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .output()
        .ok()?;
    if !out.status.success() { return None; }
    let raw = String::from_utf8(out.stdout).ok()?;
    let p = PathBuf::from(raw.trim());
    Some(if p.is_absolute() { p } else { root.join(p) })
}

fn is_git_tracked(dir: &Path, file: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C").arg(dir)
        .args(["ls-files", "--error-unmatch", file])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// true if git would ignore this path — honours .gitignore AND .git/info/exclude
fn is_git_ignored(dir: &Path, file: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C").arg(dir)
        .args(["check-ignore", "-q", file])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// keep agent config out of the enclosing repo without touching the tracked .gitignore
fn add_git_excludes(target: &Path) {
    let Some(root) = find_git_root(target) else { return };
    let Some(excl) = git_exclude_path(&root) else { return };

    // patterns are anchored to the repo root, so a subfolder install needs its prefix
    let prefix = target.strip_prefix(&root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let pfx = if prefix.is_empty() { String::new() } else { format!("{}/", prefix) };
    // CLAUDE.md is the user's own file — only our generated artifacts get excluded
    let entries = [
        format!("/{}.mcp.json", pfx),
        format!("/{}CLAUDE.local.md", pfx),
        format!("/{}.claude/", pfx),
    ];

    let existing = fs::read_to_string(&excl).unwrap_or_default();

    // older versions excluded CLAUDE.md; it is the user's file now, so drop that
    // line if we are the ones who added it (i.e. it sits below our marker)
    let legacy = format!("/{}CLAUDE.md", pfx);
    let mut past_mark = false;
    let mut pruned_any = false;
    let pruned: String = existing
        .lines()
        .filter(|l| {
            if l.trim() == EXCLUDE_MARK { past_mark = true; return true; }
            if past_mark && l.trim() == legacy { pruned_any = true; return false; }
            true
        })
        .map(|l| format!("{}\n", l))
        .collect();

    let missing: Vec<&String> = entries
        .iter()
        .filter(|e| !pruned.lines().any(|l| l.trim() == e.as_str()))
        .collect();
    if missing.is_empty() && !pruned_any { return; }

    if let Some(parent) = excl.parent() { let _ = fs::create_dir_all(parent); }
    let mut out = pruned;
    if !out.is_empty() && !out.ends_with('\n') { out.push('\n'); }
    if !out.contains(EXCLUDE_MARK) { out.push_str(&format!("\n{}\n", EXCLUDE_MARK)); }
    for e in &missing { out.push_str(e); out.push('\n'); }

    match fs::write(&excl, out) {
        Ok(()) => {
            // stderr: doctor --repair --json must keep stdout pure json
            eprintln!("excluded agent config via {}", excl.display());
            if pruned_any { eprintln!("      dropped the stale {} exclude — that file is yours", legacy); }
        }
        Err(e) => eprintln!("warning: could not write {}: {}", excl.display(), e),
    }
}

fn apply_install(tool: &str, team: &str, alias: &str, repo: &str, card: Option<&str>) {
    validate_install_target(repo);
    let exe = release::installed_exe();
    match tool {
        "claude"  => install_claude(repo, team, alias, &exe),
        "codex"   => install_codex(team, alias, &exe),
        "copilot" => print_copilot(team, alias, &exe),
        other => {
            eprintln!("unknown tool: {} (use claude|codex|copilot)", other);
            return;
        }
    }
    let card_val = card.map(|s| s.to_string())
        .unwrap_or_else(|| format!("installed for {}", tool));
    let conn = open_db();
    let _ = tool_register(&conn, team, alias, &json!({"card": card_val}));
    println!("registered {}/{} on the bus", team, alias);
}

const BLOCK_START: &str = "<!-- agent-bus-bootstrap -->";
const BLOCK_END:   &str = "<!-- /agent-bus-bootstrap -->";

fn has_block(s: &str) -> bool { s.contains(BLOCK_START) && s.contains(BLOCK_END) }

// returns the text with our block removed; used to migrate a legacy CLAUDE.md
fn strip_block(existing: &str) -> String {
    match (existing.find(BLOCK_START), existing.find(BLOCK_END)) {
        (Some(s), Some(e)) if e > s => {
            let mut out = String::new();
            out.push_str(&existing[..s]);
            out.push_str(&existing[e + BLOCK_END.len()..]);
            out
        }
        _ => existing.to_string(),
    }
}

fn upsert_block(existing: &str, block: &str) -> String {
    let start = BLOCK_START;
    let end   = BLOCK_END;
    if let (Some(s), Some(e)) = (existing.find(start), existing.find(end)) {
        let mut out = String::new();
        out.push_str(&existing[..s]);
        out.push_str(block.trim_end());
        out.push_str(&existing[e + end.len()..]);
        out
    } else {
        format!("{}\n{}\n", existing.trim_end(), block)
    }
}

fn refresh_bootstrap(repo: &Path, team: &str, alias: &str) -> std::io::Result<bool> {
    let path = repo.join("CLAUDE.local.md");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let next = upsert_block(&existing, &bootstrap_block(team, alias));
    if next == existing { return Ok(false); }
    fs::write(path, next)?;
    Ok(true)
}

fn bootstrap_is_canonical(repo: &Path, team: &str, alias: &str) -> bool {
    let path = repo.join("CLAUDE.local.md");
    let Ok(existing) = fs::read_to_string(path) else { return false };
    upsert_block(&existing, &bootstrap_block(team, alias)) == existing
}

fn repo_hook_command(team: &str, alias: &str) -> String {
    // hook output is ambient context; polling here marks mail read before the agent acts
    format!(
        "agent-bus doctor --team {t} --as {a} --quiet; agent-bus doorbell --team {t} --as {a} --once",
        t = team, a = alias
    )
}

fn is_repo_bus_hook(command: &str) -> bool {
    command.contains("agent-bus poll")
        || command.contains("agent-bus doctor")
        || command.contains("agent-bus doorbell")
}

fn wire_session_hook(repo: &str, team: &str, alias: &str) {
    let dir  = PathBuf::from(repo).join(".claude");
    fs::create_dir_all(&dir).ok();
    let path = dir.join("settings.local.json");
    let mut root: Value = if path.exists() {
        serde_json::from_str(&fs::read_to_string(&path).unwrap_or_default()).unwrap_or(json!({}))
    } else {
        json!({})
    };
    if !root.is_object() { root = json!({}); }
    if !root["hooks"].is_object() { root["hooks"] = json!({}); }

    let hook_cmd = repo_hook_command(team, alias);
    let mut starts = Vec::new();
    for mut entry in root["hooks"]["SessionStart"].as_array().cloned().unwrap_or_default() {
        if let Some(hooks) = entry["hooks"].as_array_mut() {
            hooks.retain(|hook| {
                !hook["command"].as_str()
                    .map(is_repo_bus_hook)
                    .unwrap_or(false)
            });
            if hooks.is_empty() { continue; }
        }
        starts.push(entry);
    }
    starts.push(json!({"hooks": [{"type": "command", "command": hook_cmd}]}));

    let next = json!(starts);
    if root["hooks"]["SessionStart"] == next {
        eprintln!("• SessionStart hook already present in {}", path.display());
        return;
    }
    root["hooks"]["SessionStart"] = next;

    fs::write(&path, serde_json::to_string_pretty(&root).unwrap() + "\n").ok();
    // stderr: doctor --repair --json must keep stdout pure json
    eprintln!("wired SessionStart hook in {}", path.display());
}

// older installs put the block in CLAUDE.md, which for a tracked file leaks
// machine-specific paths into git history. pull it back out.
fn migrate_legacy_block(repo: &Path) {
    let cm = repo.join("CLAUDE.md");
    let Ok(existing) = fs::read_to_string(&cm) else { return };
    if !has_block(&existing) { return; }

    let stripped = strip_block(&existing);
    if stripped.trim().is_empty() {
        // agent-bus was the file's only content — it created it, so remove it
        match fs::remove_file(&cm) {
            Ok(())  => println!("removed {} (contained only the agent-bus block)", cm.display()),
            Err(e)  => eprintln!("warning: could not remove {}: {}", cm.display(), e),
        }
        return;
    }

    let cleaned = format!("{}\n", stripped.trim_end());
    match fs::write(&cm, cleaned) {
        Ok(()) => {
            println!("migrated the agent-bus block out of {}", cm.display());
            if is_git_tracked(repo, "CLAUDE.md") {
                println!("      CLAUDE.md is tracked — check `git diff` and commit the removal");
            }
        }
        Err(e) => eprintln!("warning: could not rewrite {}: {}", cm.display(), e),
    }
}

// write/refresh the agent-bus entry in a repo's .mcp.json, preserving other servers
fn write_mcp_config(repo: &str, team: &str, alias: &str, exe: &str) -> PathBuf {
    let mcp_path = PathBuf::from(repo).join(".mcp.json");
    let mut root: Value = if mcp_path.exists() {
        serde_json::from_str(&fs::read_to_string(&mcp_path).unwrap_or_default()).unwrap_or(json!({}))
    } else {
        json!({})
    };
    if !root.is_object()               { root = json!({}); }
    if !root["mcpServers"].is_object() { root["mcpServers"] = json!({}); }
    root["mcpServers"]["agent-bus"] = json!({
        "command": exe, "args": ["serve"],
        "env": {"AGENT_BUS_TEAM": team, "AGENT_BUS_ALIAS": alias}
    });
    fs::write(&mcp_path, serde_json::to_string_pretty(&root).unwrap() + "\n").expect("write .mcp.json");
    mcp_path
}

fn install_claude(repo: &str, team: &str, alias: &str, exe: &str) {
    let mcp_path = write_mcp_config(repo, team, alias, exe);
    println!("wrote {}", mcp_path.display());

    // the bootstrap is per-machine, so it goes in CLAUDE.local.md: loaded right
    // after CLAUDE.md and never committed
    let local = PathBuf::from(repo).join("CLAUDE.local.md");
    refresh_bootstrap(Path::new(repo), team, alias).expect("write CLAUDE.local.md");
    println!("wrote agent-bus bootstrap into {}", local.display());

    migrate_legacy_block(Path::new(repo));

    enable_mcp_setting(repo);
    wire_session_hook(repo, team, alias);
    if std::env::var("AGENT_BUS_NO_GIT_EXCLUDE").is_err() {
        if let Ok(canon) = PathBuf::from(repo).canonicalize() { add_git_excludes(&canon); }
    }
    println!("restart the Claude Code session in {} (no approval prompt — auto-enabled)", repo);
}

fn enable_mcp_setting(repo: &str) {
    let dir  = PathBuf::from(repo).join(".claude");
    fs::create_dir_all(&dir).ok();
    let path = dir.join("settings.local.json");
    let mut root: Value = if path.exists() {
        serde_json::from_str(&fs::read_to_string(&path).unwrap_or_default()).unwrap_or(json!({}))
    } else {
        json!({})
    };
    if !root.is_object() { root = json!({}); }
    let mut names = root["enabledMcpjsonServers"].as_array().cloned().unwrap_or_default();
    if !names.iter().any(|v| v == "agent-bus") {
        names.push(json!("agent-bus"));
    }
    root["enabledMcpjsonServers"] = json!(names);
    fs::write(&path, serde_json::to_string_pretty(&root).unwrap() + "\n").ok();
    println!("auto-approved agent-bus in {}", path.display());
}

fn install_codex(team: &str, alias: &str, exe: &str) {
    let path = home_dir().join(".codex").join("config.toml");
    fs::create_dir_all(path.parent().unwrap()).ok();
    let existing = fs::read_to_string(&path).unwrap_or_default();
    if existing.contains("[mcp_servers.agent-bus]") {
        println!("• {} already has [mcp_servers.agent-bus] (edit by hand to change team/alias)", path.display());
        return;
    }
    let block = format!(
        "\n[mcp_servers.agent-bus]\ncommand = \"{}\"\nargs = [\"serve\"]\nenv = {{ AGENT_BUS_TEAM = \"{}\", AGENT_BUS_ALIAS = \"{}\" }}\n",
        exe, team, alias
    );
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&path).expect("open config.toml");
    write!(f, "{}", block).expect("append config.toml");
    println!("added [mcp_servers.agent-bus] to {}", path.display());
    println!("restart Codex to load it");
}

fn print_copilot(team: &str, alias: &str, exe: &str) {
    println!("Add this MCP server to Copilot's config:");
    println!("  command: {}", exe);
    println!("  args:    [\"serve\"]");
    println!("  env:     AGENT_BUS_TEAM={}  AGENT_BUS_ALIAS={}", team, alias);
    println!("Then call poll() at the start of each turn (Copilot has no background watcher).");
}

fn bootstrap_block(team: &str, alias: &str) -> String {
    BOOTSTRAP.replace("{team}", team).replace("{alias}", alias)
}

// only a pointer: the protocol itself ships as the MCP server's instructions, so
// changing it no longer needs a fleet-wide doctor --repair. the identity line must
// keep the exact `identity `team/alias`` form identity_from_bootstrap parses.
// any older, longer block counts as drift and doctor --repair swaps it for this one
const BOOTSTRAP: &str = r#"<!-- agent-bus-bootstrap -->
## agent-bus (cross-session coordination)
This repo has the `agent-bus` MCP server, identity `{team}/{alias}`.
The agent-bus MCP server instructions describe the session protocol; `help(topic: "bus")` has the details.
If the agent-bus tools are missing, run /mcp.
<!-- /agent-bus-bootstrap -->"#;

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
        "install"             => install(&flags),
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

    fn mem() -> Connection {
        use std::sync::Once;
        static O: Once = Once::new();
        O.call_once(|| {
            let d = std::env::temp_dir().join(format!("agent-bus-test-{}", std::process::id()));
            std::env::set_var("AGENT_BUS_HOME", d);
        });
        let c = Connection::open_in_memory().unwrap();
        init_schema(&c).unwrap();
        c
    }

    #[test]
    fn same_team_task_roundtrip() {
        let c = mem();
        let r = tool_send(&c, "astrub", "sync", &json!({"to":"classic","type":"task","body":"execute Phase 7"})).unwrap();
        assert!(r["ok"].as_bool().unwrap());
        assert_eq!(r["from"].as_str().unwrap(), "astrub/sync");
        assert_eq!(r["to"].as_str().unwrap(), "astrub/classic");
        let task_id = r["task_id"].as_str().unwrap().to_string();

        let r = tool_poll(&c, "astrub", "classic").unwrap();
        assert_eq!(r["identity"].as_str().unwrap(), "astrub/classic");
        assert_eq!(r["count"].as_i64().unwrap(), 1);
        assert_eq!(r["messages"][0]["task_id"].as_str().unwrap(), task_id);
        assert_eq!(r["messages"][0]["from"].as_str().unwrap(), "astrub/sync");

        assert_eq!(tool_poll(&c, "astrub", "classic").unwrap()["count"], 0);

        tool_send(&c, "astrub", "classic", &json!({
            "to":"sync","type":"status","state":"completed","task_id":task_id,"body":"255 green"
        })).unwrap();
        let r = tool_poll(&c, "astrub", "sync").unwrap();
        assert_eq!(r["messages"][0]["state"].as_str().unwrap(), "completed");
    }

    #[test]
    fn team_isolation_and_cross_team() {
        let c = mem();
        tool_send(&c, "astrub", "sync", &json!({"to":"all","body":"team note"})).unwrap();
        assert_eq!(tool_poll(&c, "webapp", "api").unwrap()["count"], 0);
        assert_eq!(tool_poll(&c, "astrub", "classic").unwrap()["count"], 1);

        tool_send(&c, "astrub", "sync", &json!({"to":"webapp/api","body":"hi other team"})).unwrap();
        let r = tool_poll(&c, "webapp", "api").unwrap();
        assert_eq!(r["count"].as_i64().unwrap(), 1);
        assert_eq!(r["messages"][0]["from"].as_str().unwrap(), "astrub/sync");
    }

    #[test]
    fn team_broadcast_and_global() {
        let c = mem();
        tool_send(&c, "ops", "boss", &json!({"to":"team:astrub","body":"hello astrub"})).unwrap();
        assert_eq!(tool_poll(&c, "astrub", "classic").unwrap()["count"], 1);
        assert_eq!(tool_poll(&c, "ops", "boss").unwrap()["count"], 0);

        tool_send(&c, "ops", "boss", &json!({"to":"*","body":"global"})).unwrap();
        let r = tool_poll(&c, "astrub", "client").unwrap();
        assert_eq!(r["count"].as_i64().unwrap(), 2);
        assert!(r["messages"].as_array().unwrap().iter().any(|m| m["body"] == "global"));
        let r = tool_poll(&c, "webapp", "api").unwrap();
        assert_eq!(r["count"].as_i64().unwrap(), 1);
        assert_eq!(r["messages"][0]["body"].as_str().unwrap(), "global");
    }

    #[test]
    fn broadcast_self_echo_excluded() {
        let c = mem();
        tool_send(&c, "astrub", "sync", &json!({"to":"all","body":"team note"})).unwrap();
        // sender must NOT see its own team broadcast
        assert_eq!(tool_poll(&c, "astrub", "sync").unwrap()["count"], 0);
        // another team member does see it
        assert_eq!(tool_poll(&c, "astrub", "classic").unwrap()["count"], 1);

        // global broadcast: sender excluded, others included
        tool_send(&c, "ops", "boss", &json!({"to":"*","body":"global"})).unwrap();
        assert_eq!(tool_poll(&c, "ops", "boss").unwrap()["count"], 0);
        assert_eq!(tool_poll(&c, "astrub", "classic").unwrap()["count"], 1);
    }

    #[test]
    fn peek_is_readonly() {
        let c = mem();
        let tid = "t-peek-test";
        tool_send(&c, "astrub", "sync", &json!({"to":"classic","type":"task","body":"do work","task_id":tid})).unwrap();
        tool_send(&c, "astrub", "classic", &json!({"to":"sync","type":"status","state":"completed","task_id":tid,"body":"done"})).unwrap();

        // peek at task thread (read-only)
        let r = tool_peek(&c, &json!({"task_id": tid})).unwrap();
        assert_eq!(r["count"].as_i64().unwrap(), 2);

        // cursor untouched — poll still sees the messages
        assert_eq!(tool_poll(&c, "astrub", "classic").unwrap()["count"], 1);
        assert_eq!(tool_poll(&c, "astrub", "sync").unwrap()["count"], 1);

        // after poll, peek shows read_by
        let r = tool_peek(&c, &json!({"task_id": tid})).unwrap();
        let msgs = r["messages"].as_array().unwrap();
        // first message (to classic) should have classic as reader
        assert!(msgs[0].get("read_by").is_some());
    }

    #[test]
    fn tasks_rollup() {
        let c = mem();
        let tid = "p8";
        tool_send(&c, "astrub", "sync", &json!({"to":"classic","type":"task","body":"phase 8","task_id":tid})).unwrap();
        tool_send(&c, "astrub", "classic", &json!({"to":"sync","type":"status","state":"working","task_id":tid,"body":"on it"})).unwrap();

        let r = tool_tasks(&c, "astrub", "sync", &json!({"filter":"open"})).unwrap();
        let tasks = r["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["task_id"].as_str().unwrap(), tid);
        assert_eq!(tasks[0]["state"].as_str().unwrap(), "working");

        tool_send(&c, "astrub", "classic", &json!({"to":"sync","type":"status","state":"completed","task_id":tid,"body":"done"})).unwrap();
        assert_eq!(tool_tasks(&c, "astrub", "sync", &json!({"filter":"open"})).unwrap()["count"], 0);
        assert_eq!(tool_tasks(&c, "astrub", "sync", &json!({"filter":"all"})).unwrap()["count"], 1);

        // mine: sync sent the original task
        let r = tool_tasks(&c, "astrub", "sync", &json!({"filter":"mine"})).unwrap();
        assert_eq!(r["count"], 1);
        // for-me: classic received it
        let r = tool_tasks(&c, "astrub", "classic", &json!({"filter":"for-me"})).unwrap();
        assert_eq!(r["count"], 1);
    }

    #[test]
    fn prune_removes_old_messages() {
        let c = mem();
        // insert a message with old created_at directly
        c.execute(
            "INSERT INTO messages(task_id, sender_team, sender_alias, recipient_team, recipient_alias, \
             type, state, body, created_at) VALUES('old','a','b','a','c','message','info','old msg', ?1)",
            params![now_ms() - 40 * 86_400_000i64],
        ).unwrap();
        tool_send(&c, "a", "b", &json!({"to":"c","body":"new"})).unwrap();

        let r = tool_prune(&c, &json!({"days": 30})).unwrap();
        assert_eq!(r["deleted"].as_i64().unwrap(), 1);
        // new message survives
        let r = tool_peek(&c, &json!({"limit": 10})).unwrap();
        assert_eq!(r["count"].as_i64().unwrap(), 1);
        assert_eq!(r["messages"][0]["body"].as_str().unwrap(), "new");
    }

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

    #[test]
    fn strip_block_removes_only_our_block() {
        let block = bootstrap_block("astrub", "classic");
        let user_doc = "# My project\n\nSome real notes.\n";

        // block appended to a real doc -> doc survives, block gone
        let combined = upsert_block(user_doc, &block);
        assert!(has_block(&combined));
        let stripped = strip_block(&combined);
        assert!(!has_block(&stripped));
        assert!(stripped.contains("Some real notes."));
        assert!(stripped.contains("# My project"));

        // a file that is nothing but the block strips to empty -> caller deletes it
        assert!(strip_block(&block).trim().is_empty());

        // a doc without our block is untouched
        assert_eq!(strip_block(user_doc), user_doc);
    }

    #[test]
    fn poll_and_send_do_not_conjure_ghost_peers() {
        // a bare poll/send must not create a peer — only register does. otherwise an
        // uninstalled identity shows up on the roster and send()'s recipient check lies
        let c = mem();
        tool_poll(&c, "stonebill", "stonebill").unwrap();
        tool_send(&c, "stonebill", "stonebill", &json!({"to":"nobody","body":"x"})).unwrap();
        let peers = tool_peers(&c, "stonebill", &json!({})).unwrap();
        assert!(peers["peers"].as_array().unwrap().is_empty());
        assert!(!peer_exists(&c, "stonebill", "stonebill"));

        // register creates it; a later poll just refreshes last_seen
        tool_register(&c, "stonebill", "stonebill", &json!({"card":"real"})).unwrap();
        assert!(peer_exists(&c, "stonebill", "stonebill"));
        tool_poll(&c, "stonebill", "stonebill").unwrap();
        let peers = tool_peers(&c, "stonebill", &json!({})).unwrap();
        assert_eq!(peers["peers"].as_array().unwrap().len(), 1);
        assert_eq!(peers["peers"][0]["card"], "real");
    }

    #[test]
    fn find_git_root_walks_up_from_subdir() {
        // installing from a subfolder must resolve to the enclosing worktree
        let root = find_git_root(Path::new("src")).expect("crate root is a git repo");
        assert!(root.join(".git").exists());
        assert!(root.join("Cargo.toml").exists());
        assert!(find_git_root(Path::new("/")).is_none());
    }

    #[test]
    fn send_warns_on_unregistered_recipient() {
        let c = mem();
        tool_register(&c, "mycs", "bff", &json!({})).unwrap();

        // typo'd alias: delivered, but flagged so the sender can catch it
        let r = tool_send(&c, "mycs", "bff", &json!({"to":"claude","body":"hi"})).unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["recipient_registered"], false);
        assert!(r["known_peers"].as_array().unwrap().iter().any(|p| p == "mycs/bff"));

        // a registered recipient carries no warning
        let r = tool_send(&c, "mycs", "bff", &json!({"to":"bff","body":"self"})).unwrap();
        assert!(r["warning"].is_null());

        // broadcasts are never flagged — they have no single recipient
        let r = tool_send(&c, "mycs", "bff", &json!({"to":"team:mycs","body":"all"})).unwrap();
        assert!(r["warning"].is_null());
    }

    #[test]
    fn send_warns_when_alias_exists_in_multiple_teams() {
        let c = mem();
        tool_register(&c, "home-infra", "infra-home", &json!({})).unwrap();
        tool_register(&c, "sergen", "infra-home", &json!({})).unwrap();
        tool_register(&c, "sergen", "westepcloud.com", &json!({})).unwrap();

        let r = tool_send(
            &c,
            "sergen",
            "westepcloud.com",
            &json!({"to":"infra-home","body":"check"}),
        ).unwrap();
        assert_eq!(r["from"], "sergen/westepcloud.com");
        assert_eq!(r["to"], "sergen/infra-home");
        assert_eq!(
            r["identity_variants"],
            json!(["home-infra/infra-home", "sergen/infra-home"]),
        );
        assert!(r["warning"].as_str().unwrap().contains("multiple teams"));
    }

    #[test]
    fn late_joining_agent_receives_earlier_mail() {
        // the dynamic-join case: mail sent before an agent registers is still delivered,
        // because poll matches on recipient and a new cursor starts at 0
        let c = mem();
        tool_register(&c, "mycs", "bff", &json!({})).unwrap();
        tool_send(&c, "mycs", "bff", &json!({"to":"back","body":"do the changes"})).unwrap();

        // 'back' joins only afterwards
        tool_register(&c, "mycs", "back", &json!({})).unwrap();
        let r = tool_poll(&c, "mycs", "back").unwrap();
        assert_eq!(r["count"], 1);
        assert_eq!(r["messages"][0]["body"], "do the changes");
    }

    #[test]
    fn flag_reflects_actionable_unread_not_receipts() {
        let c = mem();
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();
        tool_register(&c, "astrub", "sync",    &json!({})).unwrap();

        // no mail -> 0
        assert_eq!(unread_count(&c, "astrub", "classic"), 0);

        // sync sends classic a message -> classic's unread = 1
        tool_send(&c, "astrub", "sync", &json!({"to":"classic","body":"m1"})).unwrap();
        assert_eq!(unread_count(&c, "astrub", "classic"), 1);

        // classic's OWN send does not raise its own unread (self-echo excluded)
        tool_send(&c, "astrub", "classic", &json!({"to":"team:astrub","body":"broadcast"})).unwrap();
        assert_eq!(unread_count(&c, "astrub", "classic"), 1);

        // classic reads via poll -> cursor advances past it, unread drops to 0
        tool_poll(&c, "astrub", "classic").unwrap();
        assert_eq!(unread_count(&c, "astrub", "classic"), 0);
    }

    #[test]
    fn unread_follows_cursor_not_receipts() {
        // regression: a message below the cursor with no receipt must NOT count as
        // unread. poll() can never redeliver it (id <= last_id), so a receipt-based
        // count would stick positive forever and ring the doorbell on undrainable mail.
        let c = mem();
        tool_register(&c, "astrub", "client", &json!({})).unwrap();
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();

        // a real early message classic never receipted
        tool_send(&c, "astrub", "classic", &json!({"to":"client","body":"old"})).unwrap();
        assert_eq!(unread_count(&c, "astrub", "client"), 1);

        // force the cursor past it without writing a receipt (models the divergence
        // that stranded ids 3-32 below client's 5674 cursor on the live bus)
        let last: i64 = c.query_row("SELECT MAX(id) FROM messages", [], |r| r.get(0)).unwrap();
        c.execute(
            "INSERT INTO cursors(team, alias, last_id) VALUES('astrub','client',?1) \
             ON CONFLICT(team, alias) DO UPDATE SET last_id=?1",
            params![last],
        ).unwrap();

        // no receipt exists, yet unread is 0 because poll can no longer reach it
        let has_receipt: i64 = c.query_row(
            "SELECT COUNT(*) FROM receipts WHERE reader_team='astrub' AND reader_alias='client'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(has_receipt, 0);
        assert_eq!(unread_count(&c, "astrub", "client"), 0);
        // the next flag refresh (poll/send) clears the stale positive
        write_flag(&c, "astrub", "client");
        assert_eq!(fs::read_to_string(flag_path("astrub", "client")).unwrap().trim(), "0");

        // a fresh message past the cursor still counts
        tool_send(&c, "astrub", "classic", &json!({"to":"client","body":"new"})).unwrap();
        assert_eq!(unread_count(&c, "astrub", "client"), 1);
        let _ = fs::remove_file(flag_path("astrub", "client"));
    }

    #[test]
    fn write_flag_content_tracks_unread() {
        // the flag CONTENT is the count, so a watcher comparing content (not mtime)
        // never fires on a receipt and never misses a same-second recreation.
        // distinct identity from other tests — they share AGENT_BUS_HOME/inbox.
        let c = mem();
        tool_register(&c, "flagtest", "rcv", &json!({})).unwrap();
        tool_register(&c, "flagtest", "snd", &json!({})).unwrap();

        let flag = flag_path("flagtest", "rcv");
        tool_send(&c, "flagtest", "snd", &json!({"to":"rcv","body":"a"})).unwrap();
        assert_eq!(fs::read_to_string(&flag).unwrap().trim(), "1");
        tool_send(&c, "flagtest", "snd", &json!({"to":"rcv","body":"b"})).unwrap();
        assert_eq!(fs::read_to_string(&flag).unwrap().trim(), "2");
        tool_poll(&c, "flagtest", "rcv").unwrap();     // drain
        assert_eq!(fs::read_to_string(&flag).unwrap().trim(), "0"); // refreshed, not deleted
        let _ = fs::remove_file(&flag);
    }

    #[test]
    fn doorbell_once_does_not_replace_persistent_watcher() {
        let _ = mem();
        let team = format!("once-{}", short_id());
        let alias = "receiver";
        let flag = flag_path(&team, alias);
        let lock = lock_path(&team, alias);
        std::fs::create_dir_all(flag.parent().unwrap()).unwrap();
        std::fs::write(&flag, "1").unwrap();
        std::fs::write(&lock, "424242").unwrap();

        let mut flags = HashMap::new();
        flags.insert("team".to_string(), team);
        flags.insert("as".to_string(), alias.to_string());
        flags.insert("once".to_string(), "true".to_string());
        cli_doorbell(&flags, &[]);

        assert_eq!(watcher_pid(&lock), Some(424242));
        std::fs::remove_file(flag).ok();
        std::fs::remove_file(lock).ok();
    }

    #[test]
    fn persistent_watcher_rings_pending_mail_at_start() {
        let dir = std::env::temp_dir().join(format!("ab-pending-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let flag = dir.join("receiver.flag");
        let lock = dir.join("receiver.watcher.pid");
        std::fs::write(&flag, "2").unwrap();
        let mut rings = 0;

        watch_doorbell(
            &flag,
            &lock,
            101,
            std::time::Duration::from_millis(1),
            || {
                rings += 1;
                std::fs::write(&lock, "202").unwrap();
            },
        );

        assert_eq!(rings, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn persistent_watcher_loses_lock_and_exits_normally() {
        let dir = std::env::temp_dir().join(format!("ab-doorbell-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let flag = dir.join("receiver.flag");
        let lock = dir.join("receiver.watcher.pid");
        std::fs::write(&flag, "0").unwrap();

        let old_flag = flag.clone();
        let old_lock = lock.clone();
        let old = std::thread::spawn(move || {
            watch_doorbell(
                &old_flag,
                &old_lock,
                101,
                std::time::Duration::from_millis(5),
                || {},
            );
        });
        for _ in 0..100 {
            if watcher_pid(&lock) == Some(101) { break; }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(watcher_pid(&lock), Some(101));

        let new_flag = flag.clone();
        let new_lock = lock.clone();
        let new = std::thread::spawn(move || {
            watch_doorbell(
                &new_flag,
                &new_lock,
                202,
                std::time::Duration::from_millis(5),
                || {},
            );
        });
        for _ in 0..100 {
            if watcher_pid(&lock) == Some(202) { break; }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(watcher_pid(&lock), Some(202));
        old.join().unwrap();

        std::fs::write(&lock, "303").unwrap();
        new.join().unwrap();
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn send_flags_oversized_body() {
        let c = mem();
        tool_register(&c, "t", "a", &json!({})).unwrap();
        tool_register(&c, "t", "b", &json!({})).unwrap();
        let small = tool_send(&c, "t", "a", &json!({"to":"b","body":"hi"})).unwrap();
        assert!(small["large"].is_null());
        assert_eq!(small["bytes"], 2);

        let big = "x".repeat(40_000);
        let r = tool_send(&c, "t", "a", &json!({"to":"b","body":big})).unwrap();
        assert_eq!(r["large"], true);
        assert_eq!(r["bytes"], 40_000);
    }

    #[test]
    fn tasks_default_open_and_bounded() {
        let c = mem();
        tool_register(&c, "t", "a", &json!({})).unwrap();
        tool_register(&c, "t", "b", &json!({})).unwrap();
        // one open task + one completed
        tool_send(&c, "t", "a", &json!({"to":"b","body":"work","type":"task","state":"submitted"})).unwrap();
        tool_send(&c, "t", "a", &json!({"to":"b","body":"done","type":"task","state":"completed"})).unwrap();

        // default filter is now 'open' (not 'all')
        let d = tool_tasks(&c, "t", "a", &json!({})).unwrap();
        assert_eq!(d["filter"], "open");
        assert_eq!(d["count"], 1);

        // limit is respected and echoed
        let all = tool_tasks(&c, "t", "a", &json!({"filter":"all","limit":1})).unwrap();
        assert_eq!(all["limit"], 1);
        assert_eq!(all["tasks"].as_array().unwrap().len(), 1);

        // long bodies are previewed, not dumped whole
        tool_send(&c, "t", "a", &json!({"to":"b","body":"z".repeat(5000),"type":"task","state":"working"})).unwrap();
        let r = tool_tasks(&c, "t", "a", &json!({"filter":"open"})).unwrap();
        let longest = r["tasks"].as_array().unwrap().iter()
            .map(|t| t["body"].as_str().unwrap_or("").chars().count()).max().unwrap();
        assert!(longest <= 200, "body should be previewed to <=200 chars, was {}", longest);
    }

    #[test]
    fn sync_detects_and_fixes_orphans() {
        let c = mem();
        tool_register(&c, "astrub", "client", &json!({})).unwrap();
        tool_register(&c, "astrub", "ghost",  &json!({})).unwrap();
        tool_register(&c, "home-infra", "infra-repo", &json!({})).unwrap();
        // an open task from client to infra-repo, and infra-repo drains once so it has a cursor
        tool_send(&c, "astrub", "client", &json!({"to":"home-infra/infra-repo","body":"need IP","type":"task"})).unwrap();
        tool_poll(&c, "home-infra", "infra-repo").unwrap();
        // ghost must actually receive something for a cursor row to be written
        tool_send(&c, "astrub", "client", &json!({"to":"ghost","body":"hi"})).unwrap();
        tool_poll(&c, "astrub", "ghost").unwrap();

        // clean bus: nothing orphaned yet
        let r = tool_sync(&c, false).unwrap();
        assert_eq!(r["orphaned_tasks"].as_array().unwrap().len(), 0);
        assert_eq!(r["dead_cursors"].as_array().unwrap().len(), 0);

        // unregister leaves ghost's cursor behind (dead cursor);
        // delete-team removes infra-repo entirely (its recipient task orphans)
        tool_unregister(&c, "astrub", "ghost", &json!({})).unwrap();
        tool_delete_team(&c, "home-infra", true).unwrap();

        let r = tool_sync(&c, false).unwrap();
        assert_eq!(r["orphaned_tasks"].as_array().unwrap().len(), 1);
        assert_eq!(r["orphaned_tasks"][0]["to"], "home-infra/infra-repo");
        assert_eq!(r["dead_cursors"].as_array().unwrap().len(), 1);
        assert_eq!(r["dead_cursors"][0]["alias"], "ghost");
        // detect-only must not mutate
        assert_eq!(tool_tasks(&c, "astrub", "client", &json!({"filter":"open"})).unwrap()["count"], 1);

        // --fix: task goes failed (delivered back to the sender), cursor pruned
        let r = tool_sync(&c, true).unwrap();
        assert_eq!(r["failed_tasks"], 1);
        assert_eq!(r["pruned_cursors"], 1);
        assert_eq!(tool_tasks(&c, "astrub", "client", &json!({"filter":"open"})).unwrap()["count"], 0);
        let got = tool_poll(&c, "astrub", "client").unwrap();
        assert!(got["messages"].as_array().unwrap().iter().any(|m| m["state"] == "failed"));

        // idempotent: a second sync finds nothing
        let r = tool_sync(&c, true).unwrap();
        assert_eq!(r["orphaned_tasks"].as_array().unwrap().len(), 0);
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
    fn add_global_hook_preserves_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("ab-gh-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        // pre-existing unrelated SessionStart hook + other settings must survive
        std::fs::write(&p, r#"{"model":"x","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash other.sh"}]}]}}"#).unwrap();

        assert!(add_global_hook(&p));            // added
        assert!(!add_global_hook(&p));           // idempotent — already there

        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["model"], "x");             // other settings intact
        let arr = v["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(arr.len(), 2);                // existing + ours
        let cmds: Vec<&str> = arr.iter().flat_map(|e| e["hooks"].as_array().unwrap())
            .filter_map(|h| h["command"].as_str()).collect();
        assert!(cmds.iter().any(|c| c.contains("bash other.sh")));
        assert!(cmds.iter().any(|c| c.contains("agent-bus doctor --quiet")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wire_session_hook_removes_polling_duplicates() {
        let dir = std::env::temp_dir().join(format!("ab-sh-{}", short_id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let path = dir.join(".claude/settings.local.json");
        std::fs::write(&path, r#"{
            "hooks":{"SessionStart":[
                {"hooks":[{"type":"command","command":"bash other.sh"}]},
                {"hooks":[{"type":"command","command":"agent-bus poll --team home-infra --as infra-home"}]},
                {"hooks":[{"type":"command","command":"agent-bus poll --team home-infra --as infra-repo"}]},
                {"hooks":[{"type":"command","command":"agent-bus doctor --team sergen --as infra-home --quiet; agent-bus poll --team sergen --as infra-home; agent-bus doorbell --team sergen --as infra-home --once"}]}
            ]},
            "model":"x"
        }"#).unwrap();
        assert!(session_hook_polls(&path));

        wire_session_hook(&dir.to_string_lossy(), "sergen", "site");
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(!session_hook_polls(&path));
        let v: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(v["model"], "x");
        let cmds: Vec<&str> = v["hooks"]["SessionStart"].as_array().unwrap().iter()
            .flat_map(|e| e["hooks"].as_array().unwrap())
            .filter_map(|h| h["command"].as_str())
            .collect();
        assert_eq!(cmds.len(), 2);
        assert!(cmds.contains(&"bash other.sh"));
        assert!(cmds.contains(&repo_hook_command("sergen", "site").as_str()));
        assert!(!cmds.iter().any(|c| c.contains("agent-bus poll")));

        wire_session_hook(&dir.to_string_lossy(), "sergen", "site");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        assert!(session_hook_is_canonical(&path, "sergen", "site"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wire_session_hook_installs_missing_and_replaces_stale_native_hook() {
        let dir = std::env::temp_dir().join(format!("ab-sh-repair-{}", short_id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let path = dir.join(".claude/settings.local.json");

        assert!(!session_hook_is_canonical(&path, "astrub", "client"));
        wire_session_hook(&dir.to_string_lossy(), "astrub", "client");
        assert!(session_hook_is_canonical(&path, "astrub", "client"));
        let installed = std::fs::read_to_string(&path).unwrap();
        wire_session_hook(&dir.to_string_lossy(), "astrub", "client");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), installed);

        std::fs::write(&path, r#"{
            "hooks":{"SessionStart":[
                {"hooks":[{"type":"command","command":"bash other.sh"}]},
                {"hooks":[{"type":"command","command":"agent-bus doctor --team old --as client --quiet; agent-bus doorbell --team old --as client --once"}]}
            ]}
        }"#).unwrap();
        assert!(!session_hook_polls(&path));
        assert!(!session_hook_is_canonical(&path, "astrub", "client"));

        wire_session_hook(&dir.to_string_lossy(), "astrub", "client");
        assert!(session_hook_is_canonical(&path, "astrub", "client"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let commands: Vec<&str> = v["hooks"]["SessionStart"].as_array().unwrap().iter()
            .flat_map(|entry| entry["hooks"].as_array().unwrap())
            .filter_map(|hook| hook["command"].as_str())
            .collect();
        assert!(commands.contains(&"bash other.sh"));
        assert!(!commands.iter().any(|command| command.contains("--team old")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn refresh_bootstrap_replaces_stale_watcher_and_preserves_notes() {
        let dir = std::env::temp_dir().join(format!("ab-bootstrap-repair-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("CLAUDE.local.md");
        std::fs::write(&path, format!(
            "local notes\n\n{}\nMonitor(command: while true; do stat client.flag; sleep 2; done)\n{}\n",
            BLOCK_START, BLOCK_END
        )).unwrap();

        assert!(!bootstrap_is_canonical(&dir, "astrub", "client"));
        assert!(refresh_bootstrap(&dir, "astrub", "client").unwrap());
        assert!(bootstrap_is_canonical(&dir, "astrub", "client"));
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(first.contains("local notes"));
        assert!(first.contains("identity `astrub/client`"));
        assert!(!first.contains("while true; do stat"));
        assert!(!refresh_bootstrap(&dir, "astrub", "client").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_mcp_config_roundtrips_and_preserves_others() {
        let dir = std::env::temp_dir().join(format!("ab-wmc-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        // pre-existing unrelated server must survive a rewrite
        std::fs::write(dir.join(".mcp.json"),
            r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        let p = write_mcp_config(&dir.to_string_lossy(), "sergen", "infra-home", "/bin/agent-bus");
        assert_eq!(mcp_identity(&p), Some(("sergen".into(), "infra-home".into())));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["agent-bus"]["command"], "/bin/agent-bus");
        assert_eq!(v["mcpServers"]["other"]["command"], "x"); // untouched
        std::fs::remove_dir_all(&dir).ok();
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
    fn abort_classifies_ctrl_c_and_esc() {
        // ctrl-c / esc must abort the wizard; anything else falls back to the default
        assert!(is_abort(&InquireError::OperationInterrupted));
        assert!(is_abort(&InquireError::OperationCanceled));
        assert!(!is_abort(&InquireError::NotTTY));
    }

    #[test]
    fn tasks_open_filter_excludes_info() {
        // 'info' is a status state, not open work — doctor's open_tasks count
        // excludes it, so --filter open must too or the two disagree
        let c = mem();
        tool_register(&c, "astrub", "sync",    &json!({})).unwrap();
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();

        tool_send(&c, "astrub", "sync", &json!({
            "to":"classic","body":"real work","type":"task","state":"submitted"})).unwrap();
        tool_send(&c, "astrub", "sync", &json!({
            "to":"classic","body":"fyi","type":"status","state":"info"})).unwrap();
        tool_send(&c, "astrub", "sync", &json!({
            "to":"classic","body":"done","type":"task","state":"completed"})).unwrap();

        let all = tool_tasks(&c, "astrub", "sync", &json!({"filter":"all"})).unwrap();
        assert_eq!(all["count"], 3);

        // only the 'submitted' task is open
        let open = tool_tasks(&c, "astrub", "sync", &json!({"filter":"open"})).unwrap();
        assert_eq!(open["count"], 1);
        assert_eq!(open["tasks"][0]["state"], "submitted");
    }

    #[test]
    fn unread_excludes_self_broadcast() {
        // a peer's own broadcasts must not count against its own unread:
        // poll excludes self-echo (never receipts them), so unread would be
        // permanently inflated without the matching exclusion.
        let c = mem();
        tool_register(&c, "astrub", "classic", &json!({})).unwrap();
        tool_register(&c, "astrub", "sync",    &json!({})).unwrap();

        // classic broadcasts to its own team, then drains its inbox
        tool_send(&c, "astrub", "classic", &json!({"to":"team:astrub","body":"hello team"})).unwrap();
        tool_poll(&c, "astrub", "classic").unwrap();

        let r = tool_peers(&c, "astrub", &json!({"unread": true})).unwrap();
        let classic = r["peers"].as_array().unwrap().iter()
            .find(|p| p["alias"] == "classic").unwrap();
        // self-echo excluded from poll -> must also be excluded from unread
        assert_eq!(classic["unread"].as_i64().unwrap(), 0);

        // sanity: sync (a real recipient) still sees it as unread
        let sync = r["peers"].as_array().unwrap().iter()
            .find(|p| p["alias"] == "sync").unwrap();
        assert_eq!(sync["unread"].as_i64().unwrap(), 1);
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
    fn guess_identity_from_repo_name() {
        assert_eq!(guess_identity("astrub-classic"), ("astrub".into(), "classic".into()));
        assert_eq!(guess_identity("astrub-client"),  ("astrub".into(), "client".into()));
        assert_eq!(guess_identity("standalone"),     ("default".into(), "standalone".into()));
    }

    #[test]
    fn mcp_handshake() {
        let c = mem();
        let mut team = "astrub".to_string();
        let mut alias = "sync".to_string();
        let resp = handle(&c, &mut team, &mut alias, &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).unwrap();
        assert_eq!(resp["result"]["serverInfo"]["name"], "agent-bus");
        assert!(handle(&c, &mut team, &mut alias, &json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
        let resp = handle(&c, &mut team, &mut alias, &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        assert_eq!(resp["result"]["tools"].as_array().unwrap().len(), 13);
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
    fn mcp_guest_rebinds_process_identity() {
        let c = mem();
        tool_register(&c, "sergen", "myideas", &json!({})).unwrap();
        let mut team = "default".to_string();
        let mut alias = "cli".to_string();
        let req = json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"guest","arguments":{"as":"rebind-me","card":"x"}}
        });
        let resp = handle(&c, &mut team, &mut alias, &req).unwrap();
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let out: Value = serde_json::from_str(text).unwrap();
        assert!(out["ok"].as_bool().unwrap(), "{}", out);
        assert_eq!(team, "tmp");
        assert_eq!(alias, "rebind-me");

        let s = call_tool(&c, &team, &alias, "send", &json!({
            "to":"sergen/myideas","body":"after rebind"
        }));
        assert!(s["ok"].as_bool().unwrap(), "{}", s);
        assert_eq!(s["from"], "tmp/rebind-me");

        let mut t2 = "sergen".to_string();
        let mut a2 = "myideas".to_string();
        let req2 = json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"guest","arguments":{}}
        });
        let resp2 = handle(&c, &mut t2, &mut a2, &req2).unwrap();
        let text2 = resp2["result"]["content"][0]["text"].as_str().unwrap();
        let out2: Value = serde_json::from_str(text2).unwrap();
        assert!(!out2["ok"].as_bool().unwrap());
        assert_eq!(t2, "sergen");
        assert_eq!(a2, "myideas");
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
    fn install_target_outside_git_writes_with_warning() {
        // non-git workspaces must still be installable — the gate is a warning, not a block.
        let tmp = std::env::temp_dir().join(format!("ab-no-git-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_string_lossy();
        // install never touches the bus home or db, so leave AGENT_BUS_HOME alone:
        // repointing it races every parallel test that writes and reads a flag file
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("AGENT_BUS_ALLOW_NO_GIT", "1");
        install_claude(tmp.to_string_lossy().as_ref(), "sergen", "no-git", &exe);
        std::env::remove_var("AGENT_BUS_ALLOW_NO_GIT");
        assert!(tmp.join(".mcp.json").exists(), ".mcp.json should be written");
        assert!(tmp.join("CLAUDE.local.md").exists(), "CLAUDE.local.md should be written");
        assert!(tmp.join(".claude").join("settings.local.json").exists(), "settings.local.json should be written");
        let mcp: Value = serde_json::from_str(
            &fs::read_to_string(tmp.join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["agent-bus"]["env"]["AGENT_BUS_ALIAS"], "no-git");
        let _ = fs::remove_dir_all(&tmp);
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
