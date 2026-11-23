use std::collections::HashMap;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use jj_lib::revset;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use unicode_width::UnicodeWidthStr as _;

use super::backend;
use super::bindings::Leak;
use super::bindings::Scope;
use super::bookmarks::Bookmark;
use super::bookmarks::{self};
use super::command::Request;
use super::input::Input;
use super::input::{self};
use super::layout::List;
use super::operations::Revision;
use super::overlay::Outcome;
use super::overlay::{self};
use super::render::Display;
use super::theme::Theme;

mod git;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug)]
pub enum Read {
    Remotes,
    Bookmarks,
    LocalBookmarks,
    Movable,
    Selected(usize),
    Deletions,
}

#[derive(Clone, Debug)]
pub enum Hit {
    Remote(usize),
    Item(usize),
    Scroll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    Move,
    Delete,
    Track,
    Untrack,
    Forget,
    Push,
    Fetch,
}

impl Category {
    fn name(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Delete => "delete",
            Self::Track => "track",
            Self::Untrack => "untrack",
            Self::Forget => "forget",
            Self::Push => "push",
            Self::Fetch => "fetch",
        }
    }
}

#[derive(Clone, Debug)]
struct Item {
    title: String,
    category: Category,
    distance: isize,
    request: Request,
    shortcut: &'static str,
    description: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Menu {
    git: Option<git::Git>,
    pub id: u64,
    revision: Revision,
    distances: HashMap<String, isize>,
    remotes: Vec<String>,
    remote: usize,
    bookmarks: Vec<Bookmark>,
    local_bookmarks: Vec<Bookmark>,
    movable: Vec<Bookmark>,
    items: Vec<Item>,
    visible: Vec<usize>,
    cursor: usize,
    category: Option<Category>,
    editing: bool,
    input: Input,
    list: List,
    ensure_visible: bool,
    pub running: bool,
}

impl Menu {
    fn scope(&self) -> &'static str {
        if self.git.is_some() {
            "git"
        } else {
            "bookmarks"
        }
    }

    pub fn new_git(id: u64, revision: Revision, selected: Vec<Revision>) -> Self {
        let mut menu = Self::new(id, revision, &[]);
        menu.git = Some(git::Git::new(selected));
        menu.rebuild();
        menu
    }
    pub fn new(id: u64, revision: Revision, commits: &[String]) -> Self {
        let position = commits
            .iter()
            .position(|commit| *commit == revision.commit)
            .map_or(-1, |i| i as isize);
        Self {
            git: None,
            id,
            revision,
            distances: commits
                .iter()
                .enumerate()
                .map(|(i, commit)| (commit.clone(), i as isize - position))
                .collect(),
            remotes: Vec::new(),
            remote: 0,
            bookmarks: Vec::new(),
            local_bookmarks: Vec::new(),
            movable: Vec::new(),
            items: Vec::new(),
            visible: Vec::new(),
            cursor: 0,
            category: None,
            editing: false,
            input: Input::new("", false),
            list: List::default(),
            ensure_visible: true,
            running: false,
        }
    }

    pub fn requests(&self) -> Vec<(Read, Request)> {
        if let Some(git) = &self.git {
            return git.requests();
        }
        let commit = format!("commit_id(\"{}\")", self.revision.commit);
        vec![
            (Read::Bookmarks, bookmarks::at_commit(&self.revision.commit)),
            (Read::LocalBookmarks, bookmarks::list(Some(&commit), false)),
            (
                Read::Remotes,
                Request::new("remote", ["list", "--ignore-working-copy"]),
            ),
            (
                Read::Movable,
                bookmarks::list(Some(&self.revision.change), true),
            ),
        ]
    }

    pub fn loaded(&mut self, kind: Read, text: &str) {
        match kind {
            Read::Remotes => {
                self.remotes = text
                    .lines()
                    .filter_map(|line| {
                        let (name, _) = line.split_once(' ')?;
                        revset::parse_symbol(name).ok()
                    })
                    .collect();
                self.remote = self.remote.min(self.remotes.len().saturating_sub(1));
            }
            Read::Bookmarks => self.bookmarks = bookmarks::parse(text),
            Read::LocalBookmarks => self.local_bookmarks = bookmarks::parse(text),
            Read::Movable => self.movable = bookmarks::parse(text),
            Read::Selected(index) => {
                if let Some(git) = &mut self.git {
                    git.bookmarks.insert(index, bookmarks::parse(text));
                }
            }
            Read::Deletions => {
                if let Some(git) = &mut self.git {
                    git.load_deletions(text);
                }
            }
        }
        self.rebuild();
    }

    fn rebuild(&mut self) {
        if let Some(git) = &self.git {
            self.items = git.items(
                self.remotes.get(self.remote).map_or("", String::as_str),
                &self.revision,
            );
            self.filter(false);
            return;
        }
        let mut items = Vec::new();
        let distance = |bookmark: &Bookmark| {
            bookmark
                .local
                .as_ref()
                .and_then(|local| local.targets.first())
                .and_then(|target| self.distances.get(target))
                .copied()
                .unwrap_or(isize::MIN)
        };
        for bookmark in &self.movable {
            let Some(local) = &bookmark.local else {
                continue;
            };
            if !local.present || (!bookmark.conflict && local.points_to(&self.revision.commit)) {
                continue;
            }
            let name = &bookmark.name;
            let title = if bookmark.backwards {
                format!("move '{name}' backwards to {}", self.revision.change)
            } else if bookmark.conflict {
                format!("move conflicted '{name}' to {}", self.revision.change)
            } else {
                format!("move '{name}' to {}", self.revision.change)
            };
            items.push(Item {
                description: None,
                title,
                category: Category::Move,
                distance: distance(bookmark),
                request: bookmarks::move_to(
                    &self.revision.change,
                    name,
                    bookmark.backwards || bookmark.conflict,
                ),
                shortcut: if name == "main" || name == "master" {
                    "m"
                } else {
                    ""
                },
            });
        }
        let mut add = |bookmark: &Bookmark, category: Category, remote: Option<&str>| {
            let label = remote.map_or_else(
                || bookmark.name.clone(),
                |remote| format!("{}@{remote}", bookmark.name),
            );
            let mut request = Request::new(
                "bookmark",
                [category.name(), &backend::exact_pattern(&bookmark.name)],
            );
            if let Some(remote) = remote {
                request = request.args(["--remote", &backend::exact_pattern(remote)]);
            }
            items.push(Item {
                description: None,
                title: format!("{} '{label}'", category.name()),
                category,
                distance: distance(bookmark),
                request,
                shortcut: "",
            });
        };
        for bookmark in &self.bookmarks {
            if bookmark
                .local
                .as_ref()
                .is_some_and(|local| local.points_to(&self.revision.commit))
            {
                add(bookmark, Category::Delete, None);
                add(bookmark, Category::Forget, None);
            }

            for remote in &bookmark.remotes {
                if remote.points_to(&self.revision.commit) {
                    let category = if remote.tracked {
                        Category::Untrack
                    } else {
                        Category::Track
                    };
                    add(bookmark, category, Some(&remote.name));
                }
            }
        }

        for bookmark in &self.local_bookmarks {
            if !bookmark
                .local
                .as_ref()
                .is_some_and(|local| local.points_to(&self.revision.commit))
            {
                continue;
            }

            for name in &self.remotes {
                let category = match bookmark.remotes.iter().find(|remote| remote.name == *name) {
                    Some(remote) if remote.present => continue,
                    Some(remote) if remote.tracked => Category::Untrack,
                    _ => Category::Track,
                };
                add(bookmark, category, Some(name));
            }
        }

        items.sort_by(|a, b| {
            a.category.cmp(&b.category).then_with(|| {
                if a.distance == b.distance {
                    a.title.cmp(&b.title)
                } else if a.distance >= 0 && b.distance >= 0 {
                    a.distance.cmp(&b.distance)
                } else {
                    b.distance.cmp(&a.distance)
                }
            })
        });
        self.items = items;
        self.filter(false);
    }

    fn filter(&mut self, reset: bool) {
        let query = self.input.value().trim().to_lowercase();
        self.visible = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                self.category
                    .is_none_or(|category| item.category == category)
                    && item.title.to_lowercase().contains(&query)
            })
            .map(|(i, _)| i)
            .collect();
        if reset || self.cursor >= self.visible.len() {
            self.cursor = 0;
        }
        self.list.start_line = 0;
        self.ensure_visible = true;
    }

    pub fn scopes(&self) -> Vec<Scope<'static>> {
        let mut scopes = Vec::new();
        if self.editing {
            scopes.push(Scope {
                name: if self.git.is_some() {
                    "git.filter"
                } else {
                    "bookmarks.filter"
                },
                leak: Leak::None,
                global: false,
                excluded_actions: &[],
            });
        }
        scopes.push(Scope {
            name: self.scope(),
            leak: if self.editing {
                Leak::None
            } else if self.git.is_some() {
                Leak::Global
            } else {
                Leak::All
            },
            global: false,
            excluded_actions: &[],
        });
        scopes
    }

    fn apply_index(&mut self, index: usize) -> Outcome {
        if self.running {
            return Outcome::Changed;
        }
        let Some(item) = self.visible.get(index).map(|index| &self.items[*index]) else {
            return Outcome::Changed;
        };
        self.running = true;
        Outcome::ExecuteMenu {
            request: item.request.clone(),
            id: self.id,
            close: self.git.is_some(),
        }
    }

    pub fn action(&mut self, name: &str) -> Outcome {
        let action = if name == "ui.cancel" {
            "cancel"
        } else if let Some(action) = name
            .strip_prefix(self.scope())
            .and_then(|name| name.strip_prefix('.'))
        {
            action
        } else {
            return Outcome::Unhandled;
        };
        match action {
            "apply" if self.editing => {
                self.editing = false;
                self.filter(true);
            }
            "apply" => return self.apply_index(self.cursor),
            "cancel"
                if self.editing || self.category.is_some() || !self.input.value().is_empty() =>
            {
                if !self.editing {
                    self.category = None;
                }
                self.editing = false;
                self.input.set("");
                self.filter(true);
            }
            "cancel" => return Outcome::Close(None),
            "filter" => self.editing = true,
            "cycle_remotes" | "cycle_remotes_back" => {
                if self.remotes.is_empty() {
                    return Outcome::Changed;
                }
                self.remote = if action.ends_with("_back") {
                    (self.remote + self.remotes.len() - 1) % self.remotes.len()
                } else {
                    (self.remote + 1) % self.remotes.len()
                };
                self.rebuild();
            }
            "move_up" => {
                self.cursor = self.cursor.saturating_sub(1);
                self.ensure_visible = true;
            }
            "move_down" => {
                self.cursor = (self.cursor + 1).min(self.visible.len().saturating_sub(1));
                self.ensure_visible = true;
            }
            "page_up" | "page_down" => {
                self.list.scroll(if action == "page_up" { -3 } else { 3 });
                self.ensure_visible = false;
            }
            action
                if action.starts_with("bookmark_")
                    || (self.git.is_some() && matches!(action, "push" | "fetch" | "delete")) =>
            {
                let category = match action {
                    "bookmark_move" => Category::Move,
                    "bookmark_delete" => Category::Delete,
                    "bookmark_forget" => Category::Forget,
                    "bookmark_track" => Category::Track,
                    "bookmark_untrack" => Category::Untrack,
                    "push" => Category::Push,
                    "fetch" => Category::Fetch,
                    "delete" => Category::Delete,
                    _ => return Outcome::Unhandled,
                };
                if self.category == Some(category) {
                    if self.git.is_some() && category == Category::Delete {
                        return Outcome::Changed;
                    }
                    let preferred = if self.git.is_some() {
                        let default = Request::new(
                            category.name(),
                            [
                                "--remote",
                                self.remotes.get(self.remote).map_or("", String::as_str),
                            ],
                        );
                        self.visible
                            .iter()
                            .position(|index| self.items[*index].request == default)
                            .unwrap_or(self.cursor)
                    } else {
                        self.visible
                            .iter()
                            .position(|index| !self.items[*index].shortcut.is_empty())
                            .unwrap_or(self.cursor)
                    };
                    return self.apply_index(preferred);
                }
                self.category = Some(category);
                self.filter(true);
            }
            _ => return Outcome::Unhandled,
        }
        Outcome::Changed
    }

    pub fn key(&mut self, key: KeyEvent, width: usize) -> (input::Effect, Outcome) {
        if self.editing {
            let effect = self.input.key(key, width.saturating_sub(10), 1);
            self.filter(false);
            return (effect, Outcome::Changed);
        }
        if self.category.is_some() && key.modifiers == KeyModifiers::empty() {
            if let KeyCode::Char(character) = key.code {
                if let Some(index) = self
                    .visible
                    .iter()
                    .position(|index| self.items[*index].shortcut == character.to_string())
                {
                    return (input::Effect::None, self.apply_index(index));
                }
            }
        }
        (input::Effect::None, Outcome::Unhandled)
    }

    pub fn paste(&mut self, text: &str) {
        if self.editing {
            self.input.insert(text);
            self.filter(false);
        }
    }

    pub fn mouse(&mut self, hit: Hit, delta: isize) -> Outcome {
        match hit {
            Hit::Remote(index) if index < self.remotes.len() => {
                self.remote = index;
                self.rebuild();
            }
            Hit::Item(index) if index < self.visible.len() => {
                self.cursor = index;
                self.ensure_visible = true;
            }
            Hit::Scroll => {
                self.list.scroll(delta);
                self.ensure_visible = false;
            }
            _ => return Outcome::Unhandled,
        }
        Outcome::Changed
    }

    pub fn render<M: Clone>(
        &mut self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        message: impl Fn(Hit) -> M,
    ) {
        let scope = self.scope();
        let frame = overlay::center(
            area,
            usize::from(area.width.min(80).saturating_sub(2)),
            usize::from(area.height.min(40).saturating_sub(2)),
        );
        let content = overlay::border(display, area, frame, scope, theme, 100, false);
        if content.is_empty() {
            return;
        }
        let plain = theme.style(scope, "", "text", false);
        display.fill(content, " ", plain, 101);
        let title = if self.git.is_some() {
            "Git Operations"
        } else {
            "Bookmark Operations"
        };
        display.text(
            Rect::new(content.x, content.y, title.width() as u16, 1),
            Text::styled(title, theme.style(scope, "", "title", false)),
            101,
            false,
        );
        if self.git.is_some() {
            let remote_y = content.y + 2;
            let remote_text = theme.style(scope, "remote", "text", false);
            let mut spans = vec![
                Span::styled(" ", remote_text),
                Span::styled("Remotes: ", theme.style(scope, "remote", "title", false)),
            ];
            let mut x = content.x + 9;
            if self.remotes.is_empty() {
                spans.push(Span::styled(
                    "NO REMOTE FOUND",
                    theme.style(scope, "remote", "error", false),
                ));
            }
            for (index, remote) in self.remotes.iter().enumerate() {
                spans.push(Span::styled(
                    remote.clone(),
                    theme.selection(
                        scope,
                        "remote",
                        if index == self.remote { "" } else { "dimmed" },
                        index == self.remote,
                    ),
                ));
                spans.push(Span::styled(" ", remote_text));
                display.interact(
                    Rect::new(x, remote_y, remote.width() as u16, 1),
                    102,
                    true,
                    false,
                    Some(message(Hit::Remote(index))),
                );
                x = x.saturating_add(remote.width() as u16 + 1);
            }
            if remote_y < content.bottom() {
                display.fill(
                    Rect::new(content.x, remote_y, content.width, 1),
                    " ",
                    remote_text,
                    101,
                );
                let line = Line::from(spans);
                display.text(
                    Rect::new(content.x, remote_y, line.width() as u16, 1),
                    Text::from(line),
                    102,
                    false,
                );
            }
        }

        let filter_offset = if self.git.is_some() { 4 } else { 2 };
        let filter_y = content.y + filter_offset;
        let matched = theme.style(scope, "", "matched", false);
        let filter = if self.editing {
            let (lines, cursor) = self
                .input
                .view(usize::from(content.width.saturating_sub(2)), 1);
            overlay::set_cursor(display, content, content.x + 9 + cursor.0 as u16, filter_y);
            Line::from(vec![
                Span::styled(" Filter: ", theme.style(scope, "input", "matched", false)),
                Span::styled(
                    lines.first().cloned().unwrap_or_default(),
                    theme.style(scope, "input", "text", false),
                ),
            ])
        } else if self.git.is_some() {
            Line::from(vec![
                Span::styled(
                    if self.category.is_some() {
                        " Showing only "
                    } else {
                        " Showing "
                    },
                    plain,
                ),
                Span::styled(self.category.map_or("all", Category::name), matched),
            ])
        } else {
            let mut spans = vec![
                Span::styled(" Showing: ", plain),
                Span::styled(self.category.map_or("all actions", Category::name), matched),
            ];
            if !self.input.value().trim().is_empty() {
                spans.push(Span::styled(" containing ", plain));
                spans.push(Span::styled(
                    format!("\"{}\"", self.input.value().trim()),
                    matched,
                ));
            }
            Line::from(spans)
        };
        let filter = if self.editing {
            filter
        } else {
            super::render::wrap(filter, usize::from(content.width))
                .into_iter()
                .next()
                .unwrap_or_default()
        };
        display.text(
            Rect::new(content.x, filter_y, content.width, 1).intersection(content),
            Text::from(filter),
            101,
            false,
        );
        let list_offset = filter_offset + 2;
        let list = Rect::new(
            content.x,
            content.y + list_offset,
            content.width,
            content.height.saturating_sub(list_offset),
        )
        .intersection(content);
        self.list.layout(
            list,
            &vec![3; self.visible.len()],
            self.ensure_visible.then_some(self.cursor),
        );
        self.ensure_visible = false;
        for visible in &self.list.visible {
            let item = &self.items[self.visible[visible.index]];
            let selected = visible.index == self.cursor;
            let style = theme.selection(scope, "", "text", selected);
            let width = usize::from(list.width.saturating_sub(2));
            if width == 0 {
                continue;
            }
            let truncate = |value: &str| {
                if value.len() > width {
                    format!(
                        "{}…",
                        String::from_utf8_lossy(&value.as_bytes()[..width - 1])
                    )
                } else {
                    value.to_owned()
                }
            };
            let mut title = vec![Span::styled(" ", style)];
            if self.category.is_some() && !item.shortcut.is_empty() {
                title.push(Span::styled(
                    format!("{} ", item.shortcut),
                    theme.selection(scope, "", "shortcut", selected),
                ));
            }
            title.push(Span::styled(truncate(&item.title), style));
            let description = item.description.clone().unwrap_or_else(|| {
                std::iter::once(item.request.command.clone())
                    .chain(
                        item.request
                            .arguments
                            .iter()
                            .map(|arg| arg.to_string_lossy().into_owned()),
                    )
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            let lines = [
                Line::from(title),
                Line::styled(
                    format!(" {} ", truncate(&description)),
                    theme.selection(scope, "", "dimmed", selected),
                ),
                Line::default(),
            ];
            display.fill(visible.area, " ", style, 101);
            display.text(
                visible.area,
                Text::from(
                    lines
                        .into_iter()
                        .skip(visible.line_offset)
                        .collect::<Vec<_>>(),
                ),
                101,
                true,
            );
            display.interact(
                visible.area,
                102,
                true,
                false,
                Some(message(Hit::Item(visible.index))),
            );
        }
        display.interact(list, 101, false, true, Some(message(Hit::Scroll)));
    }
}
