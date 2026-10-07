use crossterm::event::KeyEvent;

use super::bindings::key_matches;
use super::input::Input;

#[derive(Clone, Debug)]
pub struct PrefixSuggestions {
    entries: Vec<String>,
    matches: Vec<usize>,
    selected: usize,
}

impl PrefixSuggestions {
    pub fn new(entries: Vec<String>) -> Self {
        Self {
            entries,
            matches: Vec::new(),
            selected: 0,
        }
    }

    pub fn edited(&mut self, value: &str) {
        let value = value.to_lowercase();
        let matches = if value.is_empty() {
            Vec::new()
        } else {
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.to_lowercase().starts_with(&value))
                .map(|(index, _)| index)
                .collect()
        };
        if matches != self.matches {
            self.selected = 0;
        }
        self.matches = matches;
    }

    pub fn suffix(&self, value: &str) -> String {
        self.matches
            .get(self.selected)
            .map(|&index| {
                self.entries[index]
                    .chars()
                    .skip(value.chars().count())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn key(&mut self, key: KeyEvent, input: &mut Input) -> bool {
        if key_matches("tab", key) {
            let value = input.value();
            input.set(&format!("{value}{}", self.suffix(&value)));
            self.edited(&input.value());
        } else if ["up", "ctrl+p", "down", "ctrl+n"]
            .iter()
            .any(|expected| key_matches(expected, key))
        {
            if !self.matches.is_empty() {
                self.selected = if key_matches("up", key) || key_matches("ctrl+p", key) {
                    (self.selected + self.matches.len() - 1) % self.matches.len()
                } else {
                    (self.selected + 1) % self.matches.len()
                };
            }
        } else {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    use super::*;

    #[test]
    fn prefix_suggestions_preserve_typed_case_and_apply_only_on_tab() {
        let mut suggestions = PrefixSuggestions::new(vec![
            "Fix 中文 first".into(),
            "fix 中文 second".into(),
            "unrelated".into(),
        ]);
        let mut input = Input::new("fIX 中文", false);
        suggestions.edited(&input.value());
        assert_eq!(suggestions.suffix(&input.value()), " first");
        suggestions.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::empty()),
            &mut input,
        );
        assert_eq!(input.value(), "fIX 中文");
        assert_eq!(suggestions.suffix(&input.value()), " second");
        suggestions.key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::empty()),
            &mut input,
        );
        assert_eq!(input.value(), "fIX 中文 second");
        suggestions.edited("");
        assert!(suggestions.suffix("").is_empty());
    }
}
