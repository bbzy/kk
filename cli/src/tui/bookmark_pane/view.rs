use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use unicode_width::UnicodeWidthStr as _;

use super::*;
use crate::tui::overlay;
use crate::tui::render::Display;
use crate::tui::theme::Theme;

impl Pane {
    pub fn render<M: Clone>(
        &mut self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        focused: bool,
        message: impl Fn(Hit) -> M,
    ) {
        if area.is_empty() {
            return;
        }
        let plain = theme.style("picker", "", "text", false);
        let title = theme.style("", "", "title", false);
        display.fill(area, " ", plain, 10);
        display.interact(area, 10, true, false, Some(message(Hit::Pane)));
        display.text(
            Rect { height: 1, ..area },
            Text::styled("Bookmarks", title),
            11,
            true,
        );
        let mut y = area.y + 1;
        if y < area.bottom() {
            let mut spans = vec![Span::styled("Remotes: ", title)];
            let mut x = area.x + 9;
            for (index, remote) in self.remotes.iter().enumerate() {
                let style = if index == self.remote {
                    theme.style("bookmarks", "menu", "", true)
                } else {
                    theme.style("picker", "", "dimmed", false)
                };
                spans.push(Span::styled(remote.clone(), style));
                spans.push(Span::styled(" ", plain));
                let hit = Rect::new(x, y, remote.width() as u16, 1).intersection(area);
                display.interact(hit, 12, true, false, Some(message(Hit::Remote(index))));
                x = x.saturating_add(remote.width() as u16 + 1);
            }
            display.text(
                Rect::new(area.x, y, area.width, 1),
                Text::from(Line::from(spans)),
                11,
                true,
            );
        }
        y += 1;
        if (self.filtering || !self.input.value().trim().is_empty()) && y < area.bottom() {
            let prefix = if self.filtering {
                " Filter: "
            } else {
                "Filter: "
            };
            let (lines, cursor) = self
                .input
                .view(usize::from(area.width).saturating_sub(prefix.len()), 1);
            let line = Line::from(vec![
                Span::styled(prefix, theme.style("picker", "", "matched", false)),
                Span::styled(lines.first().cloned().unwrap_or_default(), plain),
            ]);
            display.text(
                Rect::new(area.x, y, area.width, 1),
                Text::from(line),
                11,
                true,
            );
            if self.filtering && focused {
                display.cursor = Some((
                    area.x
                        .saturating_add((prefix.len() + cursor.0) as u16)
                        .min(area.right() - 1),
                    y,
                ));
            }
            y += 1;
        }
        y = (y + 1).min(area.bottom());
        let list_area = Rect::new(area.x, y, area.width, area.bottom() - y);
        self.list_height = usize::from(list_area.height);
        let heights = vec![1; self.rows.len()];
        let visible = self
            .list
            .layout(
                list_area,
                &heights,
                self.ensure_visible.then_some(self.cursor),
            )
            .to_owned();
        self.ensure_visible = false;
        for item in visible {
            let row = &self.rows[item.index];
            let node = self.row_node(row);
            let mut spans = vec![Span::styled(
                if self.checked.contains(&node.target()) {
                    "✓ "
                } else {
                    "  "
                },
                plain,
            )];
            let matched = theme.style("picker", "", "matched", false);
            let dimmed = theme.style("picker", "", "dimmed", false);
            if row.child {
                spans.extend([
                    Span::styled("     ", plain),
                    Span::styled(
                        format!("@{}", node.remote.as_deref().unwrap_or("")),
                        matched,
                    ),
                    Span::styled(format!("  {}", node.target()), plain),
                ]);
            } else {
                let prefix = if row.expandable {
                    if self.expanded.contains(&node.name) {
                        "▾ "
                    } else {
                        "▸ "
                    }
                } else {
                    "  "
                };
                let (label, style) = if node.remote.is_some() {
                    (" remote ", dimmed)
                } else if node.deleted {
                    (" deleted ", theme.style("", "", "deleted", false))
                } else {
                    (" local ", theme.style("picker", "", "bookmark", false))
                };
                spans.extend([
                    Span::styled(prefix, dimmed),
                    Span::styled(label, style),
                    Span::styled(format!(" {}", node.name), plain),
                ]);
                let remotes: Vec<_> = node
                    .remote
                    .as_ref()
                    .map(|remote| vec![remote.clone()])
                    .unwrap_or_else(|| {
                        self.bookmarks[row.bookmark]
                            .remotes
                            .iter()
                            .map(|remote| remote.name.clone())
                            .collect()
                    });
                for (index, remote) in remotes.iter().enumerate() {
                    spans.push(Span::styled(if index == 0 { "  " } else { " " }, plain));
                    spans.push(Span::styled(remote.clone(), matched));
                }
            }
            for (enabled, label, style) in [
                (
                    node.tracked,
                    " tracked",
                    theme.style("status", "", "text", false),
                ),
                (
                    node.deleted,
                    " deleted",
                    theme.style("", "", "deleted", false),
                ),
                (
                    node.conflict,
                    " conflict",
                    theme.style("", "", "error", false),
                ),
            ] {
                if enabled {
                    spans.push(Span::styled(label, style));
                }
            }
            if !node.commit.is_empty() {
                spans.push(Span::styled(format!(" {}", node.commit), dimmed));
            }
            display.text(item.area, Text::from(Line::from(spans)), 11, true);
            if focused && item.index == self.cursor {
                display.highlight(item.area, theme.style("revisions", "", "", true), 12, false);
            }
            display.interact(
                item.area,
                12,
                true,
                false,
                Some(message(Hit::Row(item.index))),
            );
        }
        display.interact(list_area, 12, false, true, Some(message(Hit::Scroll)));
    }

    pub fn render_confirmation<M: Clone>(
        &self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        message: impl Fn(Hit) -> M,
    ) {
        let Some(dialog) = &self.confirmation else {
            return;
        };
        let width = dialog.message.width() + 19;
        let frame = overlay::center(area, width, 5);
        let content = overlay::border(display, area, frame, "confirmation", theme, 150, false);
        let line_area = Rect::new(
            content.x + 1,
            content.y + 1,
            content.width.saturating_sub(2),
            content.height.saturating_sub(2).min(1),
        );
        let mut spans = vec![Span::styled(
            format!(" {}", dialog.message),
            theme.style("confirmation", "", "text", false),
        )];
        let mut x = line_area
            .x
            .saturating_add(dialog.message.width() as u16 + 1);
        for (index, option) in ["Yes", "No"].iter().enumerate() {
            let style = theme.selection(
                "confirmation",
                "",
                if index == dialog.selected {
                    ""
                } else {
                    "dimmed"
                },
                index == dialog.selected,
            );
            spans.push(Span::styled(format!("  {option}  "), style));
            let width = option.width() as u16 + 4;
            display.interact(
                Rect::new(x, line_area.y, width, 1).intersection(line_area),
                152,
                true,
                false,
                Some(message(Hit::Confirmation(index))),
            );
            x = x.saturating_add(width);
        }
        display.text(line_area, Text::from(Line::from(spans)), 151, true);
    }
}
