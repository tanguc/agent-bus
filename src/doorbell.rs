// doorbell: watches a peer's flag file and rings once per change in unread mail

use std::path::{Path, PathBuf};
use crate::db::{flag_path, inbox_dir, open_db};
use std::fs;
use std::collections::HashMap;
use crate::identity::{cli_alias, cli_team};
use crate::watch::{next_timeout, Watch, FALLBACK};
use crate::{pool, release};

pub(crate) fn lock_path(team: &str, alias: &str) -> PathBuf {
    inbox_dir().join(team).join(format!("{}.watcher.pid", alias))
}

pub(crate) fn read_flag_count(path: &Path) -> i64 {
    fs::read_to_string(path).ok()
        .and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0)
}

pub(crate) fn watcher_pid(path: &Path) -> Option<i32> {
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
    watch_doorbell_guarded(flag, lock, pid, || Watch::ticking(tick), ring, || None)
}

// stop() returning Some(line) ends the watch after printing that line; it runs before
// the lock check so a replaced master learns why, even if the new master already took
// over the external doorbell lock
fn watch_doorbell_guarded<A: FnMut() -> Watch, F: FnMut(), G: FnMut() -> Option<String>>(
    flag: &Path,
    lock: &Path,
    pid: i32,
    arm: A,
    ring: F,
    stop: G,
) {
    watch_count(lock, pid, arm, || read_flag_count(flag), ring, stop)
}

// arm() is called before every look, so a change that lands while looking is queued for
// the next wait instead of lost
fn watch_count<A: FnMut() -> Watch, C: FnMut() -> i64, F: FnMut(), G: FnMut() -> Option<String>>(
    lock: &Path,
    pid: i32,
    mut arm: A,
    mut count: C,
    mut ring: F,
    mut stop: G,
) {
    let _ = fs::write(lock, pid.to_string());
    let mut w = arm();
    let mut last = count();
    if last > 0 { ring(); }

    let mut timeout = FALLBACK;
    loop {
        timeout = next_timeout(w.wait(timeout));
        w = arm();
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
// the lock file change and exits 0 instead of turning normal replacement into exit 143.
// it looks on every change to its files and at least every 30s, which also bounds the
// heartbeat and the stale binary check (the binary's dir is watched too, so an install
// by rename is seen at once)
pub(crate) fn cli_doorbell(flags: &HashMap<String, String>, pos: &[String]) {
    let team  = cli_team(flags);
    let alias = cli_alias(flags);
    let once  = flags.contains_key("once") || pos.first().map(|s| s == "check").unwrap_or(false);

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
        let lock = lock_path(&pk, sid);
        // the team dir too: a ticket reply from an older sender creates a flag there
        let dirs = [inbox_dir().join(&pk), inbox_dir().join(&team), hb.exe_dir()];
        let files = [flag_path(&pk, sid), lock.clone()];
        watch_count(
            &lock,
            std::process::id() as i32,
            || Watch::arm(&dirs, &files, &[]),
            || pool::session_unread(&conn, &team, &alias, sid),
            ring,
            || hb.tick(),
        );
        return;
    }

    let flag = flag_path(&team, &alias);
    if let Some(p) = flag.parent() { fs::create_dir_all(p).ok(); }

    // external mail belongs to the pool's master once one is set
    let conn = open_db();
    if let Some(line) = pool::external_fence(&conn, &team, &alias) {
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
    // the master marker: a swap fences this doorbell off at once
    let dirs = [inbox_dir().join(&team), hb.exe_dir()];
    let files = [flag.clone(), lock.clone(), pool::marker_path(&team, &alias)];
    watch_doorbell_guarded(
        &flag,
        &lock,
        std::process::id() as i32,
        || Watch::arm(&dirs, &files, &[]),
        || ring_doorbell(&team, &alias),
        move || pool::external_fence(&conn, &t, &a).or_else(|| hb.tick()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{mem, short_id};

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
}
