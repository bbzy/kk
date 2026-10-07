use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
#[cfg(test)]
use unicode_width::UnicodeWidthStr as _;

use super::Entry;
use super::Flash;
use crate::tui::render::Display;
use crate::tui::render::replay_terminal_output;
use crate::tui::render::wrap;
use crate::tui::theme::Theme;

struct Card {
    lines: Vec<Line<'static>>,
    width: u16,
    border: Style,
    surface: Style,
}

impl Card {
    fn new(
        entry: &Entry,
        width: usize,
        show_body: bool,
        selected: bool,
        running: Option<&str>,
        theme: &Theme,
    ) -> Self {
        let status = theme.style(
            "flash",
            "",
            if entry.error.is_some() {
                "error"
            } else {
                "success"
            },
            false,
        );
        let text = theme.style("flash", "", "text", false);
        let matched = theme.style("flash", "", "matched", false);
        let foreground = |mut style: Style| {
            style.bg = None;
            style
        };
        let mut lines = Vec::new();
        if !entry.command.is_empty() {
            let mark = running.unwrap_or(if entry.error.is_some() { "✗" } else { "✓" });
            let mut spans = vec![Span::styled(
                format!("{mark}  "),
                foreground(if running.is_some() { text } else { status }),
            )];
            for (index, token) in entry.command.replace('\n', "⏎").split(' ').enumerate() {
                if index > 0 {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(
                    token.to_owned(),
                    foreground(if token.starts_with('-') {
                        matched
                    } else {
                        text
                    }),
                ));
            }
            lines.push(Line::from(spans));
        }
        if show_body {
            let body = entry.error.as_deref().unwrap_or(&entry.text);
            if !body.is_empty() {
                for mut line in replay_terminal_output(body).lines {
                    line.style = foreground(status);
                    lines.push(line);
                }
            }
        }
        if lines.is_empty() {
            lines.push(Line::default());
        }
        let wrapped = lines.iter().any(|line| line.width() > width);
        let lines: Vec<_> = lines
            .into_iter()
            .flat_map(|line| wrap(line, width.max(1)))
            .collect();
        let widest = lines.iter().map(Line::width).max().unwrap_or(0);
        let width = if wrapped { width.max(widest) } else { widest } + 4;
        Self {
            lines,
            width: width.min(u16::MAX as usize) as u16,
            border: Style::new().fg(if running.is_some() { text } else { status }
                .fg
                .unwrap_or_default()),
            surface: if selected && running.is_none() {
                status
            } else {
                text
            },
        }
    }

    fn height(&self) -> usize {
        self.lines.len() + 2
    }

    fn render<M: Clone>(&self, display: &mut Display<M>, area: Rect, skip: usize) {
        let mut lines = vec![Line::styled(
            format!("┌{}┐", "─".repeat(self.width.saturating_sub(2) as usize)),
            self.border,
        )];
        for line in &self.lines {
            let mut spans = vec![Span::styled("│", self.border), Span::raw(" ")];
            spans.extend(line.spans.iter().cloned().map(|mut span| {
                span.style = line.style.patch(span.style);
                span
            }));
            spans.push(Span::raw(
                " ".repeat((self.width as usize).saturating_sub(line.width() + 3)),
            ));
            spans.push(Span::styled("│", self.border));
            lines.push(Line::from(spans));
        }
        lines.push(Line::styled(
            format!("└{}┘", "─".repeat(self.width.saturating_sub(2) as usize)),
            self.border,
        ));
        display.fill(area, " ", self.surface, 200);
        display.text(
            area,
            Text::from(lines.into_iter().skip(skip).collect::<Vec<_>>()),
            200,
            true,
        );
    }
}

impl Flash {
    pub fn render<M: Clone>(
        &self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        hit: impl Fn(usize) -> M,
    ) {
        if area.width < 5 || area.height == 0 {
            return;
        }
        let width = usize::from(area.width - 4);
        let mut cards = Vec::new();
        if let Some(history) = &self.history {
            display.dim(area, 200);
            display.interact(area, 200, true, true, None);
            if !history.entries.is_empty() {
                let selected = Card::new(
                    &history.entries[history.selected],
                    width,
                    true,
                    true,
                    None,
                    theme,
                );
                let mut used = selected.height();
                let mut before = Vec::new();
                for index in (0..history.selected).rev() {
                    let card = Card::new(&history.entries[index], width, false, false, None, theme);
                    if used + card.height() > area.height as usize {
                        break;
                    }
                    used += card.height();
                    before.push((Some(index), card));
                }
                cards.extend(before.into_iter().rev());
                cards.push((Some(history.selected), selected));
                for index in history.selected + 1..history.entries.len() {
                    let card = Card::new(&history.entries[index], width, false, false, None, theme);
                    if used + card.height() > area.height as usize {
                        break;
                    }
                    used += card.height();
                    cards.push((Some(index), card));
                }
            }
        } else {
            cards.extend(
                self.live
                    .iter()
                    .map(|entry| (None, Card::new(entry, width, true, true, None, theme))),
            );
            let indicator = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"][self.spinner];
            for command in self.pending.values() {
                let entry = Entry {
                    id: 0,
                    command: command.clone(),
                    text: String::new(),
                    error: None,
                    expires: None,
                };
                cards.push((
                    None,
                    Card::new(&entry, width, false, false, Some(indicator), theme),
                ));
            }
        }
        let mut bottom = i32::from(area.bottom());
        for (index, card) in cards {
            let top = bottom - card.height() as i32;
            if bottom <= i32::from(area.y) {
                break;
            }
            // Clip at the top while retaining the bottom of a tall selected card.
            let skip = (i32::from(area.y) - top).max(0) as usize;
            let rect = Rect::new(
                area.right().saturating_sub(card.width),
                top.max(i32::from(area.y)) as u16,
                card.width,
                (bottom - top.max(i32::from(area.y))) as u16,
            );
            card.render(display, rect, skip);
            if let Some(index) = index {
                display.interact(rect, 201, true, false, Some(hit(index)));
            }
            bottom = top;
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use serde::Deserialize;

    use super::*;

    #[derive(Deserialize)]
    struct Fixture {
        command: String,
        text: String,
        error: String,
        width: usize,
        mode: String,
        expected: String,
    }

    #[test]
    fn cards_match_frozen_kkui_terminal_output_and_wrapping() {
        let fixtures: Vec<Fixture> =
            serde_json::from_str(include_str!("../assets/flash-cards.json")).unwrap();
        for fixture in fixtures {
            let entry = Entry {
                id: 1,
                command: fixture.command.clone(),
                text: fixture.text,
                error: (!fixture.error.is_empty()).then_some(fixture.error),
                expires: None,
            };
            let running = fixture.mode == "running";
            let selected = fixture.mode != "unselected" && !running;
            let card = Card::new(
                &entry,
                fixture.width,
                selected,
                selected,
                running.then_some("⣾"),
                &Theme::default(),
            );
            let area = Rect::new(0, 0, card.width, card.height() as u16);
            let mut buffer = Buffer::empty(area);
            let mut display = Display::<()>::default();
            card.render(&mut display, area, 0);
            display.render(&mut buffer).unwrap();
            let actual = (0..area.height)
                .map(|y| {
                    let mut row = String::new();
                    let mut x = 0;
                    while x < area.width {
                        let cell = &buffer[(x, y)];
                        row.push_str(cell.symbol());
                        x += cell.symbol().width().max(1) as u16;
                    }
                    row
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                actual, fixture.expected,
                "{} {} width={}",
                fixture.command, fixture.mode, fixture.width
            );
        }
    }
}
