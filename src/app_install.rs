// agent-bus install-extension: puts the desktop extension into a running Claude app. the
// app has no command for it, only its own windows: install, confirm, team and alias,
// confirm, switch on. running the command is the user's yes to those, so it goes through
// them, and presses nothing in a window that isn't about agent-bus with these very values

use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

pub(crate) const ID: &str = "local.mcpb.tanguc.agent-bus";

// one app that runs: where it is, what it is called and where it keeps its data
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct App { pid: i32, bundle: String, name: String, data: PathBuf }

#[cfg(any(target_os = "macos", test))]
fn data_dir(args: &str, home: &std::path::Path) -> PathBuf {
    match args.split_once("--user-data-dir=") {
        // ps joins the arguments with spaces, and the path has one of its own
        Some((_, rest)) => PathBuf::from(rest.split(" --").next().unwrap_or(rest).trim()),
        None => home.join("Library/Application Support/Claude"),
    }
}

// "gmail" finds "Claude Gmail", "claude" only the app without another name
#[cfg(any(target_os = "macos", test))]
fn pick<'a>(apps: &'a [App], want: Option<&str>) -> Result<&'a App, String> {
    let names = || apps.iter().map(|a| format!("\"{}\"", a.name)).collect::<Vec<_>>().join(", ");
    if apps.is_empty() { return Err("no Claude desktop app is open. open the one you want it in, then run this again".into()); }
    let app = match want {
        Some(w) => {
            let w = w.trim().trim_end_matches(".app").to_lowercase();
            apps.iter().find(|a| { let n = a.name.to_lowercase(); n == w || n.strip_prefix("claude ") == Some(w.as_str()) })
                .ok_or_else(|| format!("no open Claude app is called \"{}\". open now: {}", w, names()))?
        }
        None if apps.len() == 1 => &apps[0],
        None => return Err(format!("several Claude apps are open, name the one you want: {}", names())),
    };
    if apps.iter().filter(|a| a.bundle == app.bundle).count() > 1 {
        return Err(format!("{} runs more than once, and macOS can't tell its copies apart. quit the others first", app.name));
    }
    Ok(app)
}

// the button to press in one of the app's confirmation boxes. None for any other box. it
// lists the values that change: any other value is from a run that stopped halfway
#[cfg(any(target_os = "macos", test))]
fn consent(text: &str, team: &str, alias: &str) -> Option<&'static str> {
    // values come in curly quotes and invisible direction marks
    let t: String = text.chars().filter(|c| !matches!(c, '\u{2066}'..='\u{2069}' | '\u{201c}' | '\u{201d}')).collect();
    let has = |l: &str| t.lines().any(|x| x.trim() == l);
    if has("Do you want to install agent-bus?") { return Some("Install"); }
    if !has("Save these settings for the extension agent-bus?") { return None; }
    let (team, alias) = (format!("Team: {}", team), format!("Alias: {}", alias));
    let mut values = t.lines().map(|l| l.trim()).filter(|l| l.contains(": ")).peekable();
    Some(if values.peek().is_some() && values.all(|l| l == team || l == alias) { "Save" } else { "Cancel" })
}

#[derive(Debug, PartialEq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct Setup { on: bool, team: String, alias: String }

#[cfg(any(target_os = "macos", test))]
fn setup(v: &Value) -> Setup {
    let s = |k: &str| v["userConfig"][k].as_str().unwrap_or("").to_string();
    Setup { on: v["isEnabled"] == true, team: s("team"), alias: s("alias") }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn cli(_: &HashMap<String, String>, _: &[String]) {
    eprintln!("error: the Claude desktop extension is for macOS only so far");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
pub(crate) use mac::cli;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use crate::ax::{self, Element};
    use crate::chat_wake::os::{all, bundles, first_pages, nap, pages, permission_hint, processes, release_apps, running};
    use crate::{chat_wake, db, identity, install};
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};
    use std::{fs, io};

    const FILES: &[(&str, &[u8])] = &[
        ("manifest.json", include_bytes!("../desktop/manifest.json")),
        ("icon.png", include_bytes!("../desktop/icon.png")),
        ("icon.svg", include_bytes!("../desktop/icon.svg")),
        ("server/launch.sh", include_bytes!("../desktop/server/launch.sh")),
        ("LICENSE", include_bytes!("../LICENSE")),
    ];
    const TICK_MS: u64 = 400;
    const STUCK: Duration = Duration::from_secs(20);

    fn die(s: &str) -> ! {
        eprintln!("error: {}", s);
        std::process::exit(1);
    }

    // the same file `task dist` builds, with this binary inside
    fn pack(dir: &Path) -> io::Result<PathBuf> {
        let src = dir.join("ext");
        if dir.exists() { fs::remove_dir_all(dir)?; }
        fs::create_dir_all(src.join("server"))?;
        for (name, body) in FILES { fs::write(src.join(name), body)?; }
        let m = String::from_utf8_lossy(FILES[0].1).replace("\"version\": \"0.0.0\"", concat!("\"version\": \"", env!("CARGO_PKG_VERSION"), "\""));
        fs::write(src.join("manifest.json"), m)?;
        fs::copy(std::env::current_exe()?, src.join("server/agent-bus"))?;
        let out = dir.join(concat!("agent-bus-", env!("CARGO_PKG_VERSION"), ".mcpb"));
        let ok = Command::new("/usr/bin/zip").args(["-qrX"]).arg(&out).arg(".").current_dir(&src).status()?.success();
        if ok { Ok(out) } else { Err(io::Error::other("zip failed")) }
    }

    fn apps() -> Vec<App> {
        bundles().into_iter().map(|(pid, bundle)| {
            let args = Command::new("/bin/ps").args(["-ww", "-o", "args=", "-p", &pid.to_string()]).output().map(|o| o.stdout).unwrap_or_default();
            let name = bundle.rsplit('/').next().unwrap_or("").trim_end_matches(".app").to_string();
            App { pid, name, data: data_dir(&String::from_utf8_lossy(&args), &db::home_dir()), bundle }
        }).collect()
    }

    fn saved(app: &App) -> Option<Setup> {
        if !app.data.join("Claude Extensions").join(ID).join("manifest.json").exists() { return None; }
        let s = fs::read_to_string(app.data.join("Claude Extensions Settings").join(format!("{}.json", ID))).unwrap_or_default();
        Some(setup(&serde_json::from_str(&s).unwrap_or(Value::Null)))
    }

    fn name(e: &Element) -> String {
        let t = e.text("AXTitle");
        if t.is_empty() { e.text("AXDescription") } else { t }
    }

    fn text_of(e: &Element) -> String {
        let mut parts = vec![];
        for x in all(e, &|_, _| true) { for k in ["AXTitle", "AXDescription", "AXValue"] { parts.push(x.text(k)); } }
        parts.join("\n")
    }

    fn to_front(app: &Element) -> bool {
        app.set_flag("AXFrontmost", true);
        for _ in 0..20 {
            if app.flag("AXFrontmost") { return true; }
            nap(100);
        }
        false
    }

    // what is on screen now, and the one next thing to do about it
    fn step(app: &App, el: &Element, team: &str, alias: &str, now: Option<&Setup>) -> Option<&'static str> {
        for b in all(el, &|role, e| role == "AXSheet" || e.text("AXSubrole") == "AXDialog") {
            let Some(label) = consent(&text_of(&b), team, alias) else { continue };
            let ok = all(&b, &|role, e| role == "AXButton" && name(e) == label).into_iter().next()?;
            return ok.perform("AXPress").then_some(match label {
                "Save" => "saved the team and alias",
                "Install" => "installed",
                _ => "cancelled a question left from an earlier run",
            });
        }
        for p in pages(&[app.pid]) {
            let shown = all(&p.page, &|role, _| matches!(role, "AXHeading" | "AXButton" | "AXTextField" | "AXCheckBox"));
            let get = |role: &str, label: &str| shown.iter().find(|e| e.text("AXRole") == role && name(e) == label);
            // titled "Configure agent-bus" right after the install, "agent-bus" later on
            if !["Configure agent-bus", "agent-bus"].iter().any(|h| get("AXHeading", h).is_some()) { continue; }
            if let (Some(t), Some(a), Some(save)) = (get("AXTextField", "Team"), get("AXTextField", "Alias"), get("AXButton", "Save")) {
                for (field, value) in [(t, team), (a, alias)] {
                    if field.text("AXValue") != value { field.set_flag("AXFocused", true); field.set_text("AXValue", value); nap(200); }
                }
                // the app only asks to confirm in a window that has the focus
                if !save.flag("AXEnabled") || !to_front(el) { return None; }
                nap(300);
                return save.perform("AXPress").then_some("filled in the team and alias");
            }
            let press = |label: &str| get("AXButton", label).filter(|b| b.flag("AXEnabled")).map(|b| b.perform("AXPress")).unwrap_or(false);
            match now {
                None => { if press("Install") { return Some("asked the app to install it"); } }
                Some(s) if s.team != team || s.alias != alias => { if press("Configure") { return Some("opened the settings"); } }
                Some(s) if !s.on => {
                    let sw = shown.iter().find(|e| e.text("AXRole") == "AXCheckBox" && name(e).starts_with("Desktop extension"));
                    if sw.map(|e| e.perform("AXPress")).unwrap_or(false) { return Some("switched it on"); }
                }
                Some(_) => {}
            }
        }
        None
    }

    fn names(app: &App, others: &[App], flags: &HashMap<String, String>) -> (String, String) {
        let mine = saved(app).filter(|s| !s.team.is_empty() && !s.alias.is_empty());
        let taken: Vec<Setup> = others.iter().filter(|a| a.pid != app.pid).filter_map(saved).collect();
        let team = match (flags.get("team"), &mine) {
            (Some(t), _) => t.clone(),
            (None, Some(s)) => s.team.clone(),
            (None, None) if install::is_tty() => install::choose_team(&db::open_db(), "default"),
            _ => die("name the team this app joins: agent-bus install-extension --team acme. use the team of the sessions its chats will talk to"),
        };
        let free = |a: &str| !taken.iter().any(|s| s.team == team && s.alias == a);
        let alias = flags.get("as").cloned().or(mine.map(|s| s.alias)).unwrap_or_else(|| {
            let own = format!("desktop-{}", app.name.trim_start_matches("Claude").trim().to_lowercase().replace(' ', "-"));
            if free("desktop") || own == "desktop-" { "desktop".into() } else { own }
        });
        if !free(&alias) { die(&format!("{}/{} is another Claude app already. pick a different name with --as", team, alias)); }
        (team, alias)
    }

    pub(crate) fn cli(flags: &HashMap<String, String>, pos: &[String]) {
        let open = apps();
        let app = pick(&open, pos.first().map(|s| s.as_str())).unwrap_or_else(|e| die(&e)).clone();
        if !ax::trusted() {
            ax::ask_permission();
            permission_hint();
        }
        let (team, alias) = names(&app, &open, flags);
        if [&team, &alias].iter().any(|v| v.is_empty() || v.contains(|c: char| c.is_whitespace() || "/~\"".contains(c))) || identity::is_guest_team(&team) {
            die("a team and an alias have no spaces, / or ~, and tmp is for guests");
        }
        let want = Setup { on: true, team: team.clone(), alias: alias.clone() };
        let works = |tries: usize| (0..tries).any(|i| { if i > 0 { nap(500); } chat_wake::has_server(&processes(), app.pid) });
        if saved(&app).as_ref() == Some(&want) && works(1) {
            println!("● {} has the extension already, as {}/{}", app.name, team, alias);
            return;
        }

        let dir = std::env::temp_dir().join("agent-bus-extension");
        let file = pack(&dir).unwrap_or_else(|e| die(&format!("could not build the extension: {}", e)));
        println!("● setting up the agent-bus extension in {} as {}/{}", app.name, team, alias);
        println!("  its window comes to the front for some seconds. leave it alone until this is done");
        let before = Element::front_app();
        let Some(el) = Element::app(app.pid) else { die("the app is gone") };
        first_pages(&[app.pid]);
        to_front(&el);
        if !Command::new("/usr/bin/open").arg("-a").arg(&app.bundle).arg(&file).status().map(|s| s.success()).unwrap_or(false) {
            die("macOS could not open the extension in the app");
        }
        let mut said = "";
        let mut done = false;
        let mut moved = Instant::now();
        while moved.elapsed() < STUCK {
            nap(TICK_MS);
            let now = saved(&app);
            if now.as_ref() == Some(&want) { done = true; break; }
            if let Some(s) = step(&app, &el, &team, &alias, now.as_ref()) {
                if s != said { println!("  {}", s); moved = Instant::now(); }
                said = s;
                nap(600);
            }
        }
        if done {
            // close the extension's page, the user was somewhere else. it redraws after a save
            for _ in 0..6 {
                nap(500);
                let open = pages(&[app.pid]).iter().any(|p| {
                    let shown = all(&p.page, &|role, e| (role == "AXHeading" && name(e) == "agent-bus") || (role == "AXButton" && name(e) == "Close"));
                    let ours = shown.iter().any(|e| e.text("AXRole") == "AXHeading");
                    if let Some(b) = shown.iter().find(|e| ours && e.text("AXRole") == "AXButton") { b.perform("AXPress"); }
                    ours
                });
                if !open { break; }
            }
        }
        if !running() { release_apps(&[app.pid]); }
        if !done {
            eprintln!("error: {} didn't show the window this expects (its language may not be English)", app.name);
            eprintln!("       finish there by hand: press Install, enter team {} and alias {}, save, and switch it on", team, alias);
            eprintln!("       if no window is open: open -a \"{}\" \"{}\"", app.bundle, file.display());
            std::process::exit(1);
        }
        if let Some(b) = before { b.set_flag("AXFrontmost", true); }
        let _ = fs::remove_dir_all(&dir);
        if !works(20) { die("it is installed, but its server didn't start. see the app's log: ~/Library/Logs/Claude/mcp-server-agent-bus.log"); }
        println!("● done: {} is {}/{}", app.name, team, alias);
        println!("  in a chat, say \"join the bus as my-project\"");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn app(pid: i32, name: &str) -> App {
        App { pid, name: name.into(), bundle: format!("/Applications/{}.app", name), data: PathBuf::new() }
    }

    #[test]
    fn the_profile_comes_from_the_start_options() {
        let h = Path::new("/h");
        assert_eq!(data_dir("/A/Claude --user-data-dir=/h/App Support/Claude-work --flag x", h), Path::new("/h/App Support/Claude-work"));
        assert_eq!(data_dir("/A/Claude --user-data-dir=/h/App Support/Claude-work\n", h), Path::new("/h/App Support/Claude-work"));
        assert_eq!(data_dir("/A/Claude", h), Path::new("/h/Library/Application Support/Claude"));
    }

    #[test]
    fn an_app_is_picked_by_name() {
        let two = [app(1, "Claude"), app(2, "Claude Work")];
        assert_eq!(pick(&two, Some("work")).unwrap().pid, 2);
        assert_eq!(pick(&two, Some("Claude Work.app")).unwrap().pid, 2);
        assert_eq!(pick(&two, Some("claude")).unwrap().pid, 1);
        assert!(pick(&two, Some("home")).unwrap_err().contains("\"Claude Work\""));
        assert!(pick(&two, None).unwrap_err().contains("several"));
        assert_eq!(pick(&two[..1], None).unwrap().pid, 1);
        assert!(pick(&[], None).is_err());
        assert!(pick(&[app(1, "Claude"), app(2, "Claude")], Some("claude")).unwrap_err().contains("more than once"));
    }

    #[test]
    fn only_boxes_about_this_install_are_confirmed() {
        let save = |team: &str| format!("alert\nSave these settings for the extension \u{201c}\u{2068}agent-bus\u{2069}\u{201d}?\n\u{2068}Team\u{2069}: \u{201c}\u{2066}{}\u{2069}\u{201d}\n\u{2068}Alias\u{2069}: \u{201c}\u{2066}desktop\u{2069}\u{201d}\nCancel", team);
        assert_eq!(consent("alert\nDo you want to install agent-bus?\nCancel", "acme", "desktop"), Some("Install"));
        assert_eq!(consent(&save("acme"), "acme", "desktop"), Some("Save"));
        assert_eq!(consent(&save("acme2"), "acme", "desktop"), Some("Cancel"));
        // only what changes is listed
        let one = |l: &str| format!("Save these settings for the extension \u{201c}agent-bus\u{201d}?\nChoose Cancel unless you just pressed Save in this extension’s settings.\n\n{}", l);
        assert_eq!(consent(&one("Alias: \u{201c}desktop\u{201d}"), "acme", "desktop"), Some("Save"));
        assert_eq!(consent(&one("Alias: \u{201c}desktop\u{201d}\nKey: x"), "acme", "desktop"), Some("Cancel"));
        assert_eq!(consent(&one(""), "acme", "desktop"), Some("Cancel"));
        assert_eq!(consent("Do you want to install other?", "acme", "desktop"), None);
        assert_eq!(consent("Delete agent-bus?", "acme", "desktop"), None);
    }

    #[test]
    fn the_saved_settings_say_what_is_left_to_do() {
        assert_eq!(setup(&json!({"isEnabled": false})), Setup { on: false, team: "".into(), alias: "".into() });
        assert_eq!(setup(&json!({"isEnabled": true, "userConfig": {"team": "acme", "alias": "desktop"}})),
            Setup { on: true, team: "acme".into(), alias: "desktop".into() });
        // the id the app gives an extension comes from the manifest
        let m: Value = serde_json::from_str(include_str!("../desktop/manifest.json")).unwrap();
        assert_eq!(ID, format!("local.mcpb.{}.{}", m["author"]["name"].as_str().unwrap(), m["name"].as_str().unwrap()));
        assert!(include_str!("../desktop/manifest.json").contains("\"version\": \"0.0.0\""));
    }
}
