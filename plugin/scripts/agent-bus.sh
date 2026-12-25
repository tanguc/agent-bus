#!/bin/sh
# runs agent-bus for the plugin: `serve` is the MCP server, `wait` the hook that wakes
# the session. uses the copy installed on this machine when it is recent enough, else
# the release pinned in release.env, downloaded once into the plugin's data dir

AGENT_BUS_CLIENT=plugin
export AGENT_BUS_CLIENT
# the project's .agent-bus names the session, not the shell it was started from
unset AGENT_BUS_TEAM AGENT_BUS_ALIAS

. "$(dirname "$0")/../release.env"
data="${CLAUDE_PLUGIN_DATA:-$HOME/.agent-bus/plugin}"
cached="$data/agent-bus-$VERSION"

bad() {
  echo "agent-bus: $1" >&2
  exit 1
}

recent() {
  [ -x "$1" ] || return 1
  v="$("$1" version 2>/dev/null | awk 'NR==1 {print $2}')"
  [ -n "$v" ] && [ "$(printf '%s\n%s\n' "$v" "$MIN_VERSION" | sort -V | tail -1)" = "$v" ]
}

for bin in \
  "${CARGO_HOME:-$HOME/.cargo}/bin/agent-bus" \
  "$HOME/.local/bin/agent-bus" \
  /opt/homebrew/bin/agent-bus \
  /usr/local/bin/agent-bus \
  "$(command -v agent-bus)" \
  "$cached"
do
  recent "$bin" || continue
  # runs in the middle of a turn, where a failure (an agent-bus without --busy) would stop it
  [ "$2" = --busy ] && { "$bin" "$@" 2>/dev/null; exit 0; }
  exec "$bin" "$@"
done

# a hook must never fail a session or race the server for the download
[ "$1" = serve ] || exit 0

how="install it with: cargo install --git https://github.com/tanguc/agent-bus"
[ "$(uname -s)" = Darwin ] || bad "no ready-made binary for $(uname -s) yet; $how"
[ -n "$SHA256_MACOS" ] || bad "agent-bus $MIN_VERSION or newer is not installed; $how"

name="agent-bus-$VERSION-macos-universal.tar.gz"
url="https://github.com/tanguc/agent-bus/releases/download/v$VERSION/$name"
mkdir -p "$data" || bad "can't write to $data"
tmp="$(mktemp -d "$data/get.XXXXXX")" || bad "can't write to $data"
trap 'rm -rf "$tmp"' EXIT
curl -fsSL --proto '=https' --max-time 25 -o "$tmp/$name" "$url" || bad "could not download $url; $how"
got="$(shasum -a 256 "$tmp/$name" | awk '{print $1}')"
[ "$got" = "$SHA256_MACOS" ] || bad "checksum mismatch for $url (got $got)"
tar -xzf "$tmp/$name" -C "$tmp" agent-bus || bad "could not unpack $name"
recent "$tmp/agent-bus" || bad "the downloaded agent-bus does not run on this Mac; $how"
mv -f "$tmp/agent-bus" "$cached" || bad "can't write to $cached"
rm -rf "$tmp"
trap - EXIT
exec "$cached" "$@"
