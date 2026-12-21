# CLAUDE.md

Guidance for Claude (and anyone else) working in this repository. Read
`README.md` for what Beacon is and how its features behave; this file is about
how to write code here.

## Project at a glance

Beacon is a peer-to-peer group chat app for gaming with friends: one call and
one text feed per server, with video and screenshare first. No central
backend; peers talk over iroh QUIC.

```
apps/desktop/src-tauri   Tauri v2 app: commands, events, glue between crates and UI
apps/desktop/ui          plain HTML/CSS/JS frontend (no framework, no bundler)
crates/beacon-core       shared types and wire formats, no I/O
crates/beacon-net        iroh connections, gossip topics, blobs, calls, DMs
crates/beacon-media      voice: capture, noise suppression, AEC, Opus, jitter, mixer
crates/beacon-store      Loro CRDT history, SQLite persistence, identity backups
```

Dependency direction is one way: `core` <- `store` <- `net` <- `desktop`, and
`core` <- `media` <- `desktop`. A lower crate never depends on a higher one,
and nothing in `crates/` knows about Tauri.

## Commands

```sh
cargo fmt --all                                   # format
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                            # all tests
cargo test -p beacon-net                          # one crate
cd apps/desktop && npm ci && npm run check        # UI type check and logic tests (no browser)
cd apps/desktop/src-tauri && cargo tauri dev      # run the app
BEACON_DB=/tmp/alice.db cargo tauri dev           # second local identity
```

On Linux the desktop crate needs the Tauri system packages listed in
`README.md`. Run fmt, clippy and the tests of every crate you touched before
committing.

Releases: bump `version` in `Cargo.toml` and
`apps/desktop/src-tauri/tauri.conf.json`, add `docs/releases/v<version>.md`,
merge to `main`, then run the Release workflow. See `docs/updates.md`.

## Rust coding standards

### General

- Edition 2024, stable Rust. Code must pass `cargo fmt` and
  `cargo clippy -- -D warnings` with no new `#[allow(...)]` unless a comment
  says why.
- Prefer clear over clever. A reader new to the file should follow a function
  top to bottom without jumping around.
- Name things for what they mean in the product (server, member, call, feed,
  beacon), not for how they are implemented.
- Keep `pub` to what other crates actually use. Default to private, then
  `pub(crate)`, then `pub`.

### Errors

- Library crates (`beacon-core`, `beacon-store`) expose typed errors with
  `thiserror`. Application-level code (`beacon-net`, `beacon-media`, the
  desktop app) may use `anyhow` with `.context("what we were doing")`.
- No `unwrap()` or `expect()` on anything that can fail at runtime: network
  input, files, devices, user input, lock poisoning on a hot path. Return the
  error or handle it. `expect("reason")` is fine for true invariants, and the
  reason must say why it cannot fail.
- Never panic on data from a peer. Treat every decoded message as untrusted:
  bound sizes, validate fields, drop and log bad input.
- Tauri commands return `Result<T, String>` (or a serializable error) with a
  message a person can understand; the UI shows it as is.

### Async, threads and real time

- Tokio for networking. Never block a Tokio task: use `spawn_blocking` for
  SQLite, image decoding and other heavy CPU work.
- The audio callback thread is real time: no allocation, no locks that a
  non-real-time thread can hold for long, no logging per frame, no I/O. Hand
  data across with lock-free or bounded channels.
- Every spawned task has an owner that can stop it (a `JoinHandle`, a
  cancellation token, or a dropped channel). No fire-and-forget loops that
  outlive their call or server.
- Bounded channels by default. An unbounded channel needs a comment explaining
  why it cannot grow without limit.

### Unsafe

- `unsafe` only for FFI and platform APIs (WASAPI, Win32). Each block gets a
  `// SAFETY:` comment stating the invariant it relies on. Wrap it in a small
  safe function so callers never write `unsafe` themselves.

### Logging

- Use `tracing`, never `println!`. `debug!` for per-event detail, `info!` for
  lifecycle (joined, left, connected), `warn!` for recoverable problems,
  `error!` for failures the person will notice.
- Never log message contents, keys, backup passwords or tokens.

### Dependencies

- Add a dependency only when it saves real work. Put a one-line comment above
  it in `Cargo.toml` saying why, as the existing entries do. Pin with `=` only
  for a known bug, and say which.
- Shared crates used by several members belong in `[workspace.dependencies]`.

### Tests

- Unit tests sit in a `#[cfg(test)] mod tests` at the bottom of the file, or
  in a sibling `tests.rs` when they outgrow it (as in `beacon-net`).
- Every bug fix comes with a test that fails without the fix, when the bug can
  be reached without real hardware or a real network.
- Tests are deterministic: no sleeps to wait for something to happen, no
  dependence on wall-clock time or test order. Use `tempfile` for disk.
- Never skip, ignore or weaken a test to make a change pass.

## File and function size limits

Small files are easier to review, test and reuse. These limits apply to all
code, Rust and JS alike, not counting tests.

| | Target | Hard limit |
|---|---|---|
| File (Rust, JS, CSS) | under 400 lines | 600 lines |
| Function | under 50 lines | 80 lines |
| Function parameters | 4 or fewer | 6 (use a struct beyond that) |
| Nesting depth | 3 levels | 4 levels |

- A new file must stay under the hard limit.
- Several existing files are already over it (`beacon-store/src/lib.rs`,
  `beacon-net/src/call.rs`, `beacon-core/src/lib.rs`, `beacon-net/src/lib.rs`,
  `beacon-media/src/audio.rs`, `src-tauri/src/lib.rs`, and in the UI
  `call.js` and `main.js`). Do not make them longer. When a change adds real
  code to one of them, move the area you are working in into its own module
  first, in a separate commit with no behaviour change, then make the change.
- Split by responsibility, not by line count: one module per concept
  (e.g. `call/signaling.rs`, `call/video.rs`, `call/state.rs`), with `mod.rs`
  or the parent file holding only the public surface and wiring.
- Long `match` statements over message types are fine if each arm is a call to
  a named function.

## Reuse and abstraction

- **Look before you write.** Before adding a helper, search the workspace for
  one that already does it. Shared types and wire formats live in
  `beacon-core`; storage helpers in `beacon-store`; connection and gossip
  plumbing in `beacon-net`. Reuse them instead of copying.
- **Rule of three.** Duplicate once if you must; on the third copy, extract a
  shared function, type or trait. Don't build an abstraction for a single
  caller.
- **One source of truth.** Constants (limits, timeouts, sizes, protocol
  versions) are defined once as named `const`s near the code they govern and
  imported elsewhere. No magic numbers in logic.
- **Types over flags.** Use enums and newtypes (like `ServerId` and `MessageId` from the
  `hex_id!` macro in `beacon-core`) instead
  of `bool` parameters, raw strings and bare integers. Make invalid states
  unrepresentable where it is cheap to do so.
- **Separate pure logic from I/O.** Parsing, validation, merging and state
  transitions are plain functions or methods with no network, disk or clock
  access, so they can be unit tested. I/O code stays thin and calls into them.
- **Traits only at real seams.** Introduce a trait when there are two
  implementations or a test needs a fake (e.g. an audio device, a transport).
  Prefer generics or concrete types otherwise; avoid `Box<dyn Trait>` in hot
  paths.
- **Keep layers honest.** Tauri commands in `src-tauri` translate between the
  UI and the crates; they hold no business logic. Logic that a second client
  could reuse belongs in `crates/`.
- **Composition over deep wrapping.** Small structs that own one concern each,
  composed together, beat one large struct with many optional fields.
- **Delete dead code.** No commented-out blocks and no unused functions kept
  "just in case"; git has the history.

## Frontend (apps/desktop/ui)

- Plain scripts loaded from `index.html`, no framework or build step. Keep it that way unless the
  change is discussed first.
- `npm run typecheck` (in `apps/desktop`) checks the scripts with TypeScript
  without compiling anything. Fix what it reports rather than silencing it;
  add a JSDoc `@type` or `@param` where it can't infer a type, and declare
  shared globals in `apps/desktop/types/`.
- Same size limits as above. Split by feature (`chat.js`, `call.js`,
  `media.js`) and pull shared helpers into a common module rather than
  copying them between files.
- Set untrusted text (messages, names, link previews) with `textContent`,
  never `innerHTML`. Attach handlers with `addEventListener`.
- All colours and spacing come from the CSS variables in `themes.css` so every
  theme works; no hard-coded colours in components.

## Comments and docs

- Comments explain why, not what. The existing code favours short plain
  sentences above the item; keep that style.
- Every `pub` item in `crates/` gets a `///` doc comment.
- When a change alters behaviour a person can see, update the matching section
  of `README.md` in the same change.

## Commits and pull requests

- One logical change per commit, with a message in the imperative that says
  what changed for the person using Beacon.
- Refactors (moves, splits, renames) go in their own commits, separate from
  behaviour changes, so they are easy to review.
- Work on a branch and open a pull request into `main`; never push to `main`
  directly.
