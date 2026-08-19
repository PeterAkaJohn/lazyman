# lazyman

A daemon that watches a repo's issues, decides which ones actually need a developer,
does the ones that don't, and refuses to let the ones that do start until someone has
thought them through.

**Status: all nine phases shipped.** The EASY path runs unattended, end to end: Claude reads
the repo, classifies the issue, writes a spec, makes the change, runs the spec's own
checks, and opens a pull request — but only if those checks pass. Unclear issues get
questions instead; hard ones get parked for a plan.

Verified live against Gitea 1.24.7, in the container, at roughly one Claude Code session
per issue — about $1 of model work at API list prices, which is what the CLI reports
whether or not you are billed that way.

**[How to use it →](docs/USING.md)** — connecting it to a GitHub repository, tokens,
running the daemon, the CI gate, and what to do when something looks wrong.

Design: [`docs/plans/00-architecture.md`](docs/plans/00-architecture.md) ·
[testing](docs/plans/01-testing-and-invariants.md) ·
[what's next](docs/plans/02-next.md) ·
rules: [`CLAUDE.md`](CLAUDE.md)

## Shape

```
crates/core      pure state machine — no clock, no rand, no I/O, no async
crates/lazyman   the shell — forge, store, dashboard, poll loop
```

The split is enforced by the build, not by discipline: `lazyman-core` links no HTTP
client and no database, and `crates/core/clippy.toml` turns `SystemTime::now()` or a
`HashMap` into a compile error. Deterministic simulation testing is the primary test
suite and it collapses the moment anything nondeterministic gets into the core.

## Running the fuzzer

```sh
cargo sim
```

10,000 seeds × 500 steps — crashes, lost responses, duplicate deliveries, out-of-order
events, clock jumps — against `check_invariants()` after every transition. Roughly two
seconds.

A run also fails if any `sometimes!` marker never fired: that means the fuzzer never
reached an interesting state, and a green result would be meaningless. See
`coverage::EXPECTED`.

## Triage

```
issue #7 "Support GitLab as a third forge"
  → clone the repo, read it
  → verdict HARD, spec written to .lazyman/7.md
  → comment: the three questions that decide the size of the job
  → parked in AwaitingPlan until a developer answers
```

Sessions run with `CLAUDE_CONFIG_DIR` pointing at a directory holding credentials and
nothing else, so a hook in the operator's own `~/.claude` cannot change a verdict.

Measured on the same six issues twice, with the repository unchanged, verdicts were
6/6 identical — including the EASY. Six synthetic issues is not a calibration, though:
`calibrate` against a real backlog is how you find out whether the verdicts are any good.

## The EASY path

```
issue #5 "Add a --version flag to the CLI"
  → triage: EASY, spec written to .lazyman/5.md
  → branch lazyman/5, model makes the change
  → run the spec's ## Verify block
       ✗ fail → comment the output, open nothing
       ✓ pass → PR, with the spec in the diff beside the code
```

lazyman never merges, and it never force-pushes over a commit it did not write —
`--force-with-lease` against the last commit it made, so a developer who pushes to the
branch cannot have their work discarded by a race.

**The runtime image must be able to build and test the target repo.** `verify` runs the
spec's own commands, so a missing toolchain reads as a failing check and nothing ever
opens. `docker/Dockerfile` carries Rust because lazyman watches a Rust repo; point it at
a Node or Python repo and that stage changes.

## The HARD path

An issue triage judges HARD does not start until someone has thought it through. A
developer replies with their approach, and Claude grades it against the actual code:

```
issue #9 "Watch several repos from one daemon"
  → triage: HARD, parked awaiting a plan
  → developer replies:  "config change, loop the repos, ~3 days"
  → REVISE: names four core invariants that breaks, with file and line
  → ... four rounds, estimate moves 3 → 8 → 11 → 12 → 13 days
  → APPROVED: "Start Monday", four things to watch
```

An approved plan is a mandate, so lazyman implements it — one step at a time, each solved
and verified on its own, each landing as its own commit on **one** branch:

```
lazyman/9  ┌ #9 step 1/3: core keying          ✓ verified
           ├ #9 step 2/3: per-repo cursor       ✓ verified
           └ #9 step 3/3: scope I1             ✓ verified  → PR #12, base main
```

A step that fails verification stops the plan there and comments; the PR does not exist
yet, so nobody is reviewing a half-implemented change. `git log` on the branch reads back
as the approved plan.

This was a stack — a branch and a PR per step, each based on the one below. The only thing
that shape bought over commits was landing step 1 while step 5 was still being written,
and **lazyman never merges**, so nothing here could use it. It cost per-step PR
bookkeeping, an invariant, and a dependency on a GitHub feature three weeks old.

Approving does not start it. `lazyman go 9` does — approving a plan should not silently
launch hours of unattended work, and the approver is often not the person who wants it
started now. `lazyman stop 9` is the brake: it kills the running model session and parks
the issue back at `PlanOk`, keeping the plan and every finished commit, so `go` resumes
from the step it stopped on rather than the top.

The gate has teeth because CI enforces it, not because it asks nicely:

```sh
lazyman check 9
```

Fails the build on an unticked criterion, on a missing spec, and on a HARD issue whose
latest plan verdict is not an approval. Needs a token and nothing else — no daemon, no
database. Wire it up with `.github/workflows/lazyman.yml` and mark it required in branch
protection, or it is decoration again.

## Staying in bounds

A spec can carry a `## Scope`:

```markdown
## Scope
- crates/lazyman/src/forge.rs
- crates/lazyman/tests/
```

`lazyman check` **fails a pull request that touches anything outside it**. In the prompt
alone that would be advice, and the premise of this project is that advice does not hold.

## Editing requirements

The dashboard can rewrite an issue's spec, and the core already knew what that means:

```
edit while Solving   → queued, applied when the run finishes
edit while PrOpen    → branch rewound and re-planned; a developer's own commits
                       are never discarded, the push is refused instead
edit while PlanOk    → the approved plan is invalidated, and CI closes again
```

Optimistic concurrency on `SPEC-VERSION`: a conflicting save gets a 409 and the current
text to merge against, rather than silently overwriting someone. Every change is recorded
with who made it.

Editing is **off** until `LAZYMAN_DASHBOARD_TOKEN` is set. The token authenticates access,
not identity — the name is self-declared, for attribution. Real identity is needed before
a client ever logs in.

## Arguing with it

```sh
lazyman chat 43 "use the existing helper in db.rs, don't add a new one"
```

A thin client against a running daemon — a URL and a token, nothing else — that follows
the same activity feed the dashboard shows. Feedback is stored and replayed into every
future solve, so you never have to make the same point twice, and it outranks the spec.

`chat` on a quarantined issue releases it. That is the only way out, and it is
deliberately manual: the failure counter exists to stop one poisoned issue crash-looping
the daemon, so nothing automatic may undo it.

## Calibration

The gate on phase 2. Triage the last N *closed* issues, read-only, and put each verdict
next to what actually happened:

```sh
lazyman calibrate 30
```

```
issue   verdict    days   cmts  title
3       UNCLEAR       0      1  Make it faster
2       UNCLEAR       0      1  Fix the crash on empty search
```

Nothing here decides whether a verdict was right — you do. Look for EASY on issues that
took many days or many comments. Those are the misses that matter, and if triage cannot
spot them, auto-PRs would only industrialise the error.

## Dev environment

A throwaway Gitea with your code in it and no real repository involved. Use this before
pointing the daemon at anything you care about.

```sh
./docker/dev.sh          # gitea + a token + a seeded repo + issues + lazyman
./docker/dev.sh reset    # wipe it
```

Dashboard on `:8080`, Gitea on `:3000` (`lazy` / `lazypass123`). `SEED_REPO` picks which
repo gets pushed into Gitea for lazyman to watch; it defaults to this working copy.

With that running, the live-forge tests — the ones the simulator structurally cannot
cover, because they check whether the *forge* behaves as assumed rather than whether we
do:

```sh
set -a; . docker/.env; set +a
LAZYMAN_BASE_URL=http://localhost:3000/api/v1 cargo test -p lazyman -- --ignored
```

## Running it

Two ways, same daemon. **Both need the Claude Code CLI logged in** (`claude` once, on
this machine) and a fine-grained PAT for the watched repo — Issues, Contents and Pull
requests read-write, Metadata read, nothing else.

### In a container

```sh
cp docker/run.env.example docker/run.env    # fill in LAZYMAN_REPO and LAZYMAN_TOKEN
./docker/run.sh                             # build, seed credentials, start
./docker/run.sh logs
./docker/run.sh stop
```

State lives in `~/.lazyman` and survives restarts. The script asks the forge for the
default branch rather than assuming `main` — this repository is on `master`, and a PR
opened against a branch that does not exist fails only after the model work is paid for.

**The image must be able to build and test the repo it watches.** `verify` runs that
repo's own commands, so a missing toolchain reads as a failing check: no PR ever opens
and every EASY issue quarantines after three tries. `docker/Dockerfile` ships Rust,
clippy and rustfmt because lazyman watches lazyman. A Node or Python target means editing
that stage.

### Locally, no container

```sh
cargo build --release -p lazyman

mkdir -p ~/.lazyman/claude
cp ~/.claude/.credentials.json ~/.lazyman/claude/   # credentials ONLY
chmod 600 ~/.lazyman/claude/.credentials.json

LAZYMAN_FORGE=github \
LAZYMAN_BASE_URL=https://api.github.com \
LAZYMAN_REPO=owner/name \
LAZYMAN_TOKEN=$PAT \
LAZYMAN_CLONE_URL="https://x-access-token:$PAT@github.com/owner/name.git" \
LAZYMAN_BASE_BRANCH=master \
LAZYMAN_WORKDIR=$HOME/.lazyman/clone \
LAZYMAN_DB=$HOME/.lazyman/lazyman.db \
LAZYMAN_CLAUDE_CONFIG_DIR=$HOME/.lazyman/claude \
LAZYMAN_DASHBOARD_TOKEN=$(openssl rand -hex 16) \
./target/release/lazyman
```

`LAZYMAN_CLAUDE_CONFIG_DIR` is not optional in practice. Without it the CLI reads your
`~/.claude`, and a `SessionStart` hook there silently shapes every triage verdict — the
machine this was built on has exactly such a hook. Copy the credentials file and nothing
else: not `settings.json`, not hooks, not plugins.

What you give up locally is the sandbox: `--dangerously-skip-permissions` runs as **you**
rather than an unprivileged user in a throwaway filesystem. Fine while you are watching
it. The container is doing real work the moment you leave it running unattended, which is
the entire point of the thing.

### Try it read-only first

`calibrate` triages *closed* issues and prints each verdict next to what actually
happened. It posts nothing — a read-only token is enough:

```sh
LAZYMAN_REPO=owner/name LAZYMAN_TOKEN=$PAT ... ./target/release/lazyman calibrate 30
```

Look for `EASY` on a row with many days or many comments. That is the miss that matters;
everything else is cheap to be wrong about.

### Every setting

`docs/USING.md` has the full table, the token walkthrough, the CI gate and what to do
when something looks wrong.

lazyman never merges. There is no code path that merges.
