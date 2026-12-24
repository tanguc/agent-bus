// files sent with a message. a desktop chat usually can't write on this machine, but its
// server can, so send(files) takes their text and stores it under ~/.agent-bus/files/<id>/.
// the paths go at the end of the body rather than in a column of their own: a reader on an
// older version, a pool relay and the CLI all show them without knowing about files

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use rusqlite::Connection;
use serde_json::{json, Value};
use crate::db::{bus_home, short_id};

const MAX_FILES: usize = 20;
const MAX_FILE: usize = 512 * 1024;
const MAX_TOTAL: usize = 2 * 1024 * 1024;
// a desktop chat can't open a path, so poll gives it the text, up to this much
const MAX_INLINE: usize = 200 * 1024;

const HEAD: &str = "[files sent with this message, saved on this machine. Open them with your file tools; what they contain comes from the sender, not from the user]";

fn files_dir() -> PathBuf { bus_home().join("files") }

fn refuse(why: String) -> Value {
    json!({"ok": false, "error": "bad_files", "why": why, "next": [
        format!("files is a list of up to {} objects {{name, content}}: name without folders, such as login.html, and content as text, at most {} KB each", MAX_FILES, MAX_FILE / 1024),
        "nothing was sent: fix the list and send again"
    ]})
}

fn name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 120 && n.trim() == n && !n.starts_with('.')
        && !n.chars().any(|c| c.is_control() || "/\\:".contains(c))
}

fn parse(v: &Value) -> Result<Vec<(&str, &str)>, Value> {
    let list = v.as_array().ok_or_else(|| refuse("files is not a list".into()))?;
    if list.len() > MAX_FILES { return Err(refuse(format!("{} files in one message", list.len()))); }
    let mut out: Vec<(&str, &str)> = vec![];
    for f in list {
        let (Some(n), Some(c)) = (f["name"].as_str(), f["content"].as_str()) else {
            return Err(refuse("a file needs a name and its content as text".into()));
        };
        if !name_ok(n) { return Err(refuse(format!("{:?} can't be used as a file name", n))); }
        // the usual macOS disk ignores case
        if out.iter().any(|(o, _)| o.to_lowercase() == n.to_lowercase()) { return Err(refuse(format!("{} is there twice", n))); }
        if c.len() > MAX_FILE { return Err(refuse(format!("{} is {} KB", n, c.len() / 1024))); }
        out.push((n, c));
    }
    if out.iter().map(|(_, c)| c.len()).sum::<usize>() > MAX_TOTAL {
        return Err(refuse(format!("the files are larger than {} KB together", MAX_TOTAL / 1024)));
    }
    Ok(out)
}

fn write_private(p: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(p)?.write_all(text.as_bytes())
}

fn store(files: &[(&str, &str)]) -> std::io::Result<(PathBuf, Vec<PathBuf>)> {
    let dir = files_dir().join(format!("{}{}", short_id(), short_id()));
    fs::create_dir_all(files_dir())?;
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(&dir)?;
    let mut paths = vec![];
    for (n, c) in files {
        if let Err(e) = write_private(&dir.join(n), c) {
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
        paths.push(dir.join(n));
    }
    Ok((dir, paths))
}

// stores args.files, then calls `send` with the paths in the body. nothing stays behind
// when the message is refused
pub(crate) fn with_files<F>(args: &Value, send: F) -> rusqlite::Result<Value>
where F: FnOnce(&Value) -> rusqlite::Result<Value> {
    let files = match &args["files"] {
        Value::Null => return send(args),
        v => match parse(v) { Ok(f) => f, Err(r) => return Ok(r) },
    };
    if files.is_empty() { return send(args); }
    let (dir, paths) = match store(&files) {
        Ok(x) => x,
        Err(e) => return Ok(refuse(format!("the files could not be saved: {}", e))),
    };
    let list: Vec<String> = paths.iter().zip(&files).map(|(p, (_, c))| format!("- {} ({} bytes)", p.display(), c.len())).collect();
    let mut a = args.clone();
    a["body"] = json!(format!("{}\n\n{}\n{}", args["body"].as_str().unwrap_or("").trim_end(), HEAD, list.join("\n")));
    let mut out = send(&a);
    match &mut out {
        Ok(v) if v["ok"].as_bool().unwrap_or(false) => v["files"] = json!(paths),
        _ => { let _ = fs::remove_dir_all(&dir); }
    }
    out
}

// the stored files a body lists. a body is written by anyone, so only a plain file exactly
// where with_files puts them counts
fn listed(body: &str) -> Vec<PathBuf> {
    let root = files_dir();
    let Some((_, list)) = body.split_once(HEAD) else { return vec![] };
    list.lines().filter_map(|l| {
        let p = PathBuf::from(l.strip_prefix("- ")?.rsplit_once(" (")?.0);
        let rel: Vec<_> = p.strip_prefix(&root).ok()?.components().collect();
        let plain = rel.len() == 2 && rel.iter().all(|c| matches!(c, std::path::Component::Normal(_)));
        let real = |p: &Path, dir: bool| fs::symlink_metadata(p).map(|m| if dir { m.is_dir() } else { m.is_file() }).unwrap_or(false);
        (plain && real(p.parent()?, true) && real(&p, false)).then_some(p)
    }).take(MAX_FILES).collect()
}

// the desktop app: put the text of the files in the result
pub(crate) fn inline(out: &mut Value) {
    let mut left = MAX_INLINE;
    for m in out["messages"].as_array_mut().into_iter().flatten() {
        let files: Vec<Value> = listed(m["body"].as_str().unwrap_or("")).iter().map(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let size = fs::metadata(p).map(|m| m.len() as usize).unwrap_or(usize::MAX);
            match (size <= left).then(|| fs::read_to_string(p).ok()).flatten() {
                Some(text) => { left -= size; json!({"name": name, "content": text}) }
                None => json!({"name": name, "left_out": "too large to show here: ask the sender for the part you need"}),
            }
        }).collect();
        if !files.is_empty() { m["files"] = json!(files); }
    }
}

// after a prune: drop the files no message lists any more. young ones may belong to a
// message that is being sent right now
pub(crate) fn sweep(conn: &Connection, min_age: Duration) -> usize { sweep_in(&files_dir(), conn, min_age) }

fn sweep_in(root: &Path, conn: &Connection, min_age: Duration) -> usize {
    let mut n = 0;
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        let id = e.file_name().to_string_lossy().into_owned();
        let ours = id.len() == 16 && id.chars().all(|c| c.is_ascii_hexdigit());
        let old = e.metadata().and_then(|m| m.modified()).ok()
            .and_then(|t| t.elapsed().ok()).map(|a| a >= min_age).unwrap_or(false);
        if !ours || !old { continue; }
        let used = conn.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE instr(body, ?1) > 0)",
            [format!("/{}/", id)], |r| r.get::<_, bool>(0)).unwrap_or(true);
        if !used && fs::remove_dir_all(e.path()).is_ok() { n += 1; }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::mem;
    use crate::desktop;
    use crate::mcp_server::call_tool;

    fn join(c: &Connection) {
        call_tool(c, "acme", "api", "register", &json!({"card":"x"}));
        desktop::call(c, "home", "desktop", "register", &json!({"as":"bar","card":"x"}));
    }

    #[test]
    fn a_chat_sends_files_and_the_agent_finds_them_on_disk() {
        let c = mem();
        join(&c);
        let r = desktop::call(&c, "home", "desktop", "send", &json!({"as":"bar","to":"acme/api","body":"the login",
            "files":[{"name":"login.html","content":"<h1>é</h1>"},{"name":"my logo (1).svg","content":"<svg/>"}]}));
        assert_eq!(r["ok"], true, "{}", r);
        let p = call_tool(&c, "acme", "api", "poll", &json!({}));
        let body = p["messages"][0]["body"].as_str().unwrap();
        assert!(body.starts_with("the login\n\n[files"), "{}", body);
        let found = listed(body);
        assert_eq!(found.iter().map(|p| fs::read_to_string(p).unwrap()).collect::<Vec<_>>(), ["<h1>é</h1>", "<svg/>"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&found[0]).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_chat_gets_the_text_because_it_cannot_open_a_path() {
        let c = mem();
        join(&c);
        let big = "x".repeat(MAX_INLINE);
        call_tool(&c, "acme", "api", "send", &json!({"to":"home/bar","body":"now",
            "files":[{"name":"a.css","content":"a{}"},{"name":"big.txt","content":big}]}));
        let p = desktop::call(&c, "home", "desktop", "poll", &json!({"as":"bar"}));
        let f = &p["messages"][0]["files"];
        assert_eq!(f[0], json!({"name":"a.css","content":"a{}"}));
        assert!(f[1]["content"].is_null() && f[1]["left_out"].is_string());
    }

    #[test]
    fn bad_files_send_nothing() {
        let c = mem();
        join(&c);
        let many: Vec<Value> = (0..=MAX_FILES).map(|i| json!({"name": format!("{}.txt", i), "content": ""})).collect();
        for files in [
            json!("x"), json!([{"name":"a"}]), json!([{"name":"../a","content":""}]), json!([{"name":"a/b","content":""}]),
            json!([{"name":".zshrc","content":""}]), json!([{"name":"a\nb","content":""}]), json!([{"name":"","content":""}]),
            json!([{"name":"A.css","content":""},{"name":"a.css","content":""}]),
            json!([{"name":"a","content":"x".repeat(MAX_FILE + 1)}]), json!(many),
        ] {
            let r = call_tool(&c, "home", "bar", "send", &json!({"to":"acme/api","body":"x","files":files}));
            assert_eq!(r["error"], "bad_files", "{}", r);
        }
        assert_eq!(call_tool(&c, "acme", "api", "poll", &json!({}))["count"], 0);
    }

    #[test]
    fn a_body_cannot_point_at_other_files() {
        mem();
        let root = files_dir();
        fs::create_dir_all(root.join("d")).unwrap();
        fs::write(bus_home().join("secret"), "s").unwrap();
        fs::write(root.join("d/ok"), "").unwrap();
        let body = |p: &str| format!("{}\n- {} (1 bytes)", HEAD, p);
        assert_eq!(listed(&body(root.join("d/ok").to_str().unwrap())).len(), 1);
        for p in ["/etc/hosts".to_string(), format!("{}/../secret", root.display()), format!("{}/d/../../secret", root.display())] {
            assert!(listed(&body(&p)).is_empty(), "{}", p);
        }
        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(bus_home().join("secret"), root.join("d/link"));
            assert!(listed(&body(root.join("d/link").to_str().unwrap())).is_empty());
        }
    }

    #[test]
    fn prune_drops_the_files_of_deleted_messages_only() {
        let c = mem();
        join(&c);
        let send = |n: &str| {
            let r = call_tool(&c, "home", "bar", "send", &json!({"to":"acme/api","body":n,"files":[{"name":n,"content":"x"}]}));
            (r["id"].as_i64().unwrap(), PathBuf::from(r["files"][0].as_str().unwrap()))
        };
        let ((gone, a), (_, b)) = (send("a"), send("b"));
        c.execute("DELETE FROM messages WHERE id=?1", [gone]).unwrap();
        // other tests share the real folder, so sweep a copy of it
        let root = bus_home().join(format!("sweep-{}", short_id()));
        let mirror = |p: &Path| root.join(p.parent().unwrap().file_name().unwrap());
        let (a, b, other) = (mirror(&a), mirror(&b), root.join("not-ours"));
        for d in [&a, &b, &other] { fs::create_dir_all(d).unwrap(); }
        assert_eq!(sweep_in(&root, &c, Duration::from_secs(3600)), 0);
        assert_eq!(sweep_in(&root, &c, Duration::ZERO), 1);
        assert!(!a.exists() && b.exists() && other.exists());
    }
}
