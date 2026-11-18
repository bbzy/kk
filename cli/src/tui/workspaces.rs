use ansi_to_tui::IntoText as _;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;

use super::command::Request;
use super::overlay;
use super::overlay::Outcome;
use super::render::Display;
use super::theme::Theme;

#[derive(Clone, Debug)]
struct Workspace {
    name: String,
    root: Option<String>,
    current: bool,
    commit: String,
    parents: Vec<String>,
    display: Text<'static>,
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Remove,
    Forget,
    Prune,
}

#[derive(Clone, Debug)]
struct Confirmation {
    request: Request,
    message: Vec<(&'static str, String)>,
    confirm: bool,
    scroll: usize,
}

#[derive(Clone, Debug)]
pub struct Dialog {
    pub id: u64,
    rows: Vec<Workspace>,
    selected_commit: Option<String>,
    cursor: usize,
    loaded: bool,
    busy: bool,
    confirmation: Option<Confirmation>,
    status: String,
}

pub fn list(template: &str) -> Request {
    let template = format!(
        r#"json(name) ++ "\0" ++ json(root) ++ "\0" ++ json(current_workspace)
            ++ "\0" ++ json(target.commit_id())
            ++ "\0" ++ json(target.parents().map(|parent| stringify(parent.commit_id())))
            ++ "\0" ++ ({template}) ++ "\0""#
    );
    Request::new(
        "workspace",
        [
            "list",
            "--ignore-working-copy",
            "--color",
            "always",
            "--template",
            &template,
        ],
    )
}

fn parse(bytes: &[u8]) -> Result<Vec<Workspace>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let fields: Vec<_> = text.split_terminator('\0').collect();
    if fields.len() % 6 != 0 || (!text.is_empty() && !text.ends_with('\0')) {
        return Err("Cannot read workspace list: incomplete entry".into());
    }

    fields
        .chunks_exact(6)
        .map(|fields| {
            let plain = |value: &str| {
                value
                    .into_text()
                    .map(|text| text.to_string())
                    .map_err(|error| error.to_string())
            };
            let mut display = fields[5]
                .as_bytes()
                .into_text()
                .map_err(|error| error.to_string())?;
            while display.lines.last().is_some_and(|line| line.width() == 0) {
                display.lines.pop();
            }
            if display.lines.is_empty() {
                display.lines.push(Line::default());
            }

            Ok(Workspace {
                name: serde_json::from_str(&plain(fields[0])?)
                    .map_err(|error| format!("Cannot read workspace name: {error}"))?,
                root: serde_json::from_str(&plain(fields[1])?)
                    .map_err(|error| format!("Cannot read workspace path: {error}"))?,
                current: serde_json::from_str(&plain(fields[2])?)
                    .map_err(|error| format!("Cannot read workspace marker: {error}"))?,
                commit: serde_json::from_str(&plain(fields[3])?)
                    .map_err(|error| format!("Cannot read workspace commit: {error}"))?,
                parents: serde_json::from_str(&plain(fields[4])?)
                    .map_err(|error| format!("Cannot read workspace parents: {error}"))?,
                display,
            })
        })
        .collect()
}

impl Dialog {
    pub fn new(id: u64, selected_commit: Option<String>) -> Self {
        Self {
            id,
            rows: Vec::new(),
            selected_commit,
            cursor: 0,
            loaded: false,
            busy: false,
            confirmation: None,
            status: String::new(),
        }
    }

    pub fn scope(&self) -> &'static str {
        if self.confirmation.is_some() {
            "workspaces.confirmation"
        } else {
            "workspaces"
        }
    }

    pub fn loading(&mut self, id: u64) {
        self.id = id;
        self.loaded = false;
    }

    pub fn received(&mut self, result: Result<Vec<u8>, String>) {
        match result.and_then(|bytes| parse(&bytes)) {
            Ok(mut rows) => {
                if let Some(commit) = &self.selected_commit {
                    rows.sort_by_key(|row| {
                        if &row.commit == commit {
                            0
                        } else if row.parents.contains(commit) {
                            1
                        } else {
                            2
                        }
                    });
                }

                let selected = self.rows.get(self.cursor).map(|row| &row.name);
                self.cursor = selected
                    .and_then(|name| rows.iter().position(|row| &row.name == name))
                    .unwrap_or(self.cursor.min(rows.len().saturating_sub(1)));
                self.rows = rows;
                self.loaded = true;
            }
            Err(error) => {
                self.loaded = false;
                self.status = error;
            }
        }
    }

    pub fn completed(&mut self, result: Result<Vec<u8>, String>) {
        self.busy = false;
        self.status = match result {
            Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
            Err(error) => error,
        };
    }

    pub fn action(&mut self, action: &str) -> Outcome {
        if self.busy {
            return Outcome::Changed;
        }

        if let Some(confirmation) = &mut self.confirmation {
            match action {
                "workspaces.cancel" | "ui.cancel" => self.confirmation = None,
                "workspaces.prev" | "workspaces.next" => {
                    confirmation.confirm = !confirmation.confirm;
                }
                "workspaces.page_up" => confirmation.scroll = confirmation.scroll.saturating_sub(5),
                "workspaces.page_down" => {
                    confirmation.scroll = confirmation.scroll.saturating_add(5);
                }
                "workspaces.apply" => {
                    if confirmation.confirm {
                        let request = confirmation.request.clone();
                        self.confirmation = None;
                        self.busy = true;
                        return Outcome::ExecuteMenu {
                            request,
                            id: self.id,
                            close: false,
                        };
                    }
                    self.confirmation = None;
                }
                _ => return Outcome::Unhandled,
            }
            return Outcome::Changed;
        }

        match action {
            "workspaces.cancel" | "ui.cancel" => return Outcome::Close(None),
            "workspaces.refresh" => {
                self.status.clear();
                return Outcome::RefreshWorkspaces;
            }
            "workspaces.page_up" => self.cursor = self.cursor.saturating_sub(5),
            "workspaces.page_down" => {
                self.cursor = (self.cursor + 5).min(self.rows.len().saturating_sub(1));
            }
            "workspaces.prev" => self.cursor = self.cursor.saturating_sub(1),
            "workspaces.next" => {
                self.cursor = (self.cursor + 1).min(self.rows.len().saturating_sub(1));
            }
            "workspaces.remove" if self.loaded => self.prepare(Action::Remove),
            "workspaces.forget" if self.loaded => self.prepare(Action::Forget),
            "workspaces.prune" if self.loaded => self.prepare(Action::Prune),
            "workspaces.remove" | "workspaces.forget" | "workspaces.prune" => {}
            _ => return Outcome::Unhandled,
        }
        Outcome::Changed
    }

    fn prepare(&mut self, action: Action) {
        let (request, message) = match action {
            Action::Prune => (
                Request::new("workspace", ["prune"]),
                vec![
                    (
                        "text",
                        "Prune registrations for all missing workspaces?".into(),
                    ),
                    ("", "Missing directories or .kk directories qualify.".into()),
                    (
                        "",
                        "Temporarily unmounted workspaces may appear missing.".into(),
                    ),
                    (
                        "error",
                        "Existing files are preserved; cleared paths cannot be undone.".into(),
                    ),
                ],
            ),
            Action::Remove | Action::Forget => {
                let Some(row) = self.rows.get(self.cursor) else {
                    return;
                };
                if row.current {
                    self.status = "Cannot remove or forget the current workspace.".into();
                    return;
                }

                let (command, explanation) = match action {
                    Action::Remove => ("remove", Vec::new()),
                    Action::Forget => (
                        "forget",
                        vec![
                            (
                                "",
                                "Stop tracking this workspace's working-copy commit.".into(),
                            ),
                            ("", "Files on disk are preserved.".into()),
                        ],
                    ),
                    Action::Prune => unreachable!(),
                };
                let mut message = vec![
                    ("text", format!("{command} workspace {:?}?", row.name)),
                    (
                        "",
                        row.root
                            .as_deref()
                            .unwrap_or("(unknown path)")
                            .escape_debug()
                            .to_string(),
                    ),
                ];
                message.extend(explanation);
                (
                    Request::new("workspace", [command, "--", &row.name]),
                    message,
                )
            }
        };
        self.status.clear();
        self.confirmation = Some(Confirmation {
            request,
            message,
            confirm: false,
            scroll: 0,
        });
    }

    pub fn render<M: Clone>(&self, display: &mut Display<M>, area: Rect, theme: &Theme) {
        let height = if self.confirmation.is_some() {
            usize::from(area.height.saturating_sub(4)).min(26)
        } else {
            (self
                .rows
                .iter()
                .map(|row| row.display.height().max(1))
                .sum::<usize>()
                + 4)
            .max(5)
            .min(usize::from(area.height.saturating_sub(4)))
        };
        let width = if self.confirmation.is_some() {
            110
        } else {
            self.rows
                .iter()
                .map(|row| row.display.width() + 4)
                .max()
                .unwrap_or(40)
                .max(40)
                .min(usize::from(area.width.saturating_sub(4)))
        };
        let frame = overlay::center(area, width, height);
        let content = overlay::border(display, area, frame, "workspaces", theme, 150, true);
        let normal = theme.style("workspaces", "picker", "text", false);
        let dimmed = theme.style("workspaces", "picker", "dimmed", false);
        let title = theme.style("workspaces", "picker", "title", false);
        let selected = theme.selection("workspaces", "picker", "", true);
        let mut lines = vec![Line::styled("Workspaces", title)];
        if let Some(confirmation) = &self.confirmation {
            let mut message = Vec::new();
            for (role, line) in &confirmation.message {
                let style = theme.style("workspaces", "confirmation", role, false);
                message.extend(super::render::wrap(
                    Line::styled(line.clone(), style),
                    usize::from(content.width).max(1),
                ));
            }
            let available = usize::from(content.height).saturating_sub(3);
            let start = confirmation
                .scroll
                .min(message.len().saturating_sub(available));
            lines.extend(message.into_iter().skip(start).take(available));
            let button = |selected, focused, unfocused| {
                let role = if selected { "" } else { "dimmed" };
                let style = theme.selection("workspaces", "confirmation", role, selected);
                Span::styled(if selected { focused } else { unfocused }, style)
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                button(confirmation.confirm, "[ Confirm ]", "  Confirm  "),
                Span::raw("  "),
                button(!confirmation.confirm, "[ Cancel ]", "  Cancel  "),
            ]));
            lines.push(Line::styled(
                "←/→: choose · Enter: apply · Esc: cancel · PgUp/PgDn: scroll",
                dimmed,
            ));
        } else {
            let available = usize::from(content.height).saturating_sub(2);
            let mut start = self.cursor;
            let mut used = self
                .rows
                .get(self.cursor)
                .map_or(0, |row| row.display.height().max(1));
            while start > 0 && used + self.rows[start - 1].display.height().max(1) <= available {
                start -= 1;
                used += self.rows[start].display.height().max(1);
            }
            for (index, row) in self.rows.iter().enumerate().skip(start) {
                if lines.len() > available {
                    break;
                }
                let style = if index == self.cursor {
                    selected
                } else {
                    normal
                };
                for (offset, line) in row.display.lines.iter().enumerate() {
                    if lines.len() > available {
                        break;
                    }
                    let mut spans = vec![Span::styled(
                        if index == self.cursor && offset == 0 {
                            "> "
                        } else {
                            "  "
                        },
                        style,
                    )];
                    spans.extend(line.spans.iter().cloned().map(|mut span| {
                        span.style = super::render::inherit_ansi(style, span.style);
                        span
                    }));
                    if index == self.cursor {
                        display.fill(
                            Rect::new(
                                content.x,
                                content.y.saturating_add(lines.len() as u16),
                                content.width,
                                1,
                            ),
                            " ",
                            selected,
                            151,
                        );
                    }
                    lines.push(Line::from(spans).style(style));
                }
            }
            if self.rows.is_empty() && self.loaded {
                lines.push(Line::styled("No registered workspaces.", dimmed));
            }
            if self.busy {
                lines.push(Line::styled("Executing workspace operation…", dimmed));
            } else if !self.loaded && self.status.is_empty() {
                lines.push(Line::styled("Loading…", dimmed));
            }
            for line in self.status.lines() {
                lines.push(Line::styled(line.to_owned(), normal));
            }
        }
        display.text(content, Text::from(lines), 152, true);
    }
}

#[cfg(test)]
mod tests;
