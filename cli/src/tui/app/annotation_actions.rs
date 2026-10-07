use super::*;
use crate::tui::picker::Picker;
use crate::tui::picker::Purpose;

impl App {
    pub(super) fn annotation_action(&mut self, name: &str) -> bool {
        if name == "revisions.open_annotation" {
            if self.annotation.is_some() {
                return true;
            }
            if let Some(current) = self.current() {
                self.next_dialog = self.next_dialog.wrapping_add(1);
                let mut review = annotation::Review::new(self.next_dialog, current.change.clone());
                let effects = review.load_revision(current.change);
                self.annotation = Some(review);
                self.annotation_effects(effects);
                self.dispatcher.reset();
            }
            return true;
        }
        if name == "ui.cancel" && self.prompt.is_some() {
            return false;
        }
        if let Some(review) = &mut self.annotation {
            if name == "ui.cancel" && self.status_expanded {
                self.status_expanded = false;
                return true;
            }

            if let Some(effects) = review.action(name) {
                self.annotation_effects(effects);
                return true;
            }
        }
        false
    }

    pub(super) fn annotation_effects(&mut self, effects: Vec<annotation::Effect>) {
        let Some(id) = self.annotation.as_ref().map(|review| review.id) else {
            return;
        };
        for effect in effects {
            match effect {
                annotation::Effect::Read(kind, request) => {
                    self.read(Read::Annotation { id, kind }, request)
                }
                annotation::Effect::Picker(purpose, mut items) => {
                    if matches!(purpose, annotation::Pick::File) {
                        for item in &mut items {
                            item.name = jj_lib::file_util::relative_path(
                                &self.working_directory,
                                &self.revisions.workspace.join(&item.value),
                            )
                            .to_string_lossy()
                            .into_owned();
                        }
                    }
                    self.finish_overlay(None);
                    self.next_dialog = self.next_dialog.wrapping_add(1);
                    let mut picker =
                        Picker::new(self.next_dialog, Purpose::Annotation { id, purpose });
                    picker.set_group(0, items);
                    self.overlay = Some(Overlay::Picker(picker));
                }
                annotation::Effect::Copy {
                    version,
                    count,
                    text,
                } => self.effects.push(Effect::CopyAnnotation {
                    id,
                    version,
                    count,
                    text,
                }),
                annotation::Effect::Flash(text) => self.flash.message(text, false),
                annotation::Effect::Close => {
                    self.annotation = None;
                    self.close_count = self.close_count.wrapping_add(1);
                    self.last_closed_applied = false;
                    self.dispatcher.reset();
                }
            }
        }
    }
}
