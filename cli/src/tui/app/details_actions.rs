use crossterm::event::KeyEvent;

use super::*;
use crate::tui::bindings::key_matches;
use crate::tui::details::Action;
use crate::tui::details::Details;
use crate::tui::details::Filter;

impl App {
    pub fn opening_details(&self) -> bool {
        matches!(&self.operation, Some(Operation::Details(details)) if details.opening.is_some())
    }

    pub(super) fn fail_details_opening(&mut self) {
        if self.opening_details() {
            self.close_operation();
        }
    }

    pub(super) fn update_details_from_history(&mut self) {
        let Some(Operation::Details(details)) = &self.operation else {
            self.request_preview();
            return;
        };
        if matches!(
            details.opening,
            Some(details::Opening::Snapshot | details::Opening::Files)
        ) {
            return;
        }
        let change = details.revision.change.clone();
        let index = self
            .revisions
            .rows
            .iter()
            .position(|row| row.change_id == change);
        let Some(index) = index else {
            if self.revisions.has_more() {
                self.more_history();
                return;
            }
            self.fail_details_opening();
            self.flash
                .error("Revision is no longer available after synchronization");
            return;
        };
        let row = &self.revisions.rows[index];
        let revision = operations::Revision {
            change: row.change_id.clone(),
            commit: row.commit_id.clone(),
        };
        if let Some(Operation::Details(details)) = &mut self.operation {
            if details.opening == Some(details::Opening::History) || details.revision != revision {
                details.revision = revision;
                if details.opening.is_some() {
                    details.opening = Some(details::Opening::Files);
                    self.revisions.cursor = index;
                    self.ensure_visible = true;
                }
                self.request_details();
            }
        }
    }

    pub(super) fn request_details(&mut self) {
        if let Some(Operation::Details(details)) = &mut self.operation {
            if matches!(
                details.opening,
                Some(details::Opening::Snapshot | details::Opening::History)
            ) {
                return;
            }
            details.generation = details.generation.wrapping_add(1);
            let kind = Read::Details {
                operation: self.operation_generation,
                generation: details.generation,
            };
            let request = backend::status(&details.revision.commit);
            self.read(kind, request);
        }
    }

    pub(super) fn details_action(&mut self, name: &str, args: &toml::Table) -> bool {
        if name == "revisions.open_details" {
            if let Some(current) = self.current() {
                self.start_operation(Operation::Details(Details::new(current)));
                if let Some(Operation::Details(details)) = &mut self.operation {
                    details.opening = Some(details::Opening::Snapshot);
                }
                if !self.revisions.syncing() {
                    self.snapshot();
                }
            }
            return true;
        }
        let Some(action) = name.strip_prefix("revisions.details.") else {
            return false;
        };
        let Some(Operation::Details(details)) = &mut self.operation else {
            return true;
        };
        let page = details
            .list
            .visible
            .first()
            .zip(details.list.visible.last())
            .map_or(1, |(first, last)| {
                last.index.saturating_sub(first.index + 1).max(1)
            }) as isize;
        match action {
            "move_up" => details.navigate(-1),
            "move_down" => details.navigate(1),
            "page_up" => details.navigate(-page),
            "page_down" => details.navigate(page),
            "cancel" => {
                if self.status_expanded && self.overlay.is_none() {
                    self.status_expanded = false;
                    return true;
                }
                self.close_operation();
                self.request_preview();
                return true;
            }
            "refresh" => {
                details.opening = Some(details::Opening::Snapshot);
                details.refresh_after_snapshot = false;
                if !self.revisions.syncing() {
                    self.snapshot();
                }
                return true;
            }
            "filter" => {
                details.filter = Filter::Editing;
                details.filter_changed();
            }
            "filter_apply" => {
                if details.input.value().trim().is_empty() {
                    details.clear_filter();
                } else {
                    details.filter = Filter::Applied;
                }
            }
            "filter_cancel" => details.clear_filter(),
            "toggle_select" => {
                details.toggle();
                details.navigate(1);
            }
            "invert_selection" => details.invert(),
            "select_file" => {
                if let Some(file) = args.get("file").and_then(toml::Value::as_str) {
                    if let Some(file) = details
                        .files
                        .iter_mut()
                        .find(|candidate| candidate.path == file)
                    {
                        file.selected = true;
                    }
                }
            }
            "diff" => {
                if let Some(file) = details.current() {
                    let request = backend::diff(&details.revision.change, &[file.path.clone()]);
                    self.read(Read::Diff, request);
                }
                return true;
            }
            "split" | "split_parallel" => details.confirm(Action::Split {
                parallel: action == "split_parallel",
            }),
            "restore" => details.confirm(Action::Restore),
            "absorb" => details.confirm(Action::Absorb),
            "squash" => {
                let files = details.selected(true);
                if !files.is_empty() {
                    let revision = details.revision.clone();
                    let operation =
                        operations::Squash::new(vec![revision.change.clone()], revision, files);
                    self.start_operation(Operation::Squash(operation));
                }
            }
            "revisions_changing_file" => {
                if let Some(file) = details.current() {
                    self.revisions.revset = format!("files({})", backend::file_pattern(&file.path));
                    self.close_operation();
                    self.refresh(false);
                }
            }
            "confirmation.cancel" => details.confirmation = None,
            "confirmation.prev" | "confirmation.next" => {
                if let Some(confirmation) = &mut details.confirmation {
                    let delta = if action.ends_with("prev") { -1 } else { 1 };
                    confirmation.selected = confirmation
                        .selected
                        .saturating_add_signed(delta)
                        .min(confirmation.options().len() - 1);
                }
            }
            "confirmation.apply" | "confirmation.force_apply" => {
                if let Some(confirmation) = &details.confirmation {
                    let selected = confirmation.selected;
                    self.apply_details_confirmation(selected);
                }
            }
            _ => return false,
        }
        self.ensure_visible = true;
        self.request_preview();
        true
    }

    pub(super) fn details_confirmation_key(&mut self, key: KeyEvent) -> bool {
        let Some(Operation::Details(details)) = &self.operation else {
            return false;
        };
        let Some(confirmation) = &details.confirmation else {
            return false;
        };
        let option = if key_matches("y", key) {
            Some(0)
        } else if key_matches("i", key) && confirmation.action != Action::Absorb {
            Some(1)
        } else if key_matches("n", key) {
            Some(confirmation.options().len() - 1)
        } else {
            None
        };
        if let Some(index) = option {
            self.apply_details_confirmation(index);
            return true;
        }
        false
    }

    pub(super) fn apply_details_confirmation(&mut self, index: usize) {
        let Some(Operation::Details(details)) = &mut self.operation else {
            return;
        };
        let Some(confirmation) = &details.confirmation else {
            return;
        };
        if index >= confirmation.options().len() - 1 {
            details.confirmation = None;
            return;
        }
        let interactive = index == 1;
        let (request, terminal, keep_operation) = match confirmation.action {
            Action::Split { parallel } => (
                backend::split(
                    &details.revision.change,
                    &confirmation.files,
                    parallel,
                    interactive,
                ),
                true,
                false,
            ),
            Action::Restore => (
                backend::restore(&details.revision.change, &confirmation.files, interactive),
                interactive,
                !interactive,
            ),
            Action::Absorb => (
                backend::absorb(&details.revision.change, &[], &confirmation.files),
                false,
                true,
            ),
        };
        let select = Some(details.revision.change.clone());
        self.execute(Applied {
            request,
            interactive: terminal,
            select,
            display_diff: false,
            keep_operation,
            on_success: None,
        });
    }
}
