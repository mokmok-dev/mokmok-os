# mokmok-os

Event-sourced agent runtime. SQLite is the only durable store; every state change is an event.

## Invariants

- Events are append-only. Nothing updates or deletes a row in `events`; a correction is a new event.
- `(stream_id, version)` is unique and versions are consecutive from 1. A write names the version it expects and fails on any other.
- A `command_id` applies at most once. A replay returns the recorded version and adds no rows; reusing it on another stream is an error, not a retry.
- Side effects are driven by the outbox written in the same transaction as the event, never by polling the event log.
- One writer process per database. Readers use their own connections.
- A prompt prefix may be reused for a fork only when `prefix_hash` matches exactly: model, tool schemas, system prompt and the shared history bytes. Never rewrite the head of a history to fit a cache.

## Verification

- Every state machine is a pure `transition(phase, event) -> Option<phase>` table, exhaustively checked with stateright and proptest.
- Anything under `crates/` must reach 100% killed with `cargo mutants`. A surviving mutant is a test hole, so add the test instead of deleting the code. If a mutant is genuinely equivalent, record why.
- `cargo clippy --all-targets --all-features -- --deny warnings` and `cargo fmt --check` must pass before a commit.
- The `nix develop` shell and the CI derivation do not always carry the same clippy build, so the local gate is `nix build .#checks.$(nix eval --impure --raw --expr builtins.currentSystem).clippy -L`: it is the derivation CI builds, and it catches lints the shell misses.
