// wakes a chat of the Claude desktop app on new mail. nothing in the app can do that, so
// a watcher types one fixed line into the chat through macOS accessibility.
// serve (desktop.rs) hands a conversation a one-time code, Claude writes it in its answer,
// and the watcher links the mailbox to the chat whose page shows it.
// codes are written by serve, links.json by the watcher only. see docs/desktop.md

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use crate::db::{bus_home, now_ms, short_id};

// never the content of a message: whoever can write to the bus would speak as the user
const LINE: &str = "check your mailbox (automatic: new mail arrived)";
const CODE_TTL_MS: i64 = 30 * 60_000;
const GAP_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const PER_HOUR: usize = 10;
const NOTIFY_AFTER_MS: i64 = 20_000;

fn dir() -> PathBuf { bus_home().join("chat-wake") }
fn codes_dir() -> PathBuf { dir().join("codes") }
fn links_path() -> PathBuf { dir().join("links.json") }

fn links() -> HashMap<String, String> {
    fs::read_to_string(links_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn code_line(code: &str) -> String { format!("[bus-link {}]", code) }

// code -> mailbox, without the expired ones
fn codes() -> HashMap<String, String> {
    let mut out = HashMap::new();
    for e in fs::read_dir(codes_dir()).into_iter().flatten().flatten() {
        let v: Value = fs::read_to_string(e.path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
        if now_ms() - v["at"].as_i64().unwrap_or(0) > CODE_TTL_MS {
            let _ = fs::remove_file(e.path());
        } else if let Some(m) = v["mailbox"].as_str() {
            out.insert(e.file_name().to_string_lossy().into_owned(), m.to_string());
        }
    }
    out
}

// what a conversation has to write so its chat can be found, None when it is linked
// already or no watcher runs. `again` links a mailbox that moved to another chat
pub(crate) fn offer(team: &str, alias: &str, again: bool) -> Option<String> {
    if !running() { return None; }
    let mailbox = format!("{}/{}", team, alias);
    if !again && links().contains_key(&mailbox) { return None; }
    let code = match codes().into_iter().find(|(_, m)| *m == mailbox) {
        Some((c, _)) => c,
        None => {
            let c = format!("{}{}", short_id(), short_id()).replace(|ch: char| !ch.is_ascii_alphanumeric(), "");
            fs::create_dir_all(codes_dir()).ok()?;
            fs::write(codes_dir().join(&c), json!({"mailbox": mailbox, "at": now_ms()}).to_string()).ok()?;
            c
        }
    };
    Some(format!("put this on a line of its own in your answer, so new mail can wake this conversation: {}", code_line(&code)))
}

#[derive(Default)]
struct Chat {
    // highest message id the chat was woken for, or the user notified about
    woken: i64,
    notified: i64,
    since: i64,
    sent: Vec<i64>,
}

#[derive(Debug, PartialEq)]
enum Step { Nothing, Wait, Try }

impl Chat {
    // `top` is the newest unread message, 0 when there is none. one wake per batch of
    // mail: a chat that didn't poll isn't asked again until something new arrives
    fn step(&mut self, top: i64, now: i64) -> Step {
        if top <= self.woken { self.since = 0; return Step::Nothing; }
        if self.since == 0 { self.since = now; }
        self.sent.retain(|t| now - t < HOUR_MS);
        let recent = self.sent.last().map(|t| now - t < GAP_MS).unwrap_or(false);
        if recent || self.sent.len() >= PER_HOUR { Step::Wait } else { Step::Try }
    }

    fn done(&mut self, top: i64, now: i64) {
        self.woken = top;
        self.since = 0;
        self.sent.push(now);
    }

    // the user hears about mail that stays undelivered, once per batch
    fn should_notify(&mut self, top: i64, now: i64) -> bool {
        if self.since == 0 || top <= self.notified || now - self.since < NOTIFY_AFTER_MS { return false; }
        self.notified = top;
        true
    }
}

fn chat_id(url: &str) -> Option<&str> {
    let id = url.strip_prefix("https://claude.ai/chat/")?.split(['?', '#', '/']).next()?;
    if id.is_empty() { None } else { Some(id) }
}

#[cfg(not(target_os = "macos"))]
mod os {
    pub(super) fn running() -> bool { false }
    pub(super) fn cli(_: &str, _: bool) {
        eprintln!("error: chat-wake drives the Claude desktop app on macOS only");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use crate::ax::{self, Element};
    use crate::{mailbox, release};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    fn nap(ms: u64) { std::thread::sleep(Duration::from_millis(ms)); }

    // held for the life of the watcher; the file also carries its pid
    fn lock() -> Option<fs::File> {
        fs::create_dir_all(dir()).ok()?;
        let f = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(dir().join("lock")).ok()?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 { Some(f) } else { None }
    }

    pub(super) fn running() -> bool {
        dir().join("lock").exists() && lock().is_none()
    }

    fn apps() -> Vec<i32> {
        let out = Command::new("/bin/ps").args(["-axo", "pid=,comm="]).output().map(|o| o.stdout).unwrap_or_default();
        String::from_utf8_lossy(&out).lines()
            .filter(|l| l.ends_with("/Claude.app/Contents/MacOS/Claude"))
            .filter_map(|l| l.split_whitespace().next()?.parse().ok())
            .collect()
    }

    fn find(e: &Element, depth: u32, into_pages: bool, want: &dyn Fn(&str, &Element) -> bool, out: &mut Vec<Element>) {
        if depth > 80 { return; }
        for c in e.children() {
            let role = c.text("AXRole");
            let hit = want(&role, &c);
            if into_pages || role != "AXWebArea" { find(&c, depth + 1, into_pages, want, out); }
            if hit { out.push(c); }
        }
    }

    fn all(e: &Element, want: &dyn Fn(&str, &Element) -> bool) -> Vec<Element> {
        let mut out = vec![];
        find(e, 0, true, want, &mut out);
        out
    }

    struct Page { pid: i32, app: Element, page: Element, id: String }

    // the chats on screen, one per app window. a page that isn't shown isn't in the tree
    fn pages(pids: &[i32]) -> Vec<Page> {
        let mut out = vec![];
        for pid in pids {
            let Some(app) = Element::app(*pid) else { continue };
            app.set_flag("AXManualAccessibility", true);
            let mut areas = vec![];
            find(&app, 0, false, &|role, _| role == "AXWebArea", &mut areas);
            for page in areas {
                let url = page.text("AXURL");
                if let (Some(id), Some(app)) = (chat_id(&url), Element::app(*pid)) {
                    out.push(Page { pid: *pid, app, page, id: id.to_string() });
                }
            }
        }
        out
    }

    fn release_apps(pids: &[i32]) {
        for pid in pids {
            if let Some(a) = Element::app(*pid) { a.set_flag("AXManualAccessibility", false); }
        }
    }

    impl Page {
        // busy and ready are read from the English labels; in another language the send
        // button isn't found and nothing is sent
        fn button(&self, prefix: &str) -> bool {
            !all(&self.page, &|role, e| {
                if role != "AXButton" { return false; }
                let d = e.text("AXDescription");
                let l = if d.is_empty() { e.text("AXTitle") } else { d };
                l.to_lowercase().starts_with(prefix)
            }).is_empty()
        }

        fn shows(&self, needle: &str) -> bool {
            !all(&self.page, &|role, e| role == "AXStaticText" && e.text("AXValue").contains(needle)).is_empty()
        }

        fn wake(&self, line: &str) -> Result<(), &'static str> {
            if self.button("stop") { return Err("claude is busy in that chat"); }
            let boxes = all(&self.page, &|role, e| role == "AXTextArea" && e.text("AXDescription").to_lowercase().contains("prompt"));
            let [input] = boxes.as_slice() else { return Err("the message box was not found") };
            let value = || input.text("AXValue").trim().to_string();
            if !value().is_empty() { return Err("there is a draft in the message box"); }
            // the user may be typing somewhere else in the app, in an artifact for example
            if self.app.flag("AXFrontmost") && !input.flag("AXFocused") {
                let typing = self.app.child("AXFocusedUIElement")
                    .map(|e| ["AXTextArea", "AXTextField", "AXComboBox"].contains(&e.text("AXRole").as_str())).unwrap_or(false);
                if typing { return Err("you are typing elsewhere in the app"); }
            }
            input.set_text("AXValue", line);
            nap(500);
            input.set_flag("AXFocused", true);
            nap(300);
            // Return goes out only while the box holds exactly our line
            if value() == line && input.flag("AXFocused") && self.button("send") && !self.button("stop") {
                ax::press_return(self.pid);
                for _ in 0..12 {
                    nap(250);
                    if value() != line { return Ok(()); }
                }
            }
            if value() == line { input.set_text("AXValue", ""); }
            Err("the app did not take the line")
        }
    }

    fn notify(title: &str, body: &str) {
        // text goes in as arguments, never as script
        let _ = Command::new("/usr/bin/osascript")
            .args(["-e", "on run a", "-e", "display notification (item 2 of a) with title (item 1 of a)", "-e", "end run", title, body])
            .stdout(Stdio::null()).stderr(Stdio::null()).status();
    }

    // tests send a harmless line to a real chat
    fn line() -> String {
        std::env::var("AGENT_BUS_CHAT_WAKE_LINE").ok()
            .filter(|_| std::env::var("AGENT_BUS_ALLOW_DEV").map(|v| v == "1").unwrap_or(false))
            .unwrap_or_else(|| LINE.into())
    }

    fn say(s: &str) { eprintln!("{} {}", now_ms() / 1000, s); }

    fn link_shown_codes(pages: &[Page]) {
        for (code, mailbox) in codes() {
            if let Some(p) = pages.iter().find(|p| p.shows(&code_line(&code))) {
                let mut l = links();
                l.insert(mailbox.clone(), p.id.clone());
                if crate::identity::write_json_atomic(&links_path(), &json!(l)).is_ok() {
                    let _ = fs::remove_file(codes_dir().join(&code));
                    say(&format!("linked {} to chat {}", mailbox, p.id));
                }
            }
        }
    }

    fn run() {
        // `status` takes the lock for an instant to see if it is free
        let mut got = lock();
        for _ in 0..5 { if got.is_some() { break; } nap(100); got = lock(); }
        let Some(mut held) = got else { eprintln!("error: chat-wake is running already"); std::process::exit(1) };
        use std::io::Write;
        let _ = held.set_len(0);
        let _ = write!(held, "{}", std::process::id());
        if !ax::trusted() { eprintln!("error: no accessibility permission"); std::process::exit(1); }
        let conn = crate::db::open_db();
        let exe = std::env::current_exe().unwrap_or_else(|_| release::installed_exe().into());
        let start = release::stamp(&exe);
        let mut chats: HashMap<String, Chat> = HashMap::new();
        let mut opened: Vec<i32> = vec![];
        let mut last_reason = String::new();
        say("watching");
        loop {
            // a new binary takes over in place, which keeps the permission of this process
            let now_exe = release::stamp(&exe);
            if start.is_some() && now_exe.is_some() && now_exe != start {
                release_apps(&opened);
                say("new binary, starting it");
                drop(held);
                let e = Command::new(&exe).args(["chat-wake", "run"]).exec();
                say(&format!("could not start it: {}", e));
                return;
            }
            let now = now_ms();
            let mut todo = vec![];
            for (mailbox, chat) in links() {
                let Some((t, a)) = mailbox.split_once('/') else { continue };
                let top = if mailbox::unread_count(&conn, t, a) == 0 { 0 } else {
                    mailbox::unread_messages(&conn, t, a).unwrap_or_default().iter().filter_map(|m| m["id"].as_i64()).max().unwrap_or(0)
                };
                let c = chats.entry(mailbox.clone()).or_default();
                match c.step(top, now) {
                    Step::Nothing => {}
                    s => todo.push((mailbox.clone(), chat, top, s == Step::Try)),
                }
            }
            let waiting = !codes().is_empty();
            if todo.is_empty() && !waiting {
                if !opened.is_empty() { release_apps(&opened); opened.clear(); }
                nap(2000);
                continue;
            }
            let first_look = opened.is_empty();
            opened = apps();
            let mut shown = pages(&opened);
            if first_look && shown.is_empty() { nap(1500); shown = pages(&opened); }
            if waiting { link_shown_codes(&shown); }
            for (mailbox, chat, top, may_send) in todo {
                let c = chats.get_mut(&mailbox).unwrap();
                let r = if !may_send { Err("woken too often, waiting") }
                    else if let Some(p) = shown.iter().find(|p| p.id == chat) { p.wake(&line()) }
                    else { Err("that chat is not open on screen") };
                match r {
                    Ok(()) => { c.done(top, now_ms()); last_reason.clear(); say(&format!("woke {}", mailbox)); }
                    Err(why) => {
                        let reason = format!("{}: {}", mailbox, why);
                        if reason != last_reason { say(&reason); last_reason = reason; }
                        if c.should_notify(top, now_ms()) {
                            notify(&format!("New mail for {}", mailbox), &format!("Not delivered yet: {}.", why));
                        }
                    }
                }
            }
            nap(4000);
        }
    }

    fn permission_hint() {
        eprintln!("error: macOS has not given this terminal accessibility permission");
        eprintln!("       turn it on in System Settings > Privacy & Security > Accessibility, then run it again");
        std::process::exit(1);
    }

    fn stop() -> bool {
        if !running() { return false; }
        // only the lock holder's pid is in the file, and the lock is held
        let pid = fs::read_to_string(dir().join("lock")).ok().and_then(|s| s.trim().parse::<i32>().ok()).unwrap_or(0);
        if pid > 1 { unsafe { libc::kill(pid, libc::SIGTERM) }; }
        for _ in 0..30 { if !running() { break; } nap(100); }
        release_apps(&apps());
        !running()
    }

    pub(super) fn cli(action: &str, as_json: bool) {
        match action {
            "run" => return run(),
            "on" => {
                if !ax::trusted() { permission_hint(); }
                if !running() {
                    let _ = fs::create_dir_all(dir());
                    let log = fs::File::create(dir().join("log")).expect("chat-wake log");
                    let mut cmd = Command::new(std::env::current_exe().unwrap_or_else(|_| release::installed_exe().into()));
                    cmd.args(["chat-wake", "run"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).current_dir("/");
                    // outlive the terminal tab
                    unsafe { cmd.pre_exec(|| { libc::setsid(); Ok(()) }) };
                    if let Err(e) = cmd.spawn() { eprintln!("error: could not start the watcher: {}", e); std::process::exit(1); }
                    for _ in 0..30 { if running() { break; } nap(100); }
                }
            }
            "off" => { stop(); }
            "status" => {}
            other => { eprintln!("error: unknown action `{}` (on, off or status)", other); std::process::exit(2); }
        }
        let (on, l) = (running(), links());
        if as_json { println!("{}", json!({"running": on, "permission": ax::trusted(), "links": l})); return; }
        println!("chat-wake {}", if on { "on: new mail wakes the linked chats while they are open on screen" } else { "off: run 'agent-bus chat-wake on'; needed again after a restart of the Mac" });
        let mut names: Vec<_> = l.keys().collect();
        names.sort();
        for n in names { println!("  {}", n); }
        if l.is_empty() { println!("  no chat linked yet: say \"check your mailbox\" in a chat that joined the bus"); }
        println!("log: {}", dir().join("log").display());
        if action == "on" && !on { std::process::exit(1); }
    }
}

pub(crate) fn running() -> bool { os::running() }

pub(crate) fn cli_chat_wake(flags: &HashMap<String, String>, pos: &[String]) {
    os::cli(pos.first().map(|s| s.as_str()).unwrap_or("status"), flags.contains_key("json"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_wake_per_batch_of_mail() {
        let mut c = Chat::default();
        assert_eq!(c.step(0, 1_000), Step::Nothing);
        assert_eq!(c.step(7, 1_000), Step::Try);
        c.done(7, 1_000);
        assert_eq!(c.step(7, 500_000), Step::Nothing);
        assert_eq!(c.step(8, 2_000), Step::Wait);
        assert_eq!(c.step(8, 1_000 + GAP_MS), Step::Try);
    }

    #[test]
    fn two_agents_answering_each_other_run_into_the_hourly_limit() {
        let mut c = Chat::default();
        let mut now = 0;
        for id in 1..=PER_HOUR as i64 {
            assert_eq!(c.step(id, now), Step::Try, "{}", id);
            c.done(id, now);
            now += GAP_MS;
        }
        assert_eq!(c.step(99, now), Step::Wait);
        assert_eq!(c.step(99, HOUR_MS), Step::Try);
    }

    #[test]
    fn the_user_is_told_once_when_mail_cannot_be_delivered() {
        let mut c = Chat::default();
        c.step(5, 1_000);
        assert!(!c.should_notify(5, 2_000));
        assert!(c.should_notify(5, 1_000 + NOTIFY_AFTER_MS));
        assert!(!c.should_notify(5, 900_000));
        assert!(c.should_notify(6, 900_000));
    }

    #[test]
    fn only_chat_pages_have_an_id() {
        assert_eq!(chat_id("https://claude.ai/chat/ab-12?x=1"), Some("ab-12"));
        for u in ["https://claude.ai/new", "https://claude.ai/chat/", "https://evil.test/chat/ab", "https://claude.ai.evil.test/chat/ab"] {
            assert_eq!(chat_id(u), None, "{}", u);
        }
    }
}
