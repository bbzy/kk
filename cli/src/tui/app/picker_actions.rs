use super::*;
use crate::tui::picker::Picker;
use crate::tui::picker::Purpose;
use crate::tui::picker::Source;

impl App {
    pub(super) fn picker_action(&mut self, name: &str, args: &toml::Table) -> bool {
        if name.starts_with("revisions.target_picker.") {
            if let Some(Overlay::Picker(picker)) = &mut self.overlay {
                let force = args
                    .get("force")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                let outcome = picker.action(name, force);
                return self.overlay_outcome(outcome);
            }
            return false;
        }
        if matches!(
            name,
            "revisions.rebase.target_picker"
                | "revisions.revert.target_picker"
                | "revisions.duplicate.target_picker"
                | "revisions.squash.target_picker"
                | "revisions.diff_range.target_picker"
        ) {
            if !matches!(
                &self.operation,
                Some(Operation::Rewrite(_) | Operation::Squash(_) | Operation::DiffRange(_))
            ) {
                return false;
            }
            self.finish_overlay(None);
            self.next_dialog = self.next_dialog.wrapping_add(1);
            let id = self.next_dialog;
            let picker = Picker::new(
                id,
                Purpose::Operation {
                    generation: self.operation_generation,
                    from: args.get("target").and_then(toml::Value::as_str) == Some("from"),
                },
            );
            self.overlay = Some(Overlay::Picker(picker));
            self.read(
                Read::Picker {
                    id,
                    source: Source::Bookmarks,
                },
                bookmarks::list(None, false),
            );
            self.read(
                Read::Picker {
                    id,
                    source: Source::Tags,
                },
                Request::new(
                    "tag",
                    [
                        "list",
                        "--template",
                        r#"name ++ "\n""#,
                        "--color",
                        "never",
                        "--ignore-working-copy",
                    ],
                ),
            );
            return true;
        }
        false
    }

    pub(super) fn apply_picked(&mut self, value: String, force: bool) {
        let purpose = match &self.overlay {
            Some(Overlay::Picker(picker)) => picker.purpose.clone(),
            _ => return,
        };
        self.finish_overlay(None);
        match purpose {
            Purpose::Annotation { id, purpose } => {
                if let Some(review) = self.annotation.as_mut().filter(|review| review.id == id) {
                    let effects = review.pick(purpose, value);
                    self.annotation_effects(effects);
                }
            }
            Purpose::Diff { generation } => {
                if self
                    .diff
                    .as_ref()
                    .is_some_and(|diff| diff.generation == generation)
                {
                    if value == "(all files)" {
                        self.load_diff_file(None);
                    } else if self.diff.as_ref().is_some_and(|diff| {
                        diff.files
                            .as_ref()
                            .ok()
                            .and_then(Option::as_ref)
                            .is_some_and(|files| files.iter().any(|file| file.path == value))
                    }) {
                        self.load_diff_file(Some(value));
                    }
                }
            }
            Purpose::Operation { generation, from } if generation == self.operation_generation => {
                let applied = match &mut self.operation {
                    Some(Operation::Rewrite(operation)) => {
                        operation.target_name = Some(value);
                        operation.apply(force)
                    }
                    Some(Operation::Squash(operation)) => {
                        operation.target_name = Some(value);
                        operation.apply(force)
                    }
                    Some(Operation::DiffRange(operation)) => {
                        if from {
                            operation.from_name = Some(value);
                        } else {
                            operation.to_name = Some(value);
                        }
                        operation.has_to = true;
                        operation.apply()
                    }
                    _ => return,
                };
                self.execute(applied);
            }
            _ => {}
        }
    }
}
