//! The seeded loop: fake forge, fault injection, crashes, and the invariant oracle.

use std::collections::BTreeMap;

use crate::sim::rng::Rng;
use crate::sometimes;
use crate::world::{Effect, Event, IssueId, STUCK_MS, Sha, Snapshot, State, Verdict, World};

// The fault catalogue, as probabilities. Tuned so a few hundred seeds reach every
// `sometimes!` — if one stops firing, raise the matching number rather than delete it.
const P_CRASH: u64 = 3;
const P_CRASH_MID_EFFECT: u64 = 8;
const P_LOSE_RESPONSE: u64 = 7;
const P_DUPLICATE: u64 = 6;
const P_OP_FAIL: u64 = 12;
const P_SOLVE_EMPTY: u64 = 8;
const P_VERIFY_FAIL: u64 = 25;
const P_FOREIGN_PUSH: u64 = 4;
const P_GRADE_PASS: u64 = 40;
const MAX_ISSUES: u64 = 12;

/// Stands in for the entire shell: forge, git, store, and model.
struct Sim {
    /// issue -> idempotency keys of comments that landed. I3 is checked against this.
    comments: BTreeMap<IssueId, Vec<String>>,
    /// branch -> PR number. Existence is the PR idempotency marker.
    prs: BTreeMap<String, u64>,
    /// branch -> head commit. A foreign value here means a developer pushed.
    branches: BTreeMap<String, Sha>,
    next_pr: u64,
    next_sha: u64,
    /// The persisted snapshot. Everything else in `World` dies on a crash.
    store: Option<Snapshot>,
    /// Responses in flight. Delivered out of order, duplicated, or lost.
    inbox: Vec<Event>,
    next_issue: IssueId,
    now: u64,
}

impl Sim {
    fn new() -> Self {
        Sim {
            comments: BTreeMap::new(),
            prs: BTreeMap::new(),
            branches: BTreeMap::new(),
            next_pr: 0,
            next_sha: 0,
            store: None,
            inbox: Vec::new(),
            next_issue: 1,
            now: 0,
        }
    }

    /// A developer pushes their own commit to lazyman's branch. Any later force-push
    /// must now be refused (I5) rather than discard their work.
    fn foreign_push(&mut self, rng: &mut Rng, w: &World) {
        let live: Vec<IssueId> = w
            .issues
            .values()
            .filter(|i| i.state == State::PrOpen)
            .map(|i| i.id)
            .collect();
        if live.is_empty() {
            return;
        }
        let id = *rng.pick(&live);
        self.branches.insert(w.issues[&id].branch(), "developer-commit".to_string());
    }

    fn next_event(&mut self, rng: &mut Rng, w: &World) -> Event {
        // Deliver a pending response, at a random index — arrival order is not send order.
        if !self.inbox.is_empty() && rng.chance(55) {
            let i = rng.below(self.inbox.len() as u64) as usize;
            return self.inbox.remove(i);
        }

        let ids: Vec<IssueId> = w.issues.keys().copied().collect();
        match rng.below(10) {
            0..=2 if self.next_issue <= MAX_ISSUES => {
                let id = self.next_issue;
                self.next_issue += 1;
                Event::IssueSeen { id, title: format!("issue {id}") }
            }
            // Polling is at-least-once: the same issue comes back.
            3 if !ids.is_empty() => {
                let id = *rng.pick(&ids);
                Event::IssueSeen { id, title: format!("issue {id}") }
            }
            4 if !ids.is_empty() => Event::ClientReplied(*rng.pick(&ids)),
            // A human starting an approved plan.
            8 => {
                let ready: Vec<IssueId> = w
                    .issues
                    .values()
                    .filter(|i| i.state == State::PlanOk)
                    .map(|i| i.id)
                    .collect();
                if ready.is_empty() {
                    self.now += 1;
                    Event::Tick(self.now)
                } else {
                    Event::GoAhead(*rng.pick(&ready))
                }
            }
            // A human hitting the brake on a running implementation. Rarer than GoAhead
            // deliberately: most runs should finish, or Stop would starve the step loop
            // and the interesting states past it.
            9 => {
                let running: Vec<IssueId> = w
                    .issues
                    .values()
                    .filter(|i| {
                        matches!(i.state, State::Solving | State::VerifyFailed) && i.plan_approved
                    })
                    .map(|i| i.id)
                    .collect();
                if running.is_empty() {
                    self.now += 1;
                    Event::Tick(self.now)
                } else {
                    Event::Stop(*rng.pick(&running))
                }
            }
            // A developer pushing back, including on issues that quarantined.
            7 if !ids.is_empty() => Event::ChatRequested(*rng.pick(&ids)),
            // A developer answering a HARD issue with their approach.
            6 => {
                let waiting: Vec<IssueId> = w
                    .issues
                    .values()
                    .filter(|i| i.state == State::AwaitingPlan)
                    .map(|i| i.id)
                    .collect();
                if waiting.is_empty() {
                    self.now += 1;
                    Event::Tick(self.now)
                } else {
                    Event::PlanSubmitted(*rng.pick(&waiting))
                }
            }
            5 if !ids.is_empty() => {
                let id = *rng.pick(&ids);
                Event::SpecEdited { issue: id, version: w.issues[&id].spec_version + 1 }
            }
            _ => {
                // Occasionally jump far enough forward to trip the stuck-op timeout.
                let jump = if rng.chance(15) { STUCK_MS + rng.below(5_000) } else { rng.below(5_000) };
                self.now += jump + 1;
                Event::Tick(self.now)
            }
        }
    }

    fn perform(&mut self, e: Effect, w: &World, rng: &mut Rng) {
        let produced = match e {
            Effect::Persist => {
                self.store = Some(w.clone());
                None
            }

            Effect::Triage(id) => {
                if rng.chance(P_OP_FAIL) {
                    Some(Event::OpFailed { issue: id, what: "triage".into() })
                } else {
                    let verdict = *rng.pick(&[Verdict::Easy, Verdict::Unclear, Verdict::Hard]);
                    // Deliberately varied: the model does not word a retry identically,
                    // and idempotency must not depend on it doing so.
                    let message = format!("questions v{}", rng.below(1_000_000));
                    Some(Event::TriageDone { issue: id, verdict, message })
                }
            }

            Effect::Solve { issue: id, branch, .. } => {
                // Deliberately the branch the effect carried, not one recomputed from
                // the world: a real shell only has the effect, and the whole point of
                // carrying it is that the shell cannot guess wrong. Recomputing here
                // would leave a shell that guesses `lazyman/{id}` passing the sim.
                assert_eq!(branch, w.issues[&id].branch(), "Solve carried the wrong branch");
                if rng.chance(P_OP_FAIL) {
                    Some(Event::OpFailed { issue: id, what: "solve".into() })
                } else if rng.chance(P_SOLVE_EMPTY) {
                    Some(Event::SolveDone { issue: id, head: None })
                } else {
                    self.next_sha += 1;
                    let sha = format!("sha{}", self.next_sha);
                    self.branches.insert(branch, sha.clone());
                    Some(Event::SolveDone { issue: id, head: Some(sha) })
                }
            }

            Effect::Grade(id) => {
                if rng.chance(P_OP_FAIL) {
                    Some(Event::OpFailed { issue: id, what: "grade".into() })
                } else {
                    let passed = rng.chance(P_GRADE_PASS);
                    if passed {
                        sometimes!("plan approved");
                    }
                    // Plans of varying length, including one-step and no-step, so the
                    // stack machinery is exercised at every size.
                    let n = rng.below(4);
                    let steps = (0..n).map(|i| format!("step {}", i + 1)).collect();
                    Some(Event::GradeDone {
                        issue: id,
                        passed,
                        message: format!("grade v{}", rng.below(1_000_000)),
                        steps,
                    })
                }
            }

            Effect::Verify { issue: id, branch } => {
                // Same reason as Solve: verification reads the pushed branch, and a
                // shell that reads the wrong one verifies a different step's code.
                assert_eq!(branch, w.issues[&id].branch(), "Verify carried the wrong branch");
                Some(Event::VerifyDone {
                    issue: id,
                    passed: !rng.chance(P_VERIFY_FAIL),
                    output: "exit 101".into(),
                })
            }

            Effect::PostComment { issue, idem, .. } => {
                // Models the shell scanning for `<!-- lazyman:idem:... -->` before posting.
                // If the core ever produced an unstable key, this would stop matching and
                // I3 would fail — which is exactly what it is here to catch.
                let seen = self.comments.entry(issue).or_default();
                if seen.contains(&idem) {
                    sometimes!("duplicate comment suppressed by idem marker");
                } else {
                    seen.push(idem);
                }
                None
            }

            Effect::OpenPr { issue, head, .. } => {
                // I2, checked at the exact moment it matters.
                let iss = &w.issues[&issue];
                assert!(
                    iss.verified_head.is_some() && iss.verified_head == iss.head,
                    "I2: OpenPr for issue {issue} at {:?}, but {:?} is what passed verification",
                    iss.head,
                    iss.verified_head
                );
                // The one PR must not open while steps remain — the whole reason the
                // step loop hangs off VerifyDone rather than off this event.
                assert!(
                    iss.last_step(),
                    "OpenPr for issue {issue} at step {} of {}",
                    iss.step + 1,
                    iss.steps.len()
                );
                if let Some(pr) = self.prs.get(&head) {
                    sometimes!("PR create found existing branch");
                    Some(Event::PrOpened { issue, pr: *pr })
                } else {
                    self.next_pr += 1;
                    self.prs.insert(head.clone(), self.next_pr);
                    Some(Event::PrOpened { issue, pr: self.next_pr })
                }
            }

            Effect::Push { issue, branch, expect_head } => {
                // I5: never discard a commit lazyman did not write.
                if self.branches.get(&branch) != expect_head.as_ref() {
                    sometimes!("push rejected non-fast-forward");
                    Some(Event::OpFailed { issue, what: "push rejected".into() })
                } else {
                    None
                }
            }
        };

        let Some(ev) = produced else { return };

        // The single most dangerous fault: the forge did the work, and we never find out.
        // Recovery must re-drive, and the retry must be idempotent, or we get two PRs.
        if rng.chance(P_LOSE_RESPONSE) {
            sometimes!("crash between effect performed and event recorded");
            return;
        }

        self.inbox.push(ev.clone());
        if rng.chance(P_DUPLICATE) {
            self.inbox.push(ev);
        }
    }

    fn check(&self, w: &World) {
        // I3 — no idempotency key ever landed twice.
        for (id, cs) in &self.comments {
            let mut u: Vec<&String> = cs.iter().collect();
            u.sort();
            let before = u.len();
            u.dedup();
            assert_eq!(before, u.len(), "I3: duplicate comment posted on issue {id}");
        }

        // I1 — no two branches resolved to the same PR, and no issue has two.
        let mut ps: Vec<u64> = self.prs.values().copied().collect();
        ps.sort_unstable();
        let before = ps.len();
        ps.dedup();
        assert_eq!(before, ps.len(), "I1: two branches share a PR number");
        assert!(
            self.prs.len() >= w.issues.values().filter(|i| i.pr.is_some()).count(),
            "I1: the world believes in more PRs than the forge created"
        );
    }
}

#[derive(Debug)]
pub struct Report {
    pub seed: u64,
    pub issues: usize,
    pub prs: usize,
    pub crashes: u64,
}

/// Run one seed. Panics on the first invariant violation — the seed in the panic message
/// is the whole bug report, since it replays the failure exactly.
pub fn run(seed: u64, steps: usize) -> Report {
    let mut rng = Rng::new(seed);
    let mut sim = Sim::new();
    let mut world = World::new();
    let mut crashes = 0;

    for _ in 0..steps {
        if rng.chance(P_CRASH) {
            sometimes!("crash mid-flight");
            crashes += 1;
            // In-flight responses do not survive a restart. Only what was persisted does.
            sim.inbox.clear();
            let snap = sim.store.clone().unwrap_or_default();
            let (recovered, effects) = World::recover(snap);
            world = recovered;
            for e in effects {
                sim.perform(e, &world, &mut rng);
            }
        }

        if rng.chance(P_FOREIGN_PUSH) {
            sim.foreign_push(&mut rng, &world);
        }

        let ev = sim.next_event(&mut rng, &world);
        let effects = world.step(ev);
        let n = effects.len();
        for (i, e) in effects.into_iter().enumerate() {
            // Crash BETWEEN two effects of a single step. This is the exact window
            // CLAUDE.md rule 4 exists for: the comment already reached the forge, and
            // the `Persist` that would have recorded it never runs. Recovery re-drives
            // from the older snapshot, and only a stable idempotency key stops the
            // comment being posted twice.
            //
            // Crashing only between steps — as this loop originally did — never opens
            // that window, and the gap was invisible until a `sometimes!` stopped firing.
            if i > 0 && n > 1 && rng.chance(P_CRASH_MID_EFFECT) {
                sometimes!("crash between two effects of one step");
                crashes += 1;
                sim.inbox.clear();
                let (recovered, replay) = World::recover(sim.store.clone().unwrap_or_default());
                world = recovered;
                for r in replay {
                    sim.perform(r, &world, &mut rng);
                }
                break;
            }
            sim.perform(e, &world, &mut rng);
        }
        sim.check(&world);
    }

    Report { seed, issues: world.issues.len(), prs: sim.prs.len(), crashes }
}
