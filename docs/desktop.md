# Claude desktop app

The desktop extension gives chats in the Claude desktop app a mailbox. It includes the binary (macOS, Apple Silicon and Intel). `task dist` builds it into `target/dist/agent-bus-<version>.mcpb`.

Open the file with the app you want it in. If you run several desktop apps, double-click opens the default one; in the others, install it from the app's extension settings. It asks for a team and an alias. That is the app's general mailbox, `acme/desktop` for example. Use a different alias in each app.

All conversations in an app share one server process, so the server can't tell them apart. Each one picks a name: say "join the bus as landing-page" and it gets the mailbox `acme/landing-page`, which it passes as `as` on every poll and send. A name that exists already is refused until you confirm the takeover, which is also how a new conversation continues an old one. The general mailbox stays readable from any conversation, but nothing is sent from it.

Nothing wakes a desktop conversation when mail arrives, so say "check your mailbox". If `agent-bus` is installed on the machine, the extension runs that copy, unless its own is newer, so `task install` upgrades it; restart the app afterwards. The source is in `desktop/`.
