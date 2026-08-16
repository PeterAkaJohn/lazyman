# lazyman

A daemon that watches a repo's issues, decides which ones actually need a developer,
does the ones that don't, and refuses to let the ones that do start until someone has
thought them through.

Two claims it has to earn:

1. Most tickets are easy, and easy ones shouldn't consume a developer.
2. The expensive failures are tickets that *looked* easy. Catching those early is the
   whole point.

If triage can't tell those apart, nothing else in this document matters. See
[Calibration](#calibration-do-this-before-phase-1) — it is the cheapest way to find out,
and it happens before we build the intelligence.

---

## Architecture: two seams, nothing else

Everything hangs off exactly two interfaces. They exist because each has two real
implementations that ship — not for future-proofing.

```
                    ┌─────────────────────────────┐
   poll / webhook   │                             │   claude -p
  ┌────────────────▶│         lazyman             │──────────────┐
  │                 │  state machine + queue      │              │
  │                 │  SQLite (bookkeeping)       │              │
  │  ┌─────────────▶│  tiny_http (dashboard)      │              │
  │  │              └─────────────────────────────┘              │
  │  │                      │           │                        │
  │  │                      ▼           ▼                        ▼
  │  │              ┌───────────┐  ┌─────────┐          ┌────────────────┐
  │  │              │   Forge   │  │   git   │          │     Model      │
  │  │              └───────────┘  │ (shell) │          └────────────────┘
  │  │               ╱         ╲   └─────────┘           ╱            ╲
  │  │        GitHub            Gitea                ClaudeCli       Replay
  │  │        (prod)            (dev)                 (real)      (recorded)
  │  │           │                │                                    │
  └──┼───────────┘                │                                    │
     └────────────────────────────┘                            tests, offline, free
```

**`Forge`** — everything that touches issues and PRs. An `enum`, not a trait: the set of
implementations is closed, known at compile time, and picked once at startup from an env
var. Two arms and a `match` beat dynamic dispatch here, and it sidesteps the fact that
`async fn` in traits still isn't `dyn`-compatible.

```rust
enum Forge { GitHub(GitHub), Gitea(Gitea) }

impl Forge {
    async fn issues_since(&self, cursor: &Cursor) -> Result<Vec<Issue>>;
    async fn comments(&self, issue: u64) -> Result<Vec<Comment>>;
    async fn comment(&self, issue: u64, body: &str, idem: &str) -> Result<()>;
    async fn open_pr(&self, head: &str, base: &str, title: &str, body: &str, idem: &str) -> Result<u64>;
    async fn update_pr(&self, pr: u64, body: &str) -> Result<()>;
    fn clone_url(&self) -> String;
}
```

### Why REST and not `gh`

`gh` is a wrapper over the same REST API we'd be calling anyway, and **Gitea's API is
deliberately GitHub-shaped** — same resources, near-identical JSON for `Issue`,
`Comment`, and `PullRequest`, differing mainly by an `/api/v1` path prefix. So one REST
client covers both forges, and the two arms differ by a base URL and a handful of field
names.

The alternative isn't "gh for both" — Gitea doesn't speak `gh`. It's `gh` in prod and
something else in dev, which puts the divergence in the exact seam that exists to
prevent divergence. Prod would exercise a code path dev never touches.

Concretely, opening a PR without `gh`:

```
POST {base}/repos/{owner}/{repo}/pulls
Authorization: Bearer {token}
{"title": "...", "head": "lazyman/43", "base": "main", "body": "..."}
```

That's the whole thing. GitHub and Gitea accept the same request; only the base URL
differs. `gh` would be running that same call for us.

**Where `gh` genuinely wins, and what we give up:** it handles auth, pagination, and
rate-limit backoff for free — including GitHub App installation tokens, which expire
hourly and need JWT signing. For v1 we use a fine-grained PAT and none of that is real
work. If lazyman ever needs to run as a GitHub App, that's the one place this decision
costs us, and it's ~40 lines of JWT + token refresh, not a rewrite.

**Verify this in phase 0.** The claim that Gitea's payloads are close enough to share a
parser is load-bearing and comes from documentation, not from having run it. Phase 0's
job is to prove it against a live container before anything is built on top.

`octocrab` is deliberately not used: it's a broad GitHub client, we need six calls, and
adopting it for GitHub while hand-rolling Gitea reintroduces the asymmetry.

**Idempotency.** Neither forge has idempotency keys, and a daemon that crashes
mid-comment must not post twice. So `comment()` embeds `<!-- lazyman:idem:{hash} -->`
in the body and scans existing comments for that marker before posting. Crash-safe,
no extra state, survives a wiped database. Same trick for PRs via the branch name.

**`Model`** — every call into Claude. Same reasoning, same shape:

```rust
enum Model { ClaudeCli(ClaudeCli), Replay(Replay) }

impl Model {
    async fn run(&self, cwd: &Path, prompt: &str, tx: broadcast::Sender<Event>) -> Result<Session>;
}
```

- `ClaudeCli` → `claude -p --output-format stream-json --verbose --dangerously-skip-permissions`
- `Replay` → replays a recorded `.jsonl` from `tests/fixtures/` through the same channel

`stream-json` is what feeds the live "here's what Claude is doing" view in both the
dashboard and the CLI. Every real session gets recorded to `tests/fixtures/`, which
makes them replayable — that is the entire testing strategy for anything
model-dependent. Deterministic, offline, free.

On `--dangerously-skip-permissions`: it's acceptable **because of where it runs**, not
because the flag is fine. Disposable container, scratch clone, throwaway branch, never
the base branch. If lazyman ever runs outside a container, this decision gets reopened.

---

## State machine

One row per issue. Every transition is a committed DB write, so a crash resumes exactly
where it stopped.

```
                    NEW
                     │
                     ▼
                 TRIAGING ◀──────────────────────┐
                     │                           │
        ┌────────────┼────────────┐              │
        ▼            ▼            ▼              │
      EASY        UNCLEAR       HARD             │
        │            │            │              │
        │            ▼            ▼              │
        │     AWAITING_CLIENT  AWAITING_PLAN ◀─┐ │
        │            │            │            │ │
        │            │            ▼            │ │
        │            │         GRADING ────────┘ │
        │            │            │      revise  │
        │            │            ▼              │
        │            │         PLAN_OK           │
        │            │            │              │
        └────────────┼────────────┘              │
                     │        answer arrives ────┘
                     ▼
                  SOLVING  ◀─────────────┐
                     │                   │
                     ▼                   │
                 VERIFYING               │ requirements edited
              ┌──────┴──────┐            │
              ▼             ▼            │
        VERIFY_FAILED    PR_OPEN ────────┘
              │
              ▼
        comments why, opens no PR
```

Rules that are not negotiable:

- **A PR never opens with failing verifications.** Fail → comment with the output, stop.
- **lazyman never merges.** A human does.
- **Triage reads the code, not just the ticket.** "Add an export button" is easy or
  three weeks depending on what's already there. Classification without repo exploration
  is guessing, and guessing is the failure mode we're trying to fix.
- **UNCLEAR blocks assignment.** This is the highest-value state. Day-40 disasters are
  almost always underspecified rather than technically hard.

---

## Storage: git vs SQLite

Two stores, different jobs. Getting this split wrong is how it becomes a mess.

| | Lives in | Why |
|---|---|---|
| The spec — problem, criteria, alternatives, verify commands, manual steps | `.lazyman/{issue}.md` in the target repo | Reviewable in the PR diff, versioned with the code it describes, survives lazyman being deleted |
| Cursor, state, retries, idempotency markers, session transcripts, audit log | SQLite, one file, daemon-local | Bookkeeping. Nobody reviews it. Needs concurrent writes from daemon + dashboard, which SQLite gives free |

The spec is the contract; the database is scaffolding. If the database is lost, lazyman
re-derives its state from the repo and the forge — losing it costs a re-poll, not data.

### Spec format

Line-prefix parseable, no YAML parser, readable as prose in a PR:

```markdown
# 43: Add CSV export to invoices

VERDICT: EASY
ESTIMATE: 1
SPEC-VERSION: 3

## Problem
The client reconciles against SAP monthly and does it by hand. They asked for a
button; what they need is the data in SAP's column order.

## Done when
- [ ] Export includes every column shown in the table
- [ ] Column order matches SAP's import template

## Verify
```sh
cargo test invoice_export
```

## Manual verify
1. Open an invoice list with >1 page
2. Export, confirm row count matches the unpaginated total
```

`SPEC-VERSION` is the optimistic-concurrency token for dashboard edits. Client sends the
version it read; mismatch → 409 and show the diff. Ten lines, kills the lost-update bug.

---

## Dependencies

Rust edition 2024. Versions current as of 2026-08-16, pinned at the minor:

```toml
tokio       = { version = "1.53", features = ["rt-multi-thread", "macros", "process", "signal", "sync"] }
axum        = "0.8"
reqwest     = { version = "0.13", features = ["json", "rustls-tls"], default-features = false }
serde       = { version = "1.0", features = ["derive"] }
serde_json  = "1.0"
rusqlite    = { version = "0.40", features = ["bundled"] }
```

Six crates. No `libgit2` — `git` is shelled out to and is already a hard requirement of
the container. No `octocrab`. No frontend build step: the dashboard is a single
`include_str!`'d HTML file with inline CSS and JS, so the container ships one static
binary and nothing else.

### Why tokio, having argued against it

The first draft of this plan said threads. That was wrong, for two specific reasons —
though not for the usual one.

**The usual argument for async does not apply here.** This workload is subprocess-bound,
not socket-bound. A triage is a multi-minute `claude` session; the API calls are perhaps
six per poll; the dashboard will have single-digit viewers. Nothing here is waiting on
thousands of sockets, and "async is faster" is not the reason.

**The real reason is streaming Claude's stdout to N viewers.** You asked the CLI to
export what Claude is doing, and the dashboard shows the same stream live. That is one
subprocess's stdout fanned out to an unknown number of SSE connections that come and go
mid-session. `tokio::process` + `BufReader::lines()` + `tokio::sync::broadcast` is
precisely that shape, and the equivalent with threads is a hand-rolled fan-out with
per-subscriber buffering and disconnect handling. Async is genuinely less code here.

**The second reason is that the dashboard grew.** When it was one read-only page,
`tiny_http` was fine. Choosing editable requirements turned it into a real web app —
routing, JSON bodies, optimistic-concurrency 409s, an auth cookie, SSE. `axum` gives all
of that; `tiny_http` means hand-rolling it.

**What it costs:** `rusqlite` is blocking, so storage calls get wrapped in
`spawn_blocking`. That's the only place — `git` and `claude` both go through
`tokio::process`, so they're natively async. One module pays the tax.

**What it saves later:** sync and async traits are not interchangeable. Migrating both
seams later would mean rewriting both. Doing it now costs nothing extra.

**And async stops at the core.** `src/core/` is sync and pure — `step()` is an ordinary
function returning `Vec<Effect>`. Async lives entirely in the shell, which means the
deterministic half of the program has no executor, no scheduling nondeterminism, and
nothing for the simulator to have to control. Adding tokio and adding a pure core sound
contradictory; they're the opposite. Pushing all the async into the shell is what keeps
the core simulatable.

---

## Layout

A two-crate workspace. The split is not tidiness — it is what makes the purity rule
mechanical instead of aspirational.

```
Cargo.toml                     [workspace] — all versions declared once
crates/
  core/                        lazyman-core — PURE
    Cargo.toml                 ONE dependency: serde (derive only)
    clippy.toml                bans SystemTime::now, Instant::now, env, HashMap, HashSet
    src/
      lib.rs                   #![deny(clippy::disallowed_methods, disallowed_types)]
      world.rs                 World, Event, Effect, step()
      spec.rs                  parse/render .lazyman/*.md
      invariants.rs            check_invariants() — runs in prod too
      sim/                     the DST harness — fakes the whole shell
        rng.rs                 hand-rolled xorshift64*, frozen forever
        faults.rs              fault catalogue
        harness.rs             seeded loop, crash injection
    tests/
      sim.rs                   seeds 0..N + seeds.txt
      seeds.txt                regression corpus: every seed that ever found a bug

  lazyman/                     the binary — IMPURE shell, holds no decisions
    Cargo.toml                 tokio, axum, reqwest, serde, serde_json, rusqlite
    src/
      main.rs                  wiring, subcommands (daemon, chat)
      forge/                   mod.rs (enum) + github.rs + gitea.rs
      model/                   mod.rs (enum) + claude_cli.rs + replay.rs
      git.rs                   clone/branch/commit/push via tokio::process
      store.rs                 SQLite — the only spawn_blocking site
      web.rs                   axum dashboard + JSON API
      daemon.rs                poll loop, work queue, Event/Effect pump
      dashboard.html           include_str!'d, inline CSS+JS, no build step
    prompts/                   triage.md, solve.md, grade.md (include_str!)
    tests/fixtures/            recorded stream-json sessions for Model::Replay

docker/                        compose.yml, seed.sh
.lazyman/                      specs (dogfooding: lazyman on lazyman)
```

### Why a workspace

**The compiler enforces purity.** `lazyman-core` links no HTTP client, no database, and
no async runtime, so I/O from the core isn't discouraged — it's unavailable. The escapes
std still offers are closed by `crates/core/clippy.toml` plus a crate-level `deny`,
which turns `SystemTime::now()` or a `HashMap` into a build failure rather than a code
review comment. Verified working, and verified *not* to apply to the shell, which uses
both freely.

A rule I have to remember every session gets violated eventually. A rule `cargo` enforces
does not — and DST, which is the whole test strategy, collapses the moment something
nondeterministic slips into the core.

**The fuzzer's inner loop stays fast.** The sim lives in the core crate, so
`cargo test -p lazyman-core` runs thousands of seeds without ever building tokio, axum,
or reqwest. Development is "loop the fuzzer while editing the state machine", and that
loop should be seconds.

Two crates, not four. The `chat` CLI is a subcommand of the same binary, not a third
crate — one binary, subcommands.

The `core` / `shell` boundary is the load-bearing decision in this whole design. See
`docs/plans/01-testing-and-invariants.md`.

---

## Dev environment

```
docker compose up
  ├─ gitea    :3000   real issues, PRs, webhooks, UI
  ├─ lazyman  :8080   daemon + dashboard
  └─ seed.sh          creates the repo, pushes $SEED_REPO into it, opens test issues
```

`SEED_REPO` defaults to the working directory, so lazyman's first target repo is
lazyman. Dogfooding is not a stunt here — it's the only backlog available at phase 0.

Prod flips two env vars and nothing else:

```
LAZYMAN_FORGE=github|gitea
LAZYMAN_BASE_URL=...
LAZYMAN_REPO=owner/name
LAZYMAN_TOKEN=...
LAZYMAN_POLL_SECS=60
```

Polling, not webhooks. Webhooks need public ingress, and at a few issues a day a 60s
poll is indistinguishable. Webhooks become worth it if the dashboard ever needs to feel
live — the `Forge` seam already has the right shape for it.

---

## Testing

Full design in **`docs/plans/01-testing-and-invariants.md`**. Summary:

1. **Simulation (primary)** — the pure core driven by a seeded fuzzer that injects
   crashes, forge failures, lost responses, duplicate deliveries, and clock jumps.
   `check_invariants()` after every step is the oracle; `sometimes!` markers prove the
   run explored anything. Thousands of seeds per `cargo test`, no network, no tokens.
2. **Integration** — real Gitea in Docker, `Model = Replay`. Proves the shell actually
   talks to a real forge, and answers whether GitHub and Gitea payloads share a parser.
3. **Live smoke** — real Gitea, real Claude, one issue, by hand before a release.
   Records new fixtures as a side effect.

Layer 1 covers the orchestration and nothing else. It cannot tell you whether triage's
verdicts are any good — that's calibration — nor whether a generated diff works, which
is what the real `verify` step is for. A green sim suite is not evidence the product
works, only that it doesn't corrupt anything while being wrong.

---

## Calibration (do this before phase 1)

Point triage at 30 already-closed issues in a real repo, read-only, and compare its
verdicts against what actually happened — days spent, times reopened, whether the client
came back unhappy.

Cost: one afternoon. What it tells you: whether the premise holds at all. If triage
can't beat a coin flip on "this looked easy but wasn't", stop and rethink before
building phases 2–5 on top of it.

Do this early, while it's still cheap to be wrong.

---

## Phases

Each phase ships something usable and testable on its own.

### Phase 0 — the harness, no intelligence
The `core`/`shell` split and the `Event`/`Effect` types. `check_invariants()` with
I1–I11. The simulation harness, fault injection, and the `sometimes!` registry. Docker
compose with Gitea. Seed script. `Forge` with both arms. Poll loop. SQLite. Dashboard
showing the queue. **Triage is a stub that marks everything UNCLEAR** — zero Claude calls.

Bigger than the original phase 0, deliberately. Purity can't be retrofitted: a state
machine that calls the network inline gets rewritten to become testable, not adjusted.
Paying for it now is cheaper than paying for it at phase 4.

*Ships when:* 10,000 seeds pass with every `sometimes!` fired; open an issue in Gitea →
it appears on the dashboard within 60s → `docker kill` mid-flight → restart → no
duplicate comments, no lost state. Plus the one open question this phase exists to
answer: **do GitHub and Gitea payloads actually share a parser**, or does the enum need
more than a base URL between its arms? Find out here, against a live container, before
six phases are stacked on the assumption.

**Status: shipped.** 10,000 seeds pass with every `sometimes!` fired. Verified live
against Gitea 1.24.7 in Docker: three issues polled, triaged and commented; `docker kill`
mid-flight then restart recovers with exactly one comment per issue; a client reply
re-triages exactly once rather than once per poll.

### Answer to the open question: can one client serve both forges?

**Yes, but the assumption was not free.** Two divergences, both found by actually
running it:

1. **`pull_request` on the issues endpoint — confirmed.** Gitea returns the field on
   every issue, `null` for issues and populated for PRs, exactly as GitHub does. The
   filter is load-bearing: without it lazyman triages its own PRs forever.
2. **Duplicate head branch: GitHub answers 422, Gitea answers 409.** This shipped
   broken — `open_pr` recovered only on 422, so on Gitea a lost response after PR
   creation would fail, retry, fail again, and quarantine the issue. The PR half of the
   idempotency guarantee was void on the dev forge.

The fix generalises rather than adding the second code: **`open_pr` no longer matches on
status at all.** Any failure is followed by a lookup by head ref, and an existing PR
means the create effectively succeeded. Correct on both forges and on whatever a future
version returns.

Regression coverage for both lives in `crates/lazyman/tests/forge_live.rs`, `#[ignore]`d
so it only runs against a live forge. That is the layer that found them; the simulator
structurally cannot — it verifies our own logic, not whether a forge behaves the way we
assumed.

Three bugs in the dev environment itself also surfaced, worth noting because each was
invisible until run: a mandatory `env_file` deadlocked compose against the script that
creates it; `|| echo "(exists)"` swallowed the resulting failure and re-surfaced it three
steps later as an unexplained 401; and `rust:1.97-slim` floats ahead of
`debian:bookworm-slim`, so the binary died on a missing `GLIBC_2.38`. Both stages now pin
the same Debian release.

This de-risks every structural decision without burning a single token, and hands phases
1–5 a fuzzer that has already run thousands of crash scenarios against the orchestration
before it is ever trusted with write access to a real repo.

### Phase 1 — triage + the question loop
Claude explores the clone and classifies. UNCLEAR posts questions for the client and
blocks. Session events stream to the dashboard. Fixtures get recorded.

*Ships when:* the calibration set produces defensible verdicts.

**Status: built and verified live in the container.** Three probe issues against this
repo, all three verdicts correct and all three states right — EASY → Solving (correctly
quarantined on the phase 2 stub), UNCLEAR → AwaitingClient, HARD → AwaitingPlan.

**Cost: ~$0.40–1.14 per issue**, ~$0.65 average, because triage is a full Claude Code
session exploring the repo rather than a cheap classification. At tens of issues a day
that is real but not alarming. Revisit if volume grows; do not pre-optimise it.

**The spec file is the structured output.** The model writes `.lazyman/{n}.md` and the
shell parses the verdict back out with the same parser CI will use. That beats asking
for JSON: the artifact we keep and the machine-readable answer are one object, so they
cannot disagree.

**Triage sessions are hermetic.** `CLAUDE_CONFIG_DIR` points at a directory holding
credentials and nothing else. Without it, whatever the operator has in their own
`~/.claude/settings.json` — SessionStart hooks, output styles, plugins — is injected
into every session, and a verdict silently depends on which machine the daemon runs on.
This was not hypothetical: the development machine had a hook that rewrites how the
model approaches problems.

**Verdict stability — measured, and my earlier claim was wrong.**

I first reported that verdicts were nondeterministic, because "Support GitLab as a third
forge" came back UNCLEAR on one run and HARD on the next. That comparison had a confound:
the two runs saw **different repository content**, because code had been pushed in between.
The input changed, so the verdict changing proves nothing.

Measured properly — `calibrate 30` twice, same six issues, same repository state:

| issue | run A | run B | |
|---|---|---|---|
| #7 Support GitLab as a third forge | HARD | HARD | — |
| #6 Make the dashboard better | UNCLEAR | UNCLEAR | — |
| #5 Add a `--version` flag | EASY | EASY | — |
| #3 Make it faster | UNCLEAR | UNCLEAR | — |
| #2 Fix the crash on empty search | UNCLEAR | UNCLEAR | — |
| #1 Add CSV export to the invoice list | UNCLEAR | UNCLEAR | — |

**6/6 identical, including the EASY.** $6.89 and $5.94 for the two runs — about $1 an issue.

That is evidence, not proof: six issues, all synthetic, all opened and closed the same day,
so `days` is 0 for every row and the set carries **no signal at all** about the failure
this project exists to catch — a ticket that looked easy and took forty days. Run it twice
on a real backlog before trusting it. But "verdicts are unstable" is not something this
measurement supports, and it should not have been stated as a finding.

**Known gap: quarantine is permanent.** Nothing un-quarantines an issue, so a transient
outage that burns three retries parks it forever. Fine while a human watches the
dashboard; needs a retry action before this runs unattended.

### Phase 2 — solve + verify + PR
The EASY path end to end: branch → Claude writes the diff → verify commands run →
pass opens a PR, fail comments the output and opens nothing.

*Ships when:* an EASY issue in Gitea becomes a mergeable PR unattended, and a
deliberately-broken one produces no PR.

**Status: shipped, verified live.** Issue #5 ("add a `--version` flag") went
triage → EASY → solve → verify → **PR #8**, unattended, in one run. The diff was ten
lines in the right place, in the surrounding style, and it moved an existing binding up
rather than duplicating it. The PR body recorded the two decisions the spec left open,
named what it deliberately left alone, and volunteered that it had not run the manual
Docker steps.

Both halves of the ship criterion held: the run *before* the parser fix failed
verification and correctly opened **no PR at all**, commenting the failing output
instead.

**I5 is real now.** `push` uses `--force-with-lease` — git's own primitive for "only if
the remote is still where I think it is" — so there is no check-then-push race to lose.
A branch that exists with no recorded head is adopted only when its tip commit is
lazyman's own; anything else is a developer's work and the push is refused. That adopt
path was exercised for real: a branch left behind by an earlier crashed run was picked
up correctly on the next attempt.

**Deployment constraint, learned the hard way: the runtime image must be able to build
and test the target repo.** `verify` runs the spec's own commands, so a missing toolchain
reads as a failing check — no PR ever opens and every EASY issue quarantines after three
tries. That is a property of the deployment, not a bug in lazyman, and it means the image
is built per target: ours carries Rust because it watches a Rust repo.

**Two parser bugs, both found only by running it**, both now regression-tested:

1. A ```` ```sh ```` block is a *script*, not a list of commands. Running the lines
   separately severed a `\` continuation from its second half and the check died with
   `env: '\': No such file or directory` — a verification failure with nothing to do with
   the change. The block is now joined and run once under `set -ex`.
2. Markdown checkbox items wrap. Keeping only the first line truncated criteria
   mid-sentence, so the reviewer got half-written statements nobody could tick.

Both are the same shape of mistake: treating a human-readable format as line-oriented
data. Worth remembering when the phase 4 dashboard starts writing this file too.

### Phase 3 — the gate
HARD path. Developer submits a plan, Claude grades it against the code, revises until it
passes. The gate has teeth via a required CI check, not politeness.

**Status: shipped, verified live.** Issue #9 ("watch several repos from one daemon") was
graded five times and approved on the fifth. Every REVISE was substantively correct and
raised *new* ground — this was not one objection restated.

Round 1 rejected a plausible three-day plumbing plan by naming, with file and line, four
core invariants it would break. Round 2 caught that `BTreeMap<(RepoId, IssueId), _>`
cannot round-trip through `serde_json` at all and would fail on the **write** side. Round
3 caught that `serde_json` is a *dev*-dependency of `lazyman-core`, so a core function
taking a `serde_json::Value` would not compile under rule 0. Round 4 caught that the
migration covered the snapshot but not the `kv` rows in the same database, and that the
manual verification as written would sail straight past it because booting is not the
failure. The approval says "Start Monday" and lists four things to keep an eye on that do
not change the shape.

The estimate moved 3 → 8 → 11 → 12 → 13 days with a named reason at each step. Catching
that on day one, rather than on day 40, is the entire premise of this project.

**lazyman never writes the code for a HARD issue.** `PlanOk` is a settled state meaning
"a human may now start", and I12 asserts it: only a HARD issue reaches it, with no commit
and no PR. Approving a plan unblocks a person; it does not hand the work to a machine.

**The gate found two real bugs in lazyman's own code** while reviewing someone else's
plan against it:

1. `spawn_blocking(..).await` is `Result<R<()>, JoinError>` — two layers. Only the outer
   was checked, so a failing SQLite write stopped persistence **silently** and recovery
   would restore stale state with nothing in the log. The entire crash-safety story rests
   on that snapshot.
2. `Effect::OpenPr` hardcoded `base: "main"`, so a client repo whose default branch is
   `master` had every PR opened against a branch that does not exist.

Both are fixed and regression-tested. A reviewer good enough to gate plans turns out to
be good enough to review the gatekeeper.

**Cost and convergence, honestly.** ~$1.90 for the HARD triage and ~$5.30 across five
grading rounds. Five rounds is a lot of wall-clock for one ticket. The bar is not
miscalibrated — each round earned its rejection — but this was a genuinely large change,
and how fast the gate converges on a *small* HARD issue is untested. Watch that before
turning it on for a team: a gate that is right but takes a week to say yes will be routed
around, and a gate people route around is worse than none.

The PASS path is pinned three ways so it cannot silently break: `parse_verdict` unit
tests (including markdown-wrapped verdicts, which would otherwise quarantine an approved
plan after three failed gradings), I12 in the simulator across 10,000 seeds, and now one
observed live approval.

### Phase 4 — editable requirements
Dashboard writes to the spec, bumps `SPEC-VERSION`, re-plans, force-pushes the branch,
updates the PR body, logs who changed what.

Auth for v1: one shared token in env, a one-field login, cookie. Internal use only.
`ponytail: shared token — real identity needed before a client ever logs in.`

**Status: shipped, verified live.** Most of this phase turned out to be already built:
the core has understood `SpecEdited` since phase 0, so what was missing was the write
path, not the behaviour. Editing #9 (in `PlanOk`) invalidated the approved plan, posted
`plan-stale`, and **re-closed the CI gate** — `lazyman check 9` went from passing to
"its plan is not approved (plan-stale)". The phases compose.

**One textarea, not CRUD over checkboxes.** The spec format was built to be read and
written by hand and the parser already round-trips it, so the whole document is the edit
surface. Far less code, and strictly more capable.

**The version is set server-side**, never taken from the submitted document — otherwise a
stale or hand-typed number defeats the conflict check. A 409 returns the current text so
the loser can merge rather than silently lose their edit.

**Auth authenticates access, not identity.** A shared token in an `HttpOnly` cookie,
compared in constant time; the name is self-declared and exists for attribution in the
audit trail. With no `LAZYMAN_DASHBOARD_TOKEN` set, editing is **off** rather than open —
an unconfigured deployment defaulting to world-writable requirements is how internal tools
end up public.

**Three bugs found by exercising it, none of which the API tests would have caught:**

1. Saving went through `parse` + `render`, and `render` only knows four sections — so a
   human who added `## Notes from the client` would watch it vanish on save with nothing
   to tell them. In a phase whose entire premise is people editing this file, that is data
   loss, not a formatting quirk. `SPEC-VERSION` is now substituted in place.
2. `seen_replies` lived only in memory, so **every restart re-fired triage or grading on
   every parked issue** — a paid model session each, and a re-grade of a plan whose own
   feedback had just said "reply with an updated plan". Now persisted.
3. The editor panel could never appear: the stylesheet sets `#editor{display:none}` and
   the code set `style.display = ''`, which *clears* the inline override and falls back to
   that rule. Found by clicking the thing, not by testing the endpoint — every API call
   behind it was already green.

### Phase 5 — `lazyman chat <issue>`
The developer argues with the PR from the CLI — resumes the stored session, refutes the
approach, or proposes their own. Claude revises and pushes.

Last by dependency, first by adoption: this is what makes the tool feel like a colleague
instead of a policeman. Don't let it slip.

**Status: shipped, verified live.**

```
$ lazyman chat 10 "don't fold this into the watching line — when a deploy
  misbehaves we want the whole resolved config, not just the interval"
```

The next commit did exactly that. A later message never repeated the request and the
change still honoured it, because **feedback is stored and replayed into every future
solve, not resumed as a Claude session**. Sessions live in the container's config dir and
expire; stored feedback survives a restart and means a developer never has to make the
same point twice. It also outranks the spec in the prompt — they took the time to push
back. This is a deliberate deviation from the plan's "resume the stored session": same
outcome, fewer moving parts, and durable.

**`chat` on a quarantined issue releases it.** That closes the gap flagged in phase 1.
Quarantine is otherwise permanent by design — the counter exists to stop a poisoned issue
crash-looping the daemon — so the escape is deliberately manual and only a human can
trigger it.

### The bug phase 5 found, and what it says about invariants

`chat` triggered a second solve and the daemon went **solve → PR with no verify step**.
`verify_passed` was still `true` from the first solve, so a new, unverified commit was
pushed into an open pull request.

Every invariant held. I2 asked "did verification pass?" — a boolean — when the question
is "did *this commit* pass". `verified_head` now holds a sha, cleared by any new commit,
and I2 asserts an open PR holds exactly the commit that passed. The bug class is
unrepresentable rather than merely tested for.

The stronger invariant immediately caught a second bug the boolean had hidden: a stale
`PrOpened`, redelivered after a re-solve, moved an issue to `PrOpen` while the branch held
a new unverified commit (seed 52, now in the corpus). And it exposed a third: renaming the
field meant existing snapshots had no verified commit, so `recover` — which runs
`check_invariants` — would panic at startup, restart, and panic again. **A bricked
deployment caused by a field rename.** Rule 3 said new persisted fields need
`#[serde(default)]`; this is the other half — a default is not enough when an invariant
depends on the field. `recover` now repairs before it asserts.

One lesson, three times over: an invariant phrased as a boolean tests the flag, not the
fact. Phrase it as the thing that must be true.

---

## Sharp edges

**Force-push will eat a developer's work.** Phase 4 re-plans by force-pushing the branch.
If a developer has pushed their own commits there, that's data loss. Rule: lazyman
force-pushes *only* when the branch head is still the commit it last wrote. Otherwise it
comments and stops. Write this in phase 2, when the branch is first created — not in
phase 4 when it's already a bug.

**Auto-PRs amplify whatever triage decides.** Wrong triage plus automation industrialises
the wrong work. This is why calibration gates phase 2.

**Cost is per-issue repo exploration.** Every triage is a full Claude Code session, not a
cheap classification. Measure it in phase 1 and decide then whether cheap pre-filtering
is worth it. Don't optimise it before there's a number.

**A dashboard edit mid-solve.** Phase 4 must decide: cancel the running session and
restart, or queue the edit until it lands. Queue is simpler and almost certainly right.

---

## Deferred, deliberately

- **Slack / email ingestion.** The issue tracker is the input. Add a connector when
  someone actually complains about pasting.
- **Multi-repo.** One repo, one daemon. Two repos means two containers, which is fine
  until it isn't.
- **The estimate tripwire.** Marked EASY, still open on day 4 → the triage was wrong,
  escalate now. ~15 lines on top of phase 2's state table, and it's the cheapest
  insurance in the whole design. Add it the moment phase 2 lands.
- **Client-facing dashboard access.** Needs real identity, not a shared token.
