use std::path::PathBuf;

use ansi_to_tui::IntoText as _;

use super::*;
use crate::tui::render::wrap;

#[derive(Clone, Debug)]
pub struct CommandFailure {
    pub workspace: PathBuf,
    pub retry: Option<Request>,
    pub retry_label: &'static str,
    retry_flag: &'static str,
    message: Text<'static>,
    pub(super) scroll: usize,
}

impl CommandFailure {
    pub fn dialog(id: u64, workspace: PathBuf, request: Request, error: &str) -> Option<Overlay> {
        let message = error
            .as_bytes()
            .into_text()
            .unwrap_or_else(|_| Text::raw(error.to_owned()));
        let plain = message
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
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
                message,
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
            content.height.saturating_sub(self.options.len() as u16 + 2),
        );
        let lines: Vec<_> = failure
            .message
            .lines
            .iter()
            .cloned()
            .flat_map(|line| wrap(line, usize::from(body.width.max(1))))
            .collect();
        failure.scroll = failure
            .scroll
            .min(lines.len().saturating_sub(usize::from(body.height)));
        display.text(
            body,
            Text::from(lines.into_iter().skip(failure.scroll).collect::<Vec<_>>()).style(style),
            211,
            false,
        );
        display.interact(body, 212, false, true, Some(message(Hit::Scroll)));
        let footer = if failure.retry.is_some() {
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
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;

    use super::*;
    use crate::tui::render::MouseKind;
    use crate::tui::render::MouseResult;

    #[test]
    fn colored_errors_keep_retry_detection_and_styles_after_wrapping_and_scrolling() {
        let error = format!(
            "\x1b[31mError:\x1b[0m Won't push commit abc since it has no \
             description\n\x1b[33m{}\x1b[0m\n\x1b[34mHint: describe the commit\x1b[0m",
            "中文 long diagnostic ".repeat(100),
        );
        let mut overlay = CommandFailure::dialog(
            1,
            PathBuf::new(),
            Request::new("push", [] as [&str; 0]),
            &error,
        )
        .unwrap();
        let theme = Theme::parse("text = { fg = 'white' }", true).unwrap();
        let area = Rect::new(0, 0, 60, 30);
        let mut display = Display::default();
        overlay.render(&mut display, area, &theme, |hit| hit);
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("Push failed"));
        assert!(text.contains("Allow empty descriptions and retry"));
        assert!(!text.contains("Ctrl+C"));
        assert!(!text.contains("Ctrl+A"));
        assert!(
            buffer
                .content
                .iter()
                .any(|cell| cell.symbol() == "E" && cell.fg == Color::Red)
        );
        assert!(
            buffer
                .content
                .iter()
                .any(|cell| cell.symbol() == "中" && cell.fg == Color::Yellow)
        );

        let index = buffer
            .content
            .iter()
            .position(|cell| cell.symbol() == "中")
            .unwrap();
        let x = index as u16 % area.width;
        let y = index as u16 / area.width;
        assert!(matches!(
            display.mouse(x, y, MouseKind::Scroll),
            MouseResult::Message(Hit::Scroll)
        ));
        assert!(!matches!(
            display.mouse(x, y, MouseKind::Click),
            MouseResult::Message(_)
        ));
        assert!(matches!(
            overlay.mouse(Hit::Scroll, 10_000),
            Outcome::Changed
        ));
        let mut display = Display::default();
        overlay.render(&mut display, area, &theme, |hit| hit);
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("Hint: describe the commit"));
        assert!(
            buffer
                .content
                .iter()
                .any(|cell| cell.symbol() == "H" && cell.fg == Color::Blue)
        );
        let Overlay::Choose(dialog) = &overlay else {
            panic!("expected failure dialog")
        };
        assert!(dialog.command_failure.as_ref().unwrap().scroll > 0);
        assert!(
            matches!(overlay.mouse(Hit::Choice(1), 0), Outcome::Close(Some(label)) if label == "Allow empty descriptions and retry")
        );
    }

    #[test]
    fn failure_dialog_leaves_copy_keys_to_the_terminal() {
        let mut overlay = CommandFailure::dialog(
            1,
            PathBuf::new(),
            Request::new("push", [] as [&str; 0]),
            "Error: push failed",
        )
        .unwrap();
        for character in ['a', 'c'] {
            let (effect, outcome) = overlay.key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL),
                80,
            );
            assert_eq!(effect, input::Effect::None);
            assert!(matches!(outcome, Outcome::Unhandled));
        }
        let (_, outcome) = overlay.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), 80);
        assert!(matches!(outcome, Outcome::Changed));
        let Overlay::Choose(dialog) = &overlay else {
            panic!("expected failure dialog")
        };
        assert_eq!(dialog.command_failure.as_ref().unwrap().scroll, 10);
    }
}
