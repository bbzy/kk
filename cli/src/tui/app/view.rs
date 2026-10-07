use ratatui::buffer::Buffer;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr as _;

use super::*;
use crate::tui::confirmation::lines as confirmation_lines;
use crate::tui::help;
use crate::tui::layout::Footer;

mod markers;

#[cfg(test)]
mod details_tests;

#[cfg(test)]
#[test]
fn operation_log_cells_match_reference_search_and_selection() {
    #[derive(serde::Deserialize)]
    struct Fixture {
        width: u16,
        height: u16,
        theme: String,
        log: String,
        cursor: usize,
        search: String,
        expected: String,
    }
    let fixtures: Vec<Fixture> =
        serde_json::from_str(include_str!("../assets/oplog-display.json")).unwrap();
    for fixture in fixtures {
        let config = Configuration::embedded(crate::tui::config::ConfigPaths {
            directory: None,
            overrides_repository: false,
            history: "unused-history".into(),
        })
        .unwrap();
        let mut app = App::initialize("/repository".into(), config).unwrap();
        app.theme = Theme::parse(&fixture.theme, true).unwrap();
        app.theme.background_blend = 0.4;
        app.theme.terminal.background = Some(crate::tui::theme::colors::Rgb([16; 3]));
        let mut oplog = crate::tui::oplog::OperationLog::default();
        oplog.load(fixture.log.as_bytes()).unwrap();
        oplog.cursor = fixture.cursor;
        oplog.search = fixture.search.clone();
        app.oplog = Some(oplog);
        let area = Rect::new(0, 0, fixture.width, fixture.height);
        app.render_oplog(area);
        let mut buffer = Buffer::empty(area);
        app.display.render(&mut buffer).unwrap();
        crate::tui::render::assert_reference(
            &buffer,
            &fixture.expected,
            &format!(
                "oplog width={} height={} cursor={} search={:?}",
                fixture.width, fixture.height, fixture.cursor, fixture.search
            ),
        );
    }
}

#[derive(Clone)]
struct Row {
    lines: Vec<Line<'static>>,
    highlighted: Vec<bool>,
    cursor: Option<(usize, usize)>,
    details_start: Option<usize>,
    details_end: usize,
    modal_lines: Option<std::ops::Range<usize>>,
    embedded_lines: Option<std::ops::Range<usize>>,
    focus: Option<usize>,
    interactions: Vec<(usize, usize, usize, MouseAction)>,
}

#[cfg(test)]
#[test]
fn revision_cells_match_go_reference_including_selections_and_elided_history() {
    #[derive(serde::Deserialize)]
    struct Fixture {
        width: u16,
        height: u16,
        theme: String,
        log: String,
        cursor: usize,
        checked: bool,
        search: String,
        #[serde(default)]
        loading: bool,
        #[serde(default)]
        syncing: bool,
        #[serde(default)]
        operation: String,
        #[serde(default)]
        target: String,
        expected: String,
    }
    let fixtures: Vec<Fixture> =
        serde_json::from_str(include_str!("../assets/revisions.json")).unwrap();
    for fixture in fixtures {
        let config = Configuration::embedded(crate::tui::config::ConfigPaths {
            directory: None,
            overrides_repository: false,
            history: "unused-history".into(),
        })
        .unwrap();
        let mut app = App::initialize("/repository".into(), config).unwrap();
        app.revisions = Revisions::new("/repository".into(), String::new());
        app.theme = Theme::parse(&fixture.theme, true).unwrap();
        app.theme.background_blend = 0.4;
        app.theme.terminal.background = Some(crate::tui::theme::colors::Rgb([16; 3]));
        app.revisions.rows = history::parse_log(fixture.log.as_bytes()).unwrap();
        app.revisions.cursor = fixture.cursor;
        app.revisions.loading = fixture.loading;
        if fixture.syncing {
            app.revisions.request_snapshot();
        }
        if fixture.checked {
            let row = &app.revisions.rows[1];
            app.revisions
                .checked
                .insert(row.commit_id.clone(), row.change_id.clone());
        }
        app.search = fixture.search.clone();
        if !fixture.operation.is_empty() {
            let revision = |index: usize| operations::Revision {
                change: app.revisions.rows[index].change_id.clone(),
                commit: app.revisions.rows[index].commit_id.clone(),
            };
            let from = vec![revision(0).change, revision(2).change];
            app.operation = Some(match fixture.operation.as_str() {
                "rebase" | "revert" | "duplicate" => {
                    let kind = match fixture.operation.as_str() {
                        "rebase" => operations::RewriteKind::Rebase,
                        "revert" => operations::RewriteKind::Revert,
                        _ => operations::RewriteKind::Duplicate,
                    };
                    let mut rewrite = operations::Rewrite::new(
                        kind,
                        from,
                        revision(1),
                        operations::Source::Revision,
                        operations::Target::parse(&fixture.target).unwrap(),
                    );
                    rewrite.insert_start = Some(revision(3));
                    if kind == operations::RewriteKind::Rebase {
                        rewrite.highlighted.clear();
                    }
                    Operation::Rewrite(rewrite)
                }
                "squash" => {
                    Operation::Squash(operations::Squash::new(from, revision(1), Vec::new()))
                }
                "new_between" => Operation::NewBetween(operations::NewBetween::new(
                    vec![revision(0), revision(2)],
                    revision(1),
                )),
                "diff_range" => {
                    Operation::DiffRange(operations::DiffRange::new(revision(0), revision(1)))
                }
                "abandon" | "abandon_descendants" => {
                    let mut abandon = operations::Abandon::new(from);
                    if fixture.operation == "abandon_descendants" {
                        abandon.toggle(&revision(0).change, true);
                    }
                    Operation::Abandon(abandon)
                }
                "absorb" => {
                    let mut absorb = operations::Absorb::new(revision(0).change);
                    absorb.load_defaults(&format!(
                        "{}\n{}",
                        revision(1).change,
                        revision(2).change
                    ));
                    Operation::Absorb(absorb)
                }
                "set_parents" | "set_parents_toggle" => {
                    let mut parents = operations::SetParents::new(revision(1));
                    parents.parents.insert(revision(2).commit);
                    if fixture.operation == "set_parents_toggle" {
                        parents.toggle(&revision(2));
                        parents.toggle(&revision(0));
                    }
                    Operation::SetParents(parents)
                }
                "bookmark_move" | "bookmark_create" => {
                    Operation::BookmarkTarget(bookmarks::Target {
                        revision: revision(1),
                        name: (fixture.operation == "bookmark_move").then(|| "topic".into()),
                    })
                }
                "describe"
                | "describe_confirmation"
                | "describe_long"
                | "describe_long_confirmation" => {
                    let mut original =
                        "draft description with words and 中文 characters".to_owned();
                    if fixture.operation.contains("long") {
                        original = format!("{}last line", format!("{original}\n").repeat(12));
                    }
                    let confirmation = fixture.operation.ends_with("confirmation");
                    let mut input = Input::new(&original, true);
                    if confirmation {
                        input.insert("\n");
                    }
                    Operation::Describe(Describe {
                        revision: revision(1),
                        input,
                        original,
                        loaded: true,
                        discard_confirmation: confirmation,
                        discard_selected: true,
                    })
                }
                "evolog" | "evolog_loading" | "evolog_second" | "evolog_last"
                | "evolog_scrolled" => {
                    let mut evolution = history::Evolution::new(revision(1));
                    if fixture.operation != "evolog_loading" {
                        evolution.rows = history::parse_log(fixture.log.as_bytes()).unwrap();
                    }
                    if fixture.operation == "evolog_second" {
                        evolution.cursor = 1;
                    }
                    if fixture.operation == "evolog_last" {
                        evolution.cursor = evolution.rows.len() - 1;
                    }
                    if fixture.operation == "evolog_scrolled" {
                        evolution.list.start_line = 3;
                        evolution.ensure_visible = false;
                    }
                    Operation::Evolution(evolution)
                }
                name if name.starts_with("details") => {
                    use std::path::Path;
                    let mut details = details::Details::new(revision(1));
                    let summary = format!(
                        "{}$\n{}",
                        "false ".repeat(20),
                        "M file.txt\nD source.rs\n".repeat(10)
                    );
                    details
                        .load(
                            summary.as_bytes(),
                            Path::new("/repository"),
                            Path::new("/repository"),
                        )
                        .unwrap();
                    if name == "details_last" {
                        details.navigate(100);
                    }
                    if name == "details_scrolled" {
                        details.list.scroll(3);
                        details.ensure_visible = false;
                    }
                    if name.contains("filter") || name == "details_missing" {
                        details.input.set(if name == "details_missing" {
                            "missing"
                        } else {
                            "txt"
                        });
                        details.filter = details::Filter::Applied;
                        details.filter_changed();
                    }
                    if name.contains("confirmation") {
                        details.confirm(details::Action::Restore);
                    }
                    Operation::Details(details)
                }
                name => panic!("unknown reference operation {name}"),
            });
        }
        let area = Rect::new(0, 0, fixture.width, fixture.height);
        app.render_revisions(area);
        let mut buffer = Buffer::empty(area);
        app.display.render(&mut buffer).unwrap();
        crate::tui::render::assert_reference(
            &buffer,
            &fixture.expected,
            &format!(
                "width={} height={} cursor={} checked={} search={} operation={} target={}",
                fixture.width,
                fixture.height,
                fixture.cursor,
                fixture.checked,
                fixture.search,
                fixture.operation,
                fixture.target
            ),
        );
    }
}

impl App {
    pub fn render(&mut self, buffer: &mut Buffer) -> Result<(), String> {
        self.size = buffer.area;
        self.display = Display::default();
        let footer = Footer::layout(
            self.size,
            self.prompt
                .as_ref()
                .is_some_and(|prompt| prompt.kind != PromptKind::Revset),
        );
        if let Some(review) = &mut self.annotation {
            review.render(
                &mut self.display,
                footer.content,
                &self.theme,
                MouseAction::Annotation,
            );
        } else if let Some(diff) = &mut self.diff {
            diff.view.area = footer.content;
            paint_text_view(&mut self.display, &mut diff.view, MouseAction::DiffScroll);
        } else {
            let header = Rect {
                height: footer.content.height.min(1),
                ..footer.content
            };
            self.render_revset(header);
            let content = Rect {
                y: header.bottom(),
                height: footer.content.height.saturating_sub(1),
                ..footer.content
            };
            self.split_area = content;
            if self.preview_visible || self.bookmark_pane.visible {
                let panes = self.split.layout(self.size, content);
                self.preview.area = panes.secondary;
                self.render_revisions(panes.primary);
                if self.bookmark_pane.visible {
                    self.bookmark_pane.render(
                        &mut self.display,
                        panes.secondary,
                        &self.theme,
                        self.split.focused,
                        MouseAction::BookmarkPane,
                    );
                } else {
                    paint_text_view(
                        &mut self.display,
                        &mut self.preview,
                        MouseAction::PreviewScroll,
                    );
                }
                let separator = if self.split.at_bottom {
                    "─".repeat(panes.separator.width.into())
                } else {
                    vec!["│"; usize::from(panes.separator.height)].join("\n")
                };
                self.display.draw(panes.separator, separator, 10, false);
                self.display.interact(
                    panes.separator,
                    10,
                    true,
                    false,
                    Some(MouseAction::Separator),
                );
            } else {
                self.render_revisions(content);
            }
        }
        self.render_footer(footer);
        if let Some(completion) = self
            .prompt
            .as_mut()
            .and_then(|prompt| prompt.completion.as_mut())
        {
            completion.render(
                &mut self.display,
                footer.content,
                &self.theme,
                MouseAction::RevsetCompletion,
            );
        }
        if let Some(suggestions) = self
            .prompt
            .as_ref()
            .filter(|prompt| prompt.kind != PromptKind::Kk)
            .and_then(|prompt| prompt.suggestions.as_ref())
        {
            suggestions.render(&mut self.display, footer.content, &self.theme);
        }
        if let Some(prompt) = &mut self.prompt
            && let Some(completion) = &mut prompt.command_completion
        {
            completion.render(
                &prompt.input,
                prompt
                    .suggestions
                    .as_ref()
                    .and_then(|suggestions| suggestions.selected()),
                &mut self.display,
                footer.content,
                &self.theme,
            );
        }
        if let Some(files) = &self.files {
            files.render(&mut self.display, footer.content, &self.theme);
        }
        if self.bookmark_pane.visible {
            self.bookmark_pane.render_confirmation(
                &mut self.display,
                footer.content,
                &self.theme,
                MouseAction::BookmarkPane,
            );
        }
        if let Some(overlay) = &mut self.overlay
            && !(self.write_busy
                && matches!(overlay, Overlay::Choose(dialog) if dialog.command_failure.is_some()))
        {
            overlay.render(
                &mut self.display,
                footer.content,
                &self.theme,
                MouseAction::Overlay,
            );
        }
        if let Some(password) = &mut self.password {
            password.render(&mut self.display, footer.content, &self.theme);
        } else {
            self.flash.render(
                &mut self.display,
                footer.content,
                &self.theme,
                MouseAction::CommandHistory,
            );
        }
        let activity = if self.executing {
            Some("Executing…")
        } else if self.write_busy || self.opening_details() || self.revisions.loading {
            Some("Refreshing…")
        } else if self.revisions.syncing()
            && !self
                .operation
                .as_ref()
                .is_some_and(Operation::selects_revisions)
        {
            Some("Syncing working copy…")
        } else if self.refresh_failed {
            Some("Refresh failed: displayed data may be stale")
        } else {
            None
        };
        if let Some(activity) =
            activity.filter(|_| self.password.is_none() && footer.status.height > 0)
        {
            let style = self.theme.style("status", "", "text", false);
            self.display.fill(footer.status, " ", style, 0);
            self.display
                .text(footer.status, Text::from(activity), 0, true);
        }
        self.display.render(buffer)
    }

    fn render_revset(&mut self, area: Rect) {
        let input = self
            .prompt
            .as_mut()
            .filter(|prompt| prompt.kind == PromptKind::Revset)
            .map(|prompt| &prompt.input);
        revset::render_header(
            &mut self.display,
            area,
            &self.theme,
            &self.revisions.revset,
            input,
        );
        self.display
            .interact(area, 1, true, false, Some(MouseAction::Revset));
    }

    fn render_revisions(&mut self, area: Rect) {
        self.history_height = area.height;
        if self.oplog.is_some() {
            self.render_oplog(area);
            return;
        }
        if self.revisions.rows.is_empty() {
            if let Some(error) = &self.revisions.error {
                self.display.draw(area, error.clone(), 0, false);
            } else {
                let message = if self.revisions.loading {
                    "loading"
                } else {
                    "(no matching revisions)"
                };
                let line = overlay::center(area, message.width(), 1);
                self.display.draw(line, message, 0, false);
            }
            return;
        }
        // Plain history rows already carry their layout height. Only embedded
        // operations can insert additional lines during composition.
        let mut composed = Vec::new();
        let heights: Vec<_> = if self.operation.is_some() {
            composed = (0..self.revisions.rows.len())
                .map(|index| self.compose_row(index, area.width, None))
                .collect();
            composed.iter().map(|row| row.lines.len()).collect()
        } else {
            self.revisions
                .rows
                .iter()
                .map(|row| row.lines.len())
                .collect()
        };
        let mut cursor = self.ensure_visible.then_some(self.revisions.cursor);
        if let Some(range) = composed
            .get(self.revisions.cursor)
            .and_then(|row| row.embedded_lines.as_ref())
        {
            let start = heights[..self.revisions.cursor].iter().sum::<usize>();
            let height = usize::from(area.height);
            let total = heights.iter().sum::<usize>();
            let current = self
                .history_list
                .start_line
                .min(total.saturating_sub(height));
            let desired = range.len().min(height.saturating_sub(range.start));
            if desired > 0 && current <= start {
                self.history_list.start_line = current
                    .max((start + range.start + desired).saturating_sub(height))
                    .min(start);
                cursor = None;
            }
        }
        if let Some(index) = cursor {
            if heights[index] > usize::from(area.height) {
                if let Some(focus) = composed.get(index).and_then(|row| row.focus) {
                    let line = heights[..index].iter().sum::<usize>() + focus;
                    if line < self.history_list.start_line {
                        self.history_list.start_line = line;
                    } else if line >= self.history_list.start_line + usize::from(area.height) {
                        self.history_list.start_line =
                            line.saturating_sub(usize::from(area.height).saturating_sub(1));
                    }
                    cursor = None;
                }
            }
        }
        let visible = self.history_list.layout(area, &heights, cursor).to_owned();
        self.ensure_visible = false;
        let selected_style = self.theme.blended("revisions", "", "", true);
        let plain_style = self.theme.style("revisions", "", "text", false);
        for item in visible {
            let visible_row;
            let row = match composed.get(item.index) {
                Some(row) if item.line_offset != 0 || row.embedded_lines.is_none() => row,
                _ => {
                    visible_row = self.compose_row(
                        item.index,
                        area.width,
                        Some(usize::from(item.area.height)),
                    );
                    &visible_row
                }
            };
            let selected = item.index == self.revisions.cursor && !self.split.focused;
            for offset in 0..usize::from(item.area.height) {
                let line_index = item.line_offset + offset;
                let Some(line) = row.lines.get(line_index).cloned() else {
                    break;
                };
                let line_area = Rect {
                    y: item.area.y + offset as u16,
                    height: 1,
                    ..item.area
                };
                let highlight = selected && row.highlighted[line_index];
                let details_line = row
                    .details_start
                    .is_some_and(|start| line_index >= start && line_index < row.details_end);
                self.display.fill(
                    line_area,
                    " ",
                    if details_line {
                        line.style
                    } else if highlight {
                        selected_style
                    } else {
                        plain_style
                    },
                    0,
                );
                if details_line {
                    paint_detail_line(&mut self.display, line_area, line);
                } else {
                    self.display.text(line_area, Text::from(line), 0, true);
                }
                if highlight {
                    self.display.highlight(line_area, selected_style, 1, false);
                }
                if details_line {
                    self.display.interact(line_area, 2, true, true, None);
                    self.display.interact(
                        line_area,
                        3,
                        false,
                        true,
                        Some(if matches!(self.operation, Some(Operation::Evolution(_))) {
                            MouseAction::EvolutionScroll
                        } else {
                            MouseAction::DetailsScroll
                        }),
                    );
                }
                if row
                    .modal_lines
                    .as_ref()
                    .is_some_and(|range| range.contains(&line_index))
                {
                    self.display.interact(line_area, 2, true, true, None);
                }
                for (y, x, width, action) in &row.interactions {
                    if *y == line_index {
                        let interaction = Rect::new(
                            line_area.x.saturating_add(*x as u16),
                            line_area.y,
                            (*width).min(usize::from(line_area.width).saturating_sub(*x)) as u16,
                            1,
                        );
                        self.display
                            .interact(interaction, 4, true, false, Some(action.clone()));
                    }
                }
            }
            if selected {
                if let Some((x, y)) = row.cursor {
                    if y >= item.line_offset && y < item.line_offset + usize::from(item.area.height)
                    {
                        self.display.cursor = Some((
                            item.area
                                .x
                                .saturating_add(x as u16)
                                .min(item.area.right().saturating_sub(1)),
                            item.area.y + (y - item.line_offset) as u16,
                        ));
                    }
                }
            }
            self.display.interact(
                item.area,
                0,
                true,
                false,
                Some(MouseAction::Revision(item.index)),
            );
        }
        self.display
            .interact(area, 0, false, true, Some(MouseAction::HistoryScroll));
    }

    fn compose_row(&mut self, index: usize, width: u16, render_height: Option<usize>) -> Row {
        let revision = &self.revisions.rows[index];
        let identity = operations::Revision {
            change: revision.change_id.clone(),
            commit: revision.commit_id.clone(),
        };
        let selected = index == self.revisions.cursor && !self.split.focused;
        let checked = self.revisions.checked.contains_key(&revision.commit_id);
        let highlightable = revision.highlightable_lines();
        let plain_style = self.theme.style("revisions", "", "text", false);
        let selected_style = self.theme.blended("revisions", "", "", true);
        let mut row = Row {
            lines: Vec::new(),
            highlighted: Vec::new(),
            cursor: None,
            details_start: None,
            details_end: 0,
            modal_lines: None,
            embedded_lines: None,
            focus: None,
            interactions: Vec::new(),
        };
        let markers = markers::render(self.operation.as_ref(), &identity, &self.theme);
        let abandoned = self.ace_jump.is_none()
            && matches!(&self.operation, Some(Operation::Abandon(operation))
                if operation.resolved.contains(&revision.change_id));
        let mut description_inserted = false;
        for (line_index, original) in revision.lines.iter().enumerate() {
            let (gutter, content) = revision.split_line(original);
            let highlight = line_index < highlightable;
            let base_style = if selected && highlight {
                selected_style
            } else {
                plain_style
            };
            if selected && line_index > 0 && highlight {
                if let Some(Operation::Describe(operation)) = &mut self.operation {
                    if !description_inserted
                        && operation.revision.change == revision.full_change_id()
                    {
                        insert_description(
                            &mut row,
                            operation,
                            &self.theme,
                            width,
                            revision.indent,
                            &gutter,
                            &revision.extend_gutter(),
                            render_height,
                        );
                        description_inserted = true;
                    }
                    if description_inserted {
                        continue;
                    }
                }
            }
            let mut spans: Vec<_> = gutter
                .spans
                .into_iter()
                .map(|span| {
                    Span::styled(
                        span.content,
                        super::super::render::inherit_ansi(plain_style, span.style),
                    )
                })
                .collect();
            if line_index == 0 {
                if checked {
                    spans.push(Span::styled("✓ ", selected_style));
                }
                if let Some(marker) = &markers.inline {
                    spans.push(marker.clone());
                }
            }
            let content_spans = content.spans.into_iter().flat_map(|span| {
                self.ace_jump.as_ref().map_or_else(
                    || vec![span.clone()],
                    |jump| jump.spans(span.clone(), revision),
                )
            });
            for span in content_spans {
                let mut style = super::super::render::inherit_ansi(base_style, span.style);
                if abandoned {
                    use ratatui::style::Modifier;
                    style = style.add_modifier(Modifier::CROSSED_OUT);
                    // Lipgloss's decoration renderer gives whitespace only
                    // colors and decorations, without bold/italic/reverse.
                    let space_style = style.remove_modifier(
                        Modifier::all() - (Modifier::CROSSED_OUT | Modifier::UNDERLINED),
                    );
                    spans.extend(span.content.chars().map(|character| {
                        Span::styled(
                            character.to_string(),
                            if character.is_whitespace() {
                                space_style
                            } else {
                                style
                            },
                        )
                    }));
                    continue;
                }
                append_search_spans(
                    &mut spans,
                    span.content.into_owned(),
                    style,
                    &self.search,
                    self.theme
                        .style("revisions", "", "matched", false)
                        .patch(style),
                );
            }
            let mut line = Line::from(spans);
            if line_index == 0 {
                if let Some(Operation::SetBookmark(operation)) = &mut self.operation {
                    if operation.revision.change == revision.change_id {
                        let plain = line.to_string();
                        let position = line
                            .spans
                            .iter()
                            .take_while(|span| !span.content.starts_with(&revision.commit_id))
                            .map(|span| span.content.len())
                            .sum::<usize>();
                        let (mut before, after) =
                            history::split_line(&line, plain[..position].chars().count());
                        if position == plain.len() {
                            before.spans.push(Span::styled(" ", base_style));
                        }
                        let x = before.width();
                        let (lines, cursor) = operation
                            .input
                            .view(usize::from(width).saturating_sub(x).max(1), 1);
                        row.cursor = Some((x + cursor.0, row.lines.len()));
                        let mut spans = before.spans;
                        spans.push(Span::styled(
                            lines.first().cloned().unwrap_or_default(),
                            base_style,
                        ));
                        spans.push(Span::styled(
                            operation.suggestion(),
                            self.theme.style("revisions", "", "dimmed", selected),
                        ));
                        spans.push(Span::styled(" ", base_style));
                        spans.extend(after.spans);
                        line = Line::from(spans);
                    }
                }
            }
            if line_index == 0
                && !revision.change_id.is_empty()
                && self.affected_changes.iter().any(|id| {
                    id.starts_with(&revision.change_id) || revision.change_id.starts_with(id)
                })
            {
                line.spans.push(Span::styled(
                    " (affected by last operation)",
                    self.theme.style("revisions", "", "dimmed", selected),
                ));
            }
            row.lines.push(line);
            row.highlighted.push(highlight);
        }
        if selected && !description_inserted {
            if let Some(Operation::Describe(operation)) = &mut self.operation {
                if operation.revision.change == revision.full_change_id() {
                    insert_description(
                        &mut row,
                        operation,
                        &self.theme,
                        width,
                        revision.indent,
                        &revision.extend_gutter(),
                        &revision.extend_gutter(),
                        render_height,
                    );
                }
            }
        }
        if let Some(Operation::Details(details)) = &mut self.operation {
            if details.revision.change == revision.change_id && details.opening.is_none() {
                let start = highlightable.min(row.lines.len());
                let gutter = revision.extend_gutter();
                let (lines, interactions, cursor, focus) = details_lines(
                    details,
                    &self.theme,
                    width,
                    revision.indent,
                    &gutter,
                    render_height.map(|height| height.saturating_sub(start)),
                );
                row.embedded_lines = Some(start..start + lines.len());
                row.details_start = Some(start);
                row.details_end = start + lines.len();
                row.focus = Some(start + focus);
                if let Some((x, y)) = cursor {
                    row.cursor = Some((x, start + y));
                }
                row.interactions = interactions
                    .into_iter()
                    .map(|(y, x, width, action)| (start + y, x, width, action))
                    .collect();
                row.highlighted
                    .splice(start..start, std::iter::repeat_n(false, lines.len()));
                row.lines.splice(start..start, lines);
            }
        }
        if let Some(Operation::Evolution(evolution)) = &mut self.operation {
            if !evolution.restoring && evolution.revision.change == revision.change_id {
                let start = highlightable.min(row.lines.len());
                let (lines, interactions) = evolution_lines(
                    evolution,
                    &self.theme,
                    width,
                    revision.indent,
                    &revision.extend_gutter(),
                    render_height.map(|height| height.saturating_sub(start)),
                );
                row.interactions.extend(
                    interactions
                        .into_iter()
                        .map(|(y, x, width, action)| (start + y, x, width, action)),
                );
                row.embedded_lines = Some(start..start + lines.len());
                row.details_start = Some(start);
                row.details_end = start + lines.len();
                row.highlighted
                    .splice(start..start, std::iter::repeat_n(false, lines.len()));
                row.lines.splice(start..start, lines);
            }
        }
        let with_gutter = |gutter: Line<'static>, hint: Line<'static>| {
            let mut spans: Vec<_> = gutter
                .spans
                .into_iter()
                .map(|span| {
                    Span::styled(
                        span.content,
                        super::super::render::inherit_ansi(plain_style, span.style),
                    )
                })
                .collect();
            spans.extend(hint.spans);
            Line::from(spans)
        };
        if selected && revision.change_id != "zzzzzzzz" {
            if let Some(hint) = markers.after {
                let start = highlightable.min(row.lines.len());
                row.lines
                    .insert(start, with_gutter(revision.extend_gutter(), hint));
                row.highlighted.insert(start, false);
            }
        }
        if let Some(hint) = markers.before {
            let gutter = index.checked_sub(1).map_or_else(Line::default, |previous| {
                self.revisions.rows[previous].extend_gutter()
            });
            row.lines.insert(0, with_gutter(gutter, hint));
            row.highlighted.insert(0, false);
        }
        row
    }

    fn render_oplog(&mut self, area: Rect) {
        let Some(oplog) = &mut self.oplog else {
            return;
        };
        if !oplog.loaded {
            self.display.draw(
                Rect::new(
                    area.x + area.width.saturating_sub(7) / 2,
                    area.y + area.height / 2,
                    area.width.min(7),
                    1,
                ),
                "loading",
                0,
                false,
            );
            return;
        }
        let heights: Vec<_> = oplog.rows.iter().map(|row| row.lines.len()).collect();
        let visible = oplog
            .list
            .layout(area, &heights, oplog.ensure_visible.then_some(oplog.cursor))
            .to_owned();
        oplog.ensure_visible = false;
        for item in visible {
            let selected = item.index == oplog.cursor && !self.split.focused;
            let style =
                self.theme
                    .selection("oplog", "", if selected { "" } else { "text" }, selected);
            self.display.fill(item.area, " ", style, 0);
            for (offset, line) in oplog.rows[item.index]
                .lines
                .iter()
                .skip(item.line_offset)
                .take(item.area.height.into())
                .enumerate()
            {
                let mut spans = Vec::new();
                for span in &line.spans {
                    append_search_spans(
                        &mut spans,
                        span.content.to_string(),
                        super::super::render::inherit_ansi(style, span.style),
                        &oplog.search,
                        style.patch(self.theme.style("oplog", "", "matched", false)),
                    );
                }
                self.display.text(
                    Rect::new(item.area.x, item.area.y + offset as u16, item.area.width, 1),
                    Text::from(Line::from(spans)),
                    0,
                    true,
                );
            }
            self.display.interact(
                item.area,
                0,
                true,
                false,
                Some(MouseAction::Oplog(item.index)),
            );
        }
        self.display
            .interact(area, 0, false, true, Some(MouseAction::OplogScroll));
    }

    fn render_footer(&mut self, footer: Footer) {
        let text_style = self.theme.style("status", "", "text", false);
        let title_style = self.theme.style("status", "", "title", false);
        let scopes = self.scopes();
        let (groups, controls) = help::groups(&scopes, &self.config.bindings);
        let mode = self
            .prompt
            .as_ref()
            .filter(|prompt| prompt.kind != PromptKind::Revset)
            .map(|prompt| match prompt.kind {
                PromptKind::Files => "rev file".to_owned(),
                PromptKind::Search => "search".to_owned(),
                PromptKind::Kk => "exec".to_owned(),
                PromptKind::Shell => "exec sh".to_owned(),
                PromptKind::Revset => unreachable!(),
            })
            .unwrap_or_else(|| {
                if self.pending_search.is_some() {
                    return "searching".to_owned();
                }

                scopes.first().map_or_else(String::new, |scope| {
                    if scope.name == "revisions.absorb"
                        && let Some(Operation::Absorb(operation)) = &self.operation
                    {
                        operation.label().to_owned()
                    } else {
                        help::scope_name(scope.name).to_lowercase()
                    }
                })
            });
        let mode_width = (mode.width() + 2).max(10);
        if mode != self.status_mode {
            self.status_mode.clone_from(&mode);
            self.status_expanded = false;
        }
        if footer.input.height > 0 {
            if let Some(prompt) = &mut self.prompt {
                let prefix = match prompt.kind {
                    PromptKind::Kk => "kk ",
                    PromptKind::Shell => "$ ",
                    _ => "> ",
                };
                let width =
                    usize::from(footer.input.width).saturating_sub(mode_width + 1 + prefix.width());
                let (lines, cursor) = prompt.input.view(width, 1);
                let mut line = Line::from(vec![
                    Span::styled(
                        format!(" {mode:<width$}", width = mode_width - 1),
                        title_style,
                    ),
                    Span::styled(
                        format!(" {prefix}{}", lines.first().cloned().unwrap_or_default()),
                        text_style,
                    ),
                ]);
                if let Some(prefix) = &prompt.prefix {
                    line.spans.push(Span::styled(
                        prefix.suffix(&prompt.input.value()),
                        Style::new().fg(ratatui::style::Color::Indexed(240)),
                    ));
                }
                self.display.fill(footer.input, " ", text_style, 0);
                self.display.text(footer.input, Text::from(line), 0, true);
                self.display.cursor = Some((
                    footer
                        .input
                        .x
                        .saturating_add((mode_width + 1 + prefix.width() + cursor.0) as u16)
                        .min(footer.input.right().saturating_sub(1)),
                    footer.input.y,
                ));
            }
        }
        if footer.status.height > 0 {
            let mut line = Line::default();
            let mut available = usize::from(footer.status.width);
            if footer.input.height == 0 {
                line.spans.push(Span::styled(
                    format!(" {mode:<width$}", width = mode_width - 1),
                    title_style,
                ));
                line.spans.push(Span::styled(" ", text_style));
                available = available.saturating_sub(mode_width + 1);
            }
            let (help, truncated) = help::bar(&groups, available, &controls, &self.theme);
            self.status_truncated = truncated;
            line.spans.extend(help.spans);
            self.display.fill(footer.status, " ", text_style, 0);
            self.display.text(footer.status, Text::from(line), 0, true);
            if self.status_expanded && self.prompt.is_none() {
                let lines = help::expanded(
                    &groups,
                    usize::from(footer.status.width.saturating_sub(4)),
                    usize::from(footer.status.y.saturating_sub(self.size.y + 1).max(1)),
                    &controls,
                    &self.theme,
                );
                let height = lines.len() as u16;
                let area = Rect::new(
                    footer.status.x,
                    footer.status.y.saturating_sub(height),
                    footer.status.width,
                    height + 1,
                );
                self.display.fill(area, " ", text_style, 275);
                self.display.interact(area, 275, true, true, None);
                self.display.text(
                    Rect::new(area.x, area.y, area.width, 1),
                    Text::styled(
                        "─".repeat(area.width.into()),
                        self.theme.style("status", "", "dimmed", false),
                    ),
                    275,
                    true,
                );
                for (index, mut line) in lines.into_iter().enumerate() {
                    line.spans.insert(0, Span::raw("  "));
                    self.display.text(
                        Rect::new(area.x, area.y + 1 + index as u16, area.width, 1),
                        Text::from(line),
                        275,
                        true,
                    );
                }
            }
        }
    }
}

type DetailLines = (
    Vec<Line<'static>>,
    Vec<(usize, usize, usize, MouseAction)>,
    Option<(usize, usize)>,
    usize,
);

fn paint_detail_line(display: &mut Display<MouseAction>, area: Rect, line: Line<'static>) {
    let area = Rect {
        width: area.width.min(line.width().try_into().unwrap_or(u16::MAX)),
        ..area
    };
    display.text(area, Text::from(line), 0, false);
}

fn evolution_lines(
    evolution: &mut history::Evolution,
    theme: &Theme,
    width: u16,
    indent: usize,
    gutter: &Line<'static>,
    max_height: Option<usize>,
) -> (Vec<Line<'static>>, Vec<(usize, usize, usize, MouseAction)>) {
    use ratatui::style::Color;
    let plain = theme.style("evolog", "", "text", false);
    let outer = theme.style("revisions", "", "text", false);
    let gutter: Vec<_> = gutter
        .spans
        .iter()
        .map(|span| {
            let mut style = crate::tui::render::inherit_ansi(outer, span.style);
            style.bg.get_or_insert(Color::Reset);
            Span::styled(span.content.clone(), style)
        })
        .collect();
    let content_width = usize::from(width).saturating_sub(indent);
    if evolution.rows.is_empty() {
        let mut spans = gutter;
        spans.push(Span::styled("loading", Style::new().fg(Color::Reset)));
        return (vec![Line::from(spans).style(plain)], Vec::new());
    }
    let heights: Vec<_> = evolution.rows.iter().map(|row| row.lines.len()).collect();
    let total = heights.iter().sum::<usize>();
    let area = Rect::new(
        0,
        0,
        content_width.try_into().unwrap_or(u16::MAX),
        max_height
            .unwrap_or(total)
            .min(total)
            .try_into()
            .unwrap_or(u16::MAX),
    );
    let visible = if max_height.is_some() {
        let cursor = evolution.ensure_visible.then_some(evolution.cursor);
        let visible = evolution.list.layout(area, &heights, cursor).to_owned();
        visible
    } else {
        crate::tui::layout::List::default()
            .layout(area, &heights, None)
            .to_owned()
    };
    let mut lines = Vec::new();
    let mut interactions = Vec::new();
    for visible in visible {
        let item = &evolution.rows[visible.index];
        let style = theme.selection(
            "evolog",
            "",
            if visible.index == evolution.cursor {
                ""
            } else {
                "text"
            },
            visible.index == evolution.cursor,
        );
        for line in item
            .lines
            .iter()
            .skip(visible.line_offset)
            .take(usize::from(visible.area.height))
        {
            let (inner_gutter, content) = item.split_line(line);
            let mut spans = gutter.clone();
            spans.extend(inner_gutter.spans.into_iter().map(|span| {
                let mut style = span.style;
                style.fg.get_or_insert(Color::Reset);
                // The inner graph preserves the containing evolution row's background.
                style.bg = style.bg.filter(|color| *color != Color::Reset);
                Span::styled(span.content, style)
            }));
            spans.extend(content.spans.into_iter().map(|span| {
                Span::styled(
                    span.content,
                    crate::tui::render::inherit_ansi(style, span.style),
                )
            }));
            let used = spans.iter().map(Span::width).sum::<usize>();
            spans.push(Span::styled(
                " ".repeat(usize::from(width).saturating_sub(used)),
                style,
            ));
            interactions.push((
                lines.len(),
                indent,
                content_width,
                MouseAction::Evolution(visible.index),
            ));
            lines.push(Line::from(spans).style(style));
        }
    }
    (lines, interactions)
}

fn insert_description(
    row: &mut Row,
    operation: &mut Describe,
    theme: &Theme,
    width: u16,
    indent: usize,
    first_gutter: &Line<'static>,
    gutter: &Line<'static>,
    max_height: Option<usize>,
) {
    let available = usize::from(width).saturating_sub(indent).max(1);
    let (lines, interactions, cursor) = describe_lines(
        operation,
        theme,
        available,
        max_height.map(|height| height.saturating_sub(row.lines.len())),
    );
    let start = row.lines.len();
    row.embedded_lines = Some(start..start + lines.len());
    if operation.discard_confirmation && !interactions.is_empty() {
        row.modal_lines = Some(start + lines.len() - 3..start + lines.len());
    }
    row.cursor = cursor.map(|(x, y)| (indent + x, start + y));
    row.interactions.extend(
        interactions
            .into_iter()
            .map(|(y, x, width, action)| (start + y, indent + x, width, action)),
    );
    for (index, line) in lines.into_iter().enumerate() {
        let mut spans: Vec<_> = if index == 0 { first_gutter } else { gutter }
            .spans
            .iter()
            .map(|span| {
                Span::styled(
                    span.content.clone(),
                    crate::tui::render::inherit_ansi(
                        theme.style("revisions", "", "text", false),
                        span.style,
                    ),
                )
            })
            .collect();
        spans.extend(line.spans);
        row.lines.push(Line::from(spans).style(line.style));
        row.highlighted.push(true);
    }
}

type DescribeLines = (
    Vec<Line<'static>>,
    Vec<(usize, usize, usize, MouseAction)>,
    Option<(usize, usize)>,
);

fn describe_lines(
    operation: &mut Describe,
    theme: &Theme,
    width: usize,
    max_height: Option<usize>,
) -> DescribeLines {
    use ratatui::style::Modifier;
    let selected = theme.blended("revisions", "", "", true);
    let style = selected.remove_modifier(
        Modifier::UNDERLINED
            | Modifier::CROSSED_OUT
            | Modifier::REVERSED
            | Modifier::SLOW_BLINK
            | Modifier::RAPID_BLINK,
    );
    let mut height = operation.input.wrapped_lines(width).len();
    if let Some(limit) = max_height {
        let input_height = limit.saturating_sub(if operation.discard_confirmation { 3 } else { 0 });
        if input_height > 0 {
            height = height.min(input_height);
        }
    }
    let (mut lines, cursor) = operation.input.styled_view(
        width,
        height,
        style,
        style.bg(ratatui::style::Color::Indexed(8)),
    );
    let mut interactions = Vec::new();
    if operation.discard_confirmation && max_height.is_none_or(|limit| height < limit) {
        let options = ["Discard", "Keep editing"];
        let message = "You have unsaved changes. Discard them?";
        let mut x = 1 + message.width() + 2;
        for (index, option) in options.iter().enumerate() {
            let width = option.width() + 4;
            interactions.push((
                lines.len() + 1,
                x,
                width,
                MouseAction::DescribeConfirmation(index),
            ));
            x += width;
        }
        lines.extend(confirmation_lines(
            theme,
            "revisions",
            message,
            &options,
            usize::from(!operation.discard_selected),
            selected.bg,
        ));
    }
    (
        lines,
        interactions,
        (!operation.discard_confirmation).then_some(cursor),
    )
}

fn details_lines(
    details: &mut details::Details,
    theme: &Theme,
    width: u16,
    indent: usize,
    gutter: &Line<'static>,
    max_height: Option<usize>,
) -> DetailLines {
    let mut lines = Vec::new();
    let mut interactions = Vec::new();
    let mut cursor = None;
    let mut focus = details.cursor;
    let available = usize::from(width).saturating_sub(indent);
    let plain = theme.style("revisions", "details", "text", false);
    let outer = theme.style("revisions", "", "text", false);
    let gutter: Vec<_> = gutter
        .spans
        .iter()
        .map(|span| {
            let mut style = crate::tui::render::inherit_ansi(outer, span.style);
            style.bg.get_or_insert(ratatui::style::Color::Reset);
            Span::styled(span.content.clone(), style)
        })
        .collect();
    let confirmation_height = if details.confirmation.is_some() { 3 } else { 0 };
    let height = max_height.unwrap_or(
        details.visible.len().max(1)
            + usize::from(details.filter != details::Filter::Off)
            + confirmation_height,
    );
    let mut content_height = height.saturating_sub(confirmation_height);
    let mut dimmed = theme.style("revisions", "details", "dimmed", false);
    dimmed.bg.get_or_insert(ratatui::style::Color::Reset);
    let line = |content: Vec<Span<'static>>, style: Style| {
        let mut spans = gutter.clone();
        spans.extend(content);
        Line::from(spans).style(style)
    };
    if details.filter != details::Filter::Off && content_height > 0 {
        content_height -= 1;
        let (input, position) = details.input.view(available + 1, 1);
        let input = input.first().cloned().unwrap_or_default();
        let padding = available.saturating_sub(3 + input.width());
        lines.push(line(
            vec![
                Span::styled("/ ", dimmed),
                Span::styled(input, plain),
                Span::styled(" ", Style::new().bg(ratatui::style::Color::Reset)),
                Span::styled(" ".repeat(padding), plain),
            ],
            plain,
        ));
        focus += 1;
        if details.filter == details::Filter::Editing && details.confirmation.is_none() {
            cursor = Some((indent + 2 + position.0, 0));
            focus = 0;
        }
    }
    let list_height = content_height.min(details.visible.len().max(1));
    if details.visible.is_empty() && list_height > 0 {
        let message = if details.files.is_empty() {
            "No changes"
        } else {
            "No matching files"
        };
        lines.push(line(
            vec![Span::styled(
                format!(
                    "{message}{}",
                    " ".repeat(available.saturating_sub(message.width()))
                ),
                dimmed,
            )],
            plain,
        ));
    }
    let list_area = Rect::new(0, 0, available as u16, list_height as u16);
    let heights = vec![1; details.visible.len()];
    let visible = if max_height.is_some() {
        details
            .list
            .layout(
                list_area,
                &heights,
                details.ensure_visible.then_some(details.cursor),
            )
            .to_owned()
    } else {
        crate::tui::layout::List::default()
            .layout(list_area, &heights, None)
            .to_owned()
    };
    let has_checked = details.files.iter().any(|file| file.selected);
    for visible in visible {
        let index = visible.index;
        let source = details.visible[index];
        let file = &details.files[source];
        let selected = index == details.cursor;
        let role_style = |role| {
            let mut style = theme.selection("revisions", "details", role, selected);
            style.bg.get_or_insert(ratatui::style::Color::Reset);
            style
        };
        let mut style = theme.selection("revisions", "details", file.role(), selected);
        if !selected {
            style.bg = plain.bg;
        }
        let mut spans = vec![Span::styled(
            format!("{}{} ", if file.selected { "✓" } else { " " }, file.status),
            style,
        )];
        let matched = (details.filter != details::Filter::Off)
            .then(|| details::find_match(&file.display, details.input.value().trim()))
            .flatten();
        if let Some((start, end)) = matched.filter(|(start, end)| start != end) {
            spans.push(Span::styled(file.display[..start].to_owned(), style));
            spans.push(Span::styled(
                file.display[start..end].to_owned(),
                role_style("matched"),
            ));
            spans.push(Span::styled(file.display[end..].to_owned(), style));
        } else {
            spans.push(Span::styled(file.display.clone(), style));
        }
        spans.push(Span::styled(" ", style));
        if file.conflict {
            spans.push(Span::styled("conflict ", role_style("conflict")));
        }
        if let Some(confirmation) = &details.confirmation {
            let (yes, no) = confirmation.hints();
            spans.push(Span::styled(
                if file.selected || (!has_checked && selected) {
                    yes
                } else {
                    no
                },
                role_style("dimmed"),
            ));
        } else {
            interactions.push((lines.len(), indent, available, MouseAction::File(index)));
        }
        lines.push(line(spans, style));
    }
    if let Some(confirmation) = details
        .confirmation
        .as_ref()
        .filter(|_| lines.len() < height)
    {
        let mut x = indent + 1 + confirmation.message().width() + 2;
        for (index, label) in confirmation.options().iter().enumerate() {
            let width = label.width() + 4;
            interactions.push((
                lines.len() + 1,
                x,
                width,
                MouseAction::DetailsConfirmation(index),
            ));
            x += width;
        }
        lines.extend(
            confirmation_lines(
                theme,
                "revisions",
                confirmation.message(),
                confirmation.options(),
                confirmation.selected,
                None,
            )
            .into_iter()
            .take(height.saturating_sub(lines.len()))
            .map(|content| line(content.spans, plain)),
        );
        focus = lines.len() - 1;
    }
    (lines, interactions, cursor, focus)
}

fn paint_text_view(display: &mut Display<MouseAction>, view: &mut TextView, scroll: MouseAction) {
    let height = usize::from(view.area.height);
    view.offset = view.offset.min(view.lines().len().saturating_sub(height));
    let offset = view.offset;
    let horizontal = if view.wrap { 0 } else { view.horizontal_offset };
    let lines: Vec<_> = view
        .lines()
        .iter()
        .skip(offset)
        .take(height)
        .map(|line| clip_text_line(line, horizontal))
        .collect();
    display.text(view.area, Text::from(lines), 10, false);
    display.interact(view.area, 10, false, true, Some(scroll));
}

pub(super) fn clip_text_line(line: &Line<'static>, offset: usize) -> Line<'static> {
    use unicode_width::UnicodeWidthStr as _;
    if offset == 0 {
        return line.clone();
    }
    let mut columns = 0;
    let mut spans = Vec::new();
    for grapheme in line.styled_graphemes(Style::default()) {
        let width = grapheme.symbol.width();
        if columns >= offset {
            spans.push(Span::styled(grapheme.symbol.to_owned(), grapheme.style));
        } else if columns + width > offset {
            spans.push(Span::styled(
                " ".repeat(columns + width - offset),
                grapheme.style,
            ));
        }
        columns += width;
    }
    Line::from(spans).style(line.style)
}

fn append_search_spans(
    spans: &mut Vec<Span<'static>>,
    content: String,
    style: Style,
    search: &str,
    matched: Style,
) {
    if search.is_empty() {
        spans.push(Span::styled(content, style));
        return;
    }
    let mut start = 0;
    while start < content.len() {
        // Byte offsets in a lowercased string need not match the original text.
        // Compare at original character boundaries so Unicode search cannot cut
        // a multibyte character or panic while rendering a row.
        let found = content[start..].char_indices().find_map(|(offset, _)| {
            let index = start + offset;
            let mut folded = String::new();
            for (end, character) in content[index..].char_indices() {
                folded.extend(character.to_lowercase());
                if folded == search {
                    return Some((index, index + end + character.len_utf8()));
                }
                if folded.len() >= search.len() {
                    break;
                }
            }
            None
        });
        let Some((index, end)) = found else {
            spans.push(Span::styled(content[start..].to_owned(), style));
            break;
        };
        if index > start {
            spans.push(Span::styled(content[start..index].to_owned(), style));
        }
        spans.push(Span::styled(content[index..end].to_owned(), matched));
        start = end;
    }
}

#[cfg(test)]
#[test]
fn affected_marker_is_dimmed_on_revision_line() {
    let config = Configuration::embedded(crate::tui::config::ConfigPaths {
        directory: None,
        overrides_repository: false,
        history: "unused-history".into(),
    })
    .unwrap();
    let mut app = App::initialize("/repository".into(), config).unwrap();
    app.revisions.rows = vec![history::Revision {
        change_id: "qpv".into(),
        lines: vec![Line::raw("qpv author"), Line::raw("description")],
        ..Default::default()
    }];
    app.affected_changes = vec!["qpvuntsm".into()];
    for selected in [true, false] {
        app.split.focused = !selected;
        let row = app.compose_row(0, 120, None);
        let marker = row.lines[0].spans.last().unwrap();
        assert_eq!(marker.content, " (affected by last operation)");
        assert_eq!(
            marker.style,
            app.theme.style("revisions", "", "dimmed", selected)
        );
        assert!(!row.lines[1].to_string().contains("affected"));
    }
    app.affected_changes = vec!["rlvkpnrz".into()];
    assert!(
        !app.compose_row(0, 120, None).lines[0]
            .to_string()
            .contains("affected")
    );
}
