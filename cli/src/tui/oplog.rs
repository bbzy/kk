use ansi_to_tui::IntoText as _;
use ratatui::text::Line;

use super::layout::List;

#[derive(Clone, Debug)]
pub struct Row {
    pub id: String,
    pub lines: Vec<Line<'static>>,
}

#[derive(Clone, Debug, Default)]
pub struct OperationLog {
    pub rows: Vec<Row>,
    pub cursor: usize,
    pub list: List,
    pub loaded: bool,
    pub ensure_visible: bool,
    pub search: String,
}

impl OperationLog {
    pub fn load(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.rows = parse(bytes)?;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        self.loaded = true;
        self.ensure_visible = true;
        Ok(())
    }

    pub fn current(&self) -> Option<&Row> {
        self.rows.get(self.cursor)
    }

    pub fn navigate(&mut self, delta: isize, page: bool) {
        let delta = if page {
            let span = self
                .list
                .visible
                .last()
                .zip(self.list.visible.first())
                .map_or(1, |(last, first)| {
                    last.index.saturating_sub(first.index + 1).max(1)
                });
            delta.signum() * span as isize
        } else {
            delta
        };
        self.cursor = self
            .cursor
            .saturating_add_signed(delta)
            .min(self.rows.len().saturating_sub(1));
        self.ensure_visible = true;
    }

    pub fn find(&mut self, start: usize, backwards: bool) {
        let count = self.rows.len();
        if self.search.is_empty() || count == 0 {
            return;
        }
        for distance in 0..count {
            let index = if backwards {
                (start % count + count - distance) % count
            } else {
                (start % count + distance) % count
            };
            if self.rows[index]
                .lines
                .iter()
                .any(|line| line.to_string().to_lowercase().contains(&self.search))
            {
                self.cursor = index;
                self.ensure_visible = true;
                break;
            }
        }
    }
}

pub fn parse(bytes: &[u8]) -> Result<Vec<Row>, String> {
    let text = bytes.into_text().map_err(|error| error.to_string())?;
    let mut rows: Vec<Row> = Vec::new();
    for line in text.lines {
        // The reference recognizes the styled 12-digit operation id. Requiring
        // a graph prefix additionally prevents ids quoted in descriptions from
        // being mistaken for a new row when terminal styles are coalesced.
        let plain = line.to_string();
        let mut node = false;
        let mut id = None;
        for word in plain.split_whitespace() {
            if word.chars().all(|c| "@○◆│─╭╮╯╰├┤┬┴┼|*\\/".contains(c)) {
                node |= word.chars().any(|c| "@○◆*".contains(c));
            } else {
                if node
                    && word.len() == 12
                    && word
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                {
                    id = Some(word);
                }
                break;
            }
        }
        if let Some(id) = id {
            rows.push(Row {
                id: id.to_owned(),
                lines: vec![line],
            });
        } else if let Some(row) = rows.last_mut() {
            row.lines.push(line);
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_graph_keeps_description_ids_in_their_own_rows() {
        let bytes = "@  \x1b[35mabcdef012345\x1b[0m author\n│  restore abcdef012345\n○  \
                     012345abcdef author\n│  describe\n";
        let rows = parse(bytes.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "abcdef012345");
        assert_eq!(rows[0].lines.len(), 2);
        assert_eq!(rows[1].id, "012345abcdef");
    }
}
