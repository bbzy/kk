use std::collections::HashMap;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;

use crate::tui::theme::colors::Rgb;
use crate::tui::theme::colors::TerminalColors;

#[derive(Clone, Debug)]
pub struct Contrast {
    surface: Rgb,
    terminal: TerminalColors,
    pairs: HashMap<(Color, Color), (Color, Color)>,
}

impl Contrast {
    pub fn new(surface: Option<Color>, terminal: TerminalColors) -> Self {
        Self {
            surface: terminal.surface(surface),
            terminal,
            pairs: HashMap::new(),
        }
    }

    fn adjust(&mut self, pair: (Color, Color)) -> (Color, Color) {
        if let Some(result) = self.pairs.get(&pair) {
            return *result;
        }
        let mut result = pair;
        if let Some(background) = self.terminal.resolve_fallback(pair.1) {
            let adjusted = background.highlight(self.surface);
            if adjusted != background {
                result.1 = adjusted.color();
            }
            if let Some(foreground) = self.terminal.resolve_fallback(pair.0) {
                let readable = foreground.foreground(adjusted);
                if readable != foreground {
                    result.0 = readable.color();
                }
            }
        }
        self.pairs.insert(pair, result);
        result
    }

    pub(super) fn apply(&mut self, buffer: &mut Buffer, area: Rect) {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                let cell = &mut buffer[(x, y)];
                let reverse = cell.modifier.contains(Modifier::REVERSED);
                let pair = if reverse {
                    (cell.bg, cell.fg)
                } else {
                    (cell.fg, cell.bg)
                };
                if pair.1 == Color::Reset {
                    continue;
                }
                let (foreground, background) = self.adjust(pair);
                (cell.fg, cell.bg) = if reverse {
                    (background, foreground)
                } else {
                    (foreground, background)
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Style;
    use ratatui::text::Text;

    use super::*;
    use crate::tui::render::Display;

    #[test]
    fn contrast_runs_after_layers_preserving_graphemes_attributes_and_reverse() {
        let area = Rect::new(0, 0, 14, 1);
        let mut display = Display::<()>::default();
        display.text(
            area,
            Text::styled(
                "界e\u{301}🙂 text",
                Style::new()
                    .fg(Color::Rgb(182, 149, 243))
                    .bg(Color::Rgb(79, 139, 87))
                    .add_modifier(
                        Modifier::BOLD
                            | Modifier::ITALIC
                            | Modifier::UNDERLINED
                            | Modifier::REVERSED,
                    ),
            ),
            0,
            true,
        );
        let mut before = Buffer::empty(area);
        display.render(&mut before).unwrap();
        let mut terminal = TerminalColors::default();
        terminal.background = Some(Rgb([40, 42, 53]));
        let contrast = std::rc::Rc::new(std::cell::RefCell::new(Contrast::new(
            None,
            terminal.clone(),
        )));
        display.contrast(area, contrast.clone(), 3);
        let mut after = Buffer::empty(area);
        display.render(&mut after).unwrap();
        for (a, b) in before.content.iter().zip(&after.content) {
            assert_eq!(a.symbol(), b.symbol());
            assert_eq!(a.modifier, b.modifier);
            if let (Some(foreground), Some(background)) = (
                terminal.resolve_fallback(b.fg),
                terminal.resolve_fallback(b.bg),
            ) {
                assert!(foreground.ratio(background) >= 4.5);
            }
        }
        assert_eq!(contrast.borrow().pairs.len(), 1);
    }
}
