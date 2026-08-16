# lazyman — rules

Read before writing code. These are constraints, not suggestions. Rationale lives in
`docs/plans/`; this file is the checklist.

## 0. Workspace shape

Two crates. `crates/core` (`lazyman-core`) is pure; `crates/lazyman` is the binary and
holds every dependency. Versions are declared once in the root `[workspace.dependencies]`
and referenced with `workspace = true`.

**Never add a dependency to `crates/core`.** Its near-empty manifest is what makes rule 1
enforceable rather than aspirational — no HTTP client linked means no network calls
possible. If core seems to need a crate, the logic wants to be in the shell.

## 1. The core is pure

`crates/core` is a deterministic state machine. Same `(World, Event)` in, same
`(World', Vec<Effect>)` out — every time, on every machine, forever.

`crates/core/clippy.toml` plus `#![deny(clippy::disallowed_methods, disallowed_types)]`
in `lib.rs` make the rules below **build failures**, not review comments. Don't weaken
them; if one blocks you, the code is in the wrong crate.

Inside `crates/core` the following are **forbidden**:

- `SystemTime::now()`, `Instant::now()`, any clock. Time arrives as `Event::Tick(now_ms)`.
- `rand`, or any unseeded randomness.
- Any I/O: no network, no filesystem, no subprocess, no database.
- `async` / `.await`.
- `HashMap` / `HashSet` iteration — Rust randomises their order per process. Use
  `BTreeMap` / `BTreeSet`. Lookups on a `HashMap` are fine; *iterating* one is a
  determinism bug that DST will catch late and expensively.
- Reading env vars, `std::process::id()`, addresses, or anything else ambient.

The core never *performs* anything. It returns `Effect`s and the shell performs them.

`crates/lazyman` does all the impure work and holds no decision logic. If you're writing
an `if` that decides what should happen next, it belongs in the core.

## 2. Assert the negative space

State what must never be true. Asserts are on in release — a violated invariant is a
bug we want to hear about, not one we want to survive.

- `assert!` for invariants and preconditions. **Not** `debug_assert!` — that compiles
  out, which defeats the point.
- Every public core function asserts its preconditions on entry and its postconditions
  on exit.
- `World::check_invariants()` runs after **every** `step()`. Not a test helper — it runs
  in production too.
- `unreachable!()` for states the type system can't forbid. If it fires, the model of
  the problem is wrong, and continuing means corrupting a real repo.
- Assert what must be *absent*, not just what must be present: no second PR, no comment
  without an idempotency marker, no transition that skips a state.

Panicking is an acceptable outcome. Silently continuing in a broken state is not.

**But:** a panic that repeats on restart is a crash loop. Every issue carries a failure
counter; after 3 panics it is quarantined, reported on the dashboard, and skipped.
Without this, one poisoned issue takes the daemon down forever.

## 3. Determinism rules everywhere

- Effects come out of `step()` in a defined order. Never order them by hash.
- No wall-clock comparisons in logic. Compare `now_ms` values passed in via `Tick`.
- Persist before acting where an action is externally visible, or make the action
  idempotent. Prefer idempotent — see rule 4.
- IDs are derived (hashes of stable inputs), never generated from randomness or time.
- **Every new field on a persisted struct gets `#[serde(default)]`.** A snapshot written
  by an older binary must always load. Without it, adding one field means the next deploy
  cannot deserialise its own state and the daemon exits on startup — a bricked service,
  recoverable only by deleting state. Covered by `tests/snapshot_compat.rs`.

## 4. Every outbound action is idempotent

The daemon *will* be killed between performing an effect and recording that it did.
This is the single most likely source of real damage, so:

- Comments carry `<!-- lazyman:idem:{hash} -->`; check before posting.
- PR branches are named `lazyman/{issue}`; existence is the marker.
- Any new outbound effect needs an answer to "what if we crash immediately after this?"
  before it is written.

## 5. Tests

- **Sim (`crates/core/tests/sim.rs`) is the primary test suite**, and it must stay
  runnable as `cargo test -p lazyman-core` without building the shell — that's the
  development inner loop. New core logic means new invariants and, where it opens a new
  state, a new `sometimes!`.
- `sometimes!("crash during solve", ...)` marks states the simulation must reach. A run
  where a `sometimes!` never fired **fails** — it means the fuzzer explored nothing
  interesting, and a green suite that tested nothing is worse than a red one.
- Model calls in tests use `Model::Replay` against recorded fixtures. Never call the
  real Claude in an automated test.
- Any bug found by the sim gets its seed committed to `tests/seeds.txt` and replayed
  forever.

## 6. Scope

- Six dependencies, all in the root `[workspace.dependencies]`. Adding a seventh needs a
  reason written down in the PR. Adding *any* to `crates/core` needs a much better one.
- No frontend build step. The dashboard is one `include_str!`'d HTML file.
- lazyman never merges a PR. There is no code path that merges. `unreachable!()` if one
  is ever reached.
- lazyman force-pushes only when the branch head is the commit it last wrote. Otherwise
  it comments and stops. A developer's commits are never discarded.
