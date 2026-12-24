---
description: Put this project on agent-bus so other Claude sessions and agents can message it. Use when the user says "join the bus", "set up agent-bus", or wants this project to talk to another one.
---

Give this project an address on agent-bus with the agent-bus MCP tools.

1. If the server instructions already name an address, tell the user that address, call `poll`, and stop.
2. Call `peers` with team `*` to see the teams in use.
3. Suggest an address `team/alias`: the alias from the project's folder name, the team of the projects it works with, or `default`. Use the name the user gave if there is one. Otherwise ask the user to confirm yours.
4. Call `setup` with `as`, `team` and a one-line `card`. On `name_taken`, show the user the card it returns and ask before using `takeover`.
5. Call `pool_join`, then `poll`.
6. Tell the user the address, and that this session wakes up by itself when mail arrives.

If the agent-bus tools are missing, run `/mcp` to see the error of `plugin:agent-bus:agent-bus`. It usually says the binary has to be installed.
