use std::collections::BTreeSet;
use std::path::Path;

use ansi_to_tui::IntoText as _;
use jj_lib::file_util;

use super::input::Input;
use super::layout::List;
use super::operations::Revision;

#[derive(Clone, Debug)]
pub struct File {
    pub status: char,
    pub path: String,
    pub display: String,
    pub selected: bool,
    pub conflict: bool,
}

impl File {
    pub fn role(&self) -> &'static str {
        match self.status {
            'A' => "added",
            'D' => "deleted",
            'R' => "renamed",
            'C' => "copied",
            _ => "modified",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Off,
    Editing,
    Applied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Split { parallel: bool },
    Restore,
    Absorb,
}

#[derive(Clone, Debug)]
pub struct Confirmation {
    pub action: Action,
    pub files: Vec<String>,
    pub selected: usize,
}

impl Confirmation {
    pub fn message(&self) -> &'static str {
        match self.action {
            Action::Split { .. } => "Are you sure you want to split the selected files?",
            Action::Restore => "Are you sure you want to restore the selected files?",
            Action::Absorb => "Are you sure you want to absorb changes from the selected files?",
        }
    }

    pub fn options(&self) -> &'static [&'static str] {
        match self.action {
            Action::Absorb => &["Yes", "No"],
            _ => &["Yes", "Interactive", "No"],
        }
    }

    pub fn hints(&self) -> (&'static str, &'static str) {
        match self.action {
            Action::Split { .. } => ("stays as is", "moves to the new revision"),
            Action::Restore => ("gets restored", "stays as is"),
            Action::Absorb => ("might get absorbed into parents", "stays as is"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opening {
    Snapshot,
    History,
    Files,
}

#[derive(Clone, Debug)]
pub struct Details {
    pub opening: Option<Opening>,
    pub refresh_after_snapshot: bool,
    pub revision: Revision,
    pub files: Vec<File>,
    pub visible: Vec<usize>,
    pub cursor: usize,
    pub filter: Filter,
    pub input: Input,
    pub confirmation: Option<Confirmation>,
    pub generation: u64,
    pub loaded: bool,
    pub list: List,
    pub ensure_visible: bool,
}

impl Details {
    pub fn new(revision: Revision) -> Self {
        Self {
            opening: None,
            refresh_after_snapshot: false,
            revision,
            files: Vec::new(),
            visible: Vec::new(),
            cursor: 0,
            filter: Filter::Off,
            input: Input::new("", false),
            confirmation: None,
            generation: 0,
            loaded: false,
            list: List::default(),
            ensure_visible: true,
        }
    }

    pub fn load(&mut self, bytes: &[u8], root: &Path, cwd: &Path) -> Result<(), String> {
        let preferred = self.current().map(|file| file.path.clone());
        let selected: BTreeSet<_> = self.selected(false).into_iter().collect();
        self.files = parse_summary(bytes, root, cwd)?;
        for file in &mut self.files {
            file.selected = selected.contains(&file.path);
        }
        self.loaded = true;
        self.opening = None;
        self.rebuild(preferred.as_deref());
        Ok(())
    }

    pub fn current(&self) -> Option<&File> {
        self.visible
            .get(self.cursor)
            .map(|&index| &self.files[index])
    }

    pub fn selected(&self, virtual_selection: bool) -> Vec<String> {
        let mut selected: Vec<_> = self
            .files
            .iter()
            .filter(|file| file.selected)
            .map(|file| file.path.clone())
            .collect();
        if virtual_selection && selected.is_empty() {
            if let Some(file) = self.current() {
                selected.push(file.path.clone());
            }
        }
        selected
    }

    pub fn navigate(&mut self, delta: isize) {
        self.cursor = self
            .cursor
            .saturating_add_signed(delta)
            .min(self.visible.len().saturating_sub(1));
        self.ensure_visible = true;
    }

    pub fn toggle(&mut self) {
        if let Some(&index) = self.visible.get(self.cursor) {
            self.files[index].selected = !self.files[index].selected;
        }
    }

    pub fn range_select(&mut self, from: usize, to: usize) {
        for &index in self
            .visible
            .iter()
            .take(from.max(to) + 1)
            .skip(from.min(to))
        {
            self.files[index].selected = !self.files[index].selected;
        }
    }

    pub fn invert(&mut self) {
        if !self.files.iter().any(|file| file.selected) {
            self.toggle();
        }
        for file in &mut self.files {
            file.selected = !file.selected;
        }
    }

    pub fn filter_changed(&mut self) {
        let preferred = self.current().map(|file| file.path.clone());
        self.rebuild(preferred.as_deref());
    }

    pub fn clear_filter(&mut self) {
        self.filter = Filter::Off;
        self.input = Input::new("", false);
        self.filter_changed();
    }

    pub fn confirm(&mut self, action: Action) {
        let files = self.selected(true);
        if !files.is_empty() {
            self.confirmation = Some(Confirmation {
                action,
                files,
                selected: 0,
            });
        }
    }

    fn rebuild(&mut self, preferred: Option<&str>) {
        self.list.start_line = 0;
        self.ensure_visible = true;
        let query = self.input.value();
        let query = query.trim();
        self.visible = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, file)| {
                self.filter == Filter::Off || find_match(&file.display, query).is_some()
            })
            .map(|(index, _)| index)
            .collect();
        self.cursor = if let Some(path) = preferred {
            self.visible
                .iter()
                .position(|&index| self.files[index].path == path)
                .unwrap_or(0)
        } else {
            self.cursor.min(self.visible.len().saturating_sub(1))
        };
    }
}

/// Return offsets in the original string, preserving UTF-8 boundaries when
/// case folding changes byte lengths (for example the Kelvin sign).
pub fn find_match(candidate: &str, query: &str) -> Option<(usize, usize)> {
    if query.is_empty() {
        return Some((0, 0));
    }
    let count = query.chars().count();
    let offsets: Vec<_> = candidate
        .char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(candidate.len()))
        .collect();
    offsets.windows(count + 1).find_map(|window| {
        let start = window[0];
        let end = window[count];
        let matches = candidate[start..end]
            .chars()
            .zip(query.chars())
            .all(|(a, b)| {
                a == b
                    || a.to_lowercase().eq(b.to_lowercase())
                    || a.to_uppercase().eq(b.to_uppercase())
            });
        matches.then_some((start, end))
    })
}

pub fn parse_summary(bytes: &[u8], root: &Path, cwd: &Path) -> Result<Vec<File>, String> {
    let text = bytes
        .into_text()
        .map_err(|error| error.to_string())?
        .to_string();
    let (flags, summary) = text
        .split_once('$')
        .ok_or("file summary is missing its delimiter")?;
    // Current kk emits semicolons; accept whitespace-delimited flags from older
    // templates as well. Missing flags cannot turn an incomplete reply into a panic.
    let conflicts: Vec<_> = flags
        .split(|c: char| c == ';' || c.is_whitespace())
        .filter(|flag| !flag.is_empty())
        .map(|flag| flag == "true")
        .collect();
    Ok(parse_files(summary, &conflicts, root, cwd))
}

pub fn parse_diff_summary(bytes: &[u8], root: &Path, cwd: &Path) -> Result<Vec<File>, String> {
    let text = bytes
        .into_text()
        .map_err(|error| error.to_string())?
        .to_string();
    let mut files = parse_files(&text, &[], root, cwd);
    let mut seen = std::collections::HashSet::new();
    files.retain(|file| seen.insert(file.path.clone()));
    Ok(files)
}

fn parse_files(summary: &str, conflicts: &[bool], root: &Path, cwd: &Path) -> Vec<File> {
    let mut files = Vec::new();
    for line in summary
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let (status, name) = line
            .split_once(char::is_whitespace)
            .filter(|(status, _)| status.chars().all(|c| "ACDMR?!".contains(c)))
            .map_or(('M', line), |(status, name)| {
                (status.chars().next().unwrap(), name.trim())
            });
        let rename = brace_rename(name).or_else(|| {
            name.split_once(" => ")
                .map(|(from, to)| (from.trim().to_owned(), to.trim().to_owned(), false))
        });
        let (path, display) = if let Some((from, to, braces)) = rename {
            let from_display = display_path(&from, root, cwd);
            let to_display = display_path(&to, root, cwd);
            let display = if braces {
                compact_rename(&from_display, &to_display)
            } else {
                format!("{from_display} => {to_display}")
            };
            (to, display)
        } else {
            (name.to_owned(), display_path(name, root, cwd))
        };
        files.push(File {
            status,
            path,
            display,
            selected: false,
            conflict: conflicts.get(files.len()).copied().unwrap_or(false),
        });
    }
    files
}

fn brace_rename(name: &str) -> Option<(String, String, bool)> {
    let open = name.rfind('{')?;
    let close = name[open..].find('}')? + open;
    let (from, to) = name[open + 1..close].split_once(" =>")?;
    let prefix = &name[..open];
    let suffix = &name[close + 1..];
    let clean = |middle: &str| {
        file_util::normalize_path(&Path::new(&format!("{prefix}{}{suffix}", middle.trim())))
            .to_string_lossy()
            .into_owned()
    };
    Some((clean(from), clean(to), true))
}

fn display_path(path: &str, root: &Path, cwd: &Path) -> String {
    let mut display = file_util::relative_path(cwd, &root.join(path))
        .to_string_lossy()
        .into_owned();
    if path.ends_with('/') && !display.ends_with('/') {
        display.push('/');
    }
    display
}

fn compact_rename(from: &str, to: &str) -> String {
    let a: Vec<_> = from.chars().collect();
    let b: Vec<_> = to.chars().collect();
    let prefix = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let string = |chars: &[char]| chars.iter().collect::<String>();
    format!(
        "{}{{{} => {}}}{}",
        string(&a[..prefix]),
        string(&a[prefix..a.len() - suffix]),
        string(&b[prefix..b.len() - suffix]),
        string(&a[a.len() - suffix..])
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_keeps_literal_paths_renames_conflicts_and_relative_display() {
        let files = parse_summary(
            b"false;true;false $\nA space name.txt\nR src/{old => new}/a.rs\nM src/[abc]*.rs\n",
            Path::new("/repo"),
            Path::new("/repo/src"),
        )
        .unwrap();
        assert_eq!(files[0].path, "space name.txt");
        assert_eq!(files[0].display, "../space name.txt");
        assert_eq!(files[1].path, "src/new/a.rs");
        assert_eq!(files[1].display, "{old => new}/a.rs");
        assert!(files[1].conflict);
        assert!(!files[2].conflict);
        assert_eq!(files[2].path, "src/[abc]*.rs");
        assert!(parse_summary(b"not a summary", Path::new("/repo"), Path::new("/repo")).is_err());
    }

    #[test]
    fn filtering_preserves_hidden_checks_and_refresh_preserves_cursor() {
        let mut details = Details::new(Revision {
            change: "a".into(),
            commit: "1".into(),
        });
        let root = Path::new("/repo");
        let summary = "false false false $\nM one.rs\nM 你好K.rs\nA three.rs\n";
        details.load(summary.as_bytes(), root, root).unwrap();
        details.toggle();
        details.navigate(1);
        details.filter = Filter::Editing;
        details.input.insert("你好k");
        details.filter_changed();
        assert_eq!(details.current().unwrap().path, "你好K.rs");
        assert_eq!(details.selected(true), ["one.rs"]);
        details.toggle();
        details.load(summary.as_bytes(), root, root).unwrap();
        assert_eq!(details.selected(false), ["one.rs", "你好K.rs"]);
        details.clear_filter();
        assert_eq!(details.cursor, 1);
        details.invert();
        assert_eq!(details.selected(false), ["three.rs"]);
    }
}
