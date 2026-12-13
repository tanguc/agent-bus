// data hygiene: what a send may contain, which task states are finished, and
// cleanup of leftover files in the inbox dir. nothing here deletes message rows.
use crate::db::{inbox_dir, open_db};
use crate::identity::peer_exists;
use crate::doorbell::watcher_pid;
use serde_json::{Value, json};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use crate::pool;
use std::fs;
use std::collections::HashMap;

// message types and lifecycle states a send may carry. the mcp schema documents
// task|status|message and submitted|working|completed|failed|info; the rest are words
// the bus already understands (sync treats accepted as open, tasks treats the terminal
// synonyms as finished), so refusing them would only break senders that work today
pub(crate) const TYPES: &[&str] = &["task", "status", "message"];
pub(crate) const OPEN_STATES: &[&str] = &["submitted", "working", "accepted"];
// the single list of finished task states, used by tasks, doctor and sync
pub(crate) const TERMINAL_STATES: &[&str] =
    &["completed", "failed", "done", "closed", "canceled", "cancelled"];

pub(crate) fn state_ok(s: &str) -> bool {
    s == "info" || OPEN_STATES.contains(&s) || TERMINAL_STATES.contains(&s)
}

pub(crate) fn is_terminal(s: &str) -> bool {
    TERMINAL_STATES.contains(&s)
}

fn quoted(list: &[&str]) -> String {
    list.iter().map(|s| format!("'{}'", s)).collect::<Vec<_>>().join(",")
}

// sql list of states that are not open work: terminal ones plus 'info', which is a
// status note and never an open task
pub(crate) fn not_open_sql() -> String {
    format!("{},'info'", quoted(TERMINAL_STATES))
}

fn all_states() -> Vec<&'static str> {
    let mut v = vec!["info"];
    v.extend_from_slice(OPEN_STATES);
    v.extend_from_slice(TERMINAL_STATES);
    v
}

// ---------------------------------------------------------------- send validation
const NAME_MAX: usize = 64;

fn is_name(s: &str) -> bool {
    s.len() <= NAME_MAX
        && s.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

// ticket ids and pool session suffixes: no leading-char rule, same charset
fn is_suffix(s: &str) -> bool {
    !s.is_empty() && s.len() <= NAME_MAX && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

// the documented address forms: alias, team/alias, team:NAME, all, *, pool:NAME, pool:*,
// ticket team/alias~t-<id>. `everyone` is an old spelling of `*` that resolve_to still takes
pub(crate) fn address_ok(to: &str) -> bool {
    if matches!(to, "all" | "*" | "everyone") {
        return true;
    }
    if let Some(n) = to.strip_prefix("team:") {
        return is_name(n);
    }
    if let Some(n) = to.strip_prefix("pool:") {
        return n == "*" || is_name(n);
    }
    if let Some(n) = to.strip_prefix("ticket:") {
        return is_suffix(n);
    }
    let (base, suffix) = match to.split_once('~') {
        Some((b, s)) => (b, Some(s)),
        None => (to, None),
    };
    if let Some(s) = suffix {
        // t-<id> for a ticket, a session name for repo~name (pool.rs refuses that one itself)
        if !is_suffix(s) {
            return false;
        }
    }
    match base.split_once('/') {
        Some((t, a)) => is_name(t) && is_name(a),
        None => is_name(base),
    }
}

// shown back to the sender, so keep it short and printable
fn show(s: &str) -> String {
    let cut: String = s.chars().take(60).collect();
    format!("{:?}{}", cut, if s.chars().count() > 60 { "..." } else { "" })
}

fn refuse(code: &str, why: String, next: Vec<String>) -> Value {
    json!({
        "ok": false,
        "error": code,
        "why": why,
        "next": next,
        "read": "agent-bus help pools#errors",
    })
}

// Some(refusal) when the send must not be stored. runs before any addressing logic, so
// pool, ticket and plain sends all get the same checks
pub(crate) fn validate_send(args: &Value) -> Option<Value> {
    let to = match &args["to"] {
        Value::String(s) => s.as_str(),
        Value::Null => "",
        _ => "\u{0}",
    };
    if !address_ok(to) {
        return Some(refuse(
            "bad_address",
            if to.is_empty() {
                "send needs a 'to' address".to_string()
            } else {
                format!("{} is not an address agent-bus knows; names use letters, digits, '.', '_' and '-' only", show(to))
            },
            vec![
                "use one of: alias, team/alias, team:NAME, all, *, pool:NAME, pool:*, or a ticket address team/alias~t-<id>".into(),
                "peers(team: \"*\") lists the registered identities".into(),
            ],
        ));
    }
    if !args["type"].is_null() {
        let ok = args["type"].as_str().map(|t| TYPES.contains(&t)).unwrap_or(false);
        if !ok {
            return Some(refuse(
                "bad_type",
                format!("type {} is not one of {}", show(&args["type"].to_string()), TYPES.join(", ")),
                vec![format!("send again with type: {} (default: message)", TYPES.join(" | "))],
            ));
        }
    }
    if !args["state"].is_null() {
        let ok = args["state"].as_str().map(state_ok).unwrap_or(false);
        if !ok {
            return Some(refuse(
                "bad_state",
                format!("state {} is not one of {}", show(&args["state"].to_string()), all_states().join(", ")),
                vec!["send again with one of those states, or leave state out (task: submitted, otherwise info)".into()],
            ));
        }
    }
    if !args["task_id"].is_null() {
        let ok = args["task_id"]
            .as_str()
            .map(|t| {
                !t.is_empty()
                    && t.len() <= 128
                    && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
            })
            .unwrap_or(false);
        if !ok {
            return Some(refuse(
                "bad_task_id",
                format!("task_id {} must be 1-128 characters of letters, digits, '.', '_', '-' or ':'", show(&args["task_id"].to_string())),
                vec!["reuse the task_id from the original message, or leave it out to start a new task".into()],
            ));
        }
    }
    let body_ok = args["body"].as_str().map(|b| !b.trim().is_empty()).unwrap_or(false);
    if !body_ok {
        return Some(refuse(
            "empty_body",
            "body is missing or empty".to_string(),
            vec!["send again with the text of the message in body".into()],
        ));
    }
    None
}

// ---------------------------------------------------------------- inbox cleanup
pub(crate) fn pid_alive(pid: i32) -> bool {
    // kill(0) and kill(-1) would signal whole groups, never treat them as a pid
    if pid <= 1 {
        return false;
    }
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn watcher_alive(path: &Path) -> bool {
    watcher_pid(path).map(pid_alive).unwrap_or(false)
}

fn pool_member_exists(conn: &Connection, pool: &str, sid: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM pool_members WHERE pool=?1 AND session_id=?2",
        params![pool, sid],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn pool_master_exists(conn: &Connection, pool: &str) -> bool {
    conn.query_row("SELECT 1 FROM pool_master WHERE pool=?1", params![pool], |_| Ok(()))
        .optional()
        .ok()
        .flatten()
        .is_some()
}

#[derive(Default)]
struct Plan {
    orphan_flags: Vec<String>,
    dead_pids: Vec<String>,
    stale_markers: Vec<String>,
    empty_dirs: Vec<String>,
    unrecognized: Vec<String>,
    live_kept: u64,
    failed: Vec<String>,
}

// one dir level; returns how many entries stay. `rel` is the path under the inbox, `top`
// the first component (team or pool key). a file's id is its path under `top` without
// the suffix, so a nested leftover like team/astrub/client.flag has id astrub/client,
// which no peer has
fn walk_dir(conn: &Connection, dir: &Path, top: &str, rel: &str, fix: bool, plan: &mut Plan) -> usize {
    let is_pool = pool::is_pool_team(top);
    let mut entries: Vec<PathBuf> = fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    entries.sort();
    let mut remaining = 0usize;
    for f in entries {
        let fname = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let frel = if rel.is_empty() { fname.clone() } else { format!("{}/{}", rel, fname) };
        let meta = match fs::symlink_metadata(&f) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            let left = walk_dir(conn, &f, top, &frel, fix, plan);
            if left == 0 {
                plan.empty_dirs.push(format!("{}/{}", top, frel));
                if fix {
                    if let Err(e) = fs::remove_dir(&f) {
                        plan.failed.push(format!("{}/{}: {}", top, frel, e));
                        remaining += 1;
                    }
                }
            } else {
                remaining += 1;
            }
            continue;
        }
        let shown = format!("{}/{}", top, frel);
        if !meta.is_file() {
            plan.unrecognized.push(shown);
            remaining += 1;
            continue;
        }
        let sibling_pid = |stem: &str| f.with_file_name(format!("{}.watcher.pid", stem.rsplit('/').next().unwrap_or(stem)));
        let drop = if fname.ends_with(".watcher.pid") {
            if watcher_alive(&f) {
                plan.live_kept += 1;
                false
            } else {
                plan.dead_pids.push(shown.clone());
                true
            }
        } else if let Some(stem) = fname.strip_suffix(".flag") {
            let id = if rel.is_empty() { stem.to_string() } else { format!("{}/{}", rel, stem) };
            let known = if is_pool { pool_member_exists(conn, top, &id) } else { peer_exists(conn, top, &id) };
            if known || watcher_alive(&sibling_pid(stem)) {
                // a live watcher may be listening before its agent registers
                false
            } else {
                plan.orphan_flags.push(shown.clone());
                true
            }
        } else if let Some(stem) = fname.strip_suffix(".master") {
            let id = if rel.is_empty() { stem.to_string() } else { format!("{}/{}", rel, stem) };
            if pool_master_exists(conn, &pool::pool_key(top, &id)) {
                false
            } else {
                plan.stale_markers.push(shown.clone());
                true
            }
        } else {
            plan.unrecognized.push(shown.clone());
            false
        };
        if drop && fix {
            if let Err(e) = fs::remove_file(&f) {
                plan.failed.push(format!("{}: {}", shown, e));
                remaining += 1;
            }
        } else if !drop {
            remaining += 1;
        }
    }
    remaining
}

// flags with no owner, pid files of dead watchers and stale master markers go; a dir
// left empty goes too. a live watcher's files are never touched, and anything that is
// not a bus file is reported and left alone. junk dirs (a, t, once-xxxx, a name with
// '<') need no list: their flags have no owner, so they empty out and go
pub(crate) fn clean_inbox(conn: &Connection, inbox: &Path, fix: bool) -> Value {
    let mut plan = Plan::default();
    let mut tops: Vec<PathBuf> = vec![];
    if let Ok(rd) = fs::read_dir(inbox) {
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => tops.push(e.path()),
                _ => plan.unrecognized.push(e.file_name().to_string_lossy().to_string()),
            }
        }
    }
    tops.sort();
    for d in &tops {
        let top = d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let left = walk_dir(conn, d, &top, "", fix, &mut plan);
        if left == 0 {
            plan.empty_dirs.push(top.clone());
            if fix {
                if let Err(e) = fs::remove_dir(d) {
                    plan.failed.push(format!("{}: {}", top, e));
                }
            }
        }
    }
    let removed = if fix {
        (plan.orphan_flags.len() + plan.dead_pids.len() + plan.stale_markers.len() + plan.empty_dirs.len())
            .saturating_sub(plan.failed.len())
    } else {
        0
    };
    json!({
        "ok": plan.failed.is_empty(),
        "fixed": fix,
        "inbox": inbox.to_string_lossy(),
        "orphan_flags": plan.orphan_flags,
        "dead_pid_files": plan.dead_pids,
        "stale_markers": plan.stale_markers,
        "empty_dirs": plan.empty_dirs,
        "unrecognized": plan.unrecognized,
        "live_watchers_kept": plan.live_kept,
        "removed": removed,
        "failed": plan.failed,
    })
}

pub(crate) fn tool_clean(conn: &Connection, fix: bool) -> Value {
    clean_inbox(conn, &inbox_dir(), fix)
}

pub(crate) fn cli_clean(flags: &HashMap<String, String>) {
    let conn = open_db();
    let v = tool_clean(&conn, flags.contains_key("fix"));
    if flags.contains_key("json") {
        println!("{}", v);
        return;
    }
    let fixed = v["fixed"].as_bool().unwrap_or(false);
    let verb = if fixed { "removed" } else { "would remove" };
    let groups = [
        ("orphan_flags", "flag files with no peer, pool member or guest"),
        ("dead_pid_files", "watcher pid files whose process is gone"),
        ("stale_markers", "pool master markers with no pool"),
        ("empty_dirs", "empty dirs"),
    ];
    let mut total = 0;
    for (k, label) in groups {
        let items = v[k].as_array().cloned().unwrap_or_default();
        total += items.len();
        println!("{} {}: {}", verb, items.len(), label);
        for i in items.iter().take(8) {
            println!("  {}", i.as_str().unwrap_or("?"));
        }
        if items.len() > 8 {
            println!("  ... {} more (--json lists all)", items.len() - 8);
        }
    }
    let kept = v["live_watchers_kept"].as_u64().unwrap_or(0);
    println!("kept {} pid files of live watchers", kept);
    for u in v["unrecognized"].as_array().into_iter().flatten() {
        println!("left alone (not a bus file): {}", u.as_str().unwrap_or("?"));
    }
    for f in v["failed"].as_array().into_iter().flatten() {
        eprintln!("error: could not remove {}", f.as_str().unwrap_or("?"));
    }
    if !fixed && total > 0 {
        println!("dry run, nothing deleted. run `agent-bus clean --fix` to apply");
    }
    if !v["ok"].as_bool().unwrap_or(true) {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{bus_home, db_path, home_dir, init_schema, now_ms, refuse_real_home, short_id};
    use crate::mailbox::{tool_sync, tool_tasks};
    use crate::identity::tool_register;
    use crate::mcp_server::call_tool;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ab-hyg-{}-{}-{}", tag, std::process::id(), short_id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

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

    fn code(v: &Option<Value>) -> String {
        v.as_ref().map(|r| r["error"].as_str().unwrap_or("?").to_string()).unwrap_or_default()
    }

    #[test]
    fn accepts_every_documented_address() {
        for to in [
            "infra", "infra-home", "sergen/infra-home", "chanel/lesvignobles-wp", "sergen/westepcloud.com",
            "team:astrub", "all", "*", "everyone", "pool:api", "pool:*", "default/agent-bus-repo~t-0a1b2c3d",
            "ticket:0a1b2c3d", "default/my-repo~api",
        ] {
            assert!(address_ok(to), "should accept {}", to);
            let v = validate_send(&json!({"to": to, "body": "x"}));
            assert!(v.is_none(), "send to {} refused: {:?}", to, v);
        }
    }

    #[test]
    fn rejects_garbage_addresses() {
        for to in [
            "astrub-reference<", "to>", "astrub-reference</to>", "team/astrub/client", "*/*",
            "a b", " infra", "infra ", "\"infra\"", "'infra'", "team:", "team:a/b", "pool:", "pool:a b",
            "/infra", "infra/", "team/*", "a~b~c", "~t-1", "ticket:", "<to>", "infra\n", "-infra",
        ] {
            assert!(!address_ok(to), "should reject {:?}", to);
            let v = validate_send(&json!({"to": to, "body": "x"}));
            assert_eq!(code(&v), "bad_address", "{:?}", to);
        }
        assert_eq!(code(&validate_send(&json!({"body": "x"}))), "bad_address");
        assert_eq!(code(&validate_send(&json!({"to": 5, "body": "x"}))), "bad_address");
        assert!(address_ok(&"a".repeat(64)) && !address_ok(&"a".repeat(65)));
    }

    #[test]
    fn rejects_unknown_type_and_state() {
        let ok = json!({"to": "infra", "body": "x"});
        assert!(validate_send(&ok).is_none());
        for t in ["task", "status", "message"] {
            assert!(validate_send(&json!({"to": "infra", "body": "x", "type": t})).is_none());
        }
        for t in ["task</body>", "body", "note", "type\" placeholder", ""] {
            assert_eq!(code(&validate_send(&json!({"to": "infra", "body": "x", "type": t}))), "bad_type", "{:?}", t);
        }
        for s in ["submitted", "working", "completed", "failed", "info", "accepted", "done", "closed", "canceled", "cancelled"] {
            assert!(validate_send(&json!({"to": "infra", "body": "x", "state": s})).is_none(), "{}", s);
        }
        for s in ["body placeholder", "open", "<working>", "", "COMPLETED"] {
            assert_eq!(code(&validate_send(&json!({"to": "infra", "body": "x", "state": s}))), "bad_state", "{:?}", s);
        }
        let r = validate_send(&json!({"to": "infra", "body": "x", "state": "nope"})).unwrap();
        assert!(r["why"].as_str().unwrap().contains("completed"));
        assert!(r["next"].is_array() && r["read"].is_string());
    }

    #[test]
    fn body_must_not_be_empty_but_may_be_anything_else() {
        assert_eq!(code(&validate_send(&json!({"to": "infra"}))), "empty_body");
        assert_eq!(code(&validate_send(&json!({"to": "infra", "body": ""}))), "empty_body");
        assert_eq!(code(&validate_send(&json!({"to": "infra", "body": "  \n"}))), "empty_body");
        let odd = "<task>\"quotes\" 'and' </body> \u{1F600} \n\ttabs";
        assert!(validate_send(&json!({"to": "infra", "body": odd})).is_none());
        assert_eq!(code(&validate_send(&json!({"to": "infra", "body": "x", "task_id": "a b"}))), "bad_task_id");
        assert!(validate_send(&json!({"to": "infra", "body": "x", "task_id": "7f3a9c01"})).is_none());
    }

    #[test]
    fn call_tool_send_refuses_before_anything_is_stored() {
        let c = mem();
        let r = call_tool(&c, "astrub", "sync", "send", &json!({"to": "astrub-reference<", "body": "x"}));
        assert_eq!(r["ok"], false);
        assert_eq!(r["error"], "bad_address");
        let r = call_tool(&c, "astrub", "sync", "send", &json!({"to": "classic", "body": "x", "state": "<x>"}));
        assert_eq!(r["error"], "bad_state");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        let r = call_tool(&c, "astrub", "sync", "send", &json!({"to": "classic", "body": "x"}));
        assert_eq!(r["ok"], true);
    }

    #[test]
    fn terminal_states_are_shared_by_tasks_and_doctor_sql() {
        for s in ["completed", "failed", "done", "closed", "canceled", "cancelled"] {
            assert!(is_terminal(s));
            assert!(not_open_sql().contains(&format!("'{}'", s)));
        }
        assert!(!is_terminal("info") && !is_terminal("working") && !is_terminal("open"));
        assert!(not_open_sql().contains("'info'"));

        let c = mem();
        let sql = |state: &str, tid: &str| {
            c.execute(
                "INSERT INTO messages(task_id, sender_team, sender_alias, recipient_team, recipient_alias, type, state, body, created_at) \
                 VALUES(?1,'t','a','t','b','task',?2,'x',?3)",
                params![tid, state, now_ms()],
            ).unwrap();
        };
        for (i, s) in ["submitted", "working", "done", "closed", "canceled", "cancelled", "completed", "failed", "info", "open"].iter().enumerate() {
            sql(s, &format!("term-{}", i));
        }
        let v = tool_tasks(&c, "t", "a", &json!({"filter": "open", "limit": 100})).unwrap();
        let mut open: Vec<String> = v["tasks"].as_array().unwrap().iter()
            .filter(|t| t["task_id"].as_str().unwrap().starts_with("term-"))
            .map(|t| t["state"].as_str().unwrap().to_string()).collect();
        open.sort();
        assert_eq!(open, vec!["open", "submitted", "working"]);
        // same predicate as doctor's open_tasks count
        let n: i64 = c.query_row(
            &format!("SELECT COUNT(DISTINCT task_id) FROM messages WHERE task_id LIKE 'term-%' AND state NOT IN ({})", not_open_sql()),
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn sync_fails_open_tasks_for_unregistered_recipients_in_any_open_state() {
        let c = mem();
        tool_register(&c, "s", "sender", &json!({})).unwrap();
        for (tid, state, to) in [
            ("sy-1", "open", "gone"), ("sy-2", "blocked", "gone"), ("sy-3", "submitted", "gone"),
            ("sy-4", "done", "gone"), ("sy-5", "pending", "gone~t-abc"),
        ] {
            c.execute(
                "INSERT INTO messages(task_id, sender_team, sender_alias, recipient_team, recipient_alias, type, state, body, created_at) \
                 VALUES(?1,'s','sender','s',?2,'task',?3,'x',?4)",
                params![tid, to, state, now_ms()],
            ).unwrap();
        }
        let r = tool_sync(&c, true).unwrap();
        assert_eq!(r["failed_tasks"], 3);
        let last = |tid: &str| -> String {
            c.query_row("SELECT state FROM messages WHERE task_id=?1 ORDER BY id DESC LIMIT 1", params![tid], |r| r.get(0)).unwrap()
        };
        assert_eq!(last("sy-1"), "failed");
        assert_eq!(last("sy-2"), "failed");
        assert_eq!(last("sy-3"), "failed");
        assert_eq!(last("sy-4"), "done");
        assert_eq!(last("sy-5"), "pending"); // ticket address, not a missing peer
        // rows are only ever added
        let n: i64 = c.query_row("SELECT COUNT(*) FROM messages WHERE task_id LIKE 'sy-%'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 8);
    }

    fn put(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn names(v: &Value, k: &str) -> Vec<String> {
        v[k].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn clean_dry_run_lists_and_fix_removes() {
        let c = mem();
        let inbox = tmp("clean");
        tool_register(&c, "sergen", "kept", &json!({})).unwrap();
        pool_member_add(&c, "sergen~kept", "sid-live");
        // far above any real pid, so kill(0) says it is gone
        let dead = "2000000000".to_string();
        let alive = std::process::id().to_string();

        put(&inbox, "sergen/kept.flag", "0");
        put(&inbox, "sergen/kept.watcher.pid", &dead);
        put(&inbox, "sergen/ghost.flag", "3");
        put(&inbox, "sergen/listening.flag", "1");
        put(&inbox, "sergen/listening.watcher.pid", &alive);
        put(&inbox, "sergen~kept/sid-live.flag", "0");
        put(&inbox, "sergen~kept/sid-old.flag", "0");
        put(&inbox, "sergen/kept.master", "x 1 y\n");
        put(&inbox, "a/c.flag", "1");
        put(&inbox, "once-1234/receiver.flag", "1");
        put(&inbox, "bad<name/to>.flag", "1");
        put(&inbox, "team/astrub/client.flag", "1");
        fs::create_dir_all(inbox.join("flagtest")).unwrap();
        put(&inbox, "sergen/notes.txt", "not ours");
        fs::write(inbox.join("stray"), "x").unwrap();

        let before: Vec<_> = walk(&inbox);
        let v = clean_inbox(&c, &inbox, false);
        assert_eq!(walk(&inbox), before, "dry run must not touch anything");
        assert_eq!(v["fixed"], false);
        assert_eq!(v["removed"], 0);
        assert_eq!(names(&v, "orphan_flags"), vec!["a/c.flag", "bad<name/to>.flag", "once-1234/receiver.flag", "sergen/ghost.flag", "sergen~kept/sid-old.flag", "team/astrub/client.flag"]);
        assert_eq!(names(&v, "dead_pid_files"), vec!["sergen/kept.watcher.pid"]);
        assert_eq!(names(&v, "stale_markers"), vec!["sergen/kept.master"]);
        assert_eq!(names(&v, "empty_dirs"), vec!["a", "bad<name", "flagtest", "once-1234", "team/astrub", "team"]);
        assert_eq!(names(&v, "unrecognized"), vec!["stray", "sergen/notes.txt"]);
        assert_eq!(v["live_watchers_kept"], 1);

        let v = clean_inbox(&c, &inbox, true);
        assert_eq!(v["ok"], true);
        assert_eq!(v["removed"], 6 + 1 + 1 + 6);
        let after = walk(&inbox);
        assert!(after.contains(&"sergen/kept.flag".to_string()));
        assert!(after.contains(&"sergen/listening.flag".to_string()));
        assert!(after.contains(&"sergen/listening.watcher.pid".to_string()));
        assert!(after.contains(&"sergen~kept/sid-live.flag".to_string()));
        assert!(after.contains(&"sergen/notes.txt".to_string()));
        assert!(!after.contains(&"sergen/kept.watcher.pid".to_string()));
        assert!(!after.contains(&"sergen/ghost.flag".to_string()));
        assert!(!inbox.join("a").exists() && !inbox.join("flagtest").exists() && !inbox.join("bad<name").exists() && !inbox.join("team").exists());
        // a second run finds nothing left to do
        let v = clean_inbox(&c, &inbox, true);
        assert_eq!(v["removed"], 0);
        let _ = fs::remove_dir_all(&inbox);
    }

    fn pool_member_add(c: &Connection, pool: &str, sid: &str) {
        c.execute(
            "INSERT INTO pool_members(pool, session_id, name, pinned, last_role, joined_at, last_seen) VALUES(?1,?2,'n',0,'worker',1,1)",
            params![pool, sid],
        ).unwrap();
    }

    fn walk(root: &Path) -> Vec<String> {
        let mut out = vec![];
        for e in fs::read_dir(root).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if e.path().is_dir() {
                out.push(n.clone());
                for f in fs::read_dir(e.path()).unwrap().flatten() {
                    out.push(format!("{}/{}", n, f.file_name().to_string_lossy()));
                }
            } else {
                out.push(n);
            }
        }
        out.sort();
        out
    }

    #[test]
    fn test_home_guard_refuses_the_real_bus_home() {
        let real = home_dir().join(".agent-bus");
        assert!(std::panic::catch_unwind(|| refuse_real_home(&real)).is_err());
        assert!(std::panic::catch_unwind(|| refuse_real_home(&real.join("inbox").join("x"))).is_err());
        assert!(std::panic::catch_unwind(|| refuse_real_home(&real.join("bus.db"))).is_err());
        assert!(std::panic::catch_unwind(|| refuse_real_home(&std::env::temp_dir().join("agent-bus-test-1"))).is_ok());
        // what the tests actually resolve to is a temp dir
        let _c = mem();
        assert!(bus_home().starts_with(std::env::temp_dir()));
        assert!(db_path().starts_with(std::env::temp_dir()));
    }
}
