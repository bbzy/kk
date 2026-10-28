use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use tokio::sync::oneshot;
use unicode_width::UnicodeWidthStr as _;

use super::askpass::Prompt;
use super::input::Input;
use super::render::Display;
use super::theme::Theme;

pub struct Password {
    pub id: u64,
    pub input: Input,
    prompt: String,
    response: oneshot::Sender<Option<String>>,
}

impl Password {
    pub fn new(prompt: Prompt) -> Self {
        let mut input = Input::new("", false);
        input.password = prompt.secret;
        Self {
            id: prompt.id,
            input,
            prompt: prompt.text,
            response: prompt.response,
        }
    }

    pub fn submit(self, apply: bool) {
        drop(self.response.send(apply.then(|| self.input.value())));
    }

    pub fn render<M: Clone>(&mut self, display: &mut Display<M>, area: Rect, theme: &Theme) {
        display.interact(area, 299, true, true, None);
        let width = area.width.saturating_sub(2);
        let value = self.input.value();
        let value = if self.input.password {
            "*".repeat(value.width())
        } else {
            value
        };
        let content = super::render::wrap(
            Line::from(vec![
                Span::styled(
                    self.prompt.clone(),
                    theme.style("password", "", "title", false),
                ),
                Span::raw(value),
                Span::raw(" "),
            ]),
            usize::from(width.saturating_sub(4)).max(1),
        );
        let content_height = content.len();
        let height = area
            .height
            .min((content_height + 4).min(u16::MAX as usize) as u16);
        let panel = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let surface = theme.style("password", "", "", false);
        let border = theme.style("password", "", "border", false);
        display.fill(panel, " ", surface, 300);
        if width < 4 || height < 5 {
            display.cursor = None;
            return;
        }
        let edge = "─".repeat(usize::from(width - 2));
        let mut lines = vec![Line::styled(format!("┌{edge}┐"), border)];
        for _ in 0..content_height + 2 {
            lines.push(Line::from(vec![
                Span::styled("│", border),
                Span::raw(" ".repeat(usize::from(width - 2))),
                Span::styled("│", border),
            ]));
        }
        lines.push(Line::styled(format!("└{edge}┘"), border));
        display.text(panel, Text::from(lines), 300, true);
        display.text(
            Rect::new(
                panel.x + 2,
                panel.y + 2,
                width - 4,
                panel.height.saturating_sub(2).min(content_height as u16),
            ),
            Text::from(content),
            301,
            true,
        );
        // kkui's unbounded textinput reports its rune offset before wrapping.
        display.cursor = Some((
            panel.x.saturating_add(2).saturating_add(
                (self.prompt.width() + self.input.cursor).min(u16::MAX as usize) as u16,
            ),
            panel.y + 2,
        ));
        display.highlight(panel, surface, 302, true);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;

    use super::*;

    #[derive(serde::Deserialize)]
    struct Fixture {
        width: u16,
        height: u16,
        value: String,
        secret: bool,
        x: u16,
        y: u16,
        expected: String,
    }

    #[test]
    fn rendering_and_cursor_match_frozen_kkui_password_view() {
        let fixtures: Vec<Fixture> =
            serde_json::from_str(include_str!("assets/password.json")).unwrap();
        for fixture in fixtures {
            let (response, _receive) = oneshot::channel();
            let mut password = Password::new(Prompt {
                id: 1,
                text: "Password: ".into(),
                secret: fixture.secret,
                response,
            });
            password.input.set(&fixture.value);
            let area = Rect::new(0, 0, fixture.width, fixture.height);
            let mut buffer = Buffer::empty(area);
            let mut display = Display::<()>::default();
            password.render(&mut display, area, &Theme::default());
            display.render(&mut buffer).unwrap();
            let actual = (0..area.height)
                .map(|y| {
                    let mut row = String::new();
                    let mut x = 0;
                    while x < area.width {
                        let symbol = buffer[(x, y)].symbol();
                        row.push_str(symbol);
                        x += symbol.width().max(1) as u16;
                    }
                    row
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                actual, fixture.expected,
                "width={} secret={} value={}",
                fixture.width, fixture.secret, fixture.value
            );
            assert_eq!(display.cursor, Some((fixture.x, fixture.y)));
        }
    }
}
