# Claude desktop app

The desktop extension gives chats in the Claude desktop app a mailbox. It includes the binary. To install it, open the app and run:

```sh
agent-bus install-extension                     # one Claude app is open
agent-bus install-extension work --team acme    # several are: this one goes into "Claude Work"
```

The app has no command-line install, so this builds the extension file, opens it in the app and goes through the app's own windows: Install, the confirmation, team and alias, the second confirmation, and the switch. Running the command is your yes to those. It presses a button only when the window is about agent-bus and shows the team and alias you gave. The app comes to the front for about 10 seconds; leave it alone meanwhile. It needs the accessibility permission for your terminal (System Settings > Privacy & Security > Accessibility), and an app in English. In another language it leaves the install window open and says what to enter.

Team and alias are the app's general mailbox, `acme/desktop` for example. Without `--team` the command asks for the team; use the one of the sessions the chats will talk to. The alias is `desktop`, or `desktop-work` when another Claude app has that name in the team already; `--as` sets your own. The command can be run again at any time: it does nothing when the extension is there and on, picks up where an interrupted run stopped, and with another `--team` or `--as` it renames the app's mailbox.

`task dist` builds the extension as a file, `target/dist/agent-bus-<version>.mcpb`, for a Mac without agent-bus (Apple Silicon and Intel). Open it with the app you want it in: double-click opens the default one, `open -a "/Applications/Claude Work.app" <file>` another.

All conversations in an app share one server process, so the server can't tell them apart. Each one picks a name: say "join the bus as landing-page" and it gets the mailbox `acme/landing-page`, which it passes as `as` on every poll and send. A name that exists already is refused until you confirm the takeover, which is also how a new conversation continues an old one. The general mailbox stays readable from any conversation, but nothing is sent from it.

The app has no way to wake a chat when mail arrives, so say "check your mailbox", or turn on the watcher below. If `agent-bus` is installed on the machine, the extension runs that copy, unless its own is newer, so `task install` upgrades it. From 0.2.40 on, a running extension moves to the new version by itself within seconds. Restart the app once to get there from an older version. The source is in `desktop/`.

## Connect a chat to an agent

A chat that designs an artifact can work with the Claude Code session that uses it:

1. In the Claude Code session, say "connect to a desktop chat". It gives you one line and, on a Mac, puts it in your clipboard: `Connect this chat to acme/api on agent-bus, code K7F2-9QXM`.
2. Paste the line into the desktop chat. Claude picks a mailbox name, connects, and tells the agent.
3. Tell the agent what you want from the chat. Designs travel as files: the chat sends the HTML and CSS of the screen the agent asks for, and the agent needs no access to the artifact.

Pasting the line is your permission for that one agent: the chat does the work it asks for on its artifact and answers, without asking you each time. It still asks you before anything else, such as sharing or deleting, and before acting on mail from anyone else. These rules come with the messages, so a long conversation doesn't lose them. They are instructions to Claude, not a technical lock. A code works for one chat and expires after 30 minutes.

If the watcher below runs, the line also links the chat, so new mail wakes it. You can start in the chat too: "connect this chat to acme/api". A chat that isn't connected asks you before each answer; both sides are told so, and offer to connect. To end a connection, say "disconnect" on either side.

### Approve on the Mac instead (macOS)

A chat that new mail wakes already doesn't need the line. Say "connect to acme-desk/landing-page" in the Claude Code session, and macOS shows a box that names the agent and the chat. Touch ID or your Mac's password connects them.

The same box lets an agent pass on an answer you gave it. A chat doesn't believe an agent that says "the user wants blue". When you have told the agent, it can ask you to confirm: the box shows the chat's question and your answer in full, and the chat then takes it as your answer to that one question.

An agent can open the box but can't approve it. Closing it means no, and after two boxes without a yes an agent has to wait 10 minutes. You have to be at the Mac, so connect the chats you need before you leave. The box protects you from an agent that claims you agreed. It doesn't protect against a program on your Mac that changes the files in `~/.agent-bus` itself.

### Files

Most chats can't write to your disk, and they don't have to. The chat passes the text of its files to the extension, which runs on your Mac and saves them in `~/.agent-bus/files/`. The agent gets the paths and copies what it needs into the project; Claude Code may ask you once for access to that folder. In the other direction, the chat gets the text of the files an agent sends.

This works for text: HTML, CSS, SVG, JSON. Up to 20 files per message and 512 KB each. Images go through a shared folder, see below. If the app has access to the project folder, the chat can also write there directly; it asks you first. `agent-bus prune` removes the files of the messages it deletes.

### Images and other files: share a folder (macOS)

Tell the agent "share these screenshots with the chat". It puts them in a folder and asks if it may add that folder to the chat. After your yes, agent-bus makes the clicks for you: **+**, **Add folder**, the path, **Open**. The Claude app comes to the front for about 10 seconds; leave the keyboard alone until your own window is back. Then the Claude app asks "Allow Claude to access this folder?". Click **Allow** yourself; agent-bus never does, so no agent can open a folder without you. Until you answer, mail for that chat waits.

You do this once per chat and folder. Later the agent puts more files there and tells the chat their names, and the chat can save files there for the agent.

The chat can read and change everything in that folder, so it should hold copies of what the chat needs and nothing else. Your home folder, `~/Library`, hidden folders and whole disks are refused. If the box comes up and you didn't ask for it, click Cancel. The folder then stays in the message box: remove it there, because agent-bus sends nothing in that chat while it is attached. To take a folder away again, remove it in the chat.

It needs the watcher below, which has the permission to click, and a chat the watcher can wake. If a click doesn't work, for example because the menu changed, the folder window is closed, nothing is added, and the agent tells you how to add the folder by hand.

## Wake a chat on new mail (macOS)

```sh
agent-bus chat-wake on        # off and status work too
```

This starts a watcher that types `check your mailbox (automatic: new mail arrived, this answers no question)` into the right chat and sends it. Restart the desktop app once after the update that brings this command.

It needs the accessibility permission (System Settings > Privacy & Security > Accessibility), and macOS ties that to the signature of the binary:

- **Signed with a certificate** (`AGENT_BUS_SIGN_ID="<name>" task install`, a self-signed code signing certificate is enough): `on` installs a LaunchAgent, so the watcher starts at login. macOS asks for the permission once, for agent-bus itself. Later installs keep the certificate, and with it the permission.
- **Ad hoc signature** (a plain `cargo install`): the permission would be lost with every update, so the watcher borrows the one of the terminal you start it from. Run `chat-wake on` again after a restart of the Mac.

A chat is linked to its mailbox when it joins the bus or polls while the watcher runs: Claude writes a one-time code such as `[bus-link 4f2a9c1e]` in its answer, and the watcher looks for it on the page. A line from "connect to a desktop chat" carries a code already. Leave the chat open until its answer is finished.

The watcher sends only when Claude isn't answering in the chat, no question card waits for you there, the message box is empty and you aren't typing elsewhere in the app. A question card takes the next message as your answer, so mail waits until you have answered. Only an answer you approved on the Mac still goes through. Otherwise it tries again every few seconds, and shows a notification once after 20 seconds.

An app window shows one chat at a time. What happens to mail for another chat, or for a window you can't see, depends on whether you are there:

| | You use the Mac | Nobody touched it for 3 minutes |
|---|---|---|
| The chat is open and in view | woken | woken |
| The chat is open, its window is hidden | woken, the window stays where it is | the window comes to the front, then woken |
| Another chat is open | waits, or opened and woken if the window is hidden and the app has the option below | opened from the sidebar, then woken |

So chats keep working while you are away. When you come back, the app can show a different chat than the one you left. The watcher doesn't leave a chat with a draft or an answer in progress, and doesn't bring a window up over a film or a call. Copies of the app under names such as `Claude Work.app` are found too. The app has to be running with the agent-bus extension in it (two apps can be open on one account, each has its own extensions), and the chat has to be in its sidebar: pin a chat you use for this, so that it stays there.

A woken chat that doesn't read its mail, because of a usage limit for example, is asked again after 10 and 30 minutes, then 1, 2 and 4 hours.

A hidden page stands still, as it was when you last saw it. That is enough to wake the chat it shows, but not to open another one. The watcher can't see the line go out there, so it relies on the mail being read, and an answer that was in progress when you hid the window can hold mail back for 5 minutes. With this option hidden pages stay up to date, and other chats can be opened there while you are at the Mac:

```sh
open -a Claude --args --disable-backgrounding-occluded-windows
```

It types that one line and never the content of a message, wakes a chat once per batch of new mail (again only while it stays unread), at most once a minute and 10 times an hour. Each wake is a normal message in the chat and counts toward your usage. It finds the message box and the buttons by their labels, in the 11 languages the app ships: English, French, German, Spanish (two variants), Italian, Brazilian Portuguese, Indonesian, Hindi, Japanese and Korean.

### When Claude changes

Two things can change. The app has a version. The chat page inside it is loaded from claude.ai and has none, so it can change under the same app version.

- **App:** the versions tested by hand are listed in `TESTED` in `src/chat_wake.rs`. A version that isn't in the list still works when its page passes the check below; `agent-bus chat-wake status` says which case yours is.
- **Page:** the watcher looks for the message box on every new app version, once a day, and whenever a wake can't find it. It doesn't type anything for this. When the box is gone it notifies you once, and mail waits. `agent-bus chat-wake check` does the same on demand.

| Claude app | Tested | Language |
|---|---|---|
| 19.56994.1 | 2026-12-24 | English |

The labels are in the `LABELS` table. The check can't see a renamed stop button, because that one only shows while Claude answers.

`~/.agent-bus/chat-wake/log` says what it did and why it waited. How it works is in `src/chat_wake.rs`.
