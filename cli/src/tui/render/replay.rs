use ansi_to_tui::IntoText as _;
use ratatui::buffer::Cell;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use unicode_width::UnicodeWidthStr as _;

// Captured progress output can return to and overwrite an earlier column.
// Replay control sequences before wrapping the resulting lines into cards.
pub fn replay_terminal_output(content: &str) -> Text<'static> {
    let width = content
        .split(['\r', '\n'])
        .filter_map(|line| line.into_text().ok().map(|text| text.width()))
        .max()
        .unwrap_or(1)
        .max(1);
    let mut replay = Replay {
        rows: vec![Vec::new(); content.bytes().filter(|byte| *byte == b'\n').count() + 1],
        width,
        x: 0,
        y: 0,
        saved: (0, 0),
        style: Style::new(),
        text: String::new(),
    };
    vte::Parser::new().advance(&mut replay, content.as_bytes());
    replay.flush();
    Text::from(
        replay
            .rows
            .into_iter()
            .map(|row| {
                let mut spans = Vec::new();
                let mut x = 0;
                while x < row.len() {
                    let cell = &row[x];
                    spans.push(Span::styled(cell.symbol().to_owned(), cell.style()));
                    x += cell.symbol().width().max(1);
                }
                Line::from(spans)
            })
            .collect::<Vec<_>>(),
    )
}

struct Replay {
    rows: Vec<Vec<Cell>>,
    width: usize,
    x: usize,
    y: usize,
    saved: (usize, usize),
    style: Style,
    text: String,
}

impl Replay {
    fn flush(&mut self) {
        let line = Line::raw(self.text.as_str());
        for grapheme in line.styled_graphemes(self.style) {
            let grapheme = grapheme.symbol;
            let width = grapheme.width();
            if self.x + width > self.width || self.y >= self.rows.len() {
                break;
            }
            let row = &mut self.rows[self.y];
            row.resize(row.len().max(self.x + width), Cell::default());
            if width == 0 {
                if self.x > 0 {
                    let cell = &mut row[self.x - 1];
                    cell.set_symbol(&format!("{}{grapheme}", cell.symbol()));
                }
                continue;
            }
            // Erase both halves when progress overwrites a wide character.
            if self.x > 0 && row[self.x - 1].symbol().width() > 1 {
                row[self.x - 1] = Cell::default();
            }
            let previous_width = row[self.x].symbol().width();
            for offset in 0..width.max(previous_width) {
                if let Some(cell) = row.get_mut(self.x + offset) {
                    *cell = Cell::default();
                }
            }
            row[self.x].set_symbol(grapheme).set_style(self.style);
            self.x += width;
        }
        self.text.clear();
    }

    fn erase_line(&mut self, mode: u16) {
        let row = &mut self.rows[self.y];
        let range = match mode {
            0 => self.x.min(row.len())..row.len(),
            1 => 0..(self.x + 1).min(row.len()),
            2 => 0..row.len(),
            _ => return,
        };
        for cell in &mut row[range] {
            *cell = Cell::default();
            cell.set_style(self.style);
        }
    }
}

impl vte::Perform for Replay {
    fn print(&mut self, character: char) {
        self.text.push(character);
    }

    fn execute(&mut self, byte: u8) {
        self.flush();
        match byte {
            b'\r' => self.x = 0,
            b'\n' => {
                self.x = 0;
                self.y = (self.y + 1).min(self.rows.len() - 1);
            }
            8 => self.x = self.x.saturating_sub(1),
            b'\t' => self.x = ((self.x / 8 + 1) * 8).min(self.width),
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        self.flush();
        if ignore || !intermediates.is_empty() {
            return;
        }
        let values: Vec<_> = params.iter().map(|parts| parts[0]).collect();
        let first = values.first().copied().unwrap_or(0);
        let count = usize::from(first.max(1));
        match action {
            'm' => {
                let codes = params
                    .iter()
                    .map(|parts| {
                        parts
                            .iter()
                            .map(u16::to_string)
                            .collect::<Vec<_>>()
                            .join(":")
                    })
                    .collect::<Vec<_>>()
                    .join(";");
                if let Ok(text) = format!("\x1b[{codes}mX").into_text() {
                    if let Some(span) = text.lines.first().and_then(|line| line.spans.first()) {
                        self.style = self.style.patch(span.style);
                    }
                }
            }
            'A' => self.y = self.y.saturating_sub(count),
            'B' => self.y = (self.y + count).min(self.rows.len() - 1),
            'C' => self.x = (self.x + count).min(self.width),
            'D' => self.x = self.x.saturating_sub(count),
            'G' => self.x = (count - 1).min(self.width),
            'H' | 'f' => {
                self.y = (count - 1).min(self.rows.len() - 1);
                self.x =
                    usize::from(values.get(1).copied().unwrap_or(1).max(1) - 1).min(self.width);
            }
            'K' => self.erase_line(first),
            'J' => {
                self.erase_line(first);
                let range = match first {
                    0 => self.y + 1..self.rows.len(),
                    1 => 0..self.y,
                    2 => 0..self.rows.len(),
                    _ => return,
                };
                for row in &mut self.rows[range] {
                    row.clear();
                }
            }
            's' => self.saved = (self.x, self.y),
            'u' => (self.x, self.y) = self.saved,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;
    use ratatui::style::Modifier;

    use super::*;

    #[test]
    fn progress_overwrites_columns_without_losing_the_previous_tail() {
        let output = concat!(
            "git: bad configuration option        \rgit: \n",
            "git: terminating        \rgit: \n",
            "remote: failed        \rremote: \n"
        );
        let text = replay_terminal_output(output);
        let plain = text
            .lines
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            plain,
            "git: bad configuration option\ngit: terminating\nremote: failed\n"
        );
    }

    #[test]
    fn replay_preserves_styles_unicode_and_erase_semantics() {
        let text = replay_terminal_output("\x1b[31;1m界e\u{301}🙂\r\x1b[22m界\x1b[0m!\x1b[K");
        assert_eq!(text.lines[0].to_string().trim_end(), "界!");
        assert_eq!(text.lines[0].spans[0].style.fg, Some(Color::Red));
        assert!(
            !text.lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(text.lines[0].spans[1].style.fg, Some(Color::Reset));
    }
}
