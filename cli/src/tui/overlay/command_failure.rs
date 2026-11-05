use std::path::PathBuf;

use ansi_to_tui::IntoText as _;

use super::*;

#[derive(Clone, Debug)]
pub struct CommandFailure {
    pub workspace: PathBuf,
    pub retry: Option<Request>,
    pub retry_label: &'static str,
    retry_flag: &'static str,
    pub(super) message: String,
    pub(super) scroll: usize,
    body: Rect,
    rows: Vec<(usize, usize)>,
    selection: Option<(usize, usize)>,
    dragging: bool,
    pub(crate) feedback: String,
}

impl CommandFailure {
    pub fn dialog(id: u64, workspace: PathBuf, request: Request, error: &str) -> Option<Overlay> {
        let plain = error
            .as_bytes()
            .into_text()
            .map(|text| {
                text.lines
                    .iter()
                    .map(|line| {
                        line.spans
                            .iter()
                            .map(|span| span.content.as_ref())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|_| error.to_owned());
        let error = plain.as_str();
        let rejection = error.lines().find_map(|line| {
            line.strip_prefix("Error: Won't push commit ")
                .and_then(|line| line.split_once(" since it "))
                .map(|(_, reason)| reason)
        });
        let bookmark_rejection = request.command == "bookmark"
            && matches!(
                request.arguments.first().and_then(|arg| arg.to_str()),
                Some("set" | "move")
            )
            && error.lines().any(|line| {
                line.starts_with("Error: Refusing to move bookmark backwards or sideways: ")
            });
        let (title, retry_label, retry_flag, can_retry) = if request.command == "push" {
            (
                "Push failed",
                "Allow empty descriptions and retry",
                "--allow-empty-description",
                rejection == Some("has no description"),
            )
        } else if bookmark_rejection {
            (
                "Bookmark move failed",
                "Allow backwards or sideways move and retry",
                "--allow-backwards",
                !request
                    .arguments
                    .iter()
                    .take_while(|arg| *arg != "--")
                    .any(|arg| arg == "-B"),
            )
        } else {
            return None;
        };
        let retry = (can_retry
            && !request
                .arguments
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == retry_flag))
        .then(|| {
            let mut request = request;
            let index = request
                .arguments
                .iter()
                .position(|arg| arg == "--")
                .unwrap_or(request.arguments.len());
            request.arguments.insert(index, retry_flag.into());
            request
        });
        let mut options = vec!["Close".to_owned()];
        if retry.is_some() {
            options = vec!["Cancel".into(), retry_label.into()];
        }
        Some(Overlay::Choose(Choice {
            id,
            title: title.into(),
            visible: (0..options.len()).collect(),
            options,
            cursor: 0,
            ordered: false,
            filtering: false,
            input: Input::new("", false),
            list: List::default(),
            ensure_visible: true,
            command_failure: Some(Self {
                workspace,
                retry,
                retry_label,
                retry_flag,
                message: error.into(),
                scroll: 0,
                body: Rect::default(),
                rows: Vec::new(),
                selection: None,
                dragging: false,
                feedback: String::new(),
            }),
        }))
    }
    pub(crate) fn copy_text(&self, all: bool) -> Option<String> {
        if all {
            return Some(self.message.clone());
        }
        let (a, b) = self.selection?;
        (a != b).then(|| self.message[a.min(b)..a.max(b)].to_owned())
    }

    fn position(&self, x: u16, y: u16) -> usize {
        let row = usize::from(y.saturating_sub(self.body.y))
            .min(usize::from(self.body.height.saturating_sub(1)))
            + self.scroll;
        let Some(&(start, end)) = self.rows.get(row) else {
            return self.message.len();
        };
        let column = usize::from(x.saturating_sub(self.body.x));
        let mut width = 0;
        for (offset, ch) in self.message[start..end].char_indices() {
            width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if width > column {
                return start + offset;
            }
        }
        end
    }

    pub(crate) fn mouse_event(&mut self, event: crossterm::event::MouseEvent) -> bool {
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEventKind;
        match event.kind {
            MouseEventKind::Down(MouseButton::Left)
                if self.body.contains((event.column, event.row).into()) =>
            {
                let offset = self.position(event.column, event.row);
                self.selection = Some((offset, offset));
                self.dragging = true;
                true
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                let offset = self.position(event.column, event.row);
                if let Some((_, end)) = &mut self.selection {
                    *end = offset;
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) if self.dragging => {
                self.dragging = false;
                true
            }
            _ => false,
        }
    }
}

impl Choice {
    pub(super) fn render_command_failure<M: Clone>(
        &mut self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        message: impl Fn(Hit) -> M,
    ) {
        let failure = self.command_failure.as_mut().unwrap();
        let frame = center(area, 90, 20);
        let content = border(display, area, frame, "choose", theme, 210, true);
        let style = theme.style("choose", "", "text", false);
        let title = theme.style("choose", "", "title", false);
        display.text(
            Rect::new(content.x, content.y, content.width, 1),
            Text::styled(
                format!("{}  [Ctrl+C: selection / Ctrl+A: all]", self.title),
                title,
            ),
            211,
            false,
        );
        let body = Rect::new(
            content.x,
            content.y.saturating_add(1),
            content.width,
            content.height.saturating_sub(self.options.len() as u16 + 2),
        );
        failure.body = body;
        failure.rows.clear();
        let mut start = 0;
        let mut width = 0;
        for (offset, ch) in failure.message.char_indices() {
            if ch == '\n' {
                failure.rows.push((start, offset));
                start = offset + 1;
                width = 0;
                continue;
            }
            let next = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if width + next > usize::from(body.width.max(1)) && offset > start {
                failure.rows.push((start, offset));
                start = offset;
                width = 0;
            }
            width += next;
        }
        failure.rows.push((start, failure.message.len()));
        let lines: Vec<Line<'static>> = failure
            .rows
            .iter()
            .map(|&(start, end)| {
                Line::from(
                    failure.message[start..end]
                        .char_indices()
                        .map(|(offset, ch)| {
                            let selected = failure.selection.is_some_and(|(a, b)| {
                                (a.min(b)..a.max(b)).contains(&(start + offset))
                            });
                            Span::styled(
                                ch.to_string(),
                                if selected {
                                    style.add_modifier(ratatui::style::Modifier::REVERSED)
                                } else {
                                    style
                                },
                            )
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        failure.scroll = failure
            .scroll
            .min(lines.len().saturating_sub(usize::from(body.height)));
        display.text(
            body,
            Text::from(lines.into_iter().skip(failure.scroll).collect::<Vec<_>>()),
            211,
            false,
        );
        display.interact(body, 212, true, true, Some(message(Hit::Scroll)));
        let footer = if !failure.feedback.is_empty() {
            failure.feedback.clone()
        } else if failure.retry.is_some() {
            format!("Add {} and retry?", failure.retry_flag)
        } else {
            String::new()
        };
        display.text(
            Rect::new(body.x, body.y.saturating_add(body.height), body.width, 1),
            Text::styled(footer, style),
            211,
            false,
        );
        for (index, option) in self.options.iter().enumerate() {
            let row = Rect::new(
                content.x,
                body.y
                    .saturating_add(body.height)
                    .saturating_add(index as u16 + 1),
                content.width,
                1,
            )
            .intersection(content);
            let style = theme.selection("choose", "", "", self.cursor == index);
            display.text(row, Text::styled(option.clone(), style), 211, false);
            display.interact(row, 212, true, false, Some(message(Hit::Choice(index))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_uses_plain_text_offsets_and_preserves_newlines() {
        let Overlay::Choose(mut dialog) = CommandFailure::dialog(
            1,
            PathBuf::new(),
            Request::new("push", [] as [&str; 0]),
            "\x1b[31mError: 中文\x1b[0m\nsecond line",
        )
        .unwrap() else {
            panic!("expected failure dialog")
        };
        let failure = dialog.command_failure.as_mut().unwrap();
        assert_eq!(failure.copy_text(true).unwrap(), "Error: 中文\nsecond line");
        assert_eq!(failure.copy_text(false), None);
        failure.selection = Some(("Error: 中文\nsecond".len(), "Error: ".len()));
        assert_eq!(failure.copy_text(false).unwrap(), "中文\nsecond");
        failure.selection = Some((0, 0));
        assert_eq!(failure.copy_text(false), None);
    }

    #[test]
    fn mouse_positions_respect_wide_characters_and_scroll() {
        let Overlay::Choose(mut dialog) = CommandFailure::dialog(
            1,
            PathBuf::new(),
            Request::new("push", [] as [&str; 0]),
            "中a\nbc",
        )
        .unwrap() else {
            panic!("expected failure dialog")
        };
        let failure = dialog.command_failure.as_mut().unwrap();
        failure.body = Rect::new(10, 5, 5, 2);
        failure.rows = vec![(0, 4), (5, 7)];
        assert_eq!(failure.position(11, 5), 0);
        assert_eq!(failure.position(12, 5), 3);
        assert_eq!(failure.position(11, 6), 6);
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::empty(),
        };
        assert!(failure.mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), 11, 6)));
        assert!(failure.mouse_event(mouse(MouseEventKind::Drag(MouseButton::Left), 10, 5)));
        assert_eq!(failure.copy_text(false).unwrap(), "中a\nb");
        assert!(failure.mouse_event(mouse(MouseEventKind::Up(MouseButton::Left), 10, 5)));
        assert!(!failure.mouse_event(mouse(MouseEventKind::Down(MouseButton::Left), 1, 1)));
        failure.scroll = 1;
        assert_eq!(failure.position(10, 5), 5);
    }
}
