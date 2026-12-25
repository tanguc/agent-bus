// release safety. long-lived processes (serve, doorbell) must not run from a cargo
// target/ dir: a rebuild rewrites that file in place and the process spins on the
// changed pages. every serve and persistent doorbell keeps a row in `procs` so doctor
// can tell which binaries are still running, and notices when its own executable was
// replaced. `meta.min_version` lets a release refuse writes from older binaries.
// manual: docs/release.md (`agent-bus help release`)

use crate::db::{db_path, home_dir, init_schema, now_ms, open_db};
use crate::cli::{emit, plural};
use serde_json::{Value, json};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::fs;
use crate::pool;
use std::io;
use std::collections::HashMap;

// migration v3 (db.rs MIGRATIONS). additive: binaries that don't know them ignore them
pub(crate) const RELEASE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS procs (
    pid        INTEGER PRIMARY KEY,
    kind       TEXT,
    version    TEXT,
    git        TEXT,
    exe        TEXT,
    exe_ino    INTEGER,
    exe_mtime  INTEGER,
    identity   TEXT,
    session_id TEXT,
    started_at INTEGER,
    last_seen  INTEGER
);
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT
);
";

pub(crate) const MANUAL: &str = include_str!("../docs/release.md");

// heartbeat every 60s; doctor prunes a row that missed this many ms of beats
pub(crate) const BEAT_MS: i64 = 60_000;
pub(crate) const ROW_TTL_MS: i64 = 15 * 60_000;

fn fail(code: &str, why: String, next: Vec<String>, section: &str) -> Value {
    json!({
        "ok": false,
        "error": code,
        "why": why,
        "next": next,
        "read": format!("agent-bus help release#{}", section),
    })
}

// ---------------------------------------------------------------- dev binaries
// target/<profile>/... or target/<triple>/<profile>/..., the layouts cargo writes
pub(crate) fn in_cargo_target(p: &Path) -> bool {
    let parts: Vec<String> = p.components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    let profile = |s: Option<&String>| matches!(s.map(|s| s.as_str()), Some("debug") | Some("release"));
    parts.iter().enumerate().any(|(i, c)| {
        c == "target" && (profile(parts.get(i + 1)) || profile(parts.get(i + 2)))
    })
}

fn exe_is_dev(exe: &Path) -> bool {
    in_cargo_target(exe) || exe.canonicalize().map(|c| in_cargo_target(&c)).unwrap_or(false)
}

fn allow_dev() -> bool {
    std::env::var("AGENT_BUS_ALLOW_DEV").map(|v| v == "1").unwrap_or(false)
}

// the binary a command handed to the model should name. our own path unless that is a
// build dir, then the cargo-installed copy, else whatever PATH finds
pub(crate) fn installed_exe() -> String {
    if let Ok(p) = std::env::current_exe() {
        if !exe_is_dev(&p) { return p.display().to_string(); }
    }
    let cargo_home = std::env::var("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".cargo"));
    let bin = cargo_home.join("bin").join("agent-bus");
    if bin.exists() { bin.display().to_string() } else { "agent-bus".into() }
}

// the current command line with the installed binary in front
fn rerun_cmd(args: &[String]) -> String {
    let mut v = vec![installed_exe()];
    v.extend(args.iter().cloned());
    v.join(" ")
}

pub(crate) fn dev_refusal(cmd: &str, exe: &Path, allow: bool, args: &[String]) -> Option<Value> {
    if allow || !exe_is_dev(exe) { return None; }
    Some(fail(
        "dev_binary",
        format!(
            "`{}` is a long-lived command and this binary runs from a cargo build dir ({}). \
             the next cargo build rewrites that file in place and the running process spins at 100% CPU",
            cmd, exe.display()
        ),
        vec![
            format!("run the installed binary instead: {}", rerun_cmd(args)),
            "install a build with `task install` (copies, re-signs, renames)".into(),
            "for development only: set AGENT_BUS_ALLOW_DEV=1".into(),
        ],
        "dev_binary",
    ))
}

// called by main() before serve / doorbell (and any future long-lived command)
pub(crate) fn guard_long_lived(cmd: &str) {
    let Ok(exe) = std::env::current_exe() else { return };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(v) = dev_refusal(cmd, &exe, allow_dev(), &args) else { return };
    // a doorbell talks to the model through stdout, one BUS: line per event
    if cmd == "doorbell" {
        println!(
            "BUS: refused to run the doorbell from a cargo build dir; re-arm it with: {}",
            rerun_cmd(&args)
        );
    }
    eprintln!("✗ {}", v["error"].as_str().unwrap_or(""));
    eprintln!("  why:  {}", v["why"].as_str().unwrap_or(""));
    for (i, x) in v["next"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).enumerate() {
        eprintln!("  {} {}", if i == 0 { "next:" } else { "     " }, x);
    }
    eprintln!("  read: {}", v["read"].as_str().unwrap_or(""));
    std::process::exit(2);
}

// ---------------------------------------------------------------- exe stamp
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Stamp {
    pub ino: u64,
    pub mtime_ms: i64,
}

#[cfg(unix)]
pub(crate) fn stamp(p: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(p).ok()?;
    Some(Stamp { ino: m.ino(), mtime_ms: m.mtime() * 1000 + m.mtime_nsec() / 1_000_000 })
}

#[cfg(not(unix))]
pub(crate) fn stamp(p: &Path) -> Option<Stamp> {
    let m = fs::metadata(p).ok()?;
    let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(Stamp { ino: 0, mtime_ms: t.as_millis() as i64 })
}

#[derive(Debug, PartialEq)]
pub(crate) enum ExeState {
    Same,
    // new inode at the path: an install by rename, old code keeps running fine
    Replaced,
    // same inode, new mtime: rewritten in place, the running process may spin
    Overwritten,
    Missing,
}

pub(crate) fn exe_state(start: Option<Stamp>, now: Option<Stamp>) -> ExeState {
    match (start, now) {
        (_, None) => ExeState::Missing,
        (None, Some(_)) => ExeState::Same,
        (Some(a), Some(b)) if a.ino != b.ino => ExeState::Replaced,
        (Some(a), Some(b)) if a.mtime_ms != b.mtime_ms => ExeState::Overwritten,
        _ => ExeState::Same,
    }
}

// ---------------------------------------------------------------- procs
#[derive(Clone)]
pub(crate) struct ProcInfo {
    pub pid: i64,
    pub kind: String,
    pub exe: String,
    pub start: Option<Stamp>,
    pub identity: String,
    pub session: Option<String>,
    pub started_at: i64,
}

impl ProcInfo {
    pub(crate) fn current(kind: &str, identity: &str) -> Self {
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        ProcInfo {
            pid: std::process::id() as i64,
            kind: kind.into(),
            start: stamp(Path::new(&exe)),
            exe,
            identity: identity.into(),
            session: pool::session_id(),
            started_at: now_ms(),
        }
    }

    pub(crate) fn exe_state(&self) -> ExeState {
        exe_state(self.start, stamp(Path::new(&self.exe)))
    }
}

pub(crate) fn upsert_proc(conn: &Connection, p: &ProcInfo) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO procs(pid, kind, version, git, exe, exe_ino, exe_mtime, identity, session_id, started_at, last_seen)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(pid) DO UPDATE SET kind=excluded.kind, version=excluded.version, git=excluded.git,
           exe=excluded.exe, exe_ino=excluded.exe_ino, exe_mtime=excluded.exe_mtime,
           identity=excluded.identity, session_id=excluded.session_id,
           started_at=excluded.started_at, last_seen=excluded.last_seen",
        params![
            p.pid, p.kind, env!("CARGO_PKG_VERSION"), env!("AGENT_BUS_GIT"), p.exe,
            p.start.map(|s| s.ino as i64), p.start.map(|s| s.mtime_ms),
            p.identity, p.session, p.started_at, now_ms()
        ],
    )?;
    Ok(())
}

pub(crate) fn remove_proc(conn: &Connection, pid: i64) {
    let _ = conn.execute("DELETE FROM procs WHERE pid=?1", params![pid]);
}

#[cfg(unix)]
pub(crate) fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 { return false; }
    let r = unsafe { libc::kill(pid as i32, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

// no cheap probe here; rows then age out through ROW_TTL_MS
#[cfg(not(unix))]
pub(crate) fn pid_alive(_pid: i64) -> bool { true }

// rows to drop: the pid is gone, or the process stopped beating (pid reused, or hung)
pub(crate) fn dead_procs<F: Fn(i64) -> bool>(conn: &Connection, alive: F, now: i64) -> Vec<i64> {
    let mut stmt = match conn.prepare("SELECT pid, IFNULL(last_seen,0) FROM procs ORDER BY pid") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let rows: Vec<(i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    rows.into_iter()
        .filter(|(pid, seen)| !alive(*pid) || now - seen > ROW_TTL_MS)
        .map(|(pid, _)| pid)
        .collect()
}

pub(crate) fn prune_procs(conn: &Connection, pids: &[i64]) -> usize {
    pids.iter()
        .map(|p| conn.execute("DELETE FROM procs WHERE pid=?1", params![p]).unwrap_or(0))
        .sum()
}

// best-effort db handle for a watcher: a heartbeat must never stop a doorbell.
// Monitor kills doorbells every 30 minutes without a clean exit, so each new
// process also clears rows left by dead ones
fn try_open() -> Option<Connection> {
    let conn = Connection::open(db_path()).ok()?;
    conn.execute_batch("PRAGMA busy_timeout=2000;").ok()?;
    init_schema(&conn).ok()?;
    let dead = dead_procs(&conn, pid_alive, now_ms());
    prune_procs(&conn, &dead);
    Some(conn)
}

// a persistent doorbell's view of itself: upserts its row once a minute and stops the
// watch when its binary changed on disk. the row goes when this drops
pub(crate) struct Heartbeat {
    conn: Option<Connection>,
    info: ProcInfo,
    last_beat: i64,
    rearm: String,
}

impl Heartbeat {
    pub(crate) fn start(kind: &str, identity: &str) -> Self {
        let info = ProcInfo::current(kind, identity);
        let conn = try_open();
        if let Some(c) = &conn { let _ = upsert_proc(c, &info); }
        let args: Vec<String> = std::env::args().skip(1).collect();
        Heartbeat { conn, info, last_beat: now_ms(), rearm: rerun_cmd(&args) }
    }

    // where an install renames the new binary in
    pub(crate) fn exe_dir(&self) -> PathBuf {
        Path::new(&self.info.exe).parent().map(Path::to_path_buf).unwrap_or_default()
    }

    // Some(line) ends the watch
    pub(crate) fn tick(&mut self) -> Option<String> {
        if self.info.exe_state() != ExeState::Same {
            return Some(stale_doorbell_line(&self.info.identity, &self.rearm));
        }
        if now_ms() - self.last_beat >= BEAT_MS {
            self.last_beat = now_ms();
            if let Some(c) = &self.conn { let _ = upsert_proc(c, &self.info); }
        }
        None
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        if let Some(c) = &self.conn { remove_proc(c, self.info.pid); }
    }
}

pub(crate) fn stale_doorbell_line(identity: &str, rearm: &str) -> String {
    format!(
        "BUS: agent-bus was updated on disk, so the doorbell for {} stopped. re-arm it with the same command: {}",
        identity, rearm
    )
}

// serve: beats from a thread with its own connection, since the main loop blocks on stdin
pub(crate) fn serve_heartbeat(info: ProcInfo) {
    std::thread::spawn(move || {
        let Some(conn) = try_open() else { return };
        loop {
            let _ = upsert_proc(&conn, &info);
            std::thread::sleep(std::time::Duration::from_millis(BEAT_MS as u64));
        }
    });
}

// the desktop app starts its extension once and has no /mcp to reconnect it, so serve
// replaces itself when its binary changed: same process, same pipes, new code. serve keeps
// nothing in memory between requests that the environment doesn't give it again
pub(crate) struct SelfUpdate {
    exe: std::path::PathBuf,
    // what is running, or a replacement that didn't start
    known: Option<Stamp>,
    initialized: bool,
    pub resumed: bool,
}

const RESUMED: &str = "AGENT_BUS_RESUMED";

impl SelfUpdate {
    pub(crate) fn new(me: &ProcInfo) -> Self {
        let resumed = std::env::var_os(RESUMED).is_some();
        SelfUpdate { exe: me.exe.clone().into(), known: me.start, initialized: resumed, resumed }
    }

    // the handshake isn't repeated, so nothing is replaced before it is done
    pub(crate) fn saw(&mut self, line: &str) {
        if !self.initialized { self.initialized = line.contains("notifications/initialized"); }
    }

    // returns once there is something to read, or not at all when a new binary took over
    #[cfg(unix)]
    pub(crate) fn wait_for_input(&mut self) {
        loop {
            let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut p, 1, 3_000) } != 0 { return; }
            let now = stamp(&self.exe);
            if !self.initialized || now.is_none() || self.known.is_none() || now == self.known { continue; }
            self.known = now;
            // a binary that doesn't start would take the extension down with it
            let runs = std::process::Command::new(&self.exe).arg("version")
                .stdin(std::process::Stdio::null()).output().map(|o| o.status.success()).unwrap_or(false);
            if !runs || stamp(&self.exe) != now {
                eprintln!("[agent-bus] the new binary does not run, staying on {}", env!("CARGO_PKG_VERSION"));
                continue;
            }
            eprintln!("[agent-bus] new binary, starting it");
            use std::os::unix::process::CommandExt;
            let e = std::process::Command::new(&self.exe).args(std::env::args_os().skip(1)).env(RESUMED, "1").exec();
            eprintln!("[agent-bus] could not start it: {}", e);
        }
    }

    #[cfg(not(unix))]
    pub(crate) fn wait_for_input(&mut self) {}
}

// added to every tool result once serve's binary changed on disk
pub(crate) fn serve_stale_note(info: &ProcInfo) -> Option<String> {
    if info.exe_state() == ExeState::Same { return None; }
    Some(format!(
        "agent-bus was updated on disk after this MCP server started (it runs {} git {}). \
         run /mcp and reconnect agent-bus, or restart the session, to load the new version",
        env!("CARGO_PKG_VERSION"), env!("AGENT_BUS_GIT")
    ))
}

// tool results carry the bus reply as JSON text; add the note there so the model reads it
pub(crate) fn annotate_stale(resp: &mut Value, note: &str) {
    let Some(text) = resp["result"]["content"][0]["text"].as_str() else { return };
    let Ok(mut v) = serde_json::from_str::<Value>(text) else { return };
    if !v.is_object() { return; }
    v["stale_binary"] = json!(note);
    resp["result"]["content"][0]["text"] = json!(v.to_string());
}

// ---------------------------------------------------------------- min_version
pub(crate) fn parse_version(v: &str) -> Option<Vec<u64>> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let parts: Option<Vec<u64>> = core.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

// unparsable versions never count as older: a typo must not lock everyone out
pub(crate) fn version_lt(a: &str, b: &str) -> bool {
    match (parse_version(a), parse_version(b)) {
        (Some(x), Some(y)) => x < y,
        _ => false,
    }
}

pub(crate) fn meta_get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", params![key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
}

pub(crate) fn min_version(conn: &Connection) -> Option<String> {
    meta_get(conn, "min_version").filter(|s| !s.trim().is_empty())
}

pub(crate) fn old_code_refusal(conn: &Connection, mine: &str) -> Option<Value> {
    let min = min_version(conn)?;
    if !version_lt(mine, &min) { return None; }
    Some(fail(
        "old_code",
        format!(
            "this agent-bus is {} but the bus requires {} or newer for writes: older code \
             may break delivery rules the newer release relies on",
            mine, min
        ),
        vec![
            "restart this session (or run /mcp and reconnect agent-bus) to load the installed binary".into(),
            "if it is still old, install the current release with `task install`".into(),
            "check with: agent-bus min-version".into(),
        ],
        "old_code",
    ))
}

// tools that change bus state. reads (peek, peers, tasks, pool, help) stay open so an
// old session can still see what is going on
pub(crate) fn is_write_tool(name: &str, args: &Value) -> bool {
    match name {
        "sync" => args["fix"].as_bool().unwrap_or(false),
        "events" => args["ack"].is_string(),
        "send" | "poll" | "register" | "guest" | "pool_join" | "rename" | "pool_role" | "unregister" | "connect_chat" | "owner_answer" | "share_folder"
        | "prune" | "create-team" | "delete-team" | "rename-team" => true,
        _ => false,
    }
}

pub(crate) fn set_min_version(conn: &Connection, v: &str, mine: &str) -> Value {
    let v = v.trim();
    if v.is_empty() {
        let _ = conn.execute("DELETE FROM meta WHERE key='min_version'", []);
        return json!({"ok": true, "min_version": Value::Null, "note": "cleared"});
    }
    if parse_version(v).is_none() {
        return fail("bad_version", format!("'{}' is not a version like 0.2.22", v),
            vec!["agent-bus min-version --set 0.2.22".into()], "min_version");
    }
    if version_lt(mine, v) {
        return fail("above_own_version",
            format!("{} is newer than this binary ({}): no installed binary could write to the bus", v, mine),
            vec![format!("install {} first, then set it with that binary", v)], "min_version");
    }
    match conn.execute(
        "INSERT INTO meta(key, value) VALUES('min_version', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![v],
    ) {
        Ok(_) => json!({"ok": true, "min_version": v}),
        Err(e) => json!({"ok": false, "error": e.to_string()}),
    }
}

pub(crate) fn cli_min_version(flags: &HashMap<String, String>) {
    let conn = open_db();
    let mine = env!("CARGO_PKG_VERSION");
    let v = match flags.get("set") {
        Some(s) => set_min_version(&conn, if s == "true" { "" } else { s }, mine),
        None => {
            let min = min_version(&conn);
            let allowed = old_code_refusal(&conn, mine).is_none();
            json!({"ok": true, "min_version": min, "version": mine, "writes_allowed": allowed})
        }
    };
    if flags.contains_key("json") || !v["ok"].as_bool().unwrap_or(false) {
        emit("min-version", &v, flags);
        return;
    }
    match v["min_version"].as_str() {
        Some(m) => println!("min_version {}", m),
        None => println!("min_version not set"),
    }
    if let Some(a) = v["writes_allowed"].as_bool() {
        println!("this binary {} ({})", mine, if a { "writes allowed" } else { "too old: writes refused" });
    }
}

// ---------------------------------------------------------------- doctor
#[derive(Debug)]
pub(crate) struct ProcRow {
    pub pid: i64,
    pub kind: String,
    pub version: String,
    pub exe: String,
    pub start: Option<Stamp>,
    pub identity: String,
}

pub(crate) fn proc_rows(conn: &Connection) -> Vec<ProcRow> {
    let mut stmt = match conn.prepare(
        "SELECT pid, IFNULL(kind,''), IFNULL(version,''), IFNULL(exe,''), exe_ino, exe_mtime, IFNULL(identity,'') \
         FROM procs ORDER BY pid",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map([], |r| {
        let ino: Option<i64> = r.get(4)?;
        let mtime: Option<i64> = r.get(5)?;
        Ok(ProcRow {
            pid: r.get(0)?,
            kind: r.get(1)?,
            version: r.get(2)?,
            exe: r.get(3)?,
            start: ino.zip(mtime).map(|(i, m)| Stamp { ino: i as u64, mtime_ms: m }),
            identity: r.get(6)?,
        })
    })
    .map(|it| it.flatten().collect())
    .unwrap_or_default()
}

fn label(p: &ProcRow) -> String {
    format!("{} {} {} ({})", p.pid, p.kind, p.identity, p.version)
}

// procs_dev, procs_stale, procs_outdated, procs_dead. `installed` is the version the
// running processes should be on, normally this doctor's own
pub(crate) fn doctor_checks<F: Fn(i64) -> bool>(
    conn: &Connection,
    installed: &str,
    alive: F,
    repair: bool,
) -> Vec<Value> {
    let mut out = vec![];
    let dead = dead_procs(conn, &alive, now_ms());
    let live: Vec<ProcRow> = proc_rows(conn).into_iter().filter(|p| !dead.contains(&p.pid)).collect();

    let dev: Vec<String> = live.iter()
        .filter(|p| exe_is_dev(Path::new(&p.exe)))
        .map(|p| format!("{} [{}]", label(p), p.exe))
        .collect();
    out.push(if dev.is_empty() {
        json!({"check":"procs_dev","status":"ok"})
    } else {
        json!({"check":"procs_dev","status":"warn","procs":dev,
            "note":"running from a cargo build dir; a rebuild makes them spin. re-arm or restart them on the installed binary"})
    });

    let mut overwritten = vec![];
    let mut replaced = vec![];
    for p in &live {
        match exe_state(p.start, stamp(Path::new(&p.exe))) {
            ExeState::Overwritten => overwritten.push(label(p)),
            ExeState::Replaced | ExeState::Missing => replaced.push(label(p)),
            ExeState::Same => {}
        }
    }
    out.push(if !overwritten.is_empty() {
        let mut all = overwritten;
        all.extend(replaced);
        json!({"check":"procs_stale","status":"warn","procs":all,
            "note":"binary rewritten in place under a running process (may spin at 100% CPU); restart those sessions or re-arm their doorbells"})
    } else if !replaced.is_empty() {
        json!({"check":"procs_stale","status":"info","procs":replaced,
            "note":"binary replaced since they started; they run the old build until restarted or re-armed"})
    } else {
        json!({"check":"procs_stale","status":"ok"})
    });

    let outdated: Vec<String> = live.iter()
        .filter(|p| version_lt(&p.version, installed))
        .map(label)
        .collect();
    out.push(if outdated.is_empty() {
        json!({"check":"procs_outdated","status":"ok"})
    } else {
        json!({"check":"procs_outdated","status":"info","procs":outdated,
            "note":format!("older than {}; restart those sessions to load it", installed)})
    });

    out.push(if dead.is_empty() {
        json!({"check":"procs_dead","status":"ok"})
    } else if repair {
        let n = prune_procs(conn, &dead);
        json!({"check":"procs_dead","status":"ok","note":format!("pruned {} process row{} whose pid is gone", n, plural(n))})
    } else {
        json!({"check":"procs_dead","status":"info",
            "note":format!("{} process row{} whose pid is gone; 'agent-bus doctor --repair' prunes them", dead.len(), plural(dead.len()))})
    });
    out
}

pub(crate) fn min_version_check(conn: &Connection, mine: &str) -> Value {
    match (min_version(conn), old_code_refusal(conn, mine)) {
        (None, _) => json!({"check":"min_version","status":"ok","note":"not set"}),
        (Some(m), None) => json!({"check":"min_version","status":"ok","note":m}),
        (Some(m), Some(_)) => json!({"check":"min_version","status":"fail",
            "note":format!("this binary is {} but the bus requires {}; writes are refused. install the current release", mine, m)}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::short_id;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        init_schema(&c).unwrap();
        c
    }

    fn info(pid: i64, exe: &str) -> ProcInfo {
        ProcInfo {
            pid,
            kind: "doorbell".into(),
            exe: exe.into(),
            start: stamp(Path::new(exe)),
            identity: "t/a".into(),
            session: None,
            started_at: now_ms(),
        }
    }

    #[test]
    fn detects_cargo_target_paths() {
        assert!(in_cargo_target(Path::new("/x/agent-bus/target/release/agent-bus")));
        assert!(in_cargo_target(Path::new("/x/agent-bus/target/debug/deps/agent_bus-1234")));
        assert!(in_cargo_target(Path::new("/x/target/aarch64-apple-darwin/release/agent-bus")));
        assert!(!in_cargo_target(Path::new("/Users/me/.cargo/bin/agent-bus")));
        assert!(!in_cargo_target(Path::new("/srv/target/bin/agent-bus")));
        assert!(!in_cargo_target(Path::new("/x/targets/release/agent-bus")));
    }

    #[test]
    fn dev_refusal_honours_escape_hatch() {
        let dev = Path::new("/x/agent-bus/target/release/agent-bus");
        let args = vec!["doorbell".to_string(), "--team".into(), "t".into(), "--as".into(), "a".into()];
        let r = dev_refusal("doorbell", dev, false, &args).expect("refused");
        assert_eq!(r["error"], "dev_binary");
        assert!(r["why"].as_str().unwrap().contains("target/release"));
        assert!(r["next"][0].as_str().unwrap().ends_with("doorbell --team t --as a"));
        assert!(!r["next"][0].as_str().unwrap().contains("target/"));
        assert_eq!(r["read"], "agent-bus help release#dev_binary");
        assert!(dev_refusal("doorbell", dev, true, &args).is_none());
        assert!(dev_refusal("serve", Path::new("/Users/me/.cargo/bin/agent-bus"), false, &[]).is_none());
    }

    #[test]
    fn installed_exe_never_names_a_build_dir() {
        // the test binary itself lives in target/debug/deps
        assert!(exe_is_dev(&std::env::current_exe().unwrap()));
        assert!(!in_cargo_target(Path::new(&installed_exe())));
        assert!(!pool::pool_doorbell_cmd("t", "a", "s1").contains("/target/"));
    }

    #[test]
    fn exe_state_tells_rename_from_overwrite() {
        let a = Some(Stamp { ino: 1, mtime_ms: 100 });
        assert_eq!(exe_state(a, a), ExeState::Same);
        assert_eq!(exe_state(a, Some(Stamp { ino: 2, mtime_ms: 100 })), ExeState::Replaced);
        assert_eq!(exe_state(a, Some(Stamp { ino: 1, mtime_ms: 200 })), ExeState::Overwritten);
        assert_eq!(exe_state(a, None), ExeState::Missing);
        assert_eq!(exe_state(None, a), ExeState::Same);
    }

    #[test]
    fn heartbeat_stops_when_the_binary_is_replaced() {
        let dir = std::env::temp_dir().join(format!("ab-stale-{}", short_id()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("agent-bus");
        fs::write(&exe, "v1").unwrap();
        let mut hb = Heartbeat {
            conn: None,
            info: info(1, &exe.display().to_string()),
            last_beat: now_ms(),
            rearm: "/bin/agent-bus doorbell --team t --as a".into(),
        };
        assert!(hb.tick().is_none());

        // install by rename: new inode at the same path
        let new = dir.join("agent-bus.new");
        fs::write(&new, "v2").unwrap();
        fs::rename(&new, &exe).unwrap();
        let line = hb.tick().expect("stale");
        assert!(line.starts_with("BUS: "));
        assert!(line.contains("t/a"));
        assert!(line.ends_with("/bin/agent-bus doorbell --team t --as a"));
        assert!(serve_stale_note(&hb.info).unwrap().contains("/mcp"));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn procs_upsert_and_prune() {
        let c = db();
        let p = info(4242, "/nonexistent/agent-bus");
        upsert_proc(&c, &p).unwrap();
        upsert_proc(&c, &p).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM procs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let v: String = c.query_row("SELECT version FROM procs WHERE pid=4242", [], |r| r.get(0)).unwrap();
        assert_eq!(v, env!("CARGO_PKG_VERSION"));

        upsert_proc(&c, &info(4343, "/nonexistent/agent-bus")).unwrap();
        // alive, but stopped beating long ago
        c.execute("UPDATE procs SET last_seen=0 WHERE pid=4343", []).unwrap();
        let alive = |pid: i64| pid == 4343;
        let dead = dead_procs(&c, alive, now_ms());
        assert_eq!(dead, vec![4242, 4343]);
        assert_eq!(dead_procs(&c, |_| true, now_ms()), vec![4343]);

        // doctor reports without --repair, prunes with it
        let checks = doctor_checks(&c, "0.0.1", |pid| pid == 4343, false);
        let d = checks.iter().find(|c| c["check"] == "procs_dead").unwrap();
        assert_eq!(d["status"], "info");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM procs", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        doctor_checks(&c, "0.0.1", |_| false, true);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM procs", [], |r| r.get::<_, i64>(0)).unwrap(), 0);

        upsert_proc(&c, &p).unwrap();
        remove_proc(&c, 4242);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM procs", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert!(pid_alive(std::process::id() as i64));
    }

    #[test]
    fn doctor_flags_dev_stale_and_outdated_procs() {
        let c = db();
        let dir = std::env::temp_dir().join(format!("ab-doc-{}", short_id()));
        let bin = dir.join("target").join("release");
        fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("agent-bus");
        fs::write(&exe, "v1").unwrap();
        upsert_proc(&c, &info(7, &exe.display().to_string())).unwrap();
        c.execute("UPDATE procs SET version='0.2.20', exe_mtime=exe_mtime-5000 WHERE pid=7", []).unwrap();

        let checks = doctor_checks(&c, env!("CARGO_PKG_VERSION"), |_| true, false);
        let get = |n: &str| checks.iter().find(|c| c["check"] == n).unwrap().clone();
        assert_eq!(get("procs_dev")["status"], "warn");
        assert_eq!(get("procs_stale")["status"], "warn"); // same inode, new mtime
        assert_eq!(get("procs_outdated")["status"], "info");
        assert_eq!(get("procs_dead")["status"], "ok");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(version_lt("0.2.9", "0.2.10"));
        assert!(version_lt("0.2.21", "0.2.22"));
        assert!(!version_lt("0.2.22", "0.2.22"));
        assert!(!version_lt("0.3.0", "0.2.22"));
        assert!(!version_lt("0.2.21", "garbage"));
        assert!(!version_lt("0.2.22-dev", "0.2.22"));
    }

    #[test]
    fn min_version_refuses_writes_from_older_binaries() {
        let c = db();
        assert!(old_code_refusal(&c, "0.2.21").is_none());
        assert_eq!(set_min_version(&c, "0.2.22", "0.2.22")["ok"], true);
        let r = old_code_refusal(&c, "0.2.21").expect("refused");
        assert_eq!(r["error"], "old_code");
        assert!(r["why"].as_str().unwrap().contains("0.2.22"));
        assert!(r["next"].as_array().unwrap().len() >= 2);
        assert_eq!(r["read"], "agent-bus help release#old_code");
        assert!(old_code_refusal(&c, "0.2.22").is_none());
        assert_eq!(min_version_check(&c, "0.2.21")["status"], "fail");

        // a maintainer can't lock out every binary, and can clear the floor
        assert_eq!(set_min_version(&c, "9.0.0", "0.2.22")["error"], "above_own_version");
        assert_eq!(set_min_version(&c, "nope", "0.2.22")["error"], "bad_version");
        assert_eq!(set_min_version(&c, "", "0.2.22")["ok"], true);
        assert!(old_code_refusal(&c, "0.2.21").is_none());

        assert!(is_write_tool("send", &json!({})));
        assert!(is_write_tool("poll", &json!({})));
        assert!(is_write_tool("sync", &json!({"fix": true})));
        assert!(!is_write_tool("sync", &json!({})));
        assert!(!is_write_tool("peek", &json!({})));
        assert!(!is_write_tool("help", &json!({})));
    }
}
