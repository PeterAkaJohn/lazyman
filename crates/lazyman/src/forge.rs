//! The forge seam: GitHub in production, Gitea in the dev container.
//!
//! An enum rather than a trait — the set is closed and chosen once at startup, so a
//! `match` beats dynamic dispatch and sidesteps `async fn` in traits not being
//! `dyn`-compatible.
//!
//! Both arms speak the same REST shapes; Gitea's API is deliberately GitHub-flavoured.
//! The differences that actually exist are marked below — that list is the phase 0
//! deliverable, since the whole two-environment design rests on it being short.

use serde::Deserialize;

use crate::R;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    GitHub,
    Gitea,
}

pub struct Forge {
    kind: Kind,
    /// Already includes Gitea's `/api/v1` prefix, so every path below is identical.
    base: String,
    repo: String,
    token: String,
    http: reqwest::Client,
}

#[derive(Debug, Deserialize)]
pub struct IssueRef {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub comments: u64,
    /// DIFFERENCE THAT BITES: both forges return pull requests from the *issues*
    /// endpoint, distinguished only by this field being present. Without the filter,
    /// lazyman triages its own PRs.
    #[serde(default)]
    pub pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct Comment {
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Deserialize)]
struct PrCreated {
    number: u64,
}

impl Forge {
    pub fn new(kind: Kind, base: &str, repo: &str, token: &str) -> Forge {
        Forge {
            kind,
            base: base.trim_end_matches('/').to_string(),
            repo: repo.to_string(),
            token: token.to_string(),
            http: reqwest::Client::new(),
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    fn url(&self, path: &str) -> String {
        format!("{}/repos/{}{}", self.base, self.repo, path)
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        // The only header difference between the two forges.
        let v = match self.kind {
            Kind::GitHub => format!("Bearer {}", self.token),
            Kind::Gitea => format!("token {}", self.token),
        };
        // GitHub 403s requests without a User-Agent.
        rb.header("Authorization", v).header("User-Agent", "lazyman")
    }

    /// Open issues newer than the cursor. Polling is at-least-once by design; the core
    /// ignores issues it already knows (`sometimes!("duplicate issue delivered")`).
    pub async fn issues_since(&self, cursor: u64) -> R<Vec<IssueRef>> {
        let url = self.url("/issues?state=open&sort=created&direction=asc&limit=100&per_page=100");
        let raw: Vec<IssueRef> = self.auth(self.http.get(&url)).send().await?.error_for_status()?.json().await?;
        Ok(raw
            .into_iter()
            .filter(|i| i.pull_request.is_none() && i.number > cursor)
            .collect())
    }

    pub async fn issue(&self, n: u64) -> R<IssueRef> {
        let url = self.url(&format!("/issues/{n}"));
        Ok(self.auth(self.http.get(&url)).send().await?.error_for_status()?.json().await?)
    }

    /// Closed issues, newest first — the calibration set. Read-only: nothing is ever
    /// posted to these.
    pub async fn closed_issues(&self, limit: usize) -> R<Vec<IssueRef>> {
        let url = self.url("/issues?state=closed&sort=updated&direction=desc&limit=100&per_page=100");
        let raw: Vec<IssueRef> = self.auth(self.http.get(&url)).send().await?.error_for_status()?.json().await?;
        Ok(raw.into_iter().filter(|i| i.pull_request.is_none()).take(limit).collect())
    }

    pub async fn comments(&self, issue: u64) -> R<Vec<Comment>> {
        let url = self.url(&format!("/issues/{issue}/comments"));
        Ok(self.auth(self.http.get(&url)).send().await?.error_for_status()?.json().await?)
    }

    /// Post a comment, exactly once, forever.
    ///
    /// The marker is checked against what is actually on the issue rather than against
    /// local state, because local state is precisely what a crash destroys. This is the
    /// shell half of CLAUDE.md rule 4 — the core half is that `idem` is a stable hash.
    pub async fn comment(&self, issue: u64, body: &str, idem: &str) -> R<()> {
        let marker = format!("<!-- lazyman:{idem} -->");
        if self.comments(issue).await?.iter().any(|c| c.body.contains(&marker)) {
            return Ok(());
        }
        let url = self.url(&format!("/issues/{issue}/comments"));
        self.auth(self.http.post(&url))
            .json(&serde_json::json!({ "body": format!("{body}\n\n{marker}") }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Open a PR, or return the one that already exists for this branch.
    ///
    /// This is the PR half of CLAUDE.md rule 4: if the response to a create is lost, the
    /// retry must find the existing PR rather than fail or open a second one.
    ///
    /// DIFFERENCE THAT BITES: the two forges disagree on the status code for a duplicate
    /// head branch — **GitHub answers 422, Gitea answers 409** (verified against Gitea
    /// 1.24.7). Matching on either code is how this broke the first time. So we do not
    /// match on codes at all: any failure is followed by a lookup, and an existing PR for
    /// this head means the create effectively succeeded. Correct on both forges, and on
    /// whatever a future version decides to return.
    pub async fn open_pr(&self, head: &str, base: &str, title: &str, body: &str) -> R<u64> {
        let url = self.url("/pulls");
        let resp = self
            .auth(self.http.post(&url))
            .json(&serde_json::json!({ "title": title, "head": head, "base": base, "body": body }))
            .send()
            .await?;

        if resp.status().is_success() {
            return Ok(resp.json::<PrCreated>().await?.number);
        }
        let status = resp.status();
        let detail = resp.text().await.unwrap_or_default();
        match self.find_pr(head).await? {
            Some(n) => Ok(n),
            None => Err(format!("open_pr failed: {status} {detail}").into()),
        }
    }

    /// Keep an open PR's body in step with the spec.
    ///
    /// Without this, editing requirements silently leaves a reviewer reading the
    /// criteria the change was originally written against — the worst kind of stale,
    /// because it looks authoritative.
    pub async fn update_pr(&self, pr: u64, body: &str) -> R<()> {
        let url = self.url(&format!("/pulls/{pr}"));
        self.auth(self.http.patch(&url))
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    async fn find_pr(&self, head: &str) -> R<Option<u64>> {
        let url = self.url("/pulls?state=open&limit=100&per_page=100");
        let prs: Vec<serde_json::Value> =
            self.auth(self.http.get(&url)).send().await?.error_for_status()?.json().await?;
        Ok(prs
            .iter()
            .find(|p| p["head"]["ref"].as_str() == Some(head))
            .and_then(|p| p["number"].as_u64()))
    }
}
