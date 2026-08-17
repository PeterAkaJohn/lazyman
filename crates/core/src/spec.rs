//! `.lazyman/{issue}.md` — the contract, committed to the target repo so it is
//! reviewable in the PR diff alongside the code it describes.
//!
//! Line-prefix parsing, no YAML: the file has to read as prose to a human reviewer, and
//! a spec nobody reads is the thing this whole project exists to prevent.

use serde::{Deserialize, Serialize};

use crate::world::Verdict;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    pub issue: u64,
    pub title: String,
    pub verdict: Option<Verdict>,
    pub estimate_days: Option<u32>,
    pub version: u32,
    pub problem: String,
    /// (done, text) — the acceptance criteria CI checks before a merge is allowed.
    pub criteria: Vec<(bool, String)>,
    /// The `## Verify` block, one raw line per entry.
    ///
    /// These are the lines of a shell *script*, not a list of independent commands. A
    /// `sh` fence legitimately contains comments, `\` continuations, `if`, and loops;
    /// running the lines separately severs a continuation from its second half and the
    /// check fails for a reason that has nothing to do with the change. The runner joins
    /// them back and executes the block once, under `set -e`.
    ///
    /// Kept untrimmed so heredocs and indentation survive the round trip.
    pub verify: Vec<String>,
    /// For what automation cannot check. Printed for the human reviewer.
    pub manual: Vec<String>,
    /// Paths the change is allowed to touch. Empty means unconstrained.
    ///
    /// A rule, not advice: `lazyman check` fails a pull request that touches anything
    /// outside it. In the prompt alone this would be a suggestion, and the whole premise
    /// of this project is that suggestions do not hold.
    #[serde(default)]
    pub scope: Vec<String>,
}

#[derive(PartialEq)]
enum Sec {
    None,
    Problem,
    Criteria,
    Verify,
    Manual,
    Scope,
}

impl Spec {
    pub fn parse(src: &str) -> Spec {
        let mut s = Spec::default();
        let mut sec = Sec::None;
        let mut problem: Vec<&str> = Vec::new();
        let mut in_fence = false;

        for line in src.lines() {
            let t = line.trim();

            // Fences are only meaningful inside Verify; elsewhere they are prose.
            if t.starts_with("```") {
                if sec == Sec::Verify {
                    in_fence = !in_fence;
                    continue;
                }
            } else if in_fence {
                if !t.is_empty() {
                    s.verify.push(line.to_string());
                }
                continue;
            }

            if let Some(h) = t.strip_prefix("## ") {
                sec = match h.to_ascii_lowercase().as_str() {
                    "problem" => Sec::Problem,
                    "done when" => Sec::Criteria,
                    "verify" => Sec::Verify,
                    "manual verify" => Sec::Manual,
                    "scope" => Sec::Scope,
                    _ => Sec::None,
                };
                continue;
            }

            if let Some(h) = t.strip_prefix("# ") {
                let (num, title) = h.split_once(':').unwrap_or(("0", h));
                s.issue = num.trim().parse().unwrap_or(0);
                s.title = title.trim().to_string();
                continue;
            }

            if let Some(v) = t.strip_prefix("VERDICT:") {
                s.verdict = match v.trim().to_ascii_uppercase().as_str() {
                    "EASY" => Some(Verdict::Easy),
                    "UNCLEAR" => Some(Verdict::Unclear),
                    "HARD" => Some(Verdict::Hard),
                    _ => None,
                };
                continue;
            }
            if let Some(v) = t.strip_prefix("ESTIMATE:") {
                s.estimate_days = v.trim().parse().ok();
                continue;
            }
            if let Some(v) = t.strip_prefix("SPEC-VERSION:") {
                s.version = v.trim().parse().unwrap_or(0);
                continue;
            }

            match sec {
                Sec::Problem => problem.push(line),
                Sec::Criteria => {
                    // Humans edit this file. Tolerate "-[x]", "- [ ]", "-   [X]".
                    if let Some(rest) = t.strip_prefix('-')
                        && let Some(rest) = rest.trim_start().strip_prefix('[')
                        && let Some((mark, text)) = rest.split_once(']')
                    {
                        let done = mark.trim().eq_ignore_ascii_case("x");
                        s.criteria.push((done, text.trim().to_string()));
                    } else if !t.is_empty()
                        && let Some((_, prev)) = s.criteria.last_mut()
                    {
                        // A wrapped item. Markdown checkboxes routinely run over one
                        // line, and keeping only the first truncates the criterion
                        // mid-sentence — which then reaches the reviewer in the PR body
                        // as a half-written sentence nobody can tick.
                        prev.push(' ');
                        prev.push_str(t);
                    }
                }
                Sec::Manual => {
                    // "1. step" / "2. step"
                    if let Some((n, rest)) = t.split_once(". ")
                        && n.parse::<u32>().is_ok()
                    {
                        s.manual.push(rest.trim().to_string());
                    }
                }
                Sec::Scope => {
                    if let Some(path) = t.strip_prefix("- ") {
                        let path = path.trim().trim_matches('`');
                        if !path.is_empty() {
                            s.scope.push(path.to_string());
                        }
                    }
                }
                Sec::Verify | Sec::None => {}
            }
        }

        s.problem = problem.join("\n").trim().to_string();
        s
    }

    pub fn render(&self) -> String {
        let mut o = String::new();
        o.push_str(&format!("# {}: {}\n\n", self.issue, self.title));
        if let Some(v) = self.verdict {
            o.push_str(&format!("VERDICT: {}\n", match v {
                Verdict::Easy => "EASY",
                Verdict::Unclear => "UNCLEAR",
                Verdict::Hard => "HARD",
            }));
        }
        if let Some(e) = self.estimate_days {
            o.push_str(&format!("ESTIMATE: {e}\n"));
        }
        o.push_str(&format!("SPEC-VERSION: {}\n\n", self.version));

        o.push_str("## Problem\n");
        o.push_str(self.problem.trim());
        o.push_str("\n\n## Done when\n");
        for (done, text) in &self.criteria {
            o.push_str(&format!("- [{}] {}\n", if *done { "x" } else { " " }, text));
        }
        o.push_str("\n## Verify\n```sh\n");
        for c in &self.verify {
            o.push_str(c);
            o.push('\n');
        }
        o.push_str("```\n");
        if !self.scope.is_empty() {
            o.push_str("\n## Scope\n");
            for path in &self.scope {
                o.push_str(&format!("- {path}\n"));
            }
        }
        o.push_str("\n## Manual verify\n");
        for (i, m) in self.manual.iter().enumerate() {
            o.push_str(&format!("{}. {}\n", i + 1, m));
        }
        o
    }

    /// CI gate: every criterion ticked. The teeth behind the checklist.
    pub fn complete(&self) -> bool {
        self.criteria.iter().all(|(done, _)| *done)
    }

    /// Files the change touched that the spec did not allow it to.
    ///
    /// Matching is deliberately dull — exact path, or anything beneath a directory entry.
    /// No globs: a scope a reviewer cannot evaluate by eye is not a scope, and `src/**/*.rs`
    /// invites arguments about what it covers.
    ///
    /// lazyman's own spec file is always allowed: it commits that itself, and it would
    /// otherwise be the first thing to fall outside every scope ever written.
    pub fn outside_scope<'a>(&self, changed: &'a [String]) -> Vec<&'a String> {
        if self.scope.is_empty() {
            return Vec::new();
        }
        let own = format!(".lazyman/{}.md", self.issue);
        changed
            .iter()
            .filter(|path| {
                **path != own
                    && !self.scope.iter().any(|entry| {
                        let e = entry.trim_end_matches('/');
                        *path == e || path.starts_with(&format!("{e}/"))
                    })
            })
            .collect()
    }
}

/// Bump `SPEC-VERSION` in place, leaving every other byte alone.
///
/// Deliberately NOT `parse` then `render`. Rendering only knows four sections, so a
/// round trip silently deletes anything else — and phase 4 exists precisely so that
/// humans edit this file, where "I added a Notes section and it vanished on save" is
/// data loss, not a formatting quirk. A one-line substitution cannot lose anything.
pub fn set_version(md: &str, v: u32) -> String {
    let mut done = false;
    let mut out: Vec<String> = Vec::with_capacity(md.lines().count() + 2);
    for line in md.lines() {
        if !done && line.trim_start().starts_with("SPEC-VERSION:") {
            out.push(format!("SPEC-VERSION: {v}"));
            done = true;
        } else {
            out.push(line.to_string());
        }
    }
    if !done {
        // No version line at all: put one directly after the title, where the other
        // headers live, rather than at the top where it would precede the heading.
        let at = out.iter().position(|l| l.trim_start().starts_with("# ")).map_or(0, |i| i + 1);
        out.insert(at, format!("SPEC-VERSION: {v}"));
        out.insert(at, String::new());
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Spec {
        Spec {
            issue: 43,
            title: "Add CSV export to invoices".into(),
            verdict: Some(Verdict::Easy),
            estimate_days: Some(1),
            version: 3,
            problem: "They reconcile against SAP by hand.\nThey asked for a button.".into(),
            criteria: vec![
                (true, "Export includes every column".into()),
                (false, "Column order matches SAP".into()),
            ],
            verify: vec!["cargo test invoice_export".into(), "cargo clippy -- -D warnings".into()],
            manual: vec!["Open a list with >1 page".into(), "Export, check the row count".into()],
            scope: vec!["src/invoices/".into(), "src/export.rs".into()],
        }
    }

    #[test]
    fn scope_matches_files_and_directories() {
        let s = Spec::parse(
            "# 43: t\n\n## Done when\n- [ ] a\n\n## Scope\n- `crates/core/src/`\n- crates/lazyman/src/git.rs\n",
        );
        assert_eq!(s.scope, ["crates/core/src/", "crates/lazyman/src/git.rs"]);

        let changed: Vec<String> = [
            "crates/core/src/world.rs",     // under a directory entry
            "crates/lazyman/src/git.rs",    // exact file
            ".lazyman/43.md",               // lazyman's own spec, always allowed
            "crates/lazyman/src/web.rs",    // NOT in scope
            "Cargo.toml",                   // NOT in scope
        ]
        .map(String::from)
        .to_vec();

        let out = s.outside_scope(&changed);
        assert_eq!(out, ["crates/lazyman/src/web.rs", "Cargo.toml"], "wrong files flagged");
    }

    #[test]
    fn an_empty_scope_constrains_nothing() {
        let s = Spec::parse("# 43: t\n\n## Done when\n- [ ] a\n");
        assert!(s.outside_scope(&["anything.rs".to_string()]).is_empty());
    }

    #[test]
    fn a_directory_entry_does_not_match_a_sibling_prefix() {
        // `crates/core` must not swallow `crates/core-extras/`.
        let s = Spec::parse("# 1: t\n\n## Scope\n- crates/core\n");
        assert_eq!(
            s.outside_scope(&["crates/core-extras/x.rs".to_string()]),
            ["crates/core-extras/x.rs"]
        );
        assert!(s.outside_scope(&["crates/core/x.rs".to_string()]).is_empty());
    }

    #[test]
    fn round_trips() {
        let s = sample();
        assert_eq!(Spec::parse(&s.render()), s, "render -> parse must be lossless");
    }

    #[test]
    fn parses_handwritten() {
        // A human edits this file by hand; sloppy spacing must not lose data.
        let s = Spec::parse(
            "# 7:  Fix the thing\n\nVERDICT:   HARD\nSPEC-VERSION: 2\n\n\
             ## Problem\nIt breaks.\n\n## Done when\n-  [X] one\n- [ ] two\n\n\
             ## Verify\n```sh\nmake test\n```\n\n## Manual verify\n1. click it\n",
        );
        assert_eq!(s.issue, 7);
        assert_eq!(s.title, "Fix the thing");
        assert_eq!(s.verdict, Some(Verdict::Hard));
        assert_eq!(s.version, 2);
        assert_eq!(s.criteria.len(), 2);
        assert!(s.criteria[0].0 && !s.criteria[1].0);
        assert_eq!(s.verify, ["make test"]);
        assert_eq!(s.manual, ["click it"]);
        assert!(!s.complete());
    }

    #[test]
    fn bumping_the_version_keeps_everything_else() {
        // The section this parser does not know about is the whole point: parse+render
        // would delete it, and a human who added it would never be told.
        let md = "# 9: Thing\n\nVERDICT: HARD\nSPEC-VERSION: 3\n\n\
                  ## Problem\np\n\n## Notes from the client\nkeep me!\n\n\
                  ## Done when\n- [ ] a\n";
        let out = super::set_version(md, 4);
        assert!(out.contains("SPEC-VERSION: 4"));
        assert!(!out.contains("SPEC-VERSION: 3"));
        assert!(out.contains("## Notes from the client\nkeep me!"), "unknown section dropped:\n{out}");
        assert!(out.contains("VERDICT: HARD"));
    }

    #[test]
    fn a_spec_with_no_version_line_gains_one() {
        let out = super::set_version("# 9: Thing\n\n## Done when\n- [ ] a\n", 1);
        assert_eq!(Spec::parse(&out).version, 1);
        assert!(out.starts_with("# 9: Thing"), "version must not precede the title:\n{out}");
    }

    #[test]
    fn criteria_wrapped_over_several_lines_stay_whole() {
        // REGRESSION: only the first line was kept, so the PR body showed criteria
        // truncated mid-sentence ("...prints a line containing the version and").
        let s = Spec::parse(
            "## Done when\n- [ ] prints the version and\n      exits 0.\n- [x] second one\n",
        );
        assert_eq!(s.criteria.len(), 2, "a wrapped line must not become its own item");
        assert_eq!(s.criteria[0], (false, "prints the version and exits 0.".to_string()));
        assert_eq!(s.criteria[1], (true, "second one".to_string()));
    }

    #[test]
    fn verify_block_is_a_script_not_a_command_list() {
        // REGRESSION: each line was treated as its own command, so this `\` continuation
        // ran as `env -u FOO \` on its own and died with "env: '\': No such file".
        let s = Spec::parse(
            "## Verify\n```sh\ncargo build\n# a comment is legal here\nenv -u FOO \\\n  ./run --version\n```\n",
        );
        assert_eq!(s.verify.len(), 4, "comments and continuations must survive: {:?}", s.verify);
        let script = s.verify.join("\n");
        assert!(script.contains("\\\n  ./run --version"), "continuation was severed: {script:?}");
    }

    #[test]
    fn fences_outside_verify_are_prose() {
        let s = Spec::parse("## Problem\nlike ```this```\n\n## Verify\n```sh\nmake\n```\n");
        assert_eq!(s.verify, ["make"], "a fence in Problem must not leak into verify commands");
    }
}
