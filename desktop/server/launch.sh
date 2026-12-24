#!/bin/sh
# starts agent-bus for the desktop app: the copy installed on this machine, or the one
# in the extension when there is none or it is newer. the installed copy goes first so
# the app moves along with the other sessions on the bus.
# the app has a short PATH, so look in the usual install dirs before it. stderr ends up
# in the app's MCP log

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

# empty when the file doesn't run here
version() {
  [ -x "$1" ] && "$1" version 2>/dev/null | awk 'NR==1 {print $2}'
}

bundled="$(dirname "$0")/agent-bus"
bundled_v="$(version "$bundled")"

for bin in \
  "${CARGO_HOME:-$HOME/.cargo}/bin/agent-bus" \
  "$HOME/.local/bin/agent-bus" \
  /opt/homebrew/bin/agent-bus \
  /usr/local/bin/agent-bus \
  "$(command -v agent-bus)"
do
  v="$(version "$bin")"
  [ -n "$v" ] || continue
  newest="$(printf '%s\n%s\n' "$v" "$bundled_v" | sort -V | tail -1)"
  [ "$newest" = "$v" ] && exec "$bin" serve
  break
done
[ -n "$bundled_v" ] && exec "$bundled" serve
bad "no agent-bus that runs on this machine: see https://github.com/tanguc/agent-bus#install"
