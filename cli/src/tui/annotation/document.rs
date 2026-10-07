use super::Annotation;
use super::LineRange;
use super::patch::Patch;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Presentation {
    #[default]
    Diff,
    File,
}

#[derive(Clone, Debug)]
pub struct File {
    pub patch: Patch,
    pub content: Option<Result<Vec<String>, String>>,
}

impl File {
    pub fn new(patch: Patch) -> Self {
        Self {
            patch,
            content: None,
        }
    }

    pub fn set_content(&mut self, result: Result<String, String>) {
        self.content = Some(result.map(|text| {
            let text = text.replace('\r', "");
            text.strip_suffix('\n')
                .unwrap_or(&text)
                .split('\n')
                .map(str::to_owned)
                .collect()
        }));
    }

    pub fn source(&self, presentation: Presentation) -> Source<'_> {
        Source {
            file: self,
            presentation,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub file: &'a File,
    pub presentation: Presentation,
}

impl Source<'_> {
    pub fn len(&self) -> usize {
        match self.presentation {
            Presentation::Diff => self.file.patch.lines.len(),
            Presentation::File => self
                .file
                .content
                .as_ref()
                .and_then(|content| content.as_ref().ok())
                .map_or(0, Vec::len),
        }
    }

    pub fn commentable(&self, index: usize) -> bool {
        index < self.len()
            && (self.presentation == Presentation::File
                || self.file.patch.lines[index].commentable())
    }

    pub fn location(&self, start: usize, end: usize) -> (LineRange, LineRange, String) {
        if end < start || end >= self.len() {
            return (LineRange::default(), LineRange::default(), String::new());
        }
        let (mut old, mut new) = (LineRange::default(), LineRange::default());
        let mut snippet = Vec::new();
        match self.presentation {
            Presentation::Diff => {
                for line in &self.file.patch.lines[start..=end] {
                    if line.commentable() {
                        old.extend(line.old);
                        new.extend(line.new);
                        snippet.push(line.raw.clone());
                    }
                }
            }
            Presentation::File => {
                let range = LineRange {
                    start: start + 1,
                    end: end + 1,
                };
                if self.file.patch.new_path.is_empty() {
                    old = range;
                } else {
                    new = range;
                }
                if let Some(Ok(lines)) = &self.file.content {
                    snippet.extend(lines[start..=end].iter().map(|line| format!(" {line}")));
                }
            }
        }
        (old, new, snippet.join("\n"))
    }

    pub fn contains(&self, index: usize, annotation: &Annotation) -> bool {
        if index >= self.len() {
            return false;
        }
        match self.presentation {
            Presentation::Diff => {
                let line = &self.file.patch.lines[index];
                annotation.old.contains(line.old) || annotation.new.contains(line.new)
            }
            Presentation::File => self.annotation_lines(annotation).contains(index + 1),
        }
    }

    pub fn anchor(&self, annotation: &Annotation) -> Option<usize> {
        match self.presentation {
            Presentation::File => {
                let end = self.annotation_lines(annotation).end;
                (end > 0 && end <= self.len()).then(|| end - 1)
            }
            Presentation::Diff => self.file.patch.lines.iter().position(|line| {
                if annotation.new.end > 0 {
                    line.new == annotation.new.end
                } else {
                    annotation.old.end > 0 && line.old == annotation.old.end
                }
            }),
        }
    }

    fn annotation_lines(&self, annotation: &Annotation) -> LineRange {
        if self.file.patch.new_path.is_empty() {
            annotation.old
        } else {
            annotation.new
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::annotation::patch;

    #[test]
    fn comments_follow_old_and_new_coordinates_in_diff_and_deleted_full_file() {
        let patch = patch::parse(concat!(
            "diff --git a/a b/a\n--- a/a\n+++ /dev/null\n",
            "@@ -2,2 +1,0 @@\n-old one\n-old two"
        ));
        let mut file = File::new(patch[0].clone());
        let source = file.source(Presentation::Diff);
        assert!(!source.commentable(0));
        let (old, new, snippet) = source.location(0, 2);
        let comment = Annotation {
            old,
            new,
            snippet,
            ..Annotation::default()
        };
        assert_eq!(comment.old, LineRange { start: 2, end: 3 });
        assert_eq!(comment.new, LineRange::default());
        assert_eq!(source.anchor(&comment), Some(2));
        assert!(source.contains(1, &comment));
        file.set_content(Ok("first\nold one\nold two\n".into()));
        let source = file.source(Presentation::File);
        assert_eq!(source.len(), 3);
        assert_eq!(source.anchor(&comment), Some(2));
        assert_eq!(
            source.location(1, 2),
            (
                LineRange { start: 2, end: 3 },
                LineRange::default(),
                " old one\n old two".into()
            )
        );
    }
}
