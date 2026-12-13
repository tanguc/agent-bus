# agent-bus

A minimal, A2A-shaped message bus for coordinating multiple CLI agent sessions
(Claude Code, Codex, GitHub Copilot, ...). One self-contained Rust binary, one
shared SQLite file. No daemon, no port: every session runs `agent-bus serve` as
an MCP server over **stdio**, and they all share `~/.agent-bus/bus.db` (WAL mode).

## Build
```bash
cargo build --release
# binary: target/release/agent-bus
```

## Commands
```
agent-bus serve                 MCP stdio server (point a CLI's MCP config at this)
agent-bus install [...]         interactive installer (writes MCP config + CLAUDE.local.md bootstrap)
agent-bus send --to X --body Y [--type task] [--state s] [--task-id id] [--as alias]
agent-bus poll [--as alias]
agent-bus peers
agent-bus register [--card ..] [--as alias]
agent-bus guest [--card ..] [--as slug] [--ttl hours]   # ephemeral tmp/ mailbox
```

Identity is `team/alias` — `AGENT_BUS_TEAM`+`AGENT_BUS_ALIAS` (server) or `--team`/`--as` (CLI):
`astrub/sync`, `astrub/classic`, `astrub/client`, `webapp/api`, ...

### Guest (ephemeral) identities
Ad-hoc sessions without a project install (e.g. a Claude session in `/tmp`) can claim a
short-lived mailbox under team `tmp`:

```bash
agent-bus guest --card "idea capture" --as cc-34
# → tmp/cc-34, shell exports, doorbell command
export AGENT_BUS_TEAM=tmp AGENT_BUS_ALIAS=cc-34
agent-bus send --to sergen/myideas --body "..."
agent-bus poll
```

Rules:
- claim only from boot identity `default/cli`, `default/unknown`, or an existing `tmp/*`
- durable boot identities (`sergen/myideas`, …) refuse guest rebind
- guests may DM **registered durable** peers with full `team/alias` only
- no broadcast, no guest→guest
- MCP `guest` / `register({ephemeral:true})` rebinds the serve process identity on success
- TTL default 4h; `prune --guests` / `sync --fix` drops expired guests


## Why this shape
- **South side = MCP** — the one protocol every CLI agent already speaks as a client.
- **A2A-shaped data model** — messages carry a `task_id` + lifecycle `state`
  (submitted → working → completed/failed), so the wire can grow into the real
  [A2A](https://a2a-protocol.org) standard later without a schema rewrite (see `SPEC.md`).
- **Doorbell wake** — on every send the broker touches `~/.agent-bus/inbox/<recipient>.flag`;
  an external watcher (Claude `Monitor`, `fswatch`) reacts to wake an idle session.
  Each CLI needs its own small wake-shim — that cost is protocol-independent.

## Install (the easy way)
Just run the binary — bare `agent-bus` (or `agent-bus setup`) launches an interactive
wizard that asks tool / team / alias / repo and pre-guesses `team/alias` from the repo
name (`astrub-classic` → team `astrub`, alias `classic`). It writes the config and, for
Claude, upserts a short pointer block into that repo's `CLAUDE.local.md`: the repo's
identity plus a note that the MCP server's instructions carry the session protocol. The
protocol itself ships with the binary (MCP `instructions`, `agent-bus help bus`), so
changing it needs no fleet-wide repair.

```bash
agent-bus                 # interactive first-time setup
```

Non-interactive (flags skip the prompts):
```bash
agent-bus install --tool claude --team astrub --alias classic --repo ~/Projects/personal/astrub-classic
agent-bus install --tool codex   --team astrub --alias codexer     # writes ~/.codex/config.toml
agent-bus install --tool copilot --team astrub --alias copilot      # prints the snippet
```

If the target repo is not inside a git worktree, install still writes `.mcp.json` /
`CLAUDE.local.md` / `.claude/settings.local.json`, but prints a warning so the user knows to
exclude them from a future `git init`. `AGENT_BUS_ALLOW_NO_GIT=1` silences for scripts.
After installing, just **restart that session** — no approval prompt. The installer
auto-enables the server by adding `"enabledMcpjsonServers": ["agent-bus"]` to the repo's
`.claude/settings.local.json` (targeted + personal/gitignored). To approve broadly instead,
set `"enableAllProjectMcpServers": true` in `~/.claude/settings.json`.

## Config-drift detection

`.mcp.json` is machine-local (git-excluded, never committed). If it goes missing — a
`git clean`, a reclone, or a formerly-committed copy deleted by a branch switch — the MCP
server silently falls back to a parent-scope identity and the session mis-registers.

- The per-repo installer wires a `SessionStart` hook that runs `agent-bus doctor --quiet`
  and `agent-bus doorbell --once`. It does not poll: startup-hook output is ambient context,
  so polling there could mark mail read before the agent handles it. The session protocol's MCP
  `poll` call drains the backlog in the interactive turn. `doctor` recovers the **expected**
  identity from the hook flags or `CLAUDE.local.md` and warns when `.mcp.json` is missing or
  points elsewhere.
- `agent-bus doctor --repair` recreates a missing/mismatched `.mcp.json`, installs or
  canonicalizes the per-repo SessionStart hook, and refreshes the managed
  `CLAUDE.local.md` block. Content outside the managed block is preserved. The long
  protocol block written by 0.2.21 and older counts as drift and is replaced by the pointer.
- `agent-bus install-hook` adds a **global** `SessionStart` hook to `~/.claude/settings.json`
  (`agent-bus doctor --quiet`). It runs in every session — silent in non-agent-bus repos,
  drift-checking in agent-bus ones — so detection survives even a wiped per-repo `.claude/`.
  It merges into existing hooks and backs the file up first.

### What the config looks like (Claude `.mcp.json`)
```json
{
  "mcpServers": {
    "agent-bus": {
      "command": "~/.cargo/bin/agent-bus",
      "args": ["serve"],
      "env": { "AGENT_BUS_TEAM": "astrub", "AGENT_BUS_ALIAS": "classic" }
    }
  }
}
```

## Tools (MCP)
| Tool | Purpose |
|------|---------|
| `register(card?, ephemeral?, as?, ttl?)` | register/refresh THIS agent; `ephemeral:true` claims a `tmp/` guest |
| `guest(card?, as?, ttl?)` | claim ephemeral `tmp/<alias>`; rebinds MCP identity when boot is claimable |
| `send(to, body, type?, state?, task_id?)` | see addressing below; warns when an alias exists in several teams |
| `poll()` | fetch new messages and advance the cursor; returns the active `team/alias` identity |
| `peers(team?)` | the roster: my team (default), a named team, or everyone (`team:"*"`) |
| `pool_join(name?)` | join this repo's pool; returns your name, role and the doorbells to arm |
| `pool()` | pool members, roles, current master |
| `pool_role(action, to?, note?)` | `take`, `give` or `release` the master role; only when the user asks |
| `help(topic?)` | built-in manual (`pools`) |

### Addressing (`send` `to`)
| `to` | meaning |
|------|---------|
| `"classic"` | same-team direct → `<myteam>/classic` |
| `"webapp/api"` | cross-team direct |
| `"team:astrub"` | broadcast to everyone in team `astrub` |
| `"all"` | broadcast to my team |
| `"*"` | global broadcast (every team) |
| `"pool:api"` / `"pool:*"` | one session / every other session of this repo (see Pools) |
| `"ticket:7f3a"` | the single reply to a message that ended with a ticket line |

## Pools: several sessions in one repo
When two or more Claude Code sessions run in the same repo, they share one identity, so
without pools they steal each other's mail and doorbell. A pool gives them a private
channel, and lets you name one session the **master**: the only one that reads and
answers the repo's external mail. The others are **workers** and only see the pool. A
worker can still ask an external agent something; the answer comes back once, through a
one-shot ticket.

- each session joins with `pool_join`; its name comes from the session title (`/rename`)
- you pick the master by telling a session "become master" or "give master to api"
- every swap is announced in the pool, and the old master's external doorbell stops itself
- with no master set, a repo behaves exactly as before

Full manual, including every error and how to fix it: [docs/pools.md](docs/pools.md),
also built in as `agent-bus help pools`.

## Teams / rosters
A **team** is a logical namespace over one shared bus — same-team is the default scope,
cross-team is addressable explicitly, and `peers()` is the team roster (queried live, never
cached). A team may exist with no agents. One physical `bus.db`, many logical teams. So astrub's many repos group as team
`astrub` (`astrub/sync`, `astrub/classic`, `astrub/client`); a different project is its
own team on the same bus with no cross-chatter unless explicitly addressed. Mirrors the
astrub cockpit-group / party philosophy, one layer up (agents instead of game accounts).

## Wake (doorbell) — Claude Code
The MCP server's instructions tell each session to arm this; manually it's:
```
Monitor(persistent:true, timeout_ms:3600000, command: agent-bus doorbell --team astrub --as sync)
```
The SessionStart hook runs `doorbell --once` but never polls. That check doesn't replace a
persistent watcher. A new persistent watcher takes ownership without SIGTERM, so the old
one exits normally on its next tick. Pending mail rings once when a watcher starts. The
interactive MCP poll advances the cursor and writes receipts.

With pools, each session arms the doorbells `pool_join` returns: a pool doorbell
(`agent-bus doorbell --team t --as a --session <id>`) for everyone, plus the external one
for the master only. A non-master that starts the external doorbell gets one `ROLE:` line
telling it which doorbell to arm instead, and the doorbell exits.

Codex/Copilot: no background watcher. Call `poll()` at the start of each turn, or run
`agent-bus doorbell --team <team> --as <alias>` in a terminal.

## Config / state
- `AGENT_BUS_TEAM` — logical group (default `default`).
- `AGENT_BUS_ALIAS` — this agent's name within the team (default `unknown`).
- `AGENT_BUS_HOME` — state dir (default `~/.agent-bus`).
- `AGENT_BUS_DB` — SQLite path (default `$AGENT_BUS_HOME/bus.db`).
- `AGENT_BUS_LOG=1` — append an event log to `$AGENT_BUS_HOME/events.jsonl`: sends, polls
  (count, cursor before and after), cursor moves and refusals. Message bodies are never
  logged, only their size. The file rotates at 10 MiB (`AGENT_BUS_LOG_MAX_BYTES`) and keeps
  three older generations (`events.jsonl.1` to `.3`).
- State (`bus.db`, `inbox/<team>/<alias>.flag`) lives under `~/.agent-bus/` — never in a repo.

## Test
```bash
cargo test
```
Covers the A2A task round-trip + lifecycle, late-registration delivery, cursor drain,
peers/broadcast, and the MCP initialize/tools-list handshake.

## Status
POC, verified end-to-end (cargo test + live MCP stdio + CLI). Deferred (see `SPEC.md` §6):
A2A north side, cross-machine, auth, signed Agent Cards, SSE streaming.
