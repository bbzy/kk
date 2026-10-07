use std::time::Instant;

use super::*;

impl App {
    pub fn tick(&mut self, now: Instant) -> bool {
        let changed = self.flash.tick(now);
        if self.files.as_mut().is_some_and(|files| files.ready(now)) {
            self.apply_file_preview();
            return true;
        }
        changed
    }

    pub(super) fn update_file_query(&mut self) {
        if let (Some(files), Some(prompt)) = (&mut self.files, &self.prompt) {
            if prompt.kind == PromptKind::Files && files.query != prompt.input.value() {
                files.search(&prompt.input.value());
            }
        }
    }

    fn apply_file_preview(&mut self) {
        if let Some(files) = &self.files {
            self.revisions.revset = files.revset();
            if files.live {
                self.show_preview();
            }
            self.refresh(false);
            self.request_preview();
        }
    }

    pub(super) fn file_action(&mut self, name: &str) -> bool {
        if name == "ui.file_search_toggle" {
            if let Some(current) = self.current() {
                self.next_dialog = self.next_dialog.wrapping_add(1);
                self.files = Some(super::super::file_search::Files::new(
                    self.next_dialog,
                    current.clone(),
                    self.revisions.revset.clone(),
                ));
                self.set_prompt(Some(Prompt::new(PromptKind::Files, "")));
                self.read(
                    Read::Files(self.next_dialog),
                    backend::files(&current.change),
                );
                self.dispatcher.reset();
            }
            return true;
        }
        let action = if name == "ui.cancel" {
            "cancel"
        } else if let Some(action) = name.strip_prefix("file_search.") {
            action
        } else {
            return false;
        };
        let Some(files) = &mut self.files else {
            return false;
        };
        match action {
            "cancel" | "apply" => {
                let revset = if action == "cancel" {
                    files.original_revset.clone()
                } else {
                    files.revset()
                };
                if action == "apply" {
                    if let Some(path) = files.selected() {
                        self.histories.append("rev file", true, path.into());
                    }
                }
                self.files = None;
                self.set_prompt(None);
                self.dispatcher.reset();
                self.revisions.revset = revset;
                self.refresh(false);
            }
            "toggle" => {
                files.toggle();
                self.apply_file_preview();
            }
            "move_up" | "move_down" if files.live => {
                self.select(
                    self.revisions
                        .cursor
                        .saturating_add_signed(if action == "move_up" { -1 } else { 1 }),
                );
            }
            "move_up" | "move_down" => files.move_cursor(if action == "move_up" { 1 } else { -1 }),
            "page_up" | "page_down" | "preview_half_page_up" | "preview_half_page_down" => {
                if files.live {
                    let page = self.preview.area.height as isize;
                    let delta = if action.contains("half") {
                        page / 2
                    } else {
                        page
                    };
                    self.preview.scroll(if action.ends_with("up") {
                        -delta
                    } else {
                        delta
                    });
                }
            }
            "edit" => {
                if let Some(path) = files.selected() {
                    let path = self.revisions.workspace.join(path);
                    let path = path.to_string_lossy();
                    let Some(editor) = default_editor() else {
                        self.flash
                            .error("No editor found. Please set $EDITOR or $VISUAL");
                        return true;
                    };
                    match shlex::try_quote(&path) {
                        Ok(path) => self.effects.push(Effect::Shell {
                            command: format!("{editor} {path}"),
                            workspace: self.revisions.workspace.clone(),
                        }),
                        Err(error) => self.flash.error(error.to_string()),
                    }
                }
            }
            _ => return false,
        }
        true
    }
}

fn default_editor() -> Option<String> {
    for name in ["EDITOR", "VISUAL"] {
        if let Ok(value) = std::env::var(name) {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    for name in ["nano", "vim", "vi", "notepad.exe"] {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(name);
            let Ok(metadata) = std::fs::metadata(&candidate) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if metadata.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            return shlex::try_quote(&candidate.to_string_lossy())
                .ok()
                .map(|value| value.into_owned());
        }
    }
    None
}
