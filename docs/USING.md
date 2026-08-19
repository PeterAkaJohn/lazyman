# Using lazyman

How to connect it to a repository and run it. For *what it is* and why, see
[`../README.md`](../README.md); for how it is built, see [`plans/`](plans/).

---

## What you are setting up

One daemon watches one repository's issues. It triages each one, does the easy ones and
opens a pull request, asks questions about the unclear ones, and refuses to let the hard
ones start until someone has written a plan that holds up. A CI check blocks merges that
skip any of that.

Three things need to exist:

| | What | Where it runs |
|---|---|---|
| **The daemon** | Watches issues, does the work | A box you control — a VM, a container host, a spare machine |
| **The CI check** | Blocks merges on unmet requirements | Your CI, alongside your existing checks |
| **The CLI** | `chat`, `calibrate` | Your laptop |

The daemon needs **outbound** network only. It polls; nothing needs to reach it except
you, for the dashboard.

---

## 1. Try it locally first

Do not point this at a real repository until you have watched it work. One command brings
up a throwaway Gitea, a seeded copy of your working tree, some issues, and the daemon:

```sh
./docker/dev.sh
```

- dashboard — <http://localhost:8080> (edit token `devtoken`)
- Gitea — <http://localhost:3000> (`lazy` / `lazypass123`)
- logs — `docker compose -f docker/compose.yml logs -f lazyman`

`SEED_REPO=/path/to/other/repo ./docker/dev.sh` points it at a different repository.
`./docker/dev.sh reset` wipes everything.

Open an issue in Gitea and watch the queue. Nothing here touches GitHub.

---

## 2. Make a GitHub token

A **fine-grained personal access token**, scoped to the single repository you want
watched. Settings → Developer settings → Personal access tokens → Fine-grained tokens.

Repository permissions:

| Permission | Level | Why |
|---|---|---|
| Issues | Read and write | Read the backlog, post questions and verdicts |
| Contents | Read and write | Clone the repo, push branches |
| Pull requests | Read and write | Open and update PRs |
| Metadata | Read | Required by GitHub alongside the above |

Nothing else. In particular **not** Administration and **not** Workflows.

> A bot account is better than your own token: every comment and commit is attributed to
> whoever owns it, and "why did Priyanka close my issue at 3am" is a conversation worth
> avoiding. If you use a bot account, it needs write access to the repository.

lazyman never merges. There is no code path that merges, so no token permission can let
it.

---

## 3. Build the daemon image

The runtime image **must be able to build and test the repository it watches**, because
`verify` runs that repository's own commands. A missing toolchain reads as a failing
check, no PR ever opens, and every easy issue quarantines after three tries.

`docker/Dockerfile` ships Rust because lazyman watches a Rust repository. Watching a Node
or Python repository means editing that stage — add the toolchain your repo's tests need,
and the components they invoke (this bit me: the base image had the `cargo-clippy` binary
but had not registered it as a rustup component, and every lint check failed for a reason
unrelated to the change).

```sh
docker build -f docker/Dockerfile -t lazyman .
```

## 4. Give it Claude credentials

The daemon shells out to the Claude Code CLI, which is installed in the image but needs
to be logged in. Run `claude` once on your own machine, then copy **only** the
credentials:

```sh
mkdir -p /srv/lazyman/claude
cp ~/.claude/.credentials.json /srv/lazyman/claude/
chmod 600 /srv/lazyman/claude/.credentials.json
```

This is a **seed**, not a permanent copy: the container refreshes the session itself into
that directory, which is why it is mounted writable. But if the daemon is stopped long
enough for the session to expire it cannot refresh, and every triage then fails with
`OAuth session expired`. Re-run the copy above and restart.

Only that file. Not `settings.json`, not hooks, not plugins — `LAZYMAN_CLAUDE_CONFIG_DIR`
points the CLI at this directory precisely so that a triage verdict cannot depend on what
the operator happens to have configured on their machine. This is not hypothetical: the
machine lazyman was developed on had a `SessionStart` hook that rewrites how the model
approaches problems.

## 5. Run it

`./docker/run.sh` does everything below — it reads `docker/run.env`, asks the forge for
the default branch instead of assuming `main`, seeds the credentials, builds the image
and starts the container. `./docker/run.sh logs` and `./docker/run.sh stop` do what they
say. Prefer it; the raw command is here so you know what it runs.

To run without a container at all, see *Locally, no container* in the README — same
daemon, same variables, but you must set `LAZYMAN_CLAUDE_CONFIG_DIR` yourself or the CLI
reads your `~/.claude` and a hook there shapes every verdict.

```sh
docker run -d --name lazyman \
  -p 8080:8080 \
  -v /srv/lazyman/data:/data \
  -v /srv/lazyman/claude:/claude \
  -e LAZYMAN_FORGE=github \
  -e LAZYMAN_REPO=acme/api \
  -e LAZYMAN_TOKEN=github_pat_... \
  -e LAZYMAN_CLONE_URL=https://x-access-token:github_pat_...@github.com/acme/api.git \
  -e LAZYMAN_BASE_BRANCH=main \
  -e LAZYMAN_CLAUDE_CONFIG_DIR=/claude \
  -e HOME=/data \
  -e LAZYMAN_DASHBOARD_TOKEN=$(openssl rand -hex 16) \
  lazyman
```

### Every setting

| Variable | Default | |
|---|---|---|
| `LAZYMAN_FORGE` | `gitea` | `github` or `gitea` |
| `LAZYMAN_BASE_URL` | per forge | `https://api.github.com`, or `https://git.acme.com/api/v1` |
| `LAZYMAN_REPO` | — | `owner/name`. Required |
| `LAZYMAN_TOKEN` | — | The token from step 2. Required |
| `LAZYMAN_CLONE_URL` | — | Git URL **with credentials**. Required |
| `LAZYMAN_BASE_BRANCH` | `main` | What PRs are opened against |
| `LAZYMAN_POLL_SECS` | `60` | |
| `LAZYMAN_WORKDIR` | `/data/clone` | Where the repo is cloned |
| `LAZYMAN_DB` | `lazyman.db` | Put it on the volume: `/data/lazyman.db` |
| `LAZYMAN_BIND` | `0.0.0.0:8080` | |
| `LAZYMAN_DASHBOARD_TOKEN` | unset | **Unset means requirements cannot be edited.** Set it to turn editing on |
| `LAZYMAN_CLAUDE_CONFIG_DIR` | unset | Step 4. Strongly recommended |
| `LAZYMAN_FIXTURES` | unset | Record model transcripts here, for replay tests |

The daemon is safe to restart at any time. Everything it does is idempotent: it will not
comment twice, and it will not open a second pull request, even if it is killed halfway
through doing either.

---

## 6. Turn on the gate

A checklist nobody is forced to complete is decoration. `.github/workflows/lazyman.yml`
runs `lazyman check` on every pull request and fails when:

- the spec is missing from the branch,
- an acceptance criterion is not ticked,
- or the issue was judged HARD and its plan has not been approved.

Copy that workflow into the watched repository, then **mark the `gate` check as required**
in Settings → Branches → branch protection. Without that last step it is decoration
again.

It needs `LAZYMAN_REPO` and a token, and nothing else — no access to the daemon, its
database, or its network.

---

## Day to day

```sh
lazyman status                    # the queue, and what needs a person
lazyman tui                       # the same, live, with keys
lazyman chat 43 "..."             # argue with a change
lazyman chat 43 @src/db.rs "..."  # ... with a file attached
lazyman go 9                      # start implementing an approved plan
lazyman stop 9                    # ... and park it again, keeping plan and commits
```

Push back on a change from your terminal. lazyman does the work again with your objection
in hand, re-runs the checks, and updates the PR. Your feedback is kept and applied to
every future attempt on that issue, so you never have to make the same point twice — and
it outranks the spec.

`@path` attaches a file from your working copy; a directory sends its listing rather than
its bytes. Tab completes `@paths` inside the TUI's chat prompt, and
`lazyman completions bash|zsh|fish` prints a script for your shell — the paths come from
the daemon's clone, so completion works for a repo you have never cloned.

In the TUI, `e` opens the selected issue's spec in `$EDITOR` and saves it back with the
same conflict detection the browser uses.

`chat` on a quarantined issue releases it. That is the only way out, and it is
deliberately manual: the failure counter exists to stop one poisoned issue crash-looping
the daemon, so nothing automatic may undo it.

```sh
export LAZYMAN_URL=http://lazyman.internal:8080
export LAZYMAN_DASHBOARD_TOKEN=...    # same one the dashboard uses
export LAZYMAN_WHO="your name"        # for the audit trail; defaults to $USER
```

### Editing requirements

The dashboard shows the queue, what the model is doing right now, and a log. Clicking an
issue opens its spec for editing. What happens on save depends on where the issue is:

| The issue is | Saving |
|---|---|
| Being solved | Queues the change; it applies when the run finishes |
| A PR is open | Rewinds the branch and re-plans. A developer's own commits are **never** discarded — the push is refused instead |
| A plan was approved | Invalidates the approval and asks for a new plan. CI closes again |

Conflicts are detected: if the spec moved while you were typing, you get the current text
back to merge rather than silently overwriting someone. Every change is recorded with who
made it.

---

## Hard issues

An issue triage judges HARD is parked until someone replies with a plan. Claude grades that
plan against the actual code and keeps asking until it holds up — the plan for one issue in
development went through five rounds, with the estimate moving 3 → 8 → 11 → 12 → 13 days,
a reason attached to each increase.

Once approved, **`lazyman go <issue>`** implements it a step at a time: each step of the
plan is solved and verified on its own and lands as its own commit on `lazyman/<issue>`,
and one pull request opens after the last step passes. Nothing starts without that command.

**`lazyman stop <issue>`** is the brake, and you will want it: a seven-step plan is hours
of unattended model work. It kills the running session and parks the issue back at
`PlanOk`, keeping the approved plan and every commit already made — `lazyman go` then
resumes from the step it stopped on. Without it, stopping meant killing the daemon, and
since anything in flight is re-driven on boot, starting it again just resumed the work.

A step that fails verification stops the plan there and comments the output. No pull
request exists yet, so nobody is reviewing a half-implemented plan; fix the cause, or
`lazyman chat` the issue, and `go` again.

You can constrain where a change may go with a `## Scope` section in the spec — a list of
files and directories. `lazyman check` fails a pull request that touches anything outside
it. A directory entry covers everything beneath it; there are no globs, deliberately,
because a scope a reviewer cannot evaluate by eye is not a scope.

Put `lazyman: start in crates/core/` in an issue body to point triage at a starting place.
That is a hint, not a boundary.

## Before you trust it

```sh
lazyman calibrate 30
```

Triages the last 30 **closed** issues, read-only, posting nothing, and puts each verdict
next to what actually happened — days open, how much discussion it took.

Nothing here decides whether a verdict was right; you do. Look for `EASY` on issues that
took many days or many comments. Those are the misses that matter, and if triage cannot
spot them, letting it open pull requests only industrialises the error.

**Run it twice on the same set**, and make sure nothing was pushed in between — the
repository content is an input, and a verdict that changes because the code changed tells
you nothing. On the six-issue development set, two runs agreed 6/6 including the `EASY`.
Confirm that on yours before trusting it: `EASY` vs not-`EASY` is what decides whether a
machine writes code unattended, and a classifier that is right on average but unstable
per-run is not safe to automate on.

Expect roughly $0.50–1.00 an issue: triage is a full Claude Code session exploring the
repository, not a cheap classification. That figure is `total_cost_usd` as the Claude Code
CLI reports it — API list price for the tokens the session used. On a subscription plan it
is a measure of model work, not a bill; read it as *this issue was twice the work of that
one*. On an API key it is what it says.

---

## When something looks wrong

**Every easy issue quarantines.** Almost always the runtime image cannot build or test the
repository. Check the failing comment on the issue — it leads with the line the check died
on.

**Nothing is being picked up.** The daemon polls open issues newer than its cursor. An
issue opened *before* lazyman started is behind the cursor and will not be seen; the
cursor is visible on the dashboard.

**Comments appear twice.** Two daemons are watching the same repository. One repo, one
daemon — their idempotency markers do not agree with each other.

**"Editing is disabled".** `LAZYMAN_DASHBOARD_TOKEN` is not set. That is the safe default:
an unconfigured deployment does not let anyone rewrite the requirements.

**Every triage fails with `claude exited 1` and no message.** Its login expired. Run
`claude` on the host, re-copy `.credentials.json` into `LAZYMAN_CLAUDE_CONFIG_DIR`, restart,
and release the affected issues with `lazyman chat`.

**An issue is stuck in `Quarantined`.** It failed three times. Read the comment, fix the
cause, then `lazyman chat <issue> "..."` to release it.
