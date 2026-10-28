use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr as _;

// Port of charmbracelet/x/ansi Wrap; see assets/ANSI-LICENSE. Its pending
// whitespace and hyphen breakpoints also determine the final card width.
pub fn wrap(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let mut output = Wrapping::default();
    for grapheme in line.styled_graphemes(Style::new()) {
        let symbol = grapheme.symbol;
        let size = symbol.width();
        let span = Span::styled(symbol.to_owned(), grapheme.style);
        if symbol
            .chars()
            .all(|character| character.is_whitespace() && character != '\u{a0}')
        {
            output.word();
            output.spaces.push(span);
            output.space_width += size;
        } else if symbol == "-" {
            output.spaces();
            if output.columns + output.word_width >= width {
                output.word.push(span);
                output.word_width += size;
            } else {
                output.word();
                output.line.push(span);
                output.columns += size;
            }
        } else if symbol.is_ascii() {
            if output.columns == width {
                output.newline();
            }
            output.word.push(span);
            output.word_width += size;
            if output.word_width == width {
                output.word();
            }
            if output.columns + output.word_width + output.space_width > width {
                output.newline();
            }
        } else {
            if output.word_width + size > width {
                output.word();
            }
            output.word.push(span);
            output.word_width += size;
            if output.columns + output.word_width + output.space_width > width {
                output.newline();
            }
            if output.word_width == width {
                output.word();
            }
        }
    }
    if output.word.is_empty() && output.columns + output.space_width <= width {
        output.spaces();
    }
    output.word();
    output.lines.push(Line::from(output.line));
    output.lines
}

#[derive(Default)]
struct Wrapping {
    lines: Vec<Line<'static>>,
    line: Vec<Span<'static>>,
    word: Vec<Span<'static>>,
    spaces: Vec<Span<'static>>,
    columns: usize,
    word_width: usize,
    space_width: usize,
}

impl Wrapping {
    fn spaces(&mut self) {
        self.line.append(&mut self.spaces);
        self.columns += self.space_width;
        self.space_width = 0;
    }

    fn word(&mut self) {
        if !self.word.is_empty() {
            self.spaces();
            self.line.append(&mut self.word);
            self.columns += self.word_width;
            self.word_width = 0;
        }
    }

    fn newline(&mut self) {
        self.lines.push(Line::from(std::mem::take(&mut self.line)));
        self.columns = 0;
        self.spaces.clear();
        self.space_width = 0;
    }
}
