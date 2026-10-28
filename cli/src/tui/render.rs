use ansi_to_tui::IntoText as _;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Text;

mod contrast;
mod replay;
mod wrap;
pub use contrast::Contrast;
pub use replay::replay_terminal_output;
pub use wrap::wrap;

// Graph SGR resets mean an unset Lipgloss color in kkui. Let the containing
// row supply those colors while retaining explicit colors from kk templates.
pub fn inherit_ansi(base: Style, mut style: Style) -> Style {
    style.fg = style.fg.filter(|color| *color != Color::Reset);
    style.bg = style.bg.filter(|color| *color != Color::Reset);
    base.patch(style)
}

#[derive(Clone, Debug)]
enum Operation {
    Draw {
        content: String,
        preserve_background: bool,
    },
    Text {
        content: Text<'static>,
        preserve_background: bool,
    },
    Fill {
        symbol: String,
        style: Style,
    },
    Highlight {
        style: Style,
        force_background: bool,
    },
    Dim,
    Contrast(std::rc::Rc<std::cell::RefCell<Contrast>>),
}

#[derive(Clone, Debug)]
struct Entry {
    area: Rect,
    z: i32,
    operation: Operation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Click,
    Scroll,
}

#[derive(Clone, Debug)]
struct Interaction<Message> {
    area: Rect,
    z: i32,
    click: bool,
    scroll: bool,
    message: Option<Message>,
}

#[derive(Clone, Debug)]
pub enum MouseResult<Message> {
    Unmatched,
    Blocked,
    Message(Message),
}

#[derive(Clone, Debug)]
pub struct Display<Message> {
    operations: Vec<Entry>,
    interactions: Vec<Interaction<Message>>,
    pub cursor: Option<(u16, u16)>,
}

impl<Message> Default for Display<Message> {
    fn default() -> Self {
        Self {
            operations: Vec::new(),
            interactions: Vec::new(),
            cursor: None,
        }
    }
}

impl<Message: Clone> Display<Message> {
    pub fn text(&mut self, area: Rect, content: Text<'static>, z: i32, preserve_background: bool) {
        self.operations.push(Entry {
            area,
            z,
            operation: Operation::Text {
                content,
                preserve_background,
            },
        });
    }

    pub fn draw(
        &mut self,
        area: Rect,
        content: impl Into<String>,
        z: i32,
        preserve_background: bool,
    ) {
        self.operations.push(Entry {
            area,
            z,
            operation: Operation::Draw {
                content: content.into(),
                preserve_background,
            },
        });
    }

    pub fn fill(&mut self, area: Rect, symbol: impl Into<String>, style: Style, z: i32) {
        self.operations.push(Entry {
            area,
            z,
            operation: Operation::Fill {
                symbol: symbol.into(),
                style,
            },
        });
    }

    pub fn highlight(&mut self, area: Rect, style: Style, z: i32, force_background: bool) {
        self.operations.push(Entry {
            area,
            z,
            operation: Operation::Highlight {
                style,
                force_background,
            },
        });
    }

    pub fn dim(&mut self, area: Rect, z: i32) {
        self.operations.push(Entry {
            area,
            z,
            operation: Operation::Dim,
        });
    }

    pub fn contrast(
        &mut self,
        area: Rect,
        adjuster: std::rc::Rc<std::cell::RefCell<Contrast>>,
        z: i32,
    ) {
        self.operations.push(Entry {
            area,
            z,
            operation: Operation::Contrast(adjuster),
        });
    }

    pub fn interact(
        &mut self,
        area: Rect,
        z: i32,
        click: bool,
        scroll: bool,
        message: Option<Message>,
    ) {
        self.interactions.push(Interaction {
            area,
            z,
            click,
            scroll,
            message,
        });
    }

    pub fn mouse(&self, x: u16, y: u16, kind: MouseKind) -> MouseResult<Message> {
        let mut interactions: Vec<_> = self.interactions.iter().collect();
        // Stable ordering matches kkui: higher layers win, then earlier entries
        // within the same layer, including modal backdrops.
        interactions.sort_by_key(|entry| std::cmp::Reverse(entry.z));
        for entry in interactions {
            let enabled = match kind {
                MouseKind::Click => entry.click,
                MouseKind::Scroll => entry.scroll,
            };
            if enabled && entry.area.contains((x, y).into()) {
                return match &entry.message {
                    Some(message) => MouseResult::Message(message.clone()),
                    None => MouseResult::Blocked,
                };
            }
        }
        MouseResult::Unmatched
    }

    pub fn render(&self, buffer: &mut Buffer) -> Result<(), String> {
        let mut entries: Vec<_> = self.operations.iter().collect();
        entries.sort_by_key(|entry| entry.z);
        for entry in entries {
            let area = entry.area.intersection(buffer.area);
            if area.is_empty() {
                continue;
            }
            match &entry.operation {
                Operation::Draw {
                    content,
                    preserve_background,
                } => {
                    let mut temporary = Buffer::empty(entry.area);
                    draw_ansi(&mut temporary, entry.area, content)?;
                    overlay(buffer, &temporary, area, *preserve_background);
                }
                Operation::Text {
                    content,
                    preserve_background,
                } => {
                    let mut temporary = Buffer::empty(entry.area);
                    draw_text(&mut temporary, entry.area, content);
                    overlay(buffer, &temporary, area, *preserve_background);
                }
                Operation::Fill { symbol, style } => {
                    for y in area.y..area.bottom() {
                        for x in area.x..area.right() {
                            let cell = &mut buffer[(x, y)];
                            cell.reset();
                            cell.set_symbol(symbol).set_style(*style);
                        }
                    }
                }
                Operation::Highlight {
                    style,
                    force_background,
                } => {
                    let Some(background) =
                        style.bg.filter(|background| *background != Color::Reset)
                    else {
                        continue;
                    };
                    for y in area.y..area.bottom() {
                        for x in area.x..area.right() {
                            let cell = &mut buffer[(x, y)];
                            if *force_background || cell.bg == Color::Reset {
                                cell.bg = background;
                            }
                        }
                    }
                }
                Operation::Dim => {
                    for y in area.y..area.bottom() {
                        for x in area.x..area.right() {
                            buffer[(x, y)].set_style(Style::new().add_modifier(Modifier::DIM));
                        }
                    }
                }
                Operation::Contrast(adjuster) => adjuster.borrow_mut().apply(buffer, area),
            }
        }
        Ok(())
    }
}

fn overlay(buffer: &mut Buffer, source: &Buffer, area: Rect, preserve_background: bool) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let mut cell = source[(x, y)].clone();
            if preserve_background && cell.bg == Color::Reset {
                cell.bg = buffer[(x, y)].bg;
            }
            buffer[(x, y)] = cell;
        }
    }
}

fn draw_ansi(buffer: &mut Buffer, area: Rect, content: &str) -> Result<(), String> {
    let text = content
        .as_bytes()
        .into_text()
        .map_err(|error| error.to_string())?;
    draw_text(buffer, area, &text);
    Ok(())
}

pub fn draw_text(buffer: &mut Buffer, area: Rect, text: &Text<'_>) {
    for (row, line) in text.lines.iter().take(usize::from(area.height)).enumerate() {
        let y = area.y.saturating_add(row as u16);
        let mut x = area.x;
        for span in &line.spans {
            if x >= area.right() {
                break;
            }
            let span = span
                .clone()
                .style(text.style.patch(line.style).patch(span.style));
            (x, _) = buffer.set_span(x, y, &span, area.right() - x);
        }
    }
}

#[cfg(test)]
pub fn assert_reference(buffer: &Buffer, expected: &str, context: &str) {
    use unicode_width::UnicodeWidthStr as _;
    let canonical_color = |color| {
        let indexed = [
            Color::Black,
            Color::Red,
            Color::Green,
            Color::Yellow,
            Color::Blue,
            Color::Magenta,
            Color::Cyan,
            Color::Gray,
            Color::DarkGray,
            Color::LightRed,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightBlue,
            Color::LightMagenta,
            Color::LightCyan,
            Color::White,
        ];
        indexed
            .iter()
            .position(|value| *value == color)
            .map_or(color, |index| Color::Indexed(index as u8))
    };
    let mut reference = Buffer::empty(buffer.area);
    draw_ansi(&mut reference, buffer.area, expected).unwrap();
    for y in buffer.area.y..buffer.area.bottom() {
        let mut x = buffer.area.x;
        while x < buffer.area.right() {
            let actual = &buffer[(x, y)];
            let expected = &reference[(x, y)];
            assert_eq!(actual.symbol(), expected.symbol(), "{context}: ({x}, {y})");
            // Plain spaces have no foreground pixels. Lipgloss and Ratatui can
            // retain different foreground pens for otherwise identical padding.
            if actual.symbol() != " " || !expected.modifier.is_empty() {
                assert_eq!(
                    canonical_color(actual.fg),
                    canonical_color(expected.fg),
                    "{context}: ({x}, {y}) foreground"
                );
            }
            assert_eq!(
                canonical_color(actual.bg),
                canonical_color(expected.bg),
                "{context}: ({x}, {y}) background"
            );
            assert_eq!(
                actual.modifier, expected.modifier,
                "{context}: ({x}, {y}) modifiers"
            );
            x += expected.symbol().width().max(1) as u16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(buffer: &Buffer, y: u16) -> String {
        (buffer.area.x..buffer.area.right())
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn equal_depth_preserves_operation_order_and_overlays_preserve_word_backgrounds() {
        let mut display: Display<()> = Display::default();
        let area = Rect::new(0, 0, 5, 1);
        display.draw(area, "\x1b[32mhello", 0, false);
        display.highlight(
            Rect::new(1, 0, 2, 1),
            Style::new().bg(Color::Green),
            1,
            false,
        );
        display.highlight(area, Style::new().bg(Color::Blue), 1, false);
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        assert_eq!(row(&buffer, 0), "hello");
        assert_eq!(buffer[(0, 0)].bg, Color::Blue);
        assert_eq!(buffer[(1, 0)].bg, Color::Green);
        assert_eq!(buffer[(1, 0)].fg, Color::Green);
        display.highlight(area, Style::new().bg(Color::Red), 2, true);
        display.render(&mut buffer).unwrap();
        assert_eq!(buffer[(1, 0)].bg, Color::Red);
    }

    #[test]
    fn preserving_background_keeps_selected_rows_under_plain_text() {
        let area = Rect::new(0, 0, 4, 1);
        let mut display: Display<()> = Display::default();
        display.fill(area, " ", Style::new().bg(Color::Blue), 0);
        display.draw(area, "\x1b[31mred", 1, true);
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        assert_eq!(row(&buffer, 0), "red ");
        assert_eq!(buffer[(0, 0)].fg, Color::Red);
        assert_eq!(buffer[(0, 0)].bg, Color::Blue);
        assert_eq!(buffer[(3, 0)].bg, Color::Blue);
    }

    #[test]
    fn clips_draws_at_both_the_draw_rectangle_and_screen_edges() {
        let mut display: Display<()> = Display::default();
        display.draw(Rect::new(2, 1, 3, 2), "abcdef\nxyz", 0, false);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        display.render(&mut buffer).unwrap();
        assert_eq!(row(&buffer, 0), "    ");
        assert_eq!(row(&buffer, 1), "  ab");
    }

    #[test]
    fn modal_backdrop_blocks_background_mouse_actions() {
        let area = Rect::new(0, 0, 8, 4);
        let mut display = Display::default();
        display.interact(area, 0, true, true, Some("background"));
        display.interact(area, 2, true, true, None);
        display.interact(Rect::new(2, 1, 2, 1), 3, true, false, Some("button"));
        assert!(matches!(
            display.mouse(2, 1, MouseKind::Click),
            MouseResult::Message("button")
        ));
        assert!(matches!(
            display.mouse(0, 0, MouseKind::Click),
            MouseResult::Blocked
        ));
        assert!(matches!(
            display.mouse(2, 1, MouseKind::Scroll),
            MouseResult::Blocked
        ));
        assert!(matches!(
            display.mouse(9, 0, MouseKind::Click),
            MouseResult::Unmatched
        ));
    }

    #[test]
    fn stable_mouse_order_matches_the_reference() {
        let area = Rect::new(0, 0, 8, 4);
        let mut display = Display::default();
        display.interact(area, 0, true, false, Some(1));
        display.interact(area, 0, true, false, Some(2));
        assert!(matches!(
            display.mouse(0, 0, MouseKind::Click),
            MouseResult::Message(1)
        ));
    }

    #[test]
    fn fill_dim_and_cursor_survive_frame_composition() {
        let mut display: Display<()> = Display::default();
        let area = Rect::new(0, 0, 3, 1);
        display.fill(area, ".", Style::new().fg(Color::Cyan), 0);
        display.dim(area, 1);
        display.cursor = Some((1, 0));
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        assert_eq!(row(&buffer, 0), "...");
        assert!(buffer[(1, 0)].modifier.contains(Modifier::DIM));
        assert_eq!(display.cursor, Some((1, 0)));
    }
}
