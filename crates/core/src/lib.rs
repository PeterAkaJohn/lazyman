//! lazyman-core — the deterministic state machine.
//!
//! Pure: same (World, Event) in, same (World', Vec<Effect>) out, forever.
//! No clock, no randomness, no I/O, no async, no HashMap iteration.
//!
//! This is not a style preference: deterministic simulation testing is the primary
//! test suite (docs/plans/01-testing-and-invariants.md) and it collapses the moment
//! anything nondeterministic enters here. The near-empty Cargo.toml and the denies
//! below are what keep that mechanical rather than aspirational. See CLAUDE.md rule 1.

#![deny(clippy::disallowed_methods, clippy::disallowed_types)]

pub mod invariants;
pub mod spec;
pub mod world;

#[cfg(feature = "sim")]
pub mod sim;

pub use world::{Effect, Event, Issue, IssueId, Sha, Snapshot, State, Verdict, World};

/// FNV-1a. Hand-rolled because `DefaultHasher` explicitly does not guarantee the same
/// output across Rust releases, and idempotency keys must be stable forever — a key
/// that changes after a toolchain upgrade means every open issue gets commented twice.
pub fn stable_hash(parts: &[&str]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x1000_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    format!("{h:016x}")
}

/// Coverage registry for `sometimes!`. Test instrumentation only — unlike `assert!`,
/// which stays live in release, this compiles away entirely without the `sim` feature.
#[cfg(feature = "sim")]
pub mod coverage {
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    static HITS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

    /// States the simulation must reach. A run in which any of these never fired is a
    /// FAILED run, not a passing one: it means the fuzzer stayed in the shallows and a
    /// green result proves nothing. This list is the whole point of `sometimes!`.
    pub const EXPECTED: &[&str] = &[
        "crash mid-flight",
        "crash between two effects of one step",
        "crash between effect performed and event recorded",
        "forge op failed",
        "verify failed, no PR opened",
        "duplicate comment suppressed by idem marker",
        "PR create found existing branch",
        "push rejected non-fast-forward",
        "duplicate issue delivered",
        "requirements edited while solving",
        "plan graded REVISE",
        "plan approved",
        "approved plan has several steps",
        "approved plan sent to implementation",
        "a mid-plan step verified and the next one started",
        "a running implementation was stopped",
        "UNCLEAR answered, re-triaged",
        "issue quarantined after repeated failures",
        "quarantined issue released by a human",
        "stuck in-flight op re-driven after timeout",
    ];

    pub fn hit(name: &'static str) {
        HITS.lock().unwrap().insert(name);
    }

    pub fn missing() -> Vec<&'static str> {
        let hits = HITS.lock().unwrap();
        EXPECTED.iter().copied().filter(|e| !hits.contains(e)).collect()
    }

    pub fn reset() {
        HITS.lock().unwrap().clear();
    }
}

/// Marks a state the simulation is expected to reach. See [`coverage::EXPECTED`].
#[macro_export]
macro_rules! sometimes {
    ($name:literal) => {
        #[cfg(feature = "sim")]
        $crate::coverage::hit($name);
    };
}
