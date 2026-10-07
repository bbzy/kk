mod document;
mod highlight;
pub mod model;
mod patch;
mod syntax;

use std::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineRange {
    pub start: usize,
    pub end: usize,
}

impl LineRange {
    pub fn extend(&mut self, line: usize) {
        if line == 0 {
            return;
        }
        if self.start == 0 || line < self.start {
            self.start = line;
        }
        self.end = self.end.max(line);
    }

    pub fn contains(&self, line: usize) -> bool {
        self.start > 0 && self.start <= line && line <= self.end
    }
}

impl fmt::Display for LineRange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.end == 0 || self.start == self.end {
            write!(formatter, "{}", self.start)
        } else {
            write!(formatter, "{}-{}", self.start, self.end)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Annotation {
    pub id: u64,
    pub revision: String,
    pub file: String,
    pub old: LineRange,
    pub new: LineRange,
    pub snippet: String,
    pub comment: String,
}

#[derive(Clone, Debug, Default)]
pub struct Store {
    pub items: Vec<Annotation>,
    pub version: u64,
    next_id: u64,
}

impl Store {
    pub fn add(&mut self, mut annotation: Annotation) -> u64 {
        self.next_id += 1;
        annotation.id = self.next_id;
        self.items.push(annotation);
        self.version = self.version.wrapping_add(1);
        self.next_id
    }

    pub fn get(&self, id: u64) -> Option<&Annotation> {
        self.items.iter().find(|item| item.id == id)
    }

    pub fn edit(&mut self, id: u64, comment: String) -> bool {
        let Some(item) = self.items.iter_mut().find(|item| item.id == id) else {
            return false;
        };
        item.comment = comment;
        self.version = self.version.wrapping_add(1);
        true
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let Some(index) = self.items.iter().position(|item| item.id == id) else {
            return false;
        };
        self.items.remove(index);
        self.version = self.version.wrapping_add(1);
        true
    }

    pub fn clear(&mut self) -> usize {
        let count = self.items.len();
        if count > 0 {
            self.items.clear();
            self.version = self.version.wrapping_add(1);
        }
        count
    }

    pub fn for_file<'a>(
        &'a self,
        revision: &'a str,
        file: &'a str,
    ) -> impl Iterator<Item = &'a Annotation> {
        self.items
            .iter()
            .filter(move |item| item.revision == revision && item.file == file)
    }

    pub fn markdown(&self) -> String {
        self.items
            .iter()
            .map(|item| {
                let revision = if item.revision.is_empty() {
                    "unknown"
                } else {
                    &item.revision
                };
                let mut locations = Vec::new();
                if item.old != LineRange::default() {
                    locations.push(format!("old {}", item.old));
                }
                if item.new != LineRange::default() {
                    locations.push(format!("new {}", item.new));
                }
                if locations.is_empty() {
                    locations.push("line 0".into());
                }
                format!(
                    "### @{} (revision {revision}; {})\n\n```diff\n{}\n```\n\n{}",
                    item.file,
                    locations.join(", "),
                    item.snippet,
                    item.comment
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_comments_keep_stable_ids_revision_ownership_and_export_locations() {
        let mut store = Store::default();
        let id = store.add(Annotation {
            revision: "abc".into(),
            file: "main.rs".into(),
            old: LineRange { start: 2, end: 3 },
            new: LineRange { start: 2, end: 2 },
            snippet: "-old\n+new".into(),
            comment: "Check this".into(),
            ..Annotation::default()
        });
        let copy_version = store.version;
        assert_eq!(
            store.markdown(),
            concat!(
                "### @main.rs (revision abc; old 2-3, new 2)\n\n",
                "```diff\n-old\n+new\n```\n\nCheck this"
            )
        );
        assert_eq!(store.for_file("abc", "main.rs").count(), 1);
        assert_eq!(store.for_file("other", "main.rs").count(), 0);
        assert!(store.edit(id, "Updated".into()));
        assert_ne!(store.version, copy_version);
        assert_eq!(store.get(id).unwrap().comment, "Updated");
        assert!(store.remove(id));
        let next = store.add(Annotation::default());
        assert!(next > id);
        assert_eq!(store.clear(), 1);
        assert_eq!(store.clear(), 0);
    }
}
