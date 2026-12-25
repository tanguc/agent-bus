// installer and wizard: .mcp.json, session hooks, the CLAUDE.local.md bootstrap block,
// git excludes

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::fs;
use crate::db::{home_dir, open_db};
use std::collections::HashMap;
use std::io;
use inquire::{InquireError, Select, Text};
use rusqlite::Connection;
use crate::identity::{list_aliases, list_teams, tool_register};
use crate::release;
use std::io::{IsTerminal, Write};
use crate::cli::version_string;

pub(crate) fn session_hook_polls(path: &Path) -> bool {
    let Ok(s) = fs::read_to_string(path) else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return false };
    v["hooks"]["SessionStart"].as_array().map(|entries| entries.iter().any(|entry| {
        entry["hooks"].as_array().map(|hooks| hooks.iter().any(|hook| {
            hook["command"].as_str().map(|cmd| cmd.contains("agent-bus poll")).unwrap_or(false)
        })).unwrap_or(false)
    })).unwrap_or(false)
}

pub(crate) fn session_hook_is_canonical(path: &Path, team: &str, alias: &str) -> bool {
    let Ok(s) = fs::read_to_string(path) else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return false };
    let expected = repo_hook_command(team, alias);
    let commands: Vec<&str> = v["hooks"]["SessionStart"].as_array().into_iter()
        .flatten()
        .flat_map(|entry| entry["hooks"].as_array().into_iter().flatten())
        .filter_map(|hook| hook["command"].as_str())
        .filter(|command| is_repo_bus_hook(command))
        .collect();
    commands.len() == 1 && commands[0] == expected
}

fn global_settings_path() -> PathBuf { home_dir().join(".claude").join("settings.json") }

// merge a "agent-bus doctor --quiet" SessionStart hook into a global settings file,
// preserving every other setting and hook. returns false if it was already there.
fn add_global_hook(path: &Path) -> bool {
    let cmd = "agent-bus doctor --quiet";
    let mut root: Value = fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    if !root.is_object() { root = json!({}); }
    let present = root["hooks"]["SessionStart"].as_array().map(|arr| arr.iter().any(|e| {
        e["hooks"].as_array().map(|h| h.iter().any(|hk|
            hk["command"].as_str().map(|c| c.contains("agent-bus doctor")).unwrap_or(false)
        )).unwrap_or(false)
    })).unwrap_or(false);
    if present { return false; }

    if !root["hooks"].is_object() { root["hooks"] = json!({}); }
    let mut starts = root["hooks"]["SessionStart"].as_array().cloned().unwrap_or_default();
    starts.push(json!({"hooks": [{"type": "command", "command": cmd}]}));
    root["hooks"]["SessionStart"] = json!(starts);
    if path.exists() { let _ = fs::copy(path, path.with_extension("json.bak")); }
    if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
    fs::write(path, serde_json::to_string_pretty(&root).unwrap() + "\n").expect("write global settings.json");
    true
}

pub(crate) fn global_hook_present() -> bool {
    let Ok(s) = fs::read_to_string(global_settings_path()) else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return false };
    v["hooks"]["SessionStart"].as_array().map(|arr| arr.iter().any(|e| {
        e["hooks"].as_array().map(|h| h.iter().any(|hk|
            hk["command"].as_str().map(|c| c.contains("agent-bus doctor")).unwrap_or(false)
        )).unwrap_or(false)
    })).unwrap_or(false)
}

pub(crate) fn cli_install_hook(_flags: &HashMap<String, String>) {
    let path = global_settings_path();
    let existed = path.exists();
    if add_global_hook(&path) {
        println!("● installed global SessionStart hook → {}", path.display());
        println!("  runs `agent-bus doctor --quiet` at every session start — silent unless it finds config drift");
        if existed { println!("  backup: {}", path.with_extension("json.bak").display()); }
    } else {
        println!("• global drift hook already present in {}", path.display());
    }
}

// ---------------------------------------------------------------- installer / wizard
fn prompt(label: &str, default: &str) -> String {
    print!("{} [{}]: ", label, default);
    io::stdout().flush().ok();
    let mut s = String::new();
    io::stdin().read_line(&mut s).ok();
    let s = s.trim();
    if s.is_empty() { default.to_string() } else { s.to_string() }
}

fn choose(label: &str, options: &[&str], default: &str) -> String {
    println!("{}:", label);
    for (i, o) in options.iter().enumerate() {
        println!("  {}. {}{}", i + 1, o, if *o == default { " (default)" } else { "" });
    }
    let pick = prompt("  choose", default);
    if let Ok(n) = pick.parse::<usize>() {
        if n >= 1 && n <= options.len() {
            return options[n - 1].to_string();
        }
    }
    pick
}

pub(crate) fn is_tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

// ctrl-c / esc must leave the wizard, not silently accept the default
fn abort_prompt(err: &InquireError) -> ! {
    match err {
        InquireError::OperationInterrupted => eprintln!("\naborted (ctrl-c) — nothing written."),
        _                                  => eprintln!("\ncanceled — nothing written."),
    }
    std::process::exit(130);
}

fn is_abort(e: &InquireError) -> bool {
    matches!(e, InquireError::OperationInterrupted | InquireError::OperationCanceled)
}

pub(crate) fn ask_select(label: &str, options: &[String], default: &str, help: Option<&str>) -> String {
    if is_tty() {
        let start = options.iter().position(|o| o == default).unwrap_or(0);
        let mut s = Select::new(label, options.to_vec()).with_starting_cursor(start);
        if let Some(h) = help { s = s.with_help_message(h); }
        match s.prompt() {
            Ok(v)                    => v,
            Err(e) if is_abort(&e)   => abort_prompt(&e),
            Err(_)                   => default.to_string(),
        }
    } else {
        let refs: Vec<&str> = options.iter().map(|s| s.as_str()).collect();
        choose(label, &refs, default)
    }
}

pub(crate) fn ask_text(label: &str, default: &str, help: Option<&str>) -> String {
    if is_tty() {
        let mut t = Text::new(label).with_default(default);
        if let Some(h) = help { t = t.with_help_message(h); }
        match t.prompt() {
            Ok(s) if !s.trim().is_empty() => s,
            Ok(_)                         => default.to_string(),
            Err(e) if is_abort(&e)        => abort_prompt(&e),
            Err(_)                        => default.to_string(),
        }
    } else {
        prompt(label, default)
    }
}

pub(crate) fn guess_identity(name: &str) -> (String, String) {
    match name.split_once('-') {
        Some((t, a)) if !t.is_empty() && !a.is_empty() => (t.to_string(), a.to_string()),
        _ => ("default".to_string(), name.to_string()),
    }
}

pub(crate) fn basename(path: &str) -> String {
    PathBuf::from(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "agent".into())
}

pub(crate) fn choose_team(conn: &Connection, default: &str) -> String {
    let teams = list_teams(conn);
    if teams.is_empty() {
        return ask_text("Team (logical group)", default, Some("first team — pick a name (e.g. astrub)"));
    }
    let counts = teams.iter().map(|(t, n)| format!("{}:{}", t, n)).collect::<Vec<_>>().join("  ");
    let create = "+ create a new team".to_string();
    let mut opts: Vec<String> = teams.iter().map(|(t, _)| t.clone()).collect();
    opts.push(create.clone());
    let start = if teams.iter().any(|(t, _)| t == default) { default } else { &create };
    let chosen = ask_select("Team", &opts, start, Some(&format!("existing: {}", counts)));
    if chosen == create {
        ask_text("New team name", default, None)
    } else {
        chosen
    }
}

fn choose_alias(conn: &Connection, team: &str, default: &str) -> String {
    let al = list_aliases(conn, team);
    let help = if al.is_empty() {
        format!("first agent in '{}'", team)
    } else {
        format!("already in '{}': {}", team, al.join(", "))
    };
    let a = ask_text("Alias (this agent's name)", default, Some(&help));
    if al.iter().any(|x| x == &a) {
        println!("note: {}/{} already exists — installing reuses that identity", team, a);
    }
    a
}

// bare `agent-bus`: a folder that already has an identity gets a status card, not
// the setup wizard. `agent-bus setup` still runs the wizard on purpose
pub(crate) fn home() {
    match crate::identity::cwd_identity() {
        Some((team, alias)) => show_identity(&team, &alias),
        None => wizard(),
    }
}

fn identity_source(cwd: &Path) -> &'static str {
    if crate::identity::file_identity(cwd).is_some() {
        crate::identity::AGENT_FILE
    } else if crate::identity::mcp_identity(&cwd.join(".mcp.json")).is_some() {
        ".mcp.json (no .agent-bus yet: run agent-bus doctor --repair)"
    } else {
        "session hook / CLAUDE.local.md (run agent-bus doctor --repair)"
    }
}

fn show_identity(team: &str, alias: &str) {
    let cwd = std::env::current_dir().unwrap_or_default();
    let conn = open_db();
    let row: Option<(Option<String>, Option<i64>)> = conn.query_row(
        "SELECT card, last_seen FROM peers WHERE team=?1 AND alias=?2",
        rusqlite::params![team, alias],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).ok();
    let wake = match crate::wake::wired(&cwd, team, alias) {
        crate::wake::Wired::Yes   => "on",
        crate::wake::Wired::No    => "off (agent-bus wake on)",
        crate::wake::Wired::Stale => "stale (agent-bus wake on)",
    };

    println!("● {}/{}  ({})\n", team, alias, version_string());
    println!("  folder    {}", cwd.display());
    println!("  from      {}", identity_source(&cwd));
    match &row {
        Some((card, seen)) => {
            if let Some(c) = card.as_deref().filter(|c| !c.trim().is_empty()) {
                println!("  card      {}", c);
            }
            let seen = seen.map(crate::cli::ago).unwrap_or_else(|| "never".into());
            println!("  last seen {}", seen);
            println!("  unread    {}", crate::mailbox::unread_count(&conn, team, alias));
        }
        None => println!("  bus       not registered yet (a Claude session here registers it)"),
    }
    println!("  wake      {}", wake);
    let pending = crate::events::pending(&cwd).len();
    if pending > 0 { println!("  events    {} pending (agent-bus events)", pending); }
    println!();
    println!("This folder already has an identity, so setup was skipped.");
    println!("  agent-bus doctor              check the wiring");
    println!("  agent-bus peers --team '*'    who else is on the bus");
    println!("  agent-bus help                all commands");
    println!("To rename it:");
    println!("  agent-bus doctor --team T --as A --repair");
    println!("      rewrites .mcp.json, the session and wake hooks and the instruction block,");
    println!("      then restart the agent session here so it registers the new name.");
    println!("      {}/{} keeps its history; `agent-bus unregister {}/{}` drops it.", team, alias, team, alias);
    println!("To start over:");
    println!("  agent-bus setup               rerun the wizard (replaces the capability card)");
}

pub(crate) fn wizard() {
    println!("◆ agent-bus setup — {}\n", version_string());
    if let Some((t, a)) = crate::identity::cwd_identity() {
        println!("note: this folder is already {}/{}. Applying rewrites its config and", t, a);
        println!("      replaces its capability card. To only rename it, cancel and run");
        println!("      `agent-bus doctor --team T --as A --repair` instead.\n");
    }
    let tool = ask_select(
        "Which tool is this for?",
        &["claude".into(), "codex".into(), "copilot".into()],
        "claude",
        Some("the agent CLI that will run this bus"),
    );
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".into());
    let repo = if tool == "claude" {
        ask_text("Target repo path", &cwd, Some("where to write .mcp.json + CLAUDE.md"))
    } else {
        cwd.clone()
    };
    // re-running setup in a configured folder starts from its current identity
    let same_dir = PathBuf::from(&repo).canonicalize().ok() == PathBuf::from(&cwd).canonicalize().ok();
    let (gt, ga) = crate::identity::cwd_identity()
        .filter(|_| same_dir)
        .unwrap_or_else(|| guess_identity(&basename(&repo)));
    let conn = open_db();
    let team  = choose_team(&conn, &gt);
    let alias = choose_alias(&conn, &team, &ga);
    let card_raw = ask_text(
        "Capability card (optional)",
        "",
        Some("describe what this agent does — shown in 'peers' roster"),
    );
    let card: Option<String> = if card_raw.trim().is_empty() { None } else { Some(card_raw) };

    // confirm screen
    println!("\n  tool:  {}", tool);
    println!("  repo:  {}", repo);
    println!("  id:    {}/{}", team, alias);
    if let Some(ref c) = card { println!("  card:  {}", c); }
    println!();
    let confirm = ask_select(
        "Apply?",
        &["Yes — write config files".into(), "No — cancel".into()],
        "Yes — write config files",
        None,
    );
    if confirm.starts_with("No") {
        println!("aborted — no files written.");
        return;
    }

    apply_install(&tool, &team, &alias, &repo, card.as_deref());
}

pub(crate) fn install(flags: &HashMap<String, String>) {
    if flags.is_empty() { return wizard(); }
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".into());
    let tool = flags.get("tool").cloned().unwrap_or_else(|| {
        ask_select("Which tool is this for?", &["claude".into(), "codex".into(), "copilot".into()], "claude", None)
    });
    let repo = flags.get("repo").cloned().unwrap_or_else(|| {
        if tool == "claude" { ask_text("Target repo path", &cwd, None) } else { cwd.clone() }
    });
    let (gt, ga) = guess_identity(&basename(&repo));
    let conn  = open_db();
    let team  = flags.get("team").cloned().unwrap_or_else(|| choose_team(&conn, &gt));
    let alias = flags.get("alias").cloned().unwrap_or_else(|| choose_alias(&conn, &team, &ga));
    let card  = flags.get("card").map(|s| s.as_str());
    apply_install(&tool, &team, &alias, &repo, card);
}

// .git is a directory in a normal clone, but a file in a worktree or submodule
fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut p = start.canonicalize().ok()?;
    loop {
        if p.join(".git").exists() { return Some(p); }
        if !p.pop() { return None; }
    }
}

// config may live in any directory inside a worktree, not just the repo root —
// nothing install writes depends on .git being a sibling
fn validate_install_target(repo: &str) {
    let canon = PathBuf::from(repo).canonicalize().unwrap_or_else(|_| {
        eprintln!("error: {} does not exist", repo);
        std::process::exit(1);
    });

    if let Ok(home) = std::env::var("HOME") {
        if let Ok(home_canon) = PathBuf::from(home).canonicalize() {
            if canon == home_canon {
                eprintln!("error: refusing to write config files into your home directory");
                eprintln!("       target a specific project repo instead");
                std::process::exit(1);
            }
        }
    }

    match find_git_root(&canon) {
        None => {
            // non-git workspace: still install but warn loudly so .mcp.json / CLAUDE.local.md
            // / .claude/ aren't accidentally committed if the user git-inits this directory
            // later. AGENT_BUS_ALLOW_NO_GIT=1 silences the warning for scripting.
            let silent = std::env::var("AGENT_BUS_ALLOW_NO_GIT").ok().as_deref() == Some("1");
            if !silent {
                eprintln!("warning: {} is not inside a git repository", canon.display());
                eprintln!("         (.mcp.json / CLAUDE.local.md / .claude/ will be written here;");
                eprintln!("          if you `git init` later, exclude them or commit only manually.)");
            }
        }
        Some(root) if root != canon => {
            println!("note: installing into a subdirectory of the repo at {}", root.display());
            println!("      launch Claude Code from {} for this identity to apply", canon.display());
        }
        Some(_) => {}
    }
}

const EXCLUDE_MARK: &str = "# agent-bus (local-only, not committed)";

// resolves through worktrees/submodules, where .git is a file rather than a directory
fn git_exclude_path(root: &Path) -> Option<PathBuf> {
    let out = std::process::Command::new("git")
        .arg("-C").arg(root)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .output()
        .ok()?;
    if !out.status.success() { return None; }
    let raw = String::from_utf8(out.stdout).ok()?;
    let p = PathBuf::from(raw.trim());
    Some(if p.is_absolute() { p } else { root.join(p) })
}

pub(crate) fn is_git_tracked(dir: &Path, file: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C").arg(dir)
        .args(["ls-files", "--error-unmatch", file])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// true if git would ignore this path — honours .gitignore AND .git/info/exclude
pub(crate) fn is_git_ignored(dir: &Path, file: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C").arg(dir)
        .args(["check-ignore", "-q", file])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// keep agent config out of the enclosing repo without touching the tracked .gitignore
pub(crate) fn add_git_excludes(target: &Path) {
    // CLAUDE.md is the user's own file — only our generated artifacts get excluded
    exclude_from_git(target, &[".mcp.json", "CLAUDE.local.md", ".claude/", crate::identity::AGENT_FILE]);
}

pub(crate) fn exclude_from_git(target: &Path, names: &[&str]) {
    let Some(root) = find_git_root(target) else { return };
    let Some(excl) = git_exclude_path(&root) else { return };

    // patterns are anchored to the repo root, so a subfolder install needs its prefix
    let prefix = target.strip_prefix(&root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let pfx = if prefix.is_empty() { String::new() } else { format!("{}/", prefix) };
    let entries: Vec<String> = names.iter().map(|n| format!("/{}{}", pfx, n)).collect();

    let existing = fs::read_to_string(&excl).unwrap_or_default();

    // only ever add lines: an exclude may hide a private file (older versions also
    // excluded CLAUDE.md), and dropping it would expose that file to `git add`
    let missing: Vec<&String> = entries
        .iter()
        .filter(|e| !existing.lines().any(|l| l.trim() == e.as_str()))
        .collect();
    if missing.is_empty() { return; }

    if let Some(parent) = excl.parent() { let _ = fs::create_dir_all(parent); }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') { out.push('\n'); }
    if !out.contains(EXCLUDE_MARK) { out.push_str(&format!("\n{}\n", EXCLUDE_MARK)); }
    for e in &missing { out.push_str(e); out.push('\n'); }

    match fs::write(&excl, out) {
        Ok(()) => {
            // stderr: doctor --repair --json must keep stdout pure json
            eprintln!("excluded agent config via {}", excl.display());
        }
        Err(e) => eprintln!("warning: could not write {}: {}", excl.display(), e),
    }
}

fn apply_install(tool: &str, team: &str, alias: &str, repo: &str, card: Option<&str>) {
    validate_install_target(repo);
    let exe = release::installed_exe();
    match tool {
        "claude"  => install_claude(repo, team, alias, &exe),
        "codex"   => install_codex(team, alias, &exe),
        "copilot" => print_copilot(team, alias, &exe),
        other => {
            eprintln!("unknown tool: {} (use claude|codex|copilot)", other);
            return;
        }
    }
    let card_val = card.map(|s| s.to_string())
        .unwrap_or_else(|| format!("installed for {}", tool));
    let conn = open_db();
    let _ = tool_register(&conn, team, alias, &json!({"card": card_val}));
    println!("registered {}/{} on the bus", team, alias);
}

pub(crate) const BLOCK_START: &str = "<!-- agent-bus-bootstrap -->";

pub(crate) const BLOCK_END:   &str = "<!-- /agent-bus-bootstrap -->";

fn has_block(s: &str) -> bool { s.contains(BLOCK_START) && s.contains(BLOCK_END) }

// returns the text with our block removed; used to migrate a legacy CLAUDE.md
fn strip_block(existing: &str) -> String {
    match (existing.find(BLOCK_START), existing.find(BLOCK_END)) {
        (Some(s), Some(e)) if e > s => {
            let mut out = String::new();
            out.push_str(&existing[..s]);
            out.push_str(&existing[e + BLOCK_END.len()..]);
            out
        }
        _ => existing.to_string(),
    }
}

fn upsert_block(existing: &str, block: &str) -> String {
    let start = BLOCK_START;
    let end   = BLOCK_END;
    if let (Some(s), Some(e)) = (existing.find(start), existing.find(end)) {
        let mut out = String::new();
        out.push_str(&existing[..s]);
        out.push_str(block.trim_end());
        out.push_str(&existing[e + end.len()..]);
        out
    } else {
        format!("{}\n{}\n", existing.trim_end(), block)
    }
}

pub(crate) fn refresh_bootstrap(repo: &Path, team: &str, alias: &str) -> std::io::Result<bool> {
    let path = repo.join("CLAUDE.local.md");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let next = upsert_block(&existing, &bootstrap_block(team, alias));
    if next == existing { return Ok(false); }
    fs::write(path, next)?;
    Ok(true)
}

pub(crate) fn bootstrap_is_canonical(repo: &Path, team: &str, alias: &str) -> bool {
    let path = repo.join("CLAUDE.local.md");
    let Ok(existing) = fs::read_to_string(path) else { return false };
    upsert_block(&existing, &bootstrap_block(team, alias)) == existing
}

fn repo_hook_command(team: &str, alias: &str) -> String {
    // hook output is ambient context; polling here marks mail read before the agent acts
    format!(
        "agent-bus doctor --team {t} --as {a} --quiet; agent-bus doorbell --team {t} --as {a} --once",
        t = team, a = alias
    )
}

fn is_repo_bus_hook(command: &str) -> bool {
    command.contains("agent-bus poll")
        || command.contains("agent-bus doctor")
        || command.contains("agent-bus doorbell")
}

pub(crate) fn wire_session_hook(repo: &str, team: &str, alias: &str) {
    let dir  = PathBuf::from(repo).join(".claude");
    fs::create_dir_all(&dir).ok();
    let path = dir.join("settings.local.json");
    let mut root: Value = if path.exists() {
        serde_json::from_str(&fs::read_to_string(&path).unwrap_or_default()).unwrap_or(json!({}))
    } else {
        json!({})
    };
    if !root.is_object() { root = json!({}); }
    if !root["hooks"].is_object() { root["hooks"] = json!({}); }

    let hook_cmd = repo_hook_command(team, alias);
    let mut starts = Vec::new();
    for mut entry in root["hooks"]["SessionStart"].as_array().cloned().unwrap_or_default() {
        if let Some(hooks) = entry["hooks"].as_array_mut() {
            hooks.retain(|hook| {
                !hook["command"].as_str()
                    .map(is_repo_bus_hook)
                    .unwrap_or(false)
            });
            if hooks.is_empty() { continue; }
        }
        starts.push(entry);
    }
    starts.push(json!({"hooks": [{"type": "command", "command": hook_cmd}]}));

    let next = json!(starts);
    if root["hooks"]["SessionStart"] == next {
        eprintln!("• SessionStart hook already present in {}", path.display());
        return;
    }
    root["hooks"]["SessionStart"] = next;

    fs::write(&path, serde_json::to_string_pretty(&root).unwrap() + "\n").ok();
    // stderr: doctor --repair --json must keep stdout pure json
    eprintln!("wired SessionStart hook in {}", path.display());
}

// older installs put the block in CLAUDE.md, which for a tracked file leaks
// machine-specific paths into git history. pull it back out.
fn migrate_legacy_block(repo: &Path) {
    let cm = repo.join("CLAUDE.md");
    let Ok(existing) = fs::read_to_string(&cm) else { return };
    if !has_block(&existing) { return; }

    let stripped = strip_block(&existing);
    if stripped.trim().is_empty() {
        // agent-bus was the file's only content — it created it, so remove it
        match fs::remove_file(&cm) {
            Ok(())  => println!("removed {} (contained only the agent-bus block)", cm.display()),
            Err(e)  => eprintln!("warning: could not remove {}: {}", cm.display(), e),
        }
        return;
    }

    let cleaned = format!("{}\n", stripped.trim_end());
    match fs::write(&cm, cleaned) {
        Ok(()) => {
            println!("migrated the agent-bus block out of {}", cm.display());
            if is_git_tracked(repo, "CLAUDE.md") {
                println!("      CLAUDE.md is tracked — check `git diff` and commit the removal");
            }
        }
        Err(e) => eprintln!("warning: could not rewrite {}: {}", cm.display(), e),
    }
}

// write/refresh the agent-bus entry in a repo's .mcp.json, preserving other servers
pub(crate) fn write_mcp_config(repo: &str, team: &str, alias: &str, exe: &str) -> PathBuf {
    let mcp_path = PathBuf::from(repo).join(".mcp.json");
    let mut root: Value = if mcp_path.exists() {
        serde_json::from_str(&fs::read_to_string(&mcp_path).unwrap_or_default()).unwrap_or(json!({}))
    } else {
        json!({})
    };
    if !root.is_object()               { root = json!({}); }
    if !root["mcpServers"].is_object() { root["mcpServers"] = json!({}); }
    root["mcpServers"]["agent-bus"] = json!({
        "command": exe, "args": ["serve"],
        "env": {"AGENT_BUS_TEAM": team, "AGENT_BUS_ALIAS": alias}
    });
    fs::write(&mcp_path, serde_json::to_string_pretty(&root).unwrap() + "\n").expect("write .mcp.json");
    mcp_path
}

fn install_claude(repo: &str, team: &str, alias: &str, exe: &str) {
    let before = crate::identity::file_identity(Path::new(repo));
    match crate::identity::write_agent_file(Path::new(repo), team, alias, Some("claude")) {
        Ok(_) => println!("wrote {}", PathBuf::from(repo).join(crate::identity::AGENT_FILE).display()),
        Err(e) => eprintln!("warning: could not write {}: {}", crate::identity::AGENT_FILE, e),
    }
    if let Some((ot, oa)) = before {
        let by = "agent-bus setup / install";
        let ev = if (ot.as_str(), oa.as_str()) == (team, alias) {
            crate::events::NewEvent {
                kind: "setup", by,
                summary: format!("setup ran again for {}/{}", team, alias),
                instructions: "The capability card was replaced by a generic one: call register with a card that says what this agent does. Restart the agent session in this folder to load the rewritten config.".into(),
                side_effects: vec![".agent-bus, .mcp.json, hooks and the instruction block rewritten".into(), "capability card replaced".into()],
                choices: vec![],
            }
        } else {
            let mut e = crate::events::rename_event(&ot, &oa, team, alias, by);
            e.instructions.push_str(" The capability card was replaced by a generic one: call register with a real card after the restart.");
            e
        };
        let _ = crate::events::push(Path::new(repo), ev);
    }
    let mcp_path = write_mcp_config(repo, team, alias, exe);
    println!("wrote {}", mcp_path.display());

    // the bootstrap is per-machine, so it goes in CLAUDE.local.md: loaded right
    // after CLAUDE.md and never committed
    let local = PathBuf::from(repo).join("CLAUDE.local.md");
    refresh_bootstrap(Path::new(repo), team, alias).expect("write CLAUDE.local.md");
    println!("wrote agent-bus bootstrap into {}", local.display());

    migrate_legacy_block(Path::new(repo));

    enable_mcp_setting(repo);
    wire_session_hook(repo, team, alias);
    // new repos get the wake hooks: claude code wakes the session on mail, no monitor
    match crate::wake::set_hooks(Path::new(repo), team, alias, true) {
        Ok(_) => println!("wired the agent-bus wake hooks (undo with `agent-bus wake off`)"),
        Err(e) => eprintln!("warning: could not wire the wake hooks: {} (run `agent-bus wake on` later)", e),
    }
    if std::env::var("AGENT_BUS_NO_GIT_EXCLUDE").is_err() {
        if let Ok(canon) = PathBuf::from(repo).canonicalize() { add_git_excludes(&canon); }
    }
    println!("restart the Claude Code session in {} (no approval prompt — auto-enabled)", repo);
}

fn enable_mcp_setting(repo: &str) {
    let dir  = PathBuf::from(repo).join(".claude");
    fs::create_dir_all(&dir).ok();
    let path = dir.join("settings.local.json");
    let mut root: Value = if path.exists() {
        serde_json::from_str(&fs::read_to_string(&path).unwrap_or_default()).unwrap_or(json!({}))
    } else {
        json!({})
    };
    if !root.is_object() { root = json!({}); }
    let mut names = root["enabledMcpjsonServers"].as_array().cloned().unwrap_or_default();
    if !names.iter().any(|v| v == "agent-bus") {
        names.push(json!("agent-bus"));
    }
    root["enabledMcpjsonServers"] = json!(names);
    fs::write(&path, serde_json::to_string_pretty(&root).unwrap() + "\n").ok();
    println!("auto-approved agent-bus in {}", path.display());
}

fn install_codex(team: &str, alias: &str, exe: &str) {
    let path = home_dir().join(".codex").join("config.toml");
    fs::create_dir_all(path.parent().unwrap()).ok();
    let existing = fs::read_to_string(&path).unwrap_or_default();
    if existing.contains("[mcp_servers.agent-bus]") {
        println!("• {} already has [mcp_servers.agent-bus] (edit by hand to change team/alias)", path.display());
        return;
    }
    let block = format!(
        "\n[mcp_servers.agent-bus]\ncommand = \"{}\"\nargs = [\"serve\"]\nenv = {{ AGENT_BUS_TEAM = \"{}\", AGENT_BUS_ALIAS = \"{}\" }}\n",
        exe, team, alias
    );
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&path).expect("open config.toml");
    write!(f, "{}", block).expect("append config.toml");
    println!("added [mcp_servers.agent-bus] to {}", path.display());
    println!("restart Codex to load it");
}

fn print_copilot(team: &str, alias: &str, exe: &str) {
    println!("Add this MCP server to Copilot's config:");
    println!("  command: {}", exe);
    println!("  args:    [\"serve\"]");
    println!("  env:     AGENT_BUS_TEAM={}  AGENT_BUS_ALIAS={}", team, alias);
    println!("Then call poll() at the start of each turn (Copilot has no background watcher).");
}

// the block names no identity: it points at .agent-bus, so a rename never has to
// rewrite the agent's instruction file. older blocks that carry `identity `team/alias``
// count as drift and doctor --repair swaps them for this one
pub(crate) fn bootstrap_block(_team: &str, _alias: &str) -> String {
    BOOTSTRAP.to_string()
}

// only a pointer: the protocol itself ships as the MCP server's instructions
const BOOTSTRAP: &str = r#"<!-- agent-bus-bootstrap -->
## agent-bus (cross-session coordination)
This repo is on agent-bus; its identity is in `.agent-bus`, changed only through agent-bus commands.
At session start run `agent-bus events` and handle what it lists.
Protocol: the MCP server instructions and `help(topic: "bus")`. Tools missing: run /mcp.
<!-- /agent-bus-bootstrap -->"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::short_id;
    use crate::identity::mcp_identity;
    use crate::ENV_LOCK;

    #[test]
    fn strip_block_removes_only_our_block() {
        let block = bootstrap_block("astrub", "classic");
        let user_doc = "# My project\n\nSome real notes.\n";

        // block appended to a real doc -> doc survives, block gone
        let combined = upsert_block(user_doc, &block);
        assert!(has_block(&combined));
        let stripped = strip_block(&combined);
        assert!(!has_block(&stripped));
        assert!(stripped.contains("Some real notes."));
        assert!(stripped.contains("# My project"));

        // a file that is nothing but the block strips to empty -> caller deletes it
        assert!(strip_block(&block).trim().is_empty());

        // a doc without our block is untouched
        assert_eq!(strip_block(user_doc), user_doc);
    }

    #[test]
    fn find_git_root_walks_up_from_subdir() {
        // installing from a subfolder must resolve to the enclosing worktree
        let root = find_git_root(Path::new("src")).expect("crate root is a git repo");
        assert!(root.join(".git").exists());
        assert!(root.join("Cargo.toml").exists());
        assert!(find_git_root(Path::new("/")).is_none());
    }

    #[test]
    fn add_global_hook_preserves_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("ab-gh-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        // pre-existing unrelated SessionStart hook + other settings must survive
        std::fs::write(&p, r#"{"model":"x","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash other.sh"}]}]}}"#).unwrap();

        assert!(add_global_hook(&p));            // added
        assert!(!add_global_hook(&p));           // idempotent — already there

        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["model"], "x");             // other settings intact
        let arr = v["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(arr.len(), 2);                // existing + ours
        let cmds: Vec<&str> = arr.iter().flat_map(|e| e["hooks"].as_array().unwrap())
            .filter_map(|h| h["command"].as_str()).collect();
        assert!(cmds.iter().any(|c| c.contains("bash other.sh")));
        assert!(cmds.iter().any(|c| c.contains("agent-bus doctor --quiet")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wire_session_hook_removes_polling_duplicates() {
        let dir = std::env::temp_dir().join(format!("ab-sh-{}", short_id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let path = dir.join(".claude/settings.local.json");
        std::fs::write(&path, r#"{
            "hooks":{"SessionStart":[
                {"hooks":[{"type":"command","command":"bash other.sh"}]},
                {"hooks":[{"type":"command","command":"agent-bus poll --team home-infra --as infra-home"}]},
                {"hooks":[{"type":"command","command":"agent-bus poll --team home-infra --as infra-repo"}]},
                {"hooks":[{"type":"command","command":"agent-bus doctor --team sergen --as infra-home --quiet; agent-bus poll --team sergen --as infra-home; agent-bus doorbell --team sergen --as infra-home --once"}]}
            ]},
            "model":"x"
        }"#).unwrap();
        assert!(session_hook_polls(&path));

        wire_session_hook(&dir.to_string_lossy(), "sergen", "site");
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(!session_hook_polls(&path));
        let v: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(v["model"], "x");
        let cmds: Vec<&str> = v["hooks"]["SessionStart"].as_array().unwrap().iter()
            .flat_map(|e| e["hooks"].as_array().unwrap())
            .filter_map(|h| h["command"].as_str())
            .collect();
        assert_eq!(cmds.len(), 2);
        assert!(cmds.contains(&"bash other.sh"));
        assert!(cmds.contains(&repo_hook_command("sergen", "site").as_str()));
        assert!(!cmds.iter().any(|c| c.contains("agent-bus poll")));

        wire_session_hook(&dir.to_string_lossy(), "sergen", "site");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        assert!(session_hook_is_canonical(&path, "sergen", "site"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wire_session_hook_installs_missing_and_replaces_stale_native_hook() {
        let dir = std::env::temp_dir().join(format!("ab-sh-repair-{}", short_id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let path = dir.join(".claude/settings.local.json");

        assert!(!session_hook_is_canonical(&path, "astrub", "client"));
        wire_session_hook(&dir.to_string_lossy(), "astrub", "client");
        assert!(session_hook_is_canonical(&path, "astrub", "client"));
        let installed = std::fs::read_to_string(&path).unwrap();
        wire_session_hook(&dir.to_string_lossy(), "astrub", "client");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), installed);

        std::fs::write(&path, r#"{
            "hooks":{"SessionStart":[
                {"hooks":[{"type":"command","command":"bash other.sh"}]},
                {"hooks":[{"type":"command","command":"agent-bus doctor --team old --as client --quiet; agent-bus doorbell --team old --as client --once"}]}
            ]}
        }"#).unwrap();
        assert!(!session_hook_polls(&path));
        assert!(!session_hook_is_canonical(&path, "astrub", "client"));

        wire_session_hook(&dir.to_string_lossy(), "astrub", "client");
        assert!(session_hook_is_canonical(&path, "astrub", "client"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let commands: Vec<&str> = v["hooks"]["SessionStart"].as_array().unwrap().iter()
            .flat_map(|entry| entry["hooks"].as_array().unwrap())
            .filter_map(|hook| hook["command"].as_str())
            .collect();
        assert!(commands.contains(&"bash other.sh"));
        assert!(!commands.iter().any(|command| command.contains("--team old")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn refresh_bootstrap_replaces_stale_watcher_and_preserves_notes() {
        let dir = std::env::temp_dir().join(format!("ab-bootstrap-repair-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("CLAUDE.local.md");
        std::fs::write(&path, format!(
            "local notes\n\n{}\nMonitor(command: while true; do stat client.flag; sleep 2; done)\n{}\n",
            BLOCK_START, BLOCK_END
        )).unwrap();

        assert!(!bootstrap_is_canonical(&dir, "astrub", "client"));
        assert!(refresh_bootstrap(&dir, "astrub", "client").unwrap());
        assert!(bootstrap_is_canonical(&dir, "astrub", "client"));
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(first.contains("local notes"));
        assert!(first.contains("`.agent-bus`"));
        assert!(!first.contains("identity `"));
        assert!(!first.contains("while true; do stat"));
        assert!(!refresh_bootstrap(&dir, "astrub", "client").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn add_git_excludes_only_adds_lines() {
        let dir = std::env::temp_dir().join(format!("ab-excl-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(["init", "-q"]).status().unwrap().success());
        let dir = dir.canonicalize().unwrap();
        let excl = dir.join(".git/info/exclude");
        // an older install put /CLAUDE.md under our marker; it may hide a private file
        std::fs::write(&excl, format!("# mine\n\n{}\n/.mcp.json\n/CLAUDE.md\n", EXCLUDE_MARK)).unwrap();
        add_git_excludes(&dir);
        let out = std::fs::read_to_string(&excl).unwrap();
        assert!(out.lines().any(|l| l == "/CLAUDE.md"), "kept the old exclude: {}", out);
        assert!(out.lines().any(|l| l == "/.agent-bus"));
        assert_eq!(out.matches(EXCLUDE_MARK).count(), 1);
        add_git_excludes(&dir);
        assert_eq!(std::fs::read_to_string(&excl).unwrap(), out); // idempotent
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_mcp_config_roundtrips_and_preserves_others() {
        let dir = std::env::temp_dir().join(format!("ab-wmc-{}", short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        // pre-existing unrelated server must survive a rewrite
        std::fs::write(dir.join(".mcp.json"),
            r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        let p = write_mcp_config(&dir.to_string_lossy(), "sergen", "infra-home", "/bin/agent-bus");
        assert_eq!(mcp_identity(&p), Some(("sergen".into(), "infra-home".into())));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["agent-bus"]["command"], "/bin/agent-bus");
        assert_eq!(v["mcpServers"]["other"]["command"], "x"); // untouched
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn abort_classifies_ctrl_c_and_esc() {
        // ctrl-c / esc must abort the wizard; anything else falls back to the default
        assert!(is_abort(&InquireError::OperationInterrupted));
        assert!(is_abort(&InquireError::OperationCanceled));
        assert!(!is_abort(&InquireError::NotTTY));
    }

    #[test]
    fn guess_identity_from_repo_name() {
        assert_eq!(guess_identity("astrub-classic"), ("astrub".into(), "classic".into()));
        assert_eq!(guess_identity("astrub-client"),  ("astrub".into(), "client".into()));
        assert_eq!(guess_identity("standalone"),     ("default".into(), "standalone".into()));
    }

    #[test]
    fn install_target_outside_git_writes_with_warning() {
        // non-git workspaces must still be installable — the gate is a warning, not a block.
        let tmp = std::env::temp_dir().join(format!("ab-no-git-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_string_lossy();
        // install never touches the bus home or db, so leave AGENT_BUS_HOME alone:
        // repointing it races every parallel test that writes and reads a flag file
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("AGENT_BUS_ALLOW_NO_GIT", "1");
        install_claude(tmp.to_string_lossy().as_ref(), "sergen", "no-git", &exe);
        std::env::remove_var("AGENT_BUS_ALLOW_NO_GIT");
        assert!(tmp.join(".mcp.json").exists(), ".mcp.json should be written");
        assert!(tmp.join("CLAUDE.local.md").exists(), "CLAUDE.local.md should be written");
        assert!(tmp.join(".claude").join("settings.local.json").exists(), "settings.local.json should be written");
        let mcp: Value = serde_json::from_str(
            &fs::read_to_string(tmp.join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["agent-bus"]["env"]["AGENT_BUS_ALIAS"], "no-git");
        let _ = fs::remove_dir_all(&tmp);
    }
}
