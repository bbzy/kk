use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;

use super::backend;
use super::fuzzy;
use super::operations::Revision;
use super::render::Display;
use super::theme::Theme;

#[derive(Clone, Debug)]
pub struct Files {
    pub id: u64,
    pub revision: Revision,
    pub original_revset: String,
    pub live: bool,
    pub query: String,
    paths: Vec<String>,
    display_paths: Vec<String>,
    matches: Vec<fuzzy::Match>,
    cursor: usize,
    deadline: Option<Instant>,
}

impl Files {
    pub fn new(id: u64, revision: Revision, original_revset: String) -> Self {
        Self {
            id,
            revision,
            original_revset,
            live: false,
            query: String::new(),
            paths: Vec::new(),
            display_paths: Vec::new(),
            matches: Vec::new(),
            cursor: 0,
            deadline: None,
        }
    }

    pub fn load(&mut self, text: &str, root: &Path, directory: &Path, query: &str) {
        let mut seen = HashSet::new();
        self.paths.clear();
        for line in text.lines().filter(|line| !line.is_empty()) {
            for (index, _) in line.match_indices('/') {
                let entry = &line[..index + 1];
                if seen.insert(entry.to_owned()) {
                    self.paths.push(entry.to_owned());
                }
            }
            if seen.insert(line.to_owned()) {
                self.paths.push(line.to_owned());
            }
        }
        self.display_paths = self
            .paths
            .iter()
            .map(|path| {
                let mut display = jj_lib::file_util::relative_path(directory, &root.join(path))
                    .to_string_lossy()
                    .into_owned();
                if path.ends_with('/') && !display.ends_with('/') {
                    display.push('/');
                }
                display
            })
            .collect();
        self.search(query);
    }

    pub fn search(&mut self, query: &str) {
        self.query = query.to_owned();
        self.matches = fuzzy::search(query, &self.display_paths);
        self.cursor = 0;
        self.deadline = self
            .live
            .then(|| Instant::now() + Duration::from_millis(250));
    }

    pub fn move_cursor(&mut self, delta: isize) {
        if !self.matches.is_empty() {
            self.cursor =
                (self.cursor as isize + delta).rem_euclid(self.matches.len() as isize) as usize;
        }
    }

    pub fn selected(&self) -> Option<&str> {
        self.matches
            .get(self.cursor)
            .map(|item| self.paths[item.index].as_str())
    }

    pub fn revset(&self) -> String {
        self.selected().map_or_else(
            || self.original_revset.clone(),
            |path| format!("files({})", backend::file_pattern(path)),
        )
    }

    pub fn toggle(&mut self) {
        self.live = !self.live;
        self.deadline = None;
    }

    pub fn ready(&mut self, now: Instant) -> bool {
        if self.live && self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
            return true;
        }
        false
    }

    pub fn render<M: Clone>(&self, display: &mut Display<M>, area: Rect, theme: &Theme) {
        if self.matches.is_empty() || area.height == 0 {
            return;
        }
        let count = self
            .matches
            .len()
            .min(usize::from(area.height / 2).saturating_sub(1));
        let mut lines = vec![Line::styled(
            format!(
                "  {} of {} paths present at revision {} ",
                self.matches.len(),
                self.paths.len(),
                self.revision.change
            ),
            theme.style("status", "", "title", false),
        )];
        for (index, item) in self.matches.iter().take(count).enumerate().rev() {
            let selected = index == self.cursor;
            let plain = if selected {
                theme.blended("", "", "", true)
            } else {
                theme.style("status", "", "dimmed", false)
            };
            let matched = theme.style(
                "status",
                "",
                if selected { "title" } else { "shortcut" },
                false,
            );
            let mut spans = vec![Span::styled(
                if selected { "◆ " } else { "  " },
                theme.style("status", "", "title", false),
            )];
            spans.extend(self.display_paths[item.index].char_indices().map(
                |(index, character)| {
                    Span::styled(
                        character.to_string(),
                        if item.offsets.contains(&index) {
                            matched
                        } else {
                            plain
                        },
                    )
                },
            ));
            lines.push(Line::from(spans));
        }
        let frame = Rect::new(
            area.x,
            area.bottom() - lines.len() as u16,
            area.width,
            lines.len() as u16,
        );
        display.fill(frame, " ", theme.style("status", "", "text", false), 50);
        display.text(frame, Text::from(lines), 50, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_are_deduplicated_and_preview_cancellation_restores_revset() {
        let mut files = Files::new(
            1,
            Revision {
                change: "abc".into(),
                commit: "def".into(),
            },
            "all()".into(),
        );
        files.load(
            "src/a.rs\nsrc/b.rs\nname with space.txt\n",
            Path::new("/repo"),
            Path::new("/repo/src"),
            "",
        );
        assert_eq!(
            files.paths,
            ["src/", "src/a.rs", "src/b.rs", "name with space.txt"]
        );
        assert_eq!(files.display_paths[1], "a.rs");
        files.search("space");
        assert_eq!(files.revset(), "files(file:\"name with space.txt\")");
        files.toggle();
        files.search("b.rs");
        assert!(!files.ready(Instant::now()));
        assert!(files.ready(Instant::now() + Duration::from_secs(1)));
        assert!(!files.ready(Instant::now() + Duration::from_secs(2)));
        files.search("missing");
        assert_eq!(files.revset(), "all()");
    }
}
