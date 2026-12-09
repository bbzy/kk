use super::*;
use crate::tui::picker::Item;
use crate::tui::picker::Picker;
use crate::tui::picker::Purpose;

impl App {
    pub(super) fn close_diff(&mut self) {
        self.diff_generation = self.diff_generation.wrapping_add(1);
        self.diff = None;
        self.dispatcher.reset();
    }

    pub(super) fn load_diff_file(&mut self, path: Option<String>) {
        let Some(diff) = &mut self.diff else { return };
        let Some(mut request) = diff.request.clone() else {
            return;
        };
        if let Some(path) = &path {
            request = request.arg(backend::file_pattern(path));
        }
        diff.file_generation = diff.file_generation.wrapping_add(1);
        let kind = Read::DiffFile {
            generation: diff.generation,
            file_generation: diff.file_generation,
            path,
        };
        self.read(kind, request);
    }

    pub(super) fn diff_action(&mut self, name: &str) -> bool {
        if name == "ui.cancel" && self.diff.is_some() && self.overlay.is_none() {
            if self.status_expanded {
                self.status_expanded = false;
            } else {
                self.close_diff();
            }

            return true;
        }
        if !matches!(
            name,
            "diff.left"
                | "diff.right"
                | "diff.toggle_wrap"
                | "diff.target_picker"
                | "diff.prev_file"
                | "diff.next_file"
        ) {
            return false;
        }
        let Some(diff) = &mut self.diff else {
            return false;
        };
        match name {
            "diff.left" | "diff.right" => {
                if !diff.view.wrap {
                    let width = diff.view.max_width;
                    diff.view.horizontal_offset = diff
                        .view
                        .horizontal_offset
                        .saturating_add_signed(if name == "diff.left" { -1 } else { 1 })
                        .min(width.saturating_sub(diff.view.area.width.into()));
                }
                return true;
            }
            "diff.toggle_wrap" => {
                diff.view.wrap = !diff.view.wrap;
                diff.view.horizontal_offset = 0;
                return true;
            }
            _ => {}
        }
        if diff.request.is_none() {
            self.flash.message(
                if name == "diff.target_picker" {
                    "File picker is unavailable for this diff"
                } else {
                    "File navigation is unavailable for this diff"
                },
                false,
            );
            return true;
        }
        let files = match &diff.files {
            Ok(Some(files)) if !files.is_empty() => files,
            Ok(Some(_)) => {
                self.flash.message("No files found in diff summary", false);
                return true;
            }
            Ok(None) => {
                self.flash.message(
                    if name == "diff.target_picker" {
                        "File picker is still loading"
                    } else {
                        "File list is still loading"
                    },
                    false,
                );
                return true;
            }
            Err(error) => {
                self.flash.error(error.clone());
                return true;
            }
        };
        if name == "diff.target_picker" {
            let mut items = vec![Item::named("(all files)".into(), "")];
            items.extend(files.iter().map(|file| Item {
                name: file.display.clone(),
                value: file.path.clone(),
                kind: "file",
                ..Item::default()
            }));
            let purpose = Purpose::Diff {
                generation: diff.generation,
            };
            self.finish_overlay(None);
            self.next_dialog = self.next_dialog.wrapping_add(1);
            let mut picker = Picker::new(self.next_dialog, purpose);
            picker.set_group(0, items);
            self.overlay = Some(Overlay::Picker(picker));
        } else {
            let current = diff
                .selected_file
                .as_ref()
                .and_then(|path| files.iter().position(|file| file.path == *path));
            let previous = name == "diff.prev_file";
            let next = match current {
                None if previous => files.len() - 1,
                None => 0,
                Some(index) if previous => (index + files.len() - 1) % files.len(),
                Some(index) => (index + 1) % files.len(),
            };
            let path = files[next].path.clone();
            self.load_diff_file(Some(path));
        }
        true
    }
}
