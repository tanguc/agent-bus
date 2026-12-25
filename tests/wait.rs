// agent-bus wait as Claude Code runs it: a hook process with the hook JSON on stdin
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_agent-bus");

struct Bus {
    home: PathBuf,
}

impl Bus {
    fn new() -> Bus {
        // the counter keeps parallel tests apart: macos clock reads are only microsecond precise
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let home = std::env::temp_dir().join(format!("ab-wait-{}-{}-{}", std::process::id(), n, rand()));
        std::fs::create_dir_all(&home).unwrap();
        Bus { home }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        // tests run inside a claude session; none of its identity may leak in
        for k in ["CLAUDE_CODE_SESSION_ID", "AGENT_BUS_SESSION_ID", "AGENT_BUS_TEAM", "AGENT_BUS_ALIAS", "CLAUDE_PID"] {
            c.env_remove(k);
        }
        c.env("AGENT_BUS_HOME", &self.home).env("AGENT_BUS_ALLOW_DEV", "1").current_dir(&self.home);
        c
    }

    fn run(&self, args: &[&str]) {
        let out = self.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&out.stderr));
    }

    fn send(&self, body: &str) {
        self.run(&["send", "--team", "acme", "--as", "peer", "--to", "acme/api", "--body", body]);
    }

    // a waiter for acme/api inside the Claude process `claude`
    fn wait(&self, claude: u32, sid: &str, event: &str, source: &str) -> Child {
        let mut c = self.cmd()
            .args(["wait", "--team", "acme", "--as", "api"])
            .env("CLAUDE_PID", claude.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = format!(r#"{{"session_id":"{}","hook_event_name":"{}","source":"{}"}}"#, sid, event, source);
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        c
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.home).ok();
    }
}

fn rand() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

// exit code and stderr, or None if still running after `secs`
fn settle(c: &mut Child, secs: u64) -> Option<(i32, String)> {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if let Some(st) = c.try_wait().unwrap() {
            let mut err = String::new();
            use std::io::Read;
            c.stderr.take().unwrap().read_to_string(&mut err).unwrap();
            return Some((st.code().unwrap_or(-1), err));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn kill(mut c: Child) {
    let _ = c.kill();
    let _ = c.wait();
}

// a stand-in for the Claude Code process: alive until killed
fn fake_claude() -> Child {
    Command::new("sleep").arg("120").spawn().unwrap()
}

fn setup() -> Bus {
    let bus = Bus::new();
    bus.run(&["register", "--team", "acme", "--as", "api"]);
    bus.run(&["register", "--team", "acme", "--as", "peer"]);
    bus
}

#[test]
fn rings_on_new_mail_and_not_again_for_ignored_mail() {
    let bus = setup();
    let claude = fake_claude();
    let pid = claude.id();

    let mut w = bus.wait(pid, "s1", "SessionStart", "startup");
    { let r = settle(&mut w, 3); assert!(r.is_none(), "nothing unread, keeps waiting: {:?}", r); }
    bus.send("hello");
    let (code, err) = settle(&mut w, 6).expect("rings on new mail");
    assert_eq!(code, 2);
    assert!(err.contains("BUS: new mail for acme/api (1 external)"), "{}", err);

    // the turn ends without a poll: the next Stop waiter must not ring for the same mail
    let mut w = bus.wait(pid, "s1", "Stop", "");
    { let r = settle(&mut w, 4); assert!(r.is_none(), "ignored mail does not ring twice: {:?}", r); }
    bus.send("again");
    let (code, err) = settle(&mut w, 6).expect("rings on newer mail");
    assert_eq!(code, 2);
    assert!(err.contains("2 external"), "{}", err);

    // after a poll nothing is unread and the waiter waits
    bus.run(&["poll", "--team", "acme", "--as", "api"]);
    let mut w = bus.wait(pid, "s1", "Stop", "");
    { let r = settle(&mut w, 3); assert!(r.is_none(), "kept waiting: {:?}", r); }
    kill(w);
    kill(claude);
}

#[test]
fn mail_wakes_the_waiter_within_a_second() {
    let bus = setup();
    let claude = fake_claude();
    let mut w = bus.wait(claude.id(), "s1", "Stop", "");
    { let r = settle(&mut w, 1); assert!(r.is_none(), "nothing unread, keeps waiting: {:?}", r); }
    let start = Instant::now();
    bus.send("hello");
    let (code, took, _) = ended_within(&mut w, start, Duration::from_secs(5)).expect("rings on new mail");
    assert_eq!(code, 2);
    // the send itself is a process start and a db write; the old 2s tick took up to 2s
    assert!(took < Duration::from_secs(1), "mail to wake took {:?}", took);
    kill(claude);
}

// exit status and how long after `start` the waiter ended, polled every 5ms
fn ended_within(c: &mut Child, start: Instant, max: Duration) -> Option<(i32, Duration, String)> {
    while start.elapsed() < max {
        if let Some(st) = c.try_wait().unwrap() {
            let took = start.elapsed();
            let mut err = String::new();
            use std::io::Read;
            c.stderr.take().unwrap().read_to_string(&mut err).unwrap();
            return Some((st.code().unwrap_or(-1), took, err));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

#[test]
fn pool_mail_wakes_the_waiter_within_a_second() {
    let bus = setup();
    for sid in ["s1", "s2"] {
        let out = bus.cmd().args(["pool", "join", "--team", "acme", "--as", "api"])
            .env("AGENT_BUS_SESSION_ID", sid).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let claude = fake_claude();
    let mut w = bus.wait(claude.id(), "s1", "Stop", "");
    { let r = settle(&mut w, 1); assert!(r.is_none(), "nothing unread, keeps waiting: {:?}", r); }
    let start = Instant::now();
    let out = bus.cmd().args(["send", "--team", "acme", "--as", "api", "--to", "pool:*", "--body", "hi"])
        .env("AGENT_BUS_SESSION_ID", "s2").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (code, took, err) = ended_within(&mut w, start, Duration::from_secs(5)).expect("rings on pool mail");
    assert_eq!(code, 2);
    assert!(err.contains("1 in the pool"), "{}", err);
    assert!(took < Duration::from_secs(1), "pool mail to wake took {:?}", took);
    kill(claude);
}

#[test]
fn startup_and_resume_backlog_wake_the_new_session() {
    let bus = setup();
    bus.send("left over while offline");
    for (sid, source) in [("s1", "startup"), ("s2", "resume")] {
        let claude = fake_claude();
        let mut w = bus.wait(claude.id(), sid, "SessionStart", source);
        let (code, err) = settle(&mut w, 4).expect("a new window rings for mail waiting since before it opened");
        assert_eq!(code, 2, "{}", source);
        assert!(err.contains("1 external"), "{}", err);
        // the same Claude process does not ring twice for mail it was already woken for
        let mut again = bus.wait(claude.id(), sid, "Stop", "");
        { let r = settle(&mut again, 2); assert!(r.is_none(), "no second ring for the same mail: {:?}", r); }
        kill(again);
        kill(claude);
    }
}

#[test]
fn newer_waiter_supersedes_older_and_dead_claude_ends_it() {
    let bus = setup();
    let claude = fake_claude();
    let pid = claude.id();

    let mut a = bus.wait(pid, "s1", "SessionStart", "startup");
    assert!(settle(&mut a, 1).is_none());
    // /clear: same Claude process, new session id
    let mut b = bus.wait(pid, "s2", "SessionStart", "clear");
    let (code, err) = settle(&mut a, 5).expect("older waiter steps aside");
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{}", err);
    assert!(settle(&mut b, 1).is_none());

    kill(claude);
    let (code, _) = settle(&mut b, 5).expect("waiter ends with its Claude process");
    assert_eq!(code, 0);
}

#[test]
fn no_identity_exits_quietly() {
    let bus = Bus::new();
    let mut c = bus.cmd().args(["wait"]).stdin(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let (code, err) = settle(&mut c, 5).expect("exits");
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{}", err);
}

// what the hook after a step prints for the agent, "" when it has nothing to say
fn step(bus: &Bus, claude: u32, input: &str) -> String {
    let mut c = bus.cmd().args(["wait", "--busy", "--team", "acme", "--as", "api"])
        .env("CLAUDE_PID", claude.to_string())
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into()
}

const STEP: &str = r#"{"session_id":"s1","hook_event_name":"PostToolBatch"}"#;

#[test]
fn a_working_session_hears_about_mail_after_its_step() {
    let bus = setup();
    let claude = fake_claude();
    let pid = claude.id();
    let mut w = bus.wait(pid, "s1", "Stop", "");
    assert!(settle(&mut w, 1).is_none());
    assert_eq!(step(&bus, pid, STEP), "", "no mail, nothing to say");

    // the waiter leaves the turn alone, the step tells the agent, once
    bus.send("the tv is down");
    { let r = settle(&mut w, 2); assert!(r.is_none(), "no wake queued behind the turn: {:?}", r); }
    assert_eq!(step(&bus, pid, r#"{"session_id":"s1","agent_id":"a1"}"#), "", "not for a subagent");
    let said = step(&bus, pid, STEP);
    assert!(said.contains(r#""hookEventName":"PostToolBatch""#) && said.contains("from acme/peer: the tv is down"), "{}", said);
    assert_eq!(step(&bus, pid, STEP), "");
    bus.send("still down");
    assert!(step(&bus, pid, STEP).contains("2 external"));

    // ignored until the end of the turn: the next waiter rings
    let mut end = bus.wait(pid, "s1", "Stop", "");
    let (code, err) = settle(&mut end, 5).expect("rings for what the turn left unread");
    assert_eq!(code, 2, "{}", err);
    assert_eq!(settle(&mut w, 5).expect("the older waiter steps aside").0, 0);
    // that wake opened the next turn, its first steps lead to the poll
    assert_eq!(step(&bus, pid, STEP), "");
    kill(claude);
}
