use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ratatui::style::Modifier;
use ratatui::text::Span;

use super::history;

#[derive(Clone, Debug)]
struct Candidate {
    revision: super::operations::Revision,
    id: String,
    offset: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Jump {
    candidates: Vec<Candidate>,
    prefix: String,
}

impl Jump {
    pub fn new(rows: impl IntoIterator<Item = history::Revision>) -> Self {
        let mut jump = Self::default();
        for row in rows {
            let revision = super::operations::Revision {
                change: row.change_id.clone(),
                commit: row.commit_id.clone(),
            };
            if !row.commit_id.is_empty() {
                jump.candidates.push(Candidate {
                    revision: revision.clone(),
                    id: row.commit_id.clone(),
                    offset: 0,
                });
            }
            if !row.hidden
                && !row.commit_id.chars().all(|character| character == '0')
                && !row.change_id.is_empty()
            {
                jump.candidates.push(Candidate {
                    revision,
                    id: row.change_id,
                    offset: 0,
                });
            }
        }
        jump
    }

    pub fn first(&self) -> Option<super::operations::Revision> {
        self.candidates
            .first()
            .map(|candidate| candidate.revision.clone())
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<super::operations::Revision> {
        if key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL | KeyModifiers::SUPER)
        {
            return None;
        }
        let KeyCode::Char(character) = key.code else {
            return None;
        };
        let matches: Vec<_> = self
            .candidates
            .iter()
            .filter(|candidate| {
                candidate.id.as_bytes()[candidate.offset].eq_ignore_ascii_case(&(character as u8))
            })
            .cloned()
            .collect();
        if matches.is_empty() || !character.is_ascii() {
            return None;
        }
        if matches.len() == 1 {
            return Some(matches[0].revision.clone());
        }
        self.prefix
            .push(matches[0].id.as_bytes()[matches[0].offset] as char);
        self.candidates = matches;
        for candidate in &mut self.candidates {
            candidate.offset = (candidate.offset + 1).min(candidate.id.len() - 1);
        }
        None
    }

    pub fn spans(&self, span: Span<'static>, row: &history::Revision) -> Vec<Span<'static>> {
        let text = span.content.to_ascii_lowercase();
        if (text != row.change_id.to_ascii_lowercase()
            && text != row.commit_id.to_ascii_lowercase())
            || !text.starts_with(&self.prefix.to_ascii_lowercase())
            || text.is_empty()
        {
            return vec![span];
        }
        let index = self.prefix.len().min(text.len() - 1);
        let value = span.content.into_owned();
        vec![
            Span::styled(value[..index].to_owned(), span.style),
            Span::styled(
                value[index..index + 1].to_owned(),
                span.style.add_modifier(Modifier::REVERSED),
            ),
            Span::styled(value[index + 1..].to_owned(), span.style),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrowing_ignores_unknown_keys_and_keeps_commit_and_change_candidates() {
        let rows = history::parse_log(b"@ _PREFIX:qp_PREFIX:ab \x1b[35mqp\x1b[0m ab\n| description\no _PREFIX:qr_PREFIX:ac \x1b[35mqr\x1b[0m ac\n| description\n").unwrap();
        let mut jump = Jump::new(rows);
        assert!(
            jump.key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::empty()))
                .is_none()
        );
        assert!(
            jump.key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT))
                .is_none()
        );
        assert_eq!(jump.prefix, "q");
        assert!(
            jump.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
                .is_none()
        );
        assert_eq!(
            jump.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
                .unwrap()
                .commit,
            "ac"
        );
    }
}
