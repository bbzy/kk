use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr as _;

mod source;
pub(super) use source::Highlighter;

// Match the reference's whitespace-delimited LCS, including its bounded work
// and deletion-first tie breaking. Syntax foregrounds remain independent.
pub fn changed(source: &str, other: &str, background: Style) -> Line<'static> {
    let words: Vec<_> = source.split_whitespace().collect();
    let other: Vec<_> = other.split_whitespace().collect();
    let mut changed = vec![true; words.len()];
    if words.len().saturating_mul(other.len()) <= 10000 {
        let mut common = vec![vec![0; other.len() + 1]; words.len() + 1];
        for i in (0..words.len()).rev() {
            for j in (0..other.len()).rev() {
                common[i][j] = if words[i] == other[j] {
                    common[i + 1][j + 1] + 1
                } else {
                    common[i + 1][j].max(common[i][j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < words.len() && j < other.len() {
            if words[i] == other[j] {
                changed[i] = false;
                i += 1;
                j += 1;
            } else if common[i + 1][j] >= common[i][j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    let mut spans = Vec::new();
    let mut word = 0;
    let mut start = 0;
    let mut whitespace = source.chars().next().is_some_and(char::is_whitespace);
    for (end, character) in source.char_indices().chain(std::iter::once((
        source.len(),
        if whitespace { 'a' } else { ' ' },
    ))) {
        if end == source.len() || character.is_whitespace() != whitespace {
            if start < end {
                spans.push(Span::styled(
                    source[start..end].to_owned(),
                    if !whitespace && changed[word] {
                        background
                    } else {
                        Style::new()
                    },
                ));
                if !whitespace {
                    word += 1;
                }
            }
            start = end;
            whitespace = !whitespace;
        }
    }
    Line::from(spans)
}

pub fn expand_tabs(line: Line<'static>) -> Line<'static> {
    let mut column = 0;
    let spans: Vec<_> = line
        .spans
        .into_iter()
        .map(|span| {
            let mut content = String::new();
            for part in span.content.split_inclusive('\t') {
                let text = part.strip_suffix('\t').unwrap_or(part);
                content.push_str(text);
                column += text.width();
                if part.ends_with('\t') {
                    let count = 4 - column % 4;
                    content.extend(std::iter::repeat_n(' ', count));
                    column += count;
                }
            }
            Span::styled(content, span.style)
        })
        .collect();
    Line::from(spans)
}

pub fn changed_overlay(
    line: Line<'static>,
    source: &str,
    other: &str,
    background: Style,
) -> Line<'static> {
    let changed = changed(source, other, background);
    let mut intervals = Vec::new();
    let mut position = 0;
    for span in changed.spans {
        let end = position + span.content.len();
        if span.style.bg.is_some() {
            intervals.push(position..end);
        }
        position = end;
    }
    let mut spans = Vec::new();
    position = 0;
    for span in line.spans {
        for character in span.content.chars() {
            let style = if intervals.iter().any(|range| range.contains(&position)) {
                span.style.patch(background)
            } else {
                span.style
            };
            if let Some(previous) = spans
                .last_mut()
                .filter(|previous: &&mut Span<'static>| previous.style == style)
            {
                previous.content.to_mut().push(character);
            } else {
                spans.push(Span::styled(character.to_string(), style));
            }
            position += character.len_utf8();
        }
    }
    Line::from(spans)
}

pub fn segments(
    content: &Line<'static>,
    width: usize,
    horizontal: usize,
    wrap: bool,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let cut = |start: usize, end: usize| {
        let mut column = 0;
        let mut spans = Vec::new();
        for grapheme in content.styled_graphemes(Style::new()) {
            let size = grapheme.symbol.width();
            // ansi.Cut truncates on the right, then retains a whole grapheme
            // overlapping the left boundary. It does not pad partial characters.
            if column + size > start && column + size <= end {
                spans.push(Span::styled(grapheme.symbol.to_owned(), grapheme.style));
            }
            column += size;
            if column >= end {
                break;
            }
        }
        Line::from(spans)
    };
    if !wrap || content.width() <= width {
        vec![cut(
            if wrap { 0 } else { horizontal },
            if wrap {
                width
            } else {
                horizontal.saturating_add(width)
            },
        )]
    } else {
        (0..content.width())
            .step_by(width)
            .map(|start| cut(start, start + width))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;

    #[test]
    fn changed_words_keep_whitespace_unicode_and_clipped_backgrounds() {
        let style = Style::new().bg(Color::Blue);
        let line = changed("let 界 = new;\t// note", "let 界 = old; // note", style);
        let changed: String = line
            .spans
            .iter()
            .filter(|span| span.style.bg.is_some())
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(changed, "new;");
        let expanded = expand_tabs(line);
        assert!(!expanded.to_string().contains('\t'));
        let rows = segments(&expanded, 9, 0, true);
        assert_eq!(rows[0].to_string(), "let 界 = ");
        assert_eq!(rows[1].spans[0].style.bg, Some(Color::Blue));
        assert_eq!(
            segments(&Line::raw("界e\u{301}🙂"), 4, 1, false)[0].to_string(),
            "界e\u{301}🙂"
        );
        assert_eq!(segments(&Line::raw(""), 1, 0, true).len(), 1);
    }
}
