//! The model seam. Claude Code in production, a recorded transcript in tests.
//!
//! Same enum-not-trait reasoning as `Forge`: closed set, chosen once at startup.
//!
//! Every real session is written to `tests/fixtures/{name}.jsonl`, which is what makes
//! `Replay` possible — integration tests then run the exact same parsing path against a
//! real transcript, deterministically, offline, for free.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::R;

pub enum Model {
    /// `--dangerously-skip-permissions` is acceptable because of *where* this runs: a
    /// disposable container, on a throwaway clone, on a branch that is never the base.
    /// It is not acceptable anywhere else. See CLAUDE.md rule 6.
    ClaudeCli {
        record_to: Option<PathBuf>,
        /// `CLAUDE_CONFIG_DIR` for the session, holding credentials and nothing else.
        ///
        /// Without this, whatever the operator has in their own `~/.claude/settings.json`
        /// — SessionStart hooks, output styles, plugins — is injected into every triage,
        /// and a verdict silently depends on which machine the daemon happens to run on.
        /// Triage has to be reproducible, so its environment is lazyman's, not the host's.
        config_dir: Option<PathBuf>,
    },
    Replay { dir: PathBuf },
}

#[derive(Debug, Default)]
pub struct Session {
    pub ok: bool,
    /// The model's final message — what gets posted to the issue.
    pub text: String,
    pub cost_usd: f64,
    pub turns: u64,
    pub session_id: String,
}

impl Model {
    pub async fn run(
        &self,
        cwd: &Path,
        name: &str,
        prompt: &str,
        on_activity: &mut (dyn FnMut(String) + Send),
    ) -> R<Session> {
        match self {
            Model::Replay { dir } => {
                let path = dir.join(format!("{name}.jsonl"));
                let raw = tokio::fs::read_to_string(&path)
                    .await
                    .map_err(|e| format!("no fixture at {}: {e}", path.display()))?;
                let mut s = Session::default();
                for line in raw.lines() {
                    absorb(line, &mut s, on_activity);
                }
                Ok(s)
            }

            Model::ClaudeCli { record_to, config_dir } => {
                let mut cmd = Command::new("claude");
                if let Some(dir) = config_dir {
                    cmd.env("CLAUDE_CONFIG_DIR", dir);
                }
                let mut child = cmd
                    .args([
                        "-p",
                        "--output-format",
                        "stream-json",
                        "--verbose",
                        "--dangerously-skip-permissions",
                        prompt,
                    ])
                    .current_dir(cwd)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    // Without this, `lazyman stop` aborts the task and orphans the model
                    // session: it keeps reading the repo and keeps costing, and its output
                    // goes nowhere because the state machine has already parked the issue.
                    // A stop that leaves the expensive part running is not a stop.
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| format!("could not start claude: {e}"))?;

                // Drain stderr concurrently. Reading it after the fact risks the pipe
                // filling and deadlocking the child, and dropping it entirely is how a
                // failure reports as a bare "exit status: 1" with no reason — which
                // cost a full rebuild cycle to diagnose the first time.
                let stderr = child.stderr.take().expect("piped");
                let errs = tokio::spawn(async move {
                    let mut buf = String::new();
                    let mut l = BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = l.next_line().await {
                        buf.push_str(&line);
                        buf.push('\n');
                    }
                    buf
                });

                let stdout = child.stdout.take().expect("piped");
                let mut lines = BufReader::new(stdout).lines();
                let mut s = Session::default();
                let mut raw = String::new();

                while let Some(line) = lines.next_line().await? {
                    raw.push_str(&line);
                    raw.push('\n');
                    absorb(&line, &mut s, on_activity);
                }

                let status = child.wait().await?;
                if let Some(dir) = record_to {
                    tokio::fs::create_dir_all(dir).await.ok();
                    tokio::fs::write(dir.join(format!("{name}.jsonl")), &raw).await.ok();
                }
                if !status.success() && !s.ok {
                    // The CLI reports some failures ("Not logged in") on stdout, not
                    // stderr, so a stderr-only message can come back completely empty.
                    // Include the tail of both, and cope with stdout that is not JSON.
                    let mut why = errs.await.unwrap_or_default();
                    why.push_str(&raw);
                    let tail: String = why
                        .lines()
                        .filter(|l| !l.trim_start().starts_with('{'))
                        .rev()
                        .take(4)
                        .collect::<Vec<_>>()
                        .join(" | ");
                    // Some failures — an expired OAuth session among them — are reported
                    // to the terminal rather than to either pipe, so the tail can come
                    // back empty. Say what to check instead of just the exit code.
                    if tail.trim().is_empty() {
                        return Err(format!(
                            "claude exited {status} with no message. Most likely its login \
                             expired: run `claude` on the host and re-copy \
                             .credentials.json into LAZYMAN_CLAUDE_CONFIG_DIR."
                        )
                        .into());
                    }
                    return Err(format!("claude exited {status}: {tail}").into());
                }
                Ok(s)
            }
        }
    }
}

/// Parse one line of `stream-json` (NDJSON). Unknown shapes are ignored rather than
/// fatal — the CLI adds event types over time and a triage should not fail because a
/// new one appeared.
fn absorb(line: &str, s: &mut Session, on_activity: &mut (dyn FnMut(String) + Send)) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return };
    match v["type"].as_str() {
        Some("assistant") => {
            for block in v["message"]["content"].as_array().into_iter().flatten() {
                match block["type"].as_str() {
                    Some("tool_use") => {
                        let tool = block["name"].as_str().unwrap_or("?");
                        let hint = block["input"]["file_path"]
                            .as_str()
                            .or_else(|| block["input"]["pattern"].as_str())
                            .or_else(|| block["input"]["command"].as_str())
                            .unwrap_or("");
                        on_activity(format!("{tool} {}", truncate(hint, 60)));
                    }
                    Some("text") => {
                        let t = block["text"].as_str().unwrap_or("").trim().to_string();
                        if !t.is_empty() {
                            on_activity(truncate(&t, 100));
                        }
                    }
                    _ => {}
                }
            }
        }
        Some("result") => {
            s.ok = !v["is_error"].as_bool().unwrap_or(true);
            s.text = v["result"].as_str().unwrap_or_default().to_string();
            s.cost_usd = v["total_cost_usd"].as_f64().unwrap_or(0.0);
            s.turns = v["num_turns"].as_u64().unwrap_or(0);
            s.session_id = v["session_id"].as_str().unwrap_or_default().to_string();
        }
        _ => {}
    }
}

fn truncate(s: &str, n: usize) -> String {
    let one_line = s.replace('\n', " ");
    match one_line.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &one_line[..i]),
        None => one_line,
    }
}
