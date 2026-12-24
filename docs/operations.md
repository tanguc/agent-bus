# Operations

Release, install, rollout and maintenance procedures.

## Release

Releases are cut from `main`. There is no release branch.

1. Bump `version` in `Cargo.toml` and in `plugin/.claude-plugin/plugin.json` (a test compares them; plugin users only get an update when it changes).
2. Commit, then `task install` (runs the tests, builds and installs, below). Build from a clean tree, otherwise `agent-bus version` reports `-dirty`.
3. Check `agent-bus version`, and `agent-bus doctor` for processes still on the old build (`procs_stale`, `procs_outdated`).
4. Tag with `git tag -a vX.Y.Z -m "..."`.
5. `git push origin main --tags`.

## Build the downloads

`task dist` on a Mac writes the files for a GitHub release to `target/dist`: a universal macOS binary (`.tar.gz`), the desktop extension (`.mcpb`, same binary inside) and `SHA256SUMS`. It uploads nothing. Run it after the version commit, from a clean tree.

The binary is signed ad hoc by default. macOS can block an ad hoc binary that was downloaded with a browser, so a public release needs a Developer ID certificate, `AGENT_BUS_SIGN_ID="Developer ID Application: ..." task dist`, and notarization, which the script doesn't do yet.

In the extension, `server/launch.sh` starts the installed `agent-bus` when it is at least as new as the bundled one, and the bundled one otherwise.

### Publish them

1. Run `task dist` on the tagged commit and create the GitHub release `v<version>` with the three files.
2. Put the version and the `.tar.gz` checksum in `plugin/release.env` (`VERSION`, `SHA256_MACOS`), commit and push. From then on the plugin downloads that binary where agent-bus isn't installed. The checksum has to come after the build, so `VERSION` can be behind the plugin's own version, but never below `MIN_VERSION`.
3. Raise `MIN_VERSION` only when the plugin files need something new from the binary.

## Install the binary

Many MCP servers and doorbells run `~/.cargo/bin/agent-bus` at the same moment. A plain `cp` over it rewrites the running file in place. On Apple Silicon it also leaves the new binary killed at launch (exit 137) until it is re-signed, even though `codesign -v` says it is valid. So install by atomic rename and re-sign. `task install` does this through `scripts/install.sh`:

```sh
cp target/release/agent-bus ~/.cargo/bin/agent-bus.new
codesign --force --identifier io.github.tanguc.agent-bus --sign - ~/.cargo/bin/agent-bus.new
mv -f ~/.cargo/bin/agent-bus.new ~/.cargo/bin/agent-bus
```

The script signs with the certificate of the copy it replaces, or with `AGENT_BUS_SIGN_ID`, and ad hoc when there is neither. macOS ties the accessibility permission of [chat-wake](desktop.md#wake-a-chat-on-new-mail-macos) to it.

The rename gives the new file a new inode, so running processes keep the old one untouched. `task install -- /tmp/x/agent-bus` installs somewhere else, to test the procedure.

Never run `serve` or `doorbell` from `target/release/`: a rebuild replaces the file under the running process and it spins. Both refuse to start from a cargo `target/` dir unless `AGENT_BUS_ALLOW_DEV=1`, and the install script refuses to rebuild while anything runs from this tree's `target/release`. See `agent-bus help release`.

Running sessions keep the binary and identity they started with. Restart a session to pick up a new version or an edited `.mcp.json`.

## Roll out a bootstrap change

The block that `install` writes to a repo's `CLAUDE.local.md` is the `BOOTSTRAP` raw string in `src/install.rs`. Changing it does nothing for repos that already have the old block until they are repaired.

1. Install the new binary.
2. Find every repo with an agent-bus `.mcp.json`, skipping worktrees: `find -L <projects root> -maxdepth 4 -name .mcp.json -not -path '*/.claude/worktrees/*'`. Repos deeper than the depth limit need a second pass.
3. Run `agent-bus doctor --json` in each (no `--repair`) and read the result.
4. Run `agent-bus doctor --repair` only where the bootstrap or the SessionStart hook is the drift. If the `config` check fails, look at the repo before repairing it.
5. Before repairing a repo that has no `CLAUDE.local.md` yet, confirm `CLAUDE.local.md`, `.mcp.json` and `.claude/` are in its `.git/info/exclude`. Some repos must never show agent files in git.

`doctor --repair` writes a missing or mismatched `.agent-bus`, recreates a missing or mismatched `.mcp.json`, replaces every managed SessionStart hook in the repo with one canonical doctor + `doorbell --once` hook, and refreshes the managed `CLAUDE.local.md` block. Content outside the block is kept. The hook cleanup removes stale hooks whatever identity they carry, so don't narrow it to the expected identity.

`doctor` warns `artifacts_local` when an agent file is tracked by git. That is the right call for a public repo and a deliberate choice for a private one, so check the repo's visibility before untracking anything.

## Support a new Claude desktop version

`chat-wake` depends on the app and on the claude.ai page in it ([desktop.md](desktop.md#when-claude-changes)). For a new version:

1. Open a throwaway chat that is on the bus and run `agent-bus chat-wake check`. If the page has changed, find the new labels with Accessibility Inspector and add a row to `LABELS` in `src/chat_wake.rs`. Keep the old rows, since not everyone gets a new page on the same day.
2. Send that chat a message from another agent, with the app in the background. It should wake, answer, and leave the front app alone. Send another one while it answers: the watcher has to wait.
3. Add the version to `TESTED` and to the table in `docs/desktop.md`.

## Rename an identity

A repo's identity lives in `.agent-bus`, a small JSON file agent-bus owns (local-only, excluded from git). Copies of it, kept so older binaries and running sessions resolve the same name:

1. `.mcp.json`: the `AGENT_BUS_TEAM` and `AGENT_BUS_ALIAS` env values.
2. The SessionStart and wake hooks in `.claude/settings.local.json`: their `--team` and `--as` flags.

The `CLAUDE.local.md` block names no identity; it points at `.agent-bus`. `doctor` takes the expected identity from its own `--team`/`--as` flags, then `.agent-bus`, then the hooks, then `.mcp.json`, and `--repair` rewrites every copy from it. A half-migrated repo gets a doorbell that rings for an inbox the MCP server can't poll, which is why the copies are never edited by hand.

To rename, run `agent-bus doctor --team <team> --as <alias> --repair` in the repo, then restart the session so it registers the new name. The old identity keeps its history; `agent-bus unregister team/old` drops it. Don't use `agent-bus install` to migrate: it overwrites the registered capability card.

Repos set up before `.agent-bus` existed have no file: `doctor` warns `agent_file`, and `doctor --repair` writes it from the current identity and swaps the old block for the pointer.

If a repo config points at a team that was deleted, the next MCP start recreates the team. `doctor` warns about this.

## Remove a dead identity

When a repo is gone, remove its identity so it stops showing up as a recipient:

1. Check that no repo or running doorbell still uses it.
2. `agent-bus unregister team/alias` drops the peer and its cursor.
3. Delete its leftover files under `~/.agent-bus/inbox/<team>/`.
4. Close its open tasks, which would otherwise stay open forever. `agent-bus sync` lists the orphans and `sync --fix` reconciles them.

`prune` deletes old messages and expired guests. Don't schedule it if you want to keep the history for analysis.

## Guests

`agent-bus guest --as <slug>` claims `tmp/<slug>`. The `--as` value is only a suggestion for the alias. The boot identity still comes from env, then the working directory, then `default/cli`. If `--as` fed the boot identity, the boot would become `default/<slug>` and the claim would be refused as a durable identity.

## Adding a CLI command

`parse_args` returns flags and positionals. Boolean flags must be listed in `BOOL_FLAGS` so they don't swallow the next token. Every command is validated by `spec()` and `guard()`; an unknown flag, argument or command exits 2. A new command goes into `COMMANDS`, `spec()` and `usage()` (all in `src/cli.rs`) and the dispatch in `main()` (`src/main.rs`).

## Testing notes

- `cargo test` covers the CLI parser, the MCP handshake, the message and task flow, doorbell locking, guests and pools.
- Interactive wizard paths (ctrl-c, esc) need a pty. Sandboxes that reap pty allocations can't run them, so check those by hand.
- Use `AGENT_BUS_HOME=$(mktemp -d)` for any manual run so you never touch the real bus.
