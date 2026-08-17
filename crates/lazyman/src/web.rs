//! The dashboard. One HTML file compiled into the binary — no bundler, no npm, no
//! assets directory, and the container ships a single static file.
//!
//! Requirements are editable here, which makes this the one place a human writes into
//! the system. Two consequences shape everything below: it needs auth, and it needs
//! optimistic concurrency, because a spec edit can land while a solve is in flight.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use lazyman_core::Event;
use lazyman_core::spec::Spec;
use serde::Deserialize;

use crate::daemon::{Ctx, now_ms};

pub async fn serve(ctx: Arc<Ctx>, bind: &str) {
    let app = Router::new()
        .route("/", get(index))
        .route("/api/state", get(state))
        .route("/api/login", post(login))
        .route("/api/spec/{issue}", get(read_spec).put(write_spec))
        .route("/api/audit", get(audit))
        .route("/api/chat/{issue}", post(chat))
        .route("/api/go/{issue}", post(go))
        .route("/api/stop/{issue}", post(stop))
        .route("/api/paths", get(paths))
        .with_state(ctx);

    let listener = tokio::net::TcpListener::bind(bind).await.expect("bind dashboard");
    println!("dashboard on http://{bind}");
    axum::serve(listener, app).await.expect("serve dashboard");
}

// ── auth ────────────────────────────────────────────────────────────────────
//
// A shared secret in a cookie. This authenticates *access*, not identity: the name is
// self-declared and is there for attribution in the audit log, not to prove anything.
// Real identity is required before a client ever logs in.
//
// ponytail: shared token, no sessions, no expiry. Internal use only. Upgrade path is
// real auth (OIDC) when someone outside the team needs an account.

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get("cookie")?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    Some(headers.get(name)?.to_str().ok()?.to_string())
}

/// Constant-time comparison. The secret is long-lived and compared on every request, so
/// it does not get a byte-at-a-time early exit. Length is not hidden and does not matter.
fn secret_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `Ok(who)` when the request may write.
///
/// With no `LAZYMAN_DASHBOARD_TOKEN` configured, editing is **off** rather than open.
/// Defaulting an unconfigured deployment to "anyone may rewrite the requirements" is how
/// internal tools end up public, so the safe state is the default one.
fn may_write(ctx: &Ctx, headers: &HeaderMap) -> Result<String, (StatusCode, String)> {
    let Some(expected) = ctx.dashboard_token.as_deref() else {
        return Err((
            StatusCode::FORBIDDEN,
            "Editing is disabled: set LAZYMAN_DASHBOARD_TOKEN to turn it on.".into(),
        ));
    };
    // Cookie from the browser, header from the CLI. Same secret either way.
    let given = header(headers, "x-lazyman-token")
        .or_else(|| cookie(headers, "lazyman_token"))
        .unwrap_or_default();
    if !secret_eq(&given, expected) {
        return Err((StatusCode::UNAUTHORIZED, "Sign in to edit requirements.".into()));
    }
    let who = header(headers, "x-lazyman-who")
        .or_else(|| cookie(headers, "lazyman_who"))
        .unwrap_or_default();
    let who = who.trim();
    if who.is_empty() {
        return Err((StatusCode::UNAUTHORIZED, "Say who you are before editing.".into()));
    }
    Ok(who.chars().take(60).collect())
}

#[derive(Deserialize)]
struct Login {
    who: String,
    token: String,
}

async fn login(State(ctx): State<Arc<Ctx>>, Json(body): Json<Login>) -> impl IntoResponse {
    let Some(expected) = ctx.dashboard_token.as_deref() else {
        return (StatusCode::FORBIDDEN, HeaderMap::new(), "Editing is disabled on this deployment.").into_response();
    };
    if !secret_eq(&body.token, expected) {
        return (StatusCode::UNAUTHORIZED, HeaderMap::new(), "Wrong token.").into_response();
    }
    let who: String = body.who.trim().chars().take(60).filter(|c| *c != ';').collect();
    if who.is_empty() {
        return (StatusCode::BAD_REQUEST, HeaderMap::new(), "Name required.").into_response();
    }

    let mut h = HeaderMap::new();
    // SameSite=Strict and HttpOnly. Not Secure: the dev deployment is plain HTTP on
    // localhost, and a Secure cookie would simply never be stored there.
    for c in [
        format!("lazyman_token={}; Path=/; HttpOnly; SameSite=Strict", body.token),
        format!("lazyman_who={who}; Path=/; SameSite=Strict"),
    ] {
        h.append("set-cookie", c.parse().unwrap());
    }
    (StatusCode::OK, h, "ok").into_response()
}

// ── read ────────────────────────────────────────────────────────────────────

async fn index() -> Html<&'static str> {
    Html(include_str!("dashboard.html"))
}

async fn state(State(ctx): State<Arc<Ctx>>, headers: HeaderMap) -> Json<serde_json::Value> {
    let world = ctx.world.lock().await;
    let log = ctx.log.lock().await;
    // Cloned under the std lock, which the stream parser also takes; held for a moment.
    let activity = ctx.activity.lock().unwrap().clone();
    Json(serde_json::json!({
        "world": *world,
        "log": *log,
        "activity": activity,
        "forge": format!("{:?}", ctx.forge.kind()),
        "editing": ctx.dashboard_token.is_some(),
        "who": may_write(&ctx, &headers).ok(),
    }))
}

async fn read_spec(State(ctx): State<Arc<Ctx>>, Path(issue): Path<u64>) -> impl IntoResponse {
    match ctx.store.get(&format!("spec:{issue}")) {
        Ok(Some(md)) => {
            let spec = Spec::parse(&md);
            (StatusCode::OK, Json(serde_json::json!({ "version": spec.version, "md": md }))).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "No spec yet — triage has not run.").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn audit(State(ctx): State<Arc<Ctx>>) -> impl IntoResponse {
    match ctx.store.audit_tail(100) {
        Ok(rows) => (StatusCode::OK, Json(rows)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct Chat {
    message: String,
}

/// A developer arguing with the change lazyman made.
///
/// Returns immediately: a solve takes minutes, and holding an HTTP request open for that
/// is a worse contract than letting the CLI follow the activity feed.
async fn chat(
    State(ctx): State<Arc<Ctx>>,
    Path(issue): Path<u64>,
    headers: HeaderMap,
    Json(body): Json<Chat>,
) -> impl IntoResponse {
    let who = match may_write(&ctx, &headers) {
        Ok(w) => w,
        Err((code, msg)) => return (code, msg).into_response(),
    };
    let message = body.message.trim();
    if message.is_empty() {
        return (StatusCode::BAD_REQUEST, "Say something.").into_response();
    }
    if !ctx.world.lock().await.issues.contains_key(&issue) {
        return (StatusCode::NOT_FOUND, "lazyman does not know that issue.").into_response();
    }

    let n = match crate::daemon::push_feedback(&ctx, issue, message) {
        Ok(n) => n,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let _ = ctx.store.audit(now_ms(), issue, &who, &format!("chat: {}", truncate(message, 120)));
    let _ = ctx.tx.send(Event::ChatRequested(issue));
    ctx.say(format!("#{issue} feedback from {who}: {}", truncate(message, 80))).await;

    (StatusCode::ACCEPTED, Json(serde_json::json!({ "messages": n }))).into_response()
}

/// Start implementing an approved plan.
///
/// Separate from approval on purpose: a grader saying "this plan holds" should not launch
/// hours of unattended work on a thirteen-day change, and the person who approves is
/// often not the person who wants it started now.
async fn go(State(ctx): State<Arc<Ctx>>, Path(issue): Path<u64>, headers: HeaderMap) -> impl IntoResponse {
    let who = match may_write(&ctx, &headers) {
        Ok(w) => w,
        Err((code, msg)) => return (code, msg).into_response(),
    };
    let (state, steps) = {
        let w = ctx.world.lock().await;
        match w.issues.get(&issue) {
            Some(i) => (i.state, i.steps.len()),
            None => return (StatusCode::NOT_FOUND, "lazyman does not know that issue.").into_response(),
        }
    };
    if state != lazyman_core::State::PlanOk {
        return (
            StatusCode::CONFLICT,
            format!("#{issue} is {state:?}, not PlanOk — only an approved plan can be started."),
        )
            .into_response();
    }

    let _ = ctx.store.audit(now_ms(), issue, &who, "started implementation");
    let _ = ctx.tx.send(Event::GoAhead(issue));
    ctx.say(format!(
        "#{issue} implementation started by {who}{}",
        if steps > 1 { format!(" — {steps} steps") } else { String::new() }
    ))
    .await;
    (StatusCode::ACCEPTED, Json(serde_json::json!({ "steps": steps }))).into_response()
}

/// The brake for `go`. Kills the running model session and parks the issue at `PlanOk`.
///
/// Deliberately not a "cancel" — nothing is discarded. The plan stays approved and every
/// finished commit stays on the branch, so `go` resumes from the step it stopped on.
async fn stop(
    State(ctx): State<Arc<Ctx>>,
    Path(issue): Path<u64>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let who = match may_write(&ctx, &headers) {
        Ok(w) => w,
        Err((code, msg)) => return (code, msg).into_response(),
    };
    let (state, step, steps) = {
        let w = ctx.world.lock().await;
        match w.issues.get(&issue) {
            Some(i) => (i.state, i.step + 1, i.steps.len().max(1)),
            None => {
                return (StatusCode::NOT_FOUND, "lazyman does not know that issue.").into_response();
            }
        }
    };
    if !matches!(state, lazyman_core::State::Solving | lazyman_core::State::VerifyFailed) {
        return (
            StatusCode::CONFLICT,
            format!("#{issue} is {state:?} — there is no implementation running to stop."),
        )
            .into_response();
    }

    // Kill the session first, then park. The other order leaves a live model session
    // writing to a branch the core has already decided is parked.
    let killed = crate::daemon::abort_sessions(&ctx, issue);
    let _ = ctx.tx.send(Event::Stop(issue));
    let _ = ctx.store.audit(now_ms(), issue, &who, &format!("stopped at step {step}/{steps}"));
    ctx.say(format!(
        "#{issue} stopped at step {step}/{steps} by {who}{}",
        if killed.is_empty() {
            String::new()
        } else {
            format!(" — killed {}", killed.join(", "))
        }
    ))
    .await;
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "step": step, "steps": steps, "killed": killed })),
    )
        .into_response()
}

fn truncate(s: &str, n: usize) -> String {
    let one = s.replace('\n', " ");
    match one.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &one[..i]),
        None => one,
    }
}

/// Path completion, served from the daemon's clone.
///
/// It has to come from here: the paths live in the container, not on the laptop running
/// the CLI, and a developer completing `@crates/…` for a repo they have not cloned is
/// exactly the case worth supporting.
///
/// ponytail: re-runs `git ls-files` per request. A few thousand paths is milliseconds and
/// the list changes as often as the repo does; cache it per poll if a huge monorepo makes
/// it show.
async fn paths(
    State(ctx): State<Arc<Ctx>>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let needle = q.get("q").map(String::as_str).unwrap_or("").to_ascii_lowercase();
    match ctx.git.tracked().await {
        Ok(all) => {
            let mut hits: Vec<&String> =
                all.iter().filter(|p| p.to_ascii_lowercase().contains(&needle)).collect();
            // Shortest first: the match a human meant is rarely the deepest path.
            hits.sort_by_key(|p| (p.len(), p.as_str()));
            hits.truncate(50);
            (StatusCode::OK, Json(hits)).into_response()
        }
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, format!("no clone yet: {e}")).into_response(),
    }
}

// ── write ───────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct Edit {
    /// The version the editor was looking at when they started typing.
    base_version: u32,
    md: String,
}

/// Replace an issue's spec.
///
/// The whole document, not per-criterion edits: the spec format was designed to be
/// written and read by hand, the parser already round-trips it, and one textarea is a
/// great deal less code than a CRUD API over checkboxes.
async fn write_spec(
    State(ctx): State<Arc<Ctx>>,
    Path(issue): Path<u64>,
    headers: HeaderMap,
    Json(edit): Json<Edit>,
) -> impl IntoResponse {
    let who = match may_write(&ctx, &headers) {
        Ok(w) => w,
        Err((code, msg)) => return (code, msg).into_response(),
    };

    let key = format!("spec:{issue}");
    let current = match ctx.store.get(&key) {
        Ok(Some(md)) => md,
        Ok(None) => return (StatusCode::NOT_FOUND, "No spec yet — triage has not run.").into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    // Optimistic concurrency. Two people editing the same spec, or one editing while a
    // re-plan bumps it, must not silently lose the earlier change — the loser is told,
    // and gets the current text back to merge against.
    let live = Spec::parse(&current);
    if live.version != edit.base_version {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": format!("This spec moved to v{} while you were editing.", live.version),
                "version": live.version,
                "md": current,
            })),
        )
            .into_response();
    }

    let next = Spec::parse(&edit.md);
    if next.criteria.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "A spec with no acceptance criteria cannot be verified or merged.",
        )
            .into_response();
    }
    // The version is ours to set, not the editor's — otherwise a stale or hand-typed
    // number defeats the conflict check above. Substituted in place rather than
    // re-rendered, so nothing the editor wrote is lost. See `spec::set_version`.
    let version = live.version + 1;
    let rendered = lazyman_core::spec::set_version(&edit.md, version);

    if let Err(e) = ctx.store.put(&key, &rendered) {
        return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    let _ = ctx.store.audit(now_ms(), issue, &who, &format!("spec v{} -> v{}", live.version, version));

    // The core decides what an edit means: queue behind an in-flight solve, rewind and
    // re-plan an open PR, or simply record it. None of that is decided here.
    let _ = ctx.tx.send(Event::SpecEdited { issue, version });
    ctx.say(format!("#{issue} spec edited to v{version} by {who}")).await;

    (StatusCode::OK, Json(serde_json::json!({ "version": version, "md": rendered }))).into_response()
}
