//! lazyman — the impure shell. Performs Effects, holds no decisions.
//!
//! Phase 1: triage is real. Claude reads the repo and classifies each issue
//! EASY / UNCLEAR / HARD, and UNCLEAR posts the questions that would unblock it.
//! Solve and verify still land in phase 2.
//!
//! ```text
//! lazyman                  run the daemon
//! lazyman calibrate 30     triage the last 30 CLOSED issues read-only, print a table
//! lazyman check 43         CI gate: criteria ticked, and a HARD plan approved
//! lazyman chat 43 "..."    argue with the change; lazyman revises and re-verifies
//! lazyman chat 43 @f.rs ".."   ... with a file attached
//! lazyman go 43            start implementing an approved plan
//! lazyman stop 43           park it again, keeping the plan and the commits
//! lazyman status            the queue, and what needs a human
//! lazyman tui               the same, live, with keys
//! lazyman paths forge       paths in the watched repo, for @-completion
//! lazyman completions zsh   a completion script for the above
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
mod tui;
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
    let args: Vec<String> = env::args().skip(1).collect();

    // `chat` is a thin client: it talks to a running daemon rather than doing any work
    // itself, so it needs a URL and a token and nothing else. That is the whole point —
    // the developer runs it from their laptop; the container does the work.
    if args.first().map(String::as_str) == Some("chat") {
        let issue = args
            .get(1)
            .and_then(|s| s.trim_start_matches('#').parse().ok())
            .ok_or("usage: lazyman chat <issue> \"what you want changed\"")?;
        let (message, attached) = split_attachments(&args[2..]);
        if message.trim().is_empty() {
            return Err("say what you want changed: lazyman chat 43 \"use the existing helper\"".into());
        }
        return chat(issue, &format!("{message}{attached}")).await;
    }

    if args.first().map(String::as_str) == Some("status") {
        return status().await;
    }

    if args.first().map(String::as_str) == Some("tui") {
        return tui::run().await;
    }

    if args.first().map(String::as_str) == Some("paths") {
        return paths(args.get(1).map(String::as_str).unwrap_or("")).await;
    }

    if args.first().map(String::as_str) == Some("completions") {
        return completions(args.get(1).map(String::as_str).unwrap_or(""));
    }

    if args.first().map(String::as_str) == Some("go") {
        let issue = args
            .get(1)
            .and_then(|s| s.trim_start_matches('#').parse().ok())
            .ok_or("usage: lazyman go <issue>")?;
        return go(issue).await;
    }

    if args.first().map(String::as_str) == Some("stop") {
        let issue = args
            .get(1)
            .and_then(|s| s.trim_start_matches('#').parse().ok())
            .ok_or("usage: lazyman stop <issue>")?;
        return stop(issue).await;
    }

    // `check` runs in CI, where none of the daemon's configuration exists. Dispatch it
    // before any of that is required.
    if args.first().map(String::as_str) == Some("check") {
        let issue = args
            .get(1)
            .and_then(|s| s.trim_start_matches('#').parse().ok())
            .ok_or("usage: lazyman check <issue-number>")?;
        return check(issue).await;
    }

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
    let (mut world, pending) = match store.load()? {
        Some(snap) => {
            let (w, effects) = World::recover(snap);
            println!("recovered {} issue(s), re-driving {} effect(s)", w.issues.len(), effects.len());
            (w, effects)
        }
        None => (World::new(), Vec::new()),
    };

    // Configuration injection, not a decision: the deployment's base branch is the
    // truth, and a snapshot written before this field existed defaults to "main".
    world.base_branch = branch.clone();

    let store_seen = store.get(daemon::SEEN_KEY)?;
    let (tx, rx) = mpsc::unbounded_channel();
    let ctx = Arc::new(Ctx {
        world: Mutex::new(world),
        forge: Forge::new(kind, &base, &repo, &token),
        store,
        git: Git::new(&workdir, &clone_url, &branch),
        model,
        tx: tx.clone(),
        dashboard_token: env::var("LAZYMAN_DASHBOARD_TOKEN").ok().filter(|t| !t.is_empty()),
        log: Mutex::new(Vec::new()),
        // Restored, not reset: see `Ctx::seen_replies`.
        seen_replies: Mutex::new(
            store_seen.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default(),
        ),
        workspace: Mutex::new(()),
        activity: std::sync::Mutex::new(Default::default()),
        // Deliberately empty on boot: see `Ctx::inflight`. Nothing is running yet, so
        // recovery must be free to re-drive whatever was in flight when we died.
        inflight: Default::default(),
    });

    if args.first().map(String::as_str) == Some("calibrate") {
        let n = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(30);
        return calibrate(ctx, n).await;
    }

    ctx.say(format!("watching {repo} via {base}, polling every {}s", poll.as_secs())).await;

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

/// Push back on a change, from a terminal.
///
/// The adoption lever for the whole project: a tool that only ever blocks you is a
/// policeman, and people route around policemen. This is the half where you get to
/// argue, and lazyman does the work again with your objection in hand.
async fn chat(issue: u64, message: &str) -> R<()> {
    let (http, base, token, who) = client()?;
    let resp = http
        .post(format!("{base}/api/chat/{issue}"))
        .header("X-Lazyman-Token", &token)
        .header("X-Lazyman-Who", &who)
        .json(&serde_json::json!({ "message": message }))
        .send()
        .await
        .map_err(|e| format!("could not reach lazyman at {base}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("{}: {}", resp.status(), resp.text().await.unwrap_or_default()).into());
    }
    println!("#{issue} · sent as {who}\n");
    follow(&http, &base, issue).await
}

/// Paths in the watched repo matching a query. What a completion script calls.
async fn paths(query: &str) -> R<()> {
    let base = env_or("LAZYMAN_URL", "http://localhost:8080");
    let hits: Vec<String> = reqwest::Client::new()
        .get(format!("{base}/api/paths"))
        .query(&[("q", query)])
        .send()
        .await
        .map_err(|e| format!("could not reach lazyman at {base}: {e}"))?
        .json()
        .await?;
    for h in hits {
        println!("{h}");
    }
    Ok(())
}

/// A completion script for `@path` arguments.
///
/// Printed rather than installed: where completions live differs per shell and per
/// machine, and a tool that writes into someone's dotfiles uninvited is a tool people
/// stop trusting.
fn completions(shell: &str) -> R<()> {
    let script = match shell {
        "bash" => r#"# lazyman completions bash >> ~/.bashrc  (or source it)
_lazyman() {
  local cur=${COMP_WORDS[COMP_CWORD]}
  if [[ $cur == @* ]]; then
    COMPREPLY=($(compgen -P @ -W "$(lazyman paths "${cur#@}" 2>/dev/null)" -- "${cur#@}"))
  else
    COMPREPLY=($(compgen -W "status tui chat go stop check calibrate paths completions" -- "$cur"))
  fi
}
complete -F _lazyman lazyman
"#,
        "zsh" => r#"# lazyman completions zsh > ~/.zfunc/_lazyman  (with ~/.zfunc on $fpath)
#compdef lazyman
_lazyman() {
  if [[ $words[$CURRENT] == @* ]]; then
    local q=${words[$CURRENT]#@}
    compadd -P @ -- ${(f)"$(lazyman paths $q 2>/dev/null)"}
  else
    compadd status tui chat go stop check calibrate paths completions
  fi
}
_lazyman "$@"
"#,
        "fish" => r#"# lazyman completions fish > ~/.config/fish/completions/lazyman.fish
complete -c lazyman -n __fish_use_subcommand -a "status tui chat go stop check calibrate paths completions"
complete -c lazyman -n 'string match -q "@*" -- (commandline -ct)' -f   -a '(printf "@%s
" (lazyman paths (string replace -r "^@" "" -- (commandline -ct)) 2>/dev/null))'
"#,
        other => {
            return Err(format!("no completions for {other:?} — try bash, zsh or fish").into());
        }
    };
    print!("{script}");
    Ok(())
}

/// Pull `@path` arguments out of a chat message and read them in.
///
/// Pointing at a file beats describing it. Read from the local working copy rather than
/// the daemon's clone, because the developer means the file they are looking at.
///
/// A directory sends its listing, not its bytes: a directory of source is easily larger
/// than the useful context, and quietly shipping 400KB is worse than shipping a tree.
fn split_attachments(args: &[String]) -> (String, String) {
    let mut words = Vec::new();
    let mut attached = String::new();

    for arg in args {
        let Some(path) = arg.strip_prefix('@') else {
            words.push(arg.clone());
            continue;
        };
        let p = std::path::Path::new(path);
        if p.is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(p)
                .map(|rd| {
                    rd.filter_map(Result::ok)
                        .map(|e| {
                            let n = e.file_name().to_string_lossy().to_string();
                            if e.path().is_dir() { format!("{n}/") } else { n }
                        })
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            attached.push_str(&format!("\n\n--- {path} (listing) ---\n{}", names.join("\n")));
        } else {
            match std::fs::read_to_string(p) {
                Ok(text) => {
                    const CAP: usize = 20_000;
                    let (body, note) = if text.len() > CAP {
                        // Cut on a char boundary; a byte slice can land mid-UTF-8.
                        let end = text.char_indices().map(|(i, _)| i).take_while(|i| *i <= CAP).last().unwrap_or(0);
                        (&text[..end], "\n… truncated")
                    } else {
                        (text.as_str(), "")
                    };
                    attached.push_str(&format!("\n\n--- {path} ---\n{body}{note}"));
                }
                Err(e) => {
                    // Say so rather than silently dropping it: a developer who thinks they
                    // attached a file and did not will be arguing with the wrong answer.
                    eprintln!("lazyman: could not read {path}: {e}");
                }
            }
        }
    }
    (words.join(" "), attached)
}

/// The queue, and — the part that matters — what is waiting on a person.
///
/// A dashboard you have to remember to open is a dashboard nobody opens. This is the same
/// data in the terminal, ending with the only line most days need.
async fn status() -> R<()> {
    let base = env_or("LAZYMAN_URL", "http://localhost:8080");
    let v: serde_json::Value = reqwest::Client::new()
        .get(format!("{base}/api/state"))
        .send()
        .await
        .map_err(|e| format!("could not reach lazyman at {base}: {e}"))?
        .json()
        .await?;

    let world = &v["world"];
    println!(
        "{} · cursor {}{}\n",
        v["forge"].as_str().unwrap_or("?").to_lowercase(),
        world["cursor"],
        if v["editing"].as_bool() == Some(true) { " · editing on" } else { "" }
    );

    let mut issues: Vec<&serde_json::Value> =
        world["issues"].as_object().map(|m| m.values().collect()).unwrap_or_default();
    if issues.is_empty() {
        println!("  nothing yet");
        return Ok(());
    }
    issues.sort_by_key(|i| i["id"].as_u64().unwrap_or(0));

    let mut waiting: Vec<String> = Vec::new();
    for i in &issues {
        let id = i["id"].as_u64().unwrap_or(0);
        let state = i["state"].as_str().unwrap_or("?");
        let steps = i["steps"].as_array().map(|a| a.len()).unwrap_or(0);

        // A multi-step issue's progress is which step it is on: there is one PR and it
        // does not exist until the last step has passed, so a PR number says nothing
        // until then.
        let pr = if steps > 1 && i["pr"].is_null() {
            format!("step {}/{steps}", i["step"].as_u64().unwrap_or(0) + 1)
        } else if let Some(n) = i["pr"].as_u64() {
            format!("PR #{n}")
        } else {
            "—".into()
        };

        let note = match state {
            "AwaitingClient" => "answer the questions",
            "AwaitingPlan" => "needs a plan",
            "PlanOk" => "ready — `lazyman go`",
            "VerifyFailed" => "checks failed",
            "Quarantined" => "gave up — release with `lazyman chat`",
            _ => "",
        };
        if !note.is_empty() {
            waiting.push(format!("#{id} ({note})"));
        }

        println!(
            "  #{:<5} {:<15} {:<8} {:<12} v{}{}",
            id,
            state,
            i["verdict"].as_str().unwrap_or("—"),
            pr,
            i["spec_version"],
            if i["state"].as_str().is_some_and(|s| {
                matches!(s, "Triaging" | "Solving" | "Verifying" | "Grading")
            }) {
                "  ← running"
            } else {
                ""
            }
        );
    }

    println!();
    if waiting.is_empty() {
        println!("Nothing needs you.");
    } else {
        println!("{} need you: {}", waiting.len(), waiting.join(", "));
    }
    Ok(())
}

/// Start implementing an approved plan, and watch it go.
async fn go(issue: u64) -> R<()> {
    let (http, base, token, who) = client()?;
    let resp = http
        .post(format!("{base}/api/go/{issue}"))
        .header("X-Lazyman-Token", &token)
        .header("X-Lazyman-Who", &who)
        .send()
        .await
        .map_err(|e| format!("could not reach lazyman at {base}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("{}: {}", resp.status(), resp.text().await.unwrap_or_default()).into());
    }
    let steps = resp
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| v["steps"].as_u64())
        .unwrap_or(0);
    if steps > 1 {
        println!(
            "#{issue} · {steps} steps, one commit each on lazyman/{issue}, one PR at the end\n"
        );
    } else {
        println!("#{issue} · implementing\n");
    }
    follow(&http, &base, issue).await
}

/// Stop a running implementation. Does not follow the feed afterwards: there is nothing
/// left to watch, which is the point.
async fn stop(issue: u64) -> R<()> {
    let (http, base, token, who) = client()?;
    let resp = http
        .post(format!("{base}/api/stop/{issue}"))
        .header("X-Lazyman-Token", &token)
        .header("X-Lazyman-Who", &who)
        .send()
        .await
        .map_err(|e| format!("could not reach lazyman at {base}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("{}: {}", resp.status(), resp.text().await.unwrap_or_default()).into());
    }
    let v = resp.json::<serde_json::Value>().await.unwrap_or_default();
    let (step, steps) = (v["step"].as_u64().unwrap_or(0), v["steps"].as_u64().unwrap_or(0));
    let killed: Vec<&str> = v["killed"].as_array().map_or_else(Vec::new, |a| {
        a.iter().filter_map(|k| k.as_str()).collect()
    });
    println!("#{issue} stopped at step {step}/{steps}.");
    if !killed.is_empty() {
        println!("Killed the running {} session.", killed.join(" and "));
    }
    println!(
        "The plan is still approved and the finished commits are still on lazyman/{issue}.\n\
         `lazyman go {issue}` resumes from step {step}."
    );
    Ok(())
}

pub(crate) fn client() -> R<(reqwest::Client, String, String, String)> {
    let base = env_or("LAZYMAN_URL", "http://localhost:8080");
    let token = env::var("LAZYMAN_DASHBOARD_TOKEN")
        .map_err(|_| "LAZYMAN_DASHBOARD_TOKEN is required — the same one the dashboard uses")?;
    let who = env::var("LAZYMAN_WHO")
        .or_else(|_| env::var("USER"))
        .unwrap_or_else(|_| "someone".into());
    Ok((reqwest::Client::new(), base, token, who))
}

/// Print the model's activity for one issue until it settles.
///
/// Polling the same feed the dashboard reads rather than opening a second streaming
/// channel: the daemon already publishes it, so there is nothing to add and nothing to
/// keep in step.
async fn follow(http: &reqwest::Client, base: &str, issue: u64) -> R<()> {
    let mut shown = 0usize;
    let mut idle = 0u32;
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let Ok(r) = http.get(format!("{base}/api/state")).send().await else { continue };
        let Ok(v) = r.json::<serde_json::Value>().await else { continue };

        let lines = v["activity"][issue.to_string()].as_array().cloned().unwrap_or_default();
        for l in lines.iter().skip(shown) {
            println!("  {}", l.as_str().unwrap_or_default());
        }
        if lines.len() > shown {
            shown = lines.len();
            idle = 0;
        } else {
            idle += 1;
        }

        let state = v["world"]["issues"][issue.to_string()]["state"].as_str().unwrap_or("");
        let busy = matches!(state, "Triaging" | "Solving" | "Verifying" | "Grading");
        if !busy && idle >= 2 {
            println!("
#{issue} is now {state}.");
            // A settled state that is not an open PR means a human is wanted.
            if state == "VerifyFailed" || state == "Quarantined" {
                return Err(format!("#{issue} needs attention — see the issue thread").into());
            }
            return Ok(());
        }
        // Roughly ten minutes of silence with nothing in flight.
        if idle > 200 {
            println!("
Still {state}; leaving it running.");
            return Ok(());
        }
    }
}

/// The gate, with teeth. Run from CI on a pull request; a non-zero exit blocks the merge.
///
/// Two things are enforced, and neither is politeness:
///
/// 1. **Every acceptance criterion is ticked.** The spec is committed in the branch, so
///    this reads the same file the reviewer sees.
/// 2. **A HARD issue has an approved plan.** Approval is decided from the issue's own
///    comments — the markers are self-describing — so CI needs a token and nothing else.
///    No access to the daemon, its database, or its network.
///
/// Deliberately strict about a missing spec: "no spec" is exactly how someone bypasses
/// the whole system, so it fails rather than passes quietly.
async fn check(issue: u64) -> R<()> {
    let path = format!(".lazyman/{issue}.md");
    let raw = std::fs::read_to_string(&path).map_err(|e| {
        format!("{path}: {e}\nlazyman's spec must be committed alongside the change")
    })?;
    let spec = lazyman_core::spec::Spec::parse(&raw);
    let mut problems: Vec<String> = Vec::new();

    if spec.criteria.is_empty() {
        problems.push("the spec lists no acceptance criteria".into());
    }
    for (done, text) in &spec.criteria {
        if !done {
            problems.push(format!("not ticked: {text}"));
        }
    }

    // Scope, enforced. In the prompt it is a suggestion; here it is a failing build.
    if !spec.scope.is_empty() {
        match changed_files() {
            Ok(changed) => {
                let out = spec.outside_scope(&changed);
                if !out.is_empty() {
                    problems.push(format!(
                        "{} file(s) changed outside the spec's Scope: {}",
                        out.len(),
                        out.iter().take(6).map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                    ));
                    problems.push(
                        "If the change genuinely needs them, widen `## Scope` — that is a \
                         decision about the spec, not something to work around."
                            .into(),
                    );
                }
            }
            // Not fatal: `check` also runs by hand outside a CI checkout, where there is
            // no base branch to diff against. Say so rather than pretending it passed.
            Err(e) => println!("lazyman: scope not checked ({e})"),
        }
    }

    if spec.verdict == Some(lazyman_core::Verdict::Hard) {
        let kind = match env_or("LAZYMAN_FORGE", "github").to_ascii_lowercase().as_str() {
            "gitea" => Kind::Gitea,
            _ => Kind::GitHub,
        };
        let base = env::var("LAZYMAN_BASE_URL").unwrap_or_else(|_| match kind {
            Kind::GitHub => "https://api.github.com".into(),
            Kind::Gitea => "http://localhost:3000/api/v1".into(),
        });
        let forge = Forge::new(
            kind,
            &base,
            &env::var("LAZYMAN_REPO").map_err(|_| "LAZYMAN_REPO is required")?,
            &env::var("LAZYMAN_TOKEN").map_err(|_| "LAZYMAN_TOKEN is required")?,
        );
        // The LAST plan verdict wins: a spec edit posts `plan-stale` after an approval,
        // and a stale approval must not still open the gate.
        let comments = forge.comments(issue).await?;
        match comments.iter().rev().find_map(|c| marker_kind(&c.body)) {
            Some(k) if k == "plan-approved" => {}
            Some(k) => problems.push(format!("this issue is HARD and its plan is not approved ({k})")),
            None => problems.push("this issue is HARD and has no approved plan".into()),
        }
    }

    if problems.is_empty() {
        println!("lazyman: #{issue} ok — {} criteria ticked", spec.criteria.len());
        return Ok(());
    }
    eprintln!("lazyman: #{issue} is not ready to merge\n");
    for p in &problems {
        eprintln!("  - {p}");
    }
    eprintln!("\nSpec: {path}");
    Err(format!("{} unmet requirement(s)", problems.len()).into())
}

/// Files this branch changed relative to the base.
///
/// `origin/$BASE...HEAD` — three dots, so it is the changes on this branch rather than
/// every difference from a base that has moved on since. For a multi-step plan the
/// base is the step below, which is exactly right: each step is judged on its own diff.
fn changed_files() -> R<Vec<String>> {
    let base = env_or("LAZYMAN_BASE_BRANCH", "main");
    let range = format!("origin/{base}...HEAD");
    let out = std::process::Command::new("git")
        .args(["diff", "--name-only", &range])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git diff {range}: {}", String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect())
}

/// The kind out of a `<!-- lazyman:{kind}:{hash} -->` marker, for plan markers only.
fn marker_kind(body: &str) -> Option<String> {
    // rsplit_once, so a comment with no marker at all yields None rather than the whole
    // body — otherwise a human comment starting "plan-…" would read as a verdict.
    let (_, rest) = body.rsplit_once("<!-- lazyman:")?;
    let kind = rest.split(':').next()?;
    kind.starts_with("plan-").then(|| kind.to_string())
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
    use super::{marker_kind, open_days};

    #[test]
    fn attaches_files_and_lists_directories() {
        use std::fs;
        let dir = std::env::temp_dir().join("lazyman-att-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.rs"), "fn helper() {}\n").unwrap();
        fs::write(dir.join("sub/inner.rs"), "x").unwrap();

        let file = dir.join("a.rs").to_string_lossy().to_string();
        let subdir = dir.join("sub").to_string_lossy().to_string();
        let args = vec![
            format!("@{file}"),
            "use".into(),
            "the".into(),
            format!("@{subdir}"),
            "helper".into(),
        ];
        let (msg, attached) = super::split_attachments(&args);

        assert_eq!(msg, "use the helper", "@args must not end up in the message");
        assert!(attached.contains("fn helper() {}"), "file contents missing: {attached}");
        // A directory sends its listing, not its bytes.
        assert!(attached.contains("(listing)") && attached.contains("inner.rs"), "{attached}");
        assert!(!attached.contains("\nx\n"), "directory contents should not be inlined");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_message_with_no_attachments_is_unchanged() {
        let args = vec!["use".to_string(), "the".into(), "helper".into()];
        assert_eq!(super::split_attachments(&args), ("use the helper".into(), String::new()));
    }

    #[test]
    fn reads_the_plan_verdict_out_of_a_comment_marker() {
        assert_eq!(marker_kind("ok\n\n<!-- lazyman:plan-approved:abc123 -->"), Some("plan-approved".into()));
        assert_eq!(marker_kind("<!-- lazyman:plan-revise:deadbeef -->"), Some("plan-revise".into()));
        // Non-plan lazyman comments must not be mistaken for a verdict.
        assert_eq!(marker_kind("<!-- lazyman:questions:abc -->"), None);
        assert_eq!(marker_kind("just a human comment"), None);
    }

    #[test]
    fn counts_days_across_a_month_and_a_leap_year() {
        assert_eq!(open_days("2026-01-30T00:00:00Z", Some("2026-02-02T00:00:00Z")), Some(3));
        assert_eq!(open_days("2024-02-28T00:00:00Z", Some("2024-03-01T00:00:00Z")), Some(2));
        assert_eq!(open_days("2026-01-01T00:00:00Z", None), None);
    }
}
