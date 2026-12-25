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
const LINE: &str = "check your mailbox (automatic: new mail arrived, this answers no question)";
// for an answer the user approved on the Mac (approve.rs): the only one that goes out while
// a question is open
const LINE_ANSWER: &str = "check your mailbox (automatic: the user's answer arrived)";
// sends a folder that was added. the app attaches it to the next message only
const LINE_FOLDER: &str = "I share this folder with you (automatic: what to do with it comes by mail)";
pub(crate) const BOX_OPEN: &str = "the Claude app shows a box there that waits for a click on Allow or Cancel";
const REFUSED: &str = "you did not allow the folder there: remove it from the message box, then mail gets through again";
// what became of a folder after Open. the texts go into the approvals table
pub(crate) const ASKED: &str = "the app asked the user";
pub(crate) const ATTACHED: &str = "waits in the message box";
// the app gives up on the message after 90 s, and a later Allow doesn't send it any more
const SLOW_CLICK_MS: i64 = 85_000;
const REFUSED_MS: i64 = 30 * 60_000;
const CODE_TTL_MS: i64 = 30 * 60_000;
const GAP_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const PER_HOUR: usize = 10;
// nobody at the Mac: from then on the watcher may change what is on screen
const AWAY_MS: i64 = 3 * 60_000;
// a woken chat that didn't read its mail is asked again after these pauses. a usage limit
// or a lost connection can last for hours
const AGAIN_MIN: [i64; 5] = [10, 30, 60, 120, 240];
const STUCK_AFTER: usize = 3;

// app versions the whole cycle (find, type, Return, answer) was tested with by hand. add
// one after the steps in docs/operations.md. this covers the app's side only: the page
// comes from claude.ai and can change under the same version, so the watcher also checks
// the page itself, see `inspect`
const TESTED: &[&str] = &["19.56994.1"];
const RECHECK_MS: i64 = 24 * HOUR_MS;

// what this Mac knows about an app version
const WORKS: &str = "works";
const LOOKS_FINE: &str = "looks fine";
const CHANGED: &str = "changed";

// rows are only ever added: a page that still has the old texts stays readable.
// message box, stop and send labels of claude.ai in every language it ships, taken from
// the app's own translations. a label that changed isn't found, and nothing is sent
const LABELS: &[(&str, &str, &[&str])] = &[
    ("Write your prompt to Claude", "Stop response", &["Send message"]),
    ("Prompt an Claude schreiben", "Antwort stoppen", &["Nachricht senden"]),
    ("Escribe tu mensaje para Claude", "Detener respuesta", &["Enviar mensaje"]),
    ("Escriba su consulta para Claude", "Detener respuesta", &["Enviar mensaje"]),
    ("Écrivez votre requête à Claude", "Arrêter la réponse", &["Envoyer le message", "Envoyer un message"]),
    ("Claude को अपना प्रॉम्प्ट लिखें", "जवाब को रोकें", &["संदेश भेजें", "मैसेज भेजें"]),
    ("Tulis prompt Anda ke Claude", "Hentikan respons", &["Kirim pesan"]),
    ("Scrivi il tuo prompt per Claude", "Interrompi la risposta", &["Invia messaggio"]),
    ("Claude へのプロンプトを入力してください", "応答を停止", &["メッセージを送信"]),
    ("Claude에게 프롬프트를 입력하세요.", "응답 중지", &["메시지 보내기"]),
    ("Escreva as instruções para o Claude", "Interromper resposta", &["Enviar mensagem"]),
];

// "Add folder" in the menu next to the message box, in the same languages
const ADD_FOLDER: &[&str] = &[
    "Add folder", "Ordner hinzufügen", "Agregar carpeta", "Añadir carpeta", "Ajouter un dossier", "फ़ोल्डर जोड़ें",
    "Tambahkan folder", "Aggiungi cartella", "フォルダを追加", "폴더 추가", "Adicionar pasta",
];

fn ours(text: &str) -> bool { [LINE, LINE_ANSWER, LINE_FOLDER].contains(&text) }
fn is_box(l: &str) -> bool { LABELS.iter().any(|(b, _, _)| *b == l) }
fn is_stop(l: &str) -> bool { LABELS.iter().any(|(_, s, _)| *s == l) }
fn is_send(l: &str) -> bool { LABELS.iter().any(|(_, _, s)| s.contains(&l)) }
const NOTIFY_AFTER_MS: i64 = 20_000;

fn dir() -> PathBuf { bus_home().join("chat-wake") }
fn codes_dir() -> PathBuf { dir().join("codes") }
fn state_path() -> PathBuf { dir().join("state") }
fn versions_path() -> PathBuf { dir().join("versions.json") }
fn links_path() -> PathBuf { dir().join("links.json") }

// whether the user has not been told about this mail yet, also by a watcher before this one
fn news(mailbox: &str, top: i64) -> bool {
    let p = dir().join("told.json");
    let mut told: HashMap<String, i64> = fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    if told.insert(mailbox.into(), top) == Some(top) { return false; }
    let _ = crate::identity::write_json_atomic(&p, &json!(told));
    true
}

fn links() -> HashMap<String, String> {
    fs::read_to_string(links_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn versions() -> serde_json::Map<String, Value> {
    fs::read_to_string(versions_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn due(seen: &serde_json::Map<String, Value>, version: &str, now: i64) -> bool {
    // a false alarm, such as a chat without a message box, shouldn't last all day
    seen.get(version).map(|v| {
        now - v["at"].as_i64().unwrap_or(0) > if v["result"] == CHANGED { HOUR_MS } else { RECHECK_MS }
    }).unwrap_or(true)
}

// true when this is news: the version was fine or unknown and now isn't. a look at the
// page never takes back a wake that worked, only the date
fn record(seen: &mut serde_json::Map<String, Value>, version: &str, result: &str, now: i64) -> bool {
    let before = seen.get(version).and_then(|v| v["result"].as_str()).unwrap_or("").to_string();
    let keep = result == LOOKS_FINE && before == WORKS;
    seen.insert(version.into(), json!({"result": if keep { WORKS } else { result }, "at": now}));
    result == CHANGED && before != CHANGED
}

fn describe(version: &str, result: Option<&str>) -> String {
    let known = if TESTED.contains(&version) { "tested" } else { "not in the tested list" };
    let here = match result {
        Some(WORKS) => "has woken a chat on this Mac",
        Some(LOOKS_FINE) => "the page looks as expected",
        Some(CHANGED) => "the page has changed, chats can't be woken: update agent-bus",
        _ => "not checked yet, open a chat",
    };
    format!("Claude {}: {}, {}", version, known, here)
}

fn code_line(code: &str) -> String { format!("[bus-link {}]", code) }

pub(crate) fn save_code(code: &str, mailbox: &str, text: &str) -> std::io::Result<()> {
    fs::create_dir_all(codes_dir())?;
    fs::write(codes_dir().join(code), json!({"mailbox": mailbox, "at": now_ms(), "text": text}).to_string())
}

fn drop_codes(mailbox: &str) {
    for (c, (m, _)) in codes() { if m == mailbox { let _ = fs::remove_file(codes_dir().join(c)); } }
}

// the user pasted a line with this code, so it is on the chat's page already (pair.rs)
pub(crate) fn expect(mailbox: &str, code: &str) {
    if cfg!(test) { return; }
    drop_codes(mailbox);
    let _ = save_code(code, mailbox, code);
}

// a mailbox the watcher knows belongs to a chat of the desktop app
pub(crate) fn is_chat(mailbox: &str) -> bool {
    links().contains_key(mailbox) || codes().values().any(|(m, _)| m == mailbox)
}

// why mail to a chat would wait, in words for the agent. None when it will be woken
pub(crate) fn problem(chat: Option<&str>) -> Option<String> {
    if !ready() {
        return Some("nothing wakes desktop chats right now: ask the user to run `agent-bus chat-wake on` (macOS), or to say \"check your mailbox\" in the chat".into());
    }
    match chat {
        // a pending code means the watcher is about to find the chat
        Some(c) if !links().contains_key(c) && !codes().values().any(|(m, _)| m == c) => Some("that chat can't be woken yet: ask the user to say \"check your mailbox\" there".into()),
        _ => None,
    }
}

// code -> mailbox and the text to look for, without the expired ones
fn codes() -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    for e in fs::read_dir(codes_dir()).into_iter().flatten().flatten() {
        let v: Value = fs::read_to_string(e.path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
        if now_ms() - v["at"].as_i64().unwrap_or(0) > CODE_TTL_MS {
            let _ = fs::remove_file(e.path());
        } else if let Some(m) = v["mailbox"].as_str() {
            let code = e.file_name().to_string_lossy().into_owned();
            let text = v["text"].as_str().map(String::from).unwrap_or_else(|| code_line(&code));
            out.insert(code, (m.to_string(), text));
        }
    }
    out
}

// what a conversation has to write so its chat can be found, None when it is linked
// already or no watcher runs. `again` links a mailbox that moved to another chat
pub(crate) fn offer(team: &str, alias: &str, again: bool) -> Option<String> {
    if !ready() { return None; }
    let mailbox = format!("{}/{}", team, alias);
    if !again && links().contains_key(&mailbox) { return None; }
    let text = match codes().into_values().find(|(m, _)| *m == mailbox) {
        Some((_, t)) => t,
        None => {
            let c = format!("{}{}", short_id(), short_id()).replace(|ch: char| !ch.is_ascii_alphanumeric(), "");
            save_code(&c, &mailbox, &code_line(&c)).ok()?;
            code_line(&c)
        }
    };
    Some(format!("put this on a line of its own in your answer, so new mail can wake this conversation: {}", text))
}

#[cfg(target_os = "macos")]
const HOLD_MS: i64 = 60_000;
#[cfg(target_os = "macos")]
const REST_MS: i64 = 30_000;
// a hidden page can show an answer in progress long after it ended
#[cfg(target_os = "macos")]
const OLD_ANSWER_MS: i64 = 5 * 60_000;

#[derive(Default)]
struct Chat {
    // highest message id the chat was woken for, or the user notified about
    woken: i64,
    notified: i64,
    since: i64,
    sent: Vec<i64>,
    // when the chat was last woken, and how often for `woken`
    at: i64,
    tries: usize,
    // no try before this time, and why the last one failed
    held: i64,
    why: &'static str,
    consent: Consent,
}

// the box "Allow Claude to access this folder?" of one chat. Cancel leaves the folder and our
// line in the message box, and sending again would open the box again, so a no has to be kept
#[derive(Default)]
struct Consent { since: i64, again: bool, refused: i64, chip: bool }

#[derive(Debug, PartialEq)]
enum Consented { Open, No, StillNo, Free }

impl Consent {
    // `left`: our line is still in the message box, `chip`: a folder we added is too
    fn look(&mut self, open: bool, left: bool, chip: bool, now: i64) -> Consented {
        if open {
            if self.since == 0 { self.since = now; }
            return Consented::Open;
        }
        if self.refused > 0 {
            if if self.chip { chip } else { now - self.refused < REFUSED_MS } { return Consented::StillNo; }
            *self = Consent::default();
        }
        let since = std::mem::take(&mut self.since);
        if !left { self.again = false; }
        if since == 0 || !left { return Consented::Free; }
        // it may have been a late Allow. if not, the box comes once more
        if now - since >= SLOW_CLICK_MS && !self.again { self.again = true; return Consented::Free; }
        *self = Consent { refused: now, chip, ..Default::default() };
        Consented::No
    }
}

#[derive(Debug, PartialEq)]
enum Step { Nothing, Wait, Try }

impl Chat {
    // `top` is the newest unread message, 0 when there is none. one wake per batch of
    // mail, and a few more, further and further apart, while it stays unread
    fn step(&mut self, top: i64, now: i64) -> Step {
        if top == 0 || top < self.woken { self.since = 0; return Step::Nothing; }
        if top == self.woken {
            self.since = 0;
            let again = AGAIN_MIN.get(self.tries.saturating_sub(1)).map(|m| now - self.at >= m * 60_000).unwrap_or(false);
            return if again { Step::Try } else { Step::Nothing };
        }
        if self.since == 0 { self.since = now; }
        self.sent.retain(|t| now - t < HOUR_MS);
        let recent = self.sent.last().map(|t| now - t < GAP_MS).unwrap_or(false);
        if recent || self.sent.len() >= PER_HOUR { Step::Wait } else { Step::Try }
    }

    fn done(&mut self, top: i64, now: i64) {
        self.tries = if top == self.woken { self.tries + 1 } else { 1 };
        self.woken = top;
        self.since = 0;
        self.at = now;
        self.sent.push(now);
    }

    // the user hears about mail that stays undelivered, once per batch
    fn should_notify(&mut self, top: i64, now: i64) -> bool {
        if self.since == 0 || top <= self.notified || now - self.since < NOTIFY_AFTER_MS { return false; }
        self.notified = top;
        true
    }
}

// pid and bundle path of the processes that look like the Claude app, from a list of
// "pid executable". a copy under another name, "Claude Work.app", keeps accounts apart in the
// Dock. helpers have their own executable name
#[cfg(any(target_os = "macos", test))]
fn claude_apps(list: &str) -> Vec<(i32, String)> {
    list.lines().filter_map(|l| {
        let (pid, exe) = l.trim().split_once(' ')?;
        let bundle = exe.trim().strip_suffix("/Contents/MacOS/Claude")?;
        let name = bundle.rsplit('/').next()?.strip_suffix(".app")?;
        if name != "Claude" && !name.starts_with("Claude ") { return None; }
        Some((pid.parse().ok()?, bundle.to_string()))
    }).collect()
}

// whether an app has our extension running, from a list of "pid ppid command". two apps can
// be open on one account, and only one of them has it
#[cfg(any(target_os = "macos", test))]
pub(crate) fn has_server(list: &str, app: i32) -> bool {
    let rows: HashMap<i32, (i32, bool)> = list.lines().filter_map(|l| {
        let mut w = l.split_whitespace();
        let (pid, ppid) = (w.next()?.parse().ok()?, w.next()?.parse().ok()?);
        Some((pid, (ppid, l.trim_end().ends_with("/agent-bus serve"))))
    }).collect();
    rows.iter().filter(|(_, (_, ours))| *ours).any(|(pid, _)| {
        let mut at = *pid;
        for _ in 0..8 {
            let Some((up, _)) = rows.get(&at) else { return false };
            if *up == app { return true; }
            at = *up;
        }
        false
    })
}

// from the list of `pmset -g assertions`
#[cfg(any(target_os = "macos", test))]
fn keeps_display_on(list: &str) -> bool {
    list.lines().any(|l| l.trim_start().starts_with("pid ") && !l.contains("(caffeinate)")
        && (l.contains("PreventUserIdleDisplaySleep") || l.contains("NoDisplaySleepAssertion")))
}

// whether the watcher may open another chat in a window. never under the eyes of somebody
// who is at the Mac, and only on a page whose drafts and answers show (see LIVE_OPTION)
#[cfg(any(target_os = "macos", test))]
fn may_switch(away: bool, in_view: bool, live: bool) -> bool { away || (live && !in_view) }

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
pub(crate) mod os {
    use super::*;
    use crate::ax::{self, Element};
    use crate::{mailbox, release};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::time::Duration;

    const BUNDLE_ID: &str = "com.anthropic.claudefordesktop";
    const NO_BOX: &str = "the message box was not found";
    const OUT_OF_VIEW: &str = "its window is hidden but the app is in front";
    const NO_SERVER: &str = "the Claude app that shows this chat runs without the agent-bus extension. open the app you installed it in, or install it in this one";
    const NOT_OPEN: &str = "another chat is open, it will be opened once the Mac has not been used for 3 minutes";
    const NO_LINK: &str = "that chat is not in the sidebar of an open Claude app: open the app, or pin the chat";
    const BUSY: &str = "claude is busy in that chat";
    const DRAFT: &str = "there is a draft in the message box";
    const ASKING: &str = "Claude asked you a question there. answer it, the mail comes after that";
    const BUSY_OTHER: &str = "claude is busy in the chat that is open";
    const STILL_HIDDEN: &str = "its window could not be brought up";
    const DID_NOT_OPEN: &str = "the chat did not open from the sidebar";
    const NOT_TAKEN: &str = "the app did not take the line";
    const PANEL: &str = "open-panel";
    const PATH_WINDOW: &str = "GoToWindow";
    const LEFT_FRONT: &str = "another app came to the front while the folder was being chosen";
    const NO_PERMISSION: &str = "waiting for accessibility permission";

    pub(crate) fn nap(ms: u64) { std::thread::sleep(Duration::from_millis(ms)); }

    // held for the life of the watcher; the file also carries its pid
    fn lock() -> Option<fs::File> {
        fs::create_dir_all(dir()).ok()?;
        let f = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(dir().join("lock")).ok()?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 { Some(f) } else { None }
    }

    pub(crate) fn running() -> bool {
        dir().join("lock").exists() && lock().is_none()
    }

    // the version is read once per process: an update replaces the app on disk while the
    // old one keeps running
    fn version_of(pid: i32, seen: &mut HashMap<i32, String>) -> String {
        seen.entry(pid).or_insert_with(|| {
            let run = |bin: &str, args: &[&str]| Command::new(bin).args(args).output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            let exe = run("/bin/ps", &["-o", "comm=", "-p", &pid.to_string()]);
            let info = exe.replace("/MacOS/Claude", "/Info");
            let v = run("/usr/bin/defaults", &["read", &info, "CFBundleShortVersionString"]);
            if v.is_empty() { "unknown".into() } else { v }
        }).clone()
    }

    fn save_version(version: &str, result: &str) -> bool {
        let mut seen = versions();
        let news = record(&mut seen, version, result, now_ms());
        let _ = crate::identity::write_json_atomic(&versions_path(), &Value::Object(seen));
        news
    }

    // looks at the open chats without typing. Some only when a chat page is on screen
    fn inspect(pages: &[Page], pid: i32) -> Option<&'static str> {
        let p = pages.iter().find(|p| p.pid == pid && !p.id.is_empty())?;
        if p.input().is_ok() { return Some(LOOKS_FINE); }
        // a page that is still loading has no box either
        nap(4000);
        Some(if p.input().is_ok() { LOOKS_FINE } else { CHANGED })
    }

    fn check_versions(due_pids: &[(i32, String)]) {
        let pids: Vec<i32> = due_pids.iter().map(|(p, _)| *p).collect();
        let shown = first_pages(&pids);
        for (pid, v) in due_pids {
            let Some(r) = inspect(&shown, *pid) else { continue };
            say(&format!("claude {}: {}", v, r));
            if save_version(v, r) {
                notify("agent-bus can't wake Claude chats", &format!("The chat page changed (Claude {}). Say \"check your mailbox\" by hand and update agent-bus.", v));
            }
        }
    }

    fn apps() -> Vec<i32> {
        named_apps().into_iter().map(|(pid, _)| pid).collect()
    }

    // pid and name, such as "Claude" or "Claude Work"
    fn named_apps() -> Vec<(i32, String)> {
        bundles().into_iter().map(|(pid, bundle)| {
            let name = bundle.rsplit('/').next().unwrap_or("").trim_end_matches(".app").to_string();
            (pid, name)
        }).collect()
    }

    // pid and bundle path
    pub(crate) fn bundles() -> Vec<(i32, String)> {
        // the bundle id is read once per process
        static KNOWN: Mutex<Option<HashMap<(i32, String), bool>>> = Mutex::new(None);
        let out = Command::new("/bin/ps").args(["-axww", "-o", "pid=,comm="]).output().map(|o| o.stdout).unwrap_or_default();
        let found = claude_apps(&String::from_utf8_lossy(&out));
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        let known = known.get_or_insert_with(HashMap::new);
        known.retain(|k, _| found.contains(k));
        found.into_iter().filter(|k| *known.entry(k.clone()).or_insert_with(|| {
            let out = Command::new("/usr/bin/defaults").args(["read", &format!("{}/Contents/Info", k.1), "CFBundleIdentifier"]).output();
            out.map(|o| String::from_utf8_lossy(&o.stdout).trim() == BUNDLE_ID).unwrap_or(false)
        })).collect()
    }

    // never looks inside a page it comes across: a chat holds its artifact as a page of its
    // own, which can have thousands of elements and look like anything, a message box too
    fn find(e: &Element, depth: u32, want: &dyn Fn(&str, &Element) -> bool, out: &mut Vec<Element>) {
        if depth > 80 { return; }
        for c in e.children() {
            let role = c.text("AXRole");
            let hit = want(&role, &c);
            if role != "AXWebArea" { find(&c, depth + 1, want, out); }
            if hit { out.push(c); }
        }
    }

    pub(crate) fn all(e: &Element, want: &dyn Fn(&str, &Element) -> bool) -> Vec<Element> {
        let mut out = vec![];
        find(e, 0, want, &mut out);
        out
    }

    // `id` is empty for a page that is no chat, such as the one to start a new chat
    pub(crate) struct Page { pid: i32, app: Element, pub(crate) page: Element, id: String }

    // Chromium stops updating a page nobody can see, and accessibility keeps showing how it
    // was: a new draft or an answer in progress would be missed. an app started with this option keeps such pages going
    const LIVE_OPTION: &str = "--disable-backgrounding-occluded-windows";

    fn stays_live(pid: i32) -> bool {
        Command::new("/bin/ps").args(["-ww", "-o", "args=", "-p", &pid.to_string()]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(LIVE_OPTION)).unwrap_or(false)
    }

    // the claude.ai pages on screen, one per app window. a page that isn't shown isn't in the tree
    pub(crate) fn pages(pids: &[i32]) -> Vec<Page> {
        let mut out = vec![];
        for pid in pids {
            let Some(app) = Element::app(*pid) else { continue };
            app.set_flag("AXManualAccessibility", true);
            let mut areas = vec![];
            find(&app, 0, &|role, _| role == "AXWebArea", &mut areas);
            // a window on another desktop (Space) is missing from the children of the app, but
            // the app still names it as its main window
            if areas.is_empty() {
                for w in ["AXMainWindow", "AXFocusedWindow"].iter().filter_map(|k| app.child(k)) {
                    find(&w, 0, &|role, _| role == "AXWebArea", &mut areas);
                    if !areas.is_empty() { break; }
                }
            }
            for page in areas {
                let url = page.text("AXURL");
                if !url.starts_with("https://claude.ai/") { continue; }
                if let Some(app) = Element::app(*pid) {
                    out.push(Page { pid: *pid, app, page, id: chat_id(&url).unwrap_or("").to_string() });
                }
            }
        }
        out
    }

    // the app builds its tree on demand: right away for a window in view, after some
    // seconds for one on another desktop
    pub(crate) fn first_pages(pids: &[i32]) -> Vec<Page> {
        let mut out = pages(pids);
        for _ in 0..12 {
            if pids.iter().all(|pid| out.iter().any(|p| p.pid == *pid)) { break; }
            nap(500);
            out = pages(pids);
        }
        out
    }

    pub(crate) fn release_apps(pids: &[i32]) {
        for pid in pids {
            if let Some(a) = Element::app(*pid) { a.set_flag("AXManualAccessibility", false); }
        }
    }

    impl Page {
        fn button(&self, is: fn(&str) -> bool) -> bool {
            !all(&self.page, &|role, e| {
                if role != "AXButton" { return false; }
                let d = e.text("AXDescription");
                let l = if d.is_empty() { e.text("AXTitle") } else { d };
                is(l.trim())
            }).is_empty()
        }

        fn input(&self) -> Result<Element, &'static str> {
            let mut b = all(&self.page, &|role, e| role == "AXTextArea" && is_box(e.text("AXDescription").trim()));
            if b.len() == 1 { Ok(b.remove(0)) } else { Err(NO_BOX) }
        }

        fn shows(&self, needle: &str) -> bool {
            !all(&self.page, &|role, e| role == "AXStaticText" && e.text("AXValue").contains(needle)).is_empty()
        }

        // in the sidebar
        fn link_to(&self, chat: &str) -> Option<Element> {
            all(&self.page, &|role, e| role == "AXLink" && chat_id(&e.text("AXURL")) == Some(chat)).into_iter().next()
        }

        fn has_draft(&self) -> bool {
            !all(&self.page, &|role, e| ["AXTextArea", "AXTextField"].contains(&role) && !e.text("AXValue").trim().is_empty()).is_empty()
        }

        // a card with a question for the user takes whatever is sent in the chat as the
        // answer. the classes are the same in every language. one that was answered stays on
        // the page for a while, with nothing left to choose or to fill in
        fn asking(&self) -> bool {
            let has = |e: &Element, class: &str| e.classes().iter().any(|c| c == class);
            all(&self.page, &|role, e| role == "AXGroup" && has(e, "cds-question")).iter().any(|card| {
                let lists = all(card, &|_, e| has(e, "cds-question-list"));
                lists.iter().any(|l| !all(l, &|role, e| {
                    ["AXRadioButton", "AXCheckBox", "AXButton"].contains(&role) && e.flag("AXEnabled")
                }).is_empty()) || !all(card, &|role, e| {
                    role == "AXTextArea" && has(e, "cds-question-field") && e.can_set("AXValue")
                }).is_empty()
            })
        }

        fn usable(&self) -> bool { self.page.in_view() || stays_live(self.pid) }

        // in front of everything, also from another desktop or the Dock
        fn bring_up(&self) -> bool {
            if let Some(w) = self.page.child("AXWindow") {
                if w.flag("AXMinimized") { w.set_flag("AXMinimized", false); }
                w.perform("AXRaise");
            }
            self.app.set_flag("AXFrontmost", true);
            for _ in 0..10 {
                nap(500);
                // the page needs a moment to catch up with what happened while it was hidden
                if self.page.in_view() { nap(1500); return true; }
            }
            false
        }

        // a window nobody can see. its page shows the state it was hidden in, but still takes
        // text and Return. nobody can have started a draft since; an answer may have ended.
        // whether the line went out doesn't show, only that the mail gets read, so there is no
        // second try before AGAIN_MIN
        fn wake_unseen(&self, line: &str, waited: i64, answer: bool) -> Result<(), &'static str> {
            // typed into from another desktop, or about to be looked at
            if self.app.flag("AXFrontmost") { return Err(OUT_OF_VIEW); }
            if self.panel().is_some() { return Err(BOX_OPEN); }
            if !answer && self.asking() { return Err(ASKING); }
            if self.button(is_stop) && waited < OLD_ANSWER_MS { return Err(BUSY); }
            let input = self.input()?;
            let value = input.text("AXValue");
            if !value.trim().is_empty() && value.trim() != line && !ours(value.trim()) { return Err(DRAFT); }
            input.set_text("AXValue", line);
            nap(1000);
            input.set_flag("AXFocused", true);
            nap(500);
            ax::press_return(self.pid);
            Ok(())
        }

        fn wake(&self, line: &str, waited: i64, answer: bool) -> Result<(), &'static str> {
            if !self.usable() { return self.wake_unseen(line, waited, answer); }
            if !answer && self.asking() { return Err(ASKING); }
            if self.panel().is_some() { return Err(BOX_OPEN); }
            if self.button(is_stop) { return Err(BUSY); }
            let input = self.input()?;
            let value = || input.text("AXValue").trim().to_string();
            // our own line may be left from a try that failed
            if !value().is_empty() && value() != line && !ours(&value()) { return Err(DRAFT); }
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
            if value() == line && input.flag("AXFocused") && self.button(is_send) && !self.button(is_stop) && (answer || !self.asking()) {
                ax::press_return(self.pid);
                for _ in 0..12 {
                    nap(250);
                    if value() != line { return Ok(()); }
                }
                // a folder in the message: the app asks the user first and sends it after the yes
                if self.panel().is_some() { return Err(BOX_OPEN); }
            }
            // it may be in the box without showing, so take it out in that case too
            if value().is_empty() || value() == line { input.set_text("AXValue", ""); }
            Err(NOT_TAKEN)
        }
    }

    // adds a folder to a chat with the clicks the user would make: +, Add folder, the path,
    // Open. the user said yes to the agent that asked (share_folder in approve.rs). the window of macOS
    // takes the path only from the keyboard, so the app has to be in front for some seconds.
    // ASKED when the app then asks the user to allow it. that box is for the user alone: it is
    // the one step no agent can take, so it stays in front and nothing here clicks it
    fn add_folder(shown: &[Page], chat: &str, folder: &str, resting: &dyn Fn(i32) -> bool) -> Result<Option<&'static str>, &'static str> {
        let before = Element::front_app();
        // the user agreed to it just now and expects the window to change
        let r = reach(shown, chat, true, resting).and_then(|p| {
            let r = p.choose_folder(folder);
            // a box that was there before is not ours to close
            if r.is_err() && r != Err(BOX_OPEN) { p.close_panel(); }
            r.map(|_| p.send_folder())
        });
        if let Some(b) = before.filter(|_| r != Ok(Some(ASKED))) { b.set_flag("AXFrontmost", true); }
        r
    }

    fn until<T>(ms: u64, f: impl Fn() -> Option<T>) -> Option<T> {
        (0..ms / 200).find_map(|_| { let r = f(); if r.is_none() { nap(200); } r })
    }

    impl Page {
        fn panel(&self) -> Option<Element> {
            self.page.child("AXWindow")?.children().into_iter().find(|e| e.text("AXRole") == "AXSheet")
        }

        fn focused_window(&self) -> String {
            self.app.child("AXFocusedWindow").map(|w| w.text("AXIdentifier")).unwrap_or_default()
        }

        // a key goes out only while that window of this app would get it
        fn key(&self, window: &str, key: u16, cmd_shift: bool) -> Result<(), &'static str> {
            if !self.app.flag("AXFrontmost") || self.focused_window() != window { return Err(LEFT_FRONT); }
            ax::press_in_front(key, cmd_shift);
            Ok(())
        }

        // the first menu button after the message box, whatever it is called
        fn plus(&self) -> Option<Element> {
            let mut after = false;
            all(&self.page, &|role, e| role == "AXPopUpButton" || (role == "AXTextArea" && is_box(e.text("AXDescription").trim())))
                .into_iter().find(|e| {
                    if e.text("AXRole") == "AXTextArea" { after = true; return false; }
                    after
                })
        }

        fn choose_folder(&self, folder: &str) -> Result<(), &'static str> {
            self.show_folder(folder)?.perform("AXPress");
            until(15_000, || self.panel().is_none().then_some(())).ok_or("the folder window did not close")?;
            // next to the message box, until the next message goes out
            let name = folder.rsplit('/').next().unwrap_or("");
            until(8000, || self.shows(name).then_some(())).ok_or("the chat does not show the folder")
        }

        // everything up to the last click: the window shows the folder, this is its Open button
        fn show_folder(&self, folder: &str) -> Result<Element, &'static str> {
            if self.panel().is_some() { return Err(BOX_OPEN); }
            if let Some(w) = self.page.child("AXWindow") { w.perform("AXRaise"); }
            self.app.set_flag("AXFrontmost", true);
            until(8000, || self.app.flag("AXFrontmost").then_some(())).ok_or(STILL_HIDDEN)?;
            let plus = self.plus().ok_or("the + button next to the message box was not found")?;
            plus.perform("AXPress");
            let item = until(8000, || all(&self.page, &|role, e| role == "AXMenuItem" && ADD_FOLDER.contains(&e.text("AXTitle").trim())).into_iter().next());
            let Some(item) = item else {
                plus.perform("AXPress");
                return Err("the menu of that chat has no \"Add folder\"");
            };
            item.perform("AXPress");
            until(15_000, || (self.focused_window() == PANEL).then_some(())).ok_or("the window to choose a folder did not open")?;
            nap(500);
            self.key(PANEL, ax::KEY_G, true)?;
            let field = until(8000, || self.app.child("AXFocusedUIElement").filter(|e| e.text("AXIdentifier") == "PathTextField"))
                .ok_or("the folder window did not take the path")?;
            field.set_text("AXValue", folder);
            nap(700);
            if field.text("AXValue") != folder { return Err("the folder window did not take the path"); }
            self.key(PATH_WINDOW, ax::KEY_RETURN, false)?;
            // Open takes the folder the window shows, or a row somebody clicked in it
            let name = folder.rsplit('/').next().unwrap_or("");
            until(8000, || {
                if self.focused_window() != PANEL { return None; }
                let panel = self.panel()?;
                let at = all(&panel, &|role, e| role == "AXPopUpButton" && e.text("AXIdentifier") == "where popup").into_iter().next()?;
                let rows = all(&panel, &|role, e| role == "AXRow" && e.flag("AXSelected") && !e.child("AXParent").map(|p| p.text("AXDescription") == "sidebar").unwrap_or(false));
                if at.text("AXValue") != name || !rows.is_empty() { return None; }
                all(&panel, &|role, e| role == "AXButton" && e.text("AXIdentifier") == "OKButton" && e.flag("AXEnabled")).into_iter().next()
            }).ok_or("the folder window did not show that folder")
        }

        // for Consent: the box is open, our line is in the message box, one of these folders is
        fn consent(&self, folders: &[String]) -> (bool, bool, bool) {
            let left = self.input().map(|i| ours(i.text("AXValue").trim())).unwrap_or(false);
            // "Remove <name>" in every language
            let chip = folders.iter().filter_map(|f| f.rsplit('/').next()).any(|name| {
                !all(&self.page, &|role, e| role == "AXButton" && [e.text("AXTitle"), e.text("AXDescription")].iter()
                    .any(|t| t.contains(name) && t.trim() != name)).is_empty()
            });
            (self.panel().is_some(), left, chip)
        }

        fn clear_line(&self) {
            if let Ok(i) = self.input() { if ours(i.text("AXValue").trim()) { i.set_text("AXValue", ""); } }
        }

        // with a draft or an answer in progress the folder stays attached and goes out with
        // the next message
        fn send_folder(&self) -> Option<&'static str> {
            let Ok(input) = self.input() else { return Some(ATTACHED) };
            if self.button(is_stop) || self.asking() || !input.text("AXValue").trim().is_empty() { return Some(ATTACHED); }
            input.set_text("AXValue", LINE_FOLDER);
            nap(500);
            input.set_flag("AXFocused", true);
            nap(300);
            if input.text("AXValue").trim() == LINE_FOLDER && input.flag("AXFocused") && self.button(is_send) {
                ax::press_return(self.pid);
                let sent = until(10_000, || {
                    if self.panel().is_some() { return Some(Some(ASKED)); }
                    input.text("AXValue").trim().is_empty().then_some(None)
                });
                if let Some(s) = sent { return s; }
            }
            self.clear_line();
            Some(ATTACHED)
        }

        fn close_panel(&self) {
            for _ in 0..3 {
                let Some(p) = self.panel() else { return };
                let _ = self.key(PATH_WINDOW, ax::KEY_ESCAPE, false);
                nap(500);
                if let Some(b) = all(&p, &|role, e| role == "AXButton" && e.text("AXIdentifier") == "CancelButton").into_iter().next() { b.perform("AXPress"); }
                nap(700);
            }
        }
    }

    #[cfg(test)]
    mod page_tests {
        use super::*;

        // a Claude app with a chat open. nothing is added, the window is cancelled:
        // AX_PID=<pid> FOLDER=<path> cargo test -- --ignored the_folder_window
        #[test]
        #[ignore]
        fn the_folder_window_shows_the_folder() {
            let pid: i32 = std::env::var("AX_PID").unwrap().parse().unwrap();
            let before = Element::front_app();
            let p = first_pages(&[pid]).into_iter().find(|p| !p.id.is_empty()).unwrap();
            let r = p.show_folder(&std::env::var("FOLDER").unwrap()).map(|b| b.text("AXTitle"));
            p.close_panel();
            if let Some(b) = before { b.set_flag("AXFrontmost", true); }
            assert!(p.panel().is_none());
            assert!(r.is_ok(), "{:?}", r);
        }

        // needs a browser window with the page and the accessibility permission:
        // AX_PID=<pid> cargo test -- --ignored an_open_question
        #[test]
        #[ignore]
        fn an_open_question_is_seen_on_a_real_page() {
            let pid: i32 = std::env::var("AX_PID").unwrap().parse().unwrap();
            let app = Element::app(pid).unwrap();
            let web = all(&app, &|role, _| role == "AXWebArea").remove(0);
            let on = |id: &str| {
                let page = all(&web, &|_, e| e.text("AXDOMIdentifier") == id).remove(0);
                Page { pid, app: Element::app(pid).unwrap(), page, id: String::new() }.asking()
            };
            let seen: Vec<(&str, bool)> = ["choices", "checks", "text", "answered", "none"].iter().map(|id| (*id, on(id))).collect();
            assert_eq!(seen, [("choices", true), ("checks", true), ("text", true), ("answered", false), ("none", false)]);
        }
    }

    fn away() -> bool {
        let mut limit = AWAY_MS;
        if cfg!(debug_assertions) {
            if let Some(ms) = std::env::var("AGENT_BUS_CHAT_WAKE_AWAY_MS").ok().and_then(|v| v.parse().ok()) { limit = ms; }
        }
        ax::idle_ms() >= limit
    }

    // a film or a call keeps the display on without anybody touching the Mac. caffeinate
    // does too, but nobody looks at that
    fn screen_in_use() -> bool {
        let out = Command::new("/usr/bin/pmset").args(["-g", "assertions"]).output().map(|o| o.stdout).unwrap_or_default();
        keeps_display_on(&String::from_utf8_lossy(&out))
    }

    pub(crate) fn processes() -> String {
        let out = Command::new("/bin/ps").args(["-axww", "-o", "pid=,ppid=,command="]).output().map(|o| o.stdout).unwrap_or_default();
        String::from_utf8_lossy(&out).into_owned()
    }

    // the page of a chat, ready to type into: opens the chat from the sidebar and brings its
    // window up where that disturbs nobody. `resting` says the app was not woken just now
    fn reach(shown: &[Page], chat: &str, away: bool, resting: &dyn Fn(i32) -> bool) -> Result<Page, &'static str> {
        let list = processes();
        // Claude can't read its mail in an app without our server
        let (able, others): (Vec<&Page>, Vec<&Page>) = shown.iter().partition(|p| has_server(&list, p.pid));
        let open = able.iter().copied().find(|p| p.id == chat);
        let Some(from) = open.or_else(|| able.iter().copied().find(|p| p.link_to(chat).is_some())) else {
            return Err(if others.iter().any(|p| p.id == chat || p.link_to(chat).is_some()) { NO_SERVER } else { NO_LINK });
        };
        let pid = from.pid;
        if open.is_none() && !may_switch(away, from.page.in_view(), stays_live(pid)) { return Err(NOT_OPEN); }
        if open.is_none() && !resting(pid) { return Err(BUSY_OTHER); }
        if open.is_some() {
            // a wake in a window that shows can be checked, so prefer that. one that stays
            // hidden, as on a locked screen, works too
            if away && !from.usable() && !screen_in_use() { from.bring_up(); }
            return pages(&[pid]).into_iter().find(|p| p.id == chat).ok_or(NO_LINK);
        }
        if !from.usable() {
            if screen_in_use() { return Err("its window is hidden, and a film or a call has the screen"); }
            if !from.bring_up() { return Err(STILL_HIDDEN); }
        }
        let now = |want: &dyn Fn(&Page) -> bool| pages(&[pid]).into_iter().find(|p| want(p));
        // look again: a hidden page showed an old state
        let (p, link) = now(&|p| p.link_to(chat).is_some()).and_then(|p| p.link_to(chat).map(|l| (p, l))).ok_or(NO_LINK)?;
        if p.button(is_stop) { return Err(BUSY_OTHER); }
        if p.has_draft() { return Err("there is a draft in the chat that is open"); }
        link.perform("AXPress");
        for _ in 0..30 {
            nap(500);
            if let Some(p) = now(&|p| p.id == chat && p.input().is_ok()) {
                // the end of the conversation loads after the message box
                nap(1500);
                say(&format!("opened chat {}", chat));
                return Ok(p);
            }
        }
        Err(DID_NOT_OPEN)
    }

    fn notify(title: &str, body: &str) {
        // text goes in as arguments, never as script
        let _ = Command::new("/usr/bin/osascript")
            .args(["-e", "on run a", "-e", "display notification (item 2 of a) with title (item 1 of a)", "-e", "end run", title, body])
            .stdout(Stdio::null()).stderr(Stdio::null()).status();
    }

    // debug builds can send a harmless line to a real chat. a release build can't: it holds
    // the accessibility permission, and the line must not be anybody else's choice
    fn line(answer: bool) -> String {
        if cfg!(debug_assertions) {
            if let Ok(l) = std::env::var("AGENT_BUS_CHAT_WAKE_LINE") { return l; }
        }
        if answer { LINE_ANSWER } else { LINE }.into()
    }

    fn set_state(s: &str) { let _ = fs::write(state_path(), s); }

    const AGENT: &str = "io.github.tanguc.agent-bus.chat-wake";

    fn agent_path() -> PathBuf {
        crate::db::home_dir().join("Library/LaunchAgents").join(format!("{}.plist", AGENT))
    }

    fn launchctl(args: &[&str]) -> bool {
        Command::new("/bin/launchctl").args(args).stdout(Stdio::null()).stderr(Stdio::null())
            .status().map(|s| s.success()).unwrap_or(false)
    }

    fn domain() -> String { format!("gui/{}", unsafe { libc::getuid() }) }

    // macOS ties the permission to the signature. an ad hoc one changes with every build,
    // and the permission would be gone after each update
    fn stable_signature(exe: &std::path::Path) -> bool {
        let out = Command::new("/usr/bin/codesign").args(["-d", "-r-"]).arg(exe).output();
        out.map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("certificate")).unwrap_or(false)
    }

    // Interactive: as a Background process it got no cpu time on a busy Mac, and one look at the
    // process list took minutes
    pub(super) fn plist(exe: &str, log: &str, home: Option<&str>) -> String {
        let x = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let env = home.map(|h| format!("\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>AGENT_BUS_HOME</key>\n\t\t<string>{}</string>\n\t</dict>\n", x(h))).unwrap_or_default();
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>{}</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t\t<string>chat-wake</string>\n\t\t<string>run</string>\n\t</array>\n{}\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>KeepAlive</key>\n\t<true/>\n\t<key>ProcessType</key>\n\t<string>Interactive</string>\n\t<key>StandardErrorPath</key>\n\t<string>{}</string>\n</dict>\n</plist>\n",
            AGENT, x(exe), env, x(log))
    }

    fn start_agent(exe: &std::path::Path) -> std::io::Result<()> {
        let p = agent_path();
        if let Some(d) = p.parent() { fs::create_dir_all(d)?; }
        let home = std::env::var("AGENT_BUS_HOME").ok().filter(|h| !h.is_empty());
        fs::write(&p, plist(&exe.to_string_lossy(), &dir().join("log").to_string_lossy(), home.as_deref()))?;
        if launchctl(&["bootstrap", &domain(), &p.to_string_lossy()]) { Ok(()) } else { Err(std::io::Error::other("launchctl refused it")) }
    }

    fn say(s: &str) { eprintln!("{} {}", now_ms() / 1000, s); }

    fn link_shown_codes(pages: &[Page]) {
        for (mailbox, text) in codes().into_values() {
            if let Some(p) = pages.iter().find(|p| !p.id.is_empty() && p.shows(&text)) {
                let mut l = links();
                l.insert(mailbox.clone(), p.id.clone());
                if crate::identity::write_json_atomic(&links_path(), &json!(l)).is_ok() {
                    drop_codes(&mailbox);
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
        if !ax::trusted() {
            // one dialog per `on`, not one per restart
            if state() != NO_PERMISSION { ax::ask_permission(); say(NO_PERMISSION); }
            set_state(NO_PERMISSION);
            // a running process keeps getting the old answer, so leave soon: launchd starts
            // a new one, which sees the permission
            nap(15_000);
            if !ax::trusted() { std::process::exit(1); }
        }
        set_state(WATCHING);
        let conn = crate::db::open_db();
        let exe = std::env::current_exe().unwrap_or_else(|_| release::installed_exe().into());
        let start = release::stamp(&exe);
        let mut chats: HashMap<String, Chat> = HashMap::new();
        let mut opened: Vec<i32> = vec![];
        let mut last_reason: HashMap<String, &str> = HashMap::new();
        let mut app_versions: HashMap<i32, String> = HashMap::new();
        let mut next_check = 0;
        let mut next_open = 0;
        // when each app was last woken: Claude needs a moment before it shows as busy
        let mut woke_at: HashMap<i32, i64> = HashMap::new();
        say("watching");
        loop {
            // a new binary takes over in place, which keeps the permission of this process
            let now_exe = release::stamp(&exe);
            if start.is_some() && now_exe.is_some() && now_exe != start {
                say("new binary, starting it");
                drop(held);
                let e = Command::new(&exe).args(["chat-wake", "run"]).exec();
                say(&format!("could not start it: {}", e));
                return;
            }
            let now = now_ms();
            if now >= next_check {
                next_check = now + 5 * 60_000;
                let (running, known) = (apps(), versions());
                app_versions.retain(|p, _| running.contains(p));
                let mut list: Vec<(i32, String)> = running.iter().map(|p| (*p, version_of(*p, &mut app_versions))).collect();
                list.retain(|(_, v)| due(&known, v, now));
                if !list.is_empty() {
                    check_versions(&list);
                }
            }
            if let Some((id, mailbox, folder)) = crate::approve::next_folder(&conn) {
                let resting = |pid: i32| woke_at.get(&pid).map(|t| now_ms() - t > REST_MS).unwrap_or(true);
                let r = links().get(&mailbox).ok_or("that chat is not linked").and_then(|chat| add_folder(&first_pages(&apps()), chat, &folder, &resting));
                say(&format!("folder for {}: {}", mailbox, r.err().unwrap_or("added")));
                match r {
                    Ok(Some(ASKED)) => {
                        chats.entry(mailbox.clone()).or_default().consent = Consent { since: now_ms(), ..Default::default() };
                        notify(&format!("Click Allow to share a folder with {}", mailbox), &format!("The Claude app asks about {}", folder));
                    }
                    Ok(Some(_)) => notify(&format!("Folder ready for {}", mailbox), &format!("{} goes out with the next message there. Then click Allow.", folder)),
                    Ok(None) => notify(&format!("Folder added for {}", mailbox), &format!("This chat can now read and change {}", folder)),
                    Err(_) => {}
                }
                crate::approve::folder_done(&conn, id, r);
                continue;
            }
            let mut todo = vec![];
            for (mailbox, chat) in links() {
                let Some((t, a)) = mailbox.split_once('/') else { continue };
                let ids: Vec<i64> = if mailbox::unread_count(&conn, t, a) == 0 { vec![] } else {
                    mailbox::unread_messages(&conn, t, a).unwrap_or_default().iter().filter_map(|m| m["id"].as_i64()).collect()
                };
                let top = ids.iter().copied().max().unwrap_or(0);
                let c = chats.entry(mailbox.clone()).or_default();
                match c.step(top, now) {
                    Step::Nothing => {}
                    s => {
                        let answer = crate::approve::has_answer(&conn, &mailbox, &ids);
                        todo.push((mailbox.clone(), chat, top, s == Step::Try, answer));
                    }
                }
            }
            let waiting = !codes().is_empty();
            if todo.is_empty() && !waiting {
                // a page shows up in the tree only if access was on while it was in view, so it
                // stays on, also for apps that were started later
                if now >= next_open {
                    next_open = now + 10_000;
                    opened = apps();
                    for pid in &opened { if let Some(a) = Element::app(*pid) { a.set_flag("AXManualAccessibility", true); } }
                }
                nap(2000);
                continue;
            }
            let now_open = apps();
            let mut shown = if now_open.iter().any(|p| !opened.contains(p)) { first_pages(&now_open) } else { pages(&now_open) };
            opened = now_open;
            if waiting { link_shown_codes(&shown); }
            let mut moved = false;
            for (mailbox, chat, top, may_send, answer) in todo {
                let c = chats.get_mut(&mailbox).unwrap();
                // the pages move on while one chat after the other is opened
                if moved { shown = pages(&opened); moved = false; }
                let r = if now < c.held { Err(c.why) }
                    else if !may_send { Err("woken too often, waiting") }
                    else {
                        let was = shown.iter().any(|p| p.id == chat);
                        let waited = if c.since == 0 { i64::MAX } else { now - c.since };
                        let resting = |pid: i32| woke_at.get(&pid).map(|t| now_ms() - t > REST_MS).unwrap_or(true);
                        reach(&shown, &chat, away(), &resting).and_then(|p| {
                            moved = !was;
                            let (open, left, chip) = p.consent(&crate::approve::folders(&conn, &mailbox, true));
                            match c.consent.look(open, left, chip, now_ms()) {
                                Consented::Open => return Err(BOX_OPEN),
                                Consented::StillNo => return Err(REFUSED),
                                Consented::No => {
                                    p.clear_line();
                                    crate::approve::folder_answered(&conn, &mailbox, false);
                                    return Err(REFUSED);
                                }
                                Consented::Free => {}
                            }
                            let seen = p.usable();
                            let r = p.wake(&line(answer), waited, answer);
                            let v = version_of(p.pid, &mut app_versions);
                            if r == Err(BOX_OPEN) { c.consent.look(true, true, chip, now_ms()); }
                            if r.is_ok() && seen { crate::approve::folder_answered(&conn, &mailbox, true); }
                            if r.is_ok() { save_version(&v, WORKS); woke_at.insert(p.pid, now_ms()); }
                            // the page may have changed since the last look
                            if r == Err(NO_BOX) { next_check = 0; let _ = forget_check(&v); }
                            r
                        })
                    };
                // not again and again in front of the user, or in a page that doesn't react
                if let Err(why) = r {
                    if [NOT_TAKEN, STILL_HIDDEN, DID_NOT_OPEN].contains(&why) && now >= c.held { c.held = now_ms() + HOLD_MS; c.why = why; }
                }
                match r {
                    Ok(()) => {
                        c.done(top, now_ms());
                        last_reason.remove(&mailbox);
                        say(&format!("woke {}{}", mailbox, if c.tries > 1 { format!(", try {}", c.tries) } else { String::new() }));
                        if c.tries == STUCK_AFTER {
                            notify(&format!("New mail for {}", mailbox), "Claude was asked several times and has not read it. Look at that chat: it may wait for you, or have reached a limit.");
                        }
                    }
                    Err(why) => {
                        if last_reason.insert(mailbox.clone(), why) != Some(why) { say(&format!("{}: {}", mailbox, why)); }
                        if c.should_notify(top, now_ms()) && news(&mailbox, top) {
                            notify(&format!("New mail for {}", mailbox), &format!("Not delivered yet: {}.", why));
                        }
                    }
                }
            }
            nap(4000);
        }
    }

    // makes the next check due, keeping what is known
    fn forget_check(version: &str) -> std::io::Result<()> {
        let mut seen = versions();
        match seen.get_mut(version) {
            Some(v) if v["result"] != CHANGED => { v["at"] = json!(0); }
            _ => return Ok(()),
        }
        crate::identity::write_json_atomic(&versions_path(), &Value::Object(seen))
    }

    pub(crate) fn permission_hint() {
        eprintln!("error: macOS has not given this terminal accessibility permission");
        eprintln!("       turn it on in System Settings > Privacy & Security > Accessibility, then run it again");
        std::process::exit(1);
    }

    fn stop() -> bool {
        if agent_path().exists() {
            launchctl(&["bootout", &format!("{}/{}", domain(), AGENT)]);
            let _ = fs::remove_file(agent_path());
        }
        if !running() { return true; }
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
                let exe = std::env::current_exe().unwrap_or_else(|_| release::installed_exe().into());
                let own = stable_signature(&exe);
                if !own && !ax::trusted() { permission_hint(); }
                if !stop() { eprintln!("error: the running watcher did not stop"); std::process::exit(1); }
                let _ = fs::create_dir_all(dir());
                let _ = fs::remove_file(state_path());
                let log = fs::File::create(dir().join("log")).expect("chat-wake log");
                let started = if own { start_agent(&exe) } else {
                    let mut cmd = Command::new(&exe);
                    cmd.args(["chat-wake", "run"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).current_dir("/");
                    // outlive the terminal tab
                    unsafe { cmd.pre_exec(|| { libc::setsid(); Ok(()) }) };
                    cmd.spawn().map(|_| ())
                };
                if let Err(e) = started { eprintln!("error: could not start the watcher: {}", e); std::process::exit(1); }
                for _ in 0..50 { if running() && !state().is_empty() { break; } nap(100); }
            }
            "check" => {
                if !ax::trusted() { permission_hint(); }
                let _ = fs::create_dir_all(dir());
                let (pids, mut seen) = (apps(), HashMap::new());
                if pids.is_empty() { println!("the Claude app is not running"); return; }
                let list: Vec<(i32, String)> = pids.iter().map(|p| (*p, version_of(*p, &mut seen))).collect();
                check_versions(&list);
                release_apps(&pids);
            }
            "off" => { stop(); }
            "status" => {}
            other => { eprintln!("error: unknown action `{}` (on, off, check or status)", other); std::process::exit(2); }
        }
        let (on, l, at_login) = (running(), links(), agent_path().exists());
        let permission = on && state() == WATCHING;
        if as_json { println!("{}", json!({"running": on, "permission": permission, "at_login": at_login, "links": l, "versions": versions(), "tested": TESTED})); return; }
        println!("chat-wake {}", match (on, permission) {
            (true, true) => "on: new mail wakes the linked chats",
            (true, false) => "waits for permission: turn on agent-bus in System Settings > Privacy & Security > Accessibility",
            _ => "off: run 'agent-bus chat-wake on'",
        });
        if on { println!("  {}", if at_login { "starts by itself at login" } else { "run 'agent-bus chat-wake on' again after a restart of the Mac (docs/desktop.md)" }); }
        let mut names: Vec<_> = l.keys().collect();
        names.sort();
        for n in names { println!("  {}", n); }
        if l.is_empty() { println!("  no chat linked yet: say \"check your mailbox\" in a chat that joined the bus"); }
        for (v, r) in versions() { println!("  {}", describe(&v, r["result"].as_str())); }
        let (running, list) = (named_apps(), processes());
        for (pid, name) in &running {
            println!("  open: {} (pid {}), {}, {}", name, pid,
                if has_server(&list, *pid) { "has agent-bus" } else { "without agent-bus, its chats can't be woken" },
                if stays_live(*pid) { "opens other chats in a hidden window" } else { "a hidden window is woken only for the chat it shows" });
        }
        if on && running.iter().any(|(p, _)| !stays_live(*p)) {
            println!("  for hidden windows, start Claude with {} (docs/desktop.md)", LIVE_OPTION);
        }
        println!("log: {}", dir().join("log").display());
        if action == "on" && !on { std::process::exit(1); }
    }
}

const WATCHING: &str = "watching";

fn state() -> String { fs::read_to_string(state_path()).unwrap_or_default() }

fn ready() -> bool { os::running() && state() == WATCHING }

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
    fn unread_mail_is_asked_for_again_less_and_less_often() {
        let (mut c, mut now) = (Chat::default(), 1_000);
        assert_eq!(c.step(7, now), Step::Try);
        c.done(7, now);
        for (i, m) in AGAIN_MIN.iter().enumerate() {
            assert_eq!(c.step(7, now + m * 60_000 - 1), Step::Nothing);
            now += m * 60_000;
            assert_eq!(c.step(7, now), Step::Try);
            c.done(7, now);
            assert_eq!(c.tries, i + 2);
        }
        assert_eq!(c.step(7, now + 99 * HOUR_MS), Step::Nothing);
        assert_eq!(c.step(0, now), Step::Nothing);
        assert_eq!(c.step(8, now + GAP_MS), Step::Try);
        c.done(8, now + GAP_MS);
        assert_eq!(c.tries, 1);
    }

    #[test]
    fn the_open_chat_changes_only_where_nobody_looks() {
        assert!(may_switch(true, true, false) && may_switch(true, false, false) && may_switch(false, false, true));
        assert!(!may_switch(false, true, true) && !may_switch(false, false, false));
    }

    #[test]
    fn copies_of_the_app_under_other_names_are_found() {
        let l = "   10 /Applications/Claude.app/Contents/MacOS/Claude\n12345 /Applications/Claude Work 2.app/Contents/MacOS/Claude\n   12 /Applications/Claude Work.app/Contents/Frameworks/Claude Helper.app/Contents/MacOS/Claude Helper\n   13 /Applications/ClaudeBar.app/Contents/MacOS/ClaudeBar\n   14 /Applications/Other.app/Contents/MacOS/Claude\n   15 claude";
        assert_eq!(claude_apps(l), vec![(10, "/Applications/Claude.app".to_string()), (12345, "/Applications/Claude Work 2.app".to_string())]);
        let l = "20 1 /Applications/Claude Work.app/Contents/MacOS/Claude --user-data-dir=/x/a b\n21 20 /x/disclaimer -- /bin/sh\n22 21 /u/bin/agent-bus serve";
        assert!(has_server(l, 20));
    }

    #[test]
    fn an_app_is_known_by_the_server_below_it() {
        let l = "  10     1 /Applications/Claude.app/Contents/MacOS/Claude\n  20     1 /Applications/Claude.app/Contents/MacOS/Claude --user-data-dir=/x/a b\n  21    20 /x/disclaimer -- /bin/sh /x/launch.sh\n  22    21 /u/bin/agent-bus serve\n  30     5 /u/bin/agent-bus serve\n   5     1 claude";
        assert!(has_server(l, 20) && !has_server(l, 10));
    }

    #[test]
    fn a_film_or_a_call_has_the_screen() {
        let l = |who: &str, what: &str| format!("   PreventUserIdleDisplaySleep    1\n   pid 12({}): [0x1] 00:00:10 {} named: \"x\"", who, what);
        assert!(keeps_display_on(&l("Brave Browser", "NoDisplaySleepAssertion")) && keeps_display_on(&l("zoom.us", "PreventUserIdleDisplaySleep")));
        assert!(!keeps_display_on(&l("caffeinate", "PreventUserIdleDisplaySleep")) && !keeps_display_on(&l("powerd", "PreventUserIdleSystemSleep")));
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
    fn a_no_to_the_folder_is_not_asked_again() {
        use Consented::*;
        let mut c = Consent::default();
        // no box, also with a line left from a try that failed
        assert_eq!([c.look(false, false, false, 1), c.look(false, true, false, 2)], [Free, Free]);
        // allowed: the message went out
        assert_eq!([c.look(true, true, true, 1_000), c.look(false, false, false, 5_000)], [Open, Free]);
        // cancelled: quiet until the folder is taken out
        assert_eq!([c.look(true, true, true, 10_000), c.look(false, true, true, 15_000)], [Open, No]);
        assert_eq!([c.look(false, false, true, 16_000), c.look(false, false, true, 90_000_000)], [StillNo, StillNo]);
        assert_eq!(c.look(false, false, false, 90_000_001), Free);
        // a slow click may have been Allow: once more, and then a no is a no
        let t = 100_000_000;
        assert_eq!([c.look(true, true, true, t), c.look(true, true, true, t + 200_000), c.look(false, true, true, t + 200_001)], [Open, Open, Free]);
        assert_eq!([c.look(true, true, true, t + 200_100), c.look(false, true, true, t + 900_000)], [Open, No]);
        // a folder we don't know by name: the wait ends by itself
        let mut c = Consent::default();
        assert_eq!([c.look(true, true, false, 1_000), c.look(false, true, false, 2_000), c.look(false, false, false, 3_000)], [Open, No, StillNo]);
        assert_eq!(c.look(false, false, false, 2_000 + REFUSED_MS), Free);
        assert!(ours(LINE_FOLDER) && !ours("my own text"));
    }

    #[test]
    fn a_restart_does_not_repeat_a_notification() {
        fs::create_dir_all(dir()).unwrap();
        let m = format!("home/{}", short_id());
        assert_eq!([news(&m, 5), news(&m, 5), news(&m, 6), news("home/other", 6)], [true, false, true, true]);
    }

    #[test]
    fn each_language_has_its_folder_label() {
        assert_eq!(ADD_FOLDER.len(), LABELS.len());
    }

    #[test]
    fn labels_match_whole_and_in_every_language() {
        assert_eq!(LABELS.len(), 11);
        assert!(is_stop("Arrêter la réponse") && is_send("Envoyer un message") && is_box("Écrivez votre requête à Claude"));
        assert!(!is_stop("Stop task") && !is_send("Send feedback") && !is_box(""));
        for (b, s, send) in LABELS { assert!(!is_send(s) && !is_stop(b) && send.iter().all(|x| !is_stop(x))); }
    }

    #[test]
    fn a_changed_page_is_news_once_and_a_wake_that_worked_is_kept() {
        let mut seen = serde_json::Map::new();
        assert!(due(&seen, "1.0", 5));
        assert!(!record(&mut seen, "1.0", WORKS, 5));
        assert!(!due(&seen, "1.0", 6) && due(&seen, "1.0", 6 + RECHECK_MS) && due(&seen, "1.1", 6));
        record(&mut seen, "1.0", LOOKS_FINE, 7);
        assert_eq!(seen["1.0"], json!({"result": WORKS, "at": 7}));
        assert!(record(&mut seen, "1.0", CHANGED, 8));
        assert!(!record(&mut seen, "1.0", CHANGED, 9));
        assert!(due(&seen, "1.0", 10 + HOUR_MS) && !due(&seen, "1.0", HOUR_MS));
        assert!(describe("1.0", Some(CHANGED)).contains("not in the tested list"));
        assert!(!record(&mut seen, "1.0", LOOKS_FINE, 10));
        assert_eq!(seen["1.0"]["result"], LOOKS_FINE);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_launch_agent_is_a_valid_plist() {
        let d = std::env::temp_dir().join(format!("abagent-{}.plist", std::process::id()));
        fs::write(&d, os::plist("/x/a & b/agent-bus", "/x/<log>", Some("/x/home"))).unwrap();
        let ok = std::process::Command::new("/usr/bin/plutil").arg("-lint").arg(&d).output().unwrap();
        fs::remove_file(&d).unwrap();
        assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stdout));
    }

    #[test]
    fn only_chat_pages_have_an_id() {
        assert_eq!(chat_id("https://claude.ai/chat/ab-12?x=1"), Some("ab-12"));
        for u in ["https://claude.ai/new", "https://claude.ai/chat/", "https://evil.test/chat/ab", "https://claude.ai.evil.test/chat/ab"] {
            assert_eq!(chat_id(u), None, "{}", u);
        }
    }
}
