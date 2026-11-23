use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr as _;

use super::bindings::Binding;
use super::bindings::Leak;
use super::bindings::Scope;
use super::bindings::effective_keys;
use super::bindings::key_matches;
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
        "revisions.evolog.restore",
        "revisions.operation_navigation",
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
        .flat_map(|name| {
            groups(
                &[Scope {
                    name,
                    leak: Leak::None,
                    global: false,
                    excluded_actions: &[],
                }],
                bindings,
            )
            .0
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
    controls: &Controls,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let title = theme.style("status", "", "title", false);
    let shortcut = theme.style("status", "", "shortcut", false);
    let dimmed = theme.style("status", "", "dimmed", false);
    let close_keys = [controls.expand.as_deref(), controls.escape.then_some("esc")]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let close = (!close_keys.is_empty()).then(|| {
        Line::from(vec![
            Span::styled(close_keys.join("/"), shortcut),
            Span::styled(" close help", dimmed),
        ])
    });
    let full = controls.full.as_ref().map(|key| {
        Line::from(vec![
            Span::styled(key.clone(), shortcut),
            Span::styled(" full help", dimmed),
        ])
    });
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
    if let Some(close) = &close {
        lines.push(Line::default());
        lines.push(close.clone());
    }

    if max_lines > 0 && lines.len() > max_lines {
        let reserved = usize::from(close.is_some()) + usize::from(full.is_some());
        lines.truncate(max_lines.saturating_sub(reserved));
        if max_lines > usize::from(close.is_some()) {
            lines.extend(full);
        }
        lines.extend(close);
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

#[derive(Default)]
pub struct Controls {
    expand: Option<String>,
    full: Option<String>,
    escape: bool,
}

pub fn groups(scopes: &[Scope<'_>], bindings: &[Binding]) -> (Vec<Group>, Controls) {
    let mut groups: Vec<Group> = Vec::new();
    let mut previous_scope = None;
    let mut controls = Controls::default();
    for (binding, keys) in effective_keys(bindings, scopes) {
        let scope = binding.scope.trim();
        let action = binding.action.trim();
        let sequence = !binding.seq.as_slice().is_empty();
        let key = keys
            .iter()
            .map(|key| display_key(key))
            .collect::<Vec<_>>()
            .join(if sequence { " " } else { "/" });
        match action {
            "ui.expand_status" if controls.expand.is_none() => {
                controls.expand = Some(if sequence {
                    key.clone()
                } else {
                    display_key(keys[0]).into()
                });
            }
            "ui.open_help" if controls.full.is_none() => {
                controls.full = Some(if sequence {
                    key.clone()
                } else {
                    display_key(keys[0]).into()
                });
            }
            _ => {}
        }

        if !sequence && (action.ends_with(".cancel") || action.ends_with(".close")) {
            let escape = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            );
            controls.escape |= keys.iter().any(|key| key_matches(key, escape));
        }

        if previous_scope != Some(scope) {
            groups.push(Group {
                name: scope_name(scope),
                entries: Vec::new(),
            });
            previous_scope = Some(scope);
        }

        let description = if binding.desc.trim().is_empty() {
            action.rsplit('.').next().unwrap_or("").replace('_', " ")
        } else {
            binding.desc.trim().to_owned()
        };
        groups.last_mut().unwrap().entries.push(Entry {
            key,
            description,
            overridden: false,
        });
    }

    (groups, controls)
}

pub fn bar(
    groups: &[Group],
    width: usize,
    controls: &Controls,
    theme: &Theme,
) -> (Line<'static>, bool) {
    let shortcut = theme.style("status", "", "shortcut", false);
    let dimmed = theme.style("status", "", "dimmed", false);
    let more_width = controls
        .expand
        .as_ref()
        .map_or(0, |key| key.width() + " •  more".width());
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
                if let Some(key) = &controls.expand {
                    spans.extend([
                        Span::styled(" • ", dimmed),
                        Span::styled(key.clone(), shortcut),
                        Span::styled(" more", dimmed),
                    ]);
                }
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
            let fixture_key = |description: &str, fallback: &str| {
                groups
                    .iter()
                    .flat_map(|group| &group.entries)
                    .find(|entry| entry.description == description)
                    .map_or_else(|| fallback.to_owned(), |entry| entry.key.clone())
            };
            let controls = Controls {
                expand: Some(fixture_key("expand status", "?")),
                full: Some(fixture_key("help", "f1")),
                escape: true,
            };
            let (lines, truncated) = if fixture.kind == "bar" {
                let (line, truncated) = bar(&groups, usize::from(fixture.width), &controls, &theme);
                (vec![line], truncated)
            } else {
                (
                    expanded(
                        &groups,
                        usize::from(fixture.width),
                        fixture.max_lines,
                        &controls,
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
        let (groups, controls) = groups(
            &[
                Scope {
                    name: "revisions",
                    leak: super::super::bindings::Leak::All,
                    global: false,
                    excluded_actions: &[],
                },
                Scope {
                    name: "ui",
                    leak: Leak::All,
                    global: true,
                    excluded_actions: &[],
                },
            ],
            &bindings,
        );
        assert_eq!(groups[0].name, "Revisions");
        assert_eq!(groups[0].entries[1].key, "↑");
        assert_eq!(groups.len(), 1);
        let (line, truncated) = bar(&groups, 80, &controls, &Theme::default());
        assert_eq!(line.to_string(), "q move down • ↑ move up");
        assert!(!truncated);
    }
}
