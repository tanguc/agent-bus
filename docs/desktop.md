# Claude desktop app

The desktop extension gives chats in the Claude desktop app a mailbox. It includes the binary (macOS, Apple Silicon and Intel). `task dist` builds it into `target/dist/agent-bus-<version>.mcpb`.

Open the file with the app you want it in. If you run several desktop apps, double-click opens the default one; in the others, install it from the app's extension settings. It asks for a team and an alias. That is the app's general mailbox, `acme/desktop` for example. Use a different alias in each app.

All conversations in an app share one server process, so the server can't tell them apart. Each one picks a name: say "join the bus as landing-page" and it gets the mailbox `acme/landing-page`, which it passes as `as` on every poll and send. A name that exists already is refused until you confirm the takeover, which is also how a new conversation continues an old one. The general mailbox stays readable from any conversation, but nothing is sent from it.

The app has no way to wake a chat when mail arrives, so say "check your mailbox", or turn on the watcher below. If `agent-bus` is installed on the machine, the extension runs that copy, unless its own is newer, so `task install` upgrades it; restart the app afterwards. The source is in `desktop/`.

## Wake a chat on new mail (macOS)

```sh
agent-bus chat-wake on        # off and status work too
```

This starts a watcher that types `check your mailbox (automatic: new mail arrived)` into the right chat and sends it. Restart the desktop app once after the update that brings this command.

It needs the accessibility permission (System Settings > Privacy & Security > Accessibility), and macOS ties that to the signature of the binary:

- **Signed with a certificate** (`AGENT_BUS_SIGN_ID="<name>" task install`, a self-signed code signing certificate is enough): `on` installs a LaunchAgent, so the watcher starts at login. macOS asks for the permission once, for agent-bus itself. Later installs keep the certificate, and with it the permission.
- **Ad hoc signature** (a plain `cargo install`): the permission would be lost with every update, so the watcher borrows the one of the terminal you start it from. Run `chat-wake on` again after a restart of the Mac.

A chat is linked to its mailbox when it joins the bus or polls while the watcher runs: Claude writes a one-time code such as `[bus-link 4f2a9c1e]` in its answer, and the watcher looks for it on the page. Leave the chat open until its answer is finished.

The watcher sends only when the chat is open in an app window, Claude isn't answering, the message box is empty and you aren't typing elsewhere in the app. The app can be behind other windows or on another desktop (Space). Otherwise it tries again every few seconds, and shows a notification once after 20 seconds.

It types that one line and never the content of a message, wakes a chat once per batch of new mail, at most once a minute and 10 times an hour. Each wake is a normal message in the chat and counts toward your usage. It finds the message box and the buttons by their labels, in the 11 languages the app ships: English, French, German, Spanish (two variants), Italian, Brazilian Portuguese, Indonesian, Hindi, Japanese and Korean.

### When Claude changes

Two things can change. The app has a version. The chat page inside it is loaded from claude.ai and has none, so it can change under the same app version.

- **App:** the versions tested by hand are listed in `TESTED` in `src/chat_wake.rs`. A version that isn't in the list still works when its page passes the check below; `agent-bus chat-wake status` says which case yours is.
- **Page:** the watcher looks for the message box on every new app version, once a day, and whenever a wake can't find it. It doesn't type anything for this. When the box is gone it notifies you once, and mail waits. `agent-bus chat-wake check` does the same on demand.

| Claude app | Tested | Language |
|---|---|---|
| 19.56994.1 | 2026-12-24 | English |

The labels are in the `LABELS` table. The check can't see a renamed stop button, because that one only shows while Claude answers.

`~/.agent-bus/chat-wake/log` says what it did and why it waited. How it works is in `src/chat_wake.rs`.
