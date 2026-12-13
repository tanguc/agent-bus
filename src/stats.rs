// agent-bus stats: read-only numbers about the bus. message volume sections follow
// --since and --team; tasks, unread backlog and unregistered recipients describe the
// bus as it is now, so --since does not hide an old open task
use std::collections::{BTreeMap, HashMap};
use crate::db::{db_path, now_ms, open_db};
use crate::mailbox::unread_count;
use crate::identity::peer_exists;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use crate::{hygiene, pool};

const DAY_MS: i64 = 86_400_000;

struct Msg {
    id: i64,
    st: String,
    sa: String,
    rt: String,
    ra: String,
    typ: String,
    state: String,
    bytes: i64,
    at: i64,
}

fn kind(m: &Msg) -> &'static str {
    if m.ra == "*" && m.rt == "*" {
        "global_broadcast"
    } else if m.ra == "*" {
        "team_broadcast"
    } else if pool::is_pool_team(&m.rt) {
        "pool"
    } else if m.ra.contains('~') {
        "ticket"
    } else {
        "direct"
    }
}

// nearest rank on a sorted slice
fn pct(sorted: &[i64], p: f64) -> i64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn counts(items: impl Iterator<Item = String>) -> BTreeMap<String, i64> {
    let mut m = BTreeMap::new();
    for i in items {
        *m.entry(i).or_insert(0) += 1;
    }
    m
}

fn ranked(m: &BTreeMap<String, i64>) -> Vec<(String, i64)> {
    let mut v: Vec<(String, i64)> = m.iter().map(|(k, c)| (k.clone(), *c)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

fn day(conn: &Connection, ms: i64) -> String {
    conn.query_row("SELECT strftime('%Y-%m-%d', ?1/1000, 'unixepoch')", params![ms], |r| r.get(0))
        .unwrap_or_default()
}

fn week(conn: &Connection, ms: i64) -> String {
    // sqlite has no iso week: %W counts Mondays since the first Monday of the year
    conn.query_row("SELECT strftime('%Y-W%W', ?1/1000, 'unixepoch')", params![ms], |r| r.get(0))
        .unwrap_or_default()
}

fn load(conn: &Connection, since: Option<i64>, team: Option<&str>) -> rusqlite::Result<Vec<Msg>> {
    let mut stmt = conn.prepare(
        "SELECT id, COALESCE(sender_team,''), COALESCE(sender_alias,''), COALESCE(recipient_team,''), \
                COALESCE(recipient_alias,''), COALESCE(type,''), COALESCE(state,''), \
                length(CAST(COALESCE(body,'') AS BLOB)), COALESCE(created_at,0) \
         FROM messages WHERE created_at >= ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map(params![since.unwrap_or(0)], |r| {
        Ok(Msg {
            id: r.get(0)?,
            st: r.get(1)?,
            sa: r.get(2)?,
            rt: r.get(3)?,
            ra: r.get(4)?,
            typ: r.get(5)?,
            state: r.get(6)?,
            bytes: r.get(7)?,
            at: r.get(8)?,
        })
    })?;
    let mut v = vec![];
    for m in rows.flatten() {
        if team.map(|t| m.st == t || m.rt == t).unwrap_or(true) {
            v.push(m);
        }
    }
    Ok(v)
}

fn pairs(v: &[(String, i64)], key: &str) -> Value {
    json!(v.iter().map(|(k, c)| json!({ key: k, "count": c })).collect::<Vec<_>>())
}

pub(crate) fn compute(conn: &Connection, now: i64, since_days: Option<i64>, team: Option<&str>) -> rusqlite::Result<Value> {
    let since = since_days.map(|d| now - d * DAY_MS);
    let msgs = load(conn, since, team)?;

    // volume
    let mut sent: BTreeMap<String, i64> = BTreeMap::new();
    let mut recv: BTreeMap<String, i64> = BTreeMap::new();
    for m in &msgs {
        *sent.entry(format!("{}/{}", m.st, m.sa)).or_insert(0) += 1;
        if m.ra != "*" {
            *recv.entry(format!("{}/{}", m.rt, m.ra)).or_insert(0) += 1;
        }
    }
    let mut ids: Vec<&String> = sent.keys().chain(recv.keys()).collect();
    ids.sort();
    ids.dedup();
    let mut per_identity: Vec<Value> = ids
        .iter()
        .map(|id| json!({"id": id, "sent": sent.get(*id).copied().unwrap_or(0), "received": recv.get(*id).copied().unwrap_or(0)}))
        .collect();
    per_identity.sort_by(|a, b| {
        let t = |v: &Value| v["sent"].as_i64().unwrap_or(0) + v["received"].as_i64().unwrap_or(0);
        t(b).cmp(&t(a)).then(a["id"].as_str().cmp(&b["id"].as_str()))
    });

    let mut per_week: BTreeMap<String, i64> = BTreeMap::new();
    for m in &msgs {
        *per_week.entry(week(conn, m.at)).or_insert(0) += 1;
    }

    let by_type = counts(msgs.iter().map(|m| m.typ.clone()));
    let by_state = counts(msgs.iter().map(|m| m.state.clone()));
    let by_kind = counts(msgs.iter().map(|m| kind(m).to_string()));

    let mut sizes: Vec<i64> = msgs.iter().map(|m| m.bytes).collect();
    sizes.sort();

    // send to first receipt. broadcasts count once, at the first reader
    let mut first_read: BTreeMap<i64, i64> = BTreeMap::new();
    {
        let mut stmt = conn.prepare("SELECT message_id, MIN(read_at) FROM receipts GROUP BY message_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)))?;
        for (id, at) in rows.flatten() {
            if let Some(at) = at {
                first_read.insert(id, at);
            }
        }
    }
    let mut lat: Vec<i64> = msgs
        .iter()
        .filter_map(|m| first_read.get(&m.id).map(|r| (r - m.at).max(0)))
        .collect();
    lat.sort();
    let unread_msgs = msgs.len() - lat.len();

    // top talkers by messages sent
    let top: Vec<(String, i64)> = ranked(&sent).into_iter().take(10).collect();

    // messages to recipients nobody registered (direct only: pools and tickets have no peer row)
    let mut ghost: BTreeMap<String, i64> = BTreeMap::new();
    for m in &msgs {
        if kind(m) == "direct" && !peer_exists(conn, &m.rt, &m.ra) {
            *ghost.entry(format!("{}/{}", m.rt, m.ra)).or_insert(0) += 1;
        }
    }
    let ghost_total: i64 = ghost.values().sum();

    // tasks, all time: one row per task_id whose first message is type 'task'
    let (mut t_open, mut t_term, mut t_info) = (0i64, 0i64, 0i64);
    let mut t_states: BTreeMap<String, i64> = BTreeMap::new();
    let mut ages = [0i64; 4];
    {
        let mut stmt = conn.prepare(
            "SELECT lm.state, lm.created_at, fm.sender_team, fm.recipient_team \
             FROM messages fm \
             JOIN (SELECT task_id, MIN(id) fid, MAX(id) lid FROM messages GROUP BY task_id) a ON fm.id=a.fid \
             JOIN messages lm ON lm.id=a.lid \
             WHERE fm.type='task'",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            ))
        })?;
        for (state, at, st, rt) in rows.flatten() {
            if !team.map(|t| st == t || rt == t).unwrap_or(true) {
                continue;
            }
            *t_states.entry(state.clone()).or_insert(0) += 1;
            if hygiene::is_terminal(&state) {
                t_term += 1;
            } else if state == "info" {
                t_info += 1;
            } else {
                t_open += 1;
                let age = (now - at) / DAY_MS;
                ages[if age < 1 { 0 } else if age < 7 { 1 } else if age < 30 { 2 } else { 3 }] += 1;
            }
        }
    }

    // unread backlog per registered peer, as poll would deliver it right now
    let mut backlog: Vec<(String, i64)> = vec![];
    {
        let mut stmt = conn.prepare("SELECT team, alias FROM peers ORDER BY team, alias")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for (t, a) in rows.flatten() {
            if team.map(|x| x != t).unwrap_or(false) {
                continue;
            }
            let n = unread_count(conn, &t, &a);
            if n > 0 {
                backlog.push((format!("{}/{}", t, a), n));
            }
        }
    }
    backlog.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let ts = |m: &BTreeMap<String, i64>| json!(m);
    Ok(json!({
        "ok": true,
        "generated_at": now,
        "since_days": since_days,
        "team": team,
        "messages": {
            "total": msgs.len(),
            "first_at": msgs.first().map(|m| m.at),
            "last_at": msgs.last().map(|m| m.at),
            "first_day": msgs.first().map(|m| day(conn, m.at)),
            "last_day": msgs.last().map(|m| day(conn, m.at)),
        },
        "per_identity": per_identity,
        "per_week": per_week.iter().map(|(w, c)| json!({"week": w, "count": c})).collect::<Vec<_>>(),
        "by_type": ts(&by_type),
        "by_state": ts(&by_state),
        "by_kind": ts(&by_kind),
        "body_bytes": {
            "p50": pct(&sizes, 50.0), "p95": pct(&sizes, 95.0), "max": sizes.last().copied().unwrap_or(0),
        },
        "receipt_latency_ms": {
            "count": lat.len(), "unread_messages": unread_msgs,
            "p50": pct(&lat, 50.0), "p90": pct(&lat, 90.0), "p99": pct(&lat, 99.0),
        },
        "tasks": {
            "scope": "all time",
            "total": t_open + t_term + t_info,
            "open": t_open, "terminal": t_term, "info_only": t_info,
            "by_state": ts(&t_states),
            "open_age_days": {"lt1": ages[0], "d1_7": ages[1], "d7_30": ages[2], "gt30": ages[3]},
        },
        "top_talkers": pairs(&top, "id").as_array().unwrap().iter()
            .map(|v| json!({"id": v["id"], "sent": v["count"]})).collect::<Vec<_>>(),
        "unread_backlog": backlog.iter().map(|(i, n)| json!({"id": i, "unread": n})).collect::<Vec<_>>(),
        "to_unregistered": {
            "messages": ghost_total,
            "recipients": pairs(&ranked(&ghost), "id"),
        },
    }))
}

// ---------------------------------------------------------------- human output
fn table(title: &str, head: &[&str], rows: &[Vec<String>]) {
    println!("\n{}", title);
    if rows.is_empty() {
        println!("  (none)");
        return;
    }
    let cols = head.len();
    let mut w: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(cols) {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<String>| {
        let mut s = String::from(" ");
        for (i, c) in cells.iter().enumerate() {
            let pad = w[i].saturating_sub(c.chars().count());
            if i == 0 {
                s.push_str(&format!(" {}{}", c, " ".repeat(pad)));
            } else {
                s.push_str(&format!("  {}{}", " ".repeat(pad), c));
            }
        }
        println!("{}", s);
    };
    line(head.iter().map(|h| h.to_string()).collect());
    for r in rows {
        line(r.clone());
    }
}

fn map_rows(v: &Value) -> Vec<Vec<String>> {
    let mut rows: Vec<(String, i64)> = v
        .as_object()
        .map(|o| o.iter().map(|(k, c)| (k.clone(), c.as_i64().unwrap_or(0))).collect())
        .unwrap_or_default();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    rows.into_iter().map(|(k, c)| vec![k, c.to_string()]).collect()
}

fn dur(ms: i64) -> String {
    if ms < 1000 {
        format!("{}ms", ms)
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if ms < 3_600_000 {
        format!("{:.1}m", ms as f64 / 60_000.0)
    } else if ms < DAY_MS {
        format!("{:.1}h", ms as f64 / 3_600_000.0)
    } else {
        format!("{:.1}d", ms as f64 / DAY_MS as f64)
    }
}

fn print_human(v: &Value) {
    let scope = match v["since_days"].as_i64() {
        Some(d) => format!("last {} days", d),
        None => "all time".into(),
    };
    let team = v["team"].as_str().map(|t| format!(", team {}", t)).unwrap_or_default();
    println!("agent-bus stats ({}{})", scope, team);
    let m = &v["messages"];
    println!(
        "  {} messages, {} to {}",
        m["total"],
        m["first_day"].as_str().unwrap_or("-"),
        m["last_day"].as_str().unwrap_or("-")
    );

    let n = |x: &Value| x.as_i64().unwrap_or(0).to_string();
    let rows: Vec<Vec<String>> = v["per_identity"].as_array().unwrap().iter().take(15)
        .map(|r| vec![r["id"].as_str().unwrap_or("").to_string(), n(&r["sent"]), n(&r["received"])]).collect();
    table("per identity (top 15 by traffic)", &["identity", "sent", "received"], &rows);

    let rows: Vec<Vec<String>> = v["per_week"].as_array().unwrap().iter().rev().take(12).rev()
        .map(|r| vec![r["week"].as_str().unwrap_or("").to_string(), n(&r["count"])]).collect();
    table("per week (last 12, Monday-based)", &["week", "messages"], &rows);

    table("by kind", &["kind", "messages"], &map_rows(&v["by_kind"]));
    table("by type", &["type", "messages"], &map_rows(&v["by_type"]));
    table("by state", &["state", "messages"], &map_rows(&v["by_state"]));

    let b = &v["body_bytes"];
    table("body size (bytes)", &["p50", "p95", "max"], &[vec![n(&b["p50"]), n(&b["p95"]), n(&b["max"])]]);

    let l = &v["receipt_latency_ms"];
    let d = |x: &Value| dur(x.as_i64().unwrap_or(0));
    table(
        &format!("send to first receipt ({} read, {} never read)", l["count"], l["unread_messages"]),
        &["p50", "p90", "p99"],
        &[vec![d(&l["p50"]), d(&l["p90"]), d(&l["p99"])]],
    );

    let t = &v["tasks"];
    let a = &t["open_age_days"];
    println!("\ntasks (all time): {} total, {} open, {} terminal, {} info only", t["total"], t["open"], t["terminal"], t["info_only"]);
    table("task last state", &["state", "tasks"], &map_rows(&t["by_state"]));
    table(
        "open task age since last activity",
        &["<1d", "1-7d", "7-30d", ">30d"],
        &[vec![n(&a["lt1"]), n(&a["d1_7"]), n(&a["d7_30"]), n(&a["gt30"])]],
    );

    let rows: Vec<Vec<String>> = v["top_talkers"].as_array().unwrap().iter()
        .map(|r| vec![r["id"].as_str().unwrap_or("").to_string(), n(&r["sent"])]).collect();
    table("top talkers", &["identity", "sent"], &rows);

    let rows: Vec<Vec<String>> = v["unread_backlog"].as_array().unwrap().iter().take(15)
        .map(|r| vec![r["id"].as_str().unwrap_or("").to_string(), n(&r["unread"])]).collect();
    table("unread backlog now (top 15)", &["peer", "unread"], &rows);

    let u = &v["to_unregistered"];
    let rows: Vec<Vec<String>> = u["recipients"].as_array().unwrap().iter().take(10)
        .map(|r| vec![r["id"].as_str().unwrap_or("").to_string(), n(&r["count"])]).collect();
    table(&format!("messages to unregistered recipients: {} (top 10)", u["messages"]), &["recipient", "messages"], &rows);
}

pub(crate) fn cli_stats(flags: &HashMap<String, String>) {
    let since = match flags.get("since") {
        None => None,
        Some(s) => match s.parse::<i64>() {
            Ok(d) if d > 0 => Some(d),
            _ => {
                eprintln!("error: --since takes a number of days, got `{}`", s);
                std::process::exit(2);
            }
        },
    };
    let team = flags.get("team").map(|s| s.as_str()).filter(|s| *s != "true");
    // a stats run should not write anything; fall back to the normal open only if that fails
    let conn = Connection::open_with_flags(db_path(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .ok()
        .filter(|c| c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0)).is_ok())
        .unwrap_or_else(open_db);
    let v = match compute(&conn, now_ms(), since, team) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: stats failed: {}", e);
            std::process::exit(1);
        }
    };
    if flags.contains_key("json") {
        println!("{}", v);
    } else {
        print_human(&v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_schema;
    use crate::identity::tool_register;

    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        init_schema(&c).unwrap();
        c
    }

    fn put(c: &Connection, task: &str, from: (&str, &str), to: (&str, &str), typ: &str, state: &str, body: &str, at: i64) -> i64 {
        c.execute(
            "INSERT INTO messages(task_id, sender_team, sender_alias, recipient_team, recipient_alias, type, state, body, created_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![task, from.0, from.1, to.0, to.1, typ, state, body, at],
        ).unwrap();
        c.last_insert_rowid()
    }

    fn read(c: &Connection, id: i64, who: &str, at: i64) {
        c.execute("INSERT INTO receipts(message_id, reader_team, reader_alias, read_at) VALUES(?1,'t',?2,?3)", params![id, who, at]).unwrap();
    }

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn stats_on_a_fixture_db() {
        let c = fixture();
        for (t, a) in [("t", "a"), ("t", "b"), ("u", "z")] {
            tool_register(&c, t, a, &json!({})).unwrap();
        }
        let d = DAY_MS;
        // direct task a -> b, answered done, then a closed one and an old open one
        let m1 = put(&c, "k1", ("t", "a"), ("t", "b"), "task", "submitted", "12345", NOW - 40 * d);
        put(&c, "k1", ("t", "b"), ("t", "a"), "status", "done", "ok", NOW - 40 * d + 5);
        let m3 = put(&c, "k2", ("t", "a"), ("t", "b"), "task", "working", "x", NOW - 3 * d);
        put(&c, "k3", ("t", "a"), ("t", "gone"), "task", "open", "y", NOW - 45 * d);
        // broadcasts, a pool post, a ticket reply, a plain note to a ghost
        let m5 = put(&c, "k4", ("t", "a"), ("t", "*"), "message", "info", "hello all", NOW - d);
        put(&c, "k5", ("u", "z"), ("*", "*"), "message", "info", "global", NOW - d);
        put(&c, "k6", ("repo", "x"), ("repo~x", "sid1"), "message", "info", "pool", NOW - d);
        put(&c, "k7", ("t", "b"), ("t", "a~t-abc"), "message", "info", "ticket", NOW - d);
        put(&c, "k8", ("t", "a"), ("t", "gone"), "message", "info", "note", NOW - 2 * d - 1000);
        read(&c, m1, "b", NOW - 40 * d + 1000);
        read(&c, m3, "b", NOW - 3 * d + 60_000);
        read(&c, m5, "b", NOW - d + 10);

        let v = compute(&c, NOW, None, None).unwrap();
        assert_eq!(v["messages"]["total"], 9);
        assert_eq!(v["by_kind"]["direct"], 5);
        assert_eq!(v["by_kind"]["team_broadcast"], 1);
        assert_eq!(v["by_kind"]["global_broadcast"], 1);
        assert_eq!(v["by_kind"]["pool"], 1);
        assert_eq!(v["by_kind"]["ticket"], 1);
        assert_eq!(v["by_type"]["task"], 3);
        assert_eq!(v["by_state"]["done"], 1);
        assert_eq!(v["body_bytes"]["max"], 9);
        assert_eq!(v["body_bytes"]["p50"], 4);

        // latencies 1000, 60000 and 10 ms
        assert_eq!(v["receipt_latency_ms"]["count"], 3);
        assert_eq!(v["receipt_latency_ms"]["unread_messages"], 6);
        assert_eq!(v["receipt_latency_ms"]["p50"], 1000);
        assert_eq!(v["receipt_latency_ms"]["p99"], 60_000);

        // k1 ended in 'done' (terminal), k2 is open and 3 days old, k3 open and 45 days old
        let t = &v["tasks"];
        assert_eq!(t["total"], 3);
        assert_eq!(t["terminal"], 1);
        assert_eq!(t["open"], 2);
        assert_eq!(t["open_age_days"]["d1_7"], 1);
        assert_eq!(t["open_age_days"]["gt30"], 1);
        assert_eq!(t["by_state"]["done"], 1);

        // only direct sends to peers that are not registered: k3 and k8 to t/gone
        assert_eq!(v["to_unregistered"]["messages"], 2);
        assert_eq!(v["to_unregistered"]["recipients"][0]["id"], "t/gone");
        assert_eq!(v["top_talkers"][0]["id"], "t/a");
        assert_eq!(v["top_talkers"][0]["sent"], 5);
        let a = v["per_identity"].as_array().unwrap().iter().find(|r| r["id"] == "t/a").unwrap();
        assert_eq!((a["sent"].as_i64().unwrap(), a["received"].as_i64().unwrap()), (5, 1));
        assert!(!v["per_week"].as_array().unwrap().is_empty());
        // poll would hand t/b its 2 tasks, the team broadcast and the global one; t/a the reply and the global one
        let bl = |id: &str| v["unread_backlog"].as_array().unwrap().iter().find(|r| r["id"] == id).map(|r| r["unread"].as_i64().unwrap());
        assert_eq!((bl("t/b"), bl("t/a"), bl("u/z")), (Some(4), Some(2), None));

        // --since cuts message volume but not the task picture
        let v = compute(&c, NOW, Some(2), None).unwrap();
        assert_eq!(v["messages"]["total"], 4);
        assert_eq!(v["tasks"]["total"], 3);
        // --team keeps what that team sent or received
        let v = compute(&c, NOW, None, Some("u")).unwrap();
        assert_eq!(v["messages"]["total"], 1);
        assert_eq!(v["tasks"]["total"], 0);
    }

    #[test]
    fn stats_on_an_empty_db_is_all_zero() {
        let c = fixture();
        let v = compute(&c, NOW, None, None).unwrap();
        assert_eq!(v["messages"]["total"], 0);
        assert_eq!(v["body_bytes"]["max"], 0);
        assert_eq!(v["receipt_latency_ms"]["p50"], 0);
        assert_eq!(v["tasks"]["total"], 0);
        assert_eq!(v["to_unregistered"]["messages"], 0);
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let v: Vec<i64> = (1..=100).collect();
        assert_eq!((pct(&v, 50.0), pct(&v, 90.0), pct(&v, 99.0)), (50, 90, 99));
        assert_eq!(pct(&[7], 99.0), 7);
        assert_eq!(pct(&[], 50.0), 0);
    }

    #[test]
    fn json_keys_are_stable() {
        let c = fixture();
        let v = compute(&c, NOW, None, None).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(keys, vec![
            "body_bytes", "by_kind", "by_state", "by_type", "generated_at", "messages", "ok", "per_identity",
            "per_week", "receipt_latency_ms", "since_days", "tasks", "team", "to_unregistered", "top_talkers",
            "unread_backlog",
        ]);
    }
}
