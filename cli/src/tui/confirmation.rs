use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr as _;

use super::theme::Theme;

pub fn lines(
    theme: &Theme,
    scope: &str,
    message: &str,
    options: &[&str],
    selected: usize,
    background: Option<ratatui::style::Color>,
) -> Vec<Line<'static>> {
    use ratatui::style::Color;
    let border = theme.style(scope, "confirmation", "border", false);
    let border = Style::new()
        .fg(border.fg.unwrap_or(Color::Reset))
        .bg(background.or(border.bg).unwrap_or(Color::Reset));
    let mut text = theme.style(scope, "confirmation", "text", false);
    text.bg = Some(background.or(text.bg).unwrap_or(Color::Reset));
    let content_width =
        message.width() + 2 + options.iter().map(|label| label.width() + 4).sum::<usize>();
    let mut spans = vec![
        Span::styled("│", border),
        Span::styled(" ", Style::new().bg(text.bg.unwrap_or(Color::Reset))),
        Span::styled(message.to_owned(), text),
        Span::styled(" ", Style::new().bg(text.bg.unwrap_or(Color::Reset))),
    ];
    for (index, label) in options.iter().enumerate() {
        let mut style = if index == selected {
            theme.blended(scope, "confirmation", "", true)
        } else {
            let mut style = theme.style(scope, "confirmation", "dimmed", false);
            style.bg = background.or(style.bg);
            style
        };
        style.bg.get_or_insert(Color::Reset);
        let padding = Style::new().bg(style.bg.unwrap_or(Color::Reset));
        spans.push(Span::styled("  ", padding));
        spans.push(Span::styled((*label).to_owned(), style));
        spans.push(Span::styled("  ", padding));
    }
    spans.push(Span::styled("│", border));
    vec![
        Line::from(Span::styled(
            format!("╭{}╮", "─".repeat(content_width)),
            border,
        )),
        Line::from(spans),
        Line::from(Span::styled(
            format!("╰{}╯", "─".repeat(content_width)),
            border,
        )),
    ]
}
