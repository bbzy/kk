use std::collections::HashMap;

use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;

use super::super::syntax::Registry;
use crate::tui::theme::Theme;

#[derive(Clone, Debug, Default)]
pub(crate) struct Highlighter {
    registry: Option<Result<Registry, String>>,
    source: Option<(u64, usize, bool)>,
    lexers: HashMap<String, Option<usize>>,
    cache: HashMap<(String, String), Line<'static>>,
    styles: HashMap<&'static str, Style>,
}

impl Highlighter {
    pub fn prepare(&mut self, source: (u64, usize, bool), theme: &Theme) {
        if self.source != Some(source) {
            self.source = Some(source);
            self.lexers.clear();
            self.cache.clear();
        }
        if self.registry.is_none() {
            self.registry = Some(Registry::load());
        }
        if self.styles.is_empty() {
            let defaults = Theme::parse(
                include_str!("../../assets/default.toml"),
                theme.terminal.dark,
            )
            .expect("validated embedded syntax theme");
            for role in [
                "text", "keyword", "string", "number", "comment", "function", "class", "type",
            ] {
                self.styles
                    .insert(role, syntax_style(role, theme, &defaults));
            }
        }
    }

    pub fn theme_changed(&mut self) {
        self.styles.clear();
        self.cache.clear();
    }

    pub fn render(&mut self, path: &str, source: &str) -> Line<'static> {
        if source.is_empty() {
            return Line::default();
        }
        let key = (path.to_owned(), source.to_owned());
        if let Some(line) = self.cache.get(&key) {
            return line.clone();
        }
        let Some(Ok(registry)) = &self.registry else {
            return Line::raw(source.to_owned());
        };
        let lexer = self
            .lexers
            .entry(path.to_owned())
            .or_insert_with(|| registry.select(path, source));
        let tokens = lexer.and_then(|lexer| registry.tokens(lexer, source).ok());
        let line = if let Some(mut tokens) = tokens {
            if let Some(last) = tokens.last_mut() {
                if last.value.ends_with('\n') {
                    last.value.pop();
                }
            }
            Line::from(
                tokens
                    .into_iter()
                    .map(|token| Span::styled(token.value, self.styles[role(&token.kind)]))
                    .collect::<Vec<_>>(),
            )
        } else {
            Line::raw(source.to_owned())
        };
        self.cache.insert(key, line.clone());
        line
    }
}

fn role(kind: &str) -> &'static str {
    if kind == "KeywordType" {
        "type"
    } else if kind.starts_with("Keyword") {
        "keyword"
    } else if kind.starts_with("LiteralString") {
        "string"
    } else if kind.starts_with("LiteralNumber") {
        "number"
    } else if kind.starts_with("Comment") {
        "comment"
    } else if kind.starts_with("NameFunction") {
        "function"
    } else if kind == "NameClass" {
        "class"
    } else {
        "text"
    }
}

fn syntax_style(role: &str, theme: &Theme, defaults: &Theme) -> Style {
    let roles = if role == "class" {
        vec!["class", "type"]
    } else {
        vec![role]
    };
    let last = roles.last().unwrap();
    let mut style = if role == "text" {
        theme.style("annotation", "", "text", false)
    } else {
        Style::new()
    };
    for role in roles.iter().rev() {
        style = style.patch(defaults.style("", "syntax", role, false));
    }
    style = style.patch(theme.style("", "syntax", last, false));
    for role in roles.iter().rev() {
        style = style.patch(theme.style("", "", &format!("syntax {role}"), false));
    }
    let allowed = Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED;
    Style {
        fg: style
            .fg
            .and_then(|color| theme.terminal.resolve_fallback(color))
            .map(|rgb| rgb.color()),
        add_modifier: style.add_modifier & allowed,
        sub_modifier: allowed - style.add_modifier,
        ..Style::new()
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Color;

    use super::*;

    #[test]
    fn frozen_reference_colors_and_changed_word_backgrounds() {
        #[derive(serde::Deserialize)]
        struct Case {
            path: String,
            source: String,
            other: String,
            dark: bool,
            custom: bool,
            expected: String,
        }
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../assets/syntax-display.json")).unwrap();
        for case in cases {
            let mut theme = Theme::parse(
                if case.custom {
                    r##"
"syntax" = { fg = "#eeeeee" }
"syntax type" = { fg = "4" }
"syntax class" = { bold = true }
"syntax keyword" = { fg = "5", bold = false, bg = "red" }
"syntax string" = { fg = "#234567", underline = true }
"##
                } else {
                    include_str!("../../assets/default.toml")
                },
                case.dark,
            )
            .unwrap();
            theme.terminal.palette.insert(4, Rgb([0x12, 0x34, 0x56]));
            theme.terminal.palette.insert(5, Rgb([0xab, 0xcd, 0xef]));
            let mut highlighter = Highlighter::default();
            highlighter.prepare((1, 0, false), &theme);
            let mut line = highlighter.render(&case.path, &case.source);
            if !case.other.is_empty() {
                line = super::super::changed_overlay(
                    line,
                    &case.source,
                    &case.other,
                    Style::new().bg(Color::Indexed(2)),
                );
            }
            let line = super::super::expand_tabs(line);
            for width in [8, 28, 100] {
                let area = Rect::new(0, 0, width, 1);
                let mut buffer = Buffer::empty(area);
                let mut display = crate::tui::render::Display::<()>::default();
                display.text(area, line.clone().into(), 0, true);
                display.render(&mut buffer).unwrap();
                crate::tui::render::assert_reference(
                    &buffer,
                    &case.expected,
                    &format!("{} dark={} custom={}", case.path, case.dark, case.custom),
                );
            }
        }
    }
    use crate::tui::theme::colors::Rgb;

    #[test]
    fn syntax_theme_precedence_and_terminal_palette() {
        let defaults = Theme::parse(include_str!("../../assets/default.toml"), true).unwrap();
        let mut theme = Theme::parse(
            r##"
"syntax" = { fg = "#eeeeee" }
"syntax type" = { fg = "#123456" }
"syntax class" = { bold = true }
"syntax keyword" = { fg = "magenta", bold = false, bg = "red" }
"syntax string" = { fg = "#234567" }
"##,
            true,
        )
        .unwrap();
        theme.terminal.palette.insert(5, Rgb([0xab, 0xcd, 0xef]));
        let keyword = syntax_style("keyword", &theme, &defaults);
        assert_eq!(keyword.fg, Some(Color::Rgb(0xab, 0xcd, 0xef)));
        assert!(keyword.add_modifier.is_empty());
        assert!(keyword.bg.is_none());
        let class = syntax_style("class", &theme, &defaults);
        assert_eq!(class.fg, Some(Color::Rgb(0x12, 0x34, 0x56)));
        assert!(class.add_modifier.contains(Modifier::BOLD));
        assert!(
            syntax_style("comment", &theme, &defaults)
                .add_modifier
                .contains(Modifier::ITALIC)
        );
    }

    #[test]
    fn source_cache_survives_large_files_and_resets_with_source_or_theme() {
        let theme = Theme::parse(include_str!("../../assets/default.toml"), true).unwrap();
        let mut highlighter = Highlighter::default();
        highlighter.prepare((1, 0, false), &theme);
        for index in 0..320 {
            highlighter.render("main.go", &format!("value {index}"));
        }
        assert_eq!(highlighter.cache.len(), 320);
        highlighter.prepare((1, 0, false), &theme);
        assert_eq!(highlighter.cache.len(), 320);
        highlighter.prepare((2, 0, false), &theme);
        assert!(highlighter.cache.is_empty());
        let line = highlighter.render("main.go", "// changed");
        let changed = super::super::changed_overlay(
            line,
            "// changed",
            "// original",
            Style::new().bg(Color::Green),
        );
        assert_eq!(
            changed.spans[0].style.fg,
            changed.spans.last().unwrap().style.fg
        );
        assert_eq!(changed.spans.last().unwrap().style.bg, Some(Color::Green));
        highlighter.theme_changed();
        assert!(highlighter.cache.is_empty());
        assert!(highlighter.styles.is_empty());
    }
}
