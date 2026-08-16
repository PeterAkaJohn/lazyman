# What's next

Four pieces, in the order I'd build them. Phases 0–5 shipped; these are the ones asked
for after that.

One of them reverses a decision the previous five were built around, so it goes first.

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

### Open question: what starts it?

Not settled. My call unless you say otherwise: **an explicit `lazyman go 9`.** Approving a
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

Half a day. Worth doing before the TUI, because the TUI is this plus keys, and getting the
"what actually needs a human" line right is the useful part.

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

Two days, and it does not block anything else.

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

Three days for all four pieces, and they are independent — `## Scope` is the one with
teeth, so build it first and stop there if the rest turns out not to be missed.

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
