# Testing: deterministic simulation + negative space

Two techniques that only work together. Negative space programming defines what must
never happen; DST explores the state space hard enough to find out whether it does.
Asserts without a fuzzer are decoration. A fuzzer without asserts has no oracle.

They also close a loop that this project needs specifically: lazyman is an unattended
daemon that mutates a real repository. Its dangerous bugs are not logic errors in
triage, they're *crash-recovery and concurrency* bugs — the daemon dies between opening
a PR and recording that it did, and now there are two. That class of bug is invisible to
example-based tests and is exactly what DST is for.

---

## The enabling decision: pure core, imperative shell

DST is impossible if the state machine performs I/O inline. So it doesn't.

```
        ┌────────────────────────────────────────────┐
        │                 src/core/                  │
        │                                            │
        │   fn step(&mut World, Event) -> Vec<Effect>│
        │                                            │
        │   no clock · no rand · no I/O · no async   │
        │   no HashMap iteration · no env            │
        │                                            │
        │   pure: same input → same output, forever  │
        └────────────────────────────────────────────┘
              ▲                            │
       Events │                            │ Effects
              │                            ▼
     ┌────────┴──────────┐      ┌──────────────────────┐
     │    src/shell/     │      │      src/sim/        │
     │                   │  or  │                      │
     │ forge · model     │      │ fake everything,     │
     │ git · store · web │      │ seeded, fault-       │
     │                   │      │ injecting, crashing  │
     │ REAL — prod & dev │      │ TESTS                │
     └───────────────────┘      └──────────────────────┘
```

The shell holds no decisions. If you're writing an `if` that determines what happens
next, it belongs in the core. The shell only performs what it's told and reports what
happened back as an `Event`.

```rust
enum Event {
    Tick(u64),                       // time enters ONLY here
    IssueSeen(Issue),
    CommentSeen(u64, Comment),
    TriageDone(u64, Verdict),
    SolveDone(u64, Result<Sha, Err>),
    VerifyDone(u64, bool, String),
    PrOpened(u64, u64),
    SpecEdited(u64, u32),
    ForgeFailed(u64, Op, ErrKind),
}

enum Effect {
    Triage(u64), Solve(u64), Verify(u64),
    PostComment { issue: u64, body: String, idem: String },
    OpenPr { issue: u64, head: String, base: String, .. },
    Push { issue: u64, expect_head: Option<Sha> },
    Persist(Snapshot),
}
```

---

## Scope: simulate at the Effect boundary, not the syscall boundary

Antithesis runs the whole system under a deterministic hypervisor, so every syscall,
thread interleaving, and malloc is controlled. We are not doing that, and the difference
matters enough to state plainly.

**We simulate at our own seam.** The `Effect` enum is the boundary; the sim implements
it with fakes. This gets the bug classes we actually fear for perhaps 1% of the
machinery of a full-system simulator.

`ponytail: simulating at the Effect boundary, not the syscall boundary. Ceiling — bugs
inside tokio, axum, reqwest, SQLite, git, or Claude are invisible to the sim. Upgrade
path is madsim (cfg-swaps tokio wholesale) if we ever suspect the runtime rather than
ourselves.`

**In scope for the sim:** our state machine, ordering, idempotency, crash recovery,
fault handling, the spec parser, concurrency between the dashboard and the worker.

**Out of scope, covered elsewhere:**

| Risk | Covered by |
|---|---|
| Is triage's verdict any good? | Calibration against 30 closed issues (phase 1) |
| Does the generated diff actually work? | The real `verify` step, real subprocess |
| Do Gitea and GitHub payloads really match? | Integration tests against live Gitea (phase 0) |
| Bugs inside tokio / SQLite / git / Claude | Nothing. Accepted risk. |

DST proves the orchestration is sound. It says nothing about whether the intelligence is
useful. Don't let a green sim suite create the impression it does.

---

## The harness

```rust
fn run(seed: u64) -> Outcome {
    let mut rng   = Rng::new(seed);          // hand-rolled, see below
    let mut world = World::new();
    let mut sim   = Sim::new();              // fake forge/model/git/store

    for _ in 0..MAX_STEPS {
        sim.maybe_inject_fault(&mut rng);

        if rng.chance(P_CRASH) {
            sometimes!("crash mid-flight");
            world = World::recover(&sim.store);   // in-memory state is DROPPED
        }

        let ev      = sim.next_event(&mut rng);   // delivery order chosen by seed
        let effects = step(&mut world, ev);

        world.check_invariants();                 // the same fn that runs in prod

        for e in effects {
            sim.perform(e, &mut rng);             // may fail, drop, duplicate, or
        }                                         // succeed-then-lose-the-response
        sim.check_global_invariants(&world);
    }

    coverage::assert_every_sometimes_was_hit()
}
```

`tests/sim.rs` runs seeds `0..N` in parallel, plus every seed in `tests/seeds.txt` —
the regression corpus. A seed that ever found a bug is replayed forever.

### The RNG is hand-rolled on purpose

Eight lines of xorshift64\*, not the `rand` crate. `rand` changes its generator
algorithms between releases, which silently invalidates every committed seed. A
regression corpus that stops reproducing after a dependency bump is worse than no
corpus, because you won't notice. Our own generator is frozen by definition.

---

## Fault catalogue

The sim injects, chosen by seed:

- Forge: `500`, `429` + retry-after, connection timeout, malformed JSON
- **Forge: request succeeded but the response was lost.** The most important one — it's
  the entire reason idempotency markers exist.
- Crash between `step()` and `Persist`
- Crash between an effect being performed and being recorded
- Duplicate event delivery (poll is at-least-once)
- Out-of-order event delivery
- Clock jumps forward; `Tick` gaps of hours
- Claude session: fails, times out, returns malformed JSON, returns a valid session
- Verify: passes, fails, times out
- `git push` rejected non-fast-forward
- A dashboard requirements edit landing mid-solve
- The forge re-serving an issue already past the cursor

---

## Invariants — `World::check_invariants()`

Runs after every `step()`, in the sim **and in production**.

| | Invariant |
|---|---|
| I1 | At most one PR per issue. Ever. |
| I2 | `state == PrOpen` ⟹ verification passed. No PR is ever opened on a failing check. |
| I3 | At most one comment per idempotency key. |
| I4 | Every transition is legal per the state machine. No skipping. |
| I5 | A force-push is only ever emitted when `expect_head` equals the commit lazyman last wrote. |
| I6 | No merge effect exists. `unreachable!()` — there is no code path. |
| I7 | The poll cursor is monotonic. |
| I8 | `SPEC-VERSION` is monotonic per issue. |
| I9 | Recovery converges: state rebuilt from the store equals pre-crash state, modulo in-flight effects. |
| I10 | No work is scheduled for an issue in a terminal state. |
| I11 | An issue that has panicked 3 times is quarantined, not retried. |

I2 and I5 are the two that protect a real repository. I9 is the one that only DST can
meaningfully check.

## `sometimes!` — proving the sim explored anything

Borrowed from Antithesis, and the part most people skip. A run in which one of these
never fired **fails the suite**: it means the fuzzer stayed in the shallows and the
green result is meaningless.

- `"crash mid-flight"`
- `"crash between PR created and PR recorded"` ← the idempotency proof
- `"forge returned 429"`
- `"verify failed, no PR opened"`
- `"requirements edited while solving"`
- `"UNCLEAR answered, re-triaged to EASY"`
- `"plan graded REVISE twice"`
- `"push rejected non-fast-forward"`
- `"duplicate event delivered"`

Implementation: `sometimes!` registers a `&'static str` in a set behind
`#[cfg(feature = "sim")]`, and is a no-op otherwise. `assert!` stays live in release —
`sometimes!` is instrumentation and does not.

---

## Consequence for the phases

**Phase 0 gets bigger, and that's the right trade.** Purity cannot be retrofitted — a
state machine that calls the network inline has to be rewritten to become testable, not
adjusted. So phase 0 now delivers:

- the `core` / `shell` split and the `Event` / `Effect` types
- `check_invariants()` with I1–I11 (several will be vacuous until later phases)
- the sim harness, fault injection, and the `sometimes!` registry
- Gitea + compose + seed + both forge arms + poll loop + queue dashboard

Triage is still stubbed and there are still zero Claude calls. But phase 0 now ships
with a fuzzer that runs thousands of crash-and-fault scenarios against the orchestration
before a single real PR is ever opened — which is the only way to trust an unattended
daemon with write access to a repo.

*Ships when:* 10,000 seeds pass, every `sometimes!` fires, and the Gitea/GitHub payload
compatibility question is answered against a live container.
