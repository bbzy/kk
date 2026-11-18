use super::App;
use super::Overlay;
use super::Read;
use crate::tui::workspaces;

impl App {
    pub(super) fn open_workspaces(&mut self) {
        self.finish_overlay(None);
        self.next_dialog = self.next_dialog.wrapping_add(1);
        let selected_commit = self
            .revisions
            .selected()
            .map(|row| row.full_commit_id().to_owned());
        self.overlay = Some(Overlay::Workspaces(workspaces::Dialog::new(
            self.next_dialog,
            selected_commit,
        )));
        self.refresh_workspaces();
    }

    pub(super) fn refresh_workspaces(&mut self) {
        if let Some(Overlay::Workspaces(dialog)) = &mut self.overlay {
            self.next_dialog = self.next_dialog.wrapping_add(1);
            dialog.loading(self.next_dialog);
            self.read(
                Read::Workspaces(self.next_dialog),
                workspaces::list(&self.workspace_template),
            );
        }
    }
}
