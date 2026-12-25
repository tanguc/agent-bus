# Waking a session without a Monitor

A session learns about new mail through a doorbell. Until now the model armed it itself with Claude Code's Monitor tool. A Monitor dies after 30 minutes, so the model had to poll and re-arm it forever, and an armed Monitor counts as running background work, which keeps `/goal` from finishing.

Claude Code has a hook field, `asyncRewake`, that runs a command hook in the background and starts a turn when the command exits with code 2. agent-bus can use it to wake a session with no Monitor and no model involvement.

## What Claude Code does (tested on 2.1.346)

Sources: the hooks reference (`code.claude.com/docs/en/hooks.md`, sections "Run hooks in the background" and the command hook field table), `strings` on the binary, and experiments in a scratch project driven through tmux with `--model haiku`.

| Question | Answer | Evidence |
|---|---|---|
| Does an `asyncRewake` hook that exits 2 wake an idle interactive session? | Yes, at once, with no user input. | docs: "An `asyncRewake` hook that exits with code 2 wakes an idle session immediately." Experiment: SessionStart hook, `sleep 40; exit 2`, session left idle; a turn started at +40s. |
| What text reaches the model? | stderr, or stdout when stderr is empty, inside a `<system-reminder>`, after a prefix. Default prefix: `Stop hook blocking error from command "<Event>:<source>":`. The terminal shows `Stop hook feedback`. | transcript: `<task-notification><summary>Stop hook feedback</summary></task-notification><system-reminder>Stop hook blocking error from command "SessionStart:startup": <stderr></system-reminder>` |
| Can the prefix be changed? | Yes, two undocumented (`@internal`) fields: `rewakeMessage` replaces the prefix, `rewakeSummary` replaces the one-line terminal summary. | with both set, transcript shows `<summary>agent-bus: new mail</summary>` and `agent-bus mail notice: <stderr>` |
| Timeout? | Enforced on `asyncRewake` hooks (not on plain `async`). Default 600s. At the cap the hook gets SIGTERM, its output is dropped and nothing wakes. A larger `timeout` is honored: 900 let a 660s hook finish and wake. 604800 (7 days) is accepted. | docs: "Claude Code still enforces `timeout` on a hook you run with `asyncRewake`." log: `timeout 20` hook got TERM at 19s, no turn. |
| Exit codes other than 2? | No wake. A hook killed by SIGTERM (143) or exiting 0 with no output adds nothing. | log + pane |
| Which events carry it? | Every command hook event except `Interrupt`. Tested: SessionStart, Stop, UserPromptSubmit, PostToolUse. | docs field table: "Ignored on `Interrupt`" |
| Does a wake turn fire hooks? | Yes. It fires UserPromptSubmit and Stop like a typed prompt. An `asyncRewake` UserPromptSubmit hook therefore loops (wake, new hook, wake...). | log: `ev=UserPromptSubmit` started 1s after each wake |
| Is there a wake limit? | The binary has `hook wake limit reached` and `background hooks hit their wake limit`, but 45 consecutive wakes, 2s apart, with no user input, were all delivered. | chain test: Stop hook exits 2 after 2s for its first 45 runs; 45 wake turns in the transcript |
| Stacked waiters (one spawned per turn while the previous still runs)? | Each runs as its own process; Claude Code does not dedupe. Two waiters both woke the session. Collapsing them is the hook command's job. | `/compact` and `/clear` each started a second SessionStart waiter; both later woke the session |
| Mid-turn exit 2? | Queued: the wake turn starts after the current turn ends. | PostToolUse hook exited 3s into a 7s turn; the wake came as the next turn |
| `/compact` | SessionStart fires again (`source=compact`), same session id. Running hooks survive. | log |
| `/clear` | SessionStart fires (`source=clear`) with a NEW session id. Running hooks of the old id survive and wake the new conversation. | log: `src=clear sid=49e6...` while the `sid=448e...` hook kept running |
| `--resume` | SessionStart fires (`source=resume`), same session id. | log |
| Exit / quit | Running background hooks get SIGTERM. No orphans. | log: `TERM name=stop2` at `/exit` |
| Hook environment | `CLAUDE_CODE_SESSION_ID` and `CLAUDE_PROJECT_DIR` are set and match stdin's `session_id`. | log |
| Does a running `asyncRewake` hook block `/goal`? | No. A goal was set and achieved in one turn while a 660s `asyncRewake` hook was running. | pane: `Goal achieved (2s · 1 turn)` while the hook pid was alive |
| `async` and `asyncRewake` together? | Still wakes on exit 2. Setting both keeps an older Claude Code that predates `asyncRewake` from running the waiter as a blocking hook. | SessionStart hook with both fields, exit 2 after 8s: woke the idle session |
| Which process is the hook's parent? | Claude Code itself when the command is one simple command (`sh -c` execs it); `/bin/sh` for a compound command. `CLAUDE_PID` is set in the hook environment to Claude Code's pid either way. | log: `ppid=27265 pcmd=claude claude_pid=27265` vs `ppid=27281 pcmd=/bin/sh claude_pid=27265` |
| Hot reload | Edits to `.claude/settings.json` hooks apply to the running session. | removed UserPromptSubmit hook stopped firing on the next prompt |

### MCP channels

`notifications/claude/channel` is not usable here. Channels are a research preview, need `--channels` (or `--dangerously-load-development-channels` for a server not on Anthropic's allowlist) on every launch, and need claude.ai or Console authentication. The binary also has `channels are not available on third-party providers`; whether a custom `ANTHROPIC_BASE_URL` counts as third party was not tested. Every session launcher would have to change, so hooks win.

## Consequences for the design

- One waiter process per session, started by hooks, never by the model.
- Start it on SessionStart (startup, resume, clear, compact) and on Stop (after every turn, including wake turns). Not on UserPromptSubmit: there it would see the mail the turn is about to read and loop.
- Stacking is normal (every turn starts one), so a new waiter must take over and the old one must exit 0 quietly.
- `/clear` changes the session id while the old waiter lives on. The waiter must exit 0 when superseded by any newer waiter of the same Claude process, not only of the same session id.
- Ring only for mail the session has not been woken for yet. A model that ignores mail must not be woken again by the same messages on every Stop.
- Set a long `timeout`: a waiter killed at the cap leaves an idle session deaf until the next prompt.

## How agent-bus uses it

`agent-bus wake on` (run in the repo) adds three hooks to `.claude/settings.local.json`, next to the managed SessionStart doctor hook, which stays:

```json
{"type": "command", "command": "agent-bus wait --team acme --as api",
 "async": true, "asyncRewake": true, "timeout": 604800}
```

one under `SessionStart`, one under `Stop`, and `agent-bus wait --busy` under `PostToolBatch` (see [In the middle of a turn](#in-the-middle-of-a-turn)). `agent-bus wake off` removes them, `agent-bus wake` shows the state. `doctor` reports a `wake_hook` check: `ok` when wired, `info` when absent (never added by `--repair`), `warn` when stale, which `--repair` rewires.

`agent-bus wait`:

- reads `session_id` from the hook JSON on stdin and keys its state on the Claude Code process (`CLAUDE_PID`), in `~/.agent-bus/wait/<pid>.json`: the newest waiter's pid, the newest message id it woke the session for, and the session ids this process has had. A new waiter writes its pid there; an older one sees the change at once and exits 0 without output.
- watches the pool mailbox of every remembered session id that joined the pool. After `/clear` the hook gets a new session id while the MCP server keeps its launch id, so both are kept.
- watches the external mailbox when this session may read it: it is the master, or no master is set or running, and nobody else holds the doorbell lock (`<alias>.watcher.pid`). A live Monitor doorbell keeps the lock; a dead holder or this session's previous waiter is taken over.
- exits 2 with `BUS: new mail for acme/api (2 external, 1 in the pool). This is the agent-bus wake hook, not an error: call poll() and act on the messages.` on stderr as soon as there is unread mail newer than the last wake. Mail the model leaves unread does not wake it again; newer mail does.
- rings on every `SessionStart` too (`startup`, `resume`, `/clear`, `/compact`) when unread mail is waiting, so a window opened after a peer wrote to it starts handling that mail without a prompt.
- exits 0 when Claude Code is gone, and Claude Code itself sends SIGTERM to its hooks on exit.
- sleeps until a file it cares about changes, see below.

### In the middle of a turn

A wake that comes during a turn is queued until the turn ends, and an autonomous agent can work for hours in one turn. So Claude Code also runs `agent-bus wait --busy` after every step: `PostToolBatch` fires once when all tool calls of a step are done, right before the next model request. When there is new mail, the hook returns it as `additionalContext`: how much, and the sender and first 140 characters of the last three external messages. The agent decides whether to read it now or at the end. It is told once per batch of mail, subagents are not told, and nothing is marked read.

- The hook writes the time of the step to `~/.agent-bus/wait/<pid>.busy`. A step newer than the running waiter means a turn is going on, and the waiter then doesn't ring: the wake would only add an extra turn behind the current one. The waiter that the next `Stop` starts rings for whatever is still unread.
- Pressing Esc ends a turn without a `Stop`. Ten minutes after the last step the waiter rings again, which is also what happens during a step longer than that.
- A session that was just woken gets a minute to call `poll` before the hook mentions the same mail.
- The hook reads the flag files first and opens the database only when one says there is mail.
- Claude Code waits for this hook, and exit code 2 would stop the turn. The command therefore ends in `|| true`, which also covers an agent-bus too old to know `--busy`, and has a 5 second timeout.

The same files tell a sender what the recipient is doing: `send` returns `recipient` with `idle`, `busy`, `open` or `closed`.

### How a waiter notices mail

A waiter used to scan the db every 2 seconds. It now sleeps on file-change notifications from the OS (`src/watch.rs`) and scans when one arrives. The notification only means "look now": the db scan decides whether there is mail newer than the last wake, as before.

Every send rewrites flag files under `~/.agent-bus/inbox/`, so those are what a waiter watches:

| Path | Why |
|---|---|
| `inbox/<team>/<alias>.flag` | external mail and broadcasts rewrite it in place with the unread count |
| `inbox/<team>~<alias>/<sid>.flag`, one per remembered session id | pool mail and ticket replies rewrite it in place |
| `inbox/<team>/` (entries) | a flag created for the first time, and a ticket reply from an older agent-bus, which creates `<alias>~t-<id>.flag` there |
| `inbox/<team>~<alias>/` (entries) | a session's pool flag created for the first time |
| `wait/` (entries) | a newer waiter renames its state file in, which is the takeover signal |
| the Claude Code process | its exit ends the waiter at once |

A dir watch sees entries added, removed or renamed, not a rewrite of an existing file, so the flags are watched as files too. A dir that doesn't exist yet (a fresh home has no `inbox/<team>~<alias>/`) is watched through its nearest existing parent, whose entry list changes when it gets created. Nothing is created ahead of time, so `clean` sees no empty dirs.

Watches are armed before each scan and waited on after it, so a change that lands during the scan wakes the next wait instead of being lost. Changes within 15 ms of each other count as one (a broadcast rewrites several flags). A change that rings nothing gets one more scan 250 ms later: a sender writing inside a transaction rewrites its flag before the commit makes the row visible.

Without any change a waiter still scans every 30 seconds, so a missed notification costs at most 30 s, and the Claude process check runs at least that often.

Platforms: kqueue (`EVFILT_VNODE` on the paths, `EVFILT_PROC` `NOTE_EXIT` on the Claude pid) on macOS and the BSDs, inotify plus `pidfd_open` on Linux (without pidfd, Linux 5.3 and older, the Claude check falls back to the 30 s scan). Any other platform, or a setup that fails at runtime (out of file descriptors, a filesystem without notifications), falls back to the old 2 s tick.

Measured on macOS with debug builds: mail to wake went from 400 to 1500 ms (mean 950) to 22 to 44 ms (mean 36), counting the sending process. An idle waiter does two scans a minute instead of thirty.

The MCP server serves `WAKE_PROTOCOL` (in `src/mcp.rs`) instead of the Monitor instructions when the repo has wait hooks, and tool results that list doorbells (`pool_join`, `pool_role`, `poll` with `role_changed`) get an empty `doorbells` list and a `wake` note.

The Monitor doorbell is unchanged. Repos without wake hooks, sessions on older binaries and non-Claude clients keep using it.

### Session protocol with wake hooks

This replaces the Monitor paragraph of the MCP instructions:

> Hooks wake this session on new mail: arm no doorbell Monitor, skip doorbell commands in tool results, never CronCreate or ScheduleWakeup for mail. A turn that opens with a hook message holding a BUS: line is mail, not an error.

agent-bus sets the undocumented `rewakeMessage` and `rewakeSummary` fields, so the hook message reaches the model as `agent-bus mail notice: BUS: ...` and the terminal shows `agent-bus: new mail` instead of `Stop hook blocking error` and `Stop hook feedback`. They are internal to Claude Code and could disappear: a release that ignores them brings the default label back, which the protocol text also covers; one that rejects them would need the two fields removed from `wait_hook` in `src/wake.rs` and `agent-bus wake on` rerun in each repo.

## Tested end to end

Interactive session in a scratch repo with the agent-bus MCP server and the wait hooks, Claude Code 2.1.346, no user input between steps:

- mail sent from the CLI to the idle session: woken within 2s (this ran with the old 2s tick), it polled and replied
- `/compact`, then mail: one waiter left running, woken again
- `pool_join` returned `doorbells: []` and the `wake` note
- `/clear`, then a pool message from another session: woken through the pre-clear session id
- `/goal` completed in one turn with the waiter running
- `/exit`: the waiter was gone

## What it should save

From 30 days of transcripts (115 sessions): 73% of doorbell notifications were bare Monitor expiries, 58% of polls came back empty, and re-arm turns made up 54% of cache-write tokens in those sessions at a mean context of 253K.

With wake hooks an idle session takes no turn until mail arrives. Every expiry turn goes away, and with it the poll it triggered, so turns that do happen are for real mail. In sessions that use the bus, roughly half of cache-write tokens should go, with the most savings in long idle sessions: an 85-hour session with 186 expiries costs 186 re-arm turns today and none with hooks. Pool sessions lose their second Monitor and its expiry turns too, and `/goal` stops waiting on an armed doorbell.

What remains: one turn per batch of new mail, and in a repo with no master, a wake for each session that holds a channel (only one holds the external lock).

## Rollout

1. Release a binary with `wait` and `wake` (Claude Code must support `asyncRewake`; 2.1.346 does).
2. `install` wires the hooks for new repos. In existing repos run `agent-bus wake on`, then restart its Claude sessions so their MCP server serves `WAKE_PROTOCOL`. A session still running the old server keeps arming Monitors; the doorbell and the waiter share the external lock, so that is harmless.
3. `doctor --json` shows `wake_hook` per repo.
4. To go back: `agent-bus wake off` and restart the sessions.

Whether `install` and `doctor --repair` should turn wake hooks on for every repo is open; for now it is per repo.
