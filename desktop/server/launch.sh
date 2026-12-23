#!/bin/sh
# starts the installed agent-bus for the desktop app. the app has a short PATH, so
# look in the usual install dirs first. stderr ends up in the app's MCP log

bad() {
  echo "agent-bus: $1" >&2
  exit 1
}

for v in "$AGENT_BUS_TEAM" "$AGENT_BUS_ALIAS"; do
  case "$v" in
    ''|*[[:space:]/~]*|*'${'*)
      bad "team and alias must be set, without spaces, / or ~ (got '$AGENT_BUS_TEAM' and '$AGENT_BUS_ALIAS'); fix them in the extension settings" ;;
  esac
done

for bin in \
  "${CARGO_HOME:-$HOME/.cargo}/bin/agent-bus" \
  "$HOME/.local/bin/agent-bus" \
  /opt/homebrew/bin/agent-bus \
  /usr/local/bin/agent-bus \
  "$(command -v agent-bus)"
do
  [ -x "$bin" ] && exec "$bin" serve
done
bad "no agent-bus binary found; run 'task install' in the agent-bus repo, then restart this app"
