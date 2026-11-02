use std::path::PathBuf;

use ansi_to_tui::IntoText as _;

use super::*;

#[derive(Clone, Debug)]
pub struct CommandFailure {
    pub workspace: PathBuf,
    pub retry: Option<Request>,
    pub retry_label: &'static str,
    retry_flag: &'static str,
    message: String,
    pub(super) scroll: usize,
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
            }),
        }))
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
            Text::styled(self.title.clone(), title),
            211,
            false,
        );
        let body = Rect::new(
            content.x,
            content.y.saturating_add(1),
            content.width,
            content.height.saturating_sub(self.options.len() as u16 + 1),
        );
        let text = if failure.retry.is_some() {
            format!(
                "{}\n\nAdd {} and retry?",
                failure.message, failure.retry_flag
            )
        } else {
            failure.message.clone()
        };
        let lines: Vec<Line<'static>> = text
            .lines()
            .flat_map(|line| {
                textwrap::wrap(line, usize::from(body.width.max(1)))
                    .into_iter()
                    .map(|line| Line::styled(line.into_owned(), style))
                    .collect::<Vec<_>>()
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
        for (index, option) in self.options.iter().enumerate() {
            let row = Rect::new(
                content.x,
                body.y
                    .saturating_add(body.height)
                    .saturating_add(index as u16),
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
