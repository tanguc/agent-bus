# agent-bus events

Some agent-bus commands change things outside the bus: a rename rewrites the repo's config, a setup replaces the capability card. Each such command leaves an event in the repo's `.agent-bus` file. The event says what happened, what is left to do, and, when the user has to decide something, the choices.

## Seeing them

- `poll` and `pool_join` return `events.pending` while any event waits.
- `agent-bus doctor --quiet`, which runs at session start, prints a warning with the count.
- `agent-bus` with no arguments shows the count.

List them with `agent-bus events`, or the `events` MCP tool. Handle them before other work.

## Handling one

Each event has:

- `summary`: what happened.
- `by`: the command that did it.
- `side_effects`: what that command already changed.
- `instructions`: what is left to do. Do it.
- `choices` (optional): a decision for the user. Each has an `id`, a `label` and sometimes a `run` command.

Without choices: do what `instructions` says, then `agent-bus events ack <id>`.

With choices: show the user the choices and ask. Do the chosen one (run its `run` command if it has one), then `agent-bus events ack <id> --choice <choice-id>`. Never pick a choice for the user.

The ack refuses when a choice is missing or unknown, and says what to run instead.

## Rules

- Never edit `.agent-bus` by hand. Read and ack through the CLI or the MCP tool, which keep the file valid.
- An acked event leaves the file and is kept in the bus database. `agent-bus events --all` shows the history.
- Several sessions in the same repo see the same events. The first one to ack an event handles it; the others get "no pending event" and move on.
