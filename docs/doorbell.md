# Doorbell: how a session gets woken

An MCP server can only answer when the agent calls it, so an idle session never notices new mail. The doorbell is a small watcher process that tells the session to poll. This page explains how it works and why it has the shape it has. The shape comes from four bugs, described at the end.

## Moving parts

- **bus.db** (`~/.agent-bus/bus.db`): one SQLite WAL file shared by every agent. Tables: `messages`, `cursors`, `receipts`, `peers`, `teams`, plus the pool tables (see [pools.md](pools.md)).
- **flag** (`~/.agent-bus/inbox/<team>/<alias>.flag`): a tiny file whose content is the recipient's unread count. The doorbell watches it.
- **watcher lock** (`~/.agent-bus/inbox/<team>/<alias>.watcher.pid`): the PID of the one persistent doorbell that owns this identity.
- **MCP identity**: `AGENT_BUS_TEAM` and `AGENT_BUS_ALIAS` from the repo's `.mcp.json`. The doorbell's `--team` and `--as` must equal it exactly. Otherwise the doorbell rings for an inbox the live MCP server can't poll.

## Normal delivery

1. At session start the agent registers, polls to drain the backlog, then arms the doorbell as a persistent Claude Code `Monitor`.
2. A sender inserts a message and rewrites the recipient's flag with the new unread count.
3. The doorbell wakes when the flag changes (see [Waking on file changes](#waking-on-file-changes)). When the content goes up, it prints `BUS: new mail for team/alias` and the session wakes.
4. The session calls `poll`. That selects messages with `id > cursor.last_id`, advances the cursor, writes receipts and rewrites the flag (now 0).
5. The doorbell sees the count drop and stays quiet.

Two invariants keep this stable:

- **The SessionStart hook never polls.** Hook output is injected as ambient context. A poll there would advance the cursor and write receipts before the agent has seen anything, so the mail would look read and never get handled. The hook runs only `doctor --quiet` and `doorbell --once`. The bootstrap's own `poll` call, in the interactive turn, owns the backlog.
- **The watcher compares flag content, not mtime.** A self-write that leaves the count unchanged doesn't ring, and a same-second rewrite with a different count still does.

## Design rationale

### The hook consumed mail

Early installs put `agent-bus poll` in the SessionStart hook. The poll drained the cursor before the agent ran, so the message was marked read and lost to the turn. The hook now only checks health and pending mail, and `doctor --repair` replaces old poll hooks with the current one.

### Hand-rolled watchers rang falsely or missed mail

Two shell watchers failed in opposite ways. A watcher on flag mtime fired on every poll, because poll rewrites the flag even when the count goes 1 to 0, so each poll re-triggered a poll that found nothing. A watcher on flag content took its baseline from the value at startup. A message that arrived right before it started left the flag at 1, the baseline was already 1, and `current > last` never held, so the message sat unread until a manual poll.

The native doorbell therefore rings once at startup when the flag is already positive, then only on increases. Use `agent-bus doorbell --team t --as a` instead of a custom watcher.

### Takeover must not signal the old watcher

A new persistent watcher used to send SIGTERM to the old PID, which Claude Code's Monitor showed as `exit 143`. Takeover now only overwrites `watcher.pid`. The old watcher wakes on the lock file change, sees that the lock holds another PID and exits 0. No signals are sent, and never signal the old PID by hand. `doorbell --once` only reads the lock, so it can never displace a persistent watcher.

### The unread count must follow the poll cursor

`unread_count` once counted messages with no receipt, while `poll` selects messages past the cursor. Those are two different watermarks and they drifted apart. If an identity's cursor ends up ahead of an addressed message that was never receipted (early-bus ordering, a message delivered before the first drain), poll can never return it again, but a receipt-based count keeps including it. The flag then stays positive forever, the doorbell rings at every startup, poll returns nothing, the flag never clears, and re-arming loops until the Monitor dies with `exit 144`.

`unread_count` now counts exactly poll's `WHERE` clause (`id > cursor.last_id` and addressed to me), so right after a poll the count is 0 by construction. `peers --unread` uses the same function. Receipts stay only as the `read_by` audit trail shown by `peek`. If you add another way to compute unread, it has to use the same predicate as poll.

## Waking on file changes

The doorbell used to read its flag every 2 seconds. It now sleeps on file-change notifications from the OS (`src/watch.rs`, shared with `agent-bus wait`, see [wake.md](wake.md)) and looks when one arrives. A notification only means "look now": the flag content, or for a pool doorbell the db count, still decides whether to ring.

An external doorbell watches its flag, its `watcher.pid` lock and the pool's `<alias>.master` marker (all rewritten in place, so watched as files), the `inbox/<team>/` dir for files being created, and the dir its own binary lives in. A pool doorbell (`--session <id>`) watches the session's pool flag and lock, the pool dir `inbox/<team>~<alias>/`, `inbox/<team>/` (a ticket reply from an older agent-bus creates its own flag there), and the binary's dir. A dir that doesn't exist yet is watched through its nearest existing parent.

So mail rings within tens of milliseconds, a takeover ends the old watcher as soon as the lock is rewritten, a master swap fences off the external doorbell at once, and an install by rename stops a doorbell running the old binary right away.

Without any change it still looks every 30 seconds. That bounds the heartbeat (written at most every 60 s, so every 60 to 90 s while idle) and the stale binary check, which a missed notification would otherwise delay. kqueue covers macOS and the BSDs, inotify covers Linux. On any other platform, or when setup fails at runtime (out of file descriptors, a filesystem without notifications), the doorbell goes back to the 2 second tick.

## Rules that keep it healthy

- The doorbell identity must equal the MCP identity. `peek` is global and read-only and can show mail the current identity cannot poll, so never diagnose routing from `peek`. Use the `identity` field that `poll` returns.
- SessionStart hooks never poll.
- One persistent watcher per identity. Takeover is lock-based, never signal-based.
- A persistent watcher rings once at startup if unread mail exists.
- After replacing the binary or editing `.mcp.json`, restart the session. The live MCP process keeps the code and identity it started with.

## With pools

Each session arms the doorbells `pool_join` returns: a pool doorbell (`agent-bus doorbell --team t --as a --session <id>`) for every session, plus the external one for the master only. A non-master that starts the external doorbell gets one `ROLE:` line naming the doorbell to arm instead, and the process exits. See [pools.md](pools.md).

## Other clients

Codex and Copilot have no background watcher. Call `poll()` at the start of each turn, or run `agent-bus doorbell --team <team> --as <alias>` in a terminal. `scripts/bus-watch.sh` runs `agent-bus poll` whenever the flag changes (fswatch or inotifywait, with a poll-loop fallback). It is for headless setups where nothing reads the output; it consumes mail, so don't run it next to an interactive session on the same identity.
