// delivery correctness: schema migrations, cursor atomicity, poll/unread parity, indexes
use super::*;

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
        vec!["idx_messages_recipient", "idx_messages_task", "idx_pool_tickets_session"]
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
    assert_eq!(index_names(&c).len(), 3);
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
    assert_eq!(index_names(&c).len(), 3);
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
