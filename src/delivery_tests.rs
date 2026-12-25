// delivery correctness: schema migrations, cursor atomicity, poll/unread parity, indexes
use crate::db::{MIGRATIONS, SCHEMA, init_schema, open_db_at, schema_version, short_id};
use crate::mailbox::{MAILBOX_WHERE, TASKS_BASE, advance_cursor, insert_message, read_cursor, tool_poll, tool_send, unread_count};
use crate::identity::{list_teams, tool_register};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::fs;
use crate::pool;

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ab-deliv-{}-{}", tag, short_id()));
    fs::create_dir_all(&d).unwrap();
    d
}

// what 0.2.21 ran on every open, ALTER errors ignored
fn legacy_init(conn: &Connection) {
    conn.execute_batch(SCHEMA).unwrap();
    conn.execute_batch(pool::POOL_SCHEMA).unwrap();
    for sql in [
        "ALTER TABLE peers ADD COLUMN ephemeral INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE peers ADD COLUMN expires_at INTEGER",
        "ALTER TABLE pool_tickets ADD COLUMN msg_id INTEGER",
        "ALTER TABLE pool_tickets ADD COLUMN delivered_at INTEGER",
    ] {
        let _ = conn.execute(sql, []);
    }
}

fn index_names(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='index' AND name LIKE 'idx_%' ORDER BY name")
        .unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.flatten().collect()
}

fn has_column(conn: &Connection, table: &str, col: &str) -> bool {
    conn.prepare(&format!("SELECT 1 FROM pragma_table_info('{}') WHERE name=?1", table))
        .unwrap()
        .exists(params![col])
        .unwrap()
}

fn data_version(conn: &Connection) -> i64 {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap()
}

#[test]
fn migrate_fresh_db_then_reopen_writes_nothing() {
    let d = scratch("fresh");
    let path = d.join("bus.db");
    let c = open_db_at(&path).unwrap();
    assert_eq!(schema_version(&c).unwrap(), MIGRATIONS.len() as i64);
    assert_eq!(
        index_names(&c),
        vec!["idx_events_log_identity", "idx_messages_recipient", "idx_messages_task", "idx_pool_tickets_session"]
    );
    assert!(has_column(&c, "peers", "expires_at"));
    assert!(has_column(&c, "pool_tickets", "delivered_at"));

    // a second process opening a current db must not commit anything
    let watcher = Connection::open(&path).unwrap();
    let before = data_version(&watcher);
    let c2 = open_db_at(&path).unwrap();
    let changes: i64 = c2.query_row("SELECT total_changes()", [], |r| r.get(0)).unwrap();
    assert_eq!(changes, 0);
    assert_eq!(data_version(&watcher), before, "reopen committed a write");
    drop((c, c2, watcher));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn migrate_v0221_db_keeps_data_and_old_binaries_working() {
    let d = scratch("v0221");
    let path = d.join("bus.db");
    {
        let old = Connection::open(&path).unwrap();
        old.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        legacy_init(&old);
        old.execute(
            "INSERT INTO peers(team, alias, card, last_seen) VALUES('astrub','client','c',1)",
            [],
        )
        .unwrap();
        old.execute(
            "INSERT INTO messages(task_id, sender_team, sender_alias, recipient_team, recipient_alias, type, state, body, created_at) \
             VALUES('t1','astrub','sync','astrub','client','task','submitted','hi',1)",
            [],
        )
        .unwrap();
        old.execute("INSERT INTO cursors(team, alias, last_id) VALUES('astrub','client',0)", []).unwrap();
        assert_eq!(schema_version(&old).unwrap(), 0);
    }
    let c = open_db_at(&path).unwrap();
    assert_eq!(schema_version(&c).unwrap(), MIGRATIONS.len() as i64);
    assert_eq!(index_names(&c).len(), 4);
    assert_eq!(unread_count(&c, "astrub", "client"), 1);
    drop(c);

    // a 0.2.21 process opening the migrated db: its batch and its writes still work
    let old = Connection::open(&path).unwrap();
    legacy_init(&old);
    old.execute(
        "INSERT INTO messages(task_id, sender_team, sender_alias, recipient_team, recipient_alias, type, state, body, created_at) \
         VALUES('t2','astrub','sync','astrub','client','task','submitted','again',2)",
        [],
    )
    .unwrap();
    old.execute(
        "INSERT INTO cursors(team, alias, last_id) VALUES('astrub','client',2) \
         ON CONFLICT(team, alias) DO UPDATE SET last_id=2",
        [],
    )
    .unwrap();
    assert_eq!(schema_version(&old).unwrap(), MIGRATIONS.len() as i64);
    drop(old);
    let c = open_db_at(&path).unwrap();
    assert_eq!(unread_count(&c, "astrub", "client"), 0);
    drop(c);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn migrate_pre_team_db() {
    let d = scratch("preteam");
    let path = d.join("bus.db");
    {
        // the 0.1 shape: no teams table, no guest columns, no pools
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT, sender_team TEXT, \
               sender_alias TEXT, recipient_team TEXT, recipient_alias TEXT, type TEXT, state TEXT, body TEXT, created_at INTEGER);
             CREATE TABLE cursors (team TEXT, alias TEXT, last_id INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(team, alias));
             CREATE TABLE peers (team TEXT, alias TEXT, card TEXT, last_seen INTEGER, PRIMARY KEY(team, alias));
             INSERT INTO peers VALUES('astrub','classic',NULL,1);
             INSERT INTO peers VALUES('sergen','home',NULL,1);",
        )
        .unwrap();
    }
    let c = open_db_at(&path).unwrap();
    assert_eq!(schema_version(&c).unwrap(), MIGRATIONS.len() as i64);
    let teams: Vec<String> = list_teams(&c).into_iter().map(|(t, _)| t).collect();
    assert!(teams.contains(&"astrub".to_string()) && teams.contains(&"sergen".to_string()), "{:?}", teams);
    assert!(has_column(&c, "peers", "ephemeral"));
    assert!(has_column(&c, "pool_tickets", "msg_id"));
    assert_eq!(index_names(&c).len(), 4);
    drop(c);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn concurrent_first_opens_migrate_once() {
    let d = scratch("race");
    let path = d.join("bus.db");
    let hs: Vec<_> = (0..4)
        .map(|_| {
            let p = path.clone();
            std::thread::spawn(move || open_db_at(&p).map(|c| schema_version(&c).unwrap()))
        })
        .collect();
    for h in hs {
        assert_eq!(h.join().unwrap().unwrap(), MIGRATIONS.len() as i64);
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn newer_schema_version_is_left_alone() {
    let d = scratch("newer");
    let path = d.join("bus.db");
    let c = open_db_at(&path).unwrap();
    c.pragma_update(None, "user_version", 99).unwrap();
    drop(c);
    let c = open_db_at(&path).unwrap();
    assert_eq!(schema_version(&c).unwrap(), 99);
    drop(c);
    let _ = fs::remove_dir_all(&d);
}

// same bus home as the other test modules, so flag files never land in ~/.agent-bus
fn test_home() {
    use std::sync::Once;
    static O: Once = Once::new();
    O.call_once(|| {
        let d = std::env::temp_dir().join(format!("agent-bus-test-{}", std::process::id()));
        std::env::set_var("AGENT_BUS_HOME", d);
    });
}

fn mem_db() -> Connection {
    test_home();
    let c = Connection::open_in_memory().unwrap();
    init_schema(&c).unwrap();
    c
}

fn as_sid(sid: Option<&str>) {
    pool::TEST_SID.with(|s| *s.borrow_mut() = sid.map(|x| x.to_string()));
}

fn plan(conn: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> String {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", sql)).unwrap();
    let rows = stmt.query_map(p, |r| r.get::<_, String>(3)).unwrap();
    rows.flatten().collect::<Vec<_>>().join("\n")
}

// a plain SCAN of messages (or an alias of it) walks the whole table; a covering index
// scan, or a scan of a subquery result, is fine
fn assert_no_table_scan(p: &str) {
    for line in p.lines() {
        let table = line.strip_prefix("SCAN ").and_then(|r| r.split_whitespace().next());
        let bad = matches!(table, Some("messages" | "fm" | "lm")) && !line.contains("INDEX");
        assert!(!bad, "full scan in plan:\n{}", p);
    }
}

#[test]
fn hot_queries_use_indexes() {
    let c = mem_db();
    // no ANALYZE: the live db has no sqlite_stat1, so plans come from the default
    // estimates, which treat an equality on an indexed column as selective
    for i in 0..300 {
        let (st, rt) = (format!("t{}", i % 5), format!("t{}", i % 13));
        insert_message(&c, (&st, "s"), (&rt, &format!("r{}", i % 11)), None, "message", None, "x").unwrap();
    }

    let p = plan(&c, &format!("SELECT COUNT(*) FROM messages WHERE {}", MAILBOX_WHERE), &[&"t", &"r1", &0i64]);
    assert!(p.contains("idx_messages_recipient"), "{}", p);
    assert_no_table_scan(&p);

    let pool_sql = format!(
        "SELECT COUNT(*) FROM messages WHERE {} OR {}",
        pool::POOL_WHERE,
        pool::PENDING_TICKETS
    );
    let p = plan(&c, &pool_sql, &[&"t~a", &"sid", &0i64, &"t", &"a"]);
    assert!(p.contains("idx_messages_recipient"), "{}", p);
    assert!(p.contains("idx_pool_tickets_session"), "{}", p);
    assert_no_table_scan(&p);

    let p = plan(&c, pool::TICKET_MAIL, &[&"t", &"a~t-1"]);
    assert!(p.contains("idx_messages_recipient"), "{}", p);
    assert_no_table_scan(&p);

    let p = plan(&c, &format!("{} ORDER BY lm.created_at DESC LIMIT 50", TASKS_BASE), &[]);
    assert!(p.contains("idx_messages_task"), "{}", p);
    assert_no_table_scan(&p);
}

fn body_list(v: &Value) -> Vec<String> {
    v["messages"].as_array().unwrap().iter().map(|m| m["body"].as_str().unwrap().to_string()).collect()
}

#[test]
fn unread_matches_poll_for_dm_and_broadcasts() {
    let c = mem_db();
    as_sid(None);
    for (t, a) in [("repo", "app"), ("repo", "other"), ("infra", "home")] {
        tool_register(&c, t, a, &json!({})).unwrap();
    }
    tool_send(&c, "infra", "home", &json!({"to": "repo/app", "body": "dm"})).unwrap();
    tool_send(&c, "repo", "other", &json!({"to": "all", "body": "team"})).unwrap();
    tool_send(&c, "infra", "home", &json!({"to": "*", "body": "global"})).unwrap();
    tool_send(&c, "repo", "app", &json!({"to": "all", "body": "my own echo"})).unwrap();
    tool_send(&c, "infra", "home", &json!({"to": "infra/home", "body": "not mine"})).unwrap();

    let n = unread_count(&c, "repo", "app");
    let p = tool_poll(&c, "repo", "app").unwrap();
    assert_eq!(n, 3);
    assert_eq!(p["count"].as_i64().unwrap(), n, "{}", p);
    assert_eq!(unread_count(&c, "repo", "app"), 0);
    assert_eq!(tool_poll(&c, "repo", "app").unwrap()["count"], 0);
}

#[test]
fn unread_matches_poll_for_pool_and_tickets() {
    let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let c = mem_db();
    as_sid(None);
    tool_register(&c, "infra", "home", &json!({})).unwrap();
    tool_register(&c, "repo", "app", &json!({})).unwrap();
    as_sid(Some("m1"));
    pool::tool_pool_join(&c, "repo", "app", &json!({"name": "boss"})).unwrap();
    as_sid(Some("w1"));
    pool::tool_pool_join(&c, "repo", "app", &json!({"name": "helper"})).unwrap();
    as_sid(Some("m1"));
    c.execute("INSERT INTO procs(pid, kind, identity, session_id, started_at, last_seen) VALUES(?1, 'serve', 'repo/app', 'm1', ?2, ?2)",
        params![std::process::id() as i64, crate::db::now_ms()]).unwrap();
    pool::tool_pool_role(&c, "repo", "app", &json!({"action": "take"})).unwrap();
    pool::send(&c, "repo", "app", &json!({"to": "pool:helper", "body": "do x"})).unwrap();
    pool::send(&c, "repo", "app", &json!({"to": "pool:*", "body": "fyi"})).unwrap();

    // worker asks outside, the peer answers twice: one reply is the ticket's, one is forwarded
    as_sid(Some("w1"));
    let s = pool::send(&c, "repo", "app", &json!({"to": "infra/home", "body": "q?"})).unwrap();
    let addr = s["ticket"].as_str().unwrap().to_string();
    as_sid(None);
    pool::send(&c, "infra", "home", &json!({"to": addr, "body": "answer"})).unwrap();
    tool_send(&c, "infra", "home", &json!({"to": addr, "body": "second answer"})).unwrap();
    tool_send(&c, "infra", "home", &json!({"to": "repo/app", "body": "external"})).unwrap();

    as_sid(Some("w1"));
    let n = pool::session_unread(&c, "repo", "app", "w1");
    let p = pool::poll(&c, "repo", "app").unwrap();
    assert_eq!(p["count"].as_i64().unwrap(), n, "{}", p);
    assert!(body_list(&p).contains(&"answer".to_string()), "{}", p);
    assert_eq!(pool::session_unread(&c, "repo", "app", "w1"), 0);

    // the master: external mailbox plus its pool mailbox
    as_sid(Some("m1"));
    let n = unread_count(&c, "repo", "app") + pool::session_unread(&c, "repo", "app", "m1");
    let p = pool::poll(&c, "repo", "app").unwrap();
    assert_eq!(p["count"].as_i64().unwrap(), n, "{}", p);
    assert!(body_list(&p).iter().any(|b| b.contains("second answer")), "{}", p);
    assert_eq!(unread_count(&c, "repo", "app") + pool::session_unread(&c, "repo", "app", "m1"), 0);
    as_sid(None);
}

fn cursor_of(c: &Connection, team: &str, alias: &str) -> i64 {
    read_cursor(c, team, alias).unwrap()
}

#[test]
fn concurrent_pollers_never_share_a_message() {
    test_home();
    let d = scratch("pollers");
    let path = d.join("bus.db");
    let c = open_db_at(&path).unwrap();
    tool_register(&c, "infra", "home", &json!({})).unwrap();
    tool_register(&c, "repo", "app", &json!({})).unwrap();
    const N: usize = 150;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let sender = {
        let path = path.clone();
        std::thread::spawn(move || {
            let c = open_db_at(&path).unwrap();
            for i in 0..N {
                tool_send(&c, "infra", "home", &json!({"to": "repo/app", "body": format!("m{}", i)})).unwrap();
            }
        })
    };
    let watcher = {
        let (path, stop) = (path.clone(), stop.clone());
        std::thread::spawn(move || {
            let c = open_db_at(&path).unwrap();
            let mut last = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let now = cursor_of(&c, "repo", "app");
                assert!(now >= last, "cursor moved back from {} to {}", last, now);
                last = now;
            }
        })
    };
    let pollers: Vec<_> = (0..2)
        .map(|_| {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let c = open_db_at(&path).unwrap();
                let mut got = vec![];
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let p = tool_poll(&c, "repo", "app").unwrap();
                    got.extend(p["messages"].as_array().unwrap().iter().map(|m| m["id"].as_i64().unwrap()));
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                got
            })
        })
        .collect();
    sender.join().unwrap();
    // let the pollers drain what is left
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while unread_count(&c, "repo", "app") > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut all: Vec<i64> = pollers.into_iter().flat_map(|h| h.join().unwrap()).collect();
    watcher.join().unwrap();
    let total = all.len();
    all.sort();
    all.dedup();
    assert_eq!(total, all.len(), "a message was delivered twice");
    assert_eq!(all.len(), N, "every message delivered once");
    drop(c);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn concurrent_pool_drains_never_share_a_message() {
    test_home();
    let d = scratch("drains");
    let path = d.join("bus.db");
    let c = open_db_at(&path).unwrap();
    tool_register(&c, "repo", "app", &json!({})).unwrap();
    for (sid, name) in [("s-send", "talker"), ("s-read", "reader")] {
        as_sid(Some(sid));
        pool::tool_pool_join(&c, "repo", "app", &json!({"name": name})).unwrap();
    }
    as_sid(None);
    const N: usize = 120;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sender = {
        let path = path.clone();
        std::thread::spawn(move || {
            as_sid(Some("s-send"));
            let c = open_db_at(&path).unwrap();
            for i in 0..N {
                pool::send(&c, "repo", "app", &json!({"to": "pool:reader", "body": format!("p{}", i)})).unwrap();
            }
        })
    };
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                as_sid(Some("s-read"));
                let c = open_db_at(&path).unwrap();
                let mut got = vec![];
                let mut last = 0;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let p = pool::poll(&c, "repo", "app").unwrap();
                    got.extend(p["messages"].as_array().unwrap().iter().map(|m| m["id"].as_i64().unwrap()));
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    let now = cursor_of(&c, &pool::pool_key("repo", "app"), "s-read");
                    assert!(now >= last, "pool cursor moved back from {} to {}", last, now);
                    last = now;
                }
                got
            })
        })
        .collect();
    sender.join().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while pool::session_unread(&c, "repo", "app", "s-read") > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut all: Vec<i64> = readers.into_iter().flat_map(|h| h.join().unwrap()).collect();
    let total = all.len();
    all.sort();
    all.dedup();
    assert_eq!(total, all.len(), "a pool message was delivered twice");
    assert_eq!(all.len(), N);
    drop(c);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn cursor_never_moves_back() {
    let c = mem_db();
    advance_cursor(&c, "t", "a", 10).unwrap();
    advance_cursor(&c, "t", "a", 4).unwrap();
    assert_eq!(cursor_of(&c, "t", "a"), 10);
    advance_cursor(&c, "t", "a", 12).unwrap();
    assert_eq!(cursor_of(&c, "t", "a"), 12);
}

#[test]
fn pool_drain_writes_receipts() {
    let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let c = mem_db();
    as_sid(None);
    tool_register(&c, "repo", "app", &json!({})).unwrap();
    for (sid, name) in [("r1", "one"), ("r2", "two")] {
        as_sid(Some(sid));
        pool::tool_pool_join(&c, "repo", "app", &json!({"name": name})).unwrap();
    }
    as_sid(Some("r1"));
    let s = pool::send(&c, "repo", "app", &json!({"to": "pool:two", "body": "hi"})).unwrap();
    as_sid(Some("r2"));
    assert_eq!(pool::poll(&c, "repo", "app").unwrap()["count"], 1);
    as_sid(None);
    let n: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM receipts WHERE message_id=?1 AND reader_team=?2 AND reader_alias='r2'",
            params![s["id"].as_i64().unwrap(), pool::pool_key("repo", "app")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}
