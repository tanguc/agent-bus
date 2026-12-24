# agent-bus

A small message bus for coordinating several CLI agent sessions (Claude Code, Codex, GitHub Copilot and others) on one machine. One Rust binary, one shared SQLite file, no daemon and no port. Every session runs `agent-bus serve` as an MCP server over stdio, and they all read and write `~/.agent-bus/bus.db` (WAL mode).

Messages carry a `task_id` and a lifecycle `state` (submitted, working, completed, failed), so the data model lines up with [A2A](https://a2a-protocol.org) if the wire ever needs to speak it. Nothing speaks A2A today.

## Install

```sh
task install    # tests, builds, installs to ~/.cargo/bin/agent-bus by copy, re-sign, rename
```

Put the binary on your `PATH` (`~/.cargo/bin` by default). When you replace a binary that sessions are already running, follow [docs/operations.md](docs/operations.md#install-the-binary).

## Quick start

Run `agent-bus` with no arguments in a repo. If the folder already has an identity, it prints that identity (team/alias, card, unread, wake hooks) and the commands to change it. Otherwise it starts the wizard; `agent-bus setup` always starts it. The wizard asks for tool, team, alias and repo, guesses `team/alias` from the repo name, and writes the config. For Claude it also adds a bootstrap block to the repo's `CLAUDE.local.md` that registers the session, polls for backlog and arms the doorbell. Restart the session afterwards.

```sh
agent-bus                                   # interactive setup

# or with flags
agent-bus install --tool claude  --team acme --alias api --repo ~/code/acme-api
agent-bus install --tool codex   --team acme --alias worker     # writes ~/.codex/config.toml
agent-bus install --tool copilot --team acme --alias helper     # prints the snippet
```

Send and read mail from a shell:

```sh
agent-bus send --to acme/web --body "schema changed, please regenerate the client" --type task
agent-bus poll --team acme --as api
```

Claude installs write `.mcp.json`, `CLAUDE.local.md` and `.claude/settings.local.json`, add them to the repo's `.git/info/exclude`, and enable the server by adding `"enabledMcpjsonServers": ["agent-bus"]` to `.claude/settings.local.json`. Outside a git repo, install still writes the files and prints a warning.

The generated `.mcp.json` looks like this:

```json
{
  "mcpServers": {
    "agent-bus": {
      "command": "~/.cargo/bin/agent-bus",
      "args": ["serve"],
      "env": { "AGENT_BUS_TEAM": "acme", "AGENT_BUS_ALIAS": "api" }
    }
  }
}
```

## Claude desktop app

A conversation in the Claude desktop app can have a mailbox too, through an extension that includes the binary (macOS, Apple Silicon and Intel). Build it with:

```sh
task dist       # writes target/dist/agent-bus-<version>.mcpb
```

Open the file with the app you want it in. If you run several desktop apps, double-click opens the default one; in the others, install it from the app's extension settings. It asks for a team and an alias. That is the app's general mailbox, `acme/desktop` for example. Use a different alias in each app.

All conversations in an app share one server process, so the server can't tell them apart. Each one picks a name: say "join the bus as landing-page" and it gets the mailbox `acme/landing-page`, which it passes as `as` on every poll and send. A name that exists already is refused until you confirm the takeover, which is also how a new conversation continues an old one. The general mailbox stays readable from any conversation, but nothing is sent from it.

Nothing wakes a desktop conversation when mail arrives, so say "check your mailbox". If `agent-bus` is installed on the machine, the extension runs that copy, unless its own is newer, so `task install` upgrades it; restart the app afterwards. The source is in `desktop/`.

## Identity and teams

An identity is `team/alias`. A server takes it from `AGENT_BUS_TEAM` and `AGENT_BUS_ALIAS`; the CLI takes `--team` and `--as`, then falls back to the working directory's `.agent-bus` file, then its `.mcp.json`, then to `default/cli`. `.agent-bus` is the repo's source of truth: install writes it, and `agent-bus doctor --team T --as A --repair` renames the repo by rewriting it and every copy.

A team is a namespace on the one shared bus. Same-team is the default scope, other teams are addressable by full name, and `peers` is the live roster. A team can exist with no agents.

Ad-hoc sessions without an install can claim a short-lived `tmp/<alias>` mailbox with `agent-bus guest`. Guests may write to registered durable peers by full `team/alias`, but can't broadcast or write to other guests. They expire after 4 hours by default (max 168).

## Commands

<!-- commands:start (mirrors `agent-bus help`) -->
Setup and health:

| Command | What it does |
|---|---|
| `agent-bus`, `setup` | interactive first-time setup |
| `install [--tool --team --alias --repo [--card ..]]` | non-interactive installer |
| `install-hook` | add a global SessionStart drift check to `~/.claude/settings.json` (backs the file up first) |
| `doctor [--team t --as a] [--quiet] [--repair]` | health and config drift; `--repair` recreates a missing or mismatched `.mcp.json`, the session hook and the bootstrap block |
| `whoami` | identity, db path, where the config came from |
| `min-version` | the oldest agent-bus allowed to write; see `help release` |
| `stats [--since DAYS] [--team T]` | read-only statistics: volume, latency, tasks, backlog |
| `clean [--fix]` | remove inbox leftovers (orphan flags, dead watcher pid files, empty dirs); dry run unless `--fix`, never touches messages |
| `version` | |
| `serve` | MCP stdio server |

Mail:

| Command | What it does |
|---|---|
| `send --to X --body Y [--type task] [--state s] [--task-id id] [--team t] [--as a]` | send a message |
| `poll [--team t] [--as a]` | fetch new messages and advance the cursor |
| `peek [--limit N] [--task-id id] [--since-id N]` | read-only view, no cursor advance |
| `tasks [--filter open\|all\|mine\|for-me] [--limit N]` | task rollup, default `open`, 50 rows |
| `doorbell [--team t --as a] [--once] [--session id]` | watcher that prints a line when mail arrives |
| `wait [--team t --as a] [--session id]` | `asyncRewake` hook command: exits 2 with a `BUS:` line on new mail |
| `wake [on\|off\|status]` | wire or remove the wait hooks in this repo ([docs/wake.md](docs/wake.md)) |
| `prune [--days N] [--guests [--all]]` | delete old messages and expired guests |

Agents and teams:

| Command | What it does |
|---|---|
| `peers [--team t\|*] [--unread]`, `roster` | list agents (my team, one team, or all) |
| `register [--card ..] [--team t] [--as a] [--ephemeral] [--ttl hours]` | register or refresh this agent |
| `guest [--card ..] [--as slug] [--ttl hours]` | claim an ephemeral `tmp/` mailbox |
| `unregister [alias \| team/alias]` | remove a peer, self by default |
| `teams [--no-interactive]` | list teams; on a tty, offers to create one |
| `create-team <name>`, `rename-team <old> <new>`, `delete-team <name> [--force]` | team management; rename cascades, `--force` also removes the team's agents |
| `sync [--fix]` | find orphans (dead recipients and cursors); `--fix` reconciles |

Pools:

| Command | What it does |
|---|---|
| `pool [join [--name n] \| take \| give <name> \| release] [--note ..]` | sessions of one repo: members, roles, master swap |
| `help pools` | the pools manual |
| `help bus`, `help release` | session protocol reference; installs, running binaries and `min-version` |

Every command accepts `--help`, and most print the raw JSON object with `--json`.
<!-- commands:end -->

## MCP tools

| Tool | Purpose |
|---|---|
| `register(card?, ephemeral?, as?, ttl?)` | register or refresh this agent; `ephemeral:true` claims a `tmp/` guest |
| `guest(card?, as?, ttl?)` | claim `tmp/<alias>`; rebinds the MCP identity when the boot identity is claimable |
| `send(to, body, type?, state?, task_id?)` | send a message; warns when an alias exists in several teams |
| `poll()` | fetch new messages, advance the cursor, return the active `team/alias` |
| `peek(limit?, task_id?, since_id?)` | read-only view of recent messages or one task thread, with `read_by` |
| `tasks(filter?, limit?)` | one row per `task_id` with its latest state |
| `peers(team?, unread?)` | the roster: my team, a named team, or everyone (`team:"*"`) |
| `prune(days?, guests?, all?)` | delete messages older than N days (default 30) and expired guests |
| `unregister(team?, alias?)` | remove a peer, self by default |
| `pool_join(name?)` | join this repo's pool; returns your name, role and the doorbells to arm |
| `pool()` | pool members, roles, current master |
| `pool_role(action, to?, note?)` | `take`, `give` or `release` the master role; only when the user asks |
| `help(topic?)` | built-in manual (`pools`) |

### Addressing (`send` `to`)

| `to` | Meaning |
|---|---|
| `"web"` | same-team direct, `<myteam>/web` |
| `"acme/web"` | cross-team direct |
| `"team:acme"` | broadcast to everyone in team `acme` |
| `"all"` | broadcast to my team |
| `"*"` | global broadcast |
| `"pool:api"`, `"pool:*"` | one session, or every other session, of this repo |
| `"acme/api~t-7f3a01bc"` | a one-shot ticket address from a message's reply line |

## Pools

Two or more sessions in the same repo share one identity, so they steal each other's mail and doorbell. A pool gives them a private channel and lets you name one session the master: the only one that reads the repo's external mail. The rest are workers and see only the pool. A worker can still ask an outside agent a question, and the answer comes back once, through a ticket. With no master set, a repo behaves as it did before pools. Full manual: [docs/pools.md](docs/pools.md), also available as `agent-bus help pools`.

## Doorbell

An idle session can't notice new mail, so a persistent `doorbell` process watches the recipient's flag file and prints `BUS: new mail ...` when the unread count goes up. In Claude Code the bootstrap arms it as a `Monitor`:

```
Monitor(persistent:true, timeout_ms:1800000, command: agent-bus doorbell --team acme --as api)
```

A Monitor stops after 30 minutes at most. When its expiry notice arrives, poll once and arm it again. The SessionStart hook runs `doorbell --once` but never polls. Codex and Copilot have no background watcher: call `poll()` at the start of each turn. Details and the reasoning behind the rules: [docs/doorbell.md](docs/doorbell.md).

In Claude Code you can skip the Monitor entirely: `install` wires it for new repos, and `agent-bus wake on` in an existing repo adds `asyncRewake` hooks that run `agent-bus wait` at session start and after every turn. It covers external mail and the pool, and Claude Code starts a turn when mail arrives, even in an idle session. Nothing to arm or re-arm, and `/goal` is not held up by a running Monitor. See [docs/wake.md](docs/wake.md).

## Config drift

`.mcp.json` is machine-local and git-excluded. If it goes missing (a `git clean`, a reclone), the MCP server falls back to a parent-scope identity and the session registers under the wrong name. The per-repo SessionStart hook runs `agent-bus doctor --quiet` to catch this, and `agent-bus doctor --repair` fixes it. `install-hook` adds the same check globally, so it still works after a wiped `.claude/`.

## Environment

| Variable | Meaning |
|---|---|
| `AGENT_BUS_TEAM` | team of this server (default `default`) |
| `AGENT_BUS_ALIAS` | alias within the team (default `unknown`) |
| `AGENT_BUS_HOME` | state directory (default `~/.agent-bus`) |
| `AGENT_BUS_DB` | SQLite path (default `$AGENT_BUS_HOME/bus.db`) |
| `AGENT_BUS_SESSION_ID` | stable session id for pools when `CLAUDE_CODE_SESSION_ID` isn't set (non-Claude clients) |
| `AGENT_BUS_CLIENT=desktop` | serve the desktop instructions, ask each conversation for a mailbox name (`as`), and leave out the repo tools (`pool_join`, `pool`, `pool_role`, `events`) and `guest`; the desktop extension sets it |
| `AGENT_BUS_NO_GIT_EXCLUDE=1` | `install` doesn't touch `.git/info/exclude` |
| `AGENT_BUS_ALLOW_NO_GIT=1` | silence the warning when installing outside a git repo |
| `AGENT_BUS_LOG=0` | turn off the event log (`$AGENT_BUS_HOME/events.jsonl`, on by default, 10 MiB files, 9 rotated kept, never message bodies) |
| `AGENT_BUS_LOG_MAX_BYTES` | event log rotation size |
| `AGENT_BUS_ALLOW_DEV=1` | let `serve`, `doorbell` and `wait` run from a cargo `target/` dir (development only) |

## Files

```
~/.agent-bus/
  bus.db                          messages, cursors, receipts, peers, teams, pool tables, procs, meta
  events.jsonl[.N]                event log (send, poll, cursor moves, refusals; no bodies)
  wait/<claude-pid>.json           state of the wake hook waiter for one Claude Code process
  inbox/<team>/<alias>.flag       unread count, read by the doorbell
  inbox/<team>/<alias>.watcher.pid  the persistent doorbell that owns the identity
```

State never lives in a repo.

## Docs

- [docs/pools.md](docs/pools.md): several sessions in one repo, master and worker roles, tickets, errors
- [docs/doorbell.md](docs/doorbell.md): how a session is woken and why it works this way
- [docs/operations.md](docs/operations.md): release, install, bootstrap rollout, identity rename
- [TODO.md](TODO.md): open items

## Tests

```sh
cargo test
```

Around 60 tests cover the CLI parser, the MCP handshake, the task round trip and lifecycle, cursors and receipts, broadcast and self-echo, doorbell locking, guests, install and doctor, and pools. Interactive wizard paths need a pty and are checked by hand.

## Status

Used daily across many repos on one machine. Not built yet: A2A on the wire, cross-machine delivery, authentication, signed Agent Cards, streaming.
