// tells the terminal which session runs in a tab. the name goes out as a user variable of
// the tab (iTerm2 and WezTerm have those), so it never fights with the title Claude Code
// sets, and the user decides where it shows. see docs/pools.md

use rusqlite::Connection;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};
use crate::{desktop, pool};

const VAR: &str = "agentBus";

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    data.chunks(3).flat_map(|c| {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        (0..4).map(move |i| if i <= c.len() { ABC[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' })
    }).collect()
}

fn sequence(label: &str) -> String { format!("\x1b]1337;SetUserVar={}={}\x07", VAR, base64(label.as_bytes())) }

// "ttys003 S+", from ps. only a client in the foreground of its terminal owns the tab: one
// started by a script inside another session must not rename that session's tab
fn tty_of(ps: &str) -> Option<String> {
    let mut w = ps.split_whitespace();
    let (tty, stat) = (w.next()?, w.next()?);
    let plain = tty.starts_with("tty") || tty.strip_prefix("pts/").is_some();
    (plain && !tty.contains("..") && stat.contains('+')).then(|| format!("/dev/{}", tty))
}

// the terminal of the client that started this server
fn terminal() -> Option<&'static str> {
    static T: OnceLock<Option<String>> = OnceLock::new();
    T.get_or_init(|| {
        if cfg!(test) || desktop::active() { return None; }
        let app = std::env::var("TERM_PROGRAM").unwrap_or_default();
        if !["iTerm.app", "WezTerm"].contains(&app.as_str()) { return None; }
        let ppid = unsafe { libc::getppid() }.to_string();
        let out = Command::new("ps").args(["-o", "tty=,stat=", "-p", &ppid]).output().ok()?;
        tty_of(&String::from_utf8_lossy(&out.stdout))
    }).as_deref()
}

fn write(tty: &str, label: &str) -> bool {
    // one write, so it can't end up in the middle of something else
    OpenOptions::new().write(true).custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK).open(tty)
        .and_then(|mut f| f.write_all(sequence(label).as_bytes())).is_ok()
}

// says which session this is, when that changed. called after every tool call
pub(crate) fn update(conn: &Connection, team: &str, alias: &str) {
    static SHOWN: Mutex<Option<String>> = Mutex::new(None);
    let Some(tty) = terminal() else { return };
    let label = pool::label(conn, team, alias);
    let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    if shown.as_deref() == Some(label.as_str()) { return; }
    if write(tty, &label) {
        clear_on_signal(tty);
        *shown = Some(label);
    }
}

// the shell gets its own title back
pub(crate) fn clear() { if let Some(t) = terminal() { write(t, ""); } }

// the client may end this server with a signal
fn clear_on_signal(tty: &str) {
    static PATH: AtomicPtr<libc::c_char> = AtomicPtr::new(std::ptr::null_mut());
    // only calls that are safe in a signal handler
    extern "C" fn end(sig: libc::c_int) {
        const EMPTY: &[u8] = b"\x1b]1337;SetUserVar=agentBus=\x07";
        unsafe {
            let fd = libc::open(PATH.load(Ordering::Relaxed), libc::O_WRONLY | libc::O_NOCTTY | libc::O_NONBLOCK);
            if fd >= 0 { libc::write(fd, EMPTY.as_ptr() as *const libc::c_void, EMPTY.len()); }
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
    if !PATH.load(Ordering::Relaxed).is_null() { return; }
    let Ok(p) = std::ffi::CString::new(tty) else { return };
    // lives as long as the process
    PATH.store(p.into_raw(), Ordering::Relaxed);
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe { libc::signal(s, end as extern "C" fn(libc::c_int) as libc::sighandler_t); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_is_sent_as_a_user_variable() {
        for (s, b) in [("", ""), ("a", "YQ=="), ("ab", "YWI="), ("abc", "YWJj"), ("acme/api · web", "YWNtZS9hcGkgwrcgd2Vi")] {
            assert_eq!(base64(s.as_bytes()), b);
        }
        assert_eq!(sequence("a"), "\x1b]1337;SetUserVar=agentBus=YQ==\x07");
        assert_eq!(sequence(""), "\x1b]1337;SetUserVar=agentBus=\x07");
    }

    #[test]
    fn only_the_foreground_program_owns_the_tab() {
        assert_eq!(tty_of("ttys003  S+\n").as_deref(), Some("/dev/ttys003"));
        assert_eq!(tty_of("pts/4 Sl+").as_deref(), Some("/dev/pts/4"));
        for no in ["ttys003 S", "?? Ss", "? S+", "", "pts/../../etc S+"] { assert_eq!(tty_of(no), None, "{}", no); }
    }
}
