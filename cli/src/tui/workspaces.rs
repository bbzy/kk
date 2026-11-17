use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Text;

use super::command::Request;
use super::overlay;
use super::overlay::Outcome;
use super::render::Display;
use super::theme::Theme;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Workspace {
    name: String,
    root: Option<String>,
    current: bool,
    change: String,
    commit: String,
    description: String,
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
    message: Vec<String>,
    confirm: bool,
    scroll: usize,
}

#[derive(Clone, Debug)]
pub struct Dialog {
    pub id: u64,
    rows: Vec<Workspace>,
    cursor: usize,
    loaded: bool,
    busy: bool,
    confirmation: Option<Confirmation>,
    status: String,
}

pub fn list() -> Request {
    let template = r#""[" ++ json(name) ++ "," ++ json(root) ++ "," ++ json(current_workspace) ++ "," ++ json(stringify(target.change_id().shortest())) ++ "," ++ json(target.commit_id().short()) ++ "," ++ json(target.description().first_line()) ++ "]\n""#;
    Request::new(
        "workspace",
        [
            "list",
            "--ignore-working-copy",
            "--color",
            "never",
            "--template",
            template,
        ],
    )
}

fn parse(bytes: &[u8]) -> Result<Vec<Workspace>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, root, current, change, commit, description) =
                serde_json::from_str::<(String, Option<String>, bool, String, String, String)>(
                    line,
                )
                .map_err(|error| format!("Cannot read workspace list: {error}"))?;
            Ok(Workspace {
                name,
                root,
                current,
                change,
                commit,
                description,
            })
        })
        .collect()
}

impl Dialog {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            rows: Vec::new(),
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
            Ok(rows) => {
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
                    "Prune registrations for all missing workspaces?".into(),
                    "Missing directories or .kk directories qualify.".into(),
                    "Temporarily unmounted workspaces may appear missing.".into(),
                    "Existing files are preserved; cleared paths cannot be undone.".into(),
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
                    Action::Remove => ("remove", vec![
                        "The entire directory will be deleted.".into(),
                        "Tracked changes are snapshotted according to kk workspace remove rules.".into(),
                        "Ignored files are lost; undo cannot restore deleted files.".into(),
                    ]),
                    Action::Forget => ("forget", vec![
                        "Stop tracking this workspace's working-copy commit.".into(),
                        "Files on disk are preserved.".into(),
                    ]),
                    Action::Prune => unreachable!(),
                };
                let mut message = vec![
                    format!("{command} workspace {:?}?", row.name),
                    row.root
                        .as_deref()
                        .unwrap_or("(unknown path)")
                        .escape_debug()
                        .to_string(),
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
        let frame = overlay::center(
            area,
            110,
            usize::from(area.height.saturating_sub(4)).min(26),
        );
        let content = overlay::border(display, area, frame, "workspaces", theme, 150, true);
        let normal = theme.style("workspaces", "picker", "text", false);
        let dimmed = theme.style("workspaces", "picker", "dimmed", false);
        let title = theme.style("workspaces", "picker", "title", false);
        let selected = theme.selection("workspaces", "picker", "", true);
        let mut lines = vec![Line::styled("Workspaces", title)];
        if let Some(confirmation) = &self.confirmation {
            let mut message = Vec::new();
            for line in &confirmation.message {
                for part in line.lines() {
                    message.extend(super::render::wrap(
                        Line::styled(part.to_owned(), normal),
                        usize::from(content.width).max(1),
                    ));
                }
            }
            let available = usize::from(content.height).saturating_sub(3);
            let start = confirmation
                .scroll
                .min(message.len().saturating_sub(available));
            lines.extend(message.into_iter().skip(start).take(available));
            lines.push(Line::styled(
                if confirmation.confirm {
                    "  [ Confirm ]    Cancel"
                } else {
                    "    Confirm    [ Cancel ]"
                },
                selected,
            ));
            lines.push(Line::styled(
                "←/→: choose · Enter: apply · Esc: cancel · PgUp/PgDn: scroll",
                dimmed,
            ));
        } else {
            lines.push(Line::styled(
                "j/k: select · d: delete · f: forget · p: prune · Ctrl+R: refresh · Esc/q: close",
                dimmed,
            ));
            let available = usize::from(content.height).saturating_sub(4) / 3;
            let start = self.cursor.saturating_sub(available.saturating_sub(1));
            for (index, row) in self.rows.iter().enumerate().skip(start).take(available) {
                let style = if index == self.cursor {
                    selected
                } else {
                    normal
                };
                lines.push(Line::styled(
                    format!(
                        "{} {}{}",
                        if index == self.cursor { ">" } else { " " },
                        row.name.escape_debug(),
                        if row.current { " (current)" } else { "" }
                    ),
                    style,
                ));
                lines.push(Line::styled(
                    format!(
                        "  {}",
                        row.root
                            .as_deref()
                            .unwrap_or("(unknown path)")
                            .escape_debug()
                    ),
                    dimmed,
                ));
                lines.push(Line::styled(
                    format!(
                        "  {} {} {}",
                        row.change,
                        row.commit,
                        row.description.escape_debug()
                    ),
                    style,
                ));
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
