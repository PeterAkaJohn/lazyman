//! The pump: turn the outside world into `Event`s, hand them to the core, and perform
//! the `Effect`s it hands back. No decisions live here — see CLAUDE.md rule 1.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lazyman_core::spec::Spec;
use lazyman_core::{Effect, Event, State, World};
use tokio::sync::{Mutex, mpsc};

use crate::R;
use crate::forge::Forge;
use crate::git::Git;
use crate::model::Model;
use crate::store::Store;

/// kv key for the persisted reply counts.
pub const SEEN_KEY: &str = "seen_replies";

const TRIAGE_PROMPT: &str = include_str!("../prompts/triage.md");
const SOLVE_PROMPT: &str = include_str!("../prompts/solve.md");
const GRADE_PROMPT: &str = include_str!("../prompts/grade.md");

/// A single verify command that has not finished by now is not going to.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub struct Ctx {
    pub world: Mutex<World>,
    pub forge: Forge,
    pub store: Store,
    pub git: Git,
    pub model: Model,
    pub tx: mpsc::UnboundedSender<Event>,
    /// Shared secret for the dashboard's write endpoints. `None` means editing is off —
    /// see `web::may_write`, where the unconfigured default is deliberately the safe one.
    pub dashboard_token: Option<String>,
    pub log: Mutex<Vec<String>>,
    /// Non-lazyman comment count per issue, last time we looked. **Persisted.**
    ///
    /// Without it `check_replies` re-fires on every single poll for as long as any human
    /// comment exists, spinning an issue through triage forever. Shell-side dedup, same
    /// category as the idempotency marker scan in `Forge::comment`.
    ///
    /// It has to survive a restart too: in memory alone, every parked issue re-fires
    /// once on boot — a paid Claude session each, and a re-grade of a plan whose
    /// feedback already said "reply with an updated plan".
    pub seen_replies: Mutex<BTreeMap<u64, usize>>,
    /// Held for the whole of any repo-using operation (triage, and later solve/verify).
    ///
    /// There is ONE clone, and three triages spawned in parallel raced on `git clone`
    /// and on each other's `index.lock`. Model work is also minutes long and token-priced,
    /// so running several at once is not obviously desirable anyway. Comments and PRs
    /// deliberately stay outside this lock — a two-minute triage must not block them.
    ///
    /// ponytail: single shared clone behind a global lock, so repo work is serialised.
    /// Upgrade path is one git worktree per issue if throughput ever matters.
    pub workspace: Mutex<()>,
    /// Live "what is the model doing right now", per issue, for the dashboard.
    ///
    /// std Mutex, not tokio: it is written from a sync callback inside the stream
    /// parser, which cannot await. Held for a push and released immediately.
    pub activity: std::sync::Mutex<BTreeMap<u64, Vec<String>>>,
    /// Model-session effects this process is performing right now, as `(kind, issue)`.
    ///
    /// The core re-drives an in-flight state after STUCK_MS because it cannot tell a lost
    /// response from a slow one. That is right, and for a solve it is also expensive: a
    /// step of a multi-step plan routinely runs longer than ten minutes, so the re-drive
    /// queues a second full session behind the workspace lock and redoes the work when the
    /// first one finishes. A 7-step plan pays for every step twice.
    ///
    /// It doubles as the handle `lazyman stop` needs, which is why the value is an
    /// `AbortHandle` rather than a bare marker.
    ///
    /// Deliberately **not** persisted, unlike `seen_replies`: the whole point is "a task
    /// is alive in *this* process". After a crash there is no task, the set is empty, and
    /// recovery re-drives exactly as it should. Persisting it would suppress the one
    /// re-drive that matters.
    pub inflight: Inflight,
}

/// Running model sessions, by `(kind, issue)`. The handle aborts the task, and because the
/// `claude` child is spawned `kill_on_drop`, aborting kills the session with it.
///
/// `None` is a reservation: the slot is taken but the task has not been spawned yet. It
/// exists so the check and the claim happen under one lock — without it two effects for
/// the same issue could both find the slot free.
pub type Inflight =
    Arc<std::sync::Mutex<BTreeMap<(&'static str, u64), Option<tokio::task::AbortHandle>>>>;

/// Which effects run a model session, and so are worth deduplicating and stoppable.
/// `PostComment`, `OpenPr`, `Push` and `Persist` are short, idempotent and cheap.
fn session_kind(e: &Effect) -> Option<&'static str> {
    match e {
        Effect::Triage(_) => Some("triage"),
        Effect::Solve { .. } => Some("solve"),
        Effect::Verify { .. } => Some("verify"),
        Effect::Grade(_) => Some("grade"),
        _ => None,
    }
}

/// Frees the slot however the task ends — including on panic, which tokio catches and
/// which a bare remove-after-await would therefore skip, wedging the issue until restart.
struct Slot(Inflight, (&'static str, u64));

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

/// Perform an effect, skipping model sessions this process is already running.
///
/// The dedup is here rather than inside `perform` because this is where an `AbortHandle`
/// exists, and `lazyman stop` needs one. It also avoids spawning a task only to discard it.
pub fn spawn_effect(ctx: Arc<Ctx>, e: Effect) {
    let Some(kind) = session_kind(&e) else {
        tokio::spawn(perform(ctx, e));
        return;
    };
    let key = (kind, e.issue());

    // Reserve under the lock, so a concurrent re-drive cannot also find the slot free.
    {
        let mut inflight = ctx.inflight.lock().unwrap();
        if inflight.contains_key(&key) {
            let c = ctx.clone();
            tokio::spawn(async move {
                c.say(format!("#{} {kind} already running, ignoring re-drive", key.1)).await
            });
            return;
        }
        inflight.insert(key, None);
    }

    let c = ctx.clone();
    let task = tokio::spawn(async move {
        let _slot = Slot(c.inflight.clone(), key);
        perform(c, e).await;
    });
    // Upgrade the reservation to something stoppable. Absent means the task already
    // finished and dropped its `Slot`, so there is nothing left to stop.
    let mut inflight = ctx.inflight.lock().unwrap();
    if let Some(slot) = inflight.get_mut(&key) {
        *slot = Some(task.abort_handle());
    }
}

/// Kill the model session running for `issue`, if any. Returns what was stopped.
pub fn abort_sessions(ctx: &Arc<Ctx>, issue: u64) -> Vec<&'static str> {
    let mut inflight = ctx.inflight.lock().unwrap();
    let keys: Vec<_> = inflight.keys().copied().filter(|(_, id)| *id == issue).collect();
    let mut killed = Vec::new();
    for key in keys {
        // The aborted task never runs its `Slot` drop, so remove the entry here.
        if let Some(Some(handle)) = inflight.remove(&key) {
            handle.abort();
            killed.push(key.0);
        }
    }
    killed
}

#[cfg(test)]
mod inflight_tests {
    use super::*;

    fn key(kind: &'static str, id: u64) -> (&'static str, u64) {
        (kind, id)
    }

    #[test]
    fn a_reserved_slot_blocks_a_second_claim_and_drop_frees_it() {
        let inflight: Inflight = Default::default();

        inflight.lock().unwrap().insert(key("solve", 9), None);
        assert!(
            inflight.lock().unwrap().contains_key(&key("solve", 9)),
            "STUCK_MS re-drive must find the slot taken"
        );
        // Different issue, and a different session on the same issue, are independent.
        assert!(!inflight.lock().unwrap().contains_key(&key("solve", 10)));
        assert!(!inflight.lock().unwrap().contains_key(&key("verify", 9)));

        let slot = Slot(inflight.clone(), key("solve", 9));
        drop(slot);
        assert!(inflight.lock().unwrap().is_empty(), "drop must free the slot");
    }

    #[test]
    fn a_panicking_effect_still_frees_its_slot() {
        let inflight: Inflight = Default::default();
        inflight.lock().unwrap().insert(key("solve", 9), None);
        let i = inflight.clone();
        let _ = std::panic::catch_unwind(move || {
            let _slot = Slot(i, key("solve", 9));
            panic!("solve blew up");
        });
        assert!(inflight.lock().unwrap().is_empty(), "panic leaked the slot");
    }

    #[test]
    fn only_session_effects_are_tracked() {
        assert_eq!(session_kind(&Effect::Triage(1)), Some("triage"));
        assert_eq!(session_kind(&Effect::Grade(1)), Some("grade"));
        assert_eq!(
            session_kind(&Effect::Solve { issue: 1, branch: "b".into(), expect_head: None }),
            Some("solve")
        );
        assert_eq!(session_kind(&Effect::Verify { issue: 1, branch: "b".into() }), Some("verify"));
        // Cheap and idempotent: deduplicating these would break re-delivery, which is
        // how rule 4 recovers from a crash between acting and recording.
        assert_eq!(session_kind(&Effect::Persist), None);
        assert_eq!(
            session_kind(&Effect::Push { issue: 1, branch: "b".into(), expect_head: None }),
            None
        );
    }
}

impl Ctx {
    pub async fn say(&self, msg: impl Into<String>) {
        let msg = msg.into();
        println!("{msg}");
        let mut log = self.log.lock().await;
        log.push(msg);
        // The dashboard shows a tail; unbounded growth is the only real risk here.
        if log.len() > 300 {
            log.drain(..100);
        }
    }

    fn note(&self, issue: u64, line: String) {
        let mut a = self.activity.lock().unwrap();
        let v = a.entry(issue).or_default();
        v.push(line);
        if v.len() > 40 {
            v.drain(..20);
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

/// Single owner of `World`. Every `step()` is serialised through this loop, which is
/// what lets the core stay sync and single-threaded while the shell is not.
pub async fn pump(ctx: Arc<Ctx>, mut rx: mpsc::UnboundedReceiver<Event>) {
    while let Some(ev) = rx.recv().await {
        let effects = ctx.world.lock().await.step(ev);
        for e in effects {
            spawn_effect(ctx.clone(), e);
        }
    }
}

/// Re-drive the effects `World::recover` produced after a restart.
pub async fn replay(ctx: Arc<Ctx>, effects: Vec<Effect>) {
    for e in effects {
        ctx.say(format!("re-driving {e:?}")).await;
        spawn_effect(ctx.clone(), e);
    }
}

async fn perform(ctx: Arc<Ctx>, e: Effect) {
    match e {
        Effect::Persist => {
            let snap = ctx.world.lock().await.clone();
            // The one blocking call in the program.
            //
            // `spawn_blocking(..).await` is Result<R<()>, JoinError> — TWO layers. Only
            // checking the outer one discards the actual save result, so a failing write
            // stops persistence silently and recovery quietly restores stale state. That
            // is the worst possible failure for a daemon whose whole crash-safety story
            // rests on this snapshot, so it is loud.
            let c = ctx.clone();
            match tokio::task::spawn_blocking(move || c.store.save(&snap)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    ctx.say(format!("PERSIST FAILED: {err} — crash recovery is now stale")).await
                }
                Err(err) => ctx.say(format!("PERSIST TASK PANICKED: {err}")).await,
            }
        }

        Effect::Triage(id) => {
            ctx.say(format!("#{id} triage starting")).await;
            ctx.activity.lock().unwrap().insert(id, Vec::new());
            match triage(&ctx, id).await {
                Ok((verdict, message, cost)) => {
                    ctx.say(format!("#{id} triage -> {verdict:?}  (${cost:.2})")).await;
                    let _ = ctx.tx.send(Event::TriageDone { issue: id, verdict, message });
                }
                Err(err) => {
                    ctx.say(format!("#{id} triage failed: {err}")).await;
                    let _ = ctx.tx.send(Event::OpFailed { issue: id, what: err.to_string() });
                }
            }
        }

        Effect::PostComment { issue, body, idem } => {
            match ctx.forge.comment(issue, &body, &idem).await {
                Ok(()) => ctx.say(format!("#{issue} commented [{idem}]")).await,
                Err(err) => {
                    ctx.say(format!("#{issue} comment failed: {err}")).await;
                    let _ = ctx.tx.send(Event::OpFailed { issue, what: err.to_string() });
                }
            }
        }

        Effect::OpenPr { issue, head, base, title } => {
            let body = pr_body(&ctx, issue);
            let branch = head.clone();
            match ctx.forge.open_pr(&head, &base, &title, &body).await {
                Ok(pr) => {
                    // Always refresh the body, because `open_pr` returns an existing PR
                    // unchanged. After a re-plan the criteria have moved, and a reviewer
                    // reading the old ones is worse than one reading none.
                    if let Err(err) = ctx.forge.update_pr(pr, &body).await {
                        ctx.say(format!("#{issue} PR #{pr} body not updated: {err}")).await;
                    }
                    ctx.say(format!("#{issue} {branch} -> PR #{pr} (base {base})")).await;
                    let _ = ctx.tx.send(Event::PrOpened { issue, pr });
                }
                Err(err) => {
                    ctx.say(format!("#{issue} open_pr failed: {err}")).await;
                    let _ = ctx.tx.send(Event::OpFailed { issue, what: err.to_string() });
                }
            }
        }

        Effect::Solve { issue: id, branch, expect_head } => {
            ctx.say(format!("#{id} solve starting on {branch}")).await;
            ctx.activity.lock().unwrap().insert(id, Vec::new());
            match solve(&ctx, id, &branch, expect_head.as_deref()).await {
                Ok((head, cost)) => {
                    match &head {
                        Some(sha) => {
                            ctx.say(format!("#{id} solved -> {}  (${cost:.2})", &sha[..8.min(sha.len())])).await
                        }
                        None => ctx.say(format!("#{id} solve produced no change  (${cost:.2})")).await,
                    }
                    let _ = ctx.tx.send(Event::SolveDone { issue: id, head });
                }
                Err(err) => {
                    ctx.say(format!("#{id} solve failed: {err}")).await;
                    let _ = ctx.tx.send(Event::OpFailed { issue: id, what: err.to_string() });
                }
            }
        }

        Effect::Grade(id) => {
            ctx.say(format!("#{id} grading plan")).await;
            ctx.activity.lock().unwrap().insert(id, Vec::new());
            match grade(&ctx, id).await {
                Ok((passed, message, steps, cost)) => {
                    ctx.say(format!(
                        "#{id} plan {}{}  (${cost:.2})",
                        if passed { "APPROVED" } else { "needs revision" },
                        if passed && steps.len() > 1 {
                            format!(" — {} steps", steps.len())
                        } else {
                            String::new()
                        }
                    ))
                    .await;
                    let _ = ctx.tx.send(Event::GradeDone { issue: id, passed, message, steps });
                }
                Err(err) => {
                    ctx.say(format!("#{id} grading failed: {err}")).await;
                    let _ = ctx.tx.send(Event::OpFailed { issue: id, what: err.to_string() });
                }
            }
        }

        Effect::Verify { issue: id, branch } => {
            ctx.say(format!("#{id} verifying {branch}")).await;
            match verify(&ctx, id, &branch).await {
                Ok((passed, output)) => {
                    ctx.say(format!("#{id} verify {}", if passed { "passed" } else { "FAILED" })).await;
                    let _ = ctx.tx.send(Event::VerifyDone { issue: id, passed, output });
                }
                Err(err) => {
                    ctx.say(format!("#{id} verify errored: {err}")).await;
                    let _ = ctx.tx.send(Event::OpFailed { issue: id, what: err.to_string() });
                }
            }
        }

        // Rewind an open PR's branch before re-planning it.
        Effect::Push { issue, branch, expect_head } => {
            let _hold = ctx.workspace.lock().await;
            let r = async {
                ctx.git.refresh().await?;
                ctx.git.checkout_branch(&branch).await?;
                ctx.git.push(&branch, expect_head.as_deref()).await
            }
            .await;
            if let Err(err) = r {
                ctx.say(format!("#{issue} push refused: {err}")).await;
                let _ = ctx.tx.send(Event::OpFailed { issue, what: err.to_string() });
            }
        }
    }
}

/// Branch, let the model make the change, commit, push. Returns the new commit, or
/// `None` if the model changed nothing — an empty diff is a failed solve, not an empty PR.
async fn solve(
    ctx: &Arc<Ctx>,
    id: u64,
    branch: &str,
    expect_head: Option<&str>,
) -> R<(Option<String>, f64)> {
    let _hold = ctx.workspace.lock().await;
    ctx.git.refresh().await?;

    let spec_md = ctx
        .store
        .get(&format!("spec:{id}"))?
        .ok_or("no spec on file — triage has to run before solve")?;

    ctx.git.checkout_branch(branch).await?;

    // The spec goes into the branch so it lands in the PR diff, where a reviewer can
    // check the code against the contract it was written to.
    let dir = ctx.git.dir().join(".lazyman");
    tokio::fs::create_dir_all(&dir).await?;
    tokio::fs::write(dir.join(format!("{id}.md")), &spec_md).await?;

    let issue = ctx.forge.issue(id).await?;
    // Which step of which plan, if this is a multi-step implementation. The step's own
    // brief matters more than the whole plan here: the diff has to be reviewable alone.
    let (plan, step_brief, subject) = {
        let w = ctx.world.lock().await;
        let iss = &w.issues[&id];
        let plan = if iss.plan_approved {
            ctx.store.get(&format!("plan:{id}"))?.unwrap_or_default()
        } else {
            String::new()
        };
        let subject = iss
            .steps
            .get(iss.step)
            .map(|st| format!("#{id} step {}/{}: {}", iss.step + 1, iss.steps.len(), st.title))
            .unwrap_or_else(|| format!("#{id}: {}", iss.title));
        let brief = if iss.stepped() {
            let list: Vec<String> = iss
                .steps
                .iter()
                .enumerate()
                .map(|(n, st)| {
                    let mark = match n.cmp(&iss.step) {
                        std::cmp::Ordering::Less => "done",
                        std::cmp::Ordering::Equal => "THIS STEP",
                        std::cmp::Ordering::Greater => "later",
                    };
                    format!("{}. [{mark}] {}", n + 1, st.title)
                })
                .collect();
            format!(
                "This is step {} of {} in an approved plan. Implement ONLY this step.\n\n{}\n\n\
                 Steps marked `done` are already committed on this branch — build on them, do \
                 not redo them. Steps marked `later` are not yours: leaving a seam for them is \
                 correct, doing them early is not. Your step must leave the tree green by \
                 itself, because it is verified on its own before the next step starts.",
                iss.step + 1,
                iss.steps.len(),
                list.join("\n")
            )
        } else {
            "This issue is implemented as a single change.".to_string()
        };
        (plan, brief, subject)
    };

    let prompt = SOLVE_PROMPT
        .replace("{FEEDBACK}", &feedback(ctx, id))
        .replace("{PLAN}", if plan.is_empty() { "(none — this was not a planned issue)" } else { &plan })
        .replace("{STEP}", &step_brief)
        .replace("{SPEC}", &spec_md)
        .replace("{NUMBER}", &id.to_string())
        .replace("{TITLE}", &issue.title)
        .replace("{BODY}", issue.body.as_deref().unwrap_or("(no description given)"))
        .replace("{COMMENTS}", &client_thread(ctx, id).await?);

    let ctx2 = ctx.clone();
    let mut note = move |line: String| ctx2.note(id, line);
    let session = ctx.model.run(ctx.git.dir(), &format!("solve-{id}"), &prompt, &mut note).await?;
    if !session.ok {
        return Err(format!("model session ended in error after {} turns", session.turns).into());
    }

    if !ctx.git.is_dirty().await? {
        return Ok((None, session.cost_usd));
    }
    // One commit per step, subject-lined with the step, so `git log --oneline` on the
    // branch reads back as the approved plan.
    let sha = ctx.git.commit_all(&subject).await?;
    ctx.git.push(branch, expect_head).await?;

    // The PR is opened later, by a separate effect, so the body has to outlive this step.
    ctx.store.put(&format!("pr:{id}"), session.text.trim())?;
    Ok((Some(sha), session.cost_usd))
}

/// Judge a developer's plan against the code. Reads only — this never writes anything,
/// and an approved plan does **not** hand the work to the machine (I12). HARD issues
/// belong to a person; lazyman's job here is the gate, not the work.
async fn grade(ctx: &Arc<Ctx>, id: u64) -> R<(bool, String, Vec<String>, f64)> {
    let _hold = ctx.workspace.lock().await;
    ctx.git.refresh().await?;

    let spec_md = ctx.store.get(&format!("spec:{id}"))?.ok_or("no spec on file")?;
    let issue = ctx.forge.issue(id).await?;
    let plan = client_thread(ctx, id).await?;
    // Kept for the implementation step: the plan is the mandate, and re-deriving it from
    // comments at solve time would pick up the grader's own feedback as well.
    ctx.store.put(&format!("plan:{id}"), &plan)?;

    let prompt = GRADE_PROMPT
        .replace("{SPEC}", &spec_md)
        .replace("{NUMBER}", &id.to_string())
        .replace("{TITLE}", &issue.title)
        .replace("{BODY}", issue.body.as_deref().unwrap_or("(no description given)"))
        .replace("{PLAN}", &plan);

    let ctx2 = ctx.clone();
    let mut note = move |line: String| ctx2.note(id, line);
    let session = ctx.model.run(ctx.git.dir(), &format!("grade-{id}"), &prompt, &mut note).await?;
    if !session.ok {
        return Err(format!("model session ended in error after {} turns", session.turns).into());
    }

    let (passed, message) = parse_verdict(&session.text)?;
    let steps = parse_steps(&message);
    Ok((passed, message, steps, session.cost_usd))
}

/// Pull the `steps` fenced block out of an approved plan's feedback.
///
/// Absent or empty is fine and means "one indivisible change" — the issue implements on a
/// one commit rather than several. Only a plan the grader actually broke into steps gets
/// step-by-step treatment, which keeps a two-line plan from becoming a ceremony.
fn parse_steps(message: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in message.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            if inside {
                break;
            }
            inside = t.trim_start_matches('`').trim() == "steps";
            continue;
        }
        if !inside || t.is_empty() {
            continue;
        }
        // "1. title", "1) title", "- title"
        let title = t
            .split_once(". ")
            .filter(|(n, _)| n.chars().all(|c| c.is_ascii_digit()))
            .or_else(|| t.split_once(") ").filter(|(n, _)| n.chars().all(|c| c.is_ascii_digit())))
            .map(|(_, rest)| rest)
            .or_else(|| t.strip_prefix("- "))
            .unwrap_or(t);
        out.push(title.trim().to_string());
    }
    out
}

/// Split `VERDICT: PASS|REVISE` off the front of the grader's reply.
///
/// A verdict line, not a spec file: grading produces a judgement, not an artifact, so
/// there is nothing to keep and nothing for the two to disagree about.
fn parse_verdict(text: &str) -> R<(bool, String)> {
    let text = text.trim();
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    // Strip markdown from both ends: models bold and head their verdicts, and a
    // `**VERDICT: PASS**` that fails to parse would fail the grading, then quarantine
    // the issue after three tries — a spurious block on a plan that was approved.
    let passed = match first.trim().trim_matches(['*', '#', ' ']).to_ascii_uppercase().as_str() {
        "VERDICT: PASS" => true,
        "VERDICT: REVISE" => false,
        other => return Err(format!("grader did not open with a verdict line, got {other:?}").into()),
    };
    let message = rest.trim();
    if message.is_empty() {
        return Err("grader produced a verdict but no message for the developer".into());
    }
    Ok((passed, message.to_string()))
}


/// Run the spec's `## Verify` commands against what was actually pushed.
///
/// I2 lives on the other side of this: a false here means no pull request is opened at
/// all, so this is the only thing standing between a broken change and a review queue.
async fn verify(ctx: &Arc<Ctx>, id: u64, branch: &str) -> R<(bool, String)> {
    let _hold = ctx.workspace.lock().await;

    let spec_md = ctx.store.get(&format!("spec:{id}"))?.ok_or("no spec on file")?;
    let spec = Spec::parse(&spec_md);

    // Not the working tree: after a restart, what is checked out and what was pushed
    // are not the same thing, and only the pushed commit is what a reviewer would see.
    ctx.git.checkout_remote(branch).await?;

    if spec.verify.is_empty() {
        // A spec with nothing runnable can still be legitimate — a docs change has no
        // test. It passes only if a human has steps to follow, and the PR says loudly
        // that nothing was checked automatically.
        return Ok(if spec.manual.is_empty() {
            (false, "The spec has no Verify commands and no manual steps, so there is no \
                     way to show this works. Add one before this can be opened.".into())
        } else {
            (true, "NOT AUTOMATICALLY VERIFIED — the spec has no runnable checks. \
                    Follow the manual steps before merging.".into())
        });
    }

    // ONE script, not a command per line. The block is shell — comments, `\`
    // continuations, `if`, loops — and splitting it severs continuations, which failed a
    // check for a reason unrelated to the change.
    //
    // `set -e` so any failing line fails the run; `set -x` so the log shows a reviewer
    // exactly which line stopped it.
    let script = format!("set -ex\n{}", spec.verify.join("\n"));
    ctx.note(id, format!("verify: {} line(s)", spec.verify.len()));

    let (ok, out) = run_check(ctx.git.dir(), &script).await;
    if ok {
        return Ok((true, tail(&out, 2000)));
    }
    // Lead with the line it died on. A failing `cargo` run buries the actual error under
    // thousands of characters of download and compile chatter, and the whole value of
    // this comment is that a human can see what broke without scrolling.
    let last = out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("(no output)");
    Ok((false, format!("{last}\n\n<details><summary>full output</summary>\n\n```\n{}\n```\n</details>", tail(&out, 4000))))
}

/// Run one spec command in the clone.
///
/// ponytail: this executes shell commands written by the model. Acceptable only because
/// of where it runs — a disposable container, on a throwaway clone — and because the
/// commands land in the PR diff for a human to read. Do not run this outside a sandbox.
async fn run_check(dir: &std::path::Path, command: &str) -> (bool, String) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(dir)
        // Dropping the future on timeout must actually kill the child, or a hung test
        // leaks a process into the container for the lifetime of the daemon.
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    match tokio::time::timeout(CHECK_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.success(), text)
        }
        Ok(Err(e)) => (false, format!("could not run: {e}")),
        Err(_) => (false, format!("timed out after {}s", CHECK_TIMEOUT.as_secs())),
    }
}

fn tail(s: &str, n: usize) -> String {
    match s.char_indices().nth_back(n) {
        Some((i, _)) => format!("…\n{}", &s[i..]),
        None => s.to_string(),
    }
}

/// What the reviewer sees. The model's own notes, then the contract it was held to.
///
/// The criteria are repeated here as unticked boxes on purpose: the spec in the diff is
/// what triage agreed, and this is where a human signs it off. Phase 3 makes the boxes
/// a required check.
fn pr_body(ctx: &Arc<Ctx>, issue: u64) -> String {
    let notes = ctx
        .store
        .get(&format!("pr:{issue}"))
        .ok()
        .flatten()
        .unwrap_or_else(|| "_(no notes recorded)_".into());

    let mut body = format!("{notes}\n\n---\n\nCloses #{issue}\n");

    if let Ok(Some(md)) = ctx.store.get(&format!("spec:{issue}")) {
        let spec = Spec::parse(&md);
        if !spec.criteria.is_empty() {
            body.push_str("\n### Done when\n\n");
            for (_, text) in &spec.criteria {
                // Always unticked: verification proved the commands pass, not that a
                // human agrees the criterion is met.
                body.push_str(&format!("- [ ] {text}\n"));
            }
        }
        if !spec.manual.is_empty() {
            body.push_str("\n### Check by hand\n\n");
            for (i, m) in spec.manual.iter().enumerate() {
                body.push_str(&format!("{}. {m}\n", i + 1));
            }
        }
    }
    body.push_str(&format!("\nSpec: `.lazyman/{issue}.md` in this diff. Opened by lazyman, which never merges.\n"));
    body
}

/// Everything a developer has said through `lazyman chat`, oldest first.
///
/// Kept and replayed rather than resumed as a Claude session: sessions live in the
/// container's config dir and expire, while this survives a restart and applies to every
/// future solve. A developer should not have to make the same point twice.
pub fn feedback(ctx: &Arc<Ctx>, id: u64) -> String {
    let raw = ctx.store.get(&format!("chat:{id}")).ok().flatten().unwrap_or_default();
    let msgs: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
    if msgs.is_empty() {
        return "(nothing yet)".into();
    }
    msgs.iter()
        .enumerate()
        .map(|(i, m)| format!("{}. {m}", i + 1))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Append one message. Append-only: earlier feedback still applies.
pub fn push_feedback(ctx: &Arc<Ctx>, id: u64, message: &str) -> R<usize> {
    let key = format!("chat:{id}");
    let raw = ctx.store.get(&key)?.unwrap_or_default();
    let mut msgs: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
    msgs.push(message.trim().to_string());
    ctx.store.put(&key, &serde_json::to_string(&msgs)?)?;
    Ok(msgs.len())
}

/// Comments on the issue that are not lazyman's own.
async fn client_thread(ctx: &Arc<Ctx>, id: u64) -> R<String> {
    let comments = ctx.forge.comments(id).await?;
    let thread: Vec<String> = comments
        .iter()
        .filter(|c| !c.body.contains("<!-- lazyman:"))
        .map(|c| c.body.clone())
        .collect();
    Ok(if thread.is_empty() { "(none)".into() } else { thread.join("\n\n---\n\n") })
}

/// Read the repo, judge the issue, and produce the comment to post.
///
/// The spec file is the structured output: the model writes `.lazyman/{n}.md` and we
/// parse the verdict back out of it with the same parser CI uses. That beats asking for
/// JSON — the artifact we need to keep and the machine-readable answer are one thing,
/// so they cannot disagree.
pub async fn triage(ctx: &Arc<Ctx>, id: u64) -> R<(lazyman_core::Verdict, String, f64)> {
    let _hold = ctx.workspace.lock().await;
    ctx.git.refresh().await?;

    let issue = ctx.forge.issue(id).await?;
    // A `lazyman: start in <path>` line on the issue is a hint about where to look, not a
    // constraint on what may change — that is what `## Scope` is for.
    let hint = issue
        .body
        .as_deref()
        .unwrap_or("")
        .lines()
        .filter_map(|l| l.trim().strip_prefix("lazyman: start in "))
        .map(|p| p.trim().trim_matches('`').to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let hint = if hint.is_empty() {
        "(none given — find your own way in)".to_string()
    } else {
        format!("Someone who knows this repo suggests starting in: {hint}")
    };

    let prompt = TRIAGE_PROMPT
        .replace("{HINT}", &hint)
        .replace("{NUMBER}", &id.to_string())
        .replace("{TITLE}", &issue.title)
        .replace("{BODY}", issue.body.as_deref().unwrap_or("(no description given)"))
        .replace("{COMMENTS}", &client_thread(ctx, id).await?);

    let ctx2 = ctx.clone();
    let mut note = move |line: String| ctx2.note(id, line);
    let session = ctx
        .model
        .run(ctx.git.dir(), &format!("triage-{id}"), &prompt, &mut note)
        .await?;

    if !session.ok {
        return Err(format!("model session ended in error after {} turns", session.turns).into());
    }

    let path = ctx.git.dir().join(format!(".lazyman/{id}.md"));
    let raw = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("triage wrote no spec at .lazyman/{id}.md: {e}"))?;
    let spec = Spec::parse(&raw);
    let verdict = spec.verdict.ok_or("spec has no parseable VERDICT line")?;
    // Solve needs this, and the next `refresh()` will `git clean` it out of the clone.
    ctx.store.put(&format!("spec:{id}"), &raw)?;

    let message = session.text.trim();
    if message.is_empty() {
        return Err("model produced no message to post".into());
    }
    Ok((verdict, message.to_string(), session.cost_usd))
}

/// Poll, rather than webhooks: no public ingress needed, and at a few issues a day the
/// difference is invisible. The `Forge` seam is already the right shape if that changes.
pub async fn poll_loop(ctx: Arc<Ctx>, every: Duration) {
    loop {
        let cursor = ctx.world.lock().await.cursor;
        match ctx.forge.issues_since(cursor).await {
            Ok(issues) => {
                for i in issues {
                    let _ = ctx.tx.send(Event::IssueSeen { id: i.number, title: i.title });
                }
            }
            Err(err) => ctx.say(format!("poll failed: {err}")).await,
        }
        check_replies(&ctx).await;
        tokio::time::sleep(every).await;
    }
}

/// An issue parked on UNCLEAR is waiting for the client; one parked on HARD is waiting
/// for a developer's plan. Either way a comment that is not ours is the answer.
async fn check_replies(ctx: &Arc<Ctx>) {
    let waiting: Vec<(u64, State)> = ctx
        .world
        .lock()
        .await
        .issues
        .values()
        .filter(|i| matches!(i.state, State::AwaitingClient | State::AwaitingPlan))
        .map(|i| (i.id, i.state))
        .collect();

    for (id, state) in waiting {
        match ctx.forge.comments(id).await {
            Ok(cs) => {
                let theirs = cs.iter().filter(|c| !c.body.contains("<!-- lazyman:")).count();
                let mut seen = ctx.seen_replies.lock().await;
                if theirs > *seen.get(&id).unwrap_or(&0) {
                    seen.insert(id, theirs);
                    let snapshot = serde_json::to_string(&*seen).unwrap_or_default();
                    drop(seen);
                    if let Err(e) = ctx.store.put(SEEN_KEY, &snapshot) {
                        ctx.say(format!("could not persist reply counts: {e}")).await;
                    }
                    let _ = ctx.tx.send(match state {
                        State::AwaitingPlan => {
                            ctx.say(format!("#{id} plan submitted")).await;
                            Event::PlanSubmitted(id)
                        }
                        _ => {
                            ctx.say(format!("#{id} client replied")).await;
                            Event::ClientReplied(id)
                        }
                    });
                }
            }
            Err(err) => ctx.say(format!("#{id} comment fetch failed: {err}")).await,
        }
    }
}

/// Drives time into the core. Also what un-sticks an operation whose response was lost
/// — see `STUCK_MS`, and the simulator's "stuck in-flight op re-driven after timeout".
pub async fn tick_loop(ctx: Arc<Ctx>, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let _ = ctx.tx.send(Event::Tick(now_ms()));
    }
}

#[cfg(test)]
mod tests {
    use super::parse_verdict;

    #[test]
    fn reads_both_verdicts() {
        // PASS is the branch that opens the gate, and until a grader actually emits one
        // it is untested in production — so it is pinned here rather than hoped for.
        let (ok, msg) = parse_verdict("VERDICT: PASS\n\nLooks right. Watch the migration.").unwrap();
        assert!(ok);
        assert_eq!(msg, "Looks right. Watch the migration.");

        let (ok, msg) = parse_verdict("verdict: revise\n\nStep 3 misses four callers.").unwrap();
        assert!(!ok);
        assert!(msg.starts_with("Step 3"));

        // Models bold and head their verdicts; neither may block a plan.
        assert!(parse_verdict("**VERDICT: PASS**\n\nfine").unwrap().0);
        assert!(parse_verdict("## VERDICT: PASS\n\nfine").unwrap().0);
        assert!(!parse_verdict("**VERDICT: REVISE**\n\nno").unwrap().0);
    }

    #[test]
    fn rejects_a_reply_with_no_verdict_or_no_message() {
        assert!(parse_verdict("I think this plan is fine really").is_err());
        assert!(parse_verdict("VERDICT: PASS").is_err(), "a verdict with no message is not usable");
        assert!(parse_verdict("VERDICT: MAYBE\n\nhmm").is_err());
    }
}
