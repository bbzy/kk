use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;

use super::*;

impl App {
    pub(super) fn focus_primary(&mut self) {
        self.split.focused = false;
        self.bookmark_pane.filtering = false;
    }

    pub(super) fn show_preview(&mut self) {
        self.bookmark_pane.hide();
        self.focus_primary();
        self.preview_visible = true;
    }

    pub(super) fn request_bookmark_pane(&mut self) {
        if self.bookmark_pane.visible {
            let (generation, request) = self.bookmark_pane.request();
            self.read(Read::BookmarkPane(generation), request);
        }
    }

    pub(super) fn sync_bookmark_pane(&mut self) {
        let current = self
            .revisions
            .selected()
            .map(|row| row.full_commit_id().to_owned())
            .unwrap_or_default();
        let visible = self
            .revisions
            .rows
            .iter()
            .map(|row| row.full_commit_id().to_owned())
            .collect();
        self.bookmark_pane.sync_context(&current, visible);
    }

    pub(super) fn run_pane_requests(&mut self, requests: Vec<Request>) {
        for request in requests {
            self.next_dialog = self.next_dialog.wrapping_add(1);
            self.effects.push(Effect::Menu {
                id: self.next_dialog,
                request,
                workspace: self.revisions.workspace.clone(),
            });
        }
    }

    fn pane_confirm(&mut self, index: usize) {
        let requests = self.bookmark_pane.confirm_selection(index);
        self.dispatcher.reset();
        self.run_pane_requests(requests);
    }

    pub(super) fn pane_confirmation_key(&mut self, key: KeyEvent) -> bool {
        if !self.bookmark_pane.visible
            || !self.split.focused
            || self.bookmark_pane.confirmation.is_none()
            || self.prompt.is_some()
        {
            return false;
        }
        if super::super::bindings::key_matches("y", key) {
            self.pane_confirm(0);
            true
        } else if super::super::bindings::key_matches("n", key) {
            self.pane_confirm(1);
            true
        } else {
            false
        }
    }

    pub(super) fn pane_action(&mut self, name: &str) -> bool {
        if name == "ui.toggle_bookmark_pane" {
            if self.bookmark_pane.visible {
                self.bookmark_pane.hide();
                self.focus_primary();
            } else {
                self.sync_bookmark_pane();
                self.bookmark_pane.show();
                self.preview_visible = false;
                self.preview_generation = self.preview_generation.wrapping_add(1);
                self.split.focused = true;
                self.request_bookmark_pane();
            }
            self.dispatcher.reset();
            return true;
        }
        let action = if name == "ui.cancel" {
            "cancel"
        } else if let Some(action) = name.strip_prefix("bookmark_pane.") {
            action
                .strip_prefix("confirmation.")
                .or_else(|| action.strip_prefix("filter."))
                .unwrap_or(action)
        } else {
            return false;
        };
        if !self.bookmark_pane.visible || !self.split.focused {
            return false;
        }
        if let Some(dialog) = &mut self.bookmark_pane.confirmation {
            match action {
                "apply" => {
                    let index = dialog.selected;
                    self.pane_confirm(index);
                }
                "cancel" => self.pane_confirm(1),
                "prev" => dialog.selected = dialog.selected.saturating_sub(1),
                "next" => dialog.selected = (dialog.selected + 1).min(1),
                _ => return false,
            }
            return true;
        }
        if self.bookmark_pane.filtering {
            match action {
                "apply" => {
                    self.bookmark_pane.filtering = false;
                    self.bookmark_pane.filter_changed();
                }
                "cancel" => self.bookmark_pane.cancel(),
                _ => return false,
            }
            return true;
        }
        match action {
            "cancel" => {
                self.bookmark_pane.cancel();
                if !self.bookmark_pane.visible {
                    self.focus_primary();
                }
            }
            "move_up" => self.bookmark_pane.move_cursor(-1),
            "move_down" => self.bookmark_pane.move_cursor(1),
            "page_up" => self.bookmark_pane.scroll(-1, true),
            "page_down" => self.bookmark_pane.scroll(1, true),
            "cycle_remotes" => self.bookmark_pane.cycle_remote(1),
            "cycle_remotes_back" => self.bookmark_pane.cycle_remote(-1),
            "toggle_expand" => self.bookmark_pane.toggle_expand(),
            "toggle_select" => self.bookmark_pane.toggle(self.bookmark_pane.cursor),
            "open_filter" => {
                self.bookmark_pane.filtering = true;
                self.bookmark_pane.input.cursor = self.bookmark_pane.input.value().chars().count();
            }
            "edit" | "new" | "push" | "fetch" => self.bookmark_pane.command_confirmation(action),
            "delete" | "forget" | "track" | "untrack" => {
                let selection = self.bookmark_pane.batch_selection();
                if action == "track"
                    && selection
                        .iter()
                        .any(|(_, node)| node.remote.is_none() && !node.deleted)
                {
                    self.read(
                        Read::BookmarkTrack {
                            generation: self.bookmark_pane.generation,
                            selection,
                        },
                        Request::new("remote", ["list", "--ignore-working-copy"]),
                    );
                } else {
                    self.bookmark_pane.batch_confirmation(action, selection, "");
                }
            }
            "apply" | "show_in_revision" => {
                if let Some(node) = self
                    .bookmark_pane
                    .selected()
                    .filter(|node| !node.commit.is_empty())
                {
                    if let Some(index) = self
                        .revisions
                        .rows
                        .iter()
                        .position(|row| row.commit_id == node.commit)
                    {
                        self.focus_primary();
                        self.select(index);
                    } else {
                        self.flash.error(format!(
                            "Bookmark {} is not visible in the current revisions list",
                            node.target()
                        ));
                    }
                }
            }
            "set_revset" => {
                if let Some(node) = self.bookmark_pane.selected() {
                    self.revisions.revset = format!("::{}", node.target());
                    self.refresh(false);
                }
            }
            "rename" => {
                if let Some(node) = self
                    .bookmark_pane
                    .selected()
                    .filter(|node| node.remote.is_none() && !node.deleted)
                {
                    self.finish_overlay(None);
                    self.next_dialog = self.next_dialog.wrapping_add(1);
                    self.bookmark_pane.rename = Some(bookmark_pane::Rename {
                        id: self.next_dialog,
                        name: node.name.clone(),
                    });
                    self.overlay = Some(Overlay::Input(overlay::InputDialog {
                        id: self.next_dialog,
                        title: "Rename bookmark".into(),
                        prompt: "> ".into(),
                        input: Input::new(&node.name, false),
                    }));
                }
            }
            "move" | "create" => {
                let name = if action == "move" {
                    let Some(node) = self.bookmark_pane.selected() else {
                        return true;
                    };
                    if self
                        .bookmark_pane
                        .selected_bookmark()
                        .and_then(|bookmark| bookmark.local.as_ref())
                        .is_none_or(|local| !local.present)
                    {
                        self.flash
                            .error(format!("No local bookmark for {}", node.name));
                        return true;
                    }
                    if node.remote.is_some() {
                        return true;
                    }
                    self.bookmark_pane.selection_hint = Some(node.name.clone());
                    Some(node.name)
                } else {
                    None
                };
                if let Some(revision) = self.current() {
                    self.focus_primary();
                    self.start_operation(Operation::BookmarkTarget(bookmarks::Target {
                        revision,
                        name,
                    }));
                }
            }
            _ => return false,
        }
        self.dispatcher.reset();
        true
    }

    pub(super) fn pane_mouse(
        &mut self,
        hit: bookmark_pane::Hit,
        delta: isize,
        modifiers: KeyModifiers,
    ) {
        if !self.bookmark_pane.visible {
            return;
        }
        self.split.focused = true;
        if let bookmark_pane::Hit::Confirmation(index) = hit {
            self.pane_confirm(index);
            return;
        }
        if self.bookmark_pane.confirmation.is_some() {
            return;
        }
        match hit {
            bookmark_pane::Hit::Pane => {}
            bookmark_pane::Hit::Row(index) => self.bookmark_pane.click(
                index,
                modifiers.contains(KeyModifiers::CONTROL),
                modifiers.contains(KeyModifiers::ALT),
            ),
            bookmark_pane::Hit::Remote(index) => self.bookmark_pane.set_remote(index),
            bookmark_pane::Hit::Scroll => self.bookmark_pane.scroll(delta, false),
            bookmark_pane::Hit::Confirmation(_) => unreachable!(),
        }
        self.dispatcher.reset();
    }
}
