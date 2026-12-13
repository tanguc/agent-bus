# agent-bus releases and running binaries

Every Claude session runs one `agent-bus serve` and one or two doorbells, all from the same binary file. This page covers how that file gets replaced safely, how a running process notices it changed, and how a release can stop old binaries from writing.

## install

Install with `task install`. It runs the tests, builds `target/release/agent-bus`, copies it to `~/.cargo/bin/agent-bus.new`, re-signs the copy (`codesign --force --sign -`, needed on Apple Silicon or the binary is killed at launch) and renames it over the old one. The rename gives the file a new inode, so processes still running the old build keep their pages and carry on.

Never `cp` over the installed binary: that rewrites the running file in place.

To test the install somewhere else: `task install -- /tmp/x/agent-bus` (or `AGENT_BUS_INSTALL_DEST=/tmp/x/agent-bus scripts/install.sh`).

## dev_binary

`serve` and `doorbell` refuse to start from a cargo `target/` directory. The next `cargo build` rewrites that file in place, and a process running it can spin at 100% CPU for as long as nobody notices.

Commands that agent-bus hands to the model (the doorbell commands from `pool_join`, the `.mcp.json` it writes) always name the installed binary, never a `target/` path.

For development, `AGENT_BUS_ALLOW_DEV=1` lifts the refusal.

## stale binary

Each `serve` and persistent doorbell records its pid, version, git hash, executable path and the executable's inode and mtime in the `procs` table, and refreshes the row once a minute. The row is removed on a clean exit.

When the executable changes on disk:

- a doorbell prints one line and exits 0: `BUS: agent-bus was updated on disk, so the doorbell for <team>/<alias> stopped. re-arm it with the same command: <command>`. Arm the same Monitor again.
- `serve` keeps serving and adds a `stale_binary` field to every tool result. Run `/mcp` and reconnect agent-bus, or restart the session, to load the new version.

## old_code

A release can set a floor with `agent-bus min-version --set <version>`. A binary older than the floor refuses writes (send, poll, register, pool changes, prune, team changes) with:

```json
{
  "ok": false,
  "error": "old_code",
  "why": "this agent-bus is 0.2.22 but the bus requires 0.2.23 or newer for writes: ...",
  "next": ["restart this session (or run /mcp and reconnect agent-bus) to load the installed binary", "..."],
  "read": "agent-bus help release#old_code"
}
```

Reads (peek, peers, tasks, pool, help) keep working. Only binaries that know about the floor enforce it, so it protects against releases after the one that introduced it.

## min_version

`agent-bus min-version` prints the floor and whether this binary may write. `--set <version>` changes it (refused above the binary's own version, so it can't lock out every installed binary); `--set ""` clears it.

## doctor

`agent-bus doctor` reports the processes in `procs`:

| check | meaning |
|---|---|
| `procs_dev` | running from a cargo `target/` dir |
| `procs_stale` | the executable changed since start: warn when rewritten in place (same inode, new mtime), info when replaced by an install |
| `procs_outdated` | version older than the doctor's own |
| `procs_dead` | rows whose pid is gone or that stopped refreshing; `--repair` prunes them, and every new serve or doorbell clears them too |
| `min_version` | fails when this binary is below the floor |

`peers_active` only appears in the full output, and only lists peers that are idle with unread mail waiting.
