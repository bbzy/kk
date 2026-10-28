use std::collections::HashSet;

use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr as _;

use super::bindings::Binding;
use super::bindings::Scope;
use super::bindings::visible_scopes;
use super::theme::Theme;

pub fn all_groups(bindings: &[Binding]) -> Vec<Group> {
    let order = [
        "revisions",
        "revisions.rebase",
        "revisions.squash",
        "revisions.revert",
        "revisions.duplicate",
        "revisions.abandon",
        "revisions.set_parents",
        "revisions.details",
        "revisions.details.confirmation",
        "revisions.evolog",
        "revisions.inline_describe",
        "revisions.set_bookmark",
        "revisions.target_picker",
        "revisions.ace_jump",
        "revisions.quick_search",
        "revisions.quick_search.input",
        "bookmarks",
        "bookmarks.filter",
        "bookmark_pane",
        "bookmark_pane.confirmation",
        "bookmark_pane.filter",
        "git",
        "git.filter",
        "oplog",
        "oplog.quick_search",
        "diff",
        "file_search",
        "command_history",
        "undo",
        "redo",
        "revset",
        "status.input",
        "ui",
        "ui.preview",
    ];
    let mut scopes: Vec<_> = bindings
        .iter()
        .map(|binding| binding.scope.trim())
        .filter(|scope| {
            !["help", "input", "password", "choose", "choose.filter", ""].contains(scope)
        })
        .collect();
    scopes.sort_unstable();
    scopes.dedup();
    scopes.sort_by_key(|scope| {
        order
            .iter()
            .position(|candidate| candidate == scope)
            .unwrap_or(order.len())
    });
    scopes
        .into_iter()
        .filter_map(|scope| {
            let mut seen = HashSet::new();
            let entries: Vec<_> = bindings
                .iter()
                .filter(|binding| binding.scope.trim() == scope)
                .filter_map(|binding| {
                    let description = if binding.desc.trim().is_empty() {
                        binding
                            .action
                            .rsplit('.')
                            .next()
                            .unwrap_or("")
                            .replace('_', " ")
                    } else {
                        binding.desc.trim().to_owned()
                    };
                    if binding.action.trim().is_empty()
                        || !seen.insert((binding.action.trim(), description.clone()))
                    {
                        return None;
                    }
                    let sequence = !binding.seq.as_slice().is_empty();
                    let keys = if sequence { &binding.seq } else { &binding.key };
                    let key = keys
                        .as_slice()
                        .iter()
                        .map(|key| display_key(key))
                        .collect::<Vec<_>>()
                        .join(if sequence { " " } else { "/" });
                    (!key.is_empty()).then_some(Entry {
                        key,
                        description,
                        overridden: false,
                    })
                })
                .collect();
            (!entries.is_empty()).then(|| Group {
                name: scope_name(scope),
                entries,
            })
        })
        .collect()
}

pub fn grid(groups: &[Group], width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let heading = theme.style("help", "", "title", false);
    let shortcut = theme.style("help", "", "shortcut", false);
    let description = theme
        .style("help", "", "dimmed", false)
        .patch(theme.style("help", "", "desc", false));
    let mut lines = Vec::new();
    for group in groups {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::styled(format!("  {} ", group.name), heading));
        let key_width = group
            .entries
            .iter()
            .map(|entry| entry.key.width())
            .max()
            .unwrap_or(0);
        let columns = (width / (key_width + 22)).clamp(1, 3);
        let column_width = width / columns;
        let rows = group.entries.len().div_ceil(columns);
        for row in 0..rows {
            let mut spans = Vec::new();
            for column in 0..columns {
                let Some(entry) = group.entries.get(column * rows + row) else {
                    continue;
                };
                spans.push(Span::raw("  "));
                spans.push(Span::styled(entry.key.clone(), shortcut));
                spans.push(Span::raw(" ".repeat(key_width + 2 - entry.key.width())));
                spans.push(Span::styled(entry.description.clone(), description));
                if column + 1 < columns {
                    spans.push(Span::raw(" ".repeat(
                        column_width.saturating_sub(key_width + 4 + entry.description.width()),
                    )));
                }
            }
            lines.push(Line::from(spans));
        }
    }
    lines
}

pub fn expanded(
    groups: &[Group],
    width: usize,
    max_lines: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let title = theme.style("status", "", "title", false);
    let shortcut = theme.style("status", "", "shortcut", false);
    let dimmed = theme.style("status", "", "dimmed", false);
    let key = |description: &str, fallback: &str| {
        groups
            .iter()
            .flat_map(|group| &group.entries)
            .find(|entry| entry.description == description)
            .map_or_else(|| fallback.to_owned(), |entry| entry.key.clone())
    };
    let close = Line::from(vec![
        Span::styled(format!("{}/esc", key("expand status", "?")), shortcut),
        Span::styled(" close help", dimmed),
    ]);
    let full = Line::from(vec![
        Span::styled(key("help", "f1"), shortcut),
        Span::styled(" full help", dimmed),
    ]);
    let column_width = groups
        .iter()
        .flat_map(|group| &group.entries)
        .map(|entry| entry.key.width() + entry.description.width() + 3)
        .max()
        .unwrap_or(1)
        .max(1);
    let columns = (width / column_width).max(1);
    let mut lines = Vec::new();
    for group in groups {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        if !group.name.is_empty() {
            let padding =
                ratatui::style::Style::new().bg(title.bg.unwrap_or(ratatui::style::Color::Reset));
            lines.push(Line::from(vec![
                Span::styled(" ", padding),
                Span::styled(group.name.clone(), title),
                Span::styled(" ", padding),
            ]));
        }
        let rows = group.entries.len().div_ceil(columns);
        for row in 0..rows {
            let mut spans = Vec::new();
            for column in 0..columns {
                let Some(entry) = group.entries.get(column * rows + row) else {
                    continue;
                };
                if entry.overridden {
                    spans.push(Span::styled(
                        format!("{} {}", entry.key, entry.description),
                        dimmed.add_modifier(Modifier::CROSSED_OUT),
                    ));
                } else {
                    spans.push(Span::styled(entry.key.clone(), shortcut));
                    spans.push(Span::styled(format!(" {}", entry.description), dimmed));
                }
                if column + 1 < columns {
                    spans.push(Span::raw(" ".repeat(column_width.saturating_sub(
                        entry.key.width() + entry.description.width() + 1,
                    ))));
                }
            }
            lines.push(Line::from(spans));
        }
    }
    lines.push(Line::default());
    lines.push(close.clone());
    if max_lines > 0 && lines.len() > max_lines {
        lines.truncate(max_lines.saturating_sub(2));
        if max_lines > 1 {
            lines.push(full);
        }
        if max_lines > 0 {
            lines.push(close);
        }
    }
    lines
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub key: String,
    pub description: String,
    pub overridden: bool,
}

#[derive(Clone, Debug)]
pub struct Group {
    pub name: String,
    pub entries: Vec<Entry>,
}

pub fn display_key(key: &str) -> &str {
    match key {
        "up" => "↑",
        "down" => "↓",
        "left" => "←",
        "right" => "→",
        " " => "space",
        key => key,
    }
}

pub fn scope_name(scope: &str) -> String {
    match scope {
        "ui" => "Global".into(),
        "ui.preview" => "Preview".into(),
        "bookmark_pane" => "Bookmark View".into(),
        "bookmark_pane.confirmation" => "Bookmark View Confirmation".into(),
        "bookmark_pane.filter" => "Bookmark View Filter".into(),
        "revisions" => "Revisions".into(),
        scope => scope
            .strip_prefix("revisions.")
            .unwrap_or(scope)
            .split(['.', '_'])
            .filter(|word| !word.is_empty())
            .map(|word| {
                let mut letters = word.chars();
                let first = letters.next().unwrap().to_uppercase();
                first.chain(letters).collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

pub fn groups(scopes: &[Scope<'_>], bindings: &[Binding]) -> Vec<Group> {
    let mut seen_keys = HashSet::new();
    visible_scopes(scopes)
        .iter()
        .filter_map(|scope| {
            let mut actions = HashSet::new();
            let mut entries: Vec<_> = bindings
                .iter()
                .rev()
                .filter(|binding| binding.scope.trim() == scope.name)
                .filter_map(|binding| {
                    let identity = format!(
                        "{}\0{}",
                        binding.action.trim(),
                        serde_json::to_string(&binding.args).unwrap_or_default()
                    );
                    if !actions.insert(identity) {
                        return None;
                    }
                    let key = if binding.seq.as_slice().is_empty() {
                        binding
                            .key
                            .as_slice()
                            .iter()
                            .map(|key| display_key(key))
                            .collect::<Vec<_>>()
                            .join("/")
                    } else {
                        binding
                            .seq
                            .as_slice()
                            .iter()
                            .map(|key| display_key(key))
                            .collect::<Vec<_>>()
                            .join(" ")
                    };
                    if key.is_empty() {
                        return None;
                    }
                    let description = if binding.desc.trim().is_empty() {
                        binding
                            .action
                            .rsplit('.')
                            .next()
                            .unwrap_or("")
                            .replace('_', " ")
                    } else {
                        binding.desc.trim().to_owned()
                    };
                    let overridden = seen_keys.contains(&key);
                    Some(Entry {
                        key,
                        description,
                        overridden,
                    })
                })
                .collect();
            entries.reverse();
            for entry in &entries {
                if !entry.overridden {
                    seen_keys.insert(entry.key.clone());
                }
            }
            (!entries.is_empty()).then(|| Group {
                name: scope_name(scope.name),
                entries,
            })
        })
        .collect()
}

pub fn bar(groups: &[Group], width: usize, theme: &Theme) -> (Line<'static>, bool) {
    let shortcut = theme.style("status", "", "shortcut", false);
    let dimmed = theme.style("status", "", "dimmed", false);
    let expand_key = groups
        .iter()
        .flat_map(|group| &group.entries)
        .find(|entry| entry.description == "expand status")
        .map_or("?", |entry| entry.key.as_str());
    let more_width = expand_key.width() + " •  more".width();
    let mut spans = Vec::new();
    let mut used = 0;
    let mut count = 0;
    for (group_index, group) in groups.iter().enumerate() {
        let mut first = true;
        for (entry_index, entry) in group.entries.iter().enumerate() {
            if entry.overridden || entry.key.is_empty() || entry.description.is_empty() {
                continue;
            }
            let separator = if count == 0 {
                ""
            } else if first {
                " │ "
            } else {
                " • "
            };
            let entry_width = separator.width() + entry.key.width() + 1 + entry.description.width();
            let last = group_index + 1 == groups.len() && entry_index + 1 == group.entries.len();
            if width > 0 && used + entry_width + if last { 0 } else { more_width } > width {
                spans.extend([
                    Span::styled(" • ", dimmed),
                    Span::styled(expand_key.to_owned(), shortcut),
                    Span::styled(" more", dimmed),
                ]);
                return (Line::from(spans), true);
            }
            spans.extend([
                Span::styled(separator, dimmed),
                Span::styled(entry.key.clone(), shortcut),
                Span::styled(format!(" {}", entry.description), dimmed),
            ]);
            used += entry_width;
            count += 1;
            first = false;
        }
    }
    (Line::from(spans), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::bindings::Keys;
    use crate::tui::bindings::Leak;

    #[test]
    fn status_help_cells_match_reference() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct ReferenceEntry {
            label: String,
            desc: String,
            overridden: bool,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct ReferenceGroup {
            name: String,
            entries: Vec<ReferenceEntry>,
        }
        #[derive(serde::Deserialize)]
        struct Fixture {
            width: u16,
            height: u16,
            theme: String,
            groups: Vec<ReferenceGroup>,
            max_lines: usize,
            kind: String,
            expected: String,
            truncated: bool,
        }
        let fixtures: Vec<Fixture> =
            serde_json::from_str(include_str!("assets/status-display.json")).unwrap();
        let mut failures = Vec::new();
        for fixture in fixtures {
            let theme = Theme::parse(&fixture.theme, true).unwrap();
            let groups: Vec<_> = fixture
                .groups
                .into_iter()
                .map(|group| Group {
                    name: group.name,
                    entries: group
                        .entries
                        .into_iter()
                        .map(|entry| Entry {
                            key: entry.label,
                            description: entry.desc,
                            overridden: entry.overridden,
                        })
                        .collect(),
                })
                .collect();
            let (lines, truncated) = if fixture.kind == "bar" {
                let (line, truncated) = bar(&groups, usize::from(fixture.width), &theme);
                (vec![line], truncated)
            } else {
                (
                    expanded(
                        &groups,
                        usize::from(fixture.width),
                        fixture.max_lines,
                        &theme,
                    ),
                    false,
                )
            };
            let area = ratatui::layout::Rect::new(0, 0, fixture.width, fixture.height);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            crate::tui::render::draw_text(
                &mut buffer,
                area,
                &ratatui::text::Text::from(lines.clone()),
            );
            let context = format!(
                "status {} width={} max_lines={}",
                fixture.kind, fixture.width, fixture.max_lines
            );
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_eq!(
                    lines.len(),
                    usize::from(fixture.height),
                    "{context}: height"
                );
                assert_eq!(truncated, fixture.truncated, "{context}: truncated");
                crate::tui::render::assert_reference(&buffer, &fixture.expected, &context);
            }))
            .is_err()
            {
                failures.push(context);
            }
        }
        assert!(
            failures.is_empty(),
            "Failed references: {}",
            failures.join(", ")
        );
    }

    #[test]
    fn inner_keys_override_outer_help_and_distinct_action_arguments_remain_visible() {
        let binding = |scope: &str, action: &str, key: &str| Binding {
            scope: scope.into(),
            action: action.into(),
            key: Keys::One(key.into()),
            ..Binding::default()
        };
        let bindings = vec![
            binding("ui", "ui.quit", "q"),
            binding("revisions", "revisions.move_down", "q"),
            binding("revisions", "revisions.move_up", "up"),
        ];
        let groups = groups(
            &[
                Scope {
                    name: "revisions",
                    leak: super::super::bindings::Leak::All,
                    global: false,
                },
                Scope {
                    name: "ui",
                    leak: Leak::All,
                    global: true,
                },
            ],
            &bindings,
        );
        assert_eq!(groups[0].name, "Revisions");
        assert_eq!(groups[0].entries[1].key, "↑");
        assert!(groups[1].entries[0].overridden);
        let (line, truncated) = bar(&groups, 80, &Theme::default());
        assert_eq!(line.to_string(), "q move down • ↑ move up");
        assert!(!truncated);
    }
}
