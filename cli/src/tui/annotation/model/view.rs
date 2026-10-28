use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use unicode_width::UnicodeWidthStr as _;

use super::*;
use crate::tui::annotation::highlight;
use crate::tui::render::Display;
use crate::tui::theme::Theme;

#[derive(Clone, Debug)]
pub enum Hit {
    Row(usize),
    Scroll,
    Confirmation(bool),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    presentation: Presentation,
    source: u64,
    comments: u64,
    width: u16,
    horizontal: usize,
    wrap: bool,
    loading: bool,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct Row {
    prefix: String,
    column: usize,
    content: Line<'static>,
    role: &'static str,
    source: Option<usize>,
    gutter: bool,
    editor: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Cache {
    key: Key,
    rows: Vec<Row>,
}

impl Review {
    pub fn theme_changed(&mut self) {
        self.cache = None;
        self.highlighter.theme_changed();
    }

    pub fn mouse(&mut self, hit: Hit, delta: isize) -> Vec<Effect> {
        match hit {
            Hit::Confirmation(discard) if self.confirmation.is_some() => {
                self.confirmation = Some(discard);
                return self
                    .action("annotation.confirmation.apply")
                    .unwrap_or_default();
            }
            _ if self.confirmation.is_some() => {}
            Hit::Row(index)
                if self.editor.is_none()
                    && self
                        .source()
                        .is_some_and(|source| source.commentable(index)) =>
            {
                self.cursor = index;
                self.anchor = None;
                self.reconcile_focus();
            }
            Hit::Scroll => {
                self.scroll = self.scroll.saturating_add_signed(delta);
                self.ensure_visible = false;
            }
            _ => {}
        }
        Vec::new()
    }

    pub fn render<M: Clone>(
        &mut self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        message: impl Fn(Hit) -> M,
    ) {
        if area.is_empty() {
            return;
        }
        let text = theme.style("annotation", "", "text", false);
        let dim = theme.style("annotation", "", "dimmed", false);
        let title = theme.style("annotation", "", "title", false);
        display.fill(area, " ", theme.style("annotation", "", "", false), 0);
        let file = self.current();
        let path = file.map_or("(no files)", |file| file.patch.path());
        let mode = if self.document.presentation == Presentation::File {
            " [full]"
        } else {
            ""
        };
        let count = self
            .store
            .items
            .iter()
            .filter(|item| item.revision == self.document.revision)
            .count();
        let header = Line::from(vec![
            Span::styled(
                format!(
                    "{path}{mode} · file {}/{} · {count} annotations │ ",
                    if file.is_some() {
                        self.document.file + 1
                    } else {
                        0
                    },
                    self.document.files.len()
                ),
                dim,
            ),
            Span::styled(
                self.document.revision.chars().take(12).collect::<String>(),
                theme.style("annotation", "", "change_id", false),
            ),
            Span::styled(" · ", dim),
            Span::styled(
                if self.document.description.is_empty() {
                    "loading description…"
                } else {
                    &self.document.description
                }
                .to_owned(),
                text,
            ),
        ]);
        display.text(Rect { height: 1, ..area }, Text::from(header), 1, true);
        let body = Rect {
            y: area.y + 1,
            height: area.height - 1,
            ..area
        };
        if self.viewport != body {
            self.ensure_visible = true;
        }
        self.viewport = body;
        let key = Key {
            presentation: self.document.presentation,
            source: self.source_version,
            comments: self.store.version,
            width: body.width,
            horizontal: self.horizontal,
            wrap: self.wrap,
            loading: self.document.initial_loading,
            error: self.document.error.clone(),
        };
        if self.editor.is_some() || self.cache.as_ref().is_none_or(|cache| cache.key != key) {
            let rows = self.rows(body.width.into(), theme);
            self.cache = Some(Cache { key, rows });
        }
        let cache = self.cache.as_ref().unwrap();
        let height = usize::from(body.height);
        if self.ensure_visible {
            if let Some(index) = cache
                .rows
                .iter()
                .position(|row| row.source == Some(self.cursor))
            {
                if index < self.scroll {
                    self.scroll = index;
                }
                if index >= self.scroll + height {
                    self.scroll = (index + 1).saturating_sub(height);
                }
            }
            if self.editor.is_some() {
                if let Some(index) = cache.rows.iter().rposition(|row| row.editor) {
                    if index >= self.scroll + height {
                        self.scroll = (index + 1).saturating_sub(height);
                    }
                }
            }
        }
        self.ensure_visible = false;
        self.scroll = self.scroll.min(cache.rows.len().saturating_sub(height));
        let (start, end) = self.selected_range();
        let contrast =
            std::rc::Rc::new(std::cell::RefCell::new(crate::tui::render::Contrast::new(
                theme.style("annotation", "", "", false).bg,
                theme.terminal.clone(),
            )));
        for (y, row) in cache.rows.iter().skip(self.scroll).take(height).enumerate() {
            let area = Rect {
                y: body.y + y as u16,
                height: 1,
                ..body
            };
            let changed = matches!(row.role, "added" | "deleted");
            let role = if row.role == "title" {
                title
            } else if row.role == "dimmed" {
                dim
            } else if row.role == "error" {
                theme.style("annotation", "", "error", false)
            } else {
                text
            };
            let number_style = if self.document.presentation == Presentation::File {
                Style::new().fg(Color::Reset).bg(Color::Reset)
            } else {
                dim
            };
            let mut spans = vec![Span::styled(row.prefix.clone(), number_style)];
            if row.gutter {
                let mut gutter = number_style;
                if changed {
                    gutter.fg = theme.style("", "", row.role, false).fg;
                }
                spans.push(Span::styled("│ ", gutter));
            }
            spans.extend(
                row.content
                    .spans
                    .iter()
                    .map(|span| Span::styled(span.content.clone(), role.patch(span.style))),
            );
            display.text(area, Text::from(Line::from(spans)), 0, true);
            if changed {
                let left = (row.column as u16).min(area.width);
                display.highlight(
                    Rect::new(area.x + left, area.y, area.width - left, 1),
                    diff_background(theme, row.role, 0.9),
                    1,
                    false,
                );
            }
            let mut selected = false;
            if let Some(index) = row.source {
                if self
                    .source()
                    .is_some_and(|source| source.commentable(index))
                {
                    if index >= start && index <= end {
                        selected = true;
                        display.highlight(area, theme.blended("annotation", "", "", true), 2, true);
                    }
                    if self.editor.is_none() {
                        display.interact(area, 3, true, false, Some(message(Hit::Row(index))));
                    }
                    if self.editor.is_none() && index == self.cursor && display.cursor.is_none() {
                        display.cursor = Some((area.x.saturating_add(row.column as u16), area.y));
                    }
                }
            }
            if changed || selected {
                display.contrast(area, contrast.clone(), 3);
            }
        }
        if let Some(editor) = &mut self.editor {
            if let Some(index) = cache.rows.iter().position(|row| row.editor) {
                let (_, cursor) = editor_lines(editor, usize::from(body.width));
                let y = index + cursor.1;
                if index >= self.scroll && index < self.scroll + height {
                    display.cursor = Some((
                        body.x + 12 + cursor.0 as u16,
                        body.y + (y - self.scroll) as u16,
                    ));
                }
            }
        }
        display.interact(body, 3, false, true, Some(message(Hit::Scroll)));
        if let Some(discard) = self.confirmation {
            let message_text = "Discard uncopied comments?";
            let options = ["Keep reviewing", "Discard"];
            let lines = crate::tui::confirmation::lines(
                theme,
                "annotation",
                message_text,
                &options,
                usize::from(discard),
                None,
            );
            let frame = crate::tui::overlay::center(area, lines[0].width(), lines.len());
            display.interact(frame, 149, true, true, None);
            display.text(frame, Text::from(lines), 150, false);
            let mut x = usize::from(frame.x) + message_text.width() + 3;
            for (index, label) in options.iter().enumerate() {
                let width = (label.width() + 4).min(usize::from(frame.right()).saturating_sub(x));
                if width > 0 && frame.height > 1 {
                    display.interact(
                        Rect::new(x as u16, frame.y + 1, width as u16, 1),
                        151,
                        true,
                        false,
                        Some(message(Hit::Confirmation(index == 1))),
                    );
                }
                x += label.width() + 4;
            }
        }
        if self.editor.is_some() {
            self.cache = None;
        }
    }

    fn rows(&mut self, width: usize, theme: &Theme) -> Vec<Row> {
        self.highlighter.prepare(
            (
                self.source_version,
                self.document.file,
                self.document.presentation == Presentation::File,
            ),
            theme,
        );
        let message = |content: String, role| {
            vec![Row {
                prefix: String::new(),
                column: 0,
                content: Line::raw(content),
                role,
                source: None,
                gutter: false,
                editor: false,
            }]
        };
        if self.document.initial_loading {
            return message("Loading annotation view...".into(), "text");
        }
        if let Some(error) = &self.document.error {
            return message(error.clone(), "error");
        }
        let Some(file) = self.document.files.get(self.document.file) else {
            return message("(no files)".into(), "text");
        };
        if self.document.presentation == Presentation::File {
            match &file.content {
                None => return message("Loading complete file...".into(), "text"),
                Some(Err(error)) => return message(error.clone(), "error"),
                _ => {}
            }
        }
        let source = file.source(self.document.presentation);
        if source.len() == 0 {
            return message(
                "(unchanged file; press v to view the complete file)".into(),
                "dimmed",
            );
        }
        let mut rows = Vec::new();
        let (_, selected_end) = self.selected_range();
        let mut editor_index = None;
        for index in 0..source.len() {
            let (prefix, column, content, role) =
                if self.document.presentation == Presentation::Diff {
                    let line = &file.patch.lines[index];
                    let number = |value: usize| {
                        if value == 0 {
                            String::new()
                        } else {
                            value.to_string()
                        }
                    };
                    let role = match line.kind {
                        patch::Kind::Hunk => "title",
                        patch::Kind::Metadata => "dimmed",
                        patch::Kind::Added => "added",
                        patch::Kind::Removed => "deleted",
                        _ => "text",
                    };
                    (
                        format!("{:>4} {:>4} ", number(line.old), number(line.new)),
                        12,
                        line.content.as_str(),
                        role,
                    )
                } else {
                    let digits = source.len().to_string().len().max(4);
                    let Some(Ok(lines)) = &file.content else {
                        unreachable!()
                    };
                    (
                        format!("{:>digits$} ", index + 1),
                        digits + 3,
                        lines[index].as_str(),
                        "text",
                    )
                };
            let highlighted = if role == "title" || role == "dimmed" {
                Line::raw(content.to_owned())
            } else {
                self.highlighter.render(file.patch.path(), content)
            };
            let content = if self.document.presentation == Presentation::Diff {
                if let Some(paired) = &file.patch.lines[index].paired {
                    highlight::changed_overlay(
                        highlighted,
                        content,
                        paired,
                        diff_background(theme, role, 0.7),
                    )
                } else {
                    highlighted
                }
            } else {
                highlighted
            };
            let content = highlight::expand_tabs(content);
            for (row, content) in highlight::segments(
                &content,
                width.saturating_sub(column).max(1),
                self.horizontal,
                self.wrap,
            )
            .into_iter()
            .enumerate()
            {
                rows.push(Row {
                    prefix: if row == 0 {
                        prefix.clone()
                    } else {
                        " ".repeat(column - 2)
                    },
                    column,
                    content,
                    role,
                    source: Some(index),
                    gutter: true,
                    editor: false,
                });
            }
            for comment in self
                .store
                .for_file(&self.document.revision, file.patch.path())
                .filter(|comment| source.anchor(comment) == Some(index))
            {
                for (line, content) in comment.comment.split('\n').enumerate() {
                    let content = format!(
                        "{}{content}",
                        if line == 0 { "comment: " } else { "         " }
                    );
                    for content in highlight::segments(
                        &Line::raw(content),
                        width.saturating_sub(12).max(1),
                        0,
                        true,
                    ) {
                        rows.push(Row {
                            prefix: " ".repeat(12),
                            column: 12,
                            content,
                            role: "text",
                            source: None,
                            gutter: false,
                            editor: false,
                        });
                    }
                }
            }
            if self.editor.is_some() && index == selected_end {
                editor_index = Some(rows.len());
            }
        }
        if let (Some(index), Some(editor)) = (editor_index, &mut self.editor) {
            let (lines, _) = editor_lines(editor, width);
            let rows_editor = lines.into_iter().map(|content| Row {
                prefix: " ".repeat(12),
                column: 12,
                content,
                role: "text",
                source: None,
                gutter: false,
                editor: true,
            });
            rows.splice(index..index, rows_editor);
        }
        rows
    }
}

fn editor_lines(editor: &mut Input, viewport_width: usize) -> (Vec<Line<'static>>, (usize, usize)) {
    let width = viewport_width.saturating_sub(13).clamp(3, 500) - 2;
    let base = Style::new().fg(Color::Reset).bg(Color::Reset);
    let current = base.bg(Color::Indexed(0));
    let prompt = base.fg(Color::Indexed(7));
    let value = editor.value();
    if value.is_empty() {
        let placeholder = crate::tui::render::wrap(Line::raw("Add review comment"), width);
        let lines = (0..4)
            .map(|index| {
                let content = placeholder.get(index).map(Line::to_string);
                let mut spans = vec![Span::styled(
                    "┃ ",
                    if content.is_some() {
                        prompt.bg(Color::Indexed(0))
                    } else {
                        prompt
                    },
                )];
                if let Some(content) = content {
                    let style = if index == 0 {
                        current.fg(Color::Indexed(240))
                    } else {
                        current
                    };
                    let used = content.width();
                    spans.push(Span::styled(content, style));
                    spans.push(Span::styled(
                        " ".repeat(width.saturating_sub(used)),
                        current,
                    ));
                } else {
                    spans.push(Span::styled(" ".repeat(width), base));
                }
                Line::from(spans)
            })
            .collect();
        return (lines, (2, 0));
    }
    let characters: Vec<_> = value.chars().collect();
    let start = characters[..editor.cursor]
        .iter()
        .rposition(|&c| c == '\n')
        .map_or(0, |i| i + 1);
    let end = characters[editor.cursor..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(characters.len(), |i| editor.cursor + i);
    let ranges = editor.wrapped_lines(width);
    let (content, cursor) = editor.styled_view(width, 4, base, base.bg(Color::Indexed(8)));
    let lines = (0..4)
        .map(|index| {
            let is_current = ranges
                .get(editor.vertical_offset + index)
                .is_some_and(|range| range.start >= start && range.start <= end);
            let style = if is_current { current } else { base };
            let mut spans = vec![Span::styled(
                "┃ ",
                if is_current {
                    prompt.bg(Color::Indexed(0))
                } else {
                    prompt
                },
            )];
            if let Some(line) = content.get(index) {
                spans.extend(line.spans.iter().cloned().map(|mut span| {
                    span.style = base.patch(line.style).patch(span.style);
                    if span.style.bg == Some(Color::Reset) {
                        span.style.bg = style.bg;
                    }
                    span
                }));
                spans.push(Span::styled(
                    " ".repeat(width.saturating_sub(line.width())),
                    style,
                ));
            } else {
                spans.push(Span::styled(" ".repeat(width), base));
            }
            Line::from(spans)
        })
        .collect();
    (lines, (cursor.0 + 2, cursor.1))
}

fn diff_background(theme: &Theme, role: &str, ratio: f64) -> ratatui::style::Style {
    let style = ratatui::style::Style {
        bg: theme.style("", "", role, false).fg,
        ..Default::default()
    };
    theme.blend_background(style, "annotation", "", ratio)
}
