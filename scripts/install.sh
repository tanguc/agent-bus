#!/usr/bin/env bash
# install target/release/agent-bus without touching the running copies
#
# usage: scripts/install.sh [dest]    (default ~/.cargo/bin/agent-bus,
#                                     or $AGENT_BUS_INSTALL_DEST)
#
# many serve/doorbell processes execute the installed file. cp over it rewrites
# their pages in place, so copy to <dest>.new, re-sign (Apple Silicon kills an
# unsigned copy at launch), then rename over the old file: new inode, old
# processes keep theirs.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
dest="${1:-${AGENT_BUS_INSTALL_DEST:-${CARGO_HOME:-$HOME/.cargo}/bin/agent-bus}}"
src="$root/target/release/agent-bus"

# the build rewrites target/release/agent-bus in place; anything still running it
# would spin at 100% CPU
if pgrep -f "^$src( |$)" >/dev/null 2>&1; then
  echo "error: processes are running $src:" >&2
  pgrep -fl "^$src( |$)" >&2 || true
  echo "       stop or re-arm them on the installed binary before rebuilding" >&2
  exit 1
fi

(cd "$root" && cargo build --release)

mkdir -p "$(dirname "$dest")"
cp "$src" "$dest.new"
if [ "$(uname -s)" = "Darwin" ]; then
  # macOS ties permissions (chat-wake needs Accessibility) to the signature, so an update
  # keeps the certificate of the copy it replaces. AGENT_BUS_SIGN_ID sets it the first time
  sign="${AGENT_BUS_SIGN_ID:-$(codesign -dvv "$dest" 2>&1 | sed -n 's/^Authority=//p' | head -1)}"
  codesign --force --identifier io.github.tanguc.agent-bus --sign "${sign:--}" "$dest.new"
fi
# a copy that won't launch must not replace a working one
"$dest.new" version >/dev/null
mv -f "$dest.new" "$dest"

echo "installed -> $dest ($("$dest" version))"
