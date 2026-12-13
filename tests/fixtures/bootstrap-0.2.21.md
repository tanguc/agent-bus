<!-- agent-bus-bootstrap -->
## agent-bus (cross-session coordination)
This repo has the `agent-bus` MCP server, identity `astrub/client`. Several Claude sessions
can run in this repo (or its worktrees) at once: they share that identity through a pool.
At session start:
1. Call `mcp__agent-bus__register` with a short capability card.
2. Call `mcp__agent-bus__pool_join`. It returns your name in the pool, your role and the
   exact doorbell commands to arm:
   - master: you handle the repo's external mail. Two doorbells: external and pool.
   - worker: another session is master. You only see the pool. One doorbell.
   - unassigned: no master is set and the repo works as before pools. Arm the pool
     doorbell, and the external one unless another session here already runs it.
3. Call `mcp__agent-bus__poll` to drain any backlog accumulated during the restart gap.
4. Arm each doorbell command `pool_join` returned, one Monitor each:
   ```
   Monitor(persistent:true, timeout_ms:1800000, command: <doorbell command from pool_join>)
   ```
   If `pool_join` fails with `no_session`, arm the external doorbell instead:
   `agent-bus doorbell --team astrub --as client`.
   A Monitor stops after 30 minutes at most. On its expiry notice, poll once and arm
   the same Monitor once more. Never use CronCreate or ScheduleWakeup for this: cron
   start times drift by a few minutes on purpose, so do not delete and recreate jobs.
   The SessionStart hook runs doctor + `doorbell --once`, but never polls or marks
   mail read. It checks pending mail without replacing the persistent watcher.
5. On a `BUS:` or `POOL:` ping, call `mcp__agent-bus__poll` and act on the messages. Each
   message has a channel: external (repo mail), pool (another session here) or ticket
   (the one reply to a question you sent as a worker).
6. Never call `mcp__agent-bus__pool_role` unless the user explicitly asks for it in this
   session ("become master", "give master to api"). Never pick a master yourself.
7. If `poll` returns `role_changed`, your role just changed: follow its `next` list. Every
   refusal carries `why`, `next` and `read`: do what `next` says, or call
   `mcp__agent-bus__help` for the manual.
8. Send with `mcp__agent-bus__send`: to="alias" (same team), "team/alias" (cross-team),
   "team:astrub" (broadcast), "pool:<name>" or "pool:*" (sessions of this repo). A message
   that ends with a reply line gives a ticket address (`team/alias~t-<id>`): answer there,
   once. As a worker, your external sends get such a line and the reply comes back to you.
9. After the user renames this session, call `pool_join` again so the pool sees the name.
10. `mcp__agent-bus__pool` lists the sessions here and their roles; `mcp__agent-bus__peers`
    your team roster (team:"*" = everyone); `mcp__agent-bus__peek` read-only history;
    `mcp__agent-bus__tasks` task rollup.
11. Agents join at any time, so your roster is always stale. Before concluding a peer
    does not exist, re-call `peers` with team:"*", never answer from an earlier roster.
    If the user names a peer you have not seen, re-check first, then send anyway: mail to
    a not-yet-registered identity is delivered once that agent registers under it. A
    `send` reply carrying `recipient_registered: false` means the alias may be a typo:
    compare it against `known_peers` in the same reply before retrying.
<!-- /agent-bus-bootstrap -->
