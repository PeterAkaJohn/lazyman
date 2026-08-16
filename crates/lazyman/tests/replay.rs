//! The stream-json parser, against real recorded Claude sessions.
//!
//! Not ignored, not gated: these run on every `cargo test`, offline, for free. That is
//! the whole point of recording transcripts — the parsing path that decides whether a
//! triage succeeded gets exercised on genuine output, deterministically, with no tokens
//! and no network.
//!
//! Fixtures come from real runs (`LAZYMAN_FIXTURES=... lazyman`). If the CLI's output
//! format ever changes, these fail and tell us before production does.

use std::path::{Path, PathBuf};

// Included directly rather than through the crate: `lazyman` is a binary, so its
// modules are not importable. Only the Replay arm is used here, hence the allow.
#[path = "../src/model.rs"]
#[allow(dead_code)]
mod model;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The shell's `R<T>`, which model.rs expects to find in its parent.
pub type R<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn parses_a_real_session() {
    let m = model::Model::Replay { dir: fixtures() };
    let mut activity = Vec::new();
    let s = m
        .run(Path::new("."), "triage-7", "unused in replay", &mut |line| activity.push(line))
        .await
        .expect("fixture should replay");

    assert!(s.ok, "recorded session ended in error");
    assert!(s.turns > 1, "expected a multi-turn session, got {}", s.turns);
    assert!(s.cost_usd > 0.0, "cost not parsed out of the result event");
    assert!(!s.session_id.is_empty(), "session id not parsed");

    // The final text is what gets posted to the issue. Empty means we would comment
    // with nothing, which `triage()` rejects — so it must survive parsing.
    assert!(s.text.len() > 200, "final message implausibly short: {:?}", s.text);
}

/// The dashboard's "what is it doing right now" feed. If tool_use blocks stop being
/// recognised this goes silent, and the failure is invisible without a check.
#[tokio::test]
async fn reports_tool_activity_while_running() {
    let m = model::Model::Replay { dir: fixtures() };
    let mut activity: Vec<String> = Vec::new();
    m.run(Path::new("."), "triage-6", "unused", &mut |line| activity.push(line))
        .await
        .expect("fixture should replay");

    assert!(activity.len() > 5, "only {} activity lines", activity.len());
    assert!(
        activity.iter().any(|a| a.starts_with("Read ") || a.starts_with("Grep ") || a.starts_with("Bash ")),
        "no tool use seen in a session that certainly explored the repo: {activity:?}"
    );
    assert!(activity.iter().all(|a| !a.contains('\n')), "activity lines must stay single-line");
}

/// A missing fixture must fail loudly rather than look like an empty session — an empty
/// session would parse as "no verdict" and quarantine the issue for the wrong reason.
#[tokio::test]
async fn missing_fixture_is_an_error() {
    let m = model::Model::Replay { dir: fixtures() };
    let r = m.run(Path::new("."), "triage-does-not-exist", "", &mut |_| {}).await;
    assert!(r.is_err(), "a missing fixture silently produced a session");
}
