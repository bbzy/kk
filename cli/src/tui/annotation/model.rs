use super::Annotation;
use super::Store;
use super::document::File;
use super::document::Presentation;
use super::document::Source;
use super::patch;
use crate::tui::backend;
use crate::tui::command::Request;
use crate::tui::input::Input;
use crate::tui::picker::Item;

mod actions;
#[cfg(test)]
mod tests;
mod view;
pub use view::Hit;

#[derive(Clone, Debug)]
pub enum Read {
    Patch {
        revision: String,
        request: u64,
    },
    Description {
        revision: String,
        request: u64,
    },
    File {
        revision: String,
        path: String,
        request: u64,
    },
    Targets {
        revision: String,
        request: u64,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum Pick {
    File,
    Comment,
    Revision,
}

#[derive(Clone, Debug)]
pub enum Effect {
    Read(Read, Request),
    Picker(Pick, Vec<Item>),
    Copy {
        version: u64,
        count: usize,
        text: String,
    },
    Flash(String),
    Close,
}

#[derive(Clone, Debug)]
pub struct PendingRevision {
    pub revision: String,
    pub request: u64,
    description: String,
}

#[derive(Clone, Debug)]
pub struct Document {
    pub revision: String,
    pub description: String,
    pub files: Vec<File>,
    pub file: usize,
    pub presentation: Presentation,
    pub pending: Option<PendingRevision>,
    pub loaded_request: u64,
    pub targets_request: u64,
    pub initial_loading: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Review {
    pub id: u64,
    pub document: Document,
    pub store: Store,
    pub copied_version: u64,
    pub confirmation: Option<bool>,
    pub cursor: usize,
    pub anchor: Option<usize>,
    pub scroll: usize,
    pub horizontal: usize,
    pub wrap: bool,
    pub editor: Option<Input>,
    pub focused: Option<u64>,
    pub viewport: ratatui::layout::Rect,
    pub ensure_visible: bool,
    pub source_version: u64,
    next_request: u64,
    cache: Option<view::Cache>,
    highlighter: super::highlight::Highlighter,
}

impl Review {
    pub fn new(id: u64, revision: String) -> Self {
        Self {
            id,
            document: Document {
                revision,
                description: String::new(),
                files: Vec::new(),
                file: 0,
                presentation: Presentation::Diff,
                pending: None,
                loaded_request: 0,
                targets_request: 0,
                initial_loading: true,
                error: None,
            },
            store: Store::default(),
            copied_version: 0,
            confirmation: None,
            cursor: 0,
            anchor: None,
            scroll: 0,
            horizontal: 0,
            wrap: false,
            editor: None,
            focused: None,
            viewport: ratatui::layout::Rect::default(),
            ensure_visible: true,
            source_version: 0,
            next_request: 0,
            cache: None,
            highlighter: super::highlight::Highlighter::default(),
        }
    }

    pub fn scope(&self) -> &'static str {
        if self.confirmation.is_some() {
            "annotation.confirmation"
        } else if self.editor.is_some() {
            "annotation.editor"
        } else {
            "annotation"
        }
    }

    pub fn current(&self) -> Option<&File> {
        self.document.files.get(self.document.file)
    }

    pub fn source(&self) -> Option<Source<'_>> {
        self.current()
            .map(|file| file.source(self.document.presentation))
    }

    pub fn selected_range(&self) -> (usize, usize) {
        let anchor = self.anchor.unwrap_or(self.cursor);
        (anchor.min(self.cursor), anchor.max(self.cursor))
    }

    pub fn load_revision(&mut self, revision: String) -> Vec<Effect> {
        if self.editor.is_some() && revision != self.document.revision {
            return vec![blocked()];
        }
        if !self.document.initial_loading && revision == self.document.revision {
            return Vec::new();
        }
        self.next_request = self.next_request.wrapping_add(1);
        let request = self.next_request;
        self.document.targets_request = 0;
        self.document.pending = Some(PendingRevision {
            revision: revision.clone(),
            request,
            description: "(description unavailable)".into(),
        });
        vec![
            Effect::Read(
                Read::Description {
                    revision: revision.clone(),
                    request,
                },
                backend::query(&revision, "description"),
            ),
            Effect::Read(
                Read::Patch {
                    revision: revision.clone(),
                    request,
                },
                Request::new(
                    "diff",
                    [
                        "-r",
                        &revision,
                        "--git",
                        "--color",
                        "never",
                        "--ignore-working-copy",
                    ],
                ),
            ),
        ]
    }

    pub fn complete(&mut self, read: Read, result: Result<String, String>) -> Vec<Effect> {
        match read {
            Read::Description { revision, request } => {
                let description = result
                    .map(|text| description(&text))
                    .unwrap_or_else(|_| "(description unavailable)".into());
                if let Some(pending) = &mut self.document.pending {
                    if pending.revision == revision && pending.request == request {
                        pending.description = description.clone();
                    }
                }
                if self.document.revision == revision && self.document.loaded_request == request {
                    self.document.description = description;
                }
            }
            Read::Patch { revision, request } => {
                if !self.document.pending.as_ref().is_some_and(|pending| {
                    pending.revision == revision && pending.request == request
                }) {
                    return Vec::new();
                }
                let pending = self.document.pending.take().unwrap();
                let initial = self.document.initial_loading;
                self.document.initial_loading = false;
                if !initial && self.editor.is_some() {
                    return vec![blocked()];
                }
                match result {
                    Ok(text) => {
                        self.document.revision = revision;
                        self.document.description = pending.description;
                        self.document.loaded_request = request;
                        self.document.error = None;
                        self.document.files =
                            patch::parse(&text).into_iter().map(File::new).collect();
                        self.document.file = 0;
                        self.reset_position();
                        if self.focused.is_some() {
                            return self.jump_to_comment();
                        }
                        return self.load_file();
                    }
                    Err(error) if initial => {
                        self.document.error = Some(error);
                        self.document.files.clear();
                    }
                    Err(error) => {
                        self.focused = None;
                        return vec![Effect::Flash(error)];
                    }
                }
            }
            Read::File {
                revision,
                path,
                request,
            } => {
                if self.document.revision != revision || self.document.loaded_request != request {
                    return Vec::new();
                }
                if let Some(file) = self
                    .document
                    .files
                    .iter_mut()
                    .find(|file| file.patch.path() == path)
                {
                    file.set_content(result);
                    self.source_version = self.source_version.wrapping_add(1);
                    self.ensure_visible = true;
                    if self
                        .focused
                        .and_then(|id| self.store.get(id))
                        .is_some_and(|item| item.file == path)
                        && self.document.presentation == Presentation::File
                    {
                        return self.jump_to_comment();
                    }
                }
            }
            Read::Targets { revision, request } => {
                if self.document.revision != revision || self.document.targets_request != request {
                    return Vec::new();
                }
                self.document.targets_request = 0;
                let text = match result {
                    Ok(text) => text,
                    Err(error) => return vec![Effect::Flash(error)],
                };
                let items: Vec<_> = text
                    .lines()
                    .filter_map(|line| {
                        let (revision, label) = line.split_once('\t').unwrap_or((line, ""));
                        let revision = revision.trim();
                        if revision.is_empty() || revision.chars().all(|value| value == 'z') {
                            return None;
                        }
                        Some(Item {
                            name: format!("{revision} · {}", description(label)),
                            value: revision.into(),
                            kind: "revision",
                            ..Item::default()
                        })
                    })
                    .collect();
                if items.len() == 1 {
                    self.focused = None;
                    return self.load_revision(items[0].value.clone());
                }
                if !items.is_empty() {
                    return vec![Effect::Picker(Pick::Revision, items)];
                }
            }
        }
        Vec::new()
    }

    fn load_file(&self) -> Vec<Effect> {
        if self.document.presentation != Presentation::File {
            return Vec::new();
        }
        let Some(file) = self.current().filter(|file| file.content.is_none()) else {
            return Vec::new();
        };
        let revision = if file.patch.new_path.is_empty() {
            format!("{}-", self.document.revision)
        } else {
            self.document.revision.clone()
        };
        vec![Effect::Read(
            Read::File {
                revision: self.document.revision.clone(),
                path: file.patch.path().into(),
                request: self.document.loaded_request,
            },
            backend::file_show(&revision, file.patch.path()),
        )]
    }

    fn reset_position(&mut self) {
        self.source_version = self.source_version.wrapping_add(1);
        self.cursor = 0;
        self.anchor = None;
        self.scroll = 0;
        self.horizontal = 0;
        self.editor = None;
        if let Some(source) = self.source() {
            self.cursor = (0..source.len())
                .find(|&index| source.commentable(index))
                .unwrap_or(0);
        }
        self.ensure_visible = true;
    }

    pub fn contains(&self, annotation: &Annotation) -> bool {
        annotation.revision == self.document.revision
            && self
                .current()
                .is_some_and(|file| file.patch.path() == annotation.file)
            && self
                .source()
                .is_some_and(|source| source.contains(self.cursor, annotation))
    }

    fn at_cursor(&self) -> Vec<&Annotation> {
        if let Some(item) = self
            .focused
            .and_then(|id| self.store.get(id))
            .filter(|item| self.contains(item))
        {
            return vec![item];
        }
        self.store
            .items
            .iter()
            .filter(|item| self.contains(item))
            .collect()
    }

    pub fn pick(&mut self, purpose: Pick, value: String) -> Vec<Effect> {
        match purpose {
            Pick::File => {
                if let Some(index) = self
                    .document
                    .files
                    .iter()
                    .position(|file| file.patch.path() == value)
                {
                    self.document.file = index;
                    self.focused = None;
                    self.reset_position();
                    return self.load_file();
                }
            }
            Pick::Revision => {
                self.focused = None;
                return self.load_revision(value);
            }
            Pick::Comment => {
                let Some(item) = value
                    .parse()
                    .ok()
                    .and_then(|id| self.store.get(id))
                    .cloned()
                else {
                    return vec![Effect::Flash("Annotation not found".into())];
                };
                if self.editor.is_some() && item.revision != self.document.revision {
                    return vec![blocked()];
                }
                self.document.presentation = Presentation::Diff;
                self.focused = Some(item.id);
                if self.document.revision == item.revision {
                    return self.jump_to_comment();
                }
                return self.load_revision(item.revision);
            }
        }
        Vec::new()
    }

    fn jump_to_comment(&mut self) -> Vec<Effect> {
        let Some(item) = self.focused.and_then(|id| self.store.get(id)).cloned() else {
            self.focused = None;
            return Vec::new();
        };
        let Some(index) = self
            .document
            .files
            .iter()
            .position(|file| file.patch.path() == item.file)
        else {
            self.focused = None;
            return vec![Effect::Flash("Annotation file is unavailable".into())];
        };
        self.document.file = index;
        let mut anchor = self.source().and_then(|source| source.anchor(&item));
        if anchor.is_none() && self.document.presentation == Presentation::Diff {
            self.document.presentation = Presentation::File;
            self.reset_position();
            let effects = self.load_file();
            if !effects.is_empty() {
                return effects;
            }
            anchor = self.source().and_then(|source| source.anchor(&item));
        }
        if let Some(anchor) = anchor {
            self.cursor = anchor;
            self.anchor = None;
            self.horizontal = 0;
            self.ensure_visible = true;
            self.source_version = self.source_version.wrapping_add(1);
        } else {
            self.focused = None;
            return vec![Effect::Flash("Annotation location is unavailable".into())];
        }
        Vec::new()
    }
}

fn description(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(no description set)")
        .into()
}

fn blocked() -> Effect {
    Effect::Flash("Finish editing the comment before navigating revisions".into())
}
