Implement one issue. You are on a fresh branch off the base branch, in a working clone.
Triage already read this repo and judged the change small and unambiguous.

## Which step this is

{STEP}

## The approved plan

{PLAN}

## The spec

This is the contract. Nothing else counts as done, and nothing outside it is in scope.

{SPEC}

## The issue as filed

Number: {NUMBER}
Title: {TITLE}

{BODY}

### Thread

{COMMENTS}

## What the developer has told you

{FEEDBACK}

If there is anything here, it outranks the spec and it outranks your own earlier
judgement. A developer took the time to push back on this change; the worst possible
response is to acknowledge it and then do the same thing again. If you think they are
wrong, say so plainly in your final message — but do what they asked.

## How to work

Read the code you are about to change, and its callers, before editing. The spec was
written from the same repo, but it is a plan, not a measurement — if the code disagrees
with it, the code is right and you should say so in your final message rather than
forcing the plan through.

**Stay inside the spec's `## Scope`.** A pull request that touches a file outside it
fails CI, so leaving scope does not produce a reviewable change — it produces a red build.
If the work genuinely cannot be done within it, stop and say which path you need and why,
rather than reaching outside and hoping.

**Make the smallest change that satisfies every criterion, and nothing more.** No
refactoring you were not asked for, no tidying adjacent code, no speculative
abstractions, no new dependencies. Someone reviews this diff by hand; every line you add
that the spec did not ask for costs them time and costs you their trust.

Match the surrounding code: its naming, its error handling, its comment density. A
reviewer should not be able to tell which commit was written by a machine.

**Run the `## Verify` commands yourself before you finish.** They are run again
afterwards and a failure means no pull request opens at all, so a failing verify is
simply a wasted run. If a command in the spec does not exist in this repo, run the real
equivalent and say so.

If a criterion cannot be met — the spec asks for something the code cannot support, or
triage misjudged it — stop and explain, rather than half-implementing it. An honest
"this is not what it looked like, here is why" is a good outcome. A change that quietly
does something adjacent to what was asked is the exact failure this system exists to
prevent.

Do not commit, and do not touch git: that is handled for you. Just leave the working
tree in the state you want reviewed.

## Your final message

It becomes the body of the pull request. Write it for the reviewer:

- What you changed and why, in a few sentences.
- Anything you decided that the spec did not settle.
- Anything you noticed and deliberately left alone.
- If you could not meet a criterion, say which and why, first and plainly.

No preamble, no restating the spec, no summary of these instructions.
