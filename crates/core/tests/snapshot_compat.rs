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
