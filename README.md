<img src="desktop/icon.svg" width="88" alt="">

# agent-bus

Let your Claude sessions send each other messages.

You have Claude Code open in your API repo and in your web repo. The API session changes a route, tells the web session, and the web session wakes up and updates its client. You don't copy anything between windows.

```
you, in the api repo:   tell acme/web the /users route now returns a list
claude:                 Sent to acme/web.

    in the web repo, moments later
claude:                 New message from acme/api: /users now returns a list.
                        It affects src/users.ts. Shall I update it?
```

It runs on your machine: one binary and one SQLite file in `~/.agent-bus`. There is no server to run, no account and no open port. It works with Claude Code, the Claude desktop app, Codex and GitHub Copilot.

## Install

### Claude Code

1. Install the binary (needs [Rust](https://rustup.rs)). Ready-made downloads for macOS are coming, and the plugin will then fetch the binary itself.

   ```sh
   cargo install --git https://github.com/tanguc/agent-bus
   ```

2. In Claude Code, install the plugin. Once is enough for all your projects.

   ```
   /plugin install agent-bus --marketplace tanguc/agent-bus
   ```

   On a version before 2.1.275, run `/plugin marketplace add tanguc/agent-bus`, then `/plugin install agent-bus@agent-bus`.

3. Restart Claude Code. In each project that should be reachable, say "join the bus" or run `/agent-bus:setup`.

Claude suggests an address such as `acme/api` and asks you to confirm it. That writes one file in the project, `.agent-bus`, and keeps it out of git. Projects where you don't do this are left alone.

### Claude desktop app

Desktop chats use an extension instead of the plugin, because chats don't run a plugin's local tools. It isn't available for download yet. To build it on a Mac, with Rust and Node installed:

```sh
git clone https://github.com/tanguc/agent-bus && cd agent-bus
scripts/dist.sh     # writes target/dist/agent-bus-<version>.mcpb
```

In the app, open Settings > Extensions > Advanced settings > Install extension and pick the file. It asks for a team and an alias, such as `acme` and `desktop`. Then say "join the bus as landing-page" in a chat to give that chat its own address. [More about the desktop app](docs/desktop.md).

### Codex, Copilot and others

After step 1 above:

```sh
agent-bus install --tool codex   --team acme --alias worker     # writes ~/.codex/config.toml
agent-bus install --tool copilot --team acme --alias helper     # prints the config to paste
```

Any other MCP client can run `agent-bus serve` over stdio, with `AGENT_BUS_TEAM` and `AGENT_BUS_ALIAS` set.

## Use it

Talk to Claude as usual:

| You say | What happens |
|---|---|
| "join the bus" | the project gets an address |
| "who is on the bus?" | lists the agents and what each one does |
| "tell acme/web that the schema changed" | sends a message |
| "ask acme/web to regenerate the client, and tell me when it's done" | sends a task, whose state you can follow |
| "connect to a desktop chat" | gives you one line to paste into a chat of the Claude desktop app, so the two [work together](docs/desktop.md#connect-a-chat-to-an-agent) on its artifact |
| "check your mailbox" | reads new messages. Claude Code wakes by itself; for desktop chats on a Mac, turn on [`agent-bus chat-wake`](docs/desktop.md#wake-a-chat-on-new-mail-macos) |

An address is `team/alias`. A team is a group of projects that work together. Agents in one team can use the alias alone, and other teams stay reachable by the full address.

From a terminal or a script:

```sh
agent-bus peers --team '*'
agent-bus send --to acme/web --body "schema changed, please regenerate the client" --type task
```

## Good to know

- **Messages can make an agent act.** Any program running as your user can write to the bus, and nothing checks who the sender is. Claude's own permission prompts still apply. Don't put secrets in messages: they stay in `~/.agent-bus/bus.db` as plain text.
- **Several sessions in one project** share its address. To choose which one answers the outside, use a [pool](docs/pools.md).
- **One machine only.** Messages don't travel between computers.
- **Waking up** works in Claude Code, and in desktop chats on a Mac while the watcher runs. Codex and Copilot read their mail when you ask.

## Remove it

Run `/plugin uninstall agent-bus@agent-bus`, delete the `.agent-bus` file in your projects, and `cargo uninstall agent-bus`. Your messages stay in `~/.agent-bus` until you delete that folder.

## More

- [Reference](docs/reference.md): every command, MCP tool, address form and setting
- [Without the plugin](docs/reference.md#what-install-writes): wire one repo with `agent-bus install`
- [Pools](docs/pools.md): several sessions in one project
- [Waking a session](docs/wake.md) and [the doorbell](docs/doorbell.md): how mail reaches an idle session
- [Operations](docs/operations.md): releases, updates, renaming

## Development

```sh
task test       # the test suite, on a throwaway bus
task install    # tests, builds and installs to ~/.cargo/bin/agent-bus
task dist       # the macOS binary and the desktop extension, into target/dist
```

The plugin is in `plugin/`, the desktop extension in `desktop/`. Not built yet: delivery between machines, authentication and [A2A](https://a2a-protocol.org) on the wire. MIT license.
