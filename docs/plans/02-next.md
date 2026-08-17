# What's next

**All four shipped.** Kept as written, with a status note on each — the reasoning is worth
more than a tidy tick list, particularly where reality disagreed with the plan.

One of them reverses a decision the previous five were built around, so it went first.

---

## Phase 6 — lazyman implements approved plans

### What changes, and what it costs

Until now: **HARD means a person does it.** I12 asserts it, the transition table forbids
`Grading → Solving`, and the fuzzer has enforced it across two phases. `PlanOk` means "a
human may now start".

The request is to reverse that: an approved plan is a reviewed, argued-over artifact, so
the machine should act on it.

That is defensible — a plan that survived five rounds of grading is a far stronger mandate
than a one-line ticket. But it inverts the safety story, and the honest cost is worth
naming before the code changes:

- **A HARD change is, by definition, too big for one session.** The plan approved for #9
  was 13 days across 8 numbered steps: a core keying change, a snapshot format migration,
  invariant rewrites, and simulator work. One solve would produce either a partial change
  or a diff nobody can review — which is why this ships as a stack, one PR per step,
  rather than one PR per plan.
- **The verify gate is unchanged and still the backstop.** No PR opens on a failing check,
  however the code was produced.
- **I12 does not disappear, it moves.** It becomes: lazyman writes code for a HARD issue
  *only after* `PlanOk`. That is still a real, assertable invariant, and it is the one
  that matters — the machine never acts on a hard problem nobody has thought about.

### The shape: a stack, one PR per step

> **SUPERSEDED — reversed after shipping. Kept because the reasoning below is where the
> mistake is visible.**
>
> This shipped, and then did not work at all: the shell derived `lazyman/{id}` itself in
> `solve` and `verify` instead of using the branch the core computed, so every step of a
> stack checked out the same branch. 10,000 sim seeds and two unit tests passed anyway,
> because the only consumer under test was the fake shell in the harness — which used
> `Issue::branch()` correctly. It took running `lazyman go 9` against Gitea to find it.
>
> Fixing that (the branch now rides on `Effect::Solve`/`Verify`) prompted the better
> question, which this section never asks: **what does a stack buy that commits do not?**
> Exactly one thing — independent mergeability, landing step 1 while step 5 is being
> written. **lazyman never merges.** Nothing in the system could ever use the one property
> the whole mechanic existed to provide.
>
> So: one branch per issue, one commit per step, each step still solved and verified on
> its own, one pull request after the last step passes. Per-step verification, per-step
> failure localisation and step-by-step review all survive; `base_of()`, a PR number per
> step, `PrOpened.branch`, two clauses of I13 and the dependency on a three-week-old
> GitHub feature all go. The step loop moved from `PrOpened` to `VerifyDone`, which is
> also why the PR now provably cannot open mid-plan.
>
> The visibility that a stack did give — something to look at after step 1 — is a comment
> per verified step instead. An early PR would then collect unverified commits and break
> I2's durable form, which is not a trade worth making.

Confirmed rather than assumed. **GitHub shipped stacked pull requests on 2026-07-30**
(public preview), and a stack there is exactly the portable mechanic: two or more pull
requests where each targets the branch of the one below it, the bottom targeting the
default branch. Verified working on Gitea 1.24.7 too, so the same code drives both.

```
lazyman/9-1  →  base: main          PR #12   step 1  core keying
lazyman/9-2  →  base: lazyman/9-1   PR #13   step 2  per-repo cursor
lazyman/9-3  →  base: lazyman/9-2   PR #14   step 3  scope I1
```

**What GitHub adds is the part that would otherwise be ours to hand-roll.** Merging a
mid-stack PR merges everything below it and **automatically re-targets** the ones above;
merging the bottom **automatically rebases** the rest. Without that, every parent merge
leaves lazyman to retarget and rebase its own children — the fiddliest part of the whole
feature.

It also exposes a `stack` object on the PR resource (stack number and size, this PR's
position and base), plus endpoints to list, read, create, extend and dissolve stacks, and
a GraphQL read side.

**So the two arms genuinely differ for the first time.** Until now GitHub and Gitea
differed by a base URL, one auth header and one status code. Here Gitea has no equivalent
feature at all. The split:

| | GitHub | Gitea |
|---|---|---|
| Build the chain (base = branch below) | ✓ | ✓ |
| Grouped in the UI, merge-down, merge queue | ✓ native | — |
| Auto re-target / rebase children on merge | ✓ native | lazyman must do it, or a human does |

Build the chain first, because it is the shared mechanic and it is what actually produces
reviewable diffs. Register it as a native stack on the GitHub arm second, for the UI and
the merge semantics. Do not make the chain *depend* on the stack API: it is in public
preview and explicitly subject to change, and the fallback has to keep working when it
does.

### What has to be built

- **Where steps come from.** The grader already reads the plan; on PASS it also emits the
  numbered steps, parsed the same way the verdict line is. Stored as `steps:{issue}`.
- **A step cursor on `Issue`**, and branches named `lazyman/{issue}-{step}`.
- **`Effect::OpenPr` already carries `base`** — step 1 gets the base branch, step *n* gets
  `lazyman/{issue}-{n-1}`. That plumbing exists.
- **I1 changes meaning.** "At most one PR per issue" becomes "at most one PR per step".
  That invariant has caught real bugs twice, so it gets rewritten with the same care and
  the fuzzer gets a `sometimes!` for a multi-step issue.
- **A failed step stops the chain** rather than half-applying the next one. Steps above a
  failure are never opened.
- **Each step must leave the tree green** — the spec's `## Verify` runs after every step,
  not only at the end. A step that only compiles once the next one lands is not a step.
- **A parent merged while children are open.** On GitHub, nothing to do. On Gitea, lazyman
  retargets. Either way lazyman never merges anything itself.

Roughly 6 days: 2 for the step machinery in the core plus invariants and sim, 2 for the
shell (branch/base chaining, per-step specs and PR bodies), 1 for the GitHub stack
registration, 1 for the Gitea retarget path.

### Status: shipped

Steps come out of the grader's `steps` fence on PASS; no steps means one indivisible
change, so a two-line plan does not become a two-PR ceremony. I13 asserts the stack is
contiguous, never runs ahead of itself, and never puts one pull request on two steps.

The fuzzer found three bugs here, all the same shape — identity inferred rather than
carried:

1. Advancing a step resets `head`, and a stale `PrOpened` then recorded a PR against a
   step with no commit.
2. A redelivered `PrOpened` from an earlier step was recorded against whichever step was
   current, putting one pull request on two steps. `Event::PrOpened` now carries the branch
   it was opened **for**, so attribution is exact.
3. An issue triaged EASY, then re-triaged HARD, kept `pr` from its unstacked branch, so the
   first stacked PR looked like a second PR for the issue.

### What starts it: `lazyman go`

Settled as **an explicit `lazyman go 9`.** Approving a
plan should not silently launch hours of unattended work on a 13-day change, and the
person who approves is often not the person who wants it started now. `PlanOk` stays a
settled state meaning "ready", not "running".

It is one line to flip to automatic if that turns out to be fussy in practice.

---

## Phase 7 — `lazyman status`

What is in flight, what is blocked, what failed. The daemon already publishes all of it at
`/api/state`; this is a terminal view of it.

```
$ lazyman status
gitea · acme/api · cursor 47

  #43  PrOpen         Easy    PR #51   v2
  #44  AwaitingClient Unclear          v1   waiting 3d
  #45  Solving        Easy             v1   ← running now
  #46  Quarantined    Easy             v1   3 failures: verify timed out
  #9   PlanOk         Hard             v2   ready to implement

2 need you: #44 (answer the questions), #46 (release with `lazyman chat`)
```

**Shipped.** A stacked issue reports `2/8 steps` rather than one PR number, and the last
line is the one most mornings need.

---

## Phase 8 — TUI

`ratatui` + `crossterm`. A viewer, with `$EDITOR` for anything that needs typing.

```
┌ lazyman ──────────────── github · acme/api · 5 issues ─┐
│  #43  PrOpen          Easy     PR #51    v2            │
│  #44  AwaitingClient  Unclear            v1            │
│> #45  Solving         Easy               v1            │
└────────────────────────────────────────────────────────┘
┌ #45 · model activity ──────────────────────────────────┐
│  Read crates/lazyman/src/daemon.rs                     │
│  Grep "fn verify"                                      │
│  Edit crates/lazyman/src/daemon.rs                     │
└────────────────────────────────────────────────────────┘
  e edit spec   c chat   g go   r release   q quit
```

**Two new dependencies, and rule 6 wants the reason written down.** A terminal UI is not
something to hand-roll over raw ANSI escapes; `ratatui` is the de-facto standard and
`crossterm` is its backend. Eight and nine.

**`$EDITOR`, not an in-TUI text editor.** `e` fetches the spec, writes it to a temp file,
opens `$EDITOR`, and PUTs the result with the version it fetched — so conflict detection
is the same code path the browser uses, and a 409 comes back as "the spec moved, here is
the current text". A developer editing markdown in their own editor beats any textarea,
and an in-TUI markdown editor would be more code than the rest of the TUI combined.

**It is a client, not a second daemon.** Same HTTP API as `chat`, so it works against a
daemon on another machine, and there is exactly one implementation of every action.

**Shipped**, and verified rendering in a pty. `Tab` in the chat prompt completes `@paths`
against the daemon's clone, filling to the common prefix and then listing the choices —
shell behaviour rather than a guess at one of them.

One bug the pty run caught: the TUI polled `/api/state` unauthenticated, so it always read
back as "not signed in" however good the token was.

---

## Phase 9 — referring to files and folders

Three separate things that all sound like "reference a file". All three were asked for.

### `## Scope` in the spec — a rule, not advice

```markdown
## Scope
- crates/lazyman/src/forge.rs
- crates/lazyman/tests/
```

- Triage reads there first.
- Solve is told it may not change anything outside it.
- **`lazyman check` fails a PR that touches a file outside it.** That is the half that
  matters — in the prompt alone it is a suggestion, and the whole point of this project is
  that suggestions do not hold.

Enforcement is cheap in CI, where the checkout already exists:
`git diff --name-only origin/$BASE...HEAD`, matched against the scope patterns.

Being outside scope should be a *failure with a reason*, not a silent truncation: if the
change genuinely needs a file nobody listed, that is a finding about the spec, and the
right move is to say so and let a human widen the scope.

### `@path` when chatting

```sh
lazyman chat 43 @crates/core/src/spec.rs "parse it the way this file does"
```

The CLI resolves the path locally, attaches the contents, and sends it with the message.
`@dir/` sends the tree rather than every byte — a directory of source is easily larger
than the useful context, and silently sending 400KB is worse than sending a listing.

### `lazyman: start in <path>` on the issue

A hint, honoured by triage, constraining nothing. This is the one to build last: it
overlaps `## Scope`, and it may turn out that scope alone is enough.

### Autocomplete

Paths live in the daemon's clone, not on your laptop, so completion has to come from the
daemon:

```
GET /api/paths?q=forge     → ["crates/lazyman/src/forge.rs", ...]
```

- **CLI** — a `lazyman completions bash|zsh|fish` script that calls that endpoint for
  `@`-arguments.
- **TUI** — a fuzzy picker on `e`/`c`, which is the better experience and reuses the same
  endpoint.

Cache the file list per poll; it changes about as often as the repo does.

**All four shipped.** `## Scope` matching is exact-path or anything beneath a directory
entry, with no globs, and `crates/core` deliberately does not swallow `crates/core-extras/`.
Outside a CI checkout there is no base to diff against, so scope reports as *not checked*
rather than silently passing — a check that quietly does nothing is worse than one that
fails.

---

## Order, and why

1. **6** — reverses an invariant; everything else is additive, so land it while the
   design is fresh and the fuzzer can shout. Chain first, native stack registration
   second.
2. **9, `## Scope` only** — makes each step's diff smaller and more reviewable, which is
   exactly the risk phase 6 carries.
3. **7** — half a day, and it is the thing you will actually run every morning.
4. **8** — 7 plus keys.
5. **9, the rest** — `@path`, the triage hint, autocomplete.

And the thing that gates all of it: **calibration on a real backlog.** None of this
matters if triage cannot tell an easy ticket from one that only looks easy, and the six
synthetic issues in the dev Gitea cannot answer that.
