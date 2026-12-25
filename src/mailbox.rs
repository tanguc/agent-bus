// the mailbox: send, poll, peek, tasks, prune, sync, the unread count and the
// doorbell flag it feeds

use serde_json::{Value, json};
use rusqlite::{Connection, OptionalExtension, params};
use crate::db::{flag_path, now_ms, short_id};
use std::fs;
use crate::{hygiene, pool};
use std::collections::HashMap;
use crate::identity::{GUEST_TEAM, all_peer_ids, expire_guests, is_guest_team, mark_seen, peer_exists, peer_ids_for_alias, peer_is_ephemeral};
use crate::cli::ellipsis;

// recipient addressing: `to` -> (recipient_team, recipient_alias)
//   "all"          -> (my_team, "*")   team broadcast
//   "*"|"everyone" -> ("*", "*")       global broadcast
//   "team:NAME"    -> (NAME, "*")      named-team broadcast
//   "team/alias"   -> (team, alias)    cross-team direct
//   "alias"        -> (my_team, alias) same-team direct
pub(crate) fn resolve_to(to: &str, my_team: &str) -> (String, String) {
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
pub(crate) const MAILBOX_WHERE: &str = "id > ?3 AND ( \
       (recipient_team=?1 AND recipient_alias=?2) \
       OR (recipient_alias='*' AND (recipient_team=?1 OR recipient_team='*') \
           AND NOT (sender_team=?1 AND sender_alias=?2)) \
     )";

pub(crate) fn read_cursor(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<i64> {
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
pub(crate) fn unread_count(conn: &Connection, team: &str, alias: &str) -> i64 {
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

pub(crate) fn touch_doorbell(conn: &Connection, rt: &str, ra: &str, my_team: &str, my_alias: &str) {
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
pub(crate) fn insert_message(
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

pub(crate) fn tool_send(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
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
    if let Some(r) = crate::presence::recipient(conn, &format!("{}/{}", rt, ra)) {
        out["recipient"] = r;
    }
    Ok(out)
}

pub(crate) fn tool_poll(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<Value> {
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
pub(crate) fn immediate<T>(conn: &Connection, f: impl FnOnce() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    if !conn.is_autocommit() {
        return f();
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let out = f()?;
    tx.commit()?;
    Ok(out)
}

// a cursor only moves forward, whatever order concurrent writers commit in
pub(crate) fn advance_cursor(conn: &Connection, team: &str, alias: &str, id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO cursors(team, alias, last_id) VALUES(?1, ?2, ?3) \
         ON CONFLICT(team, alias) DO UPDATE SET last_id=MAX(last_id, excluded.last_id)",
        params![team, alias, id],
    )?;
    Ok(())
}

pub(crate) fn write_receipts(conn: &Connection, ids: &[i64], team: &str, alias: &str) -> rusqlite::Result<()> {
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

// cursors start at 0, which delivers every broadcast the bus ever carried to a new
// mailbox. start from now, or from the first message somebody already sent to the name
pub(crate) fn start_cursor(conn: &Connection, team: &str, alias: &str) {
    let _ = conn.execute(
        "INSERT OR IGNORE INTO cursors(team, alias, last_id) VALUES(?1, ?2, COALESCE(
           (SELECT MIN(id) - 1 FROM messages WHERE recipient_team=?1 AND recipient_alias=?2),
           (SELECT MAX(id) FROM messages), 0))",
        params![team, alias],
    );
}

// unread mail of one mailbox, without moving its cursor or writing receipts
pub(crate) fn unread_messages(conn: &Connection, team: &str, alias: &str) -> rusqlite::Result<Vec<Value>> {
    let last = read_cursor(conn, team, alias)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT id, task_id, sender_team, sender_alias, recipient_team, recipient_alias, type, state, body, created_at \
         FROM messages WHERE {} ORDER BY id",
        MAILBOX_WHERE
    ))?;
    let v = stmt.query_map(params![team, alias, last], row_to_msg)?.collect();
    v
}

// read-only view — does NOT advance cursor or write receipts
pub(crate) fn tool_peek(conn: &Connection, args: &Value) -> rusqlite::Result<Value> {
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
pub(crate) const TASKS_BASE: &str = "SELECT fm.task_id, fm.type, lm.state, \
            fm.sender_team, fm.sender_alias, fm.recipient_team, fm.recipient_alias, \
            lm.body, lm.created_at \
            FROM messages fm \
            INNER JOIN (SELECT task_id, MIN(id) first_id, MAX(id) last_id \
                        FROM messages GROUP BY task_id) agg ON fm.id = agg.first_id \
            INNER JOIN messages lm ON lm.id = agg.last_id";

pub(crate) fn tool_tasks(conn: &Connection, team: &str, alias: &str, args: &Value) -> rusqlite::Result<Value> {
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

pub(crate) fn tool_prune(conn: &Connection, args: &Value) -> rusqlite::Result<Value> {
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
    let files = crate::files::sweep(conn, std::time::Duration::from_secs(3600));
    let gone = expire_guests(conn).unwrap_or(0);
    Ok(json!({"ok": true, "deleted_files": files, "deleted": n, "days": days, "deleted_guests": gone}))
}

// detect (and with fix, reconcile) bus state left dangling by deletions/renames:
//   - open tasks addressed to a recipient that is no longer a registered peer
//   - cursors belonging to a peer that no longer exists
pub(crate) fn tool_sync(conn: &Connection, fix: bool) -> rusqlite::Result<Value> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::mem;
    use crate::identity::{tool_delete_team, tool_peers, tool_register, tool_unregister};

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
        // its own identity: the tests share the inbox folder
        let c = mem();
        tool_register(&c, "strand", "client", &json!({})).unwrap();
        tool_register(&c, "strand", "classic", &json!({})).unwrap();

        // a real early message classic never receipted
        tool_send(&c, "strand", "classic", &json!({"to":"client","body":"old"})).unwrap();
        assert_eq!(unread_count(&c, "strand", "client"), 1);

        // force the cursor past it without writing a receipt (models the divergence
        // that stranded ids 3-32 below client's 5674 cursor on the live bus)
        let last: i64 = c.query_row("SELECT MAX(id) FROM messages", [], |r| r.get(0)).unwrap();
        c.execute(
            "INSERT INTO cursors(team, alias, last_id) VALUES('strand','client',?1) \
             ON CONFLICT(team, alias) DO UPDATE SET last_id=?1",
            params![last],
        ).unwrap();

        // no receipt exists, yet unread is 0 because poll can no longer reach it
        let has_receipt: i64 = c.query_row(
            "SELECT COUNT(*) FROM receipts WHERE reader_team='strand' AND reader_alias='client'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(has_receipt, 0);
        assert_eq!(unread_count(&c, "strand", "client"), 0);
        // the next flag refresh (poll/send) clears the stale positive
        write_flag(&c, "strand", "client");
        assert_eq!(fs::read_to_string(flag_path("strand", "client")).unwrap().trim(), "0");

        // a fresh message past the cursor still counts
        tool_send(&c, "strand", "classic", &json!({"to":"client","body":"new"})).unwrap();
        assert_eq!(unread_count(&c, "strand", "client"), 1);
        let _ = fs::remove_file(flag_path("strand", "client"));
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
}
