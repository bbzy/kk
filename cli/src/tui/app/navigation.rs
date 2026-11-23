use super::*;

pub(super) struct RefreshSelection {
    pub revision: String,
    pub selection: u64,
}

impl App {
    pub fn refresh_revisions(&mut self, keep_selections: bool, selected_revision: &str) {
        if !keep_selections {
            self.revisions.checked.clear();
        }
        self.select_after_refresh = (!selected_revision.is_empty()).then(|| RefreshSelection {
            revision: selected_revision.into(),
            selection: self.selection_generation,
        });
        let minimum = if keep_selections {
            self.revisions.rows.len()
        } else {
            self.history_list
                .visible
                .last()
                .map_or(0, |item| item.index + 1)
                .max(self.revisions.cursor + 1)
        };
        self.refresh_with_minimum(true, minimum);
    }

    pub(super) fn revision_index(&self, target: &str) -> Option<usize> {
        self.revisions.rows.iter().position(|revision| {
            revision.identity.as_ref().is_some_and(|(change, commit)| {
                change.eq_ignore_ascii_case(target) || commit.eq_ignore_ascii_case(target)
            }) || revision.change_id.eq_ignore_ascii_case(target)
                || revision.commit_id.eq_ignore_ascii_case(target)
                || (target == "@" && revision.working_copy)
        })
    }

    pub(super) fn move_revisions(
        &mut self,
        by: i64,
        page: bool,
        ensure_view: bool,
        allow_stream: bool,
    ) {
        if self.revisions.rows.is_empty() {
            return;
        }
        let by = if by == 0 { 1 } else { by };
        let step = if page {
            let first = self
                .history_list
                .visible
                .first()
                .map_or(0, |item| item.index);
            let last = self
                .history_list
                .visible
                .last()
                .map_or(0, |item| item.index);
            let span = last.saturating_sub(first).saturating_sub(1).max(1);
            (span as i64) * by.signum()
        } else {
            by
        };
        let index = self.revisions.cursor.saturating_add_signed(
            isize::try_from(step).unwrap_or(if step < 0 { isize::MIN } else { isize::MAX }),
        );
        if index >= self.revisions.rows.len() && allow_stream && self.revisions.has_more() {
            self.more_history();
            return;
        }
        self.select(index.min(self.revisions.rows.len() - 1));
        self.ensure_visible = ensure_view;
    }
}
