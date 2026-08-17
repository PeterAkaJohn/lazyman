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
    w.step(Event::PrOpened { issue: 1, pr: 7, branch: "lazyman/1".into() });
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

/// A HARD issue with an approved plan implements as a stack: one branch and one pull
/// request per step, each based on the step below it. That chain is what GitHub recognises
/// as a stacked pull request, and what Gitea serves as plain base-branch PRs.
#[test]
fn an_approved_plan_implements_as_a_stack() {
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

    let mut opened: Vec<(String, String)> = Vec::new();
    let mut effects = w.step(Event::GoAhead(9));

    for step in 1..=3 {
        // The branch as carried on the effect, not as recomputed from the world. The
        // shell has only the effect, and asserting the world's `branch()` here is what
        // let a shell that derived `lazyman/{id}` itself ship: every step of the stack
        // checked out one branch, so steps 2..n silently overwrote step 1.
        let solving = effects
            .iter()
            .find_map(|e| match e {
                Effect::Solve { branch, .. } => Some(branch.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("step {step} should solve, got {effects:?}"));
        assert_eq!(solving, format!("lazyman/9-{step}"), "Solve carried the wrong branch");
        assert_eq!(w.issues[&9].branch(), solving);

        w.step(Event::SolveDone { issue: 9, head: Some(format!("sha{step}")) });
        effects = w.step(Event::VerifyDone { issue: 9, passed: true, output: String::new() });

        let (head, base) = effects
            .iter()
            .find_map(|e| match e {
                Effect::OpenPr { head, base, .. } => Some((head.clone(), base.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("step {step} produced no OpenPr: {effects:?}"));
        opened.push((head.clone(), base));

        effects = w.step(Event::PrOpened { issue: 9, pr: 100 + step as u64, branch: head });
    }

    // Each PR is based on the branch below it. That is the entire mechanic.
    assert_eq!(
        opened,
        vec![
            ("lazyman/9-1".to_string(), "main".to_string()),
            ("lazyman/9-2".to_string(), "lazyman/9-1".to_string()),
            ("lazyman/9-3".to_string(), "lazyman/9-2".to_string()),
        ]
    );
    assert_eq!(w.issues[&9].state, State::PrOpen, "the last step settles the issue");
    let prs: Vec<Option<u64>> = w.issues[&9].steps.iter().map(|s| s.pr).collect();
    assert_eq!(prs, vec![Some(101), Some(102), Some(103)]);
}

/// REGRESSION: a redelivered PrOpened from an earlier step used to be recorded against
/// whichever step was current, putting one pull request on two steps. The event carries
/// the branch it was opened for so attribution is exact rather than inferred.
#[test]
fn a_redelivered_pr_event_is_attributed_by_branch() {
    use lazyman_core::{Event, Verdict};

    let mut w = World::default();
    w.step(Event::IssueSeen { id: 9, title: "t".into() });
    w.step(Event::TriageDone { issue: 9, verdict: Verdict::Hard, message: "?".into() });
    w.step(Event::PlanSubmitted(9));
    w.step(Event::GradeDone {
        issue: 9,
        passed: true,
        message: "go".into(),
        steps: vec!["one".into(), "two".into()],
    });
    w.step(Event::GoAhead(9));
    w.step(Event::SolveDone { issue: 9, head: Some("sha1".into()) });
    w.step(Event::VerifyDone { issue: 9, passed: true, output: String::new() });
    w.step(Event::PrOpened { issue: 9, pr: 101, branch: "lazyman/9-1".into() });

    // Now on step 2, with step 1's event arriving again.
    assert_eq!(w.issues[&9].step, 1);
    w.step(Event::SolveDone { issue: 9, head: Some("sha2".into()) });
    w.step(Event::VerifyDone { issue: 9, passed: true, output: String::new() });
    w.step(Event::PrOpened { issue: 9, pr: 101, branch: "lazyman/9-1".into() });

    assert_eq!(w.issues[&9].steps[1].pr, None, "step 1's PR must not land on step 2");
    assert_eq!(w.issues[&9].steps[0].pr, Some(101));
}
