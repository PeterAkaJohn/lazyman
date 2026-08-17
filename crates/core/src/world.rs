//! The state machine. Pure — see crate docs.

use crate::{sometimes, stable_hash};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type IssueId = u64;
pub type Sha = String;

/// An in-flight operation is re-driven after this long with no answer. Without it, a
/// response lost in the network strands an issue forever.
pub const STUCK_MS: u64 = 10 * 60 * 1000;

/// Panics before an issue is quarantined rather than retried. Asserts are live in
/// release (CLAUDE.md rule 2), so without this one poisoned issue crash-loops the
/// daemon permanently.
pub const MAX_FAILURES: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Easy,
    Unclear,
    Hard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum State {
    New,
    Triaging,
    AwaitingClient,
    AwaitingPlan,
    Grading,
    /// The plan passed. Ready to implement, not running: a human says go.
    ///
    /// Approving a plan must not silently launch hours of unattended work on a 13-day
    /// change, and the person who approves is often not the person who wants it started
    /// now. `Event::GoAhead` is the only way out of here into work.
    PlanOk,
    Solving,
    Verifying,
    PrOpen,
    VerifyFailed,
    Quarantined,
}

impl State {
    /// We have emitted an effect and are waiting for the shell to report back.
    pub fn is_inflight(self) -> bool {
        matches!(self, State::Triaging | State::Solving | State::Verifying | State::Grading)
    }

    /// I4: the legal transition table. Anything not listed here is a bug in the model,
    /// not an edge case to accommodate.
    pub fn can_go_to(self, next: State) -> bool {
        use State::*;
        if next == Quarantined {
            return self != Quarantined;
        }
        match self {
            New => next == Triaging,
            Triaging => matches!(next, AwaitingClient | AwaitingPlan | Solving | Triaging),
            AwaitingClient => next == Triaging,
            AwaitingPlan => next == Grading,
            // Still never straight to Solving: grading decides whether the plan holds,
            // and a separate human decision starts the work.
            Grading => matches!(next, AwaitingPlan | PlanOk),
            // GoAhead starts the implementation; a requirements edit invalidates the
            // approval instead.
            PlanOk => matches!(next, Solving | AwaitingPlan),
            // Solving -> PlanOk is `Event::Stop`: a human parking a running implementation
            // back where GoAhead found it, with the plan and the finished commits intact.
            Solving => matches!(next, Verifying | VerifyFailed | Solving | PlanOk),
            // Verifying -> Solving: a requirements edit landed mid-verification, so the
            // work has to be redone against the new spec.
            Verifying => matches!(next, PrOpen | VerifyFailed | Verifying | Solving),
            // A requirements edit re-plans an already-open PR; and a PR whose commit is
            // no longer the verified one goes back through verification.
            PrOpen => matches!(next, Solving | Verifying),
            // ... and from VerifyFailed too, so a plan whose step just failed can be
            // parked rather than only retried.
            VerifyFailed => matches!(next, Solving | Triaging | PlanOk),
            // Only a human gets an issue out of quarantine, and only back to the start.
            // Nothing automatic may do this — the counter exists to stop a poisoned issue
            // crash-looping the daemon, and an automatic escape defeats it.
            Quarantined => next == Triaging,
        }
    }
}

/// Every field added after the first release carries `#[serde(default)]`. A snapshot
/// written by an older binary must always load: without it, adding one field means the
/// next deploy cannot deserialise its own state and the daemon refuses to start.
/// See CLAUDE.md rule 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub id: IssueId,
    pub title: String,
    pub state: State,
    pub verdict: Option<Verdict>,
    pub spec_version: u32,
    /// The commit that passed verification, if the current one has.
    ///
    /// A commit, not a boolean. As a `bool` this said "something passed once", which is
    /// not the question — the question is whether *this* commit passed. `lazyman chat`
    /// found the difference in production: a second solve produced a new commit, the flag
    /// was still true from the first, and the PR was updated with code that had never
    /// been verified. Every invariant still held, because they all asked the boolean.
    /// Tying it to a sha makes that unrepresentable.
    #[serde(default)]
    pub verified_head: Option<Sha>,
    /// Verification passed at least once, ever. Never cleared.
    ///
    /// I2 needs both: the point-in-time form (never open a PR while failing) and this
    /// durable form (a PR that exists was earned). Checking the live flag alone is wrong
    /// — a spec edit legitimately invalidates it while the PR stays open.
    #[serde(default)]
    pub verified_once: bool,
    pub pr: Option<u64>,
    /// The commit lazyman last wrote. Force-pushing over anything else would discard a
    /// developer's work, so I5 gates every push on this.
    pub head: Option<Sha>,
    pub failures: u8,
    pub inflight_since: u64,
    /// Bumped every time a client answer sends the issue back through triage.
    ///
    /// This is what makes comment idempotency work now that the body is model output:
    /// a retry of the same round must not post twice even if the model words it
    /// differently, but a genuinely new round of questions must get through. Hashing the
    /// body cannot tell those apart; a round counter can.
    #[serde(default)]
    pub triage_round: u32,
    /// Bumped each time a developer submits a plan, for the same reason as
    /// `triage_round`: a re-grade of the same plan must not comment twice, but a genuine
    /// second attempt must get its own feedback.
    #[serde(default)]
    pub plan_round: u32,
    /// A grader approved this issue's plan. Without it, I12 could not tell "the machine is
    /// writing code for a hard problem someone thought through" from "the machine is
    /// writing code for a hard problem nobody looked at".
    #[serde(default)]
    pub plan_approved: bool,
    /// The approved plan's steps, in order. Empty for EASY issues, which are one implicit
    /// step.
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Which step is being worked on. Indexes `steps` when it is non-empty.
    #[serde(default)]
    pub step: usize,
}

/// One step of an approved plan. One commit, not one pull request.
///
/// A HARD change is too big for one diff — the plan approved for issue #9 was 13 days
/// across 7 steps — so each step is solved and verified on its own, and lands as its own
/// commit on the issue's single branch. One pull request opens at the end, after the last
/// step passed.
///
/// This used to be a stack: a branch and a PR per step, each based on the one below.
/// The only thing that shape bought over commits was independent mergeability — land
/// step 1 while step 5 is still being written — and **lazyman never merges**, so nothing
/// in the system could ever use it. What it cost was `base_of()`, a PR number per step,
/// per-step PR attribution on `PrOpened`, two clauses of I13, and a dependency on a
/// GitHub feature three weeks old. Per-step verification, per-step failure localisation
/// and step-by-step review all survive on commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub title: String,
}

impl Issue {
    /// One branch per issue, whatever the plan looks like: `lazyman/43`.
    pub fn branch(&self) -> String {
        format!("lazyman/{}", self.id)
    }

    /// A multi-step plan under way. The steps are commits on `branch()`, and the pull
    /// request does not open until `step` reaches the last one.
    pub fn stepped(&self) -> bool {
        !self.steps.is_empty()
    }

    /// True once every step has been solved and verified, so the PR may open. Always true
    /// for an EASY issue, which has no steps and is one implicit change.
    pub fn last_step(&self) -> bool {
        self.step + 1 >= self.steps.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Tick(u64),
    IssueSeen { id: IssueId, title: String },
    ClientReplied(IssueId),
    /// A developer answered a HARD issue with their approach.
    PlanSubmitted(IssueId),
    /// A developer pushed back via `lazyman chat`. Their words are already stored by the
    /// shell; this only says that work should resume.
    ChatRequested(IssueId),
    GradeDone {
        issue: IssueId,
        passed: bool,
        message: String,
        /// The plan's steps, in order. Only meaningful when `passed`; each becomes one
        /// commit on the issue's branch.
        steps: Vec<String>,
    },
    /// A human said to start implementing an approved plan.
    GoAhead(IssueId),
    /// A human said to stop an implementation that is already running.
    ///
    /// `GoAhead` launched hours of unattended work and nothing un-launched it: the only
    /// exits from `Solving` were finishing or failing three times into quarantine, so
    /// "stop" meant killing the daemon — and because anything in flight is re-driven on
    /// boot (correctly, since a crash is indistinguishable from a kill), starting it again
    /// resumed the work from the top of the step.
    ///
    /// Parks the issue back at `PlanOk` with the plan and every finished commit intact,
    /// so `GoAhead` resumes from the step it stopped on rather than from the beginning.
    Stop(IssueId),
    TriageDone { issue: IssueId, verdict: Verdict, message: String },
    SolveDone { issue: IssueId, head: Option<Sha> },
    VerifyDone { issue: IssueId, passed: bool, output: String },
    /// One per issue, and it carried a `branch` while a plan meant a stack of pull
    /// requests: a redelivery from an earlier step was otherwise indistinguishable from
    /// this step's and got recorded against the wrong one — the fuzzer found exactly
    /// that. With one branch and one PR per issue there is nothing left to attribute.
    PrOpened { issue: IssueId, pr: u64 },
    SpecEdited { issue: IssueId, version: u32 },
    OpFailed { issue: IssueId, what: String },
}

/// What the core asks the shell to do. Note there is no `Merge` variant and there never
/// will be — I6 is enforced by the type system rather than by a check (CLAUDE.md rule 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    Triage(IssueId),
    /// `expect_head` is the commit lazyman last wrote on this branch, and the shell
    /// force-pushes only against it (I5). Carried on the effect rather than looked up
    /// by the shell, so the decision stays in the core.
    ///
    /// `branch` is carried for the same reason. It is one name per issue now, so the
    /// shell could derive it again — and deriving it is exactly the bug that made the
    /// stack inert for a whole release: `Issue::branch()` is the core's to decide, and a
    /// shell that recomputes it is a second implementation waiting to disagree.
    Solve { issue: IssueId, branch: String, expect_head: Option<Sha> },
    Verify { issue: IssueId, branch: String },
    /// Judge a developer's plan against the code. Never writes anything.
    Grade(IssueId),
    PostComment { issue: IssueId, body: String, idem: String },
    OpenPr { issue: IssueId, head: String, base: String, title: String },
    Push { issue: IssueId, branch: String, expect_head: Option<Sha> },
    Persist,
}

impl Effect {
    pub fn issue(&self) -> IssueId {
        match self {
            Effect::Triage(i) | Effect::Grade(i) => *i,
            Effect::Solve { issue, .. }
            | Effect::Verify { issue, .. }
            | Effect::PostComment { issue, .. }
            | Effect::OpenPr { issue, .. }
            | Effect::Push { issue, .. } => *issue,
            Effect::Persist => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct World {
    pub cursor: IssueId,
    pub now_ms: u64,
    pub issues: BTreeMap<IssueId, Issue>,
    /// The branch pull requests are opened against.
    ///
    /// It lives here rather than in the shell because `Effect::OpenPr` decides it, and
    /// the shell substituting its own value would be the shell making a decision
    /// (CLAUDE.md rule 1). It was hardcoded to "main", so a repo whose default branch is
    /// `master` had every PR opened against a branch that does not exist.
    #[serde(default = "main_branch")]
    pub base_branch: String,
}

fn main_branch() -> String {
    "main".to_string()
}

impl Default for World {
    fn default() -> Self {
        World {
            cursor: 0,
            now_ms: 0,
            issues: BTreeMap::new(),
            base_branch: main_branch(),
        }
    }
}

/// What gets persisted. The whole world, because at this scale it is a few kilobytes.
///
/// ponytail: whole-world snapshot on every Persist. Ceiling is roughly low thousands of
/// issues; switch to per-issue rows when a snapshot stops fitting comfortably in memory.
pub type Snapshot = World;

impl World {
    pub fn new() -> Self {
        World::default()
    }

    /// Rebuild after a crash. In-flight effects did not survive, so they are re-emitted;
    /// every one of them is idempotent (CLAUDE.md rule 4), which is what makes this safe.
    pub fn recover(snap: Snapshot) -> (World, Vec<Effect>) {
        let mut w = snap;
        let mut out = Vec::new();

        // Repair before asserting. A snapshot written by a binary that tracked
        // verification as a boolean has no `verified_head`, so every open PR in it would
        // trip I2 the moment `check_invariants` runs below — the daemon would panic on
        // startup, restart, and panic again. Crashing on a real invariant violation is
        // the design (rule 2); crashing because an older snapshot lacks a field is a
        // bricked deployment. Such an issue goes back through verification instead.
        for id in w.issues.keys().copied().collect::<Vec<_>>() {
            let iss = &w.issues[&id];
            if iss.state == State::PrOpen && (iss.verified_head.is_none() || iss.verified_head != iss.head)
            {
                w.set_state(id, State::Verifying);
                out.extend(w.drive(id));
            }
        }

        for id in w.issues.keys().copied().collect::<Vec<_>>() {
            let st = w.issues[&id].state;
            if st.is_inflight() {
                out.extend(w.drive(id));
            }
        }
        w.check_invariants();
        (w, out)
    }

    /// Clear everything that belongs to one attempt at one branch.
    ///
    /// Called whenever `Issue::branch()` is about to change shape — a re-triage that turns
    /// a re-plan. Without it, `pr` survives from an attempt we no longer build and the next PR
    /// on the new branch looks like a second PR for the issue (I1).
    ///
    /// `verified_once` deliberately survives: it records that this issue ever earned a
    /// pull request, which stays true.
    fn reset_attempt(&mut self, id: IssueId) {
        let iss = self.issues.get_mut(&id).unwrap();
        iss.pr = None;
        iss.head = None;
        iss.verified_head = None;
    }

    fn set_state(&mut self, id: IssueId, next: State) {
        let cur = self.issues[&id].state;
        assert!(
            cur.can_go_to(next),
            "I4: illegal transition {cur:?} -> {next:?} on issue {id}"
        );
        let now = self.now_ms;
        let iss = self.issues.get_mut(&id).unwrap();
        iss.state = next;
        if next.is_inflight() {
            iss.inflight_since = now;
        }
    }

    /// Emit the effect that an in-flight state implies. Called on entry and again if the
    /// state is still in-flight after STUCK_MS, so a lost response self-heals.
    fn drive(&mut self, id: IssueId) -> Vec<Effect> {
        let iss = &self.issues[&id];
        assert!(iss.state.is_inflight(), "drive() on a settled issue {id}");
        vec![match iss.state {
            State::Triaging => Effect::Triage(id),
            State::Solving => Effect::Solve {
                issue: id,
                branch: iss.branch(),
                expect_head: iss.head.clone(),
            },
            State::Verifying => {
                // I2 in the making: verification precedes the PR, never follows it —
                // and it must be THIS commit that passed, not merely a previous one.
                //
                // `last_step` is the other half: a mid-plan step that passed advances to
                // the next step in `VerifyDone` rather than opening anything, so the one
                // pull request opens on a branch where *every* step passed. If a re-drive
                // ever lands here verified but mid-plan, emitting Verify again is the
                // self-healing path back to that advance.
                if iss.verified_head.is_some() && iss.verified_head == iss.head && iss.last_step() {
                    Effect::OpenPr {
                        issue: id,
                        head: iss.branch(),
                        base: self.base_branch.clone(),
                        title: iss.title.clone(),
                    }
                } else {
                    Effect::Verify { issue: id, branch: iss.branch() }
                }
            }
            State::Grading => Effect::Grade(id),
            _ => unreachable!("drive() reached a non-inflight state"),
        }]
    }

    fn fail(&mut self, id: IssueId, what: &str) -> Vec<Effect> {
        let iss = self.issues.get_mut(&id).unwrap();
        iss.failures = iss.failures.saturating_add(1);
        if iss.failures >= MAX_FAILURES {
            sometimes!("issue quarantined after repeated failures");
            self.set_state(id, State::Quarantined);
            let body = format!("lazyman gave up on this issue after {MAX_FAILURES} failures: {what}");
            let idem = stable_hash(&["quarantine", &id.to_string()]);
            vec![
                Effect::PostComment { issue: id, body, idem },
                Effect::Persist,
            ]
        } else {
            sometimes!("forge op failed");
            let mut out = self.drive(id);
            out.push(Effect::Persist);
            out
        }
    }

    /// Keyed on what *changed*, not on what was said. See `Issue::triage_round`.
    ///
    /// The kind is carried in the key so the marker on the forge reads
    /// `<!-- lazyman:plan-approved:… -->`. That makes comments self-describing, which is
    /// what lets `lazyman check` decide from CI whether a plan was approved without
    /// reaching into the daemon's database.
    fn comment(&self, id: IssueId, kind: &str, body: String) -> Effect {
        let iss = &self.issues[&id];
        let hash = stable_hash(&[
            kind,
            &id.to_string(),
            &iss.triage_round.to_string(),
            &iss.plan_round.to_string(),
            &iss.spec_version.to_string(),
        ]);
        Effect::PostComment { issue: id, body, idem: format!("{kind}:{hash}") }
    }

    /// The state machine. Pure: no clock, no randomness, no I/O.
    pub fn step(&mut self, ev: Event) -> Vec<Effect> {
        let out = self.step_inner(ev);
        self.check_invariants();
        // I10: a quarantined issue is never given more work.
        for e in &out {
            if let Some(iss) = self.issues.get(&e.issue()) {
                assert!(
                    iss.state != State::Quarantined || matches!(e, Effect::PostComment { .. }),
                    "I10: work scheduled for quarantined issue {}",
                    iss.id
                );
            }
        }
        out
    }

    fn step_inner(&mut self, ev: Event) -> Vec<Effect> {
        match ev {
            Event::Tick(now) => {
                assert!(now >= self.now_ms, "time went backwards: {} -> {now}", self.now_ms);
                self.now_ms = now;
                let stuck: Vec<IssueId> = self
                    .issues
                    .values()
                    .filter(|i| i.state.is_inflight() && now.saturating_sub(i.inflight_since) > STUCK_MS)
                    .map(|i| i.id)
                    .collect();
                let mut out = Vec::new();
                for id in stuck {
                    sometimes!("stuck in-flight op re-driven after timeout");
                    self.issues.get_mut(&id).unwrap().inflight_since = now;
                    out.extend(self.drive(id));
                }
                out
            }

            Event::IssueSeen { id, title } => {
                if self.issues.contains_key(&id) {
                    // Polling is at-least-once. Seeing an issue again is normal, not an error.
                    sometimes!("duplicate issue delivered");
                    return Vec::new();
                }
                // I7: the cursor only ever moves forward.
                self.cursor = self.cursor.max(id);
                self.issues.insert(
                    id,
                    Issue {
                        id,
                        title,
                        state: State::New,
                        verdict: None,
                        spec_version: 0,
                        verified_head: None,
                        verified_once: false,
                        pr: None,
                        head: None,
                        failures: 0,
                        inflight_since: self.now_ms,
                        triage_round: 0,
                        plan_round: 0,
                        plan_approved: false,
                        steps: Vec::new(),
                        step: 0,
                    },
                );
                self.set_state(id, State::Triaging);
                let mut out = self.drive(id);
                out.push(Effect::Persist);
                out
            }

            Event::TriageDone { issue: id, verdict, message } => {
                if !self.alive(id, State::Triaging) {
                    return Vec::new();
                }
                {
                    let iss = self.issues.get_mut(&id).unwrap();
                    iss.verdict = Some(verdict);
                    // A fresh verdict supersedes any earlier plan and its steps.
                    if !iss.steps.is_empty() || iss.plan_approved {
                        iss.steps.clear();
                        iss.step = 0;
                        iss.plan_approved = false;
                        self.reset_attempt(id);
                    }
                }
                let mut out = match verdict {
                    Verdict::Easy => {
                        self.set_state(id, State::Solving);
                        self.drive(id)
                    }
                    Verdict::Unclear => {
                        self.set_state(id, State::AwaitingClient);
                        vec![self.comment(id, "questions", message)]
                    }
                    Verdict::Hard => {
                        self.set_state(id, State::AwaitingPlan);
                        vec![self.comment(id, "plan-request", message)]
                    }
                };
                out.push(Effect::Persist);
                out
            }

            Event::ClientReplied(id) => {
                if self.issues.get(&id).map(|i| i.state) != Some(State::AwaitingClient) {
                    return Vec::new();
                }
                sometimes!("UNCLEAR answered, re-triaged");
                // New round: the next set of questions is allowed to be posted.
                self.issues.get_mut(&id).unwrap().triage_round += 1;
                self.set_state(id, State::Triaging);
                let mut out = self.drive(id);
                out.push(Effect::Persist);
                out
            }

            Event::PlanSubmitted(id) => {
                if self.issues.get(&id).map(|i| i.state) != Some(State::AwaitingPlan) {
                    return Vec::new();
                }
                self.issues.get_mut(&id).unwrap().plan_round += 1;
                self.set_state(id, State::Grading);
                let mut out = self.drive(id);
                out.push(Effect::Persist);
                out
            }

            Event::ChatRequested(id) => {
                let Some(iss) = self.issues.get(&id) else { return Vec::new() };
                match iss.state {
                    // Revise an open PR, or retry after a failed verification.
                    State::PrOpen | State::VerifyFailed => {
                        self.set_state(id, State::Solving);
                        let mut out = self.drive(id);
                        out.push(Effect::Persist);
                        out
                    }
                    // The operator override. Quarantine is otherwise permanent, which
                    // leaves an issue stranded after a transient outage burns three
                    // retries — this is the only way back, and it is deliberately manual.
                    State::Quarantined => {
                        sometimes!("quarantined issue released by a human");
                        self.issues.get_mut(&id).unwrap().failures = 0;
                        self.set_state(id, State::Triaging);
                        let mut out = self.drive(id);
                        out.push(Effect::Persist);
                        out
                    }
                    // Already working, or waiting on someone else. The feedback is stored
                    // and the next solve picks it up; interrupting a running session to
                    // apply it would race a subprocess for no benefit.
                    _ => vec![Effect::Persist],
                }
            }

            Event::GradeDone { issue: id, passed, message, steps } => {
                if !self.alive(id, State::Grading) {
                    return Vec::new();
                }
                if passed {
                    // The branch shape is about to change, so nothing from a previous
                    // attempt carries over.
                    self.reset_attempt(id);
                    let iss = self.issues.get_mut(&id).unwrap();
                    iss.plan_approved = true;
                    iss.step = 0;
                    // A plan with no extractable steps is still approved; it just
                    // implements as one commit rather than several.
                    iss.steps = steps.into_iter().map(|title| Step { title }).collect();
                    if iss.steps.len() > 1 {
                        sometimes!("approved plan has several steps");
                    }
                    self.set_state(id, State::PlanOk);
                    vec![self.comment(id, "plan-approved", message), Effect::Persist]
                } else {
                    sometimes!("plan graded REVISE");
                    self.set_state(id, State::AwaitingPlan);
                    vec![self.comment(id, "plan-revise", message), Effect::Persist]
                }
            }

            Event::GoAhead(id) => {
                if self.issues.get(&id).map(|i| i.state) != Some(State::PlanOk) {
                    return Vec::new();
                }
                sometimes!("approved plan sent to implementation");
                self.set_state(id, State::Solving);
                let mut out = self.drive(id);
                out.push(Effect::Persist);
                out
            }

            Event::Stop(id) => {
                let Some(iss) = self.issues.get(&id) else { return Vec::new() };
                // Only an implementation of an approved plan can be stopped. Triage and
                // grading are single sessions that finish on their own, and stopping a
                // verify would leave a commit pushed with no idea whether it is sound.
                if !matches!(iss.state, State::Solving | State::VerifyFailed) || !iss.plan_approved {
                    return Vec::new();
                }
                sometimes!("a running implementation was stopped");
                let step = iss.step + 1;
                let total = iss.steps.len().max(1);
                // Back to PlanOk, which is where GoAhead picks up — so resuming continues
                // from this step instead of restarting the plan. `step` is deliberately
                // left where it is, and so is every commit already on the branch.
                self.set_state(id, State::PlanOk);
                vec![
                    self.comment(
                        id,
                        &format!("stopped-{step}"),
                        format!(
                            "Stopped at step {step}/{total}. The plan is still approved and \
                             the finished commits are still on `lazyman/{id}`; nothing was \
                             discarded and no pull request was opened.\n\n`lazyman go {id}` \
                             resumes from step {step}."
                        ),
                    ),
                    Effect::Persist,
                ]
            }

            Event::SolveDone { issue: id, head } => {
                if !self.alive(id, State::Solving) {
                    return Vec::new();
                }
                match head {
                    Some(sha) => {
                        let iss = self.issues.get_mut(&id).unwrap();
                        iss.head = Some(sha);
                        // A new commit voids the old verification, whatever produced it —
                        // a chat, a requirements edit, or a retry.
                        iss.verified_head = None;
                        self.set_state(id, State::Verifying);
                        let mut out = self.drive(id);
                        out.push(Effect::Persist);
                        out
                    }
                    None => {
                        self.set_state(id, State::VerifyFailed);
                        vec![
                            self.comment(id, "solve-failed", "lazyman could not produce a change.".into()),
                            Effect::Persist,
                        ]
                    }
                }
            }

            Event::VerifyDone { issue: id, passed, output } => {
                if !self.alive(id, State::Verifying) {
                    return Vec::new();
                }
                if passed {
                    let iss = self.issues.get_mut(&id).unwrap();
                    iss.verified_head = iss.head.clone();
                    iss.verified_once = true;

                    // This is the loop, and it used to hang off PrOpened: a step's PR
                    // opening was what started the next step. With one pull request there
                    // is nothing to advance on, so a passing verification advances instead
                    // — which also means the PR opens exactly once, on a branch where
                    // every step passed.
                    if !iss.last_step() {
                        sometimes!("a mid-plan step verified and the next one started");
                        let n = iss.step + 1;
                        let total = iss.steps.len();
                        let done = iss.steps[iss.step].title.clone();
                        iss.step += 1;
                        // The commit stays on the branch; the *verification* does not
                        // carry to the next step's commit (I2).
                        iss.verified_head = None;
                        self.set_state(id, State::Solving);
                        let mut out = vec![self.comment(
                            id,
                            &format!("step-{n}"),
                            format!(
                                "Step {n}/{total} verified and committed on `lazyman/{id}`: \
                                 {done}\n\nStarting step {}/{total}. One pull request opens \
                                 once all {total} have passed.",
                                n + 1
                            ),
                        )];
                        out.extend(self.drive(id));
                        out.push(Effect::Persist);
                        return out;
                    }

                    // Last step (or an EASY issue, which has none). Still Verifying;
                    // drive() now emits OpenPr for this exact commit.
                    let mut out = self.drive(id);
                    out.push(Effect::Persist);
                    out
                } else {
                    sometimes!("verify failed, no PR opened");
                    self.set_state(id, State::VerifyFailed);
                    vec![
                        self.comment(id, "verify-failed", format!("Verification failed:\n\n{output}")),
                        Effect::Persist,
                    ]
                }
            }

            Event::PrOpened { issue: id, pr } => {
                let Some(iss) = self.issues.get(&id) else { return Vec::new() };
                if iss.state == State::Quarantined {
                    return Vec::new();
                }
                if iss.head.is_none() {
                    return Vec::new();
                }
                // I1: at most one PR per issue. Re-delivery of the same id is fine; a
                // different one means we opened two, which is the bug this guards.
                if let Some(existing) = iss.pr {
                    assert_eq!(existing, pr, "I1: second PR {pr} opened for issue {id}");
                    return Vec::new();
                }
                // I2, durable form. Deliberately NOT `verified_head`: this event can
                // arrive after a requirements edit has already invalidated the live flag,
                // and the PR was still legitimately earned when it was opened.
                assert!(iss.verified_once, "I2: PR opened for issue {id} that never passed verification");

                // Being in Verifying is not enough: this event can be a redelivery from
                // an earlier round, arriving after a re-solve has already put a NEW,
                // unverified commit on the branch. Declaring the PR open there would mean
                // an open PR whose code never passed a check.
                let verified_now = iss.verified_head.is_some() && iss.verified_head == iss.head;
                let settled = iss.state == State::Verifying && verified_now;

                // Record the number even when the event is stale — losing track of a PR
                // that exists at the forge is how a second one gets opened.
                let iss = self.issues.get_mut(&id).unwrap();
                iss.pr = Some(pr);
                if !settled {
                    return vec![Effect::Persist];
                }

                // Nothing to advance: the steps were advanced by their own verifications,
                // and this PR is the one and only, opened after the last of them passed.
                if iss.stepped() {
                    assert!(
                        iss.last_step(),
                        "a pull request opened for issue {id} at step {} of {} — the PR \
                         must not open until every step has passed",
                        iss.step + 1,
                        iss.steps.len()
                    );
                }
                self.set_state(id, State::PrOpen);
                vec![Effect::Persist]
            }

            Event::SpecEdited { issue: id, version } => {
                let Some(iss) = self.issues.get(&id) else { return Vec::new() };
                if iss.state == State::Quarantined {
                    return Vec::new();
                }
                // I8: spec versions only move forward. A stale editor is rejected, not
                // silently applied — that is the lost-update bug.
                if version <= iss.spec_version {
                    return Vec::new();
                }
                let prev = iss.state;
                let expect_head = iss.head.clone();
                let branch = iss.branch();
                let iss = self.issues.get_mut(&id).unwrap();
                iss.spec_version = version;
                iss.verified_head = None; // I2: new requirements, old pass is void.

                match prev {
                    // Queue rather than cancel: the in-flight solve finishes, then Tick
                    // re-drives against the new spec. Simpler than racing a subprocess.
                    State::Solving => {
                        sometimes!("requirements edited while solving");
                        vec![Effect::Persist]
                    }
                    // Re-plan an open PR. The branch is rewound first — and Push carries
                    // expect_head so I5 refuses if a developer has pushed there since.
                    State::PrOpen => {
                        self.set_state(id, State::Solving);
                        let mut out = vec![Effect::Push { issue: id, branch, expect_head }];
                        out.extend(self.drive(id));
                        out.push(Effect::Persist);
                        out
                    }
                    // The plan was approved against requirements that have now changed,
                    // so the approval no longer means anything.
                    State::PlanOk => {
                        self.issues.get_mut(&id).unwrap().plan_approved = false;
                        self.set_state(id, State::AwaitingPlan);
                        vec![
                            self.comment(
                                id,
                                "plan-stale",
                                "The requirements changed after this plan was approved.                                  Reply with an updated plan before starting."
                                    .into(),
                            ),
                            Effect::Persist,
                        ]
                    }
                    // The edit landed mid-verification or after a failure: redo the work.
                    State::Verifying | State::VerifyFailed => {
                        self.set_state(id, State::Solving);
                        let mut out = self.drive(id);
                        out.push(Effect::Persist);
                        out
                    }
                    _ => vec![Effect::Persist],
                }
            }

            Event::OpFailed { issue: id, what } => {
                // Only a failure of something still in flight counts. A late failure for
                // an operation the world has already moved past is noise — counting it
                // would quarantine healthy issues for errors that no longer apply.
                if self.issues.get(&id).map(|i| i.state.is_inflight()) != Some(true) {
                    return Vec::new();
                }
                self.fail(id, &what)
            }
        }
    }

    /// True when the issue exists, is in the expected state, and is not quarantined.
    /// Guards every late-arriving event: after a crash or a retry the world may have
    /// moved on, and applying a stale result is how states get corrupted.
    fn alive(&self, id: IssueId, expect: State) -> bool {
        self.issues.get(&id).map(|i| i.state) == Some(expect)
    }
}
