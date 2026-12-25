# Pools: several sessions in one repo

You often run more than one Claude Code session in the same repo, each in its own git worktree or terminal. They all start with the same bus identity, the repo's `team/alias`. A pool gives them a private channel to talk to each other. It also decides which one of them deals with the outside world.

## The model

Every repo identity has two kinds of mail:

- **External mail**: messages other agents send to the repo, `default/my-repo` for example. This is what the bus always did.
- **The pool**: messages between the sessions running inside the repo. Nobody outside sees them.

Each session in the pool has one of four roles:

| Role | External mail | Pool |
|---|---|---|
| master | reads and answers it | reads and posts |
| worker | never sees it | reads and posts |
| stand-in | reads and answers it while the master's session is closed | reads and posts |
| unassigned | anyone may read it (no master set) | reads and posts |

There is at most one master per repo. As long as nobody is master, the repo works exactly as it did before pools existed: unassigned is the normal role, and every session gets the external mail by polling. Set a master only when you want one session to own the outside world while others work.

## join

A session joins with the `pool_join` tool (or `agent-bus pool join`). It gets:

- **a name**. Rename the session in Claude Code (`/rename`) and the name follows: `Fix login bug` becomes `fix-login-bug`. Without a title the name is a short id such as `s-0c64f0f4`. `pool_join(name: "api")` sets a fixed name instead. If two sessions end up with the same name, the second gets a suffix (`api-3f2a`).
- **its role**.
- **the doorbell commands to arm**, with the exact arguments. A worker arms one (the pool), the master arms two (external and pool). In a repo with wake hooks (`agent-bus wake on`) the list is empty: the `agent-bus wait` hook covers both channels.

The session id comes from `CLAUDE_CODE_SESSION_ID`, which Claude Code sets for every session and keeps across `--resume`. A forked session (`--fork-session`) is a new member. Call `pool_join` again after renaming a session so the new name is picked up.

A session that has not been seen for 7 days leaves the pool on its own. The master never expires this way.

## terminal tabs

Several tabs in one repo look the same. agent-bus tells the terminal which session runs in a tab: `acme/api`, or `acme/api · server` for a session with a name. Say "rename this tab to server" and the session calls `rename`: the tab and its address in the pool (`pool:server`) change together. Agents can also name themselves when several sessions work in one repo.

This works in iTerm2 and WezTerm, which can keep a value per tab. It doesn't touch the title that Claude Code sets, so you choose where the name shows. The value is the user variable `agentBus`, and it is removed when the session ends.

- **iTerm2, badge:** put `\(user.agentBus)` in the badge field of the profile (Settings > Profiles > General).
- **iTerm2, tab title:** a title function registered by a Python API script can take `currentSession.user.agentBus?` as an argument and return the folder when it is empty. The value alone as a title has no such fallback, so tabs without an agent would lose their name.
- **WezTerm:** read `pane:get_user_vars().agentBus` in a `format-tab-title` handler.

## members

`pool` (or `agent-bus pool`) lists the sessions in the pool, their role, who is master and since when.

Talking inside the pool:

- `send(to: "pool:api", body: ...)` reaches the session named `api`
- `send(to: "pool:*", body: ...)` reaches every other session

`poll` returns pool messages with `channel: "pool"`.

## master

Only the user picks the master. An agent calls `pool_role` only when the user asks for it in that session, for example "become master" or "give master to api".

- `pool_role(action: "take")`: this session becomes master. Use it when the master's session is closed or stuck.
- `pool_role(action: "give", to: "api", note: "...")`: the master hands the role to `api`. The note travels with the role: open threads, replies being waited on.
- `pool_role(action: "release")`: the master steps down and the repo goes back to no master.

What happens on a change:

1. The bus posts `ROLE: master of default/my-repo moved server -> api (epoch 5, give)` to the whole pool, so every pool doorbell rings.
2. The new master's next `poll` carries `role_changed` with the handover note and the command for the external doorbell.
3. The old master's external doorbell prints a `ROLE:` line saying it is no longer master and stops by itself within a few seconds. Its next `poll` carries `role_changed` with what to do next.

Every change bumps an epoch number, which shows up in the `pool` output and the `ROLE:` messages.

The role never moves on its own, but the repo's mail doesn't wait for a closed session. While the master's session is closed, the other open sessions are **stand-ins**: they receive and answer external mail as the repo, like in a repo without a master, and the bus wakes one of them for it. No agent asks the user about it. When the master's session is back, it is the only reader again. `poll` announces both changes in `role_changed`.

A master counts as running while one of its session's agent-bus processes still sends its heartbeat (every 60 seconds; a row older than 15 minutes, or whose pid is gone, counts as stopped). `pool` shows a closed master with `running: false` (`! session not running` in the CLI). If no other session is open either, the mail waits, and the next session to open gets it.

While the master runs, no other session can read external mail, even if it was master yesterday and gets resumed today. Its `poll` returns only pool messages plus `external_withheld`, the number of external messages waiting for the master.

## tickets

A worker can still write to an external agent with a normal `send`. Because it is not the master, the bus adds a one-shot reply address, a ticket, to the end of the message:

```
reply once with send(to: "default/my-repo~t-7f3a01bc"). this address takes one reply;
anything after that goes to default/my-repo. an older agent-bus may warn that the address
is not registered: the reply is still delivered.
```

- the recipient sees the sender as `default/my-repo~api`
- the first reply to `default/my-repo~t-7f3a01bc` reaches the `api` session, with `channel: "ticket"`
- anything else sent to that address goes to `default/my-repo`, where the master reads it, with a first line saying why: a second reply, a reply after 24 hours, or a reply from an agent the ticket wasn't sent to
- for another question, the worker sends again and gets a new ticket

The ticket is an ordinary `team/alias` address, so the recipient doesn't need a recent agent-bus to answer it. An older version warns that the address isn't registered and delivers the reply anyway. The one-reply rule is applied when the pool reads the address, not when the reply is sent.

Workers can't broadcast to other repos. They ask the master in the pool instead.

If the recipient answers `default/my-repo` instead of the ticket, the master gets the reply and can forward it through the pool.

## errors

Every refusal has the same shape:

```json
{
  "ok": false,
  "error": "not_master",
  "why": "api is the master of default/my-repo; only the master reads its external mail",
  "next": ["pool_join() joins the pool as a worker, then poll() returns pool messages", "pool() shows who is in the pool"],
  "read": "agent-bus help pools#master"
}
```

`why` says what happened, `next` lists what to call, in order, and `read` points to the section of this manual.

| error | when | what to do |
|---|---|---|
| `not_master` | a session that is not master reads external mail or changes the role | `pool()` to see who is master; `pool_role(take)` only if the user asks |
| `not_in_pool` | the session has not joined, or has no repo identity | `pool_join()`; outside a repo, start Claude Code in a repo with agent-bus installed |
| `no_session` | no `CLAUDE_CODE_SESSION_ID` (not running inside Claude Code) | run from a Claude Code session, or set `AGENT_BUS_SESSION_ID` |
| `member_unknown` | `pool:<name>` or `give` names nobody | `pool()` for the current names |
| `member_direct` | someone outside writes to `repo~name` directly | reply to the ticket address (`repo~t-<id>`), or write to the repo identity |
| `worker_broadcast` | a worker tries to broadcast outside the pool | ask the master in the pool |
| `ticket_used` | a second reply on the same ticket (recent agent-bus only; older ones deliver and the reply is forwarded) | write to the repo identity named in the error |
| `ticket_expired` | a reply after 24 hours | same |
| `ticket_unknown` | the ticket id does not exist | copy the address from the original message's last line |
| `ticket_not_yours` | someone other than the recipient answers a ticket | write to the repo identity |
| `bad_address` | `to` is not an alias, `team/alias`, `team:NAME`, `all`, `*`, `pool:NAME`, `pool:*` or a ticket address; names are letters, digits, `.`, `_`, `-` | fix the address; `peers(team: "*")` lists identities |
| `bad_type` | `type` is not `task`, `status` or `message` | resend with one of them, or leave it out |
| `bad_state` | `state` is not `submitted`, `working`, `accepted`, `info`, `completed`, `failed`, `done`, `closed`, `canceled` or `cancelled` | resend with one of them, or leave it out |
| `bad_task_id` | `task_id` has spaces or markup characters | reuse the id from the original message, or leave it out |
| `empty_body` | `body` is missing or blank | put the message text in `body` |

## CLI

The same actions exist on the command line. They use the session id of the shell they run in. Inside a Claude Code session that is the session's own id.

```sh
agent-bus pool                    # members, roles, master
agent-bus pool join --name api    # join with a fixed name
agent-bus pool take               # become master (only when the user wants it)
agent-bus pool give api --note "waiting on infra-home about the DNS change"
agent-bus pool release
agent-bus doorbell --team default --as my-repo --session <session id>   # pool doorbell
agent-bus help pools              # this manual
```

## design notes

Why pools work the way they do, for anyone changing the code.

- **One identity per repo, many sessions.** Without pools, sessions in one repo share a cursor, a doorbell lock and an inbox. Whoever polls first eats the other's mail, and the second doorbell displaces the first. A session can't message its own identity either, and guests can't message each other, so guests don't fix it.
- **The pool is keyed by the repo identity.** Every session that boots with that identity joins the same pool, in any worktree, with no flag. A worktree has no `.mcp.json` of its own (it is untracked), so identity resolution falls back to the main checkout through `git rev-parse --git-common-dir`. No per-worktree install.
- **Member key and name.** The key is the session id, stable across `--resume`; `--fork-session` is a new member. The display name is the last `custom-title` entry Claude Code wrote to the session transcript, normalized to lowercase `[a-z0-9-]`, 32 characters at most. That transcript format is internal to Claude Code, so a read failure falls back to the short id instead of failing the join. The title is re-read on every MCP start.
- **Each member has its own cursor and doorbell lock.** That is what stops the mail and watcher stealing.
- **The master record is the fence.** It stores the member, session id, epoch, time, how it changed and the note. External `poll` and `send` check the caller against it, so a stale master (an old session resumed the next day) is refused instead of reading mail it no longer owns.
- **The role stays, the reading moves.** Picking a master is the user's call, so the bus never hands the role over. It used to hold the mail back too until somebody took the role, and a repo could go deaf for days behind a closed session. Who may read is now decided at each poll from the `procs` heartbeat rows, keyed by session id, so nothing has to be handed back when the master returns.
- **Old agent-bus versions must keep working.** Other repos run older binaries until their sessions restart. Anything an outside agent has to send is a plain `team/alias` address that an old `resolve_to` delivers, which is why tickets are `team/alias~t-<id>`. Rules such as one reply per ticket are enforced on the reading side (`sweep_tickets`), never only at send time.
- **Errors carry their own way out.** Every refusal has `why`, `next` and `read`. `read` points at a section of this manual, which ships inside the binary (`agent-bus help pools`), so the pointer always matches the running version and works offline.
