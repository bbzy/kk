use std::collections::HashSet;

use super::bookmarks::Bookmark;
use super::bookmarks::Remote;
use super::bookmarks::{self};
use super::command::Request;
use super::input::Input;
use super::layout::List;

mod actions;
#[cfg(test)]
mod tests;
mod view;

#[derive(Clone, Debug)]
pub enum Hit {
    Pane,
    Row(usize),
    Remote(usize),
    Scroll,
    Confirmation(usize),
}

#[derive(Clone, Debug)]
pub struct Node {
    pub name: String,
    pub remote: Option<String>,
    pub commit: String,
    pub tracked: bool,
    pub deleted: bool,
    pub conflict: bool,
}

impl Node {
    pub fn target(&self) -> String {
        match &self.remote {
            Some(remote) => format!("{}@{remote}", self.name),
            None => self.name.clone(),
        }
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.name.to_lowercase().contains(query)
            || self.target().to_lowercase().contains(query)
            || self.commit.to_lowercase().contains(query)
            || (self.deleted && "deleted".contains(query))
    }
}

#[derive(Clone, Debug)]
struct Row {
    bookmark: usize,
    remote: Option<usize>,
    child: bool,
    expandable: bool,
}

#[derive(Clone, Debug)]
pub struct Confirmation {
    pub message: String,
    pub requests: Vec<Request>,
    pub selected: usize,
}

#[derive(Clone, Debug)]
pub struct Rename {
    pub id: u64,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Pane {
    pub visible: bool,
    pub generation: u64,
    bookmarks: Vec<Bookmark>,
    rows: Vec<Row>,
    expanded: HashSet<String>,
    checked: HashSet<String>,
    remotes: Vec<String>,
    remote: usize,
    pub cursor: usize,
    list: List,
    ensure_visible: bool,
    list_height: usize,
    pub input: Input,
    pub filtering: bool,
    pub confirmation: Option<Confirmation>,
    pub rename: Option<Rename>,
    pub selection_hint: Option<String>,
    current_commit: String,
    visible_commits: Vec<String>,
}

impl Pane {
    pub fn new() -> Self {
        Self {
            visible: false,
            generation: 0,
            bookmarks: Vec::new(),
            rows: Vec::new(),
            expanded: HashSet::new(),
            checked: HashSet::new(),
            remotes: vec!["all".into(), "local".into()],
            remote: 0,
            cursor: 0,
            list: List::default(),
            ensure_visible: true,
            list_height: 8,
            input: Input::new("", false),
            filtering: false,
            confirmation: None,
            rename: None,
            selection_hint: None,
            current_commit: String::new(),
            visible_commits: Vec::new(),
        }
    }

    pub fn show(&mut self) {
        self.visible = true;
        self.cursor = 0;
        self.list = List::default();
        self.ensure_visible = true;
        self.checked.clear();
        self.confirmation = None;
        self.selection_hint = None;
        self.filtering = false;
    }

    pub fn hide(&mut self) {
        self.visible = false;
        self.confirmation = None;
        self.checked.clear();
        self.filtering = false;
    }

    pub fn request(&mut self) -> (u64, Request) {
        self.generation = self.generation.wrapping_add(1);
        (self.generation, bookmarks::list(None, false))
    }

    pub fn scope(&self) -> &'static str {
        if self.confirmation.is_some() {
            "bookmark_pane.confirmation"
        } else if self.filtering {
            "bookmark_pane.filter"
        } else {
            "bookmark_pane"
        }
    }

    pub fn load(&mut self, text: &str) {
        let selected = self
            .selection_hint
            .take()
            .or_else(|| self.selected().map(|n| n.target()));
        self.bookmarks = bookmarks::parse(text);
        self.sort();
        let valid: HashSet<_> = self
            .all_nodes()
            .into_iter()
            .map(|(_, node)| node.target())
            .collect();
        self.checked.retain(|target| valid.contains(target));
        self.rebuild();
        if let Some(target) = selected {
            self.select_target(&target);
        }
    }

    pub fn sync_context(&mut self, current: &str, visible: Vec<String>) {
        if self.current_commit == current && self.visible_commits == visible {
            return;
        }
        let target = self.selected().map(|node| node.target());
        let start_line = self.list.start_line;
        self.current_commit = current.into();
        self.visible_commits = visible;
        self.sort();
        self.rebuild();
        if let Some(target) = target {
            self.select_target(&target);
        }
        self.list.start_line = start_line;
    }

    fn sort(&mut self) {
        let position = self
            .visible_commits
            .iter()
            .position(|id| id == &self.current_commit);
        let rank = |bookmark: &Bookmark| match &bookmark.local {
            Some(local) if local.present => 0,
            Some(_) => 1,
            None => 2,
        };
        let distance = |bookmark: &Bookmark| {
            let index = bookmark
                .local
                .as_ref()
                .filter(|local| !local.commit.is_empty())
                .and_then(|local| local.targets.first())
                .and_then(|target| self.visible_commits.iter().position(|id| id == target));
            match index.filter(|_| !self.current_commit.is_empty()) {
                Some(index) => index as i64 - position.map_or(-1, |index| index as i64),
                None => i64::from(i32::MIN),
            }
        };
        let order = |distance: i64| {
            if distance >= 0 {
                (0, distance)
            } else {
                (1, -distance)
            }
        };
        self.bookmarks.sort_by(|a, b| {
            rank(a)
                .cmp(&rank(b))
                .then_with(|| order(distance(a)).cmp(&order(distance(b))))
                .then_with(|| a.name.cmp(&b.name))
        });
        let active = self.remotes[self.remote].clone();
        self.remotes = vec!["all".into(), "local".into()];
        for bookmark in &self.bookmarks {
            for remote in &bookmark.remotes {
                if !self.remotes.contains(&remote.name) {
                    self.remotes.push(remote.name.clone());
                }
            }
        }
        self.remote = self
            .remotes
            .iter()
            .position(|name| name == &active)
            .unwrap_or(0);
    }

    fn node(bookmark: &Bookmark, remote: &Remote, is_remote: bool) -> Node {
        Node {
            name: bookmark.name.clone(),
            remote: is_remote.then(|| remote.name.clone()),
            commit: remote.commit.clone(),
            tracked: remote.tracked,
            deleted: !remote.present,
            conflict: bookmark.conflict,
        }
    }

    fn row_node(&self, row: &Row) -> Node {
        let bookmark = &self.bookmarks[row.bookmark];
        let remote = row.remote.map_or_else(
            || bookmark.local.as_ref().unwrap(),
            |i| &bookmark.remotes[i],
        );
        Self::node(bookmark, remote, row.remote.is_some())
    }

    fn all_nodes(&self) -> Vec<(usize, Node)> {
        self.bookmarks
            .iter()
            .enumerate()
            .flat_map(|(i, bookmark)| {
                bookmark
                    .local
                    .iter()
                    .map(move |remote| (i, Self::node(bookmark, remote, false)))
                    .chain(
                        bookmark
                            .remotes
                            .iter()
                            .map(move |remote| (i, Self::node(bookmark, remote, true))),
                    )
            })
            .collect()
    }

    pub fn selected(&self) -> Option<Node> {
        self.rows.get(self.cursor).map(|row| self.row_node(row))
    }

    pub fn selected_bookmark(&self) -> Option<&Bookmark> {
        self.rows
            .get(self.cursor)
            .map(|row| &self.bookmarks[row.bookmark])
    }

    pub fn select_target(&mut self, target: &str) {
        if let Some(index) = self
            .rows
            .iter()
            .position(|row| self.row_node(row).target() == target)
        {
            self.cursor = index;
            self.ensure_visible = true;
        }
    }

    pub fn rebuild(&mut self) {
        let query = self.input.value().trim().to_lowercase();
        let filter = self.remotes[self.remote].as_str();
        self.rows.clear();
        for (index, bookmark) in self.bookmarks.iter().enumerate() {
            let local = bookmark
                .local
                .as_ref()
                .map(|remote| Self::node(bookmark, remote, false));
            let remotes: Vec<_> = bookmark
                .remotes
                .iter()
                .map(|remote| Self::node(bookmark, remote, true))
                .collect();
            if filter == "local" {
                if local.as_ref().is_some_and(|node| node.matches(&query)) {
                    self.rows.push(Row {
                        bookmark: index,
                        remote: None,
                        child: false,
                        expandable: false,
                    });
                }
            } else if filter != "all" {
                for (i, node) in remotes.iter().enumerate() {
                    if node.remote.as_deref() == Some(filter) && node.matches(&query) {
                        self.rows.push(Row {
                            bookmark: index,
                            remote: Some(i),
                            child: false,
                            expandable: false,
                        });
                    }
                }
            } else if let Some(local) = local {
                if !local.matches(&query) && !remotes.iter().any(|node| node.matches(&query)) {
                    continue;
                }
                self.rows.push(Row {
                    bookmark: index,
                    remote: None,
                    child: false,
                    expandable: !remotes.is_empty(),
                });
                if self.expanded.contains(&bookmark.name) {
                    for (i, node) in remotes.iter().enumerate() {
                        if local.matches(&query) || node.matches(&query) {
                            self.rows.push(Row {
                                bookmark: index,
                                remote: Some(i),
                                child: true,
                                expandable: false,
                            });
                        }
                    }
                }
            } else {
                for (i, node) in remotes.iter().enumerate() {
                    if node.matches(&query) {
                        self.rows.push(Row {
                            bookmark: index,
                            remote: Some(i),
                            child: false,
                            expandable: false,
                        });
                    }
                }
            }
        }
        let current = &self.current_commit;
        let bookmarks = &self.bookmarks;
        self.rows.sort_by_key(|row| {
            let bookmark = &bookmarks[row.bookmark];
            let related = if filter == "all" && bookmark.local.is_some() {
                bookmark
                    .local
                    .iter()
                    .chain(&bookmark.remotes)
                    .any(|reference| reference.points_to(current))
            } else if let Some(index) = row.remote {
                bookmark.remotes[index].points_to(current)
            } else {
                bookmark
                    .local
                    .as_ref()
                    .is_some_and(|local| local.points_to(current))
            };
            !related
        });

        if self.cursor >= self.rows.len() {
            self.cursor = 0;
        }
        self.list.start_line = 0;
    }

    pub fn filter_changed(&mut self) {
        self.cursor = 0;
        self.rebuild();
        self.ensure_visible = true;
    }

    pub fn cycle_remote(&mut self, delta: isize) {
        self.set_remote(
            (self.remote as isize + delta).rem_euclid(self.remotes.len() as isize) as usize,
        );
    }

    pub fn set_remote(&mut self, index: usize) {
        if index < self.remotes.len() {
            self.remote = index;
            self.filter_changed();
        }
    }

    pub fn move_cursor(&mut self, delta: isize) {
        self.cursor = self
            .cursor
            .saturating_add_signed(delta)
            .min(self.rows.len().saturating_sub(1));
        self.ensure_visible = true;
    }

    pub fn scroll(&mut self, delta: isize, page: bool) {
        self.list.scroll(
            delta
                * if page {
                    self.list_height.max(1) as isize
                } else {
                    1
                },
        );
        self.ensure_visible = false;
    }

    pub fn toggle_expand(&mut self) {
        if let Some(row) = self.rows.get(self.cursor).filter(|row| row.expandable) {
            let target = self.bookmarks[row.bookmark].name.clone();
            if !self.expanded.remove(&target) {
                self.expanded.insert(target.clone());
            }
            self.rebuild();
            self.select_target(&target);
        }
    }

    pub fn toggle(&mut self, index: usize) {
        if let Some(row) = self.rows.get(index) {
            let target = self.row_node(row).target();
            if !self.checked.remove(&target) {
                self.checked.insert(target);
            }
        }
    }

    pub fn click(&mut self, index: usize, control: bool, alt: bool) {
        if index >= self.rows.len() || self.confirmation.is_some() {
            return;
        }
        if alt {
            for i in self.cursor.min(index)..=self.cursor.max(index) {
                self.toggle(i);
            }
        } else if control {
            self.toggle(index);
        }
        self.cursor = index;
        self.ensure_visible = true;
    }

    pub fn cancel(&mut self) {
        if self.confirmation.take().is_some() {
            return;
        }
        if self.filtering || !self.input.value().trim().is_empty() {
            self.filtering = false;
            self.input.set("");
            self.filter_changed();
        } else if !self.checked.is_empty() {
            self.checked.clear();
        } else {
            self.hide();
        }
    }
}
