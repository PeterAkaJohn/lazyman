//! Deterministic simulation testing.
//!
//! We simulate at the `Effect` boundary rather than the syscall boundary — the fake
//! forge below stands in for the whole shell. See docs/plans/01-testing-and-invariants.md.
//!
//! ponytail: Effect-boundary simulation. Ceiling — bugs inside tokio, axum, reqwest,
//! SQLite, git or Claude are invisible here. Upgrade path is madsim, which cfg-swaps
//! tokio wholesale, if we ever suspect the runtime rather than ourselves.

pub mod harness;
pub mod rng;

pub use harness::{Report, run};
pub use rng::Rng;
