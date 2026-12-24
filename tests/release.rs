// runs the built binary, which lives in target/: exactly the case serve and doorbell refuse
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn scratch(tag: &str) -> PathBuf {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let d = std::env::temp_dir().join(format!("ab-it-{}-{}-{}", tag, std::process::id(), n));
    fs::create_dir_all(&d).unwrap();
    d
}

fn bus(home: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_agent-bus"));
    c.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("AGENT_BUS_HOME", home.join(".agent-bus"));
    for k in ["AGENT_BUS_DB", "AGENT_BUS_TEAM", "AGENT_BUS_ALIAS", "AGENT_BUS_ALLOW_DEV",
              "CLAUDE_CODE_SESSION_ID", "AGENT_BUS_SESSION_ID", "CARGO_HOME"] {
        c.env_remove(k);
    }
    c
}

fn run(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let o = bus(home, cwd, args).stdin(Stdio::null()).output().unwrap();
    o
}

fn repo(home: &Path) -> PathBuf {
    let r = home.join("repo");
    fs::create_dir_all(&r).unwrap();
    fs::write(r.join(".mcp.json"), r#"{"mcpServers":{"agent-bus":{"command":"agent-bus","args":["serve"],
        "env":{"AGENT_BUS_TEAM":"t","AGENT_BUS_ALIAS":"me"}}}}"#).unwrap();
    r
}

#[test]
fn quiet_doctor_drops_peers_active_and_full_doctor_lists_only_waiting_peers() {
    let home = scratch("doctor");
    let r = repo(&home);
    for a in ["me", "idle", "busy"] {
        assert!(run(&home, &r, &["register", "--team", "t", "--as", a]).status.success());
    }
    assert!(run(&home, &r, &["send", "--team", "t", "--as", "me", "--to", "busy", "--body", "hi"]).status.success());
    let db = rusqlite::Connection::open(home.join(".agent-bus").join("bus.db")).unwrap();
    db.execute("UPDATE peers SET last_seen=0 WHERE alias IN ('idle','busy')", []).unwrap();

    let quiet = run(&home, &r, &["doctor", "--quiet"]);
    let text = String::from_utf8_lossy(&quiet.stdout);
    assert!(!text.contains("peers_active"), "{}", text);
    let quiet_json: serde_json::Value =
        serde_json::from_slice(&run(&home, &r, &["doctor", "--quiet", "--json"]).stdout).unwrap();
    assert!(quiet_json["checks"].as_array().unwrap().iter().all(|c| c["check"] != "peers_active"));

    let full: serde_json::Value =
        serde_json::from_slice(&run(&home, &r, &["doctor", "--json"]).stdout).unwrap();
    let checks = full["checks"].as_array().unwrap();
    let pa = checks.iter().find(|c| c["check"] == "peers_active").unwrap();
    assert_eq!(pa["status"], "warn");
    let listed: Vec<&str> = pa["stale_1h"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(listed, vec!["t/busy (1 unread)"]);
    for name in ["procs_dev", "procs_stale", "procs_outdated", "procs_dead", "min_version"] {
        assert!(checks.iter().any(|c| c["check"] == name), "missing {}", name);
    }
    fs::remove_dir_all(home).ok();
}

#[test]
fn serve_and_doorbell_refuse_a_build_dir_binary() {
    let home = scratch("dev");
    let r = repo(&home);

    let o = run(&home, &r, &["serve"]);
    assert_eq!(o.status.code(), Some(2));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("dev_binary") && err.contains("agent-bus help release#dev_binary"), "{}", err);

    let o = run(&home, &r, &["doorbell", "--team", "t", "--as", "me", "--once"]);
    assert_eq!(o.status.code(), Some(2));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.starts_with("BUS: refused"), "{}", out);
    assert!(out.trim_end().ends_with("agent-bus doorbell --team t --as me --once"), "{}", out);
    assert!(!out.contains("/target/"), "{}", out);
    fs::remove_dir_all(home).ok();
}

#[test]
fn serve_runs_with_the_dev_escape_hatch_and_clears_its_proc_row() {
    let home = scratch("serve");
    let r = repo(&home);
    let mut child = bus(&home, &r, &["serve"])
        .env("AGENT_BUS_ALLOW_DEV", "1")
        .env("AGENT_BUS_TEAM", "t")
        .env("AGENT_BUS_ALIAS", "me")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"peers","arguments":{{}}}}}}"#).unwrap();
    }
    // the heartbeat thread writes the row shortly after start, later on a busy machine
    let db = home.join(".agent-bus").join("bus.db");
    let mut seen = 0;
    for _ in 0..1000 {
        if let Ok(c) = rusqlite::Connection::open(&db) {
            seen = c.query_row("SELECT COUNT(*) FROM procs WHERE kind='serve'", [], |r| r.get(0)).unwrap_or(0);
        }
        if seen > 0 { break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(seen, 1);
    drop(child.stdin.take());
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success());
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("serverInfo"), "{}", out);
    assert!(!out.contains("stale_binary"), "{}", out);
    let c = rusqlite::Connection::open(&db).unwrap();
    let left: i64 = c.query_row("SELECT COUNT(*) FROM procs", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0);
    fs::remove_dir_all(home).ok();
}

#[test]
fn doctor_repair_json_keeps_stdout_pure_json() {
    let home = scratch("repair");
    let r = home.join("repo");
    fs::create_dir_all(&r).unwrap();
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&r).status().unwrap().success());
    let o = run(&home, &r, &["doctor", "--team", "t", "--as", "me", "--repair", "--json"]);
    let out = String::from_utf8_lossy(&o.stdout);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{}: {}", e, out));
    assert!(v["checks"].is_array());
    assert!(r.join(".mcp.json").exists());
    let excl = fs::read_to_string(r.join(".git").join("info").join("exclude")).unwrap();
    assert!(excl.contains(".mcp.json"));
    // the repaired config names the installed binary, never this build dir
    let mcp = fs::read_to_string(r.join(".mcp.json")).unwrap();
    assert!(!mcp.contains("/target/"), "{}", mcp);
    fs::remove_dir_all(home).ok();
}

// the desktop app never restarts its extension, so serve has to follow an update by itself
#[test]
fn a_desktop_server_moves_to_a_new_binary_and_keeps_its_client() {
    use std::io::{BufRead, BufReader};
    let home = scratch("update");
    let exe = home.join("agent-bus");
    let install = |broken: bool| {
        let new = home.join("agent-bus.new");
        if broken {
            fs::write(&new, "#!/bin/sh\nexit 1\n").unwrap();
            Command::new("chmod").args(["+x", new.to_str().unwrap()]).status().unwrap();
        } else {
            fs::copy(env!("CARGO_BIN_EXE_agent-bus"), &new).unwrap();
        }
        fs::rename(&new, &exe).unwrap();
    };
    install(false);
    let mut child = Command::new(&exe).arg("serve").current_dir(&home)
        .env("HOME", &home).env("AGENT_BUS_HOME", home.join(".agent-bus")).env("AGENT_BUS_CLIENT", "desktop")
        .env("AGENT_BUS_TEAM", "home").env("AGENT_BUS_ALIAS", "desktop").env_remove("AGENT_BUS_DB")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut to = child.stdin.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<serde_json::Value>();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || for l in BufReader::new(out).lines().map_while(Result::ok) {
        if tx.send(serde_json::from_str(&l).unwrap()).is_err() { break; }
    });
    let mut ask = |line: &str| { writeln!(to, "{}", line).unwrap(); to.flush().unwrap(); };
    let next = |secs| rx.recv_timeout(std::time::Duration::from_secs(secs));

    ask(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
    assert_eq!(next(10).unwrap()["result"]["capabilities"]["tools"]["listChanged"], true);
    ask(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

    install(true);
    assert!(next(5).is_err(), "a binary that doesn't start must not take over");
    ask(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    assert_eq!(next(10).unwrap()["id"], 2);

    install(false);
    assert_eq!(next(15).unwrap()["method"], "notifications/tools/list_changed");
    ask(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"peers","arguments":{}}}"#);
    let r = next(10).unwrap();
    assert_eq!(r["id"], 3);
    assert!(!r.to_string().contains("stale_binary"), "{}", r);
    drop(ask);
    drop(to);
    assert!(child.wait().unwrap().success());
    fs::remove_dir_all(home).ok();
}
