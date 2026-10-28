use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Metadata,
    Hunk,
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug)]
pub struct Line {
    pub kind: Kind,
    pub raw: String,
    pub content: String,
    pub old: usize,
    pub new: usize,
    pub paired: Option<String>,
}

impl Line {
    fn new(kind: Kind, raw: &str, old: usize, new: usize) -> Self {
        let content = if matches!(kind, Kind::Context | Kind::Added | Kind::Removed) {
            &raw[1..]
        } else {
            raw
        };
        Self {
            kind,
            raw: raw.into(),
            content: content.into(),
            old,
            new,
            paired: None,
        }
    }

    pub fn commentable(&self) -> bool {
        matches!(self.kind, Kind::Context | Kind::Added | Kind::Removed)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Patch {
    pub old_path: String,
    pub new_path: String,
    pub lines: Vec<Line>,
}

impl Patch {
    pub fn path(&self) -> &str {
        if self.new_path.is_empty() {
            &self.old_path
        } else {
            &self.new_path
        }
    }
}

pub fn parse(content: &str) -> Vec<Patch> {
    let mut files: Vec<Patch> = Vec::new();
    let (mut old, mut new) = (0, 0);
    let mut in_hunk = false;
    for raw in content.replace('\r', "").split('\n') {
        if let Some(header) = raw.strip_prefix("diff --git ") {
            let (old_path, new_path) = paths(header);
            files.push(Patch {
                old_path,
                new_path,
                lines: Vec::new(),
            });
            in_hunk = false;
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if !in_hunk {
            let mut path = false;
            for (marker, prefix, target) in [
                ("--- ", "a/", &mut file.old_path),
                ("+++ ", "b/", &mut file.new_path),
            ] {
                if let Some(value) = raw.strip_prefix(marker) {
                    *target = marker_path(value, prefix);
                    path = true;
                }
            }
            if path {
                continue;
            }
            if raw.starts_with("new file mode ") {
                file.old_path.clear();
            }
            if raw.starts_with("deleted file mode ") {
                file.new_path.clear();
            }
            if let Some(value) = raw.strip_prefix("rename from ") {
                file.old_path = marker_path(value, "");
                continue;
            }
            if let Some(value) = raw.strip_prefix("rename to ") {
                file.new_path = marker_path(value, "");
                continue;
            }
        }
        if let Some((a, b)) = hunk(raw) {
            old = a;
            new = b;
            in_hunk = true;
            file.lines.push(Line::new(Kind::Hunk, raw, 0, 0));
            continue;
        }
        if in_hunk && !raw.is_empty() {
            let line = match raw.as_bytes()[0] {
                b' ' => {
                    let line = Line::new(Kind::Context, raw, old, new);
                    old += 1;
                    new += 1;
                    line
                }
                b'-' => {
                    let line = Line::new(Kind::Removed, raw, old, 0);
                    old += 1;
                    line
                }
                b'+' => {
                    let line = Line::new(Kind::Added, raw, 0, new);
                    new += 1;
                    line
                }
                _ => {
                    if raw != "\\ No newline at end of file" {
                        in_hunk = false;
                    }
                    Line::new(Kind::Metadata, raw, 0, 0)
                }
            };
            file.lines.push(line);
        } else if !raw.is_empty() && !raw.starts_with("index ") {
            file.lines.push(Line::new(Kind::Metadata, raw, 0, 0));
        }
    }
    let word_character = regex::Regex::new(r"[\pL\p{Nd}]").unwrap();
    for file in &mut files {
        if !file.old_path.is_empty() && !file.new_path.is_empty() && file.old_path != file.new_path
        {
            let summary = format!("{} -> {}", file.old_path, file.new_path);
            file.lines
                .insert(0, Line::new(Kind::Metadata, &summary, 0, 0));
        }
        pair_lines(&mut file.lines, &word_character);
    }
    let mut seen = HashSet::new();
    files.retain(|file| !file.path().is_empty() && seen.insert(file.path().to_owned()));
    files
}

fn paths(header: &str) -> (String, String) {
    if header.starts_with('"') {
        if let Some((old, rest)) = quoted_path(header) {
            let rest = rest.trim_start();
            let new = if rest.starts_with('"') {
                quoted_path(rest).map(|(value, _)| value)
            } else {
                Some(rest.to_owned())
            };
            if let Some(new) = new {
                return (
                    old.strip_prefix("a/").unwrap_or(&old).into(),
                    new.strip_prefix("b/").unwrap_or(&new).into(),
                );
            }
        }
    }
    let fields: Vec<_> = header.split_whitespace().collect();
    if fields.len() == 2 {
        return (
            fields[0].strip_prefix("a/").unwrap_or(fields[0]).into(),
            fields[1].strip_prefix("b/").unwrap_or(fields[1]).into(),
        );
    }
    let value = header.strip_prefix("a/").unwrap_or(header);
    for (offset, _) in value.match_indices(" b/") {
        let (old, new) = (&value[..offset], &value[offset + 3..]);
        if old == new {
            return (old.into(), new.into());
        }
    }
    (String::new(), String::new())
}

fn marker_path(value: &str, prefix: &str) -> String {
    let value = value.strip_suffix('\t').unwrap_or(value);
    if value == "/dev/null" {
        return String::new();
    }
    let value = quoted_path(value).map_or_else(|| value.to_owned(), |(path, _)| path);
    value.strip_prefix(prefix).unwrap_or(&value).to_owned()
}

fn quoted_path(value: &str) -> Option<(String, &str)> {
    let bytes = value.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut output = Vec::new();
    let mut index = 1;
    while let Some(&byte) = bytes.get(index) {
        index += 1;
        match byte {
            b'"' => return Some((String::from_utf8(output).ok()?, &value[index..])),
            b'\\' => {
                let &escaped = bytes.get(index)?;
                index += 1;
                let decoded = match escaped {
                    b'a' => 7,
                    b'b' => 8,
                    b'f' => 12,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 11,
                    b'0'..=b'7' => {
                        let mut number = u16::from(escaped - b'0');
                        for _ in 0..2 {
                            let Some(&next @ b'0'..=b'7') = bytes.get(index) else {
                                break;
                            };
                            number = number * 8 + u16::from(next - b'0');
                            index += 1;
                        }
                        u8::try_from(number).ok()?
                    }
                    _ => escaped,
                };
                output.push(decoded);
            }
            _ => output.push(byte),
        }
    }
    None
}

fn hunk(line: &str) -> Option<(usize, usize)> {
    if !line.starts_with("@@") {
        return None;
    }
    let mut fields = line.split_whitespace().skip(1);
    let mut start = |prefix| {
        fields
            .next()?
            .strip_prefix(prefix)?
            .split(',')
            .next()?
            .parse::<usize>()
            .ok()
    };
    Some((start('-')?, start('+')?))
}

fn pair_lines(lines: &mut [Line], word_character: &regex::Regex) {
    let mut cursor = 0;
    while cursor < lines.len() {
        if lines[cursor].kind != Kind::Removed {
            cursor += 1;
            continue;
        }
        let removed = cursor;
        while cursor < lines.len() && lines[cursor].kind == Kind::Removed {
            cursor += 1;
        }
        let added = cursor;
        while cursor < lines.len() && lines[cursor].kind == Kind::Added {
            cursor += 1;
        }
        if added - removed > 128 || cursor - added > 128 {
            continue;
        }
        let words: Vec<HashSet<_>> = lines[removed..cursor]
            .iter()
            .map(|line| {
                line.content
                    .split_whitespace()
                    .filter(|word| word_character.is_match(word))
                    .collect()
            })
            .collect();
        let scores: Vec<Vec<_>> = (removed..added)
            .map(|a| {
                (added..cursor)
                    .map(|b| words[a - removed].intersection(&words[b - removed]).count())
                    .collect()
            })
            .collect();
        let best = |scores: Vec<usize>| {
            let maximum = scores.iter().copied().max()?;
            let mut matches = scores
                .iter()
                .enumerate()
                .filter(|(_, score)| **score == maximum && maximum > 0);
            let first = matches.next()?.0;
            matches.next().is_none().then_some(first)
        };
        let pairs: Vec<_> = scores
            .iter()
            .enumerate()
            .filter_map(|(a, row)| {
                let b = best(row.clone())?;
                (best(scores.iter().map(|row| row[b]).collect()) == Some(a))
                    .then_some((a + removed, b + added))
            })
            .collect();
        for (a, b) in pairs {
            lines[a].paired = Some(lines[b].content.clone());
            lines[b].paired = Some(lines[a].content.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_coordinates_pairing_and_noncontent_metadata_match_reference() {
        let files = parse(concat!(
            "diff --git a/a.go b/a.go\nindex a..b 100644\n--- a/a.go\n+++ b/a.go\n",
            "@@ -10,3 +10,4 @@\n same\n-old value\n+new value\n+extra\n tail"
        ));
        let lines = &files[0].lines;
        assert_eq!(files[0].path(), "a.go");
        assert_eq!(lines.len(), 6);
        assert_eq!((lines[1].old, lines[1].new), (10, 10));
        assert_eq!((lines[2].old, lines[2].new), (11, 0));
        assert_eq!((lines[5].old, lines[5].new), (12, 13));
        assert_eq!(lines[2].paired.as_deref(), Some("new value"));
        assert_eq!(lines[3].paired.as_deref(), Some("old value"));
    }

    #[test]
    fn space_and_quoted_paths_survive_deletion_rename_and_header_only_patches() {
        let files = parse(concat!(
            "diff --git a/foo b/image.png b/foo b/image.png\nnew file mode 100644\n",
            "diff --git a/old name b/new name\nrename from old name\nrename to new name\n",
            "diff --git \"a/tab\\tname\" \"b/tab\\tname\"\ndeleted file mode 100644\n--- \
             \"a/tab\\tname\"\n+++ /dev/null\n@@ -1 +0,0 @@\n-old"
        ));
        assert_eq!(
            files.iter().map(Patch::path).collect::<Vec<_>>(),
            ["foo b/image.png", "new name", "tab\tname"]
        );
        assert!(files[0].old_path.is_empty());
        assert_eq!(files[1].lines[0].content, "old name -> new name");
        assert!(files[2].new_path.is_empty());
        assert_eq!(files[2].lines.last().unwrap().old, 1);
    }

    #[test]
    fn changed_lines_pair_only_when_mutually_unambiguous() {
        let files = parse(concat!(
            "diff --git a/a b/a\n@@ -1,2 +1,2 @@\n",
            "-first one\n-second two\n+second two changed\n+first one changed"
        ));
        assert_eq!(
            files[0].lines[1].paired.as_deref(),
            Some("first one changed")
        );
        let files = parse(concat!(
            "diff --git a/a b/a\n@@ -1 +1,2 @@\n",
            "-common value\n+common left\n+common right"
        ));
        assert!(files[0].lines.iter().all(|line| line.paired.is_none()));
    }
}
