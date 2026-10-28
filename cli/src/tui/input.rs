use std::ops::Range;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use unicode_width::UnicodeWidthChar as _;
use unicode_width::UnicodeWidthStr as _;

use super::bindings::key_matches;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    Paste,
    Copy(String),
}

#[derive(Clone, Debug, Default)]
pub struct Input {
    characters: Vec<char>,
    pub cursor: usize,
    selection: Option<(usize, usize)>,
    pub multiline: bool,
    pub password: bool,
    pub horizontal_offset: usize,
    pub vertical_offset: usize,
    pub killed: String,
    preferred_column: Option<usize>,
}

impl Input {
    pub fn new(value: &str, multiline: bool) -> Self {
        let mut input = Self {
            multiline,
            ..Self::default()
        };
        input.set(value);
        input
    }

    pub fn value(&self) -> String {
        self.characters.iter().collect()
    }

    pub fn set(&mut self, value: &str) {
        self.characters = if self.multiline {
            value.replace('\t', "    ").chars().collect()
        } else {
            value.chars().collect()
        };
        self.cursor = self.characters.len();
        self.selection = None;
        self.preferred_column = None;
    }

    pub fn selection(&self) -> Option<Range<usize>> {
        self.selection
            .filter(|(anchor, head)| anchor != head)
            .map(|(anchor, head)| anchor.min(head)..anchor.max(head))
    }

    fn remove(&mut self, range: Range<usize>) {
        self.cursor = range.start;
        self.characters.drain(range);
        self.selection = None;
        self.preferred_column = None;
    }

    pub fn insert(&mut self, value: &str) {
        if let Some(selection) = self.selection() {
            self.remove(selection);
        }
        let value = if self.multiline {
            value.replace('\t', "    ")
        } else {
            value.to_owned()
        };
        let characters: Vec<_> = value
            .chars()
            .filter_map(|character| match character {
                '\n' | '\r' | '\t' if !self.multiline => Some(' '),
                '\r' => None,
                '\n' | '\t' => Some(character),
                character if character.is_control() => None,
                character => Some(character),
            })
            .collect();
        let count = characters.len();
        self.characters.splice(self.cursor..self.cursor, characters);
        self.cursor += count;
        self.selection = None;
        self.preferred_column = None;
    }

    pub fn clear(&mut self) {
        if !self.characters.is_empty() {
            self.killed = self.value();
        }
        self.set("");
    }

    fn line_start(&self) -> usize {
        self.characters[..self.cursor]
            .iter()
            .rposition(|&character| character == '\n')
            .map_or(0, |index| index + 1)
    }

    fn line_end(&self) -> usize {
        self.characters[self.cursor..]
            .iter()
            .position(|&character| character == '\n')
            .map_or(self.characters.len(), |index| self.cursor + index)
    }

    fn word_backward(&self) -> usize {
        let mut position = self.cursor;
        while position > 0 && self.characters[position - 1].is_whitespace() {
            position -= 1;
        }
        while position > 0 && !self.characters[position - 1].is_whitespace() {
            position -= 1;
        }
        position
    }

    fn word_forward(&self) -> usize {
        let mut position = self.cursor;
        while position < self.characters.len() && self.characters[position].is_whitespace() {
            position += 1;
        }
        while position < self.characters.len() && !self.characters[position].is_whitespace() {
            position += 1;
        }
        position
    }

    fn move_to(&mut self, position: usize, select: bool) {
        if select {
            let selection = self.selection.get_or_insert((self.cursor, self.cursor));
            selection.1 = position.min(self.characters.len());
        } else {
            self.selection = None;
        }
        self.cursor = position.min(self.characters.len());
        self.preferred_column = None;
    }

    fn move_vertical(&mut self, delta: isize, width: usize, select: bool) {
        let lines = self.wrapped_lines(width);
        let (row, column) = cursor_position(&lines, self.cursor, &self.characters);
        let column = self.preferred_column.unwrap_or(column);
        let target = row.saturating_add_signed(delta).min(lines.len() - 1);
        let range = &lines[target];
        let mut position = range.start;
        let mut current_column = 0;
        while position < range.end {
            let next = current_column + self.characters[position].width().unwrap_or(0);
            if next > column {
                break;
            }
            current_column = next;
            position += 1;
        }
        self.move_to(position, select);
        self.preferred_column = Some(column);
    }

    pub fn key(&mut self, key: KeyEvent, width: usize, height: usize) -> Effect {
        let matches = |keys: &[&str]| keys.iter().any(|expected| key_matches(expected, key));
        let mut movement = key;
        // Shifted letters may arrive as uppercase characters without a Shift flag.
        if let KeyCode::Char(character) = movement.code
            && character.is_ascii_uppercase()
        {
            movement.code = KeyCode::Char(character.to_ascii_lowercase());
            movement.modifiers.insert(KeyModifiers::SHIFT);
        }

        let select = self.multiline && movement.modifiers.contains(KeyModifiers::SHIFT);
        movement.modifiers.remove(KeyModifiers::SHIFT);
        let moves = |keys: &[&str]| keys.iter().any(|expected| key_matches(expected, movement));
        if moves(&["left", "ctrl+b"]) {
            self.move_to(self.cursor.saturating_sub(1), select);
        } else if moves(&["right", "ctrl+f"]) {
            self.move_to(self.cursor + 1, select);
        } else if moves(&["alt+left", "ctrl+left", "alt+b"]) {
            self.move_to(self.word_backward(), select);
        } else if moves(&["alt+right", "ctrl+right", "alt+f"]) {
            self.move_to(self.word_forward(), select);
        } else if moves(&["home", "ctrl+a"]) {
            self.move_to(self.line_start(), select);
        } else if moves(&["end", "ctrl+e"]) {
            self.move_to(self.line_end(), select);
        } else if self.multiline && matches(&["ctrl+home", "alt+<"]) {
            self.move_to(0, select);
        } else if self.multiline && matches(&["ctrl+end", "alt+>"]) {
            self.move_to(self.characters.len(), select);
        } else if self.multiline && moves(&["up", "ctrl+p", "down", "ctrl+n", "pgup", "pgdown"]) {
            let delta = if moves(&["up", "ctrl+p"]) {
                -1
            } else if moves(&["down", "ctrl+n"]) {
                1
            } else if moves(&["pgup"]) {
                -(height as isize)
            } else {
                height as isize
            };
            self.move_vertical(delta, width, select);
        } else if matches(&[
            "backspace",
            "ctrl+h",
            "delete",
            "ctrl+d",
            "alt+backspace",
            "ctrl+w",
            "ctrl+backspace",
            "alt+delete",
            "alt+d",
            "ctrl+delete",
        ]) {
            let range = self.selection().unwrap_or_else(|| {
                if matches(&["backspace", "ctrl+h"]) {
                    self.cursor.saturating_sub(1)..self.cursor
                } else if matches(&["delete", "ctrl+d"]) {
                    self.cursor..(self.cursor + 1).min(self.characters.len())
                } else if matches(&["alt+backspace", "ctrl+w", "ctrl+backspace"]) {
                    self.word_backward()..self.cursor
                } else {
                    self.cursor..self.word_forward()
                }
            });
            self.remove(range);
        } else if matches(&["ctrl+k", "ctrl+u"]) {
            let range = if matches(&["ctrl+k"]) {
                let end = if self.cursor == self.line_end() {
                    (self.cursor + 1).min(self.characters.len())
                } else {
                    self.line_end()
                };
                self.cursor..end
            } else {
                let start = if self.cursor == self.line_start() {
                    self.cursor.saturating_sub(1)
                } else {
                    self.line_start()
                };
                start..self.cursor
            };
            if !range.is_empty() {
                self.killed = self.characters[range.clone()].iter().collect();
                self.remove(range);
            }
        } else if self.multiline && matches(&["ctrl+y"]) {
            self.insert(&self.killed.clone());
        } else if matches(&["ctrl+v"]) {
            return Effect::Paste;
        } else if self.multiline && matches(&["enter", "ctrl+m"]) {
            self.insert("\n");
        } else if self.multiline && matches(&["ctrl+g"]) {
            self.selection = Some((0, self.characters.len()));
        } else if self.multiline && matches(&["ctrl+shift+c"]) {
            if let Some(selection) = self.selection() {
                return Effect::Copy(self.characters[selection].iter().collect());
            }
        } else if self.multiline
            && matches(&["ctrl+t"])
            && self.characters.len() > 1
            && self.cursor > 0
        {
            let end = (self.cursor + 1).min(self.characters.len());
            if self.characters[end - 1] != '\n' && self.characters[end - 2] != '\n' {
                self.characters.swap(end - 1, end - 2);
                self.move_to(end, false);
            }
        } else if self.multiline && matches(&["alt+c", "alt+l", "alt+u"]) {
            let end = self.word_forward();
            let value: String = self.characters[self.cursor..end].iter().collect();
            let replacement = if matches(&["alt+u"]) {
                value.to_uppercase()
            } else if matches(&["alt+l"]) {
                value.to_lowercase()
            } else {
                let mut first = true;
                value
                    .chars()
                    .flat_map(|character| {
                        if first && !character.is_whitespace() {
                            first = false;
                            character.to_uppercase().collect::<Vec<_>>()
                        } else {
                            character.to_lowercase().collect()
                        }
                    })
                    .collect()
            };
            self.remove(self.cursor..end);
            self.insert(&replacement);
        } else if let KeyCode::Char(character) = key.code {
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
            {
                self.insert(&character.to_string());
            }
        }
        Effect::None
    }

    pub fn wrapped_lines(&self, width: usize) -> Vec<Range<usize>> {
        let width = width.max(1);
        let mut lines = Vec::new();
        let mut start = 0;
        for end in 0..=self.characters.len() {
            if end != self.characters.len() && self.characters[end] != '\n' {
                continue;
            }
            if self.multiline {
                wrap_line(&self.characters, start..end, width, &mut lines);
            } else {
                lines.push(start..end);
            }
            start = end + 1;
        }
        lines
    }

    pub fn view(&mut self, width: usize, height: usize) -> (Vec<String>, (usize, usize)) {
        let lines = self.wrapped_lines(width);
        let (row, column) = cursor_position(&lines, self.cursor, &self.characters);
        if row < self.vertical_offset {
            self.vertical_offset = row;
        } else if row >= self.vertical_offset + height {
            self.vertical_offset = row.saturating_sub(height.saturating_sub(1));
        }
        if !self.multiline {
            if column < self.horizontal_offset {
                self.horizontal_offset = column;
            } else if column >= self.horizontal_offset + width {
                self.horizontal_offset = column.saturating_sub(width.saturating_sub(1));
            }
        }
        let rendered = lines
            .iter()
            .skip(self.vertical_offset)
            .take(height)
            .map(|range| {
                let mut position = 0;
                self.characters[range.clone()]
                    .iter()
                    .flat_map(|&character| {
                        let character_width = character.width().unwrap_or(0);
                        let visible = self.multiline || position >= self.horizontal_offset;
                        position += character_width;
                        if !visible {
                            String::new()
                        } else if self.password {
                            "*".repeat(character_width)
                        } else if self.multiline && character.is_whitespace() {
                            " ".into()
                        } else {
                            character.to_string()
                        }
                        .chars()
                        .collect::<Vec<_>>()
                    })
                    .collect()
            })
            .collect();
        (
            rendered,
            (
                column.saturating_sub(self.horizontal_offset),
                row.saturating_sub(self.vertical_offset),
            ),
        )
    }

    pub fn styled_view(
        &mut self,
        width: usize,
        height: usize,
        style: ratatui::style::Style,
        selected: ratatui::style::Style,
    ) -> (Vec<ratatui::text::Line<'static>>, (usize, usize)) {
        use ratatui::text::Line;
        use ratatui::text::Span;
        let (lines, cursor) = self.view(width, height);
        let Some(selection) = self.selection().filter(|_| self.multiline) else {
            return (
                lines
                    .into_iter()
                    .map(|line| Line::styled(line, style))
                    .collect(),
                cursor,
            );
        };
        let ranges = self.wrapped_lines(width);
        let lines = lines
            .into_iter()
            .zip(ranges.into_iter().skip(self.vertical_offset))
            .map(|(line, range)| {
                let characters: Vec<_> = line.chars().collect();
                let start = selection
                    .start
                    .saturating_sub(range.start)
                    .min(characters.len());
                let end = selection
                    .end
                    .saturating_sub(range.start)
                    .min(characters.len());
                Line::from(vec![
                    Span::styled(characters[..start].iter().collect::<String>(), style),
                    Span::styled(characters[start..end].iter().collect::<String>(), selected),
                    Span::styled(characters[end..].iter().collect::<String>(), style),
                ])
            })
            .collect();
        (lines, cursor)
    }
}

fn cursor_position(lines: &[Range<usize>], cursor: usize, characters: &[char]) -> (usize, usize) {
    let row = lines
        .iter()
        .rposition(|line| line.start <= cursor)
        .unwrap_or(0);
    let column = input_width(&characters[lines[row].start..cursor]);
    (row, column)
}

fn input_width(characters: &[char]) -> usize {
    characters
        .iter()
        .map(|&character| {
            if character.is_whitespace() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .width()
}

// Bubbles textarea wraps whole words and reserves a trailing cursor cell.
// Keep source ranges so navigation and selections use the same wrap boundaries.
// Adapted from Bubbles v2.2.1; see assets/BUBBLES-LICENSE.
fn wrap_line(
    characters: &[char],
    range: Range<usize>,
    width: usize,
    lines: &mut Vec<Range<usize>>,
) {
    let mut current = range.start..range.start;
    let mut word = range.start;
    for index in range.clone() {
        let character = characters[index];
        let word_width = input_width(&characters[word..=index]);
        if character.is_whitespace() {
            if input_width(&characters[current.clone()]) + word_width > width {
                lines.push(current);
                current = word..word;
            }
            current.end = index + 1;
            word = index + 1;
        } else if word_width + character.width().unwrap_or(0) > width {
            if !current.is_empty() {
                lines.push(current);
                current = word..word;
            }
            current.end = index + 1;
            word = index + 1;
        }
    }
    if input_width(&characters[current.clone()]) + input_width(&characters[word..range.end])
        >= width
    {
        lines.push(current);
        current = word..word;
    }
    current.end = range.end;
    lines.push(current);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL)
    }

    #[test]
    fn multiline_kill_and_yank_restore_deleted_newlines() {
        let mut input = Input::new("first\n第二行", true);
        input.key(ctrl('a'), 40, 5);
        input.key(ctrl('u'), 40, 5);
        assert_eq!(input.value(), "first第二行");
        assert_eq!(input.killed, "\n");
        input.key(ctrl('y'), 40, 5);
        assert_eq!(input.value(), "first\n第二行");
        input.key(ctrl('k'), 40, 5);
        assert_eq!(input.killed, "第二行");
        input.key(ctrl('y'), 40, 5);
        assert_eq!(input.value(), "first\n第二行");
    }

    #[test]
    fn unicode_selection_replacement_and_copy_do_not_split_bytes() {
        let mut input = Input::new("你好 world", true);
        input.key(ctrl('a'), 40, 5);
        input.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), 40, 5);
        input.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), 40, 5);
        assert_eq!(
            input.key(
                KeyEvent::new(
                    KeyCode::Char('C'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                40,
                5
            ),
            Effect::Copy("你好".into())
        );
        input.insert("再见");
        assert_eq!(input.value(), "再见 world");
    }

    #[test]
    fn vertical_navigation_preserves_display_column_across_short_and_wide_lines() {
        let mut input = Input::new("abcdef\n短\nabcdef", true);
        input.key(ctrl('p'), 40, 5);
        assert_eq!(input.cursor, 8);
        input.key(ctrl('p'), 40, 5);
        assert_eq!(input.cursor, 6);
        input.key(ctrl('n'), 40, 5);
        input.key(ctrl('n'), 40, 5);
        assert_eq!(input.cursor, input.characters.len());
    }

    #[test]
    fn pasting_filters_control_sequences_and_single_line_newlines() {
        let mut input = Input::new("", false);
        input.insert("a\nb\t\x1bc\0");
        assert_eq!(input.value(), "a b c");
        input.password = true;
        let (lines, _) = input.view(20, 1);
        assert_eq!(lines, ["*****"]);
    }

    #[test]
    fn wrapped_multiline_input_scrolls_to_the_cursor_after_resize() {
        let mut input = Input::new("一二三四五六", true);
        let (lines, cursor) = input.view(4, 2);
        assert_eq!(lines, ["五六", ""]);
        assert_eq!(cursor, (0, 1));
        input.key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL), 4, 2);
        let (lines, cursor) = input.view(4, 2);
        assert_eq!(lines, ["一二", "三四"]);
        assert_eq!(cursor, (0, 0));
    }
}
