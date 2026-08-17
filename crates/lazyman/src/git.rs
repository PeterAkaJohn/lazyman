//! A working clone of the target repo, for the model to read.
//!
//! Shelling out to `git` rather than linking libgit2: the binary is already a hard
//! requirement of the container, and clone/fetch/reset is the entire surface we need.

use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::R;

/// Commits lazyman makes are attributed to this identity, and `push` uses it to tell
/// its own work from a developer's. See I5.
pub const AUTHOR_NAME: &str = "lazyman";
pub const AUTHOR_EMAIL: &str = "lazyman@invalid";

pub struct Git {
    dir: PathBuf,
    url: String,
    base: String,
}

impl Git {
    pub fn new(dir: impl Into<PathBuf>, url: &str, base: &str) -> Git {
        Git { dir: dir.into(), url: url.to_string(), base: base.to_string() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    async fn run(&self, args: &[&str], cwd: Option<&Path>) -> R<String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd.unwrap_or(Path::new(".")))
            .output()
            .await?;
        if !out.status.success() {
            return Err(format!("git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr)).into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Clone on first use, then hard-reset to the base branch before every triage.
    ///
    /// Reset rather than pull: the model may have left files behind from a previous run,
    /// and triage must judge the repo as it actually is, not as the last session left it.
    pub async fn refresh(&self) -> R<()> {
        if !self.dir.join(".git").exists() {
            // A clone interrupted partway leaves a non-empty directory, and `git clone`
            // then refuses forever. Nothing here is worth keeping, so clear it.
            let _ = tokio::fs::remove_dir_all(&self.dir).await;
            if let Some(parent) = self.dir.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let dir = self.dir.to_string_lossy().to_string();
            self.run(&["clone", "--quiet", &self.url, &dir], None).await?;
        }
        // lazyman is the only writer of this clone, so a lock file present when a
        // refresh begins is always stale — left by a process killed mid-git.
        let _ = tokio::fs::remove_file(self.dir.join(".git/index.lock")).await;

        let origin_base = format!("origin/{}", self.base);
        self.run(&["fetch", "--quiet", "origin"], Some(&self.dir)).await?;
        self.run(&["checkout", "--quiet", "-B", &self.base, &origin_base], Some(&self.dir)).await?;
        self.run(&["reset", "--quiet", "--hard", &origin_base], Some(&self.dir)).await?;
        // -dx also removes ignored files: a stale target/ dir would let the model read
        // build artifacts from a different revision.
        self.run(&["clean", "-qfdx"], Some(&self.dir)).await?;
        Ok(())
    }

    /// Start (or restart) the issue's branch from the base branch.
    pub async fn checkout_branch(&self, branch: &str) -> R<()> {
        let from = format!("origin/{}", self.base);
        self.run(&["checkout", "--quiet", "-B", branch, &from], Some(&self.dir)).await?;
        Ok(())
    }

    /// Check out exactly what is on the remote branch.
    ///
    /// Verification must run against what was pushed, not against whatever the working
    /// tree happens to hold — after a restart those are not the same thing.
    pub async fn checkout_remote(&self, branch: &str) -> R<()> {
        self.run(&["fetch", "--quiet", "origin"], Some(&self.dir)).await?;
        let remote = format!("origin/{branch}");
        self.run(&["checkout", "--quiet", "-B", branch, &remote], Some(&self.dir)).await?;
        self.run(&["reset", "--quiet", "--hard", &remote], Some(&self.dir)).await?;
        self.run(&["clean", "-qfd"], Some(&self.dir)).await?;
        Ok(())
    }

    /// Every tracked file in the clone.
    ///
    /// `ls-files`, not a directory walk: it already respects `.gitignore`, so `target/`
    /// and `node_modules/` never appear and there is nothing to filter.
    pub async fn tracked(&self) -> R<Vec<String>> {
        let out = self.run(&["ls-files"], Some(&self.dir)).await?;
        Ok(out.lines().map(str::to_string).collect())
    }

    pub async fn head(&self) -> R<String> {
        self.run(&["rev-parse", "HEAD"], Some(&self.dir)).await
    }

    /// Anything to commit? An empty diff means the model made no change, which is a
    /// failed solve rather than an empty PR.
    pub async fn is_dirty(&self) -> R<bool> {
        Ok(!self.run(&["status", "--porcelain"], Some(&self.dir)).await?.is_empty())
    }

    pub async fn commit_all(&self, message: &str) -> R<String> {
        self.run(&["add", "-A"], Some(&self.dir)).await?;
        self.run(
            &[
                "-c", &format!("user.name={AUTHOR_NAME}"),
                "-c", &format!("user.email={AUTHOR_EMAIL}"),
                "commit", "--quiet", "-m", message,
            ],
            Some(&self.dir),
        )
        .await?;
        self.head().await
    }

    /// The remote branch tip, or None if the branch does not exist there.
    pub async fn remote_head(&self, branch: &str) -> R<Option<String>> {
        let out = self
            .run(&["ls-remote", "origin", &format!("refs/heads/{branch}")], Some(&self.dir))
            .await?;
        Ok(out.split_whitespace().next().map(str::to_string))
    }

    async fn author_email(&self, sha: &str) -> R<String> {
        // Fetch the object first: ls-remote gave us a sha we may not have locally.
        self.run(&["fetch", "--quiet", "origin"], Some(&self.dir)).await?;
        self.run(&["log", "-1", "--format=%ae", sha], Some(&self.dir)).await
    }

    /// Publish the branch. **This is where I5 lives.**
    ///
    /// A developer who pushes their own work to lazyman's branch must never have it
    /// discarded. `--force-with-lease` is git's own primitive for exactly that: the push
    /// is refused unless the remote is still where we think it is, atomically, with no
    /// check-then-push race.
    pub async fn push(&self, branch: &str, expect_head: Option<&str>) -> R<()> {
        let remote = self.remote_head(branch).await?;
        let refspec = format!("{branch}:refs/heads/{branch}");

        match (remote.as_deref(), expect_head) {
            // Fresh branch. Nothing can be discarded.
            (None, _) => {
                self.run(&["push", "--quiet", "origin", &refspec], Some(&self.dir)).await?;
            }

            // Normal re-plan: the remote is exactly the commit we last wrote.
            (Some(r), Some(e)) if r == e => {
                let lease = format!("--force-with-lease=refs/heads/{branch}:{e}");
                self.run(&["push", "--quiet", &lease, "origin", &refspec], Some(&self.dir)).await?;
            }

            // We pushed, then died before recording the sha, so the core still thinks
            // there is no branch. Adopt it only if the tip is our own commit — otherwise
            // this is somebody else's work and I5 says stop.
            (Some(r), None) => {
                if self.author_email(r).await? != AUTHOR_EMAIL {
                    return Err(format!(
                        "I5: branch {branch} exists at {r} with a commit lazyman did not write"
                    )
                    .into());
                }
                let lease = format!("--force-with-lease=refs/heads/{branch}:{r}");
                self.run(&["push", "--quiet", &lease, "origin", &refspec], Some(&self.dir)).await?;
            }

            // The remote moved out from under us: a developer pushed. Refuse, loudly.
            (Some(r), Some(e)) => {
                return Err(format!(
                    "I5: branch {branch} is at {r}, lazyman last wrote {e} — refusing to \
                     discard commits it did not write"
                )
                .into());
            }
        }
        Ok(())
    }
}
