//! A snapshot written by an older binary must still load.
//!
//! REGRESSION: adding `verified_once` and `triage_round` to `Issue` made every existing
//! snapshot fail to deserialise, and the daemon exited on startup rather than running.
//! In production that is a deploy that bricks the service, recoverable only by deleting
//! state. Any new persisted field needs `#[serde(default)]` — CLAUDE.md rule 3.

use lazyman_core::World;

/// Exactly what the phase 0 binary wrote, before either field existed.
const PHASE_0_SNAPSHOT: &str = r#"{
  "cursor": 3,
  "now_ms": 1755357000000,
  "issues": {
    "1": {
      "id": 1, "title": "Add CSV export", "state": "AwaitingClient",
      "verdict": "Unclear", "spec_version": 0, "verify_passed": false,
      "pr": null, "head": null, "failures": 0, "inflight_since": 1755356000000
    }
  }
}"#;

#[test]
fn an_older_snapshot_still_loads() {
    let w: World = serde_json::from_str(PHASE_0_SNAPSHOT).expect("old snapshot must deserialise");
    assert_eq!(w.cursor, 3);
    let issue = &w.issues[&1];
    assert!(!issue.verified_once, "new field should default");
    assert_eq!(issue.triage_round, 0, "new field should default");

    // And the recovered world must still satisfy every invariant.
    let (recovered, effects) = World::recover(w);
    assert_eq!(recovered.issues.len(), 1);
    assert!(effects.is_empty(), "a settled issue needs no re-driving");
}

/// REGRESSION: `Effect::OpenPr` hardcoded `base: "main"`, so a repo whose default branch
/// is `master` had every pull request opened against a branch that does not exist.
/// `LAZYMAN_BASE_BRANCH` reached `Git` but never the PR.
#[test]
fn pr_base_follows_the_configured_branch() {
    use lazyman_core::{Effect, Event, Verdict};

    let mut w = World { base_branch: "master".into(), ..World::default() };
    w.step(Event::IssueSeen { id: 1, title: "t".into() });
    w.step(Event::TriageDone { issue: 1, verdict: Verdict::Easy, message: "ok".into() });
    w.step(Event::SolveDone { issue: 1, head: Some("abc".into()) });

    let effects = w.step(Event::VerifyDone { issue: 1, passed: true, output: String::new() });
    let base = effects
        .iter()
        .find_map(|e| match e {
            Effect::OpenPr { base, .. } => Some(base.clone()),
            _ => None,
        })
        .expect("verification passing must produce an OpenPr");
    assert_eq!(base, "master", "PR opened against the wrong branch");
}

/// And an old snapshot, which has no such field, must still load and default sanely.
#[test]
fn an_older_snapshot_defaults_the_base_branch() {
    let w: World = serde_json::from_str(PHASE_0_SNAPSHOT).expect("must deserialise");
    assert_eq!(w.base_branch, "main");
}

/// REGRESSION: verification used to be a bool, so a SECOND solve produced a new commit
/// while the flag was still true from the first — and the pull request was updated with
/// code that had never been verified. Found in production by `lazyman chat`; every
/// invariant held at the time, because they all asked the boolean rather than which
/// commit passed.
#[test]
fn a_second_solve_must_be_verified_again() {
    use lazyman_core::{Effect, Event, Verdict};

    let mut w = World::default();
    w.step(Event::IssueSeen { id: 1, title: "t".into() });
    w.step(Event::TriageDone { issue: 1, verdict: Verdict::Easy, message: "ok".into() });
    w.step(Event::SolveDone { issue: 1, head: Some("aaa".into()) });
    w.step(Event::VerifyDone { issue: 1, passed: true, output: String::new() });
    w.step(Event::PrOpened { issue: 1, pr: 7 });
    assert_eq!(w.issues[&1].state, lazyman_core::State::PrOpen);

    // A developer pushes back; lazyman solves again and produces a different commit.
    w.step(Event::ChatRequested(1));
    let effects = w.step(Event::SolveDone { issue: 1, head: Some("bbb".into()) });

    assert!(
        effects.iter().any(|e| matches!(e, Effect::Verify { issue: 1, .. })),
        "a new commit must be verified again, got {effects:?}"
    );
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::OpenPr { .. })),
        "the PR must not be updated before the new commit passes: {effects:?}"
    );
}

/// REGRESSION: replacing the `verify_passed` bool with `verified_head` meant an existing
/// snapshot's open PRs had no verified commit — and `recover` runs `check_invariants`, so
/// the daemon would panic on startup, restart, and panic again. A bricked deployment,
/// caused by a field rename. Such issues re-verify instead.
#[test]
fn an_open_pr_from_the_boolean_era_reverifies_instead_of_panicking() {
    const OLD: &str = r#"{
      "cursor": 4, "now_ms": 1755357000000,
      "issues": { "4": {
        "id": 4, "title": "Add a flag", "state": "PrOpen", "verdict": "Easy",
        "spec_version": 1, "verify_passed": true, "verified_once": true,
        "pr": 8, "head": "abc123", "failures": 0, "inflight_since": 1755356000000
      }}
    }"#;

    let w: World = serde_json::from_str(OLD).expect("old snapshot must deserialise");
    let (recovered, effects) = World::recover(w);
    assert_eq!(recovered.issues[&4].state, lazyman_core::State::Verifying);
    assert_eq!(recovered.issues[&4].pr, Some(8), "the PR must not be forgotten");
    assert!(
        effects.iter().any(|e| matches!(e, lazyman_core::Effect::Verify { issue: 4, .. })),
        "it must be re-verified, got {effects:?}"
    );
}

/// A HARD issue with an approved plan implements as commits on ONE branch, with ONE pull
/// request at the end.
///
/// This was a stack — a branch and a PR per step, each based on the one below. The only
/// thing that shape bought over commits was independent mergeability, and lazyman never
/// merges, so nothing could use it. What it cost is in the git history of this file.
#[test]
fn an_approved_plan_implements_as_commits_on_one_branch() {
    use lazyman_core::{Effect, Event, State, Verdict};

    let mut w = World::default();
    w.step(Event::IssueSeen { id: 9, title: "multi repo".into() });
    w.step(Event::TriageDone { issue: 9, verdict: Verdict::Hard, message: "plan?".into() });
    w.step(Event::PlanSubmitted(9));
    w.step(Event::GradeDone {
        issue: 9,
        passed: true,
        message: "start monday".into(),
        steps: vec!["core keying".into(), "per-repo cursor".into(), "scope I1".into()],
    });

    // Approved is not started: a human says go.
    assert_eq!(w.issues[&9].state, State::PlanOk);
    assert!(w.issues[&9].plan_approved);

    let mut effects = w.step(Event::GoAhead(9));

    for step in 1..=3 {
        // The branch as carried on the effect, not as recomputed from the world. The
        // shell has only the effect, and asserting the world's `branch()` here is what
        // let a shell that derived the name itself ship — see the git history.
        let solving = effects
            .iter()
            .find_map(|e| match e {
                Effect::Solve { branch, .. } => Some(branch.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("step {step} should solve, got {effects:?}"));
        assert_eq!(solving, "lazyman/9", "every step commits on the issue's one branch");
        assert_eq!(w.issues[&9].step, step - 1);

        w.step(Event::SolveDone { issue: 9, head: Some(format!("sha{step}")) });
        effects = w.step(Event::VerifyDone { issue: 9, passed: true, output: String::new() });

        // THE INVARIANT: no pull request exists until the last step has passed. A PR
        // opened at step 1 would then accumulate four unverified commits.
        let pr = effects.iter().find_map(|e| match e {
            Effect::OpenPr { head, base, .. } => Some((head.clone(), base.clone())),
            _ => None,
        });
        if step < 3 {
            assert!(pr.is_none(), "step {step} of 3 must not open a PR: {effects:?}");
            assert_eq!(w.issues[&9].pr, None);
            assert_eq!(w.issues[&9].state, State::Solving, "it must go straight to the next step");
        } else {
            let (head, base) = pr.expect("the last step must open the one PR");
            assert_eq!(head, "lazyman/9");
            assert_eq!(base, "main", "one PR against the base branch, not a chain");
        }
    }

    let effects = w.step(Event::PrOpened { issue: 9, pr: 101 });
    assert_eq!(w.issues[&9].state, State::PrOpen);
    assert_eq!(w.issues[&9].pr, Some(101));
    assert!(!effects.is_empty());
}

/// Rule 3 in the other direction: **removing** a persisted field must not brick a deploy
/// either. Dropping `Step.pr` with the stack left every live snapshot carrying it, and a
/// snapshot that fails to load is a daemon that exits on startup.
#[test]
fn a_snapshot_from_the_stack_era_still_loads() {
    const STACKED: &str = r#"{
      "cursor": 9, "now_ms": 1755357000000, "base_branch": "main",
      "issues": { "9": {
        "id": 9, "title": "Watch several repos", "state": "Solving", "verdict": "Hard",
        "spec_version": 3, "verified_once": true, "plan_approved": true,
        "pr": null, "head": "sha1", "failures": 0, "inflight_since": 1755356000000,
        "step": 1,
        "steps": [
          { "title": "core keying", "pr": 12 },
          { "title": "per-repo cursor", "pr": null },
          { "title": "scope I1", "pr": null }
        ]
      }}
    }"#;

    let w: World = serde_json::from_str(STACKED).expect("a stack-era snapshot must deserialise");
    assert_eq!(w.issues[&9].steps.len(), 3);
    assert_eq!(w.issues[&9].steps[0].title, "core keying");
    assert_eq!(w.issues[&9].step, 1, "it resumes on the step it was on");

    // And `recover` runs check_invariants, which is where a bricked startup shows up.
    let (recovered, effects) = World::recover(w);
    assert_eq!(recovered.issues[&9].state, lazyman_core::State::Solving);
    assert!(
        effects.iter().any(|e| matches!(e, lazyman_core::Effect::Solve { branch, .. } if branch == "lazyman/9")),
        "the in-flight step must be re-driven on the one branch, got {effects:?}"
    );
}

/// `lazyman go` used to be a one-way door: the only exits from `Solving` were finishing or
/// quarantining, so stopping meant killing the daemon — and since anything in flight is
/// re-driven on boot, starting it again resumed the work. `Stop` parks it instead.
#[test]
fn stop_parks_an_implementation_without_losing_the_plan() {
    use lazyman_core::{Event, State, Verdict};

    let mut w = World::default();
    w.step(Event::IssueSeen { id: 9, title: "t".into() });
    w.step(Event::TriageDone { issue: 9, verdict: Verdict::Hard, message: "?".into() });
    w.step(Event::PlanSubmitted(9));
    w.step(Event::GradeDone {
        issue: 9,
        passed: true,
        message: "go".into(),
        steps: vec!["one".into(), "two".into(), "three".into()],
    });
    w.step(Event::GoAhead(9));

    // Finish step 1, then stop while step 2 is solving.
    w.step(Event::SolveDone { issue: 9, head: Some("sha1".into()) });
    w.step(Event::VerifyDone { issue: 9, passed: true, output: String::new() });
    assert_eq!(w.issues[&9].step, 1, "step 1 passed, so step 2 started");

    let effects = w.step(Event::Stop(9));
    assert_eq!(w.issues[&9].state, State::PlanOk, "parked where GoAhead found it");
    assert!(w.issues[&9].plan_approved, "the plan is not discarded");
    assert_eq!(w.issues[&9].step, 1, "and it resumes from the step it stopped on");
    assert_eq!(w.issues[&9].head.as_deref(), Some("sha1"), "step 1's commit survives");
    assert!(effects.iter().any(|e| matches!(e, lazyman_core::Effect::PostComment { .. })));

    // Resuming continues from step 2, not from the top of the plan.
    w.step(Event::GoAhead(9));
    assert_eq!(w.issues[&9].state, State::Solving);
    assert_eq!(w.issues[&9].step, 1);

    // Stop is only for a running implementation. An open PR is not one.
    w.step(Event::SolveDone { issue: 9, head: Some("sha2".into()) });
    w.step(Event::VerifyDone { issue: 9, passed: true, output: String::new() });
    w.step(Event::SolveDone { issue: 9, head: Some("sha3".into()) });
    w.step(Event::VerifyDone { issue: 9, passed: true, output: String::new() });
    w.step(Event::PrOpened { issue: 9, pr: 101 });
    assert_eq!(w.issues[&9].state, State::PrOpen);
    assert!(w.step(Event::Stop(9)).is_empty(), "Stop must be a no-op on an open PR");
    assert_eq!(w.issues[&9].state, State::PrOpen);
}
