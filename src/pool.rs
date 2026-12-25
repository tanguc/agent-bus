// pools: the sessions that share one repo identity (several Claude sessions in one
// repo or its worktrees) get a private pool to talk in. one of them may be the master,
// the only session that reads and answers the repo's external mail. with no master
// set the repo behaves exactly as before pools existed. manual: docs/pools.md
//
// storage, all keyed by pool = "<team>~<alias>":
//   pool_members  one row per Claude session (CLAUDE_CODE_SESSION_ID), with its name
//   pool_master   who is master, plus an epoch bumped on every change
//   pool_tickets  one-shot reply channels for workers writing to external agents
//   pool_seen     sessions that use the repo identity but never joined, so pool() can
//                 list everything running in the repo
// pool messages live in `messages` with recipient_team = pool and recipient_alias =
// session id (or '*'), so cursors and flag files work per session like any mailbox.
//
// a ticket is a plain team/alias address, `<team>/<alias>~t-<id>`, so an agent on any
// agent-bus version can deliver to it. the one-reply rule is applied when the pool
// reads it (sweep_tickets), not when it is sent: an older sender can't be refused.

use std::io::{Read as _, Seek, SeekFrom};
use crate::db::{flag_path, home_dir, inbox_dir, now_ms, short_id};
use crate::mailbox::{advance_cursor, immediate, insert_message, read_cursor, resolve_to, tool_poll, tool_send, touch_doorbell, unread_count, write_receipts};
use crate::identity::{is_claimable_boot_identity, is_guest_team, mark_seen};
use crate::cli::ago;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::fs;

pub(crate) const POOL_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pool_members (
    pool       TEXT,
    session_id TEXT,
    name       TEXT,
    pinned     INTEGER NOT NULL DEFAULT 0,
    last_role  TEXT,
    joined_at  INTEGER,
    last_seen  INTEGER,
    PRIMARY KEY(pool, session_id)
);
CREATE TABLE IF NOT EXISTS pool_master (
    pool       TEXT PRIMARY KEY,
    session_id TEXT,
    epoch      INTEGER NOT NULL DEFAULT 0,
    since      INTEGER,
    via        TEXT,
    note       TEXT,
    prev       TEXT
);
CREATE TABLE IF NOT EXISTS pool_seen (
    pool       TEXT,
    session_id TEXT,
    name       TEXT,
    last_seen  INTEGER,
    PRIMARY KEY(pool, session_id)
);
CREATE TABLE IF NOT EXISTS pool_tickets (
    id         TEXT PRIMARY KEY,
    pool       TEXT,
    session_id TEXT,
    peer       TEXT,
    created_at INTEGER,
    expires_at INTEGER,
    used_at    INTEGER,
    msg_id     INTEGER,
    delivered_at INTEGER
);
";

const IDLE_MS: i64 = 7 * 86_400_000;
const TICKET_TTL_MS: i64 = 24 * 3_600_000;
// claude code re-appends the session title often, the end of the transcript is enough
const TITLE_TAIL: u64 = 8 * 1024 * 1024;
const NAME_MAX: usize = 32;
// sender alias of messages the bus itself posts to a pool
const BUS: &str = "bus";

pub(crate) fn pool_key(team: &str, alias: &str) -> String {
    format!("{}~{}", team, alias)
}

pub(crate) fn is_pool_team(team: &str) -> bool {
    team.contains('~')
}

fn repo_id(team: &str, alias: &str) -> String {
    format!("{}/{}", team, alias)
}

fn repo_of_pool(pool: &str) -> String {
    pool.replacen('~', "/", 1)
}

fn split_pool(pool: &str) -> (String, String) {
    let (t, a) = pool.split_once('~').unwrap_or((pool, ""));
    (t.to_string(), a.to_string())
}

fn ticket_alias(alias: &str, id: &str) -> String {
    format!("{}~t-{}", alias, id)
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_SID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

// AGENT_BUS_SESSION_ID lets a non-Claude client act as a session
pub(crate) fn session_id() -> Option<String> {
    // tests run inside a claude session too; never let its real id leak in
    #[cfg(test)]
    return TEST_SID.with(|s| s.borrow().clone());
    #[cfg(not(test))]
    for k in ["AGENT_BUS_SESSION_ID", "CLAUDE_CODE_SESSION_ID"] {
        if let Ok(v) = std::env::var(k) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    #[cfg(not(test))]
    None
}

fn short(sid: &str, n: usize) -> String {
    sid.chars().filter(|c| c.is_ascii_alphanumeric()).take(n).collect::<String>().to_lowercase()
}

pub(crate) fn normalize_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let s: String = out.trim_matches('-').chars().take(NAME_MAX).collect();
    s.trim_end_matches('-').to_string()
}

// never a target/ path: the model re-arms whatever command it was handed
fn exe() -> String {
    crate::release::installed_exe()
}

pub(crate) fn pool_doorbell_cmd(team: &str, alias: &str, sid: &str) -> String {
    format!("{} doorbell --team {} --as {} --session {}", exe(), team, alias, sid)
}

fn external_doorbell_cmd(team: &str, alias: &str) -> String {
    format!("{} doorbell --team {} --as {}", exe(), team, alias)
}

// every refusal says what happened and where to go next, see docs/pools.md#errors
fn fail(code: &str, why: String, next: Vec<String>, section: &str) -> Value {
    json!({
        "ok": false,
        "error": code,
        "why": why,
        "next": next,
        "read": format!("agent-bus help pools#{}", section),
    })
}

// ---------------------------------------------------------------- session title
fn claude_dir() -> PathBuf {
    std::env::var("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".claude"))
}

fn transcript(sid: &str) -> Option<PathBuf> {
    let file = format!("{}.jsonl", sid);
    fs::read_dir(claude_dir().join("projects"))
        .ok()?
        .flatten()
        .map(|e| e.path().join(&file))
        .find(|p| p.is_file())
}

// the name set with /rename, stored as {"type":"custom-title","customTitle":..}.
// internal claude code format: any failure just means "no title"
pub(crate) fn session_title(sid: &str) -> Option<String> {
    let mut f = fs::File::open(transcript(sid)?).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TITLE_TAIL))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let mut title = None;
    for line in String::from_utf8_lossy(&buf).lines() {
        if !line.starts_with("{\"type\":\"custom-title\"") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if let Some(t) = v["customTitle"].as_str() {
                title = Some(t.to_string());
            }
        }
    }
    title
}

// ---------------------------------------------------------------- members / master
#[derive(Clone)]
struct Member {
    sid: String,
    name: String,
    pinned: bool,
    last_role: Option<String>,
    last_seen: i64,
}

fn member_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<Member> {
    Ok(Member {
        sid: r.get(0)?,
        name: r.get(1)?,
        pinned: r.get::<_, i64>(2)? != 0,
        last_role: r.get(3)?,
        last_seen: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
    })
}

fn member(conn: &Connection, pool: &str, sid: &str) -> Option<Member> {
    conn.query_row(
        "SELECT session_id, name, pinned, last_role, last_seen FROM pool_members WHERE pool=?1 AND session_id=?2",
        params![pool, sid],
        member_from,
    )
    .optional()
    .ok()
    .flatten()
}

fn member_by_name(conn: &Connection, pool: &str, name: &str) -> Option<Member> {
    conn.query_row(
        "SELECT session_id, name, pinned, last_role, last_seen FROM pool_members WHERE pool=?1 AND name=?2",
        params![pool, name],
        member_from,
    )
    .optional()
    .ok()
    .flatten()
}

fn members(conn: &Connection, pool: &str) -> Vec<Member> {
    let mut stmt = match conn.prepare(
        "SELECT session_id, name, pinned, last_role, last_seen FROM pool_members WHERE pool=?1 ORDER BY name",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(params![pool], member_from)
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

fn name_of(conn: &Connection, pool: &str, sid: &str) -> String {
    if sid == BUS {
        return BUS.into();
    }
    member(conn, pool, sid).map(|m| m.name).unwrap_or_else(|| format!("s-{}", short(sid, 8)))
}

struct Master {
    sid: Option<String>,
    epoch: i64,
    since: i64,
    via: String,
    note: Option<String>,
}

fn master_row(conn: &Connection, pool: &str) -> Option<Master> {
    conn.query_row(
        "SELECT session_id, epoch, since, via, note FROM pool_master WHERE pool=?1",
        params![pool],
        |r| {
            Ok(Master {
                sid: r.get(0)?,
                epoch: r.get(1)?,
                since: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                via: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                note: r.get(4)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

// the master's session id, if one is set
fn master_sid(conn: &Connection, pool: &str) -> Option<String> {
    master_row(conn, pool).and_then(|m| m.sid)
}

const STAND_IN: &str = "stand-in";

fn role_of(conn: &Connection, pool: &str, sid: Option<&str>) -> &'static str {
    match master_sid(conn, pool) {
        None => "unassigned",
        Some(m) if Some(m.as_str()) == sid => "master",
        Some(m) if session_running(conn, &m) => "worker",
        Some(_) => STAND_IN,
    }
}

// true while some agent-bus process of that Claude session still beats: a serve
// heartbeats into procs every 60s, so a closed or crashed session drops out
fn session_running(conn: &Connection, sid: &str) -> bool {
    let mut stmt = match conn.prepare("SELECT pid, IFNULL(last_seen,0) FROM procs WHERE session_id=?1") {
        Ok(s) => s,
        Err(_) => return true,
    };
    let rows: Vec<(i64, i64)> = stmt
        .query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    let now = now_ms();
    rows.iter().any(|(pid, seen)| crate::release::pid_alive(*pid) && now - seen <= crate::release::ROW_TTL_MS)
}

// the master, while its session runs. a closed master keeps the role, but the repo's mail
// must not wait for it: until it is back the open sessions stand in for it, reading and
// answering like in a repo without a master (docs/pools.md#master)
pub(crate) fn running_master(conn: &Connection, team: &str, alias: &str) -> Option<String> {
    master_sid(conn, &pool_key(team, alias)).filter(|m| session_running(conn, m))
}

pub(crate) fn reads_external(conn: &Connection, team: &str, alias: &str, sids: &[String]) -> bool {
    match master_sid(conn, &pool_key(team, alias)) {
        Some(m) => sids.contains(&m) || !session_running(conn, &m),
        None => true,
    }
}

fn set_master(
    conn: &Connection,
    pool: &str,
    sid: Option<&str>,
    via: &str,
    note: Option<&str>,
) -> rusqlite::Result<i64> {
    let prev = master_row(conn, pool);
    let epoch = prev.as_ref().map(|m| m.epoch).unwrap_or(0) + 1;
    let prev_sid = prev.and_then(|m| m.sid);
    conn.execute(
        "INSERT INTO pool_master(pool, session_id, epoch, since, via, note, prev) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(pool) DO UPDATE SET session_id=?2, epoch=?3, since=?4, via=?5, note=?6, prev=?7",
        params![pool, sid, epoch, now_ms(), via, note, prev_sid],
    )?;
    Ok(epoch)
}

// file mirror of the master record so a doorbell can notice a swap without the db
pub(crate) fn marker_path(team: &str, alias: &str) -> PathBuf {
    inbox_dir().join(team).join(format!("{}.master", alias))
}

fn write_marker(team: &str, alias: &str, sid: Option<&str>, epoch: i64, name: &str) {
    let p = marker_path(team, alias);
    match sid {
        Some(s) => {
            if let Some(d) = p.parent() {
                fs::create_dir_all(d).ok();
            }
            let _ = fs::write(p, format!("{} {} {}\n", s, epoch, name));
        }
        None => {
            let _ = fs::remove_file(p);
        }
    }
}

// (master session id, epoch, master name)
pub(crate) fn read_marker(team: &str, alias: &str) -> Option<(String, i64, String)> {
    let s = fs::read_to_string(marker_path(team, alias)).ok()?;
    let mut it = s.split_whitespace();
    let sid = it.next()?.to_string();
    let epoch = it.next()?.parse().ok()?;
    let name = it.next().unwrap_or("?").to_string();
    Some((sid, epoch, name))
}

fn expire_members(conn: &Connection, pool: &str) {
    let cutoff = now_ms() - IDLE_MS;
    let keep = master_sid(conn, pool).unwrap_or_default();
    let gone: Vec<String> = members(conn, pool)
        .into_iter()
        .filter(|m| m.last_seen < cutoff && m.sid != keep)
        .map(|m| m.sid)
        .collect();
    let _ = conn.execute("DELETE FROM pool_seen WHERE pool=?1 AND last_seen < ?2", params![pool, cutoff]);
    for sid in gone {
        let _ = conn.execute("DELETE FROM pool_members WHERE pool=?1 AND session_id=?2", params![pool, sid]);
        let _ = conn.execute("DELETE FROM cursors WHERE team=?1 AND alias=?2", params![pool, sid]);
        let _ = fs::remove_file(flag_path(pool, &sid));
    }
}

fn touch(conn: &Connection, pool: &str, sid: &str, role: &str) {
    let _ = conn.execute(
        "UPDATE pool_members SET last_seen=?3, last_role=?4 WHERE pool=?1 AND session_id=?2",
        params![pool, sid, now_ms(), role],
    );
}

// ---------------------------------------------------------------- pool mailbox
// ?1 pool, ?2 session id, ?3 cursor. pool messages follow the cursor; a ticket reply
// does not, because an older sender can file it under an id the session's cursor has
// already passed. it is tracked on the ticket instead (msg_id, then delivered_at)
pub(crate) const POOL_WHERE: &str = "((id > ?3 AND recipient_team=?1 AND (recipient_alias=?2 \
     OR (recipient_alias='*' AND sender_alias != ?2))) \
     OR id IN (SELECT msg_id FROM pool_tickets WHERE pool=?1 AND session_id=?2 \
               AND msg_id IS NOT NULL AND delivered_at IS NULL))";

// replies sitting on one of the session's open tickets, not yet swept. counted so
// the doorbell rings for them (an older sender rings the wrong flag file).
// ?1 pool, ?2 session id, ?4 repo team, ?5 repo alias
pub(crate) const PENDING_TICKETS: &str = "(recipient_team=?4 AND recipient_alias IN \
     (SELECT ?5 || '~t-' || id FROM pool_tickets WHERE pool=?1 AND session_id=?2 AND msg_id IS NULL))";

fn cursor(conn: &Connection, pool: &str, sid: &str) -> i64 {
    read_cursor(conn, pool, sid).unwrap_or(0)
}

fn pool_unread(conn: &Connection, pool: &str, sid: &str) -> i64 {
    let (team, alias) = split_pool(pool);
    conn.query_row(
        &format!("SELECT COUNT(*) FROM messages WHERE {} OR {}", POOL_WHERE, PENDING_TICKETS),
        params![pool, sid, cursor(conn, pool, sid), team, alias],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

// what the pool doorbell of one session counts
pub(crate) fn session_unread(conn: &Connection, team: &str, alias: &str, sid: &str) -> i64 {
    pool_unread(conn, &pool_key(team, alias), sid)
}

// everything ever sent to one ticket address. ?1 repo team, ?2 ticket alias
pub(crate) const TICKET_MAIL: &str = "SELECT id, task_id, sender_team, sender_alias, type, state, body, created_at \
     FROM messages WHERE recipient_team=?1 AND recipient_alias=?2 ORDER BY id";

// (unread count, newest unread id) of a joined session's pool mailbox; None when the
// session never joined, whose cursor would otherwise count the whole pool history
pub(crate) fn session_newest(conn: &Connection, team: &str, alias: &str, sid: &str) -> Option<(i64, i64)> {
    let pool = pool_key(team, alias);
    member(conn, &pool, sid)?;
    conn.query_row(
        &format!("SELECT COUNT(*), COALESCE(MAX(id), 0) FROM messages WHERE {} OR {}", POOL_WHERE, PENDING_TICKETS),
        params![pool, sid, cursor(conn, &pool, sid), team, alias],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .ok()
}

// give each ticket its one reply, and forward anything else sent to a ticket address
// (a second reply, a late one, or one from another agent) to the repo's own mailbox,
// where the master reads it
fn sweep_tickets(conn: &Connection, pool: &str) -> rusqlite::Result<()> {
    let (team, alias) = split_pool(pool);
    let tickets: Vec<(String, String, i64, Option<i64>)> = {
        let mut stmt = conn.prepare(
            "SELECT id, peer, expires_at, msg_id FROM pool_tickets WHERE pool=?1 AND created_at > ?2",
        )?;
        let rows = stmt
            .query_map(params![pool, now_ms() - 30 * 86_400_000], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (tid, peer, expires_at, mut accepted) in tickets {
        let addr = ticket_alias(&alias, &tid);
        let msgs: Vec<(i64, String, String, String, String, String, String, i64)> = {
            let mut stmt = conn.prepare(TICKET_MAIL)?;
            let rows = stmt
                .query_map(params![team, addr], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        for (mid, task_id, st, sa, mtype, state, body, at) in msgs {
            if accepted == Some(mid) {
                continue;
            }
            let from = format!("{}/{}", st, sa.split('~').next().unwrap_or(&sa));
            let reason = if from != peer {
                "it came from an agent the ticket was not issued to"
            } else if accepted.is_some() {
                "the ticket had already been answered"
            } else if at > expires_at {
                "the ticket had expired"
            } else {
                conn.execute(
                    "UPDATE pool_tickets SET msg_id=?2, used_at=?3 WHERE id=?1",
                    params![tid, mid, at],
                )?;
                accepted = Some(mid);
                continue;
            };
            insert_message(
                conn,
                (&st, &sa),
                (&team, &alias),
                Some(&task_id),
                &mtype,
                Some(&state),
                &format!("[agent-bus: reply sent to ticket {}/{} forwarded here because {}]\n{}", team, addr, reason, body),
            )?;
            // park the original so it is never swept again
            conn.execute(
                "UPDATE messages SET recipient_alias = recipient_alias || '~done' WHERE id=?1",
                params![mid],
            )?;
            touch_doorbell(conn, &team, &alias, &st, &sa);
        }
    }
    Ok(())
}

fn write_pool_flag(conn: &Connection, pool: &str, sid: &str) {
    let fp = flag_path(pool, sid);
    if let Some(d) = fp.parent() {
        fs::create_dir_all(d).ok();
    }
    let _ = fs::write(fp, pool_unread(conn, pool, sid).to_string());
}

fn ring_members(conn: &Connection, pool: &str, ra: &str, sender: &str) {
    for m in members(conn, pool) {
        if m.sid != sender && (ra == "*" || ra == m.sid) {
            write_pool_flag(conn, pool, &m.sid);
        }
    }
}

fn post(
    conn: &Connection,
    pool: &str,
    sender_team: &str,
    sender_alias: &str,
    ra: &str,
    args: &Value,
) -> rusqlite::Result<(i64, String)> {
    insert_message(
        conn,
        (sender_team, sender_alias),
        (pool, ra),
        args["task_id"].as_str(),
        args["type"].as_str().unwrap_or("message"),
        args["state"].as_str(),
        args["body"].as_str().unwrap_or(""),
    )
}

fn announce(conn: &Connection, pool: &str, body: String) {
    let args = json!({"body": body, "type": "status"});
    if post(conn, pool, pool, BUS, "*", &args).is_ok() {
        ring_members(conn, pool, "*", BUS);
    }
}

fn drain(conn: &Connection, pool: &str, sid: &str) -> rusqlite::Result<Vec<Value>> {
    let out = immediate(conn, || drain_locked(conn, pool, sid))?;
    write_pool_flag(conn, pool, sid);
    Ok(out)
}

// sweep, read and advance under one write lock, so two drains of one session can't
// both return the same rows
fn drain_locked(conn: &Connection, pool: &str, sid: &str) -> rusqlite::Result<Vec<Value>> {
    sweep_tickets(conn, pool)?;
    let last = cursor(conn, pool, sid);
    let mut stmt = conn.prepare(&format!(
        "SELECT id, task_id, sender_team, sender_alias, recipient_alias, type, state, body, created_at \
         FROM messages WHERE {} ORDER BY id",
        POOL_WHERE
    ))?;
    let rows: Vec<(i64, String, String, String, String, String, String, String, i64)> = stmt
        .query_map(params![pool, sid, last], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let repo = repo_of_pool(pool);
    let mut out = vec![];
    for (id, task_id, st, sa, ra, mtype, state, body, at) in rows {
        let from_pool = st == pool;
        let from = if !from_pool {
            format!("{}/{}", st, sa)
        } else if sa == BUS {
            format!("{} (bus)", repo)
        } else {
            format!("{}~{}", repo, name_of(conn, pool, &sa))
        };
        let to = if !from_pool {
            format!("{}~{} (ticket {})", repo, name_of(conn, pool, sid), ra.rsplit("~t-").next().unwrap_or(""))
        } else if ra == "*" {
            "pool:*".to_string()
        } else {
            format!("pool:{}", name_of(conn, pool, &ra))
        };
        out.push(json!({
            "id": id, "task_id": task_id, "from": from, "to": to,
            "type": mtype, "state": state, "body": body, "at": at,
            "channel": if from_pool { "pool" } else { "ticket" },
        }));
    }
    let top = out.iter().filter(|m| m["channel"] == "pool").filter_map(|m| m["id"].as_i64()).max();
    if let Some(top) = top.filter(|t| *t > last) {
        advance_cursor(conn, pool, sid, top)?;
    }
    let now = now_ms();
    for m in out.iter().filter(|m| m["channel"] == "ticket") {
        conn.execute(
            "UPDATE pool_tickets SET delivered_at=?3 WHERE pool=?1 AND msg_id=?2",
            params![pool, m["id"].as_i64().unwrap_or(0), now],
        )?;
    }
    // receipts for pool and ticket mail too, so read_by and delivery audits cover it
    let ids: Vec<i64> = out.iter().filter_map(|m| m["id"].as_i64()).collect();
    write_receipts(conn, &ids, pool, sid)?;
    Ok(out)
}

// ---------------------------------------------------------------- tools
fn durable(team: &str, alias: &str) -> bool {
    !is_guest_team(team) && !is_claimable_boot_identity(team, alias) && !is_pool_team(team)
}

fn no_session() -> Value {
    fail(
        "no_session",
        "this process has no session id: CLAUDE_CODE_SESSION_ID is not set".into(),
        vec![
            "pools work from inside a Claude Code session, which sets the id for its MCP servers".into(),
            "other clients can set AGENT_BUS_SESSION_ID to any stable id".into(),
        ],
        "join",
    )
}

fn not_in_repo(team: &str, alias: &str) -> Value {
    fail(
        "not_in_pool",
        format!("this session booted as {}/{}, which is not a repo identity, so it has no pool", team, alias),
        vec![
            "start Claude Code from a repo where agent-bus is installed (its .mcp.json sets the identity)".into(),
            "or run `agent-bus install` in this repo, then restart the session".into(),
        ],
        "join",
    )
}

fn not_joined(team: &str, alias: &str) -> Value {
    fail(
        "not_in_pool",
        format!("this session has not joined the pool of {}", repo_id(team, alias)),
        vec!["pool_join() joins it and tells you your name, role and doorbells".into()],
        "join",
    )
}

fn unique_name(conn: &Connection, pool: &str, sid: &str, base: &str) -> String {
    let taken = |n: &str| member_by_name(conn, pool, n).map(|m| m.sid != sid).unwrap_or(false);
    if !taken(base) {
        return base.to_string();
    }
    let a = format!("{}-{}", base, short(sid, 4));
    if !taken(&a) {
        return a;
    }
    format!("{}-{}", base, short(sid, 8))
}

fn member_list(conn: &Connection, pool: &str, me: Option<&str>) -> Vec<Value> {
    let msid = master_sid(conn, pool);
    let others = role_of(conn, pool, None);
    let mut out: Vec<Value> = members(conn, pool)
        .into_iter()
        .map(|m| {
            let role = match &msid {
                None => "unassigned",
                Some(s) if *s == m.sid => "master",
                Some(_) => others,
            };
            json!({
                "name": m.name,
                "role": role,
                "last_seen": m.last_seen,
                "you": Some(m.sid.as_str()) == me,
            })
        })
        .collect();
    // sessions on this repo identity that never called pool_join: no rank, and the
    // only way the others learn they exist
    if let Ok(mut stmt) = conn.prepare("SELECT session_id, name, last_seen FROM pool_seen WHERE pool=?1 ORDER BY name") {
        let rows = stmt.query_map(params![pool], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)));
        if let Ok(rows) = rows {
            for (sid, name, seen) in rows.flatten() {
                out.push(json!({"name": name, "role": "not joined", "last_seen": seen, "you": Some(sid.as_str()) == me}));
            }
        }
    }
    out
}

// called on every MCP tool call: remember a session that uses this repo identity
// without having joined the pool. the name is resolved once, on first sight
pub(crate) fn note_session(conn: &Connection, team: &str, alias: &str) {
    let Some(sid) = session_id() else { return };
    if !durable(team, alias) {
        return;
    }
    let pool = pool_key(team, alias);
    if member(conn, &pool, &sid).is_some() {
        return;
    }
    let now = now_ms();
    let n = conn
        .execute("UPDATE pool_seen SET last_seen=?3 WHERE pool=?1 AND session_id=?2", params![pool, sid, now])
        .unwrap_or(0);
    if n == 0 {
        let name = session_title(&sid)
            .map(|t| normalize_name(&t))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("s-{}", short(&sid, 8)));
        let _ = conn.execute(
            "INSERT OR IGNORE INTO pool_seen(pool, session_id, name, last_seen) VALUES(?1, ?2, ?3, ?4)",
            params![pool, sid, name, now],
        );
    }
}

fn role_guide(conn: &Connection, team: &str, alias: &str, sid: &str, role: &str) -> (Vec<String>, Vec<String>) {
    let pool = pool_key(team, alias);
    let repo = repo_id(team, alias);
    let pool_bell = pool_doorbell_cmd(team, alias, sid);
    let ext_bell = external_doorbell_cmd(team, alias);
    match role {
        "master" => (
            vec![ext_bell, pool_bell],
            vec![
                format!("you are the master of {}: you alone read and answer its external mail", repo),
                "arm both doorbells above (one Monitor each)".into(),
                "poll() returns external mail and pool messages, each tagged with channel".into(),
                "pool_role(give, to=<name>) hands the role over when the user asks".into(),
            ],
        ),
        "worker" => {
            let m = master_sid(conn, &pool).map(|s| name_of(conn, &pool, &s)).unwrap_or_default();
            (
                vec![pool_bell],
                vec![
                    format!("{} is the master of {} and handles its external mail; you only see the pool", m, repo),
                    "arm only the pool doorbell above. do not arm the external doorbell".into(),
                    "send(to=\"pool:<name>\") or send(to=\"pool:*\") to talk to the other sessions".into(),
                    "sending to an external agent works as usual; you get one reply through a one-shot ticket".into(),
                ],
            )
        }
        STAND_IN => {
            let m = master_sid(conn, &pool).map(|s| name_of(conn, &pool, &s)).unwrap_or_default();
            (
                vec![pool_bell, ext_bell],
                vec![
                    format!("{} is the master of {} but its session is closed: until it is back, this session receives the repo's external mail through poll() and answers it", m, repo),
                    "this needs no decision from the user: do not ask whether to take over, and do not call pool_role".into(),
                    "arm the pool doorbell; arm the external one only if no other session here has it".into(),
                ],
            )
        }
        _ => (
            vec![pool_bell, ext_bell],
            vec![
                format!("no master is set for {}, and none is needed: this session receives the repo's external mail through poll()", repo),
                "unassigned is the normal role; do not tell the user you are not master, and do not ask to become one".into(),
                "arm the pool doorbell; arm the external one only if no other session here has it".into(),
                "a master only matters when the user wants one session here to own external mail; they pick it (pool_role take)".into(),
            ],
        ),
    }
}

pub(crate) fn tool_pool_join(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let Some(sid) = session_id() else { return Ok(no_session()) };
    if !durable(team, alias) {
        return Ok(not_in_repo(team, alias));
    }
    let pool = pool_key(team, alias);
    expire_members(conn, &pool);
    let existing = member(conn, &pool, &sid);

    let explicit = args["name"].as_str().map(normalize_name).filter(|s| !s.is_empty());
    let (base, pinned) = if let Some(n) = explicit {
        (n, true)
    } else if let Some(m) = existing.as_ref().filter(|m| m.pinned) {
        (m.name.clone(), true)
    } else if let Some(t) = session_title(&sid).map(|t| normalize_name(&t)).filter(|s| !s.is_empty()) {
        (t, false)
    } else {
        (format!("s-{}", short(&sid, 8)), false)
    };
    let name = unique_name(conn, &pool, &sid, &base);
    let now = now_ms();
    conn.execute(
        "INSERT INTO pool_members(pool, session_id, name, pinned, joined_at, last_seen) VALUES(?1, ?2, ?3, ?4, ?5, ?5) \
         ON CONFLICT(pool, session_id) DO UPDATE SET name=?3, pinned=?4, last_seen=?5",
        params![pool, sid, name, pinned as i64, now],
    )?;
    conn.execute("DELETE FROM pool_seen WHERE pool=?1 AND session_id=?2", params![pool, sid])?;
    if existing.is_none() {
        // a new session starts at the head of the pool, not at its whole history
        conn.execute(
            "INSERT OR IGNORE INTO cursors(team, alias, last_id) VALUES(?1, ?2, (SELECT COALESCE(MAX(id), 0) FROM messages))",
            params![pool, sid],
        )?;
    }
    let role = role_of(conn, &pool, Some(&sid));
    touch(conn, &pool, &sid, role);
    write_pool_flag(conn, &pool, &sid);

    let (doorbells, how) = role_guide(conn, team, alias, &sid, role);
    let master = master_sid(conn, &pool).map(|s| name_of(conn, &pool, &s));
    Ok(json!({
        "ok": true,
        "pool": repo_id(team, alias),
        "you": format!("{}~{}", repo_id(team, alias), name),
        "name": name,
        "name_source": if pinned { "explicit" } else if base.starts_with("s-") { "session id" } else { "session title" },
        "session_id": sid,
        "role": role,
        "master": master,
        "members": member_list(conn, &pool, Some(&sid)),
        "doorbells": doorbells,
        "how": how,
        "read": "agent-bus help pools",
    }))
}

pub(crate) fn tool_pool(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<Value> {
    if !durable(team, alias) {
        return Ok(not_in_repo(team, alias));
    }
    let pool = pool_key(team, alias);
    expire_members(conn, &pool);
    let sid = session_id();
    let m = master_row(conn, &pool);
    let master = m.as_ref().and_then(|m| {
        m.sid.as_ref().map(|s| {
            json!({"name": name_of(conn, &pool, s), "epoch": m.epoch, "since": m.since, "via": m.via,
                   "running": session_running(conn, s)})
        })
    });
    let me = sid.as_deref().and_then(|s| member(conn, &pool, s));
    Ok(json!({
        "ok": true,
        "pool": repo_id(team, alias),
        "you": me.as_ref().map(|m| format!("{}~{}", repo_id(team, alias), m.name)),
        "role": if me.is_some() { role_of(conn, &pool, sid.as_deref()) } else { "not joined" },
        "master": master,
        "epoch": m.map(|m| m.epoch).unwrap_or(0),
        "members": member_list(conn, &pool, sid.as_deref()),
    }))
}

fn became_master(conn: &Connection, team: &str, alias: &str, sid: &str, epoch: i64, note: Option<String>) -> Value {
    let (doorbells, how) = role_guide(conn, team, alias, sid, "master");
    json!({
        "ok": true,
        "role": "master",
        "epoch": epoch,
        "external_waiting": unread_count(conn, team, alias),
        "handover_note": note,
        "doorbells": doorbells,
        "how": how,
        "next": [
            format!("arm the external doorbell: {}", external_doorbell_cmd(team, alias)),
            "poll() to read the external mail that waited".to_string(),
        ],
    })
}

// a name somebody chose for this session, with rename, pool_join or Claude Code's /rename
fn chosen(m: &Member) -> bool { m.pinned || m.name != format!("s-{}", short(&m.sid, 8)) }

// what the terminal tab says about this session. empty when it has no address of its own
pub(crate) fn label(conn: &Connection, team: &str, alias: &str) -> String {
    if !durable(team, alias) { return String::new(); }
    let me = session_id().and_then(|s| member(conn, &pool_key(team, alias), &s)).filter(chosen);
    match me {
        Some(m) => format!("{} · {}", repo_id(team, alias), m.name),
        None => repo_id(team, alias),
    }
}

// pool_join under another name, for the user: the tab and the address change together
pub(crate) fn tool_rename(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let raw = args["name"].as_str().unwrap_or("").trim();
    if !raw.is_empty() && normalize_name(raw).is_empty() {
        return Ok(fail("bad_name", format!("`{}` has no letter or digit to make a name of", raw), vec!["rename(name) with a short word such as api".into()], "join"));
    }
    if raw.is_empty() {
        if let Some(sid) = session_id() {
            conn.execute("UPDATE pool_members SET pinned=0 WHERE pool=?1 AND session_id=?2", params![pool_key(team, alias), sid])?;
        }
    }
    let out = tool_pool_join(conn, team, alias, args)?;
    if !out["ok"].as_bool().unwrap_or(false) { return Ok(out); }
    Ok(json!({"ok": true, "name": out["name"], "tab": label(conn, team, alias),
        "address": format!("pool:{}", out["name"].as_str().unwrap_or("")),
        "note": "the other sessions of this repo reach you at address. the tab shows it in iTerm2 and WezTerm, if the user's tab title uses it (agent-bus help pools#terminal-tabs)"}))
}

pub(crate) fn tool_pool_role(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let Some(sid) = session_id() else { return Ok(no_session()) };
    if !durable(team, alias) {
        return Ok(not_in_repo(team, alias));
    }
    let pool = pool_key(team, alias);
    let Some(me) = member(conn, &pool, &sid) else { return Ok(not_joined(team, alias)) };
    let repo = repo_id(team, alias);
    let cur = master_sid(conn, &pool);
    let note = args["note"].as_str().filter(|s| !s.trim().is_empty());
    let action = args["action"].as_str().unwrap_or("");

    let not_master = |what: &str| {
        let who = cur.as_ref().map(|s| name_of(conn, &pool, s)).unwrap_or_else(|| "nobody".into());
        fail(
            "not_master",
            format!("only the master can {}; the master of {} is {}", what, repo, who),
            vec![
                "pool() shows members and roles".into(),
                "pool_role(take) makes you master, but only when the user explicitly asks for it".into(),
            ],
            "master",
        )
    };

    match action {
        "take" => {
            if cur.as_deref() == Some(sid.as_str()) {
                let epoch = master_row(conn, &pool).map(|m| m.epoch).unwrap_or(0);
                let mut v = became_master(conn, team, alias, &sid, epoch, None);
                v["note"] = json!("you were already master; nothing changed");
                return Ok(v);
            }
            let prev = cur.as_ref().map(|s| name_of(conn, &pool, s)).unwrap_or_else(|| "nobody".into());
            let epoch = set_master(conn, &pool, Some(&sid), "take", note)?;
            write_marker(team, alias, Some(&sid), epoch, &me.name);
            touch(conn, &pool, &sid, "master");
            announce(
                conn,
                &pool,
                format!("ROLE: master of {} moved {} -> {} (epoch {}, take)", repo, prev, me.name, epoch),
            );
            Ok(became_master(conn, team, alias, &sid, epoch, None))
        }
        "give" => {
            if cur.as_deref() != Some(sid.as_str()) {
                return Ok(not_master("give the role away"));
            }
            let to = normalize_name(args["to"].as_str().unwrap_or(""));
            let Some(target) = member_by_name(conn, &pool, &to) else {
                let names: Vec<String> = members(conn, &pool).into_iter().map(|m| m.name).collect();
                return Ok(fail(
                    "member_unknown",
                    format!("no session named '{}' in the pool of {} (members: {})", to, repo, names.join(", ")),
                    vec!["pool() lists the current names; pass one as to".into()],
                    "members",
                ));
            };
            if target.sid == sid {
                return Ok(json!({"ok": true, "role": "master", "note": "you are already master; nothing changed"}));
            }
            let epoch = set_master(conn, &pool, Some(&target.sid), "give", note)?;
            write_marker(team, alias, Some(&target.sid), epoch, &target.name);
            touch(conn, &pool, &sid, "worker");
            let mut body = format!(
                "ROLE: master of {} moved {} -> {} (epoch {}, give). {}: you are master now, no pool_role call needed. poll() for the external mail and arm the external doorbell",
                repo, me.name, target.name, epoch, target.name
            );
            if let Some(n) = note {
                body.push_str(&format!("\nhandover note: {}", n));
            }
            announce(conn, &pool, body);
            Ok(json!({
                "ok": true,
                "role": "worker",
                "master": target.name,
                "epoch": epoch,
                "next": [
                    "your external doorbell stops on its own within a few seconds",
                    format!("keep only the pool doorbell: {}", pool_doorbell_cmd(team, alias, &sid)),
                ],
            }))
        }
        "release" => {
            if cur.as_deref() != Some(sid.as_str()) {
                return Ok(not_master("release the role"));
            }
            let epoch = set_master(conn, &pool, None, "release", note)?;
            write_marker(team, alias, None, epoch, "");
            touch(conn, &pool, &sid, "unassigned");
            announce(
                conn,
                &pool,
                format!("ROLE: {} released master of {} (epoch {}). no master now: external mail goes to whichever session polls", me.name, repo, epoch),
            );
            Ok(json!({"ok": true, "role": "unassigned", "epoch": epoch}))
        }
        _ => Ok(fail(
            "bad_action",
            format!("unknown action '{}'", action),
            vec!["action is take, give (with to=<name>) or release".into()],
            "master",
        )),
    }
}

// ---------------------------------------------------------------- poll
pub(crate) fn poll(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<Value> {
    if !durable(team, alias) {
        return tool_poll(conn, team, alias);
    }
    let pool = pool_key(team, alias);
    let sid = session_id();
    let me = sid.as_deref().and_then(|s| member(conn, &pool, s));
    let msid = master_sid(conn, &pool);
    let repo = repo_id(team, alias);

    // no pool involvement at all: behave exactly like before pools
    if me.is_none() {
        if let Some(m) = &msid {
            if sid.as_deref() != Some(m.as_str()) && session_running(conn, m) {
                let who = name_of(conn, &pool, m);
                return Ok(fail(
                    "not_master",
                    format!("{} is the master of {}; only the master reads its external mail", who, repo),
                    vec![
                        "pool_join() joins the pool as a worker, then poll() returns pool messages".into(),
                        "pool() shows who is in the pool".into(),
                    ],
                    "master",
                ));
            }
        }
        return tool_poll(conn, team, alias);
    }
    let me = me.unwrap();
    let sid = sid.unwrap();
    let role = role_of(conn, &pool, Some(&sid));

    let mut msgs: Vec<Value> = vec![];
    let mut out = json!({"ok": true});
    if role == "worker" {
        let n = unread_count(conn, team, alias);
        if n > 0 {
            out["external_withheld"] = json!(n);
        }
    } else {
        let ext = tool_poll(conn, team, alias)?;
        for mut m in ext["messages"].as_array().cloned().unwrap_or_default() {
            m["channel"] = json!("external");
            msgs.push(m);
        }
    }
    msgs.extend(drain(conn, &pool, &sid)?);
    msgs.sort_by_key(|m| m["id"].as_i64().unwrap_or(0));

    let was = me.last_role.as_deref().unwrap_or(role);
    if was != role {
        let mrow = master_row(conn, &pool);
        let epoch = mrow.as_ref().map(|m| m.epoch).unwrap_or(0);
        let via = mrow.as_ref().map(|m| m.via.clone()).unwrap_or_default();
        let who = msid.as_ref().map(|s| name_of(conn, &pool, s)).unwrap_or_else(|| "nobody".into());
        let next: Vec<String> = match role {
            "worker" => vec![
                "your external doorbell stops on its own; arm only the pool doorbell".into(),
                pool_doorbell_cmd(team, alias, &sid),
                "pool() shows members and roles".into(),
                "pool_role(take) only if the user explicitly asks you to be master again".into(),
            ],
            "master" => vec![
                format!("arm the external doorbell: {}", external_doorbell_cmd(team, alias)),
                "keep the pool doorbell armed too".into(),
            ],
            STAND_IN => vec![
                "read and answer the external messages in this result, like the master would".into(),
                "do not ask the user about it and do not call pool_role: the master takes over again when its session is back".into(),
            ],
            _ => vec!["no master now: external mail goes to whichever session polls first".into()],
        };
        let why = if role == STAND_IN {
            format!("{} is the master of {} but its session is closed, so this session stands in for it", who, repo)
        } else if role == "worker" && was == STAND_IN {
            format!("{} is the master of {} and its session is running", who, repo)
        } else {
            format!("master of {} is now {} (epoch {}, {})", repo, who, epoch, via)
        };
        let mut rc = json!({
            "from": was, "to": role,
            "why": why,
            "next": next,
            "read": "agent-bus help pools#master",
        });
        if role == "master" {
            if let Some(n) = mrow.and_then(|m| m.note) {
                rc["handover_note"] = json!(n);
            }
        }
        out["role_changed"] = rc;
    }
    touch(conn, &pool, &sid, role);

    out["identity"] = json!(format!("{}~{}", repo, me.name));
    out["role"] = json!(role);
    out["count"] = json!(msgs.len());
    out["messages"] = json!(msgs);
    Ok(out)
}

// ---------------------------------------------------------------- send
fn ticket_footer(addr: &str, repo: &str) -> String {
    format!(
        "\n\n---\nreply once with send(to: \"{}\"). this address takes one reply; anything after that goes to {}. \
         an older agent-bus may warn that the address is not registered: the reply is still delivered.",
        addr, repo
    )
}

pub(crate) fn send(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
    let to = args["to"].as_str().unwrap_or("");
    if let Some(target) = to.strip_prefix("pool:") {
        return pool_send(conn, team, alias, target, args);
    }
    if let Some(id) = to.strip_prefix("ticket:") {
        return ticket_reply(conn, team, alias, id.trim(), args);
    }
    if to.contains('~') {
        if let Some((_, id)) = to.rsplit_once("~t-") {
            return ticket_reply(conn, team, alias, id.trim(), args);
        }
        let base = to.split('~').next().unwrap_or("");
        return Ok(fail(
            "member_direct",
            format!("'{}' is a session inside the pool of {}; it can't be written to directly from outside", to, base),
            vec![
                "if its message ended with a reply line, send to the address given there (it ends in ~t-<id>)".into(),
                format!("otherwise write to {}; its master forwards inside the pool", base),
            ],
            "tickets",
        ));
    }
    if !durable(team, alias) {
        return tool_send(conn, team, alias, args);
    }
    let pool = pool_key(team, alias);
    // a stand-in writes as the repo, so the answer reaches whoever reads its mail then
    let (Some(sid), Some(msid)) = (session_id(), running_master(conn, team, alias)) else {
        return tool_send(conn, team, alias, args);
    };
    if sid == msid {
        return tool_send(conn, team, alias, args);
    }
    let Some(me) = member(conn, &pool, &sid) else {
        return Ok(not_joined(team, alias));
    };
    worker_send(conn, team, alias, &me, to, args)
}

fn pool_send(conn: &Connection, team: &str, alias: &str, target: &str, args: &Value) -> rusqlite::Result<Value> {
    let Some(sid) = session_id() else { return Ok(no_session()) };
    if !durable(team, alias) {
        return Ok(not_in_repo(team, alias));
    }
    let pool = pool_key(team, alias);
    let Some(me) = member(conn, &pool, &sid) else { return Ok(not_joined(team, alias)) };
    let target = target.trim();
    let (ra, label) = if target == "*" || target.is_empty() || target == "all" {
        ("*".to_string(), "pool:*".to_string())
    } else {
        let name = normalize_name(target);
        match member_by_name(conn, &pool, &name) {
            Some(m) => (m.sid, format!("pool:{}", m.name)),
            None => {
                let names: Vec<String> = members(conn, &pool).into_iter().map(|m| m.name).collect();
                return Ok(fail(
                    "member_unknown",
                    format!("no session named '{}' in the pool of {} (members: {})", name, repo_id(team, alias), names.join(", ")),
                    vec!["pool() lists the current names".into(), "send(to: \"pool:*\") reaches every other session".into()],
                    "members",
                ));
            }
        }
    };
    let (id, task_id) = post(conn, &pool, &pool, &sid, &ra, args)?;
    ring_members(conn, &pool, &ra, &sid);
    touch(conn, &pool, &sid, role_of(conn, &pool, Some(&sid)));
    Ok(json!({
        "ok": true, "id": id, "task_id": task_id,
        "from": format!("{}~{}", repo_id(team, alias), me.name),
        "to": label,
    }))
}

fn worker_send(conn: &Connection, team: &str, alias: &str, me: &Member, to: &str, args: &Value) -> rusqlite::Result<Value> {
    let repo = repo_id(team, alias);
    let pool = pool_key(team, alias);
    if to == "all" || to == "*" || to == "everyone" || to.starts_with("team:") {
        let m = master_sid(conn, &pool).map(|s| name_of(conn, &pool, &s)).unwrap_or_default();
        return Ok(fail(
            "worker_broadcast",
            format!("a worker can't broadcast for {}; broadcasts are the master's job", repo),
            vec![format!("ask the master in the pool: send(to: \"pool:{}\", ...)", m)],
            "tickets",
        ));
    }
    let (rt, ra) = resolve_to(to, team);
    let mut id = short_id();
    while conn
        .query_row("SELECT 1 FROM pool_tickets WHERE id=?1", params![id], |_| Ok(()))
        .optional()?
        .is_some()
    {
        id = short_id();
    }
    let now = now_ms();
    conn.execute(
        "INSERT INTO pool_tickets(id, pool, session_id, peer, created_at, expires_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, pool, me.sid, format!("{}/{}", rt, ra), now, now + TICKET_TTL_MS],
    )?;
    let addr = format!("{}/{}", team, ticket_alias(alias, &id));
    let mut a = args.clone();
    a["body"] = json!(format!("{}{}", args["body"].as_str().unwrap_or(""), ticket_footer(&addr, &repo)));
    let mut out = tool_send(conn, team, &format!("{}~{}", alias, me.name), &a)?;
    touch(conn, &pool, &me.sid, "worker");
    out["ticket"] = json!(addr);
    out["note"] = json!(format!(
        "sent as a worker: {} can reply once to {} (valid 24h); the reply lands in your pool mailbox",
        out["to"].as_str().unwrap_or(to),
        addr
    ));
    Ok(out)
}

fn ticket_reply(conn: &Connection, team: &str, alias: &str, id: &str, args: &Value) -> rusqlite::Result<Value> {
    let row: Option<(String, String, String, i64, Option<i64>)> = conn
        .query_row(
            "SELECT pool, session_id, peer, expires_at, COALESCE(used_at, msg_id) FROM pool_tickets WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((pool, sid, peer, expires_at, used_at)) = row else {
        return Ok(fail(
            "ticket_unknown",
            format!("no ticket '{}' exists on this bus", id),
            vec![
                "copy the address from the reply line at the end of the original message".into(),
                "or write to the sender's repo identity (the part of its address before ~)".into(),
            ],
            "tickets",
        ));
    };
    let repo = repo_of_pool(&pool);
    // only the agent the ticket was issued to may use it (any session of that repo)
    let me_base = format!("{}/{}", team, alias.split('~').next().unwrap_or(alias));
    if me_base != peer {
        return Ok(fail(
            "ticket_not_yours",
            format!("ticket {} was issued to {}, not {}", id, peer, me_base),
            vec![format!("write to {} instead", repo)],
            "tickets",
        ));
    }
    if used_at.is_some() {
        return Ok(fail(
            "ticket_used",
            format!("ticket {} was already answered; a ticket takes one reply", id),
            vec![format!("write to {} instead; its master forwards inside the pool", repo)],
            "tickets",
        ));
    }
    if now_ms() > expires_at {
        return Ok(fail(
            "ticket_expired",
            format!("ticket {} expired {}", id, ago(expires_at)),
            vec![format!("write to {} instead; its master forwards inside the pool", repo)],
            "tickets",
        ));
    }
    let (rteam, ralias) = split_pool(&pool);
    let (mid, task_id) = post(conn, &rteam, team, alias, &ticket_alias(&ralias, id), args)?;
    let n = conn.execute(
        "UPDATE pool_tickets SET used_at=?2, msg_id=?3 WHERE id=?1 AND msg_id IS NULL AND used_at IS NULL",
        params![id, now_ms(), mid],
    )?;
    if n == 0 {
        // lost a race with another reply; the sweep forwards this one to the repo
        let _ = sweep_tickets(conn, &pool);
        return Ok(fail(
            "ticket_used",
            format!("ticket {} was answered a moment ago by another reply; yours went to {}", id, repo),
            vec![format!("nothing to do; for more, write to {}", repo)],
            "tickets",
        ));
    }
    write_pool_flag(conn, &pool, &sid);
    let _ = mark_seen(conn, team, alias);
    Ok(json!({
        "ok": true, "id": mid, "task_id": task_id,
        "from": format!("{}/{}", team, alias),
        "to": format!("{}~{}", repo, name_of(conn, &pool, &sid)),
        "note": format!("ticket {} is now closed; to continue the conversation write to {}", id, repo),
    }))
}

// ---------------------------------------------------------------- doorbell fencing
// Some(line to print) when this session must not run the external doorbell
pub(crate) fn external_fence(conn: &Connection, team: &str, alias: &str) -> Option<String> {
    let me = session_id()?;
    let (msid, epoch, name) = read_marker(team, alias)?;
    if msid == me || !session_running(conn, &msid) {
        return None;
    }
    Some(format!(
        "ROLE: external doorbell for {}/{} stopped: this session is not the master (master: {}, epoch {}). \
         arm only your pool doorbell: {} . details: pool() or `agent-bus help pools`",
        team,
        alias,
        name,
        epoch,
        pool_doorbell_cmd(team, alias, &me)
    ))
}

pub(crate) const MANUAL: &str = include_str!("../docs/pools.md");

pub(crate) fn tool_help(args: &Value) -> Value {
    let topic = args["topic"].as_str().unwrap_or("pools");
    match topic.split('#').next().unwrap_or("") {
        "pools" | "pool" | "" => json!({"ok": true, "topic": "pools", "text": MANUAL}),
        "bus" => json!({"ok": true, "topic": "bus", "text": crate::mcp::BUS_MANUAL}),
        "release" => json!({"ok": true, "topic": "release", "text": crate::release::MANUAL}),
        "events" => json!({"ok": true, "topic": "events", "text": include_str!("../docs/events.md")}),
        other => fail(
            "unknown_topic",
            format!("no help topic '{}'", other),
            vec!["help(topic: \"bus\")".into(), "help(topic: \"pools\")".into()],
            "",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_schema;
    use crate::mailbox::tool_sync;
    use crate::identity::tool_register;

    fn db() -> Connection {
        use std::sync::Once;
        static O: Once = Once::new();
        O.call_once(|| {
            let d = std::env::temp_dir().join(format!("agent-bus-test-{}", std::process::id()));
            std::env::set_var("AGENT_BUS_HOME", d);
        });
        let c = Connection::open_in_memory().unwrap();
        init_schema(&c).unwrap();
        tool_register(&c, "repo", "app", &json!({})).unwrap();
        tool_register(&c, "infra", "home", &json!({})).unwrap();
        tool_register(&c, "infra", "dns", &json!({})).unwrap();
        c
    }

    fn as_sid(sid: Option<&str>) {
        TEST_SID.with(|s| *s.borrow_mut() = sid.map(|x| x.to_string()));
    }

    fn join_as(c: &Connection, alias: &str, sid: &str, name: &str) -> Value {
        as_sid(Some(sid));
        tool_register(c, "repo", alias, &json!({})).unwrap();
        tool_pool_join(c, "repo", alias, &json!({"name": name})).unwrap()
    }

    fn join(c: &Connection, sid: &str, name: &str) -> Value {
        join_as(c, "app", sid, name)
    }

    fn bodies(v: &Value) -> Vec<String> {
        v["messages"].as_array().unwrap().iter().map(|m| m["body"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn rename_changes_the_tab_and_the_address_together() {
        let c = db();
        as_sid(Some("cccc3333-x"));
        assert_eq!(label(&c, "repo", "app"), "repo/app");
        tool_pool_join(&c, "repo", "app", &json!({})).unwrap();
        assert_eq!(label(&c, "repo", "app"), "repo/app");
        let r = tool_rename(&c, "repo", "app", &json!({"name":"Back office"})).unwrap();
        assert_eq!((&r["name"], &r["address"], &r["tab"]), (&json!("back-office"), &json!("pool:back-office"), &json!("repo/app · back-office")));
        // a later join keeps it
        assert_eq!(tool_pool_join(&c, "repo", "app", &json!({})).unwrap()["name"], "back-office");
        assert_eq!(tool_rename(&c, "repo", "app", &json!({"name":"\u{1b}]0;x\u{7}"})).unwrap()["name"], "0-x");
        assert_eq!(tool_rename(&c, "repo", "app", &json!({"name":"---"})).unwrap()["error"], "bad_name");
        assert_eq!(tool_rename(&c, "repo", "app", &json!({"name":""})).unwrap()["tab"], "repo/app");
        assert_eq!(label(&c, "tmp", "x"), "");
        as_sid(None);
    }

    #[test]
    fn join_names_and_pool_chat() {
        let c = db();
        let a = join(&c, "aaaa1111-x", "Server");
        assert_eq!(a["name"], "server");
        assert_eq!(a["role"], "unassigned");
        assert_eq!(a["you"], "repo/app~server");
        // same name from another session gets a suffix
        let b = join(&c, "bbbb2222-y", "server");
        assert_eq!(b["name"], "server-bbbb");

        as_sid(Some("aaaa1111-x"));
        let r = send(&c, "repo", "app", &json!({"to": "pool:server-bbbb", "body": "hi b"})).unwrap();
        assert!(r["ok"].as_bool().unwrap(), "{}", r);
        let r = send(&c, "repo", "app", &json!({"to": "pool:*", "body": "hi all"})).unwrap();
        assert!(r["ok"].as_bool().unwrap());

        as_sid(Some("bbbb2222-y"));
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!(bodies(&p), vec!["hi b", "hi all"]);
        assert_eq!(p["messages"][0]["channel"], "pool");
        assert_eq!(p["messages"][0]["from"], "repo/app~server");
        assert_eq!(p["identity"], "repo/app~server-bbbb");

        // sender doesn't get its own broadcast back
        as_sid(Some("aaaa1111-x"));
        assert_eq!(poll(&c, "repo", "app").unwrap()["count"], 0);

        let r = send(&c, "repo", "app", &json!({"to": "pool:nobody", "body": "x"})).unwrap();
        assert_eq!(r["error"], "member_unknown");
        assert!(r["next"].as_array().is_some());
        assert_eq!(r["read"], "agent-bus help pools#members");
    }

    #[test]
    fn no_master_keeps_old_behaviour() {
        let c = db();
        join(&c, "s1", "one");
        tool_send(&c, "infra", "home", &json!({"to": "repo/app", "body": "ext"})).unwrap();
        as_sid(Some("s1"));
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!(bodies(&p), vec!["ext"]);
        assert_eq!(p["messages"][0]["channel"], "external");
        // a session that never joined still polls like before
        as_sid(None);
        tool_send(&c, "infra", "home", &json!({"to": "repo/app", "body": "ext2"})).unwrap();
        assert_eq!(bodies(&poll(&c, "repo", "app").unwrap()), vec!["ext2"]);
    }

    #[test]
    fn master_take_give_and_fencing() {
        let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let c = db();
        join(&c, "m1", "lead");
        join(&c, "w1", "api");
        beat(&c, std::process::id() as i64, "m1", now_ms());
        beat(&c, std::os::unix::process::parent_id() as i64, "w1", now_ms());

        as_sid(Some("m1"));
        let t = tool_pool_role(&c, "repo", "app", &json!({"action": "take"})).unwrap();
        assert_eq!(t["role"], "master");
        assert_eq!(t["epoch"], 1);
        assert_eq!(read_marker("repo", "app").unwrap().0, "m1");

        tool_send(&c, "infra", "home", &json!({"to": "repo/app", "body": "ext"})).unwrap();

        // the worker sees the swap notice but no external mail
        as_sid(Some("w1"));
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!(p["role"], "worker");
        assert_eq!(p["external_withheld"], 1);
        assert!(bodies(&p)[0].starts_with("ROLE: master of repo/app moved nobody -> lead"));
        assert!(external_fence(&c, "repo", "app").is_some());
        let r = tool_pool_role(&c, "repo", "app", &json!({"action": "give", "to": "lead"})).unwrap();
        assert_eq!(r["error"], "not_master");

        // a session outside the pool is refused, with a way in
        as_sid(Some("stranger"));
        let r = poll(&c, "repo", "app").unwrap();
        assert_eq!(r["error"], "not_master");
        assert!(r["next"][0].as_str().unwrap().contains("pool_join"));

        as_sid(Some("m1"));
        assert!(external_fence(&c, "repo", "app").is_none());
        let p = poll(&c, "repo", "app").unwrap();
        let b = bodies(&p);
        assert!(b[0].starts_with("ROLE: "));
        assert_eq!(b[1], "ext");
        assert_eq!(p["messages"][1]["channel"], "external");

        let g = tool_pool_role(&c, "repo", "app", &json!({"action": "give", "to": "api", "note": "dns reply pending"})).unwrap();
        assert_eq!(g["master"], "api");
        assert_eq!(g["epoch"], 2);

        // old master already got its next steps in the give result
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!(p["role"], "worker");
        assert!(p.get("role_changed").is_none());
        assert!(external_fence(&c, "repo", "app").unwrap().contains("master: api"));

        // new master: told about the change, gets the note
        as_sid(Some("w1"));
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!(p["role"], "master");
        assert_eq!(p["role_changed"]["to"], "master");
        assert_eq!(p["role_changed"]["handover_note"], "dns reply pending");

        // a master replaced by someone else's take learns why and what to do
        as_sid(Some("m1"));
        tool_pool_role(&c, "repo", "app", &json!({"action": "take"})).unwrap();
        as_sid(Some("w1"));
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!(p["role_changed"]["from"], "master");
        assert_eq!(p["role_changed"]["to"], "worker");
        assert!(p["role_changed"]["why"].as_str().unwrap().contains("lead (epoch 3, take)"));
        assert!(p["role_changed"]["next"].as_array().unwrap().len() >= 2);
        assert_eq!(p["role_changed"]["read"], "agent-bus help pools#master");

        as_sid(Some("m1"));
        let r = tool_pool_role(&c, "repo", "app", &json!({"action": "release"})).unwrap();
        assert_eq!(r["role"], "unassigned");
        assert!(read_marker("repo", "app").is_none());
    }

    fn beat(c: &Connection, pid: i64, sid: &str, seen: i64) {
        c.execute(
            "INSERT OR REPLACE INTO procs(pid, kind, identity, session_id, started_at, last_seen) VALUES(?1, 'serve', 'repo/app', ?2, ?3, ?3)",
            params![pid, sid, seen],
        ).unwrap();
    }

    #[test]
    fn open_sessions_stand_in_for_a_closed_master() {
        let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let c = db();
        join(&c, "m1", "lead");
        as_sid(Some("m1"));
        tool_pool_role(&c, "repo", "app", &json!({"action": "take"})).unwrap();
        let ext = |body: &str| { tool_send(&c, "infra", "home", &json!({"to": "repo/app", "body": body})).unwrap(); };
        let me = std::process::id() as i64;

        // the master's session runs: the worker gets no external mail
        beat(&c, me, "m1", now_ms());
        assert_eq!(join(&c, "w1", "api")["role"], "worker");
        ext("one");
        as_sid(Some("w1"));
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!((p["role"].as_str(), p["external_withheld"].as_i64()), (Some("worker"), Some(1)));
        assert!(!reads_external(&c, "repo", "app", &["w1".into()]) && reads_external(&c, "repo", "app", &["m1".into()]));

        // closed: the mail that waited is read, and nobody has to ask
        c.execute("DELETE FROM procs", []).unwrap();
        ext("two");
        assert!(reads_external(&c, "repo", "app", &["w1".into()]));
        assert!(external_fence(&c, "repo", "app").is_none());
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!(p["role"], STAND_IN);
        assert_eq!(p["role_changed"]["to"], STAND_IN);
        assert!(bodies(&p).join(" ").ends_with("one two"), "{}", p);
        let w = join(&c, "w1", "api");
        assert_eq!(w["role"], STAND_IN);
        assert!(w["how"][1].as_str().unwrap().contains("do not ask"));
        // it answers as the repo, not through a one-shot ticket
        let s = send(&c, "repo", "app", &json!({"to": "infra/home", "body": "done"})).unwrap();
        assert!(s.get("ticket").is_none() && s["from"] == "repo/app", "{}", s);
        // so does a session that never joined
        ext("three");
        as_sid(Some("stranger"));
        assert_eq!(bodies(&poll(&c, "repo", "app").unwrap()), vec!["three"]);

        // the role never moved: the master is back and reads its mail again
        assert_eq!(master_sid(&c, &pool_key("repo", "app")).as_deref(), Some("m1"));
        beat(&c, me, "m1", now_ms());
        ext("four");
        as_sid(Some("w1"));
        let p = poll(&c, "repo", "app").unwrap();
        assert_eq!((p["role"].as_str(), p["external_withheld"].as_i64()), (Some("worker"), Some(1)));
        assert!(p["role_changed"]["why"].as_str().unwrap().contains("is running"));
        as_sid(Some("m1"));
        assert!(bodies(&poll(&c, "repo", "app").unwrap()).join(" ").contains("four"));

        // a stale heartbeat counts as closed, even with a live pid
        beat(&c, me, "m1", now_ms() - crate::release::ROW_TTL_MS - 1);
        assert_eq!(role_of(&c, &pool_key("repo", "app"), Some("w1")), STAND_IN);
    }

    #[test]
    fn unassigned_join_says_mail_arrives() {
        let c = db();
        let a = join(&c, "aaaa1111-x", "solo");
        assert_eq!(a["role"], "unassigned");
        assert!(a["how"][0].as_str().unwrap().contains("receives the repo's external mail"), "{}", a["how"]);
    }

    #[test]
    fn worker_ticket_is_one_shot() {
        let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let c = db();
        join_as(&c, "tix", "m2", "lead");
        join_as(&c, "tix", "w2", "api");
        as_sid(Some("m2"));
        beat(&c, std::process::id() as i64, "m2", now_ms());
        tool_pool_role(&c, "repo", "tix", &json!({"action": "take"})).unwrap();

        as_sid(Some("w2"));
        let s = send(&c, "repo", "tix", &json!({"to": "infra/home", "body": "which dns?"})).unwrap();
        assert!(s["ok"].as_bool().unwrap(), "{}", s);
        let ticket = s["ticket"].as_str().unwrap().to_string();
        let r = send(&c, "repo", "tix", &json!({"to": "team:infra", "body": "all"})).unwrap();
        assert_eq!(r["error"], "worker_broadcast");

        as_sid(None);
        let got = tool_poll(&c, "infra", "home").unwrap();
        assert_eq!(got["messages"][0]["from"], "repo/tix~api");
        assert!(got["messages"][0]["body"].as_str().unwrap().contains(&format!("send(to: \"{}\")", ticket)));

        let r = send(&c, "infra", "dns", &json!({"to": ticket, "body": "me?"})).unwrap();
        assert_eq!(r["error"], "ticket_not_yours");
        let r = send(&c, "infra", "home", &json!({"to": ticket, "body": "use 10.0.0.1"})).unwrap();
        assert!(r["ok"].as_bool().unwrap(), "{}", r);
        let r = send(&c, "infra", "home", &json!({"to": ticket, "body": "again"})).unwrap();
        assert_eq!(r["error"], "ticket_used");
        assert!(r["next"][0].as_str().unwrap().contains("repo/tix"));
        let r = send(&c, "infra", "home", &json!({"to": "repo/tix~api", "body": "direct"})).unwrap();
        assert_eq!(r["error"], "member_direct");

        as_sid(Some("w2"));
        let p = poll(&c, "repo", "tix").unwrap();
        let t: Vec<&Value> = p["messages"].as_array().unwrap().iter().filter(|m| m["channel"] == "ticket").collect();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0]["body"], "use 10.0.0.1");
        assert_eq!(t[0]["from"], "infra/home");
    }

    // an agent on an older agent-bus knows nothing about tickets: it sends to the
    // address as a plain team/alias, and can't be refused a second reply
    #[test]
    fn ticket_works_with_an_older_sender() {
        let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let c = db();
        join_as(&c, "old", "m3", "lead");
        join_as(&c, "old", "w3", "api");
        as_sid(Some("m3"));
        beat(&c, std::process::id() as i64, "m3", now_ms());
        tool_pool_role(&c, "repo", "old", &json!({"action": "take"})).unwrap();
        poll(&c, "repo", "old").unwrap();

        as_sid(Some("w3"));
        poll(&c, "repo", "old").unwrap();
        let s = send(&c, "repo", "old", &json!({"to": "infra/home", "body": "q?"})).unwrap();
        let addr = s["ticket"].as_str().unwrap().to_string();
        assert!(addr.starts_with("repo/old~t-"), "{}", addr);

        // tool_send is exactly what an older binary runs
        as_sid(None);
        tool_send(&c, "infra", "home", &json!({"to": addr, "body": "answer 1"})).unwrap();
        tool_send(&c, "infra", "home", &json!({"to": addr, "body": "answer 2"})).unwrap();
        tool_send(&c, "infra", "dns", &json!({"to": addr, "body": "not mine"})).unwrap();

        // the worker's doorbell sees the reply before anyone polls
        assert!(session_unread(&c, "repo", "old", "w3") > 0);

        as_sid(Some("w3"));
        let p = poll(&c, "repo", "old").unwrap();
        let t: Vec<&Value> = p["messages"].as_array().unwrap().iter().filter(|m| m["channel"] == "ticket").collect();
        assert_eq!(t.len(), 1, "{}", p);
        assert_eq!(t[0]["body"], "answer 1");
        assert_eq!(session_unread(&c, "repo", "old", "w3"), 0);

        // the extra replies went to the repo's own mailbox, for the master
        as_sid(Some("m3"));
        let p = poll(&c, "repo", "old").unwrap();
        let ext: Vec<String> = p["messages"].as_array().unwrap().iter()
            .filter(|m| m["channel"] == "external").map(|m| m["body"].as_str().unwrap().to_string()).collect();
        assert_eq!(ext.len(), 2, "{:?}", ext);
        assert!(ext[0].contains("already been answered") && ext[0].ends_with("answer 2"));
        assert!(ext[1].contains("not issued to") && ext[1].ends_with("not mine"));

        // a reply filed under an id the worker's cursor has already passed
        as_sid(Some("w3"));
        let s = send(&c, "repo", "old", &json!({"to": "infra/home", "body": "q2?"})).unwrap();
        let addr2 = s["ticket"].as_str().unwrap().to_string();
        as_sid(None);
        let late = tool_send(&c, "infra", "home", &json!({"to": addr2, "body": "late answer"})).unwrap();
        as_sid(Some("m3"));
        send(&c, "repo", "old", &json!({"to": "pool:api", "body": "newer pool msg"})).unwrap();
        // move the worker's cursor past the reply without a sweep, as an old binary did
        c.execute("UPDATE cursors SET last_id=?3 WHERE team=?1 AND alias=?2",
            params![pool_key("repo", "old"), "w3", late["id"].as_i64().unwrap() + 1]).unwrap();
        assert!(session_unread(&c, "repo", "old", "w3") > 0);
        as_sid(Some("w3"));
        let p = poll(&c, "repo", "old").unwrap();
        assert!(bodies(&p).contains(&"late answer".to_string()), "{}", p);
        assert_eq!(session_unread(&c, "repo", "old", "w3"), 0);

        // nothing is forwarded twice
        as_sid(Some("w3"));
        poll(&c, "repo", "old").unwrap();
        as_sid(Some("m3"));
        assert_eq!(poll(&c, "repo", "old").unwrap()["count"], 0);
    }

    #[test]
    fn sessions_that_never_joined_are_listed() {
        let c = db();
        join_as(&c, "seen", "j1", "lead");
        as_sid(Some("lurker-1234"));
        note_session(&c, "repo", "seen");
        note_session(&c, "repo", "seen");
        let v = tool_pool(&c, "repo", "seen").unwrap();
        let ms = v["members"].as_array().unwrap();
        assert_eq!(ms.len(), 2, "{}", v);
        assert_eq!(ms[1]["name"], "s-lurker12");
        assert_eq!(ms[1]["role"], "not joined");
        assert_eq!(ms[1]["you"], true);
        // joining moves it out of the not-joined list
        tool_pool_join(&c, "repo", "seen", &json!({"name": "late"})).unwrap();
        let v = tool_pool(&c, "repo", "seen").unwrap();
        let names: Vec<&str> = v["members"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["late", "lead"]);
    }

    #[test]
    fn sync_leaves_pool_cursors_alone() {
        let c = db();
        join(&c, "s9", "solo");
        let v = tool_sync(&c, true).unwrap();
        assert_eq!(v["pruned_cursors"], 0);
        assert!(member(&c, &pool_key("repo", "app"), "s9").is_some());
    }

    #[test]
    fn names_normalize() {
        assert_eq!(normalize_name("SERVER"), "server");
        assert_eq!(normalize_name("Fix login bug"), "fix-login-bug");
        assert_eq!(normalize_name("  --a__b!! "), "a-b");
        assert_eq!(normalize_name("é"), "");
        assert_eq!(normalize_name(&"x".repeat(40)).len(), 32);
    }
}
