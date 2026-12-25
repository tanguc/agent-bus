// storage: schema and migrations, bus paths, the db handle and small shared helpers

use rusqlite::{Connection, params};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use crate::{pool, release};
use std::fs;

pub(crate) const SCHEMA: &str = "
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
pub(crate) fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
}

pub(crate) fn bus_home() -> PathBuf {
    let p = std::env::var("AGENT_BUS_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".agent-bus"));
    #[cfg(test)]
    refuse_real_home(&p);
    p
}

pub(crate) fn db_path() -> PathBuf {
    let p = std::env::var("AGENT_BUS_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| bus_home().join("bus.db"));
    #[cfg(test)]
    refuse_real_home(&p);
    p
}

// a test that reaches the live bus (db, flags, pid files) is a bug: stop it right there
#[cfg(test)]
pub(crate) fn refuse_real_home(p: &Path) {
    let real = home_dir().join(".agent-bus");
    let canon = |x: &Path| fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
    if p.starts_with(&real) || canon(p).starts_with(canon(&real)) {
        panic!(
            "test resolved the bus home to the real {}; set AGENT_BUS_HOME to a temp dir first",
            real.display()
        );
    }
}

pub(crate) fn inbox_dir() -> PathBuf {
    bus_home().join("inbox")
}

pub(crate) fn flag_path(team: &str, alias: &str) -> PathBuf {
    inbox_dir().join(team).join(format!("{}.flag", alias))
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

// clock, pid and a counter: macos clock reads are only microsecond precise, so the
// clock alone repeats for two calls in the same microsecond
pub(crate) fn short_id() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let c = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
    let n = t ^ ((std::process::id() as u64) << 40) ^ c.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("{:08x}", (n.wrapping_mul(2654435761) >> 16) as u32)
}

// ---------------------------------------------------------------- storage
// schema history is PRAGMA user_version: step N of MIGRATIONS brings the db to version N+1.
// init_schema applies the missing steps in one IMMEDIATE transaction and writes nothing
// once the db is current. to add tables (procs, meta, ...) append a new step at the end;
// never edit or reorder a shipped one. keep steps additive: binaries up to 0.2.21 ignore
// user_version and run their own CREATE IF NOT EXISTS batch on every open of the same db
type Migration = fn(&Connection) -> rusqlite::Result<()>;

pub(crate) const MIGRATIONS: &[Migration] = &[migrate_baseline, migrate_indexes, migrate_release, migrate_events, migrate_pairs, migrate_approvals];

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

// v4: events_log, the history of acked .agent-bus events, see events.rs
fn migrate_events(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(crate::events::EVENTS_SCHEMA)
}

// v5: pairs of an agent and a desktop chat, see pair.rs
fn migrate_pairs(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(crate::pair::PAIR_SCHEMA)
}

// v6: approvals the user gave to macOS, see approve.rs
fn migrate_approvals(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(crate::approve::APPROVAL_SCHEMA)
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

pub(crate) fn schema_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
}

pub(crate) fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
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

pub(crate) fn open_db() -> Connection {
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

pub(crate) fn open_db_at(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").ok();
    init_schema(&conn)?;
    Ok(conn)
}

#[cfg(test)]
pub(crate) fn mem() -> Connection {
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
