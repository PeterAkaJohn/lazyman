//! `lazyman tui` — the queue, without a browser.
//!
//! A viewer with keys, and `$EDITOR` for anything that needs typing. An in-TUI markdown
//! editor would be more code than the rest of this file, and worse than the editor the
//! developer already configured.
//!
//! It is a client, not a second daemon: same HTTP API as `chat` and `go`, so it works
//! against a daemon on another machine and there is exactly one implementation of every
//! action.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event as TermEvent, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use crossterm::execute;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Row, Table, TableState};
use ratatui::{Terminal, prelude::CrosstermBackend};

use crate::R;

const REFRESH: Duration = Duration::from_millis(1500);

struct App {
    base: String,
    token: String,
    who: String,
    http: reqwest::Client,
    state: serde_json::Value,
    issues: Vec<serde_json::Value>,
    sel: TableState,
    /// Bottom line: either a status message or an active chat prompt.
    msg: String,
    input: Option<String>,
}

pub async fn run() -> R<()> {
    let (http, base, token, who) = crate::client()?;
    let mut app = App {
        base,
        token,
        who,
        http,
        state: serde_json::Value::Null,
        issues: Vec::new(),
        sel: TableState::default().with_selected(Some(0)),
        msg: String::new(),
        input: None,
    };
    app.reload().await;
    if app.state.is_null() {
        return Err(format!("could not reach lazyman at {}", app.base).into());
    }

    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen)?;
    let mut term = Terminal::new(CrosstermBackend::new(out))?;

    let result = drive(&mut term, &mut app).await;

    // Restore the terminal whatever happened. A panic or an error that leaves the terminal
    // in raw mode with an alternate screen makes the shell unusable, which is a far worse
    // bug than whatever caused it.
    disable_raw_mode()?;
    execute!(term.backend_mut(), LeaveAlternateScreen)?;
    term.show_cursor()?;
    result
}

/// One concrete backend, not a generic one: there is exactly one, and `Backend` alone
/// does not promise the `io::Write` that leaving the alternate screen needs.
type Term = Terminal<CrosstermBackend<io::Stdout>>;

async fn drive(term: &mut Term, app: &mut App) -> R<()> {
    let mut last = Instant::now();
    loop {
        term.draw(|f| draw(f, app))?;

        if event::poll(Duration::from_millis(200))?
            && let TermEvent::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
        {
            // A chat message being typed swallows everything except Enter and Esc.
            if let Some(buf) = app.input.as_mut() {
                match k.code {
                    KeyCode::Esc => {
                        app.input = None;
                        app.msg.clear();
                    }
                    KeyCode::Enter => {
                        let text = buf.clone();
                        app.input = None;
                        app.send_chat(&text).await;
                    }
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Tab => {
                        let buf = buf.clone();
                        app.complete_path(&buf).await;
                    }
                    KeyCode::Char(c) => buf.push(c),
                    _ => {}
                }
                continue;
            }

            match k.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                KeyCode::Down | KeyCode::Char('j') => app.move_sel(1),
                KeyCode::Up | KeyCode::Char('k') => app.move_sel(-1),
                KeyCode::Char('r') => app.reload().await,
                KeyCode::Char('c') => {
                    if app.current().is_some() {
                        app.input = Some(String::new());
                    }
                }
                KeyCode::Char('g') => app.go().await,
                KeyCode::Char('R') => app.release().await,
                KeyCode::Char('e') => {
                    // Hand the terminal back for the duration of $EDITOR, then take it
                    // again. Without this the editor draws into the alternate screen and
                    // both fight over the cursor.
                    disable_raw_mode()?;
                    execute!(term.backend_mut(), LeaveAlternateScreen)?;
                    app.edit_spec().await;
                    enable_raw_mode()?;
                    execute!(term.backend_mut(), EnterAlternateScreen)?;
                    term.clear()?;
                }
                _ => {}
            }
        }

        if last.elapsed() >= REFRESH {
            app.reload().await;
            last = Instant::now();
        }
    }
}

impl App {
    fn current(&self) -> Option<&serde_json::Value> {
        self.issues.get(self.sel.selected().unwrap_or(0))
    }

    fn current_id(&self) -> Option<u64> {
        self.current()?["id"].as_u64()
    }

    fn move_sel(&mut self, by: i32) {
        if self.issues.is_empty() {
            return;
        }
        let cur = self.sel.selected().unwrap_or(0) as i32;
        let next = (cur + by).clamp(0, self.issues.len() as i32 - 1);
        self.sel.select(Some(next as usize));
    }

    async fn reload(&mut self) {
        // Authenticated, like every other call: `/api/state` only reports `who` to a
        // request that proves it may write, so an unauthenticated poll always reads back
        // as "not signed in" however good the token is.
        let Ok(r) = self.auth(self.http.get(format!("{}/api/state", self.base))).send().await else {
            return;
        };
        let Ok(v) = r.json::<serde_json::Value>().await else { return };
        let mut issues: Vec<serde_json::Value> =
            v["world"]["issues"].as_object().map(|m| m.values().cloned().collect()).unwrap_or_default();
        issues.sort_by_key(|i| i["id"].as_u64().unwrap_or(0));
        self.issues = issues;
        self.state = v;
        if let Some(s) = self.sel.selected()
            && s >= self.issues.len()
        {
            self.sel.select(Some(self.issues.len().saturating_sub(1)));
        }
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        rb.header("X-Lazyman-Token", &self.token).header("X-Lazyman-Who", &self.who)
    }

    async fn post(&mut self, path: String, body: Option<serde_json::Value>) {
        let mut rb = self.auth(self.http.post(format!("{}{path}", self.base)));
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        self.msg = match rb.send().await {
            Ok(r) if r.status().is_success() => "ok".into(),
            Ok(r) => {
                let code = r.status();
                format!("{code}: {}", r.text().await.unwrap_or_default().lines().next().unwrap_or(""))
            }
            Err(e) => format!("{e}"),
        };
        self.reload().await;
    }

    /// Tab-complete the `@word` being typed, against the paths in the daemon's clone.
    ///
    /// The same endpoint the shell completion calls — the paths live in the container, not
    /// on this machine, so there is nothing local to complete against and no second
    /// implementation to keep in step.
    async fn complete_path(&mut self, buf: &str) {
        let Some(at) = buf.rfind('@') else {
            self.msg = "type @ first to complete a path".into();
            return;
        };
        let (head, needle) = buf.split_at(at + 1);
        if needle.contains(' ') {
            return;
        }

        let hits: Vec<String> = match self
            .http
            .get(format!("{}/api/paths", self.base))
            .query(&[("q", needle)])
            .send()
            .await
        {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(e) => {
                self.msg = format!("{e}");
                return;
            }
        };

        match hits.len() {
            0 => self.msg = format!("no path matches {needle:?}"),
            1 => {
                self.input = Some(format!("{head}{} ", hits[0]));
                self.msg.clear();
            }
            _ => {
                // Fill in as far as every candidate agrees, then show the choices — the
                // behaviour a shell has, rather than guessing at one of them.
                let common = hits.iter().skip(1).fold(hits[0].clone(), |acc, h| {
                    let n = acc.chars().zip(h.chars()).take_while(|(a, b)| a == b).count();
                    acc.chars().take(n).collect()
                });
                if common.len() > needle.len() {
                    self.input = Some(format!("{head}{common}"));
                }
                self.msg = format!(
                    "{} matches: {}{}",
                    hits.len(),
                    hits.iter().take(4).map(String::as_str).collect::<Vec<_>>().join("  "),
                    if hits.len() > 4 { " …" } else { "" }
                );
            }
        }
    }

    async fn send_chat(&mut self, text: &str) {
        let Some(id) = self.current_id() else { return };
        if text.trim().is_empty() {
            return;
        }
        self.post(format!("/api/chat/{id}"), Some(serde_json::json!({ "message": text }))).await;
    }

    async fn go(&mut self) {
        let Some(id) = self.current_id() else { return };
        self.post(format!("/api/go/{id}"), None).await;
    }

    /// Release a quarantined issue. `chat` is the only way out by design, so this sends
    /// the same thing the CLI would rather than inventing a second path.
    async fn release(&mut self) {
        let Some(id) = self.current_id() else { return };
        self.post(
            format!("/api/chat/{id}"),
            Some(serde_json::json!({ "message": format!("Released from quarantine by {}. Try again.", self.who) })),
        )
        .await;
    }

    /// Edit the spec in `$EDITOR`, then PUT it with the version it was fetched at — so
    /// conflict detection is the same code path the browser uses.
    async fn edit_spec(&mut self) {
        let Some(id) = self.current_id() else { return };
        let url = format!("{}/api/spec/{id}", self.base);

        let fetched = match self.auth(self.http.get(&url)).send().await {
            Ok(r) if r.status().is_success() => r.json::<serde_json::Value>().await.ok(),
            Ok(r) => {
                self.msg = format!("{}: {}", r.status(), r.text().await.unwrap_or_default());
                return;
            }
            Err(e) => {
                self.msg = format!("{e}");
                return;
            }
        };
        let Some(fetched) = fetched else { return };
        let version = fetched["version"].as_u64().unwrap_or(0);
        let before = fetched["md"].as_str().unwrap_or("").to_string();

        let path = std::env::temp_dir().join(format!("lazyman-{id}.md"));
        if std::fs::write(&path, &before).is_err() {
            self.msg = "could not write a temp file".into();
            return;
        }
        let editor = std::env::var("EDITOR").or_else(|_| std::env::var("VISUAL")).unwrap_or_else(|_| "vi".into());
        let _ = io::stdout().flush();
        let ran = std::process::Command::new(&editor).arg(&path).status();
        if !matches!(ran, Ok(st) if st.success()) {
            self.msg = format!("{editor} exited without saving");
            return;
        }
        let after = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);

        if after == before {
            self.msg = "unchanged".into();
            return;
        }
        let resp = self
            .auth(self.http.put(&url))
            .json(&serde_json::json!({ "base_version": version, "md": after }))
            .send()
            .await;
        self.msg = match resp {
            Ok(r) if r.status().is_success() => format!("saved — re-planning #{id}"),
            Ok(r) if r.status() == reqwest::StatusCode::CONFLICT => {
                "the spec moved while you were editing; press e again to start from the current text".into()
            }
            Ok(r) => format!("{}: {}", r.status(), r.text().await.unwrap_or_default()),
            Err(e) => format!("{e}"),
        };
        self.reload().await;
    }
}

fn state_colour(state: &str) -> Color {
    match state {
        "PrOpen" | "PlanOk" => Color::Green,
        "AwaitingClient" | "AwaitingPlan" => Color::Yellow,
        "VerifyFailed" | "Quarantined" => Color::Red,
        _ => Color::Cyan,
    }
}

fn draw(f: &mut ratatui::Frame, app: &mut App) {
    let rows = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(6),
        Constraint::Length(10),
        Constraint::Length(1),
    ])
    .split(f.area());

    let editing = app.state["editing"].as_bool() == Some(true);
    let who = app.state["who"].as_str();
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("lazyman", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(format!(
                "  {} · cursor {} · {} issue(s)",
                app.state["forge"].as_str().unwrap_or("?").to_lowercase(),
                app.state["world"]["cursor"],
                app.issues.len()
            )),
            Span::styled(
                match (editing, who) {
                    (_, Some(w)) => format!(" · {w}"),
                    (true, None) => " · not signed in".into(),
                    (false, None) => " · editing disabled".into(),
                },
                Style::default().fg(Color::DarkGray),
            ),
        ]))
        .block(Block::default().borders(Borders::ALL)),
        rows[0],
    );

    let table_rows: Vec<Row> = app
        .issues
        .iter()
        .map(|i| {
            let state = i["state"].as_str().unwrap_or("?");
            let steps = i["steps"].as_array().map(|a| a.len()).unwrap_or(0);
            let pr = if steps > 1 {
                let open = i["steps"].as_array().unwrap().iter().filter(|s| !s["pr"].is_null()).count();
                format!("{open}/{steps} steps")
            } else if let Some(n) = i["pr"].as_u64() {
                format!("#{n}")
            } else {
                "—".into()
            };
            Row::new(vec![
                format!("#{}", i["id"]),
                i["title"].as_str().unwrap_or("").chars().take(46).collect(),
                state.to_string(),
                i["verdict"].as_str().unwrap_or("—").to_string(),
                pr,
                format!("v{}", i["spec_version"]),
            ])
            .style(Style::default().fg(state_colour(state)))
        })
        .collect();

    f.render_stateful_widget(
        Table::new(
            table_rows,
            [
                Constraint::Length(6),
                Constraint::Min(20),
                Constraint::Length(16),
                Constraint::Length(9),
                Constraint::Length(11),
                Constraint::Length(5),
            ],
        )
        .header(Row::new(vec!["issue", "title", "state", "verdict", "pr", "spec"]).style(Style::default().fg(Color::DarkGray)))
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .block(Block::default().borders(Borders::ALL).title(" queue ")),
        rows[1],
        &mut app.sel,
    );

    // Whatever the model is doing on the selected issue.
    let id = app.current_id();
    let lines: Vec<ListItem> = id
        .and_then(|id| app.state["activity"][id.to_string()].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .rev()
        .take(8)
        .rev()
        .map(|l| ListItem::new(l.as_str().unwrap_or("").to_string()))
        .collect();
    let title = id.map(|i| format!(" #{i} · activity ")).unwrap_or_else(|| " activity ".into());
    f.render_widget(
        List::new(if lines.is_empty() {
            vec![ListItem::new(Span::styled("nothing running", Style::default().fg(Color::DarkGray)))]
        } else {
            lines
        })
        .block(Block::default().borders(Borders::ALL).title(title)),
        rows[2],
    );

    let footer = match app.input.as_deref() {
        Some(buf) => Line::from(vec![
            Span::styled("chat> ", Style::default().fg(Color::Yellow)),
            Span::raw(buf),
            Span::styled("▏", Style::default().fg(Color::Yellow)),
        ]),
        None if !app.msg.is_empty() => Line::from(Span::styled(
            app.msg.clone(),
            Style::default().fg(Color::DarkGray),
        )),
        None => Line::from(Span::styled(
            "e edit spec   c chat (tab completes @paths)   g go   R release   q quit",
            Style::default().fg(Color::DarkGray),
        )),
    };
    f.render_widget(Paragraph::new(footer), rows[3]);
}
