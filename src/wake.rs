// agent-bus wait: the doorbell as a Claude Code asyncRewake hook (docs/wake.md).
// SessionStart and Stop each start a waiter, so one is running whenever the session is
// idle. the newest waiter of a Claude process owns its state file and older ones exit 0.
// a waiter exits 2 with a BUS: line on stderr when mail newer than the last wake shows
// up, and Claude Code starts a turn with that line even in an idle session. the model
// never arms or re-arms anything. in the middle of a turn the PostToolBatch hook tells
// it instead (presence.rs)

use std::io::Read as _;
use crate::db::{bus_home, flag_path, inbox_dir, now_ms, open_db};
use crate::mailbox::{MAILBOX_WHERE, read_cursor};
use crate::identity::{cli_alias, cli_team, discover_identity, is_guest_team, mcp_identity};
use crate::doorbell::{lock_path, watcher_pid};
use serde_json::{Value, json};
use rusqlite::{Connection, params};
use std::path::{Path, PathBuf};
use std::fs;
use std::io;
use crate::watch::{next_timeout, Watch, Woke, FALLBACK};
use crate::{hygiene, pool, presence};
use std::time::SystemTime;
use std::collections::HashMap;
use std::io::IsTerminal;

// session ids remembered per Claude process: /clear starts a new one while the MCP
// server, and so the pool membership, keeps the id it was launched with
const KEEP_SIDS: usize = 8;
// claude code kills an asyncRewake hook at its timeout and drops it, which would leave
// an idle session deaf until the next prompt
pub(crate) const HOOK_TIMEOUT_S: i64 = 604_800;
const STALE_MS: i64 = 7 * 86_400_000;
const EVENTS: [&str; 3] = ["SessionStart", "Stop", "PostToolBatch"];

#[derive(Default, Debug, PartialEq)]
pub(crate) struct State {
    pub(crate) pid: i32,
    pub(crate) seen: i64,
    pub(crate) sids: Vec<String>,
    // when the waiter started, or rang
    pub(crate) at: i64,
}

pub(crate) fn wait_dir() -> PathBuf {
    bus_home().join("wait")
}

pub(crate) fn state_path(claude: u32) -> PathBuf {
    wait_dir().join(format!("{}.json", claude))
}

pub(crate) fn load(path: &Path) -> State {
    let v: Value = fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    State {
        pid: v["pid"].as_i64().unwrap_or(0) as i32,
        seen: v["seen"].as_i64().unwrap_or(0),
        sids: v["sids"].as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default(),
        at: v["at"].as_i64().unwrap_or(0),
    }
}

// write then rename: a waiter reading mid-write must never see a half file and take it
// for a takeover
fn save(path: &Path, st: &State) {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).ok();
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let body = json!({"pid": st.pid, "seen": st.seen, "sids": st.sids, "at": now_ms()});
    if fs::write(&tmp, body.to_string()).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

// what the hooks get on stdin that is used here
struct Input {
    sid: Option<String>,
    subagent: bool,
}

fn read_input() -> Input {
    let mut raw = String::new();
    if !io::stdin().is_terminal() {
        let _ = io::stdin().read_to_string(&mut raw);
    }
    let v: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    Input {
        sid: v["session_id"].as_str().map(String::from).filter(|s| !s.is_empty()),
        subagent: v["agent_id"].is_string(),
    }
}

// claude code sets CLAUDE_PID for hooks; the parent is the fallback because a single
// command hook is exec'd straight from claude
pub(crate) fn claude_pid() -> u32 {
    std::env::var("CLAUDE_PID").ok().and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(std::os::unix::process::parent_id)
}

fn remember(sids: &mut Vec<String>, sid: &str) {
    sids.retain(|s| s != sid);
    sids.push(sid.to_string());
    if sids.len() > KEEP_SIDS {
        let cut = sids.len() - KEEP_SIDS;
        sids.drain(..cut);
    }
}

// the external mailbox belongs to the master while its session runs. otherwise one
// session watches it: whoever holds the doorbell lock (a Monitor doorbell or a waiter)
// keeps it, a dead or missing holder is taken over, and so is this session's previous
// waiter. never steal from a live watcher
fn external_mine(conn: &Connection, team: &str, alias: &str, sids: &[String], me: i32, prev: i32) -> bool {
    let lock = lock_path(team, alias);
    let owner = watcher_pid(&lock);
    if !pool::reads_external(conn, team, alias, sids) {
        if owner == Some(me) {
            let _ = fs::remove_file(&lock);
        }
        return false;
    }
    match owner {
        Some(p) if p == me => true,
        Some(p) if p != prev && hygiene::pid_alive(p) => false,
        _ => {
            if let Some(d) = lock.parent() {
                fs::create_dir_all(d).ok();
            }
            fs::write(&lock, me.to_string()).is_ok()
        }
    }
}

fn external_newest(conn: &Connection, team: &str, alias: &str) -> (i64, i64) {
    let last = read_cursor(conn, team, alias).unwrap_or(0);
    conn.query_row(
        &format!("SELECT COUNT(*), COALESCE(MAX(id), 0) FROM messages WHERE {}", MAILBOX_WHERE),
        params![team, alias, last],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap_or((0, 0))
}

// (external unread, pool unread, newest unread id across what this session watches)
pub(crate) fn scan(conn: &Connection, team: &str, alias: &str, sids: &[String], external: bool) -> (i64, i64, i64) {
    let (mut ext, mut pooled, mut newest) = (0, 0, 0);
    if external {
        let (n, m) = external_newest(conn, team, alias);
        ext = n;
        newest = m;
    }
    for sid in sids {
        if let Some((n, m)) = pool::session_newest(conn, team, alias, sid) {
            pooled += n;
            newest = newest.max(m);
        }
    }
    (ext, pooled, newest)
}

pub(crate) fn counts(ext: i64, pooled: i64) -> String {
    let mut parts = vec![];
    if ext > 0 {
        parts.push(format!("{} external", ext));
    }
    if pooled > 0 {
        parts.push(format!("{} in the pool", pooled));
    }
    if parts.is_empty() { "unread".to_string() } else { parts.join(", ") }
}

pub(crate) fn ring_text(team: &str, alias: &str, ext: i64, pooled: i64) -> String {
    format!(
        "BUS: new mail for {}/{} ({}). This is the agent-bus wake hook, not an error: call poll() and act on the messages.",
        team,
        alias,
        counts(ext, pooled)
    )
}

// leftovers of Claude processes that are gone
fn sweep_stale() {
    let Ok(rd) = fs::read_dir(wait_dir()) else { return };
    let now = SystemTime::now();
    for e in rd.flatten() {
        let p = e.path();
        let old = e.metadata().ok().and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_millis() as i64 > STALE_MS)
            .unwrap_or(false);
        let pid = p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<i32>().ok());
        if old && pid.map(|p| !hygiene::pid_alive(p)).unwrap_or(true) {
            let _ = fs::remove_file(&p);
        }
    }
}

pub(crate) fn cli_wait(flags: &HashMap<String, String>) {
    let input = read_input();
    if crate::plugin::active() {
        crate::plugin::enter_project();
        // the repo is wired on its own: its hooks do the waking
        if crate::plugin::stands_down() || repo_hooks_here() { return; }
    }
    let (team, alias) = (cli_team(flags), cli_alias(flags));
    // a hook in a repo that lost its identity must stay silent, not wake anyone
    if is_guest_team(&team) || team.is_empty() || alias.is_empty() || (team == "default" && alias == "cli") {
        return;
    }
    let sid = flags.get("session").cloned().or(input.sid).or_else(pool::session_id);
    if flags.contains_key("busy") {
        // a subagent has its own job, the main conversation reads the mail
        if !input.subagent { presence::cli_busy(&team, &alias, sid); }
        return;
    }
    let claude = claude_pid();
    let me = std::process::id() as i32;
    let path = state_path(claude);
    sweep_stale();

    let mut st = load(&path);
    let prev = st.pid;
    if let Some(s) = sid.as_deref() {
        remember(&mut st.sids, s);
    }
    st.pid = me;
    let conn = open_db();
    // no startup absorb: a new or resumed window with a backlog rings at once, so mail
    // sent while the agent was offline gets handled without the user typing first
    save(&path, &st);

    // files whose change wakes this waiter: a newer waiter's state file (renamed into
    // wait/), the external flag and every remembered session's pool flag (rewritten in
    // place), and new files in the team dir (a ticket reply from an older sender rings
    // its own flag there). the db scan stays the judge; files only say when to look
    let pk = pool::pool_key(&team, &alias);
    let dirs = [wait_dir(), inbox_dir().join(&team), inbox_dir().join(&pk)];
    let mut files = vec![flag_path(&team, &alias)];
    files.extend(st.sids.iter().map(|s| flag_path(&pk, s)));
    // claude's exit wakes the waiter once; a pid that lingers as a zombie is then left
    // to the periodic check, so it can't spin
    let mut pids = vec![claude as i32];
    let mut timeout = FALLBACK;
    loop {
        let w = Watch::arm(&dirs, &files, &pids);
        let cur = load(&path);
        if cur.pid != me {
            return; // a newer waiter of this Claude process took over
        }
        if !hygiene::pid_alive(claude as i32) {
            return;
        }
        let ext = external_mine(&conn, &team, &alias, &cur.sids, me, prev);
        let (n_ext, n_pool, newest) = scan(&conn, &team, &alias, &cur.sids, ext);
        // in the middle of a turn a wake would only queue an extra turn behind it: the busy
        // hook tells the session, and the waiter of the next Stop rings for what is left
        if newest > cur.seen && !presence::mid_turn(claude, cur.at) {
            save(&path, &State { pid: me, seen: newest, sids: cur.sids, at: 0 });
            eprintln!("{}", ring_text(&team, &alias, n_ext, n_pool));
            std::process::exit(2);
        }
        let woke = w.wait(timeout);
        if woke == Woke::Exit {
            pids.clear();
        }
        timeout = next_timeout(woke);
    }
}

// ---------------------------------------------------------------- hook wiring
pub(crate) fn wait_command(team: &str, alias: &str) -> String {
    format!("agent-bus wait --team {} --as {}", team, alias)
}

fn is_wait_hook(cmd: &str) -> bool {
    cmd.contains("agent-bus wait")
}

// async as well as asyncRewake: a Claude Code that predates asyncRewake then runs it in
// the background instead of blocking every turn on it.
// rewakeMessage and rewakeSummary replace the "Stop hook blocking error" label. they are
// internal fields in claude code 2.1.346 (tested, see docs/wake.md); if a later release
// rejects them, `agent-bus wake on` after removing them here rewires every repo
fn wait_hook(event: &str, team: &str, alias: &str) -> Value {
    if event == "PostToolBatch" {
        // claude waits for this one after every step. exit 2 would stop the turn, and an
        // agent-bus older than --busy exits 2 on the flag, hence || true
        return json!({
            "type": "command",
            "command": format!("{} --busy 2>/dev/null || true", wait_command(team, alias)),
            "timeout": 5,
        });
    }
    json!({
        "type": "command",
        "command": wait_command(team, alias),
        "async": true,
        "asyncRewake": true,
        "rewakeMessage": "agent-bus mail notice:",
        "rewakeSummary": "agent-bus: new mail",
        "timeout": HOOK_TIMEOUT_S,
    })
}

#[derive(Debug, PartialEq)]
pub(crate) enum Wired {
    No,
    Yes,
    Stale,
}

fn settings_path(repo: &Path) -> PathBuf {
    repo.join(".claude").join("settings.local.json")
}

fn wait_hooks(root: &Value) -> Vec<(String, Value)> {
    let mut out = vec![];
    if let Some(events) = root["hooks"].as_object() {
        for (ev, entries) in events {
            for entry in entries.as_array().into_iter().flatten() {
                for h in entry["hooks"].as_array().into_iter().flatten() {
                    if h["command"].as_str().map(is_wait_hook).unwrap_or(false) {
                        out.push((ev.clone(), h.clone()));
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn wired(repo: &Path, team: &str, alias: &str) -> Wired {
    let root: Value = fs::read_to_string(settings_path(repo)).ok()
        .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    let found = wait_hooks(&root);
    if found.is_empty() {
        return Wired::No;
    }
    let ok = found.len() == EVENTS.len()
        && EVENTS.iter().all(|ev| found.iter().any(|(e, h)| e == ev && *h == wait_hook(ev, team, alias)));
    if ok { Wired::Yes } else { Wired::Stale }
}

// any wait hook in the repo, whatever identity it carries: the MCP server serves the
// wake protocol instead of the Monitor one
pub(crate) fn wired_here() -> bool {
    // the plugin brings its own wait hooks
    if crate::plugin::active() { return true; }
    repo_hooks_here()
}

pub(crate) fn repo_hooks_here() -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let root: Value = fs::read_to_string(settings_path(&cwd)).ok()
        .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    !wait_hooks(&root).is_empty()
}

// strips every wait hook, then with on adds the canonical set. other hooks and settings
// stay as they are. returns whether the file changed
pub(crate) fn set_hooks(repo: &Path, team: &str, alias: &str, on: bool) -> io::Result<bool> {
    let path = settings_path(repo);
    let before = fs::read_to_string(&path).ok();
    let mut root: Value = before.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(json!({}));
    if !root.is_object() {
        root = json!({});
    }
    if !root["hooks"].is_object() {
        root["hooks"] = json!({});
    }
    let hooks = root["hooks"].as_object_mut().unwrap();
    for (_, entries) in hooks.iter_mut() {
        let Some(list) = entries.as_array_mut() else { continue };
        for entry in list.iter_mut() {
            if let Some(hs) = entry["hooks"].as_array_mut() {
                hs.retain(|h| !h["command"].as_str().map(is_wait_hook).unwrap_or(false));
            }
        }
        list.retain(|e| e["hooks"].as_array().map(|h| !h.is_empty()).unwrap_or(true));
    }
    hooks.retain(|_, entries| entries.as_array().map(|l| !l.is_empty()).unwrap_or(true));
    if on {
        for ev in EVENTS {
            let list = hooks.entry(ev.to_string()).or_insert_with(|| json!([]));
            if let Some(l) = list.as_array_mut() {
                l.push(json!({"hooks": [wait_hook(ev, team, alias)]}));
            }
        }
    }
    let text = serde_json::to_string_pretty(&root).unwrap() + "\n";
    if before.as_deref() == Some(text.as_str()) {
        return Ok(false);
    }
    if before.is_none() && !on {
        return Ok(false);
    }
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, text)?;
    Ok(true)
}

// tool results that tell the model to arm doorbells get a note instead when the repo
// wakes sessions through hooks
pub(crate) fn annotate(name: &str, out: &mut Value) {
    if !matches!(name, "pool_join" | "pool_role" | "poll") {
        return;
    }
    let mentions = out.get("doorbells").is_some() || out.get("role_changed").is_some();
    if !mentions || !wired_here() {
        return;
    }
    if out.get("doorbells").is_some() {
        out["doorbells"] = json!([]);
    }
    out["wake"] = json!("this repo wakes sessions with agent-bus wait hooks: arm no doorbell Monitor and ignore the doorbell commands in how and next");
}

// agent-bus wake [on|off|status]: wire the wait hooks into this repo
pub(crate) fn cli_wake(flags: &HashMap<String, String>, pos: &[String]) {
    let cwd = std::env::current_dir().unwrap_or_default();
    let id = flags.get("team").cloned().zip(flags.get("as").cloned())
        .or_else(|| discover_identity(&cwd))
        .or_else(|| mcp_identity(&cwd.join(".mcp.json")));
    let Some((team, alias)) = id else {
        eprintln!("error: no agent-bus identity in {}: run it in a repo set up with 'agent-bus install', or pass --team and --as", cwd.display());
        std::process::exit(1);
    };
    let action = pos.first().map(|s| s.as_str()).unwrap_or("status");
    let r = match action {
        "on" => set_hooks(&cwd, &team, &alias, true),
        "off" => set_hooks(&cwd, &team, &alias, false),
        "status" => Ok(false),
        other => {
            eprintln!("error: unknown action `{}` (on, off or status)", other);
            std::process::exit(2);
        }
    };
    if let Err(e) = r {
        eprintln!("error: could not write {}: {}", settings_path(&cwd).display(), e);
        std::process::exit(1);
    }
    let state = wired(&cwd, &team, &alias);
    let text = match state {
        Wired::Yes => "on: new mail wakes an idle session, and a working one hears about it after its current step. no Monitor needed",
        Wired::Stale => "stale: wait hooks are present but not canonical. run 'agent-bus wake on'",
        Wired::No => "off: sessions here use Monitor doorbells",
    };
    if flags.contains_key("json") {
        println!("{}", json!({"identity": format!("{}/{}", team, alias), "wake": format!("{:?}", state).to_lowercase(), "settings": settings_path(&cwd).display().to_string()}));
        return;
    }
    println!("{}/{} wake hooks {}", team, alias, text);
    if action != "status" {
        println!("restart running Claude Code sessions here so their MCP server serves the matching protocol");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::short_id;
    use crate::install::{session_hook_is_canonical, wire_session_hook};

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("ab-wake-{}", short_id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn hooks_toggle_and_keep_other_settings() {
        let d = tmp();
        let p = settings_path(&d);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, r#"{"permissions":{"allow":["mcp__agent-bus"]},"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"agent-bus doctor --team acme --as api --quiet; agent-bus doorbell --team acme --as api --once"}]}],"Stop":[{"hooks":[{"type":"command","command":"say done"}]}]}}"#).unwrap();
        assert_eq!(wired(&d, "acme", "api"), Wired::No);
        assert!(set_hooks(&d, "acme", "api", true).unwrap());
        assert_eq!(wired(&d, "acme", "api"), Wired::Yes);
        assert!(!set_hooks(&d, "acme", "api", true).unwrap(), "second on is a no-op");
        // another identity's hook is stale here
        assert_eq!(wired(&d, "acme", "web"), Wired::Stale);
        let v: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["permissions"]["allow"][0], "mcp__agent-bus");
        assert_eq!(v["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
        let h = &v["hooks"]["Stop"][1]["hooks"][0];
        assert_eq!(h["asyncRewake"], true);
        assert_eq!(h["async"], true);
        assert_eq!(h["timeout"], HOOK_TIMEOUT_S);
        // the hook that runs in the middle of a turn can never stop it
        let b = &v["hooks"]["PostToolBatch"][0]["hooks"][0];
        assert!(b["command"].as_str().unwrap().ends_with("--busy 2>/dev/null || true") && b.get("asyncRewake").is_none());
        // the managed SessionStart doctor hook is still canonical next to the wait hook
        assert!(session_hook_is_canonical(&p, "acme", "api"));
        assert!(set_hooks(&d, "acme", "api", false).unwrap());
        assert_eq!(wired(&d, "acme", "api"), Wired::No);
        let v: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert_eq!(v["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn session_hook_repair_keeps_the_wait_hook() {
        let d = tmp();
        set_hooks(&d, "acme", "api", true).unwrap();
        wire_session_hook(&d.to_string_lossy(), "acme", "api");
        assert_eq!(wired(&d, "acme", "api"), Wired::Yes);
        assert!(session_hook_is_canonical(&settings_path(&d), "acme", "api"));
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn off_on_a_repo_without_settings_writes_nothing() {
        let d = tmp();
        assert!(!set_hooks(&d, "acme", "api", false).unwrap());
        assert!(!settings_path(&d).exists());
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn remember_keeps_the_newest_ids_once() {
        let mut v = vec![];
        for i in 0..12 {
            remember(&mut v, &format!("s{}", i));
        }
        remember(&mut v, "s5");
        assert_eq!(v.len(), KEEP_SIDS);
        assert_eq!(v.last().unwrap(), "s5");
        assert!(!v.contains(&"s0".to_string()));
    }

    #[test]
    fn ring_text_names_both_channels() {
        let t = ring_text("acme", "api", 2, 1);
        assert!(t.starts_with("BUS: "));
        assert!(t.contains("2 external, 1 in the pool"));
        assert!(t.contains("poll()"));
    }
}
