use std::path::PathBuf;

use ansi_to_tui::IntoText as _;

use super::*;

#[derive(Clone, Debug)]
pub struct PushFailure {
    pub workspace: PathBuf,
    pub retry: Option<Request>,
    message: String,
    pub(super) scroll: usize,
}

impl PushFailure {
    pub fn dialog(id: u64, workspace: PathBuf, request: Request, error: &str) -> Overlay {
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
        let retry = (rejection == Some("has no description")
            && !request
                .arguments
                .iter()
                .any(|arg| arg == "--allow-empty-description"))
        .then(|| {
            let mut request = request;
            let index = request
                .arguments
                .iter()
                .position(|arg| arg == "--")
                .unwrap_or(request.arguments.len());
            request
                .arguments
                .insert(index, "--allow-empty-description".into());
            request
        });
        let mut options = vec!["Close".to_owned()];
        if retry.is_some() {
            options = vec!["Cancel".into(), "Allow empty descriptions and retry".into()];
        }
        Overlay::Choose(Choice {
            id,
            title: "Push failed".into(),
            visible: (0..options.len()).collect(),
            options,
            cursor: 0,
            ordered: false,
            filtering: false,
            input: Input::new("", false),
            list: List::default(),
            ensure_visible: true,
            push_failure: Some(Self {
                workspace,
                retry,
                message: error.into(),
                scroll: 0,
            }),
        })
    }
}

impl Choice {
    pub(super) fn render_push_failure<M: Clone>(
        &mut self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        message: impl Fn(Hit) -> M,
    ) {
        let failure = self.push_failure.as_mut().unwrap();
        let frame = center(area, 90, 20);
        let content = border(display, area, frame, "choose", theme, 210, true);
        let style = theme.style("choose", "", "text", false);
        let title = theme.style("choose", "", "title", false);
        display.text(
            Rect::new(content.x, content.y, content.width, 1),
            Text::styled("Push failed", title),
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
                "{}\n\nAdd --allow-empty-description and retry?",
                failure.message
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
