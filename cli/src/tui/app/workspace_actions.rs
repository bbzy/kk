use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;

use super::App;
use super::Overlay;
use super::Read;
use crate::tui::backend;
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

    pub(super) fn continue_workspace_jump(&mut self) {
        if self.revisions.loading {
            return;
        }
        let Some((commit, parents)) = self.workspace_jump.take() else {
            return;
        };
        let index = |id: &str| {
            self.revisions
                .rows
                .iter()
                .position(|row| row.full_commit_id() == id)
        };
        if let Some(index) = index(&commit) {
            self.select(index);
        } else if let Some(index) = parents.first().and_then(|parent| index(parent)) {
            // History is child-first, so a loaded parent also rules out a later exact match.
            self.select(index);
        } else if self.revisions.has_more() {
            self.workspace_jump = Some((commit, parents));
            self.more_history();
        } else if let Some(index) = parents.iter().find_map(|parent| index(parent)) {
            self.select(index);
        } else if parents.is_empty() || self.revisions.rows.is_empty() {
            self.no_workspace_ancestor();
        } else {
            self.read_workspace_ancestors(commit, parents, true);
        }
    }

    fn read_workspace_ancestors(&mut self, commit: String, parents: Vec<String>, bounded: bool) {
        // Most filtered workspaces are only a few generations from the displayed graph.
        let ancestors = if bounded {
            format!("ancestors({commit}, 8)")
        } else {
            format!("::{commit}")
        };
        let request = backend::query(
            &ancestors,
            r#"commit_id ++ " " ++ parents.map(|p| stringify(p.commit_id())).join(" ") ++ "\n""#,
        );
        self.workspace_jump = Some((commit, parents));
        self.read(
            Read::WorkspaceAncestors {
                dialog: self.next_dialog,
                bounded,
            },
            request,
        );
    }

    pub(super) fn select_workspace_ancestor(&mut self, graph: &str, bounded: bool) {
        let Some((commit, direct_parents)) = self.workspace_jump.take() else {
            return;
        };
        let visible: HashMap<_, _> = self
            .revisions
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| (row.full_commit_id(), index))
            .collect();
        let parents: HashMap<_, _> = graph
            .lines()
            .filter_map(|line| line.split_once(' '))
            .collect();
        let mut pending = VecDeque::from([commit.as_str()]);
        let mut visited = HashSet::from([commit.as_str()]);
        let mut truncated = false;
        while let Some(id) = pending.pop_front() {
            if let Some(&index) = visible.get(id) {
                self.select(index);
                return;
            }
            if let Some(ids) = parents.get(id) {
                pending.extend(ids.split_whitespace().filter(|id| visited.insert(*id)));
            } else {
                truncated = true;
            }
        }
        if bounded && truncated {
            self.read_workspace_ancestors(commit, direct_parents, false);
        } else {
            self.no_workspace_ancestor();
        }
    }

    fn no_workspace_ancestor(&mut self) {
        self.flash
            .message("No workspace ancestor in the current revision graph", false);
    }
}
