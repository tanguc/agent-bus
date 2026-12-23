#!/usr/bin/env bash
# pack desktop/ into target/agent-bus.mcpb, with the version from Cargo.toml
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
out="$root/target/agent-bus.mcpb"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

mkdir -p "$root/target"
cp -R "$root/desktop/." "$stage/"
sed "s/\"version\": \"0.0.0\"/\"version\": \"$version\"/" "$root/desktop/manifest.json" > "$stage/manifest.json"
grep -q "\"version\": \"$version\"" "$stage/manifest.json"

# pack validates the manifest first
npx -y @anthropic-ai/mcpb@2.1.2 pack "$stage" "$out"
echo "built -> $out"
