use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use serde::Deserialize;
use serde::Serialize;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum Keys {
    One(String),
    Many(Vec<String>),
    #[default]
    None,
}

impl Keys {
    pub fn as_slice(&self) -> &[String] {
        match self {
            Self::One(key) => std::slice::from_ref(key),
            Self::Many(keys) => keys,
            Self::None => &[],
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Binding {
    pub action: String,
    pub scope: String,
    pub desc: String,
    pub key: Keys,
    pub seq: Keys,
    pub args: toml::Table,
}

impl Binding {
    pub fn validate(&self) -> Result<(), String> {
        let keys = self.key.as_slice();
        let sequence = self.seq.as_slice();
        if self.action.is_empty() || self.scope.is_empty() {
            return Err("binding action and scope are required".into());
        }
        if keys.is_empty() == sequence.is_empty() {
            return Err(format!(
                "binding {:?} must set exactly one of key or seq",
                self.action
            ));
        }
        if keys.iter().chain(sequence).any(String::is_empty) {
            return Err(format!("binding {:?} contains an empty key", self.action));
        }
        if sequence.len() == 1 {
            return Err(format!(
                "binding {:?} has only one sequence key; use key instead",
                self.action
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leak {
    All,
    Global,
    None,
}

#[derive(Clone, Debug)]
pub struct Scope<'a> {
    pub name: &'a str,
    pub leak: Leak,
    pub global: bool,
}

pub fn visible_scopes<'a, 'b>(scopes: &'a [Scope<'b>]) -> Vec<&'a Scope<'b>> {
    let mut result = Vec::new();
    for (index, scope) in scopes.iter().enumerate() {
        result.push(scope);
        match scope.leak {
            Leak::None => break,
            Leak::Global => {
                result.extend(scopes[index + 1..].iter().filter(|scope| scope.global));
                break;
            }
            Leak::All => {}
        }
    }
    result
}

#[derive(Clone, Debug, PartialEq)]
pub enum Resolution {
    Unmatched,
    Consumed,
    Pending(Vec<Continuation>),
    Action(Binding),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Continuation {
    pub key: String,
    pub description: String,
    pub leaf: bool,
}

#[derive(Debug)]
pub struct Dispatcher {
    bindings: Vec<Binding>,
    sequence: Vec<KeyEvent>,
    candidates: Vec<usize>,
}

impl Dispatcher {
    pub fn new(mut bindings: Vec<Binding>) -> Result<Self, String> {
        for binding in &mut bindings {
            binding.action = binding.action.trim().to_owned();
            binding.scope = binding.scope.trim().to_owned();
            binding.desc = binding.desc.trim().to_owned();
            binding.validate()?;
        }
        Ok(Self {
            bindings,
            sequence: Vec::new(),
            candidates: Vec::new(),
        })
    }

    pub fn reset(&mut self) {
        self.sequence.clear();
        self.candidates.clear();
    }

    pub fn resolve(&mut self, key: KeyEvent, scopes: &[Scope<'_>]) -> Resolution {
        if !self.candidates.is_empty() {
            return self.continue_sequence(key);
        }

        let visible = visible_scopes(scopes);
        for scope in &visible {
            for (index, binding) in self.bindings.iter().enumerate() {
                if binding.scope == scope.name
                    && binding
                        .seq
                        .as_slice()
                        .first()
                        .is_some_and(|first| key_matches(first, key))
                {
                    self.candidates.push(index);
                }
            }
        }
        if !self.candidates.is_empty() {
            self.sequence.push(key);
            return Resolution::Pending(self.continuations());
        }
        for scope in visible {
            for binding in self.bindings.iter().rev() {
                if binding.scope == scope.name
                    && binding
                        .key
                        .as_slice()
                        .iter()
                        .any(|candidate| key_matches(candidate, key))
                {
                    return Resolution::Action(binding.clone());
                }
            }
        }
        Resolution::Unmatched
    }

    fn continue_sequence(&mut self, key: KeyEvent) -> Resolution {
        if key_matches("esc", key) {
            self.reset();
            return Resolution::Consumed;
        }
        self.sequence.push(key);
        self.candidates.retain(|&index| {
            let sequence = self.bindings[index].seq.as_slice();
            sequence.len() >= self.sequence.len()
                && sequence
                    .iter()
                    .zip(&self.sequence)
                    .all(|(expected, &key)| key_matches(expected, key))
        });
        let mut selected: Option<Binding> = None;
        for &index in &self.candidates {
            let binding = &self.bindings[index];
            if binding.seq.as_slice().len() == self.sequence.len()
                && selected
                    .as_ref()
                    .is_none_or(|previous| previous.scope == binding.scope)
            {
                selected = Some(binding.clone());
            }
        }
        if let Some(binding) = selected {
            self.reset();
            return Resolution::Action(binding);
        }
        if self.candidates.is_empty() {
            self.reset();
            return Resolution::Consumed;
        }
        Resolution::Pending(self.continuations())
    }

    fn continuations(&self) -> Vec<Continuation> {
        let mut result: Vec<Continuation> = Vec::new();
        for &index in &self.candidates {
            let binding = &self.bindings[index];
            let sequence = binding.seq.as_slice();
            let Some(key) = sequence.get(self.sequence.len()) else {
                continue;
            };
            let description = if binding.desc.is_empty() {
                &binding.action
            } else {
                &binding.desc
            };
            if let Some(previous) = result.iter_mut().find(|previous| previous.key == *key) {
                previous.description.push_str(", ");
                previous.description.push_str(description);
                previous.leaf &= sequence.len() == self.sequence.len() + 1;
            } else {
                result.push(Continuation {
                    key: key.clone(),
                    description: description.clone(),
                    leaf: sequence.len() == self.sequence.len() + 1,
                });
            }
        }
        result
    }
}

pub fn key_matches(expected: &str, key: KeyEvent) -> bool {
    let mut remaining = expected;
    let mut modifiers = KeyModifiers::empty();
    loop {
        let mut matched = false;
        for (prefix, modifier) in [
            ("ctrl+", KeyModifiers::CONTROL),
            ("alt+", KeyModifiers::ALT),
            ("shift+", KeyModifiers::SHIFT),
            ("super+", KeyModifiers::SUPER),
        ] {
            if let Some(suffix) = remaining.strip_prefix(prefix) {
                remaining = suffix;
                modifiers |= modifier;
                matched = true;
                break;
            }
        }
        if !matched {
            break;
        }
    }
    let code = match remaining {
        "esc" => KeyCode::Esc,
        "enter" => KeyCode::Enter,
        "tab" if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
        "tab" => KeyCode::Tab,
        "space" => KeyCode::Char(' '),
        "backspace" => KeyCode::Backspace,
        "insert" => KeyCode::Insert,
        "delete" => KeyCode::Delete,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pgup" => KeyCode::PageUp,
        "pgdown" => KeyCode::PageDown,
        value if value.starts_with('f') && value.len() > 1 => {
            if let Ok(number) = value[1..].parse() {
                KeyCode::F(number)
            } else {
                return false;
            }
        }
        value => {
            let mut chars = value.chars();
            let Some(first) = chars.next() else {
                return false;
            };
            if chars.next().is_some() {
                return false;
            }
            KeyCode::Char(first)
        }
    };
    let mut actual_code = key.code;
    let mut actual_modifiers = key.modifiers;
    let mut expected_code = code;
    if let KeyCode::Char(character) = actual_code {
        if !character.is_alphabetic() {
            actual_modifiers.remove(KeyModifiers::SHIFT);
        }
        if character.is_uppercase() {
            actual_code = KeyCode::Char(character.to_lowercase().next().unwrap_or(character));
            actual_modifiers |= KeyModifiers::SHIFT;
        }
    }
    if let KeyCode::Char(character) = expected_code {
        if !character.is_alphabetic() {
            modifiers.remove(KeyModifiers::SHIFT);
        }
        if character.is_uppercase() {
            expected_code = KeyCode::Char(character.to_lowercase().next().unwrap_or(character));
            modifiers |= KeyModifiers::SHIFT;
        }
    }
    if actual_code == KeyCode::BackTab {
        actual_modifiers |= KeyModifiers::SHIFT;
    }
    actual_code == expected_code && actual_modifiers == modifiers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)
    }

    fn binding(action: &str, scope: &str, key: &str, sequence: &[&str]) -> Binding {
        Binding {
            action: action.into(),
            scope: scope.into(),
            key: if key.is_empty() {
                Keys::None
            } else {
                Keys::One(key.into())
            },
            seq: if sequence.is_empty() {
                Keys::None
            } else {
                Keys::Many(sequence.iter().map(|value| (*value).into()).collect())
            },
            ..Binding::default()
        }
    }

    #[test]
    fn shifted_characters_and_backtab_match_terminal_encodings() {
        assert!(key_matches("shift+l", key('L')));
        assert!(key_matches("G", key('G')));
        assert!(!key_matches("g", key('G')));
        assert!(key_matches(
            "shift+tab",
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)
        ));
        assert!(key_matches(
            "f1",
            KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)
        ));
        assert!(key_matches("+", key('+')));
        assert!(!key_matches("shift+x", key('x')));
    }

    #[test]
    fn insert_bindings_dispatch_single_keys_and_sequences_with_modifiers() {
        let scopes = [Scope {
            name: "ui",
            leak: Leak::None,
            global: true,
        }];
        for (name, modifiers) in [
            ("insert", KeyModifiers::NONE),
            ("ctrl+insert", KeyModifiers::CONTROL),
            ("shift+insert", KeyModifiers::SHIFT),
            ("alt+insert", KeyModifiers::ALT),
        ] {
            let event = KeyEvent::new(KeyCode::Insert, modifiers);
            assert!(key_matches(name, event), "{name}");
            assert!(!key_matches(
                name,
                KeyEvent::new(KeyCode::Delete, modifiers)
            ));
            assert!(!key_matches(
                name,
                KeyEvent::new(KeyCode::Insert, modifiers ^ KeyModifiers::CONTROL)
            ));
            for sequence in [false, true] {
                let expected = if sequence {
                    binding("ui.quit", "ui", "", &["g", name])
                } else {
                    binding("ui.quit", "ui", name, &[])
                };
                let mut dispatcher = Dispatcher::new(vec![expected.clone()]).unwrap();
                if sequence {
                    assert!(matches!(
                        dispatcher.resolve(key('g'), &scopes),
                        Resolution::Pending(_)
                    ));
                }

                assert_eq!(
                    dispatcher.resolve(event, &scopes),
                    Resolution::Action(expected)
                );
            }
        }
    }

    #[test]
    fn scope_leaks_preserve_modal_isolation() {
        let scopes = [
            Scope {
                name: "input",
                leak: Leak::Global,
                global: false,
            },
            Scope {
                name: "revisions",
                leak: Leak::All,
                global: false,
            },
            Scope {
                name: "ui",
                leak: Leak::All,
                global: true,
            },
        ];
        let names: Vec<_> = visible_scopes(&scopes)
            .iter()
            .map(|scope| scope.name)
            .collect();
        assert_eq!(names, ["input", "ui"]);
        let scopes = [
            Scope {
                name: "input",
                leak: Leak::None,
                global: false,
            },
            scopes[2].clone(),
        ];
        assert_eq!(visible_scopes(&scopes).len(), 1);
    }

    #[test]
    fn inner_scope_and_last_override_win() {
        let mut dispatcher = Dispatcher::new(vec![
            binding("outer", "ui", "x", &[]),
            binding("old", "revisions", "x", &[]),
            binding("new", "revisions", "x", &[]),
        ])
        .unwrap();
        let scopes = [
            Scope {
                name: "revisions",
                leak: Leak::All,
                global: false,
            },
            Scope {
                name: "ui",
                leak: Leak::All,
                global: true,
            },
        ];
        let Resolution::Action(action) = dispatcher.resolve(key('x'), &scopes) else {
            panic!("expected action");
        };
        assert_eq!(action.action, "new");
    }

    #[test]
    fn sequences_win_over_single_keys_and_swallow_invalid_continuations() {
        let mut dispatcher = Dispatcher::new(vec![
            binding("single", "ui", "g", &[]),
            binding("top", "ui", "", &["g", "g"]),
        ])
        .unwrap();
        let scopes = [Scope {
            name: "ui",
            leak: Leak::All,
            global: true,
        }];
        assert!(matches!(
            dispatcher.resolve(key('g'), &scopes),
            Resolution::Pending(_)
        ));
        assert_eq!(dispatcher.resolve(key('x'), &scopes), Resolution::Consumed);
        assert!(matches!(
            dispatcher.resolve(key('g'), &scopes),
            Resolution::Pending(_)
        ));
        let Resolution::Action(action) = dispatcher.resolve(key('g'), &scopes) else {
            panic!("expected sequence action");
        };
        assert_eq!(action.action, "top");
    }
}
