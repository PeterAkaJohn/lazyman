//! The dashboard. One HTML file compiled into the binary — no bundler, no npm, no
//! assets directory, and the container ships a single static file.

use std::sync::Arc;

use axum::extract::State;
use axum::response::Html;
use axum::routing::get;
use axum::{Json, Router};

use crate::daemon::Ctx;

pub async fn serve(ctx: Arc<Ctx>, bind: &str) {
    let app = Router::new()
        .route("/", get(index))
        .route("/api/state", get(state))
        .with_state(ctx);

    let listener = tokio::net::TcpListener::bind(bind).await.expect("bind dashboard");
    println!("dashboard on http://{bind}");
    axum::serve(listener, app).await.expect("serve dashboard");
}

async fn index() -> Html<&'static str> {
    Html(include_str!("dashboard.html"))
}

async fn state(State(ctx): State<Arc<Ctx>>) -> Json<serde_json::Value> {
    let world = ctx.world.lock().await;
    let log = ctx.log.lock().await;
    // Cloned under the std lock, which the stream parser also takes; held for a moment.
    let activity = ctx.activity.lock().unwrap().clone();
    Json(serde_json::json!({
        "world": *world,
        "log": *log,
        "activity": activity,
        "forge": format!("{:?}", ctx.forge.kind()),
    }))
}
