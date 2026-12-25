// the few macOS accessibility calls chat_wake needs, on the system frameworks

use std::ffi::{c_char, c_void, CString};

type Ref = *const c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: Ref) -> u8;
    static kAXTrustedCheckOptionPrompt: Ref;
    fn AXUIElementCreateApplication(pid: i32) -> Ref;
    fn AXUIElementCopyAttributeValue(e: Ref, name: Ref, out: *mut Ref) -> i32;
    fn AXUIElementSetAttributeValue(e: Ref, name: Ref, value: Ref) -> i32;
    fn AXUIElementIsAttributeSettable(e: Ref, name: Ref, out: *mut u8) -> i32;
    fn AXUIElementSetMessagingTimeout(e: Ref, secs: f32) -> i32;
    fn AXUIElementPerformAction(e: Ref, name: Ref) -> i32;
    fn AXUIElementCreateSystemWide() -> Ref;
    fn AXUIElementCopyElementAtPosition(e: Ref, x: f32, y: f32, out: *mut Ref) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(v: Ref, kind: u32, out: *mut c_void) -> u8;
    fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
    fn CGEventPostToPid(pid: i32, event: Ref);
    fn CGEventPost(tap: u32, event: Ref);
    fn CGEventSetFlags(event: Ref, flags: u64);
    fn CGEventSourceSecondsSinceLastEventType(source: i32, kind: u32) -> f64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: Ref;
    static kCFBooleanFalse: Ref;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFDictionaryCreate(alloc: Ref, keys: *const Ref, values: *const Ref, n: isize, kc: Ref, vc: Ref) -> Ref;
    fn CFRetain(r: Ref) -> Ref;
    fn CFRelease(r: Ref);
    fn CFGetTypeID(r: Ref) -> usize;
    fn CFEqual(a: Ref, b: Ref) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFURLGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(r: Ref) -> u8;
    fn CFURLGetString(r: Ref) -> Ref;
    fn CFArrayGetCount(r: Ref) -> isize;
    fn CFArrayGetValueAtIndex(r: Ref, i: isize) -> Ref;
    fn CFStringCreateWithCString(alloc: Ref, s: *const c_char, enc: u32) -> Ref;
    fn CFStringGetLength(r: Ref) -> isize;
    fn CFStringGetCString(r: Ref, buf: *mut c_char, len: isize, enc: u32) -> u8;
}

const UTF8: u32 = 0x0800_0100;

// an owned CF reference
struct Cf(Ref);

impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

impl Cf {
    fn own(r: Ref) -> Option<Cf> {
        if r.is_null() { None } else { Some(Cf(r)) }
    }

    fn is(&self, type_id: unsafe extern "C" fn() -> usize) -> bool {
        unsafe { CFGetTypeID(self.0) == type_id() }
    }
}

fn cfstr(s: &str) -> Option<Cf> {
    let c = CString::new(s).ok()?;
    Cf::own(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) })
}

unsafe fn rust_string(r: Ref) -> String {
    let max = CFStringGetLength(r) * 4 + 1;
    let mut buf = vec![0u8; max as usize];
    if CFStringGetCString(r, buf.as_mut_ptr() as *mut c_char, max, UTF8) == 0 { return String::new(); }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(0);
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

pub(crate) fn trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

// time since the keyboard, mouse or trackpad was last used. hardware only (source 1), so
// events programs make up don't count
pub(crate) fn idle_ms() -> i64 {
    (unsafe { CGEventSourceSecondsSinceLastEventType(1, u32::MAX) } * 1000.0) as i64
}

// macOS shows its own dialog and adds this program to the Accessibility list
pub(crate) fn ask_permission() {
    unsafe {
        let d = Cf::own(CFDictionaryCreate(std::ptr::null(), &kAXTrustedCheckOptionPrompt, &kCFBooleanTrue, 1,
            &kCFTypeDictionaryKeyCallBacks as *const c_void, &kCFTypeDictionaryValueCallBacks as *const c_void));
        if let Some(d) = d { AXIsProcessTrustedWithOptions(d.0); }
    }
}

pub(crate) struct Element(Cf);

impl Element {
    pub(crate) fn app(pid: i32) -> Option<Element> {
        let e = Cf::own(unsafe { AXUIElementCreateApplication(pid) })?;
        // an app that hangs must not hang the watcher
        unsafe { AXUIElementSetMessagingTimeout(e.0, 1.5) };
        Some(Element(e))
    }

    // the app the user is in
    pub(crate) fn front_app() -> Option<Element> {
        // AXFocusedApplication fails for some apps, so ask launch services
        let ask = |args: &[&str]| std::process::Command::new("/usr/bin/lsappinfo").args(args).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).ok();
        let pid = ask(&["info", "-only", "pid", &ask(&["front"])?])?;
        Element::app(pid.rsplit('=').next()?.trim().parse().ok()?)
    }

    fn get(&self, name: &str) -> Option<Cf> {
        let key = cfstr(name)?;
        let mut out: Ref = std::ptr::null();
        let rc = unsafe { AXUIElementCopyAttributeValue(self.0 .0, key.0, &mut out) };
        let v = Cf::own(out);
        if rc == 0 { v } else { None }
    }

    pub(crate) fn text(&self, name: &str) -> String {
        match self.get(name) {
            Some(v) if v.is(CFStringGetTypeID) => unsafe { rust_string(v.0) },
            Some(v) if v.is(CFURLGetTypeID) => unsafe { rust_string(CFURLGetString(v.0)) },
            _ => String::new(),
        }
    }

    // the css classes of a web element
    pub(crate) fn classes(&self) -> Vec<String> {
        let Some(list) = self.get("AXDOMClassList").filter(|v| v.is(CFArrayGetTypeID)) else { return vec![] };
        unsafe {
            (0..CFArrayGetCount(list.0)).filter_map(|i| {
                let v = CFArrayGetValueAtIndex(list.0, i);
                (!v.is_null() && CFGetTypeID(v) == CFStringGetTypeID()).then(|| rust_string(v))
            }).collect()
        }
    }

    pub(crate) fn can_set(&self, name: &str) -> bool {
        let Some(key) = cfstr(name) else { return false };
        let mut yes = 0u8;
        unsafe { AXUIElementIsAttributeSettable(self.0 .0, key.0, &mut yes) == 0 && yes != 0 }
    }

    pub(crate) fn flag(&self, name: &str) -> bool {
        self.get(name).map(|v| v.is(CFBooleanGetTypeID) && unsafe { CFBooleanGetValue(v.0) != 0 }).unwrap_or(false)
    }

    pub(crate) fn set_flag(&self, name: &str, on: bool) -> bool {
        let Some(key) = cfstr(name) else { return false };
        unsafe { AXUIElementSetAttributeValue(self.0 .0, key.0, if on { kCFBooleanTrue } else { kCFBooleanFalse }) == 0 }
    }

    pub(crate) fn set_text(&self, name: &str, value: &str) -> bool {
        let (Some(key), Some(v)) = (cfstr(name), cfstr(value)) else { return false };
        unsafe { AXUIElementSetAttributeValue(self.0 .0, key.0, v.0) == 0 }
    }

    pub(crate) fn perform(&self, action: &str) -> bool {
        let Some(a) = cfstr(action) else { return false };
        unsafe { AXUIElementPerformAction(self.0 .0, a.0) == 0 }
    }

    pub(crate) fn child(&self, name: &str) -> Option<Element> {
        self.get(name).map(Element)
    }

    // a CGPoint (kind 1) or a CGSize (kind 2)
    fn pair(&self, name: &str, kind: u32) -> Option<[f64; 2]> {
        let v = self.get(name).filter(|v| v.is(AXValueGetTypeID))?;
        let mut out = [0f64; 2];
        (unsafe { AXValueGetValue(v.0, kind, out.as_mut_ptr() as *mut c_void) } != 0).then_some(out)
    }

    // whether any part of this element is what the user would hit with the mouse, looking
    // at a grid of points. false when its window is covered, minimized or on another desktop
    pub(crate) fn in_view(&self) -> bool {
        let (Some(p), Some(s), Some(win)) = (self.pair("AXPosition", 1), self.pair("AXSize", 2), self.child("AXWindow")) else { return false };
        let Some(all) = Cf::own(unsafe { AXUIElementCreateSystemWide() }) else { return false };
        unsafe { AXUIElementSetMessagingTimeout(all.0, 0.5) };
        const N: i32 = 5;
        (0..N * N).any(|i| {
            let at = |k: usize, n: i32| (p[k] + s[k] * (n as f64 + 0.5) / N as f64) as f32;
            let mut out: Ref = std::ptr::null();
            let rc = unsafe { AXUIElementCopyElementAtPosition(all.0, at(0, i % N), at(1, i / N), &mut out) };
            let Some(hit) = Cf::own(out).filter(|_| rc == 0).map(Element) else { return false };
            let same = |e: &Element| unsafe { CFEqual(e.0 .0, win.0 .0) != 0 };
            same(&hit) || hit.child("AXWindow").map(|w| same(&w)).unwrap_or(false)
        })
    }

    pub(crate) fn children(&self) -> Vec<Element> {
        let Some(list) = self.get("AXChildren").filter(|v| v.is(CFArrayGetTypeID)) else { return vec![] };
        unsafe {
            (0..CFArrayGetCount(list.0))
                .filter_map(|i| Cf::own(CFArrayGetValueAtIndex(list.0, i)).map(|c| {
                    // the array owns its items, keep one reference of our own
                    CFRetain(c.0);
                    Element(c)
                }))
                .collect()
        }
    }
}

// goes to that app only, whatever is in front
pub(crate) fn press_return(pid: i32) {
    for down in [true, false] {
        if let Some(e) = Cf::own(unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), 36, down) }) {
            unsafe { CGEventPostToPid(pid, e.0) };
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

pub(crate) const KEY_G: u16 = 5;
pub(crate) const KEY_RETURN: u16 = 36;
pub(crate) const KEY_ESCAPE: u16 = 53;

// a key press as if it came from the keyboard, so it goes to whatever is in front: the
// caller checks that first. the folder window of macOS takes no keys sent to the app
pub(crate) fn press_in_front(key: u16, cmd_shift: bool) {
    const COMMAND: u64 = 1 << 20;
    const SHIFT: u64 = 1 << 17;
    for down in [true, false] {
        if let Some(e) = Cf::own(unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), key, down) }) {
            unsafe {
                CGEventSetFlags(e.0, if cmd_shift { COMMAND | SHIFT } else { 0 });
                CGEventPost(0, e.0);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}
