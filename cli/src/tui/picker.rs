use std::collections::BTreeMap;

use crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;

use super::fuzzy;
use super::input::Input;
use super::input::{self};
use super::layout::List;
use super::overlay::Outcome;
use super::overlay::{self};
use super::render::Display;
use super::theme::Theme;

#[derive(Clone, Debug, Default)]
pub struct Item {
    pub name: String,
    pub value: String,
    pub kind: &'static str,
    pub(super) aliases: Vec<String>,
    pub(super) commit: String,
}

impl Item {
    pub fn named(name: String, kind: &'static str) -> Self {
        Self {
            value: name.clone(),
            name,
            kind,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug)]
pub enum Purpose {
    Annotation {
        id: u64,
        purpose: super::annotation::model::Pick,
    },
    Operation {
        generation: u64,
        from: bool,
    },
    Diff {
        generation: u64,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum Source {
    Bookmarks,
    Tags,
}

#[derive(Clone, Debug)]
pub enum Hit {
    Row(usize),
    Scroll,
}

#[derive(Clone, Debug)]
pub struct Picker {
    pub id: u64,
    pub purpose: Purpose,
    pub input: Input,
    groups: BTreeMap<u8, Vec<Item>>,
    items: Vec<Item>,
    matches: Vec<fuzzy::Match>,
    cursor: usize,
    list: List,
    ensure_visible: bool,
}

impl Picker {
    pub fn new(id: u64, purpose: Purpose) -> Self {
        Self {
            id,
            purpose,
            input: Input::new("", false),
            groups: BTreeMap::new(),
            items: Vec::new(),
            matches: Vec::new(),
            cursor: 0,
            list: List::default(),
            ensure_visible: true,
        }
    }

    pub fn load(&mut self, source: Source, text: &str) {
        let items = match source {
            Source::Bookmarks => super::bookmarks::parse(text)
                .into_iter()
                .flat_map(|bookmark| {
                    let mut items = Vec::new();
                    let local = bookmark.local.filter(|local| local.present);
                    let mut local_item = local.as_ref().map(|local| Item {
                        commit: local.commit.clone(),
                        ..Item::named(bookmark.name.clone(), "bookmark")
                    });
                    let mut suffixes = Vec::new();
                    for remote in bookmark.remotes.into_iter().filter(|remote| remote.present) {
                        let value = format!("{}@{}", bookmark.name, remote.name);
                        if let Some(item) = &mut local_item
                            && local.as_ref().is_some_and(|local| {
                                !local.commit.is_empty()
                                    && !remote.commit.is_empty()
                                    && local.targets.len() == 1
                                    && local.targets == remote.targets
                            })
                        {
                            suffixes.push(format!("@{}", remote.name));
                            item.aliases.push(value);
                        } else {
                            items.push(Item {
                                commit: remote.commit,
                                ..Item::named(value, "bookmark")
                            });
                        }
                    }
                    if let Some(mut item) = local_item {
                        if !suffixes.is_empty() {
                            item.name = format!("{}({})", item.name, suffixes.join(","));
                        }
                        items.insert(0, item);
                    }
                    items
                })
                .collect(),
            Source::Tags => text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| Item::named(line.into(), "tag"))
                .collect(),
        };
        self.set_group(
            match source {
                Source::Bookmarks => 0,
                Source::Tags => 1,
            },
            items,
        );
    }

    pub fn set_group(&mut self, index: u8, items: Vec<Item>) {
        self.groups.insert(index, items);
        self.items = self.groups.values().flatten().cloned().collect();
        self.search();
    }

    fn search(&mut self) {
        let query = self.input.value();
        self.matches = fuzzy::search(
            &query,
            &self
                .items
                .iter()
                .map(|item| item.name.clone())
                .collect::<Vec<_>>(),
        );
        self.cursor = self
            .exact_alias(&query)
            .unwrap_or_else(|| self.cursor.min(self.matches.len().saturating_sub(1)));
        self.ensure_visible = true;
    }

    fn exact_alias(&self, query: &str) -> Option<usize> {
        self.matches.iter().position(|matched| {
            self.items[matched.index]
                .aliases
                .iter()
                .any(|alias| alias == query)
        })
    }

    pub fn key(&mut self, key: KeyEvent, width: usize) -> input::Effect {
        let previous = self.input.value();
        let effect = self.input.key(key, width.saturating_sub(4).min(76), 1);
        if previous != self.input.value() {
            self.search();
        }
        effect
    }

    pub fn paste(&mut self, text: &str) {
        self.input.insert(text);
        self.search();
    }

    pub fn action(&mut self, action: &str, force: bool) -> Outcome {
        let action = action
            .strip_prefix("revisions.target_picker.")
            .unwrap_or(action);
        match action {
            "apply" | "force_apply" => return self.apply(force || action == "force_apply"),
            "cancel" | "ui.cancel" => return Outcome::Close(None),
            "autocomplete" => {
                if let Some(index) = self.exact_alias(&self.input.value()) {
                    self.cursor = index;
                    self.ensure_visible = true;
                } else {
                    self.move_cursor(1);
                }
            }
            "move_up" | "autocomplete_back" => self.move_cursor(-1),
            "move_down" => self.move_cursor(1),
            _ => return Outcome::Unhandled,
        }
        Outcome::Changed
    }

    fn move_cursor(&mut self, delta: isize) {
        if !self.matches.is_empty() {
            self.cursor =
                (self.cursor as isize + delta).rem_euclid(self.matches.len() as isize) as usize;
            self.ensure_visible = true;
        }
    }

    fn apply(&self, force: bool) -> Outcome {
        let value = self
            .matches
            .get(self.cursor)
            .map(|matched| {
                let item = &self.items[matched.index];
                let query = self.input.value();
                if item.aliases.contains(&query) {
                    query
                } else {
                    item.value.clone()
                }
            })
            .unwrap_or_else(|| self.input.value().trim().to_owned());
        if value.is_empty() {
            Outcome::Changed
        } else {
            Outcome::Pick { value, force }
        }
    }

    pub fn mouse(&mut self, hit: Hit, delta: isize) -> Outcome {
        match hit {
            Hit::Row(index) if index < self.matches.len() => {
                self.cursor = index;
                self.ensure_visible = true;
                self.apply(false)
            }
            Hit::Scroll => {
                self.list.scroll(delta);
                self.ensure_visible = false;
                Outcome::Changed
            }
            _ => Outcome::Unhandled,
        }
    }

    pub fn render<M: Clone>(
        &mut self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        message: impl Fn(Hit) -> M,
    ) {
        let frame = overlay::center(area, 80, 20);
        let content = overlay::border(display, area, frame, "picker", theme, 150, false);
        if content.is_empty() {
            return;
        }
        let text = theme.style("picker", "", "text", false);
        let dimmed = theme.style("picker", "", "dimmed", false);
        let (lines, cursor) = self
            .input
            .view(usize::from(content.width.saturating_sub(2)), 1);
        display.text(
            Rect {
                height: 1,
                ..content
            },
            Text::from(Line::from(vec![
                Span::styled("> ", dimmed),
                Span::styled(lines.first().cloned().unwrap_or_default(), text),
            ])),
            151,
            true,
        );
        display.cursor = Some((
            content
                .x
                .saturating_add(2 + cursor.0 as u16)
                .min(content.right() - 1),
            content.y,
        ));
        let area = Rect {
            y: content.y + 1,
            height: content.height - 1,
            ..content
        };
        let visible = self
            .list
            .layout(
                area,
                &vec![1; self.matches.len()],
                self.ensure_visible.then_some(self.cursor),
            )
            .to_owned();
        self.ensure_visible = false;
        for row in visible {
            let selected = row.index == self.cursor;
            let matched = &self.matches[row.index];
            let item = &self.items[matched.index];
            let style = theme.selection(
                "picker",
                "",
                if selected { "text" } else { "bookmark" },
                selected,
            );
            let selected_style = theme.selection("picker", "", "", selected);
            let matched_style = theme.selection("picker", "", "matched", selected);
            if selected {
                display.fill(row.area, " ", selected_style, 150);
            }
            display.text(
                Rect::new(row.area.x, row.area.y, 8, 1),
                Text::styled(
                    format!("{:>8}", item.kind),
                    theme.selection("picker", "", "dimmed", selected),
                ),
                151,
                false,
            );
            let mut spans = item
                .name
                .char_indices()
                .map(|(index, character)| {
                    Span::styled(
                        character.to_string(),
                        if matched.offsets.contains(&index) {
                            matched_style
                        } else {
                            style
                        },
                    )
                })
                .collect::<Vec<_>>();
            if !item.commit.is_empty() {
                spans.push(Span::styled(
                    format!("   {}", item.commit),
                    theme.selection("picker", "", "dimmed", selected),
                ));
            }
            let name = Line::from(spans);
            display.text(
                Rect::new(
                    row.area.x + 9,
                    row.area.y,
                    name.width()
                        .min(usize::from(row.area.width.saturating_sub(9)))
                        as u16,
                    1,
                ),
                Text::from(name),
                151,
                true,
            );
            display.interact(
                row.area,
                152,
                true,
                false,
                Some(message(Hit::Row(row.index))),
            );
        }
        display.interact(area, 152, false, true, Some(message(Hit::Scroll)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_cells_match_go_reference_including_blending_and_narrow_windows() {
        #[derive(serde::Deserialize, Debug)]
        struct Fixture {
            width: u16,
            height: u16,
            theme: String,
            filter: String,
            expected: String,
        }
        let fixtures: Vec<Fixture> =
            serde_json::from_str(include_str!("assets/picker.json")).unwrap();
        for fixture in fixtures {
            let mut theme = Theme::parse(&fixture.theme, true).unwrap();
            theme.background_blend = 0.4;
            theme.terminal.background = Some(crate::tui::theme::colors::Rgb([16; 3]));
            let mut picker = Picker::new(1, Purpose::Diff { generation: 1 });
            picker.set_group(
                0,
                ["one", "two 界", "three longer option"]
                    .into_iter()
                    .map(|name| Item::named(name.into(), "bookmark"))
                    .collect(),
            );
            picker.cursor = 1;
            if !fixture.filter.is_empty() {
                picker.paste(&fixture.filter);
            }
            let area = Rect::new(0, 0, fixture.width, fixture.height);
            let mut display = Display::default();
            picker.render(&mut display, area, &theme, |_| ());
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            display.render(&mut buffer).unwrap();
            crate::tui::render::assert_reference(
                &buffer,
                &fixture.expected,
                &format!("{fixture:?}"),
            );
        }
    }

    #[test]
    fn loading_keeps_query_and_source_order_and_accepts_freeform_revsets() {
        let mut picker = Picker::new(1, Purpose::Diff { generation: 1 });
        picker.paste("topic");
        picker.load(Source::Tags, "topic-tag\nother\n");
        picker.set_group(0, vec![Item::named("topic".into(), "bookmark")]);
        assert_eq!(picker.input.value(), "topic");
        assert_eq!(
            picker.action("revisions.target_picker.apply", true),
            Outcome::Pick {
                value: "topic".into(),
                force: true
            }
        );
        picker.action("revisions.target_picker.move_up", false);
        assert_eq!(
            picker.action("revisions.target_picker.apply", false),
            Outcome::Pick {
                value: "topic-tag".into(),
                force: false
            }
        );
        picker.input.set("");
        picker.paste(" ancestors(@) ");
        assert_eq!(
            picker.action("revisions.target_picker.apply", false),
            Outcome::Pick {
                value: "ancestors(@)".into(),
                force: false
            }
        );
    }
}
