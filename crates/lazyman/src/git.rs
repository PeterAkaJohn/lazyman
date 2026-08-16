//! A working clone of the target repo, for the model to read.
//!
//! Shelling out to `git` rather than linking libgit2: the binary is already a hard
//! requirement of the container, and clone/fetch/reset is the entire surface we need.

use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::R;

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
}
