//! lazyman — the impure shell. Performs Effects, holds no decisions.
//!
//! Phase 1: triage is real. Claude reads the repo and classifies each issue
//! EASY / UNCLEAR / HARD, and UNCLEAR posts the questions that would unblock it.
//! Solve and verify still land in phase 2.
//!
//! ```text
//! lazyman              run the daemon
//! lazyman calibrate 30 triage the last 30 CLOSED issues read-only and print a table
//! ```

use std::env;
use std::sync::Arc;
use std::time::Duration;

use lazyman_core::World;
use tokio::sync::{Mutex, mpsc};

mod daemon;
mod forge;
mod git;
mod model;
mod store;
mod web;

use daemon::Ctx;
use forge::{Forge, Kind};
use git::Git;
use model::Model;
use store::Store;

pub type R<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

#[tokio::main]
async fn main() -> R<()> {
    let kind = match env_or("LAZYMAN_FORGE", "gitea").to_ascii_lowercase().as_str() {
        "github" => Kind::GitHub,
        "gitea" => Kind::Gitea,
        other => return Err(format!("LAZYMAN_FORGE must be github or gitea, got {other:?}").into()),
    };
    let base = env::var("LAZYMAN_BASE_URL").unwrap_or_else(|_| match kind {
        Kind::GitHub => "https://api.github.com".into(),
        Kind::Gitea => "http://gitea:3000/api/v1".into(),
    });
    let repo = env::var("LAZYMAN_REPO").map_err(|_| "LAZYMAN_REPO is required (owner/name)")?;
    let token = env::var("LAZYMAN_TOKEN").map_err(|_| "LAZYMAN_TOKEN is required")?;
    let clone_url = env::var("LAZYMAN_CLONE_URL")
        .map_err(|_| "LAZYMAN_CLONE_URL is required — triage reads the repo")?;
    let branch = env_or("LAZYMAN_BASE_BRANCH", "main");
    let workdir = env_or("LAZYMAN_WORKDIR", "/data/clone");
    let poll = Duration::from_secs(env_or("LAZYMAN_POLL_SECS", "60").parse()?);
    let db = env_or("LAZYMAN_DB", "lazyman.db");
    let bind = env_or("LAZYMAN_BIND", "0.0.0.0:8080");

    // Recorded transcripts make integration tests deterministic, offline and free.
    let fixtures = env::var("LAZYMAN_FIXTURES").ok().map(std::path::PathBuf::from);
    let model = match env_or("LAZYMAN_MODEL", "claude").as_str() {
        "replay" => Model::Replay {
            dir: fixtures.clone().ok_or("LAZYMAN_MODEL=replay needs LAZYMAN_FIXTURES")?,
        },
        _ => Model::ClaudeCli {
            record_to: fixtures.clone(),
            config_dir: env::var("LAZYMAN_CLAUDE_CONFIG_DIR").ok().map(std::path::PathBuf::from),
        },
    };

    let store = Store::open(&db)?;

    // Restart is the normal path, not the exception. Anything in flight when the process
    // died is re-driven here, and every re-driven effect is idempotent (CLAUDE.md rule 4).
    let (world, pending) = match store.load()? {
        Some(snap) => {
            let (w, effects) = World::recover(snap);
            println!("recovered {} issue(s), re-driving {} effect(s)", w.issues.len(), effects.len());
            (w, effects)
        }
        None => (World::new(), Vec::new()),
    };

    let (tx, rx) = mpsc::unbounded_channel();
    let ctx = Arc::new(Ctx {
        world: Mutex::new(world),
        forge: Forge::new(kind, &base, &repo, &token),
        store,
        git: Git::new(&workdir, &clone_url, &branch),
        model,
        tx: tx.clone(),
        log: Mutex::new(Vec::new()),
        seen_replies: Mutex::new(Default::default()),
        workspace: Mutex::new(()),
        activity: std::sync::Mutex::new(Default::default()),
    });

    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("calibrate") {
        let n = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(30);
        return calibrate(ctx, n).await;
    }

    ctx.say(format!("watching {repo} via {base}")).await;

    tokio::spawn(daemon::pump(ctx.clone(), rx));
    daemon::replay(ctx.clone(), pending).await;
    tokio::spawn(daemon::poll_loop(ctx.clone(), poll));
    tokio::spawn(daemon::tick_loop(ctx.clone(), Duration::from_secs(30)));

    // Nudge time in immediately so a recovered world does not wait a tick to settle.
    let _ = tx.send(lazyman_core::Event::Tick(daemon::now_ms()));

    web::serve(ctx, &bind).await;
    Ok(())
}

/// Does triage actually beat a coin flip on "this looked easy but wasn't"?
///
/// The gate on phase 2, and it is deliberately not automated: nothing here decides
/// whether a verdict was right. It puts each verdict next to what actually happened —
/// how long the issue stayed open, how much discussion it took — and you judge. An
/// EASY that took 40 days and 25 comments is the failure this whole system exists to
/// catch, and if triage cannot spot those, auto-PRs would only industrialise the error.
///
/// Read-only. Nothing is posted to these issues.
async fn calibrate(ctx: Arc<Ctx>, n: usize) -> R<()> {
    let issues = ctx.forge.closed_issues(n).await?;
    println!("calibrating against {} closed issues (read-only)\n", issues.len());
    println!("{:<7} {:<9} {:>5} {:>6}  title", "issue", "verdict", "days", "cmts");
    println!("{}", "-".repeat(78));

    let mut spend = 0.0;
    let (mut easy, mut unclear, mut hard, mut failed) = (0, 0, 0, 0);

    for i in &issues {
        let days = open_days(&i.created_at, i.closed_at.as_deref());
        let (verdict, cost) = match daemon::triage(&ctx, i.number).await {
            Ok((v, _, c)) => (format!("{v:?}").to_uppercase(), c),
            Err(e) => {
                failed += 1;
                (format!("ERR {e}").chars().take(9).collect(), 0.0)
            }
        };
        spend += cost;
        match verdict.as_str() {
            "EASY" => easy += 1,
            "UNCLEAR" => unclear += 1,
            "HARD" => hard += 1,
            _ => {}
        }
        println!(
            "{:<7} {:<9} {:>5} {:>6}  {}",
            i.number,
            verdict,
            days.map(|d| d.to_string()).unwrap_or_else(|| "?".into()),
            i.comments,
            i.title.chars().take(40).collect::<String>()
        );
    }

    println!("\n{easy} easy · {unclear} unclear · {hard} hard · {failed} failed");
    println!("spend ${spend:.2}  (${:.2}/issue)", spend / issues.len().max(1) as f64);
    println!("\nLook for EASY verdicts on issues that took many days or many comments.");
    println!("Those are the misses that matter — everything else is cheap to be wrong about.");
    Ok(())
}

/// Days an issue stayed open. Hand-rolled rather than pulling in a date crate for one
/// subtraction — both forges emit RFC 3339, and we only need the date part.
fn open_days(created: &str, closed: Option<&str>) -> Option<i64> {
    Some(civil_day(closed?)? - civil_day(created)?)
}

fn civil_day(ts: &str) -> Option<i64> {
    let d = ts.get(..10)?;
    let mut it = d.split('-');
    let (y, m, day): (i64, i64, i64) =
        (it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.parse().ok()?);
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[cfg(test)]
mod tests {
    use super::open_days;

    #[test]
    fn counts_days_across_a_month_and_a_leap_year() {
        assert_eq!(open_days("2026-01-30T00:00:00Z", Some("2026-02-02T00:00:00Z")), Some(3));
        assert_eq!(open_days("2024-02-28T00:00:00Z", Some("2024-03-01T00:00:00Z")), Some(2));
        assert_eq!(open_days("2026-01-01T00:00:00Z", None), None);
    }
}
