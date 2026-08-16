//! The primary test suite. Run with `cargo sim` (see .cargo/config.toml).

#![cfg(feature = "sim")]

use lazyman_core::{coverage, sim};

const SEEDS: u64 = 10_000;
const STEPS: usize = 500;

#[test]
fn every_seed_holds_every_invariant() {
    coverage::reset();

    for seed in 0..SEEDS {
        sim::run(seed, STEPS);
    }

    // The regression corpus: every seed that ever found a bug, replayed forever.
    for line in include_str!("seeds.txt").lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let seed: u64 = line.parse().expect("seeds.txt holds one integer per line");
        sim::run(seed, STEPS);
    }

    // The part everyone skips. A run where one of these never fired is a FAILED run:
    // it means the fuzzer stayed in the shallows and the green result proves nothing.
    let missing = coverage::missing();
    assert!(
        missing.is_empty(),
        "these states were never reached, so nothing was actually tested: {missing:#?}"
    );
}

#[test]
fn a_seed_replays_identically() {
    // The entire premise of DST. If this ever fails, something nondeterministic has
    // reached the core and every committed seed is worthless.
    let a = sim::run(12_345, 300);
    let b = sim::run(12_345, 300);
    assert_eq!((a.issues, a.prs, a.crashes), (b.issues, b.prs, b.crashes));
}
