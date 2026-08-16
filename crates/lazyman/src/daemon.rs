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

const TRIAGE_PROMPT: &str = include_str!("../prompts/triage.md");

pub struct Ctx {
    pub world: Mutex<World>,
    pub forge: Forge,
    pub store: Store,
    pub git: Git,
    pub model: Model,
    pub tx: mpsc::UnboundedSender<Event>,
    pub log: Mutex<Vec<String>>,
    /// Non-lazyman comment count per issue, last time we looked.
    ///
    /// Without it `check_client_replies` re-fires on every single poll for as long as
    /// any human comment exists, spinning an issue through triage forever. Shell-side
    /// dedup, same category as the idempotency marker scan in `Forge::comment`.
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
            tokio::spawn(perform(ctx.clone(), e));
        }
    }
}

/// Re-drive the effects `World::recover` produced after a restart.
pub async fn replay(ctx: Arc<Ctx>, effects: Vec<Effect>) {
    for e in effects {
        ctx.say(format!("re-driving {e:?}")).await;
        tokio::spawn(perform(ctx.clone(), e));
    }
}

async fn perform(ctx: Arc<Ctx>, e: Effect) {
    match e {
        Effect::Persist => {
            let snap = ctx.world.lock().await.clone();
            // The one blocking call in the program.
            if let Err(err) = tokio::task::spawn_blocking(move || ctx.store.save(&snap)).await {
                eprintln!("persist task failed: {err}");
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
            let body = format!("Closes #{issue}\n\nOpened by lazyman.");
            match ctx.forge.open_pr(&head, &base, &title, &body).await {
                Ok(pr) => {
                    ctx.say(format!("#{issue} -> PR #{pr}")).await;
                    let _ = ctx.tx.send(Event::PrOpened { issue, pr });
                }
                Err(err) => {
                    ctx.say(format!("#{issue} open_pr failed: {err}")).await;
                    let _ = ctx.tx.send(Event::OpFailed { issue, what: err.to_string() });
                }
            }
        }

        // Phase 2. Reachable now that triage can return EASY, so it reports honestly
        // rather than stalling: three of these quarantine the issue and it shows up red
        // on the dashboard instead of sitting in Solving forever.
        Effect::Solve(id) | Effect::Verify(id) => {
            let _ = ctx.tx.send(Event::OpFailed { issue: id, what: "solve/verify lands in phase 2".into() });
        }
        Effect::Push { issue, .. } => {
            let _ = ctx.tx.send(Event::OpFailed { issue, what: "push lands in phase 2".into() });
        }
    }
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
    let comments = ctx.forge.comments(id).await?;
    let thread: Vec<String> = comments
        .iter()
        .filter(|c| !c.body.contains("<!-- lazyman:idem:"))
        .map(|c| c.body.clone())
        .collect();

    let prompt = TRIAGE_PROMPT
        .replace("{NUMBER}", &id.to_string())
        .replace("{TITLE}", &issue.title)
        .replace("{BODY}", issue.body.as_deref().unwrap_or("(no description given)"))
        .replace(
            "{COMMENTS}",
            if thread.is_empty() { "(none)".into() } else { thread.join("\n\n---\n\n") }.as_str(),
        );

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
        check_client_replies(&ctx).await;
        tokio::time::sleep(every).await;
    }
}

/// An issue parked on UNCLEAR is waiting for a human. Any comment that is not one of
/// ours counts as the answer and sends it back through triage.
async fn check_client_replies(ctx: &Arc<Ctx>) {
    let waiting: Vec<u64> = ctx
        .world
        .lock()
        .await
        .issues
        .values()
        .filter(|i| i.state == State::AwaitingClient)
        .map(|i| i.id)
        .collect();

    for id in waiting {
        match ctx.forge.comments(id).await {
            Ok(cs) => {
                let theirs = cs.iter().filter(|c| !c.body.contains("<!-- lazyman:idem:")).count();
                let mut seen = ctx.seen_replies.lock().await;
                if theirs > *seen.get(&id).unwrap_or(&0) {
                    seen.insert(id, theirs);
                    drop(seen);
                    ctx.say(format!("#{id} client replied")).await;
                    let _ = ctx.tx.send(Event::ClientReplied(id));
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
