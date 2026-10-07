use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use regex::RegexBuilder;
use regex_automata::Anchored;
use regex_automata::Input as RegexInput;
use regex_automata::MatchKind;
use regex_automata::nfa::thompson::pikevm::PikeVM;
use regex_automata::util::syntax;

use super::fuzzy;
use super::input::Input;
use super::render::Display;
use super::theme::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Fuzzy,
    Regex,
}

impl Mode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "off" => Ok(Self::Off),
            "fuzzy" => Ok(Self::Fuzzy),
            "regex" => Ok(Self::Regex),
            _ => Err(format!(
                "invalid value for 'suggest.exec.mode': {value:?} (expected one of: off, fuzzy, \
                 regex)"
            )),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Suggestions {
    entries: Vec<String>,
    mode: Mode,
    cursor: usize,
    matches: Vec<fuzzy::Match>,
}

impl Suggestions {
    pub fn new(entries: Vec<String>, mode: Mode) -> Self {
        Self {
            entries,
            mode,
            cursor: 0,
            matches: Vec::new(),
        }
    }

    pub fn search(&mut self, value: &str) {
        let query = value.trim();
        self.cursor = 0;
        self.matches = if query.is_empty() {
            Vec::new()
        } else {
            match self.mode {
                Mode::Off => Vec::new(),
                Mode::Fuzzy => fuzzy::search_literal(query, &self.entries),
                Mode::Regex => regex_matches(query, &self.entries),
            }
        };
    }

    pub fn selected(&self) -> Option<&str> {
        self.matches
            .get(self.cursor)
            .map(|item| self.entries[item.index].trim_matches('\''))
    }

    pub fn cycle(&mut self) {
        self.mode = match self.mode {
            Mode::Off => Mode::Fuzzy,
            Mode::Fuzzy => Mode::Regex,
            Mode::Regex => {
                self.cursor = 0;
                self.matches.clear();
                Mode::Off
            }
        };
    }

    pub fn navigate(&mut self, delta: isize, input: &mut Input) {
        let count = match self.mode {
            Mode::Off => self.entries.len(),
            _ => self.matches.len(),
        }
        .min(30);
        self.cursor = if count == 0 {
            0
        } else {
            (self.cursor as isize + delta).rem_euclid(count as isize) as usize
        };
        if self.mode == Mode::Off {
            input.set(self.entries.get(self.cursor).map_or("", String::as_str));
        }
    }

    pub fn render<M: Clone>(&self, display: &mut Display<M>, area: Rect, theme: &Theme) {
        if self.matches.is_empty() || area.is_empty() {
            return;
        }
        let title = theme.style("status", "", "title", false);
        let mut lines = vec![Line::from(Span::styled(
            format!(
                "  {} of {} elements in history ",
                self.matches.len(),
                self.entries.len()
            ),
            title,
        ))];
        for (index, item) in self.matches.iter().take(30).enumerate().rev() {
            let selected = index == self.cursor;
            let style = if selected {
                theme.blended("", "", "", true)
            } else {
                theme.style("status", "", "dimmed", false)
            };
            let matched = if selected {
                title
            } else {
                theme.style("status", "", "shortcut", false)
            };
            let mut spans = vec![Span::styled(if selected { "◆ " } else { "  " }, title)];
            spans.extend(
                self.entries[item.index]
                    .char_indices()
                    .map(|(offset, character)| {
                        Span::styled(
                            character.to_string(),
                            if item.offsets.contains(&offset) {
                                matched
                            } else {
                                style
                            },
                        )
                    }),
            );
            lines.push(Line::from(spans));
        }
        let skip = lines.len().saturating_sub(area.height.into());
        let height = (lines.len() - skip) as u16;
        let area = Rect {
            y: area.bottom() - height,
            height,
            ..area
        };
        display.text(
            area,
            Text::from(lines.into_iter().skip(skip).collect::<Vec<_>>()),
            60,
            true,
        );
    }
}

fn regex_matches(pattern: &str, entries: &[String]) -> Vec<fuzzy::Match> {
    let Some(pattern) = super::posix_regex::translate(pattern) else {
        return Vec::new();
    };
    let Ok(first) = RegexBuilder::new(&pattern)
        .multi_line(true)
        .octal(true)
        .build()
    else {
        return Vec::new();
    };
    let Ok(longest) = PikeVM::builder()
        .configure(PikeVM::config().match_kind(MatchKind::All))
        .syntax(syntax::Config::new().multi_line(true).octal(true))
        .build(&pattern)
    else {
        return Vec::new();
    };
    let mut cache = longest.create_cache();
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, value)| {
            let start = first.find(value)?.start();
            // Anchor at the earliest start, then retain every matching NFA path.
            // This gives POSIX leftmost-longest ranges instead of Perl priority.
            let matched = longest.find(
                &mut cache,
                RegexInput::new(value)
                    .range(start..)
                    .anchored(Anchored::Yes),
            )?;
            Some(fuzzy::Match {
                index,
                offsets: matched.range().collect(),
                score: 0,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_matches_kkui_posix_reference() {
        #[derive(serde::Deserialize)]
        struct Case {
            query: String,
            values: Vec<String>,
            matches: Vec<fuzzy::Match>,
        }
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("assets/history-regex-cases.json")).unwrap();
        for case in cases {
            assert_eq!(
                regex_matches(&case.query, &case.values),
                case.matches,
                "pattern {:?}",
                case.query
            );
        }
    }

    #[test]
    fn history_navigation_modes_preserve_drafts_and_literal_spaces() {
        let mut suggestions = Suggestions::new(
            ["log", "show", "log -r @", "login"]
                .map(str::to_owned)
                .to_vec(),
            Mode::Off,
        );
        let mut input = Input::new("draft", false);
        suggestions.navigate(1, &mut input);
        assert_eq!(input.value(), "show");
        suggestions.navigate(-1, &mut input);
        assert_eq!(input.value(), "log");
        suggestions.navigate(-1, &mut input);
        assert_eq!(input.value(), "login");
        suggestions.cycle();
        assert_eq!(suggestions.selected(), None);
        suggestions.search("log ");
        assert_eq!(suggestions.matches.len(), 3);
        suggestions.search("log @");
        assert_eq!(suggestions.selected(), Some("log -r @"));
        assert_eq!(input.value(), "login");
        suggestions.cycle();
        suggestions.search("^show$");
        assert_eq!(suggestions.selected(), Some("show"));
        suggestions.cycle();
        assert_eq!(suggestions.selected(), None);
    }

    #[test]
    fn regex_matches_leftmost_longest_and_rejects_perl_extensions() {
        let entries = ["xx abc ab", "λ界界", "nothing"].map(str::to_owned);
        assert_eq!(regex_matches("a|abc", &entries)[0].offsets, [3, 4, 5]);
        assert_eq!(
            regex_matches("界|界界", &entries)[0].offsets,
            (2..8).collect::<Vec<_>>()
        );
        assert!(regex_matches("(?i)abc", &entries).is_empty());
        assert!(regex_matches(r"\w+", &entries).is_empty());
        assert!(regex_matches("[", &entries).is_empty());
        assert_eq!(
            regex_matches("^xx [[:alpha:]]+", &entries)[0].offsets,
            (0..6).collect::<Vec<_>>()
        );
    }
}
