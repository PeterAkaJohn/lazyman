//! Integration layer 2: the shell against a real forge.
//!
//! Ignored by default — needs a live forge. Bring one up with `./docker/dev.sh`, then:
//!
//! ```sh
//! set -a; . docker/.env; set +a
//! LAZYMAN_BASE_URL=http://localhost:3000/api/v1 cargo test -p lazyman -- --ignored
//! ```
//!
//! These are the cases the simulator structurally cannot cover: it verifies our own
//! logic, not whether GitHub and Gitea behave the way we assumed. Every assumption that
//! turned out to be wrong gets a test here.

use std::env;

fn forge() -> Option<(String, String, String)> {
    Some((
        env::var("LAZYMAN_BASE_URL").ok()?,
        env::var("LAZYMAN_REPO").ok()?,
        env::var("LAZYMAN_TOKEN").ok()?,
    ))
}

async fn get(base: &str, repo: &str, token: &str, path: &str) -> serde_json::Value {
    reqwest::Client::new()
        .get(format!("{base}/repos/{repo}{path}"))
        .header("Authorization", format!("token {token}"))
        .header("User-Agent", "lazyman")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Both forges serve pull requests from the *issues* endpoint. Without the filter,
/// lazyman triages its own PRs — an infinite loop of it reviewing its own work.
#[tokio::test]
#[ignore = "needs a live forge"]
async fn issues_endpoint_marks_pull_requests() {
    let Some((base, repo, token)) = forge() else { return };
    let all = get(&base, &repo, &token, "/issues?state=open&limit=100").await;
    let items = all.as_array().expect("issues list");

    assert!(
        items.iter().any(|i| i.get("pull_request").is_some_and(|p| !p.is_null())),
        "no PR in the issues list — open one first, or this proves nothing"
    );
    assert!(
        items.iter().any(|i| i.get("pull_request").is_none_or(|p| p.is_null())),
        "no plain issue in the list"
    );
}

/// REGRESSION. Creating a PR whose head branch already has one must return the existing
/// PR, not an error — that is what stops a lost response becoming a stuck issue.
///
/// This shipped broken: the code matched on 422 (GitHub's answer) and Gitea answers 409.
/// The fix is to not match on status codes at all. Do not reintroduce one.
#[tokio::test]
#[ignore = "needs a live forge"]
async fn duplicate_pr_resolves_to_the_existing_one() {
    let Some((base, repo, token)) = forge() else { return };

    let pulls = get(&base, &repo, &token, "/pulls?state=open&limit=100").await;
    let Some(existing) = pulls.as_array().and_then(|a| a.first()) else {
        panic!("no open PR to duplicate — open one first, or this proves nothing");
    };
    let head = existing["head"]["ref"].as_str().unwrap().to_string();
    let number = existing["number"].as_u64().unwrap();

    let resp = reqwest::Client::new()
        .post(format!("{base}/repos/{repo}/pulls"))
        .header("Authorization", format!("token {token}"))
        .header("User-Agent", "lazyman")
        .json(&serde_json::json!({ "title": "dup", "head": head, "base": "main", "body": "" }))
        .send()
        .await
        .unwrap();

    assert!(!resp.status().is_success(), "forge allowed two PRs on one head branch");

    // Whatever the code was, the recovery path must find the original.
    let pulls = get(&base, &repo, &token, "/pulls?state=open&limit=100").await;
    let found = pulls
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["head"]["ref"].as_str() == Some(head.as_str()))
        .and_then(|p| p["number"].as_u64());
    assert_eq!(found, Some(number), "could not recover the existing PR by head ref");
}
