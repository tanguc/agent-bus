// event queue: a command with side effects leaves the agent a note in .agent-bus
// (what happened, what to do, choices for the user). the agent lists them with
// `agent-bus events`, does the work and acks each one. pending events live in the
// file, acked ones move to bus.db (events_log) and are kept as history

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use crate::db::{now_ms, open_db, short_id};
use crate::identity::{AGENT_FILE, file_identity, read_agent_file, write_json_atomic};

pub(crate) const EVENTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS events_log (
    id         TEXT PRIMARY KEY,
    team       TEXT,
    alias      TEXT,
    folder     TEXT,
    kind       TEXT,
    summary    TEXT,
    event      TEXT,
    created_at INTEGER,
    acked_at   INTEGER,
    choice     TEXT
);
CREATE INDEX IF NOT EXISTS idx_events_log_identity ON events_log(team, alias, acked_at);
";

pub(crate) struct NewEvent<'a> {
    pub kind: &'a str,
    pub by: &'a str,
    pub summary: String,
    pub instructions: String,
    pub side_effects: Vec<String>,
    // [{"id", "label", "run"?}]; non-empty means the user decides before the ack
    pub choices: Vec<Value>,
}

fn iso(ms: i64) -> String {
    // days-from-civil, so no date crate is needed for a UTC timestamp
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

// the follow-up a changed identity leaves: restart, tell peers, decide on the old name
pub(crate) fn rename_event<'a>(ot: &str, oa: &str, nt: &str, na: &str, by: &'a str) -> NewEvent<'a> {
    let (old, new) = (format!("{}/{}", ot, oa), format!("{}/{}", nt, na));
    let unread = if crate::db::db_path().exists() {
        crate::mailbox::unread_count(&open_db(), ot, oa)
    } else { 0 };
    let mut todo = format!(
        "Restart the agent session in this folder so the MCP server registers {new}. \
         Agents that write to {old} no longer reach this folder: tell the ones you work with \
         (send them the new name), and update any config or doc here that names {old}.");
    if unread > 0 {
        todo.push_str(&format!(" {old} still has {unread} unread message(s): read them first with \
            `agent-bus poll --team {ot} --as {oa}`."));
    }
    NewEvent {
        kind: "rename",
        by,
        summary: format!("identity changed from {} to {}", old, new),
        instructions: todo,
        side_effects: vec![
            format!(".agent-bus, .mcp.json and the hooks now say {}", new),
            format!("{} is still registered on the bus, with its history", old),
        ],
        choices: vec![
            json!({"id": "drop-old", "label": format!("unregister {} (its messages stay in the history)", old),
                   "run": format!("agent-bus unregister {}", old)}),
            json!({"id": "keep-old", "label": format!("keep {} registered for now", old)}),
        ],
    }
}

// appends an event to the folder's .agent-bus; returns its id
pub(crate) fn push(dir: &Path, e: NewEvent) -> std::io::Result<String> {
    let mut v = read_agent_file(dir).unwrap_or_else(|| json!({}));
    let id = format!("e-{}", short_id());
    let mut ev = json!({
        "id": id,
        "at": iso(now_ms()),
        "kind": e.kind,
        "by": e.by,
        "summary": e.summary,
        "instructions": e.instructions,
    });
    if !e.side_effects.is_empty() { ev["side_effects"] = json!(e.side_effects); }
    if !e.choices.is_empty() { ev["choices"] = json!(e.choices); }
    let mut list = v["events"].as_array().cloned().unwrap_or_default();
    list.push(ev);
    v["events"] = json!(list);
    write_json_atomic(&dir.join(AGENT_FILE), &v)?;
    Ok(id)
}

pub(crate) fn pending(dir: &Path) -> Vec<Value> {
    read_agent_file(dir).and_then(|v| v["events"].as_array().cloned()).unwrap_or_default()
}

fn refusal(why: String, next: Vec<String>) -> Value {
    json!({"ok": false, "why": why, "next": next, "read": "agent-bus help events"})
}

pub(crate) fn ack(conn: &Connection, dir: &Path, id: &str, choice: Option<&str>) -> rusqlite::Result<Value> {
    let Some(mut file) = read_agent_file(dir) else {
        return Ok(refusal(format!("{} has no {}", dir.display(), AGENT_FILE),
            vec!["agent-bus doctor --repair".into()]));
    };
    let list = file["events"].as_array().cloned().unwrap_or_default();
    let Some(ev) = list.iter().find(|e| e["id"] == id).cloned() else {
        return Ok(refusal(format!("no pending event {}", id), vec!["agent-bus events".into()]));
    };
    let choices = ev["choices"].as_array().cloned().unwrap_or_default();
    let ids: Vec<String> = choices.iter().filter_map(|c| c["id"].as_str().map(String::from)).collect();
    match choice {
        None if !ids.is_empty() => return Ok(refusal(
            format!("{} needs the user's decision first: {}", id, ids.join(" | ")),
            vec![
                "show the user the choices from `agent-bus events` and ask which one".into(),
                "do what the chosen option says (run its command if it has one)".into(),
                format!("agent-bus events ack {} --choice <{}>", id, ids.join("|")),
            ])),
        Some(c) if !ids.iter().any(|i| i == c) => return Ok(refusal(
            if ids.is_empty() { format!("{} has no choices, ack it without --choice", id) }
            else { format!("{} is not a choice of {}: {}", c, id, ids.join(" | ")) },
            vec![format!("agent-bus events ack {}{}", id,
                if ids.is_empty() { String::new() } else { format!(" --choice <{}>", ids.join("|")) })])),
        _ => {}
    }

    let (team, alias) = file_identity(dir).unwrap_or_default();
    conn.execute(
        "INSERT OR REPLACE INTO events_log(id, team, alias, folder, kind, summary, event, created_at, acked_at, choice)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![id, team, alias, dir.display().to_string(), ev["kind"].as_str(), ev["summary"].as_str(),
                ev.to_string(), now_ms(), now_ms(), choice],
    )?;
    let rest: Vec<Value> = list.into_iter().filter(|e| e["id"] != id).collect();
    if rest.is_empty() { file.as_object_mut().map(|o| o.remove("events")); }
    else { file["events"] = json!(rest); }
    if let Err(e) = write_json_atomic(&dir.join(AGENT_FILE), &file) {
        return Ok(json!({"ok": false, "why": format!("logged {} but could not rewrite {}: {}", id, AGENT_FILE, e)}));
    }
    Ok(json!({"ok": true, "acked": id, "choice": choice, "pending": rest.len()}))
}

pub(crate) fn history(conn: &Connection, team: &str, alias: &str, limit: i64) -> Vec<Value> {
    let Ok(mut st) = conn.prepare(
        "SELECT event, acked_at, choice FROM events_log WHERE team=?1 AND alias=?2 ORDER BY acked_at DESC LIMIT ?3") else { return vec![] };
    st.query_map(params![team, alias, limit], |r| {
        let ev: String = r.get(0)?;
        let mut v: Value = serde_json::from_str(&ev).unwrap_or(json!({}));
        v["acked_at"] = json!(iso(r.get::<_, i64>(1)?));
        if let Some(c) = r.get::<_, Option<String>>(2)? { v["choice"] = json!(c); }
        Ok(v)
    }).map(|rows| rows.flatten().collect()).unwrap_or_default()
}

// the MCP tool: list by default, ack with `ack: <id>` (+ choice). the server's cwd is
// the repo, as for the wake protocol
pub(crate) fn tool_events(conn: &Connection, args: &Value) -> rusqlite::Result<Value> {
    let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Some(id) = args["ack"].as_str() {
        return ack(conn, &dir, id, args["choice"].as_str());
    }
    Ok(listing(conn, &dir, args["all"].as_bool().unwrap_or(false)))
}

fn listing(conn: &Connection, dir: &Path, all: bool) -> Value {
    let Some((team, alias)) = file_identity(dir) else {
        return refusal(format!("{} has no {}", dir.display(), AGENT_FILE), vec!["agent-bus doctor --repair".into()]);
    };
    let events = pending(dir);
    let mut out = json!({"ok": true, "identity": format!("{}/{}", team, alias), "pending": events});
    if !events.is_empty() {
        out["how"] = json!("for each event: do what instructions says; if it has choices, ask the user first; then ack it");
        out["next"] = json!(events.iter().map(|e| {
            let id = e["id"].as_str().unwrap_or("");
            match e["choices"].as_array().filter(|c| !c.is_empty()) {
                Some(c) => format!("agent-bus events ack {} --choice <{}>", id,
                    c.iter().filter_map(|x| x["id"].as_str()).collect::<Vec<_>>().join("|")),
                None => format!("agent-bus events ack {}", id),
            }
        }).collect::<Vec<_>>());
    }
    if all { out["history"] = json!(history(conn, &team, &alias, 50)); }
    out
}

// poll and pool_join carry a pointer while events wait, so the agent sees them
// without reading any instruction file
pub(crate) fn annotate(name: &str, out: &mut Value) {
    if !matches!(name, "poll" | "pool_join") || !out.is_object() { return; }
    let dir = std::env::current_dir().unwrap_or_default();
    let n = pending(&dir).len();
    if n > 0 {
        out["events"] = json!({"pending": n,
            "next": "call the events tool (or run `agent-bus events`) and handle each event before other work"});
    }
}

pub(crate) fn cli_events(flags: &HashMap<String, String>, pos: &[String]) {
    let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let conn = open_db();
    let json_out = flags.contains_key("json");
    let v = match pos.first().map(String::as_str) {
        None => listing(&conn, &dir, flags.contains_key("all")),
        Some("ack") => match pos.get(1) {
            Some(id) => ack(&conn, &dir, id, flags.get("choice").map(String::as_str))
                .unwrap_or_else(|e| json!({"ok": false, "why": e.to_string()})),
            None => refusal("ack needs an event id".into(), vec!["agent-bus events".into()]),
        },
        Some(other) => refusal(format!("unknown events action `{}`", other),
            vec!["agent-bus events".into(), "agent-bus events ack <id> [--choice <id>]".into()]),
    };
    if json_out { println!("{}", v); if v["ok"] == false { std::process::exit(1); } return; }
    render(&v);
    if v["ok"] == false { std::process::exit(1); }
}

fn render(v: &Value) {
    if v["ok"] == false {
        eprintln!("error: {}", v["why"].as_str().unwrap_or("failed"));
        for n in v["next"].as_array().into_iter().flatten() {
            eprintln!("  next: {}", n.as_str().unwrap_or(""));
        }
        return;
    }
    if let Some(id) = v["acked"].as_str() {
        let c = v["choice"].as_str().map(|c| format!(" (choice {})", c)).unwrap_or_default();
        println!("acked {}{}; {} pending", id, c, v["pending"]);
        return;
    }
    let events = v["pending"].as_array().cloned().unwrap_or_default();
    let who = v["identity"].as_str().unwrap_or("");
    if events.is_empty() {
        println!("● no pending events for {}", who);
    } else {
        let s = if events.len() == 1 { "" } else { "s" };
        println!("● {} pending event{} for {}\n", events.len(), s, who);
        for e in &events {
            let id = e["id"].as_str().unwrap_or("");
            println!("{}  {}  {}", id, e["kind"].as_str().unwrap_or(""), e["at"].as_str().unwrap_or(""));
            println!("  {}", e["summary"].as_str().unwrap_or(""));
            if let Some(by) = e["by"].as_str() { println!("  by:   {}", by); }
            for s in e["side_effects"].as_array().into_iter().flatten() {
                println!("  done: {}", s.as_str().unwrap_or(""));
            }
            println!("  todo: {}", e["instructions"].as_str().unwrap_or(""));
            let choices = e["choices"].as_array().cloned().unwrap_or_default();
            if choices.is_empty() {
                println!("  then: agent-bus events ack {}\n", id);
            } else {
                println!("  ask the user:");
                for c in &choices {
                    let run = c["run"].as_str().map(|r| format!("  (run: {})", r)).unwrap_or_default();
                    println!("    {:<10} {}{}", c["id"].as_str().unwrap_or(""), c["label"].as_str().unwrap_or(""), run);
                }
                println!("  then: agent-bus events ack {} --choice <id>\n", id);
            }
        }
    }
    for h in v["history"].as_array().into_iter().flatten() {
        let c = h["choice"].as_str().map(|c| format!(" [{}]", c)).unwrap_or_default();
        println!("  done {}  {}  {}{}", h["acked_at"].as_str().unwrap_or(""), h["kind"].as_str().unwrap_or(""),
            h["summary"].as_str().unwrap_or(""), c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::write_agent_file;

    fn folder() -> PathBuf {
        let d = std::env::temp_dir().join(format!("ab-ev-{}", short_id()));
        std::fs::create_dir_all(&d).unwrap();
        write_agent_file(&d, "acme", "api", None).unwrap();
        d
    }

    fn ev(kind: &'static str, choices: Vec<Value>) -> NewEvent<'static> {
        NewEvent { kind, by: "test", summary: format!("{} happened", kind),
            instructions: "do the thing".into(), side_effects: vec!["x changed".into()], choices }
    }

    #[test]
    fn iso_formats_utc() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(951_782_400_000), "2000-02-29T00:00:00Z"); // leap day
        assert_eq!(iso(1_797_582_784_888), "2026-12-18T08:33:04Z");
    }

    #[test]
    fn push_list_ack_moves_to_history() {
        let conn = crate::db::mem();
        let d = folder();
        let a = push(&d, ev("setup", vec![])).unwrap();
        let b = push(&d, ev("rename", vec![json!({"id":"drop-old","label":"drop"}), json!({"id":"keep-old","label":"keep"})])).unwrap();
        assert_eq!(pending(&d).len(), 2);
        // identity survives event writes
        assert_eq!(file_identity(&d), Some(("acme".into(), "api".into())));

        // a choice event refuses a bare ack and a wrong choice, with next steps
        let r = ack(&conn, &d, &b, None).unwrap();
        assert_eq!(r["ok"], false);
        assert!(r["why"].as_str().unwrap().contains("drop-old | keep-old"));
        assert_eq!(ack(&conn, &d, &b, Some("nope")).unwrap()["ok"], false);
        // and an event without choices refuses one
        assert_eq!(ack(&conn, &d, &a, Some("drop-old")).unwrap()["ok"], false);
        assert_eq!(pending(&d).len(), 2);

        assert_eq!(ack(&conn, &d, &b, Some("keep-old")).unwrap()["pending"], 1);
        assert_eq!(ack(&conn, &d, &a, None).unwrap()["ok"], true);
        assert!(pending(&d).is_empty());
        // the empty queue leaves no events key behind
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(d.join(AGENT_FILE)).unwrap()).unwrap();
        assert!(raw.get("events").is_none());
        assert_eq!(ack(&conn, &d, &a, None).unwrap()["ok"], false); // already gone

        let h = history(&conn, "acme", "api", 10);
        assert_eq!(h.len(), 2);
        assert!(h.iter().any(|e| e["id"] == b.as_str() && e["choice"] == "keep-old"));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn listing_gives_next_commands() {
        let conn = crate::db::mem();
        let d = folder();
        let id = push(&d, ev("rename", vec![json!({"id":"drop-old","label":"drop"})])).unwrap();
        let v = listing(&conn, &d, false);
        assert_eq!(v["pending"].as_array().unwrap().len(), 1);
        assert_eq!(v["next"][0], format!("agent-bus events ack {} --choice <drop-old>", id));
        std::fs::remove_dir_all(&d).ok();
    }
}
