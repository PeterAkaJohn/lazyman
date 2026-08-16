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
