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
