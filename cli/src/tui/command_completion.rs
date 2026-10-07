use std::ops::Range;

use ansi_to_tui::IntoText as _;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Text;

use super::input::Input;
use super::render::Display;
use super::theme::Theme;

#[derive(Clone, Debug)]
struct Candidate {
    value: String,
    help: String,
}

#[derive(Clone, Debug)]
pub struct Completion {
    command: clap::Command,
    candidates: Vec<Candidate>,
    selected: Option<usize>,
    range: Range<usize>,
    source: (String, usize),
    usage: String,
    value_hint: Option<String>,
    styles: clap::builder::Styles,
    requested: Option<(String, usize)>,
}

// Keep character offsets, like Input, and tolerate unfinished shell quotes.
fn words(value: &str) -> Vec<(Range<usize>, String)> {
    let mut result = Vec::new();
    let mut start = None;
    let mut word = String::new();
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in value.chars().enumerate() {
        if escaped {
            word.push(character);
            escaped = false;
        } else if character == '\\' && quote != Some('\'') {
            start.get_or_insert(index);
            escaped = true;
        } else if quote == Some(character) {
            quote = None;
        } else if quote.is_none() && matches!(character, '\'' | '"') {
            start.get_or_insert(index);
            quote = Some(character);
        } else if quote.is_none() && character.is_whitespace() {
            if let Some(start) = start.take() {
                result.push((start..index, std::mem::take(&mut word)));
            }
        } else {
            start.get_or_insert(index);
            word.push(character);
        }
    }

    if let Some(start) = start {
        result.push((start..value.chars().count(), word));
    }

    result
}

impl Completion {
    pub fn new() -> Self {
        let mut command = crate::commands::default_app();
        // This option belongs to starting the TUI, not commands executed inside it.
        command = command.mut_arg("tui_revset", |arg| arg.hide(true));
        command.build();
        Self {
            command,
            candidates: Vec::new(),
            selected: None,
            range: 0..0,
            source: (String::new(), usize::MAX),
            usage: String::new(),
            value_hint: None,
            styles: clap::builder::Styles::default(),
            requested: None,
        }
    }

    pub fn refresh(&mut self, input: &Input) {
        let value = input.value();
        if self.source == (value.clone(), input.cursor) {
            return;
        }

        self.source = (value.clone(), input.cursor);
        self.selected = None;
        self.candidates.clear();
        self.value_hint = None;
        let tokens = words(&value);
        let current = tokens
            .iter()
            .position(|(range, _)| range.start <= input.cursor && input.cursor <= range.end);
        self.range = current.map_or(input.cursor..input.cursor, |index| tokens[index].0.clone());
        let prefix: String = value
            .chars()
            .skip(self.range.start)
            .take(input.cursor - self.range.start)
            .collect();
        let prefix = words(&prefix)
            .first()
            .map(|(_, word)| word.clone())
            .unwrap_or_default();
        let mut command = &self.command;
        let mut pending: Option<&clap::Arg> = None;
        let mut positional = false;
        let mut options = true;
        for (_, word) in tokens.iter().take(current.unwrap_or_else(|| {
            tokens
                .iter()
                .take_while(|(range, _)| range.end < input.cursor)
                .count()
        })) {
            if pending.take().is_some() {
                continue;
            }

            if word == "--" {
                options = false;
                positional = true;
                continue;
            }

            if options && word.starts_with('-') {
                let (name, attached) = word
                    .split_once('=')
                    .map_or((word.as_str(), false), |(name, _)| (name, true));
                if let Some(arg) = find_option(command, name) {
                    if arg.get_action().takes_values() && !attached {
                        pending = Some(arg);
                    }
                }
                continue;
            }

            if !positional && let Some(child) = command.find_subcommand(word) {
                command = child;
            } else {
                positional = true;
            }
        }

        self.usage = command.clone().render_usage().ansi().to_string();
        self.styles = command.get_styles().clone();
        let attached = prefix
            .split_once('=')
            .and_then(|(name, _)| find_option(command, name))
            .or_else(|| {
                if prefix.starts_with('-')
                    && !prefix.starts_with("--")
                    && prefix.chars().count() > 2
                {
                    find_option(command, &prefix.chars().take(2).collect::<String>())
                        .filter(|arg| arg.get_action().takes_values())
                } else {
                    None
                }
            });
        if let Some(arg) = pending.or(attached) {
            let placeholder = self.styles.get_placeholder();
            self.value_hint = Some(format!(
                "Value: {placeholder}{}{placeholder:#}",
                arg.get_value_names()
                    .map(|names| {
                        names
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_else(|| arg.get_id().to_string())
            ));
            return;
        }

        if !positional && !prefix.starts_with('-') {
            for child in command
                .get_subcommands()
                .filter(|child| !child.is_hide_set())
            {
                self.candidates.push(Candidate {
                    value: child.get_name().to_owned(),
                    help: child
                        .get_about()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                });
            }
        }

        if options && (prefix.is_empty() || prefix.starts_with('-')) {
            for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
                let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
                if let Some(long) = arg.get_long() {
                    self.candidates.push(Candidate {
                        value: format!("--{long}"),
                        help: help.clone(),
                    });
                }
                if let Some(short) = arg.get_short() {
                    self.candidates.push(Candidate {
                        value: format!("-{short}"),
                        help,
                    });
                }
            }
        }

        self.candidates
            .retain(|candidate| candidate.value.starts_with(&prefix));
        self.candidates.sort_by(|a, b| {
            a.value
                .starts_with('-')
                .cmp(&b.value.starts_with('-'))
                .then_with(|| a.value.cmp(&b.value))
        });
    }

    pub fn query(&mut self, input: &Input) -> Option<Vec<String>> {
        self.refresh(input);
        if self.requested.as_ref() == Some(&self.source) {
            return None;
        }
        self.requested = Some(self.source.clone());
        let mut arguments: Vec<_> = words(&input.value())
            .into_iter()
            .take_while(|(range, _)| range.start < self.range.start)
            .map(|(_, word)| word)
            .collect();
        let current: String = input
            .value()
            .chars()
            .skip(self.range.start)
            .take(input.cursor - self.range.start)
            .collect();
        arguments.push(
            words(&current)
                .into_iter()
                .next()
                .map(|(_, word)| word)
                .unwrap_or_default(),
        );
        Some(arguments)
    }

    pub fn loaded(&mut self, input: &Input, output: &str) {
        self.refresh(input);
        self.candidates = output
            .lines()
            .filter_map(|line| {
                let (value, help) = line.split_once('\t').unwrap_or((line, ""));
                if value.is_empty() || shlex::try_quote(value).is_err() {
                    return None;
                }
                Some(Candidate {
                    value: value.into(),
                    help: help.into(),
                })
            })
            .collect();
        self.selected = None;
        if !self.candidates.is_empty() {
            self.value_hint = None;
        }
    }

    pub fn complete(&mut self, input: &mut Input, reverse: bool) {
        self.refresh(input);
        if self.candidates.is_empty() {
            return;
        }

        let count = self.candidates.len();
        let selected = match self.selected {
            None => {
                if reverse {
                    count - 1
                } else {
                    0
                }
            }
            Some(index) => {
                if reverse {
                    (index + count - 1) % count
                } else {
                    (index + 1) % count
                }
            }
        };
        let Ok(replacement) = shlex::try_quote(&self.candidates[selected].value) else {
            return;
        };
        let value = input.value();
        let updated = value.chars().take(self.range.start).collect::<String>()
            + &replacement
            + &value.chars().skip(self.range.end).collect::<String>();
        input.set(&updated);
        self.range.end = self.range.start + replacement.chars().count();
        input.cursor = self.range.end;
        self.source = (updated, input.cursor);
        self.requested = Some(self.source.clone());
        self.selected = Some(selected);
    }

    pub fn render<M: Clone>(
        &mut self,
        input: &Input,
        history: Option<&str>,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
    ) {
        self.refresh(input);
        if area.is_empty() {
            return;
        }

        let height = area.height.min(9);
        let capacity = usize::from(height.saturating_sub(2 + u16::from(history.is_some())));
        let start = self
            .selected
            .unwrap_or(0)
            .saturating_sub(capacity.saturating_sub(1));
        let style = theme.style("status", "", "dimmed", false);
        let mut lines = vec![help_line(&self.usage, style)];
        if let Some(hint) = &self.value_hint {
            lines.push(help_line(hint, style));
        } else if self.candidates.is_empty() {
            lines.push(Line::styled("No matching commands or options", style));
        } else {
            for (index, candidate) in self
                .candidates
                .iter()
                .enumerate()
                .skip(start)
                .take(capacity)
            {
                let literal = self.styles.get_literal();
                lines.push(help_line(
                    &format!(
                        "{literal}{}{literal:#}  {}",
                        candidate.value,
                        candidate.help.lines().next().unwrap_or_default()
                    ),
                    if self.selected == Some(index) {
                        theme.blended("", "", "", true)
                    } else {
                        style
                    },
                ));
            }
        }
        if let Some(history) = history {
            lines.push(Line::styled(
                format!("History (↑/↓ to recall): {history}"),
                style,
            ));
        }
        lines.push(Line::styled(
            "Tab / Shift+Tab complete · Enter execute · Esc cancel",
            style,
        ));
        lines.truncate(usize::from(height));
        let height = lines.len() as u16;
        display.text(
            Rect {
                y: area.bottom() - height,
                height,
                ..area
            },
            Text::from(lines),
            61,
            true,
        );
    }
}

fn help_line(content: &str, base: Style) -> Line<'static> {
    let mut line = content
        .into_text()
        .ok()
        .and_then(|text| text.lines.into_iter().next())
        .unwrap_or_else(|| Line::raw(content.to_owned()));
    line.style = base;
    for span in &mut line.spans {
        span.style = super::render::inherit_ansi(base, span.style);
    }

    line
}

fn find_option<'a>(command: &'a clap::Command, name: &str) -> Option<&'a clap::Arg> {
    command.get_arguments().find(|arg| {
        arg.get_long()
            .is_some_and(|long| name == format!("--{long}"))
            || arg.get_all_aliases().is_some_and(|aliases| {
                aliases
                    .iter()
                    .any(|alias| name.strip_prefix("--") == Some(*alias))
            })
            || arg
                .get_short()
                .is_some_and(|short| name == format!("-{short}"))
    })
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;
    use ratatui::style::Modifier;

    use super::*;

    fn render_completion(value: &str, selected: bool, width: u16) -> Buffer {
        let mut completion = Completion::new();
        let input = Input::new(value, false);
        completion.refresh(&input);
        if selected {
            completion.selected = Some(0);
        }

        let mut theme = Theme::default();
        theme
            .colors
            .insert("status dimmed".into(), Style::new().fg(Color::DarkGray));
        theme.colors.insert(
            ":selected".into(),
            Style::new().fg(Color::White).bg(Color::Blue),
        );
        let area = Rect::new(0, 0, width, 9);
        let mut display = Display::<()>::default();
        completion.render(&input, None, &mut display, area, &theme);
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        buffer
    }

    fn cell_at_text<'a>(buffer: &'a Buffer, text: &str) -> &'a ratatui::buffer::Cell {
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            if let Some(x) = row.find(text) {
                return &buffer[(x as u16, y)];
            }
        }
        panic!("missing rendered text: {text}");
    }

    #[test]
    fn completion_help_preserves_cli_colors_and_selection() {
        for width in [24, 100] {
            for selected in [false, true] {
                for (input, literal) in [("lo", "log  "), ("log --revi", "--revision  ")] {
                    let buffer = render_completion(input, selected, width);
                    let usage = cell_at_text(&buffer, "Usage:");
                    assert_eq!(usage.fg, Color::Yellow);
                    assert!(usage.modifier.contains(Modifier::BOLD));
                    let name = cell_at_text(&buffer, literal);
                    assert_eq!(name.fg, Color::Green);
                    assert!(name.modifier.contains(Modifier::BOLD));
                    if selected {
                        assert_eq!(name.bg, Color::Blue);
                    }
                }
            }
        }

        let buffer = render_completion("log -r ", false, 100);
        let placeholder = cell_at_text(&buffer, "REVSETS");
        assert_eq!(placeholder.fg, Color::Green);
        assert!(!placeholder.modifier.contains(Modifier::BOLD));
        let buffer = render_completion("lo", false, 100);
        assert_eq!(cell_at_text(&buffer, "Show").fg, Color::DarkGray);
    }

    fn candidates(value: &str) -> Vec<String> {
        let mut completion = Completion::new();
        completion.refresh(&Input::new(value, false));
        completion
            .candidates
            .into_iter()
            .map(|item| item.value)
            .collect()
    }

    #[test]
    fn command_tree_and_options_come_from_cli() {
        assert!(candidates("").contains(&"log".into()));
        assert!(candidates("remote ").contains(&"add".into()));
        assert!(candidates("log --").contains(&"--revision".into()));
        assert!(candidates("log -r ").is_empty());
        assert!(candidates("log --revision=@").is_empty());
        assert!(candidates("does-not-exist").is_empty());
        assert!(!candidates("").contains(&"debug".into()));
    }

    #[test]
    fn dynamic_completion_replaces_only_the_current_argument() {
        for (source, cursor, query, result, expected) in [
            (
                "log -r ma --limit 5",
                9,
                vec!["log", "-r", "ma"],
                "main\tMain branch\n",
                "log -r main --limit 5",
            ),
            (
                "log --revision=ma",
                17,
                vec!["log", "--revision=ma"],
                "--revision=main\n",
                "log '--revision=main'",
            ),
            ("new 'ma", 7, vec!["new", "ma"], "main\n", "new main"),
            (
                "bookmark delete 分",
                17,
                vec!["bookmark", "delete", "分"],
                "分支\n",
                "bookmark delete '分支'",
            ),
            (
                "bookmark set ",
                13,
                vec!["bookmark", "set", ""],
                "feature one\n",
                "bookmark set 'feature one'",
            ),
        ] {
            let mut completion = Completion::new();
            let mut input = Input::new(source, false);
            input.cursor = cursor;
            assert_eq!(completion.query(&input).unwrap(), query);
            assert!(completion.query(&input).is_none());
            completion.loaded(&input, result);
            completion.complete(&mut input, false);
            assert_eq!(input.value(), expected);
            assert!(completion.query(&input).is_none());
        }
    }

    #[test]
    fn completion_cycles_and_preserves_surrounding_arguments() {
        let mut completion = Completion::new();
        let mut input = Input::new("log --no -r '你好'", false);
        input.cursor = 8;
        completion.complete(&mut input, false);
        let first = input.value();
        assert!(first.ends_with(" -r '你好'"));
        completion.complete(&mut input, false);
        assert_ne!(input.value(), first);
        completion.complete(&mut input, true);
        assert_eq!(input.value(), first);
    }

    #[test]
    fn unfinished_quotes_and_value_arguments_do_not_offer_commands() {
        assert!(candidates("describe -m 'hello world").is_empty());
        assert!(candidates("log -- -").is_empty());
        assert!(
            candidates("log -r '@' --no")
                .iter()
                .any(|value| value.starts_with("--no"))
        );
        let mut completion = Completion::new();
        let mut input = Input::new("'lo", false);
        completion.complete(&mut input, false);
        assert_eq!(input.value(), "log");
    }
}
