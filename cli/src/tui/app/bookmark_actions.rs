use super::*;

impl App {
    fn open_set_bookmark(&mut self, revision: operations::Revision, value: &str) {
        let request = bookmarks::list(Some(&revision.change), true);
        self.start_operation(Operation::SetBookmark(bookmarks::Set::new(revision, value)));
        self.read(
            Read::BookmarkSuggestions(self.operation_generation),
            request,
        );
    }

    pub(super) fn bookmark_action(&mut self, name: &str, args: &toml::Table) -> bool {
        if name == "ui.open_bookmarks" || name == "ui.open_git" {
            if name == "ui.open_bookmarks"
                && self
                    .config
                    .get(&["bookmark", "interactive_bookmark_pane"])
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false)
            {
                return self.pane_action("ui.toggle_bookmark_pane");
            }
            if let Some(row) = self.revisions.selected() {
                let revision = operations::Revision {
                    change: row.change_id.clone(),
                    commit: row.full_commit_id().to_owned(),
                };
                self.finish_overlay(None);
                self.next_dialog = self.next_dialog.wrapping_add(1);
                let commits = self
                    .revisions
                    .rows
                    .iter()
                    .map(|row| row.full_commit_id().to_owned())
                    .collect::<Vec<_>>();
                let menu = if name == "ui.open_git" {
                    super::super::menu::Menu::new_git(
                        self.next_dialog,
                        revision,
                        self.selected_revisions(),
                    )
                } else {
                    super::super::menu::Menu::new(self.next_dialog, revision, &commits)
                };
                for (kind, request) in menu.requests() {
                    self.read(Read::Menu { id: menu.id, kind }, request);
                }
                self.overlay = Some(Overlay::Menu(menu));
            }
            return true;
        }
        if name == "revisions.open_set_bookmark" {
            if let Some(current) = self.current() {
                self.open_set_bookmark(
                    current,
                    args.get("value")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(""),
                );
            }
            return true;
        }
        if name.starts_with("revisions.set_bookmark.") {
            let Some(Operation::SetBookmark(operation)) = &mut self.operation else {
                return false;
            };
            match name {
                "revisions.set_bookmark.apply" => {
                    let request = operation.apply();
                    self.run_simple(request, false, None);
                }
                "revisions.set_bookmark.cancel" => self.cancel_operation(),
                "revisions.set_bookmark.autocomplete"
                | "revisions.set_bookmark.autocomplete_back" => {
                    operation.complete(name.ends_with("_back"));
                }
                _ => return false,
            }
            return true;
        }
        if name.starts_with("revisions.bookmark_target.") {
            let Some(Operation::BookmarkTarget(operation)) = &self.operation else {
                return false;
            };
            match name {
                "revisions.bookmark_target.apply" | "revisions.bookmark_target.force_apply" => {
                    if let Some(bookmark) = &operation.name {
                        let request = bookmarks::move_to(
                            &operation.revision.change,
                            bookmark,
                            name.ends_with("force_apply")
                                || args
                                    .get("force")
                                    .and_then(toml::Value::as_bool)
                                    .unwrap_or(false),
                        );
                        self.run_simple(request, false, None);
                    } else {
                        self.open_set_bookmark(operation.revision.clone(), "");
                    }
                }
                "revisions.bookmark_target.cancel" => self.cancel_operation(),
                _ => return false,
            }
            return true;
        }
        false
    }
}
