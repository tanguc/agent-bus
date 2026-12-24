#!/usr/bin/env bash
# build what other people download, into target/dist:
#   agent-bus-<version>-macos-universal.tar.gz   the binary
#   agent-bus-<version>.mcpb                     the desktop extension, binary included
#   SHA256SUMS
# nothing is uploaded. the binary is signed ad hoc unless AGENT_BUS_SIGN_ID names a
# Developer ID certificate
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
dist="$root/target/dist"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)"
targets=(aarch64-apple-darwin x86_64-apple-darwin)
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

[ "$(uname -s)" = Darwin ] || { echo "error: the macOS build needs lipo and codesign, run it on a Mac" >&2; exit 1; }

# panic messages carry source paths; keep the builder's home out of a public binary
export RUSTFLAGS="--remap-path-prefix=$root=agent-bus --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo --remap-path-prefix=$HOME=home"
export MACOSX_DEPLOYMENT_TARGET=11.0
(cd "$root" && cargo build --release --target "${targets[0]}" --target "${targets[1]}")

rm -rf "$dist"
mkdir -p "$dist" "$stage/bin" "$stage/ext"
lipo -create -output "$stage/bin/agent-bus" \
  "$root/target/${targets[0]}/release/agent-bus" \
  "$root/target/${targets[1]}/release/agent-bus"
if [ -n "${AGENT_BUS_SIGN_ID:-}" ]; then
  codesign --force --options runtime --timestamp --sign "$AGENT_BUS_SIGN_ID" "$stage/bin/agent-bus"
else
  codesign --force --sign - "$stage/bin/agent-bus"
fi
if strings -a "$stage/bin/agent-bus" | grep -qF "$HOME"; then
  echo "error: the binary contains paths under $HOME" >&2
  exit 1
fi

cp "$root/LICENSE" "$root/README.md" "$stage/bin/"
tar -czf "$dist/agent-bus-$version-macos-universal.tar.gz" -C "$stage/bin" agent-bus LICENSE README.md

cp -R "$root/desktop/." "$stage/ext/"
cp "$root/LICENSE" "$stage/ext/"
cp "$stage/bin/agent-bus" "$stage/ext/server/agent-bus"
sed "s/\"version\": \"0.0.0\"/\"version\": \"$version\"/" "$root/desktop/manifest.json" > "$stage/ext/manifest.json"
grep -q "\"version\": \"$version\"" "$stage/ext/manifest.json"
# pack validates the manifest first
npx -y @anthropic-ai/mcpb@2.1.2 pack "$stage/ext" "$dist/agent-bus-$version.mcpb" >/dev/null

(cd "$dist" && shasum -a 256 agent-bus-* > SHA256SUMS && cat SHA256SUMS)
echo "built -> $dist"
