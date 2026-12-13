// append-only JSONL event log under the bus home, so a lost or late delivery can
// be traced after the fact. opt-in with AGENT_BUS_LOG=1. message bodies are never
// written, only their size.
//
// several processes (one MCP server per session, CLI, doorbells) append to the
// same file. each event is one write of one line with O_APPEND, so lines do not
// interleave. rotation is a rename; two processes racing past the cap can shift
// the generations twice, which only loses ordering across files, never lines.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;
const KEEP: u32 = 3;

#[cfg(test)]
thread_local! {
    // per-thread switch so parallel tests that send and poll do not write here
    pub(crate) static FORCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(not(test))]
pub(crate) fn enabled() -> bool {
    matches!(std::env::var("AGENT_BUS_LOG").as_deref(), Ok("1") | Ok("true") | Ok("on"))
}

#[cfg(test)]
pub(crate) fn enabled() -> bool {
    FORCE.with(|f| f.get())
}

pub(crate) fn path() -> PathBuf {
    crate::bus_home().join("events.jsonl")
}

fn max_bytes() -> u64 {
    std::env::var("AGENT_BUS_LOG_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_BYTES)
}

fn rotated(n: u32) -> PathBuf {
    let mut p = path().into_os_string();
    p.push(format!(".{}", n));
    PathBuf::from(p)
}

fn rotate_if_full(extra: u64) {
    let cur = path();
    let size = fs::metadata(&cur).map(|m| m.len()).unwrap_or(0);
    if size == 0 || size + extra <= max_bytes() {
        return;
    }
    for n in (1..KEEP).rev() {
        let _ = fs::rename(rotated(n), rotated(n + 1));
    }
    let _ = fs::rename(&cur, rotated(1));
}

// best effort: logging must never fail a send or a poll
pub(crate) fn event(kind: &str, fields: Value) {
    if !enabled() {
        return;
    }
    let mut line = json!({"ts": crate::now_ms(), "pid": std::process::id(), "event": kind});
    if let (Some(dst), Some(src)) = (line.as_object_mut(), fields.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let mut text = line.to_string();
    text.push('\n');
    let _ = fs::create_dir_all(crate::bus_home());
    rotate_if_full(text.len() as u64);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path()) {
        let _ = f.write_all(text.as_bytes());
    }
}

fn cursor(conn: &Connection, team: &str, alias: &str) -> Option<i64> {
    conn.query_row(
        "SELECT last_id FROM cursors WHERE team=?1 AND alias=?2",
        params![team, alias],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

// cursors a poll can move: the identity's own, and its session's pool cursor
pub(crate) struct Cursors {
    ext: Option<i64>,
    pool: Option<(String, String, Option<i64>)>,
}

pub(crate) fn cursors(conn: &Connection, team: &str, alias: &str) -> Cursors {
    let pool = crate::pool::session_id().map(|sid| {
        let key = crate::pool::pool_key(team, alias);
        let at = cursor(conn, &key, &sid);
        (key, sid, at)
    });
    Cursors { ext: cursor(conn, team, alias), pool }
}

fn cursor_moves(conn: &Connection, team: &str, alias: &str, before: &Cursors) {
    let after = cursor(conn, team, alias);
    if after != before.ext {
        event("cursor", json!({"cursor": format!("{}/{}", team, alias), "from": before.ext, "to": after}));
    }
    if let Some((key, sid, was)) = &before.pool {
        let now = cursor(conn, key, sid);
        if now != *was {
            event("cursor", json!({"cursor": format!("{}/{}", key, sid), "from": was, "to": now}));
        }
    }
}

// called around every tool call (MCP and CLI). records send and poll, every
// cursor a poll moved, and any refusal
pub(crate) fn tool(conn: &Connection, team: &str, alias: &str, name: &str, args: &Value, out: &Value, before: Option<&Cursors>) {
    if !enabled() {
        return;
    }
    let who = format!("{}/{}", team, alias);
    if out["ok"].as_bool() == Some(false) {
        event("refusal", json!({
            "identity": who, "tool": name,
            "error": out["error"], "why": out["why"],
        }));
        return;
    }
    match name {
        "send" => event("send", json!({
            "identity": who,
            "to": args["to"], "delivered_to": out["to"], "id": out["id"],
            "type": args["type"], "state": args["state"], "task_id": out["task_id"],
            "body_bytes": args["body"].as_str().map(str::len),
        })),
        "poll" => {
            let ids: Vec<i64> = out["messages"].as_array().into_iter().flatten()
                .filter_map(|m| m["id"].as_i64()).collect();
            let after = cursors(conn, team, alias);
            event("poll", json!({
                "identity": who, "as": out["identity"], "count": out["count"], "ids": ids,
                "cursor_before": before.and_then(|b| b.ext), "cursor_after": after.ext,
                "pool_cursor_before": before.and_then(|b| b.pool.as_ref().map(|p| p.2)),
                "pool_cursor_after": after.pool.as_ref().map(|p| p.2),
            }));
            if let Some(b) = before {
                cursor_moves(conn, team, alias, b);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_at_the_cap_and_keeps_three_generations() {
        let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("ab-log-{}", crate::short_id()));
        let old_home = std::env::var("AGENT_BUS_HOME").ok();
        std::env::set_var("AGENT_BUS_HOME", &home);
        FORCE.with(|f| f.set(true));
        std::env::set_var("AGENT_BUS_LOG_MAX_BYTES", "400");

        for i in 0..60 {
            event("send", json!({"n": i, "pad": "x".repeat(40)}));
        }
        let cur = fs::read_to_string(path()).unwrap();
        assert!(cur.len() <= 400, "current log is {} bytes", cur.len());
        for n in 1..=KEEP {
            assert!(rotated(n).exists(), "missing generation {}", n);
        }
        assert!(!rotated(KEEP + 1).exists());
        // every line is whole JSON, and the newest event is in the current file
        for line in cur.lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["event"], "send");
        }
        assert!(cur.contains("\"n\":59"));

        FORCE.with(|f| f.set(false));
        std::env::remove_var("AGENT_BUS_LOG_MAX_BYTES");
        event("send", json!({"n": 60}));
        assert!(!fs::read_to_string(path()).unwrap().contains("\"n\":60"));
        match old_home {
            Some(h) => std::env::set_var("AGENT_BUS_HOME", h),
            None => std::env::remove_var("AGENT_BUS_HOME"),
        }
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn send_and_poll_never_log_bodies() {
        let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("ab-log-{}", crate::short_id()));
        let old_home = std::env::var("AGENT_BUS_HOME").ok();
        std::env::set_var("AGENT_BUS_HOME", &home);
        FORCE.with(|f| f.set(true));

        let c = Connection::open_in_memory().unwrap();
        crate::init_schema(&c);
        crate::tool_register(&c, "t", "a", &json!({})).unwrap();
        crate::tool_register(&c, "t", "b", &json!({})).unwrap();
        crate::call_tool(&c, "t", "a", "send", &json!({"to": "b", "body": "secret-body-text"}));
        crate::call_tool(&c, "t", "b", "poll", &json!({}));
        crate::call_tool(&c, "t", "a", "send", &json!({"body": "no to"}));

        let text = fs::read_to_string(path()).unwrap();
        FORCE.with(|f| f.set(false));
        assert!(!text.contains("secret-body-text"));
        let events: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let kinds: Vec<&str> = events.iter().map(|e| e["event"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["send", "poll", "cursor", "refusal"]);
        assert_eq!(events[0]["body_bytes"], 16);
        assert_eq!(events[1]["count"], 1);
        assert_eq!(events[1]["cursor_before"], Value::Null);
        assert_eq!(events[1]["cursor_after"], events[0]["id"]);
        assert_eq!(events[2]["to"], events[0]["id"]);

        match old_home {
            Some(h) => std::env::set_var("AGENT_BUS_HOME", h),
            None => std::env::remove_var("AGENT_BUS_HOME"),
        }
        fs::remove_dir_all(&home).ok();
    }
}
