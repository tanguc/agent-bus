// file-change waits for the waiters (wait, doorbell), so they look at the bus when a
// flag or state file changes instead of on a timer. kqueue on macos and the bsds,
// inotify on linux, the old 2s sleep anywhere else or when setup fails at runtime
// (EMFILE, a filesystem without notifications). a change only means "look now": the
// caller's own check of the db or the flag decides whether to ring

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// the poll interval waiters used before notifications, kept as the fallback
pub(crate) const TICK: Duration = Duration::from_millis(2000);
// the longest a waiter goes without looking, even with notifications
pub(crate) const FALLBACK: Duration = Duration::from_secs(30);
// one more look shortly after a change that rang nothing: a writer inside a transaction
// rewrites its flag before the commit makes the row visible to other connections
pub(crate) const SETTLE: Duration = Duration::from_millis(250);
// a burst (one send touching several files) ends after this much quiet, or at BURST
const QUIET: Duration = Duration::from_millis(15);
const BURST: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Woke {
    Timeout,
    Change,
    // a watched pid exited
    Exit,
}

// next timeout for a waiter that just woke this way
pub(crate) fn next_timeout(w: Woke) -> Duration {
    if w == Woke::Timeout { FALLBACK } else { SETTLE }
}

pub(crate) struct Watch {
    sys: Option<sys::Armed>,
    tick: Duration,
}

// a missing path is watched through its nearest existing ancestor, whose entry list
// changes when the path gets created. nothing is created here: an empty inbox dir
// would show up in `clean`
fn existing(p: &Path) -> Option<PathBuf> {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if c.is_dir() {
            return Some(c.to_path_buf());
        }
        cur = c.parent();
    }
    None
}

// dirs to watch for entry changes and files to watch for content changes. a file's dir
// is always watched: flags are rewritten in place, but they are also created and
// replaced, and a file vnode sees neither
fn plan(dirs: &[PathBuf], files: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let parents = files.iter().filter_map(|f| f.parent().map(Path::to_path_buf));
    let mut ds: Vec<PathBuf> = vec![];
    for d in dirs.iter().cloned().chain(parents) {
        if let Some(e) = existing(&d) {
            if !ds.contains(&e) {
                ds.push(e);
            }
        }
    }
    let fs = files.iter().filter(|f| f.is_file()).cloned().collect();
    (ds, fs)
}

impl Watch {
    // arms the watches now. arm before checking, then wait: a change between the
    // check and the wait is queued instead of lost
    pub(crate) fn arm(dirs: &[PathBuf], files: &[PathBuf], pids: &[i32]) -> Watch {
        let (ds, fs) = plan(dirs, files);
        Watch { sys: sys::Armed::new(&ds, &fs, pids).ok(), tick: TICK }
    }

    // no notifications, sleeps `tick` per wait: the runtime fallback, and tests
    #[cfg(test)]
    pub(crate) fn ticking(tick: Duration) -> Watch {
        Watch { sys: None, tick }
    }

    #[cfg(test)]
    pub(crate) fn live(&self) -> bool {
        self.sys.is_some()
    }

    // blocks until a watched path changes, a watched pid exits or `timeout` passes.
    // without notifications it sleeps min(timeout, tick) and reports a timeout, so the
    // caller looks as often as it did before
    pub(crate) fn wait(mut self, timeout: Duration) -> Woke {
        let Some(sys) = self.sys.as_mut() else {
            std::thread::sleep(timeout.min(self.tick));
            return Woke::Timeout;
        };
        let mut woke = sys.next(timeout);
        if woke == Woke::Timeout {
            return woke;
        }
        let end = Instant::now() + BURST;
        while Instant::now() < end {
            match sys.next(QUIET) {
                Woke::Timeout => break,
                Woke::Exit => woke = Woke::Exit,
                Woke::Change => {}
            }
        }
        woke
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod sys {
    use super::Woke;
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    // O_EVTONLY: watching must not keep a volume from unmounting
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    const OPEN: libc::c_int = libc::O_EVTONLY | libc::O_CLOEXEC;
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    const OPEN: libc::c_int = libc::O_RDONLY | libc::O_CLOEXEC;

    pub(super) struct Armed {
        kq: libc::c_int,
        fds: Vec<libc::c_int>,
    }

    impl Drop for Armed {
        fn drop(&mut self) {
            for &fd in &self.fds {
                unsafe { libc::close(fd) };
            }
            unsafe { libc::close(self.kq) };
        }
    }

    // one change per call: with no event list, an error would stop the rest of a batch
    fn add(kq: libc::c_int, ident: usize, filter: i64, flags: i64, fflags: i64) -> io::Result<()> {
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        ev.ident = ident as _;
        ev.filter = filter as _;
        ev.flags = flags as _;
        ev.fflags = fflags as _;
        let r = unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    impl Armed {
        pub(super) fn new(dirs: &[PathBuf], files: &[PathBuf], pids: &[i32]) -> io::Result<Armed> {
            let kq = unsafe { libc::kqueue() };
            if kq < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut a = Armed { kq, fds: vec![] };
            // a dir vnode reports entries added, removed or renamed (NOTE_WRITE), a file
            // vnode an in-place rewrite (NOTE_WRITE, NOTE_EXTEND, NOTE_ATTRIB on truncate)
            let vnode = (libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_ATTRIB | libc::NOTE_RENAME | libc::NOTE_DELETE) as i64;
            for (i, p) in dirs.iter().chain(files).enumerate() {
                let c = CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
                let fd = unsafe { libc::open(c.as_ptr(), OPEN) };
                if fd < 0 {
                    let e = io::Error::last_os_error();
                    // a file removed since it was listed: its dir sees it come back
                    if i >= dirs.len() && e.raw_os_error() == Some(libc::ENOENT) {
                        continue;
                    }
                    return Err(e);
                }
                a.fds.push(fd);
                add(kq, fd as usize, libc::EVFILT_VNODE as i64, (libc::EV_ADD | libc::EV_CLEAR) as i64, vnode)?;
            }
            for &pid in pids {
                // a pid already gone fails here; the caller checks liveness itself
                let _ = add(kq, pid as usize, libc::EVFILT_PROC as i64, (libc::EV_ADD | libc::EV_ONESHOT) as i64, libc::NOTE_EXIT as i64);
            }
            Ok(a)
        }

        pub(super) fn next(&mut self, timeout: Duration) -> Woke {
            let end = Instant::now() + timeout;
            loop {
                let left = end.saturating_duration_since(Instant::now());
                let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
                ts.tv_sec = left.as_secs() as _;
                ts.tv_nsec = left.subsec_nanos() as _;
                let mut out: [libc::kevent; 8] = unsafe { std::mem::zeroed() };
                let n = unsafe { libc::kevent(self.kq, std::ptr::null(), 0, out.as_mut_ptr(), out.len() as _, &ts) };
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    // a broken queue: behave like the old tick instead of spinning
                    std::thread::sleep(left.min(super::TICK));
                    return Woke::Timeout;
                }
                if n == 0 {
                    return Woke::Timeout;
                }
                let exit = out[..n as usize].iter().any(|e| e.filter as i64 == libc::EVFILT_PROC as i64);
                return if exit { Woke::Exit } else { Woke::Change };
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use super::Woke;
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    // entry changes count for any name in a watched dir, content changes only for the
    // listed files: a dir watch reports writes to every child, and other peers' flags
    // share the dir
    const ENTRY: u32 = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM
        | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
    const CONTENT: u32 = libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_ATTRIB;
    const ALWAYS: u32 = ENTRY | libc::IN_Q_OVERFLOW | libc::IN_IGNORED;

    pub(super) struct Armed {
        ino: libc::c_int,
        wds: Vec<(libc::c_int, PathBuf)>,
        files: Vec<PathBuf>,
        pidfds: Vec<libc::c_int>,
    }

    impl Drop for Armed {
        fn drop(&mut self) {
            for &fd in &self.pidfds {
                unsafe { libc::close(fd) };
            }
            unsafe { libc::close(self.ino) };
        }
    }

    #[repr(C, align(8))]
    struct Buf([u8; 4096]);

    impl Armed {
        pub(super) fn new(dirs: &[PathBuf], files: &[PathBuf], pids: &[i32]) -> io::Result<Armed> {
            let ino = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if ino < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut a = Armed { ino, wds: vec![], files: files.to_vec(), pidfds: vec![] };
            for d in dirs {
                let c = CString::new(d.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
                let wd = unsafe { libc::inotify_add_watch(ino, c.as_ptr(), ENTRY | CONTENT) };
                if wd < 0 {
                    return Err(io::Error::last_os_error());
                }
                a.wds.push((wd, d.clone()));
            }
            for &pid in pids {
                // pidfd_open needs linux 5.3; without it the caller's periodic check stays
                let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
                if fd >= 0 {
                    a.pidfds.push(fd as libc::c_int);
                }
            }
            Ok(a)
        }

        // true when the queued events hold one that matters
        fn drain(&mut self) -> bool {
            let mut hit = false;
            let mut buf = Buf([0; 4096]);
            loop {
                let n = unsafe { libc::read(self.ino, buf.0.as_mut_ptr() as *mut libc::c_void, buf.0.len()) };
                if n <= 0 {
                    return hit;
                }
                let mut off = 0usize;
                let head = std::mem::size_of::<libc::inotify_event>();
                while off + head <= n as usize {
                    let ev: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf.0.as_ptr().add(off) as *const _) };
                    let name_at = off + head;
                    let name_end = (name_at + ev.len as usize).min(n as usize);
                    off = name_at + ev.len as usize;
                    if ev.mask & ALWAYS != 0 {
                        hit = true;
                        continue;
                    }
                    if ev.mask & CONTENT == 0 {
                        continue;
                    }
                    let raw = &buf.0[name_at..name_end];
                    let name = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())];
                    if let Some((_, dir)) = self.wds.iter().find(|(wd, _)| *wd == ev.wd) {
                        let p = dir.join(std::ffi::OsStr::from_bytes(name));
                        if self.files.contains(&p) {
                            hit = true;
                        }
                    }
                }
            }
        }

        pub(super) fn next(&mut self, timeout: Duration) -> Woke {
            let end = Instant::now() + timeout;
            loop {
                let left = end.saturating_duration_since(Instant::now());
                let mut fds: Vec<libc::pollfd> = std::iter::once(self.ino).chain(self.pidfds.iter().copied())
                    .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
                    .collect();
                // round up so a sub-millisecond remainder does not spin
                let ms = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as libc::c_int;
                let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    std::thread::sleep(left.min(super::TICK));
                    return Woke::Timeout;
                }
                if n == 0 {
                    return Woke::Timeout;
                }
                // an exited pid stays readable: report it once, then stop watching it
                let gone: Vec<libc::c_int> = fds[1..].iter().filter(|p| p.revents != 0).map(|p| p.fd).collect();
                if !gone.is_empty() {
                    for fd in &gone {
                        unsafe { libc::close(*fd) };
                    }
                    self.pidfds.retain(|fd| !gone.contains(fd));
                    return Woke::Exit;
                }
                if fds[0].revents != 0 && self.drain() {
                    return Woke::Change;
                }
                if Instant::now() >= end {
                    return Woke::Timeout;
                }
            }
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    target_os = "linux"
)))]
mod sys {
    use super::Woke;
    use std::io;
    use std::path::PathBuf;
    use std::time::Duration;

    pub(super) struct Armed;

    impl Armed {
        pub(super) fn new(_: &[PathBuf], _: &[PathBuf], _: &[i32]) -> io::Result<Armed> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }

        pub(super) fn next(&mut self, _: Duration) -> Woke {
            Woke::Timeout
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::short_id;
    use std::fs;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("ab-watch-{}-{}", std::process::id(), short_id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    // writes from another thread `after` the watch is armed, returns how long wait took
    fn timed(w: Watch, after: Duration, act: impl FnOnce() + Send + 'static) -> (Woke, Duration) {
        let t = std::thread::spawn(move || {
            std::thread::sleep(after);
            act();
        });
        let start = Instant::now();
        let woke = w.wait(Duration::from_secs(5));
        let took = start.elapsed();
        t.join().unwrap();
        (woke, took)
    }

    #[test]
    fn a_new_file_in_a_watched_dir_wakes_fast() {
        let d = tmp();
        let w = Watch::arm(&[d.clone()], &[], &[]);
        assert!(w.live());
        let f = d.join("x.flag");
        let (woke, took) = timed(w, Duration::from_millis(50), move || fs::write(f, "1").unwrap());
        assert_eq!(woke, Woke::Change);
        assert!(took < Duration::from_millis(500), "{:?}", took);
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn an_in_place_rewrite_of_a_watched_file_wakes() {
        let d = tmp();
        let f = d.join("x.flag");
        fs::write(&f, "0").unwrap();
        let w = Watch::arm(&[], &[f.clone()], &[]);
        let (woke, took) = timed(w, Duration::from_millis(50), move || fs::write(f, "1").unwrap());
        assert_eq!(woke, Woke::Change);
        assert!(took < Duration::from_millis(500), "{:?}", took);
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_rename_over_a_file_wakes_through_its_dir() {
        let d = tmp();
        let f = d.join("state.json");
        fs::write(&f, "{}").unwrap();
        let w = Watch::arm(&[d.clone()], &[], &[]);
        let (a, b) = (d.join("state.tmp"), f.clone());
        let (woke, _) = timed(w, Duration::from_millis(50), move || {
            fs::write(&a, "{\"pid\":1}").unwrap();
            fs::rename(&a, &b).unwrap();
        });
        assert_eq!(woke, Woke::Change);
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn times_out_when_nothing_changes() {
        let d = tmp();
        let w = Watch::arm(&[d.clone()], &[], &[]);
        let start = Instant::now();
        assert_eq!(w.wait(Duration::from_millis(150)), Woke::Timeout);
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(140) && took < Duration::from_millis(1000), "{:?}", took);
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_missing_dir_is_watched_through_its_parent() {
        let d = tmp();
        let sub = d.join("inbox").join("acme");
        let w = Watch::arm(&[sub.clone()], &[sub.join("api.flag")], &[]);
        assert!(!sub.exists(), "arming creates nothing");
        let s = sub.clone();
        let (woke, took) = timed(w, Duration::from_millis(50), move || fs::create_dir_all(s).unwrap());
        assert_eq!(woke, Woke::Change);
        assert!(took < Duration::from_millis(500), "{:?}", took);
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_burst_of_writes_is_one_wake() {
        let d = tmp();
        let w = Watch::arm(&[d.clone()], &[], &[]);
        let dd = d.clone();
        let (woke, took) = timed(w, Duration::from_millis(20), move || {
            for i in 0..5 {
                fs::write(dd.join(format!("{}.flag", i)), "1").unwrap();
            }
        });
        assert_eq!(woke, Woke::Change);
        assert!(took < Duration::from_millis(500), "{:?}", took);
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_watched_pid_exiting_wakes() {
        let d = tmp();
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let w = Watch::arm(&[d.clone()], &[], &[child.id() as i32]);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            child.kill().unwrap();
            child.wait().unwrap();
        });
        let start = Instant::now();
        assert_eq!(w.wait(Duration::from_secs(5)), Woke::Exit);
        assert!(start.elapsed() < Duration::from_millis(500), "{:?}", start.elapsed());
        t.join().unwrap();
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn ticking_sleeps_the_tick_and_reports_timeout() {
        let start = Instant::now();
        assert_eq!(Watch::ticking(Duration::from_millis(20)).wait(Duration::from_secs(5)), Woke::Timeout);
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}
