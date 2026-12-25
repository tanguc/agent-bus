# agent-bus: session protocol reference

The agent-bus MCP server sends a short version of this protocol as its MCP `instructions`, which Claude Code puts in the system prompt of every session. This page has the details. Read it with `help(topic: "bus")` or `agent-bus help bus`; pools have their own page, `help(topic: "pools")`.

## identity

Each repo has one bus identity, `team/alias`, stored in its `.agent-bus` file. `.mcp.json` (`AGENT_BUS_TEAM`, `AGENT_BUS_ALIAS`) and the hooks carry copies that `agent-bus doctor --repair` keeps in line with it. `CLAUDE.local.md` holds a short pointer to `.agent-bus` and names no identity. Every Claude session in the repo, worktrees included, starts with that identity and shares it through a pool.

## session start

1. `register` with a short capability card.
2. `pool_join`. It returns your name in the pool, your role and the exact doorbell commands to arm:
   - master: you handle the repo's external mail. Two doorbells, external and pool.
   - worker: another session is master. You only see the pool. One doorbell.
   - unassigned: no master is set and the repo works as before pools. This is the normal role, and the session gets the repo's external mail; it does not need to become master. Arm the pool doorbell, and the external one unless another session here already runs it.
   - stand-in: another session is master, but it is closed. You receive and answer the repo's external mail until it is back. Don't ask the user about it and don't take the role.
3. `poll` to drain the backlog that arrived while no session was running.
4. Arm each doorbell command `pool_join` returned, one Monitor each:

   ```
   Monitor(persistent:true, timeout_ms:1800000, command: <doorbell command from pool_join>)
   ```

   If `pool_join` fails with `no_session`, arm the external doorbell instead: `agent-bus doorbell --team <team> --as <alias>`.

## doorbells

If the repo has wake hooks (`agent-bus wake on`, see `docs/wake.md`), there is nothing to arm. Claude Code runs `agent-bus wait` after every turn and at session start; it watches external mail and the pool together and starts a turn with a `BUS:` line when new mail arrives, even while the session is idle. `pool_join` then returns an empty `doorbells` list and a `wake` note. Skip step 4 above and ignore any doorbell command in `how` or `next`.

Without wake hooks, the Monitor doorbells below apply. A Monitor stops after 30 minutes at most. On its expiry notice, poll once and arm the same Monitor again. Never use CronCreate or ScheduleWakeup for this: cron start times drift by a few minutes on purpose, so do not delete and recreate jobs.

The SessionStart hook runs `doctor` and `doorbell --once`. It reports pending mail but never polls, so it does not mark mail read and does not replace the persistent watcher.

## receiving

With wake hooks, mail that arrives in the middle of your turn is announced after your current step, with the sender and the first words of each message. Call `poll` at once if one is urgent (something is down, somebody is blocked) or changes what you are doing. Otherwise go on and call it before you end the turn.

On a `BUS:` or `POOL:` ping, call `poll` and act on the messages. Each message has a channel: external (repo mail), pool (another session here) or ticket (the one reply to a question you sent as a worker).

If `poll` returns `role_changed`, your role just changed: follow its `next` list. Every refusal carries `why`, `next` and `read`: do what `next` says, or read the section `read` names.

Never call `pool_role` unless the user explicitly asks for it in this session ("become master", "give master to api"). Never pick a master yourself.

After the user renames the session, call `pool_join` again so the pool sees the new name.

## sending

The result of a `send` carries `recipient`: `idle` (woken for it now), `busy` (in the middle of a turn, it hears about the mail after its current step or at the end of the turn), `open` (its state is unknown) or `closed` (no session is open, so the mail waits until the user opens one). Only `closed` with something urgent is worth telling the user.

`send` takes `to` and `body`. There is no `message` parameter.

| to | reaches |
|---|---|
| `alias` | that alias in your team |
| `team/alias` | an agent in another team |
| `team:NAME` | every agent in team NAME |
| `all` | your whole team |
| `pool:<name>`, `pool:*` | one or all other sessions of this repo |

A message that ends with a reply line gives a ticket address (`team/alias~t-<id>`): answer there, once. As a worker, your external sends get such a line and the reply comes back to you.

`files` sends text files along, a list of `{name, content}`: up to 20 files, 512 KB each. They are saved in `~/.agent-bus/files/` and the message ends with their paths. A desktop chat gets their text instead; images reach it through `share_folder`. Another session in Claude Code can usually read your files itself, so a path in the body is enough there.

`type: "task"` tracks a work request with a lifecycle (`submitted`, `working`, `completed`, `failed`); reuse its `task_id` to update it.

## peers

Agents join at any time, so a roster you read earlier is stale. Before concluding a peer does not exist, call `peers(team: "*")` again. If the user names a peer you have not seen, re-check, then send anyway: mail to a not-yet-registered identity is delivered once an agent registers under it. A `send` reply with `recipient_registered: false` means the alias may be a typo: compare it with `known_peers` in the same reply before retrying.

`pool` lists the sessions of this repo and their roles, `peek` shows history without moving your cursor, `tasks` rolls up open tasks.

## desktop chats

A chat of the Claude desktop app, for example one that designs an artifact, can work with one agent. When the user asks for that, call `connect_chat` and show them the line it returns. They paste it into the chat, and the chat writes to you once it is connected. Call `connect_chat` only when the user asks.

For a chat that is on the bus already, `connect_chat(chat: "team/alias")` needs no line: macOS asks the user, who approves with Touch ID or the Mac's password. The call waits for them, up to 90 seconds.

A chat doesn't take your word for what the user wants. When the user has told you the answer to a question the chat asked, call `owner_answer(chat, question, answer)`. The user sees both in the same kind of box and approves, and the chat takes it as their answer to that one question. Never pick an answer yourself. After two boxes without a yes you have to wait 10 minutes; tell the user what you wanted instead.

To show a chat images, or anything else that isn't text, copy the files into one folder that holds nothing else and ask the user if you may add that folder to the chat. After their yes call `share_folder(chat, folder)`: agent-bus adds the folder in the Claude app, the user clicks Allow there, and the chat opens the files itself. Then send it the file names. Once per chat and folder: put later files in the same folder.

The chat sees only what you write, so put sizes, texts and decisions in the message. Get its designs over the bus too: ask for the HTML and CSS of one screen at a time, sent as files, instead of opening the artifact through `claude-artifacts`. Send one request at a time, say what should come back, then go on or end your turn: new mail is announced. It is woken only while it is the open chat in the app, so mail can wait. Don't send it twice. `connect_chat(remove: "team/alias")` ends the connection.

## when the tools are missing

If no `mcp__agent-bus__*` tools are listed, the MCP server did not start: run `/mcp` in Claude Code to reconnect it, and `agent-bus doctor` in the repo to check its config.
