# TODO

Open items only. Shipped work is in the git history and tags.

- Team select in the wizard already fuzzy-filters (inquire). Document it, and consider showing agent counts inline.
- Add `--yes` / a non-interactive guard so CI never blocks on a prompt.
- `agent-bus version` shows `-dirty` from `build.rs` on a dirty tree. Build releases from a clean tree, or stop printing the suffix.
- A2A on the wire (tasks and Agent Cards), deferred until a non-CLI, cross-machine or cross-vendor agent needs to join. Auth, signed cards and SSE come later still.
