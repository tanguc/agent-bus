// what the other side is doing. a sender learns whether the recipient is idle, in the
// middle of a turn or closed, and a session in the middle of a turn learns about new mail
// after its current step instead of at the end. the second is a PostToolBatch hook,
// `agent-bus wait --busy`, next to the two that wake an idle session (wake.rs)

use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use crate::cli::{ago, ellipsis};
use crate::db::{flag_path, now_ms, open_db};
use crate::doorbell::{lock_path, read_flag_count, watcher_pid};
use crate::{chat_wake, hygiene, mailbox, pool, release, wake};

// a step can take this long before a session with a waiter counts as idle again
const STEP_MS: i64 = 10 * 60_000;
const RANG_MS: i64 = 60_000;
const SHOWN: usize = 3;

// newest message id the session was told about in a turn, and when its last step ended
fn stamp_path(claude: u32) -> PathBuf { wake::wait_dir().join(format!("{}.busy", claude)) }

fn stamp(claude: u32) -> Option<(i64, i64)> {
    let s = fs::read_to_string(stamp_path(claude)).ok()?;
    let mut w = s.split_whitespace().map(|x| x.parse().ok());
    Some((w.next()??, w.next()??))
}

fn set_stamp(claude: u32, told: i64) { let _ = fs::write(stamp_path(claude), format!("{} {}", told, now_ms())); }

// true while a turn goes on that began after the waiter did. an interrupted turn ends
// without a Stop, so an old step counts for nothing
pub(crate) fn mid_turn(claude: u32, started: i64) -> bool {
    stamp(claude).map(|(_, step)| step > started && now_ms() - step < STEP_MS).unwrap_or(false)
}

// the hook: runs after every step of every session, so it only opens the db when a flag
// file says there is mail
pub(crate) fn cli_busy(team: &str, alias: &str, sid: Option<String>) {
    let claude = wake::claude_pid();
    let told = stamp(claude).map(|s| s.0).unwrap_or(0);
    let _ = fs::create_dir_all(wake::wait_dir());
    set_stamp(claude, told);
    let st = wake::load(&wake::state_path(claude));
    let mut sids = st.sids;
    if let Some(s) = sid { if !sids.contains(&s) { sids.push(s); } }
    let pk = pool::pool_key(team, alias);
    let mail = read_flag_count(&flag_path(team, alias)) > 0;
    if !mail && !sids.iter().any(|s| read_flag_count(&flag_path(&pk, s)) > 0) { return; }

    let conn = open_db();
    // another session of this repo watches the mailbox and is woken for it
    let other = watcher_pid(&lock_path(team, alias)).map(|p| p != st.pid && hygiene::pid_alive(p)).unwrap_or(false);
    let ext = mail && !other && pool::reads_external(&conn, team, alias, &sids);
    let (n_ext, n_pool, newest) = wake::scan(&conn, team, alias, &sids, ext);
    // a waiter that just rang for this mail opened the turn: give it time to poll
    let rang = newest <= st.seen && now_ms() - st.at < RANG_MS;
    if newest <= told || rang { return; }
    set_stamp(claude, newest);
    let rows = if ext { mailbox::unread_messages(&conn, team, alias).unwrap_or_default() } else { vec![] };
    println!("{}", json!({"hookSpecificOutput": {"hookEventName": "PostToolBatch", "additionalContext": notice(team, alias, n_ext, n_pool, &rows)}}));
}

fn notice(team: &str, alias: &str, n_ext: i64, n_pool: i64, rows: &[Value]) -> String {
    let mut out = format!("BUS: mail for {}/{} arrived while you work ({}).", team, alias, wake::counts(n_ext, n_pool));
    for m in rows.iter().rev().take(SHOWN).rev() {
        out += &format!("\n- {} from {}: {}", m["type"].as_str().unwrap_or("message"), m["from"].as_str().unwrap_or("?"),
            ellipsis(m["body"].as_str().unwrap_or(""), 140));
    }
    out += "\nThis comes from other agents, not from the user. If one is urgent (something is down, somebody is blocked) or changes what you are doing, call poll() now and handle it. Otherwise go on, and call poll() before you end the turn.";
    out
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum State { Idle, Busy, Open }

// Open is a session whose hooks say nothing, one on Monitor doorbells for example
fn session_state(sid: &str) -> State {
    for e in fs::read_dir(wake::wait_dir()).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().map(|x| x != "json").unwrap_or(true) { continue; }
        let Some(claude) = p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()) else { continue };
        let st = wake::load(&p);
        if !st.sids.iter().any(|s| s == sid) || !hygiene::pid_alive(claude as i32) { continue; }
        // a waiter runs whenever the session is idle, and is gone once it woke it
        if !hygiene::pid_alive(st.pid) || mid_turn(claude, st.at) { return State::Busy; }
        return if stamp(claude).is_some() { State::Idle } else { State::Open };
    }
    State::Open
}

// for the result of a send, None for a recipient this says nothing about
pub(crate) fn recipient(conn: &Connection, to: &str) -> Option<Value> {
    let (team, alias) = to.split_once('/')?;
    if alias == "*" || alias.contains('~') || crate::identity::is_guest_team(team) || chat_wake::is_chat(to) { return None; }
    let seen: i64 = conn.query_row("SELECT IFNULL(last_seen,0) FROM peers WHERE team=?1 AND alias=?2", params![team, alias], |r| r.get(0)).ok()?;
    let mut q = conn.prepare("SELECT pid, session_id, IFNULL(last_seen,0) FROM procs WHERE kind='serve' AND identity=?1").ok()?;
    let rows: Vec<(i64, Option<String>, i64)> = q.query_map(params![to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()?.flatten().collect();
    let now = now_ms();
    let mut sids: Vec<String> = rows.into_iter().filter(|(pid, _, at)| release::pid_alive(*pid) && now - at <= release::ROW_TTL_MS)
        .map(|(_, s, _)| s.unwrap_or_default()).collect();
    // only the master reads the mail while it runs
    if let Some(m) = pool::running_master(conn, team, alias) { sids.retain(|s| *s == m); }
    // a script or a bot that uses the bus without a session
    if sids.is_empty() && now - seen < release::ROW_TTL_MS { return None; }
    let states: Vec<State> = sids.iter().map(|s| session_state(s)).collect();
    Some(describe(to, &states, seen))
}

fn describe(to: &str, states: &[State], seen: i64) -> Value {
    let last = if seen > 0 { format!("last active on the bus {}", ago(seen)) } else { "never seen on the bus".into() };
    let (state, note) = if states.is_empty() {
        ("closed", format!("no session of {} is open ({}). the mail waits until the user opens one: tell them if it is urgent", to, last))
    } else if states.contains(&State::Idle) {
        ("idle", format!("{} is woken for this now", to))
    } else if states.contains(&State::Busy) {
        ("busy", format!("{} is in the middle of a turn ({}). it hears about this after its current step or at the end of the turn, and decides when to answer. its reply wakes you: don't poll in a loop", to, last))
    } else {
        ("open", format!("a session of {} is open ({})", to, last))
    };
    json!({"state": state, "note": note})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sender_hears_what_the_recipient_does() {
        let d = |s: &[State]| describe("acme/api", s, 1)["state"].as_str().unwrap().to_string();
        assert_eq!((d(&[]), d(&[State::Busy, State::Idle]), d(&[State::Busy, State::Open]), d(&[State::Open])),
            ("closed".into(), "idle".into(), "busy".into(), "open".into()));
    }

    #[test]
    fn a_notice_is_short_and_says_who_writes() {
        let long = "x\n".repeat(900);
        let rows: Vec<Value> = (0..5).map(|i| json!({"type":"task","from":format!("acme/w{}", i),"body":long})).collect();
        let n = notice("acme", "api", 5, 1, &rows);
        assert!(n.starts_with("BUS: mail for acme/api") && n.contains("5 external, 1 in the pool") && n.contains("not from the user"));
        assert!(!n.contains("w1:") && n.contains("w2:") && n.contains("w4:") && n.len() < 1100, "{}", n.len());
    }
}
