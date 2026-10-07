use super::*;

impl Review {
    pub fn action(&mut self, name: &str) -> Option<Vec<Effect>> {
        if !name.starts_with("annotation.") && name != "ui.cancel" {
            return None;
        }
        if let Some(discard) = &mut self.confirmation {
            match name {
                "annotation.confirmation.prev" => *discard = false,
                "annotation.confirmation.next" => *discard = true,
                "annotation.confirmation.apply" if *discard => return Some(vec![Effect::Close]),
                "annotation.confirmation.apply"
                | "annotation.confirmation.cancel"
                | "ui.cancel" => self.confirmation = None,
                _ => {}
            }
            return Some(Vec::new());
        }
        let effects = match name {
            "ui.cancel" if self.editor.is_some() => {
                self.editor = None;
                self.anchor = None;
                Vec::new()
            }
            "ui.cancel" => {
                if self.store.items.is_empty() || self.copied_version == self.store.version {
                    vec![Effect::Close]
                } else {
                    self.confirmation = Some(false);
                    Vec::new()
                }
            }
            "annotation.editor.cancel" => {
                self.editor = None;
                self.anchor = None;
                Vec::new()
            }
            "annotation.editor.save" => {
                if let Some(editor) = self.editor.take() {
                    let comment = editor.value().trim().to_owned();
                    if !comment.is_empty() {
                        if let Some(id) = self.focused {
                            self.store.edit(id, comment);
                        } else if let Some(source) = self.source() {
                            let (start, end) = self.selected_range();
                            let (old, new, snippet) = source.location(start, end);
                            self.store.add(Annotation {
                                id: 0,
                                revision: self.document.revision.clone(),
                                file: source.file.patch.path().into(),
                                old,
                                new,
                                snippet,
                                comment,
                            });
                        }
                    }
                    self.anchor = None;
                    self.ensure_visible = true;
                }
                Vec::new()
            }
            "annotation.move_up"
            | "annotation.move_down"
            | "annotation.select_up"
            | "annotation.select_down"
            | "annotation.page_up"
            | "annotation.page_down"
            | "annotation.half_page_up"
            | "annotation.half_page_down" => {
                let amount = if name.contains("half_page") {
                    (self.viewport.height / 2).max(1)
                } else if name.contains("page") {
                    self.viewport.height.max(1)
                } else {
                    1
                };
                self.move_cursor(
                    if name.ends_with("up") {
                        -(amount as isize)
                    } else {
                        amount as isize
                    },
                    name.contains("select"),
                );
                Vec::new()
            }
            "annotation.move_top" | "annotation.move_bottom" => {
                if let Some(source) = self.source() {
                    let mut candidates =
                        (0..source.len()).filter(|&index| source.commentable(index));
                    if let Some(index) = if name.ends_with("bottom") {
                        candidates.next_back()
                    } else {
                        candidates.next()
                    } {
                        self.cursor = index;
                    }
                }
                self.anchor = None;
                self.reconcile_focus();
                self.ensure_visible = true;
                Vec::new()
            }
            "annotation.left" | "annotation.right" => {
                if !self.wrap {
                    self.horizontal = self
                        .horizontal
                        .saturating_add_signed(if name.ends_with("left") { -1 } else { 1 });
                }
                Vec::new()
            }
            "annotation.toggle_wrap" => {
                self.wrap = !self.wrap;
                self.horizontal = 0;
                self.ensure_visible = true;
                Vec::new()
            }
            "annotation.toggle_presentation" => {
                self.document.presentation = if self.document.presentation == Presentation::Diff {
                    Presentation::File
                } else {
                    Presentation::Diff
                };
                self.focused = None;
                self.reset_position();
                self.load_file()
            }
            "annotation.prev_file" | "annotation.next_file" => {
                let count = self.document.files.len();
                if count > 0 {
                    self.document.file = if name == "annotation.prev_file" {
                        (self.document.file + count - 1) % count
                    } else {
                        (self.document.file + 1) % count
                    };
                    self.focused = None;
                    self.reset_position();
                }
                self.load_file()
            }
            "annotation.target_picker" => {
                if self.document.initial_loading {
                    vec![Effect::Flash("File picker is still loading".into())]
                } else if self.document.files.is_empty() {
                    vec![Effect::Flash("No changed files found".into())]
                } else {
                    vec![Effect::Picker(
                        Pick::File,
                        self.document
                            .files
                            .iter()
                            .map(|file| Item::named(file.patch.path().into(), "file"))
                            .collect(),
                    )]
                }
            }
            "annotation.comment_picker" => {
                self.comment_picker(&self.store.items.iter().collect::<Vec<_>>())
            }
            "annotation.add" | "annotation.delete" => {
                let comments = self.at_cursor();
                if comments.len() > 1 {
                    self.comment_picker(&comments)
                } else {
                    let item = comments.first().map(|item| (*item).clone());
                    if name == "annotation.delete" {
                        if let Some(item) = item {
                            self.store.remove(item.id);
                            self.focused = None;
                            self.ensure_visible = true;
                        }
                    } else if let Some(item) = item {
                        self.focused = Some(item.id);
                        self.editor = Some(Input::new(&item.comment, true));
                        self.ensure_visible = true;
                    } else if self
                        .source()
                        .is_some_and(|source| source.commentable(self.cursor))
                    {
                        self.focused = None;
                        self.editor = Some(Input::new("", true));
                        self.ensure_visible = true;
                    }
                    Vec::new()
                }
            }
            "annotation.clear" => {
                self.focused = None;
                vec![Effect::Flash(format!(
                    "Cleared {} annotations",
                    self.store.clear()
                ))]
            }
            "annotation.copy" => {
                if self.store.items.is_empty() {
                    vec![Effect::Flash("No annotations to copy".into())]
                } else {
                    vec![Effect::Copy {
                        version: self.store.version,
                        count: self.store.items.len(),
                        text: self.store.markdown(),
                    }]
                }
            }
            "annotation.parent_revision" | "annotation.child_revision" => {
                if self.editor.is_some() {
                    vec![blocked()]
                } else if self.document.pending.is_some() {
                    Vec::new()
                } else {
                    self.next_request = self.next_request.wrapping_add(1);
                    self.document.targets_request = self.next_request;
                    let suffix = if name.contains("parent") { "-" } else { "+" };
                    let revision = self.document.revision.clone();
                    vec![Effect::Read(
                        Read::Targets {
                            revision: revision.clone(),
                            request: self.next_request,
                        },
                        backend::query(
                            &format!("{revision}{suffix}"),
                            r#"change_id.shortest() ++ if(divergent, "/" ++ change_offset) ++ "\t" ++ description.first_line() ++ "\n""#,
                        ),
                    )]
                }
            }
            _ => return None,
        };
        Some(effects)
    }

    fn move_cursor(&mut self, delta: isize, selecting: bool) {
        let origin = self.cursor;
        if let Some(source) = self.source() {
            let indexes: Vec<_> = (0..source.len())
                .filter(|&index| source.commentable(index))
                .collect();
            let current = indexes
                .iter()
                .position(|&index| index == self.cursor)
                .unwrap_or(0);
            let target = current
                .saturating_add_signed(delta)
                .min(indexes.len().saturating_sub(1));
            if let Some(&index) = indexes.get(target) {
                self.cursor = index;
            }
        }
        if selecting && self.cursor != origin {
            self.anchor.get_or_insert(origin);
        } else if !selecting {
            self.anchor = None;
        }
        self.reconcile_focus();
        self.ensure_visible = true;
    }

    pub fn reconcile_focus(&mut self) {
        if !self
            .focused
            .and_then(|id| self.store.get(id))
            .is_some_and(|item| self.contains(item))
        {
            self.focused = None;
        }
    }

    fn comment_picker(&self, annotations: &[&Annotation]) -> Vec<Effect> {
        use unicode_width::UnicodeWidthChar as _;
        use unicode_width::UnicodeWidthStr as _;
        if annotations.is_empty() {
            return vec![Effect::Flash("No annotations".into())];
        }
        let mut seen = std::collections::HashSet::new();
        let items = annotations
            .iter()
            .map(|item| {
                let compact = item
                    .comment
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut columns = 0;
                let mut preview = String::new();
                for character in compact.chars() {
                    let width = character.width().unwrap_or(0);
                    if compact.width() > 48 && columns + width > 47 {
                        preview.push('…');
                        break;
                    }
                    columns += width;
                    preview.push(character);
                }
                let range = if item.new.start > 0 {
                    item.new
                } else {
                    item.old
                };
                let mut name = format!(
                    "{} · {}:{range} · {preview}",
                    item.revision.chars().take(12).collect::<String>(),
                    item.file
                );
                if !seen.insert(name.clone()) {
                    name.push_str(&format!(" [{}]", item.id));
                }
                Item {
                    name,
                    value: item.id.to_string(),
                    kind: "comment",
                    ..Item::default()
                }
            })
            .collect();
        vec![Effect::Picker(Pick::Comment, items)]
    }
}
