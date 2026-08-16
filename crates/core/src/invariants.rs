//! Negative space: what must never be true.
//!
//! These run after every `step()` in the simulation **and in production** — they are not
//! test helpers. `assert!` rather than `debug_assert!` is deliberate (CLAUDE.md rule 2):
//! a violated invariant means the model of the problem is wrong, and continuing means
//! corrupting a real repository. Crashing is the safe outcome; rule 2's quarantine
//! counter is what stops that crash becoming a permanent loop.
//!
//! I3, I5 and I9 need the outside world and so are checked by the simulator against the
//! fake forge (see `sim::harness`), not here.

use crate::world::{MAX_FAILURES, State, World};

impl World {
    pub fn check_invariants(&self) {
        for (id, iss) in &self.issues {
            assert_eq!(*id, iss.id, "issue map key {id} disagrees with issue {}", iss.id);

            // I2, point-in-time — the strong form. An open PR holds the exact commit
            // that passed verification, not merely a commit from an issue that once did.
            if iss.state == State::PrOpen {
                assert!(iss.pr.is_some(), "issue {id} is PrOpen with no PR number");
                assert!(
                    iss.verified_head.is_some() && iss.verified_head == iss.head,
                    "I2: issue {id} has an open PR at {:?}, but {:?} is what passed verification",
                    iss.head,
                    iss.verified_head
                );
            }

            // I2, durable form — a PR that exists was earned, whatever the issue is
            // doing now. Re-planning legitimately walks an open PR back through Solving
            // and Verifying, so enumerating permitted states here would be wrong: the
            // real invariant is about how the PR came to exist, not where the issue is.
            if iss.pr.is_some() {
                assert!(iss.verified_once, "I2: issue {id} has a PR but never passed verification");
                assert!(iss.head.is_some(), "I1: issue {id} has a PR but no commit");
            }

            // I12 — HARD work belongs to a person, so a HARD verdict never sends the
            // machine to write code.
            //
            // Stated as "no in-flight solve", NOT "no PR exists". The fuzzer found the
            // difference: an issue can be triaged EASY, get a PR, quarantine, be released
            // by a human, and be re-triaged HARD — at which point the PR exists
            // legitimately and predates the verdict. Asserting `pr.is_none()` there would
            // be asserting a history that never happened, and the honest fix is not to
            // clear the PR (that risks opening a second one, I1) but to assert the thing
            // that is actually guaranteed.
            if iss.verdict == Some(crate::world::Verdict::Hard) {
                assert!(
                    !matches!(iss.state, State::Solving | State::Verifying),
                    "I12: HARD issue {id} is in {:?} — lazyman is writing code for it",
                    iss.state
                );
            }
            if iss.state == State::PlanOk {
                assert_eq!(
                    iss.verdict,
                    Some(crate::world::Verdict::Hard),
                    "I12: issue {id} reached PlanOk without being judged HARD"
                );
            }

            // I11 — a repeatedly failing issue is parked, never retried forever.
            if iss.failures >= MAX_FAILURES {
                assert_eq!(
                    iss.state,
                    State::Quarantined,
                    "I11: issue {id} failed {} times and was not quarantined",
                    iss.failures
                );
            }
            assert!(iss.failures <= MAX_FAILURES, "I11: failure counter ran away on issue {id}");

            // A solve must have produced a commit before anything downstream can run.
            if matches!(iss.state, State::Verifying | State::PrOpen) {
                assert!(iss.head.is_some(), "issue {id} reached {:?} with no commit", iss.state);
            }

            // I7 — the cursor covers every issue we have ever admitted.
            assert!(self.cursor >= *id, "I7: cursor {} is behind known issue {id}", self.cursor);
        }

        // I1 again, globally: no PR number is shared by two issues.
        let mut prs: Vec<u64> = self.issues.values().filter_map(|i| i.pr).collect();
        prs.sort_unstable();
        let before = prs.len();
        prs.dedup();
        assert_eq!(before, prs.len(), "I1: the same PR is claimed by two issues");
    }
}
