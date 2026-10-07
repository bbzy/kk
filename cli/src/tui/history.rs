pub mod native;

use std::path::PathBuf;

use ansi_to_tui::IntoText as _;
use indexmap::IndexMap;
use ratatui::text::Line;
use ratatui::text::Span;

pub mod stream;

const PREFIX: &str = "_PREFIX:";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Revision {
    pub change_id: String,
    pub commit_id: String,
    // Full IDs for refresh matching; shortest IDs can be reassigned after mutations.
    pub identity: Option<(String, String)>,
    pub working_copy: bool,
    pub hidden: bool,
    pub indent: usize,
    pub lines: Vec<Line<'static>>,
}

impl Revision {
    pub fn full_change_id(&self) -> &str {
        self.identity
            .as_ref()
            .map_or(&self.change_id, |(change, _)| change)
    }

    pub fn full_commit_id(&self) -> &str {
        self.identity
            .as_ref()
            .map_or(&self.commit_id, |(_, commit)| commit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub revset: String,
    pub template: String,
    pub limit: usize,
    pub operation: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Evolution {
    pub revision: super::operations::Revision,
    pub target: super::operations::Revision,
    pub rows: Vec<Revision>,
    pub cursor: usize,
    pub restoring: bool,
    pub list: super::layout::List,
    pub ensure_visible: bool,
}

impl Evolution {
    pub fn new(revision: super::operations::Revision) -> Self {
        Self {
            target: revision.clone(),
            revision,
            rows: Vec::new(),
            cursor: 0,
            restoring: false,
            list: super::layout::List::default(),
            ensure_visible: true,
        }
    }

    pub fn current(&self) -> Option<&Revision> {
        self.rows.get(self.cursor)
    }
}

impl Revision {
    pub fn highlightable_lines(&self) -> usize {
        self.lines
            .iter()
            .position(|line| {
                line.spans
                    .iter()
                    .flat_map(|span| span.content.chars())
                    .take(self.indent)
                    .any(|character| character == '~')
            })
            .unwrap_or(self.lines.len())
    }

    pub fn split_line(&self, line: &Line<'static>) -> (Line<'static>, Line<'static>) {
        split_line(line, self.indent)
    }

    pub fn extend_gutter(&self) -> Line<'static> {
        let mut mask = vec![false; self.indent];
        let mut last = Vec::new();
        for line in self.lines.iter().take(self.highlightable_lines()) {
            let (gutter, _) = self.split_line(line);
            last.clear();
            for span in gutter.spans {
                for character in span.content.chars() {
                    let index = last.len();
                    match character {
                        '│' | '|' | '╭' | '├' | '┐' | '┤' | '┌' | '╮' | '┬' | '┼' | '+' | '\\'
                        | '.' => mask[index] = true,
                        '─' | '-' => {}
                        _ => mask[index] = false,
                    }
                    last.push(Span::styled(
                        if mask[index] { "│" } else { " " },
                        span.style,
                    ));
                }
            }
        }
        Line::from(last)
    }
}

pub fn split_line(line: &Line<'static>, columns: usize) -> (Line<'static>, Line<'static>) {
    let mut gutter = Vec::new();
    let mut content = Vec::new();
    let mut remaining = columns;
    for span in &line.spans {
        let split = span
            .content
            .char_indices()
            .nth(remaining)
            .map_or(span.content.len(), |(index, _)| index);
        let before = &span.content[..split];
        remaining = remaining.saturating_sub(before.chars().count());
        if !before.is_empty() {
            gutter.push(Span::styled(before.to_owned(), span.style));
        }
        if split < span.content.len() {
            content.push(Span::styled(span.content[split..].to_owned(), span.style));
        }
    }
    if remaining > 0 {
        gutter.push(Span::raw(" ".repeat(remaining)));
    }
    (Line::from(gutter), Line::from(content))
}

pub fn parse_log(bytes: &[u8]) -> Result<Vec<Revision>, String> {
    let text = bytes.into_text().map_err(|error| error.to_string())?;
    let mut rows: Vec<Revision> = Vec::new();
    for line in text.lines {
        push_line(&mut rows, line);
    }
    Ok(rows)
}

fn push_line(rows: &mut Vec<Revision>, mut line: Line<'static>) {
    // ANSI spans can split the metadata or merge it with an uncoloured
    // custom template. Locate fields in plain text, then remove just their
    // byte range while retaining the original graph and content styles.
    let plain = line.to_string();
    let prefix = plain.find(PREFIX).and_then(|start| {
        let change_start = start + PREFIX.len();
        let change_end = change_start + plain[change_start..].find(PREFIX)?;
        let commit_start = change_end + PREFIX.len();
        let commit_end = plain[commit_start..]
            .find(char::is_whitespace)
            .map_or(plain.len(), |end| commit_start + end);
        let end = commit_end + usize::from(plain[commit_end..].starts_with(' '));
        Some((
            start,
            end,
            plain[change_start..change_end].trim().to_owned(),
            plain[commit_start..commit_end].to_owned(),
        ))
    });
    if let Some((start, end, change_id, commit_id)) = prefix {
        let mut ids = commit_id.split(':');
        let short_commit = ids.next().unwrap().to_owned();
        let identity = ids
            .next()
            .zip(ids.next())
            .map(|(change, commit)| (change.to_owned(), commit.to_owned()));
        let gutter = &plain[..start];
        let indent = gutter.chars().count();
        let mut offset = 0;
        let mut spans = Vec::new();
        for span in line.spans {
            let next = offset + span.content.len();
            let before = start.saturating_sub(offset).min(span.content.len());
            let after = end.saturating_sub(offset).min(span.content.len());
            if before > 0 {
                spans.push(Span::styled(span.content[..before].to_owned(), span.style));
            }
            if after < span.content.len() {
                spans.push(Span::styled(span.content[after..].to_owned(), span.style));
            }
            offset = next;
        }
        line.spans = spans;
        let hidden = plain[end..]
            .split_whitespace()
            .any(|word| matches!(word, "hidden" | "(hidden)"));
        rows.push(Revision {
            change_id,
            commit_id: short_commit,
            identity,
            working_copy: gutter.contains('@'),
            hidden,
            indent,
            lines: vec![line],
        });
    } else if let Some(row) = rows.last_mut() {
        row.lines.push(line);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub workspace: PathBuf,
    pub generation: u64,
}

#[derive(Debug, Default)]
struct Snapshot {
    generation: u64,
    running: bool,
    pending: bool,
    operation: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SnapshotCompletion {
    pub refresh_recorded: bool,
    pub next_snapshot: Option<Ticket>,
    pub warning: Option<String>,
}

#[derive(Debug, Default)]
struct Reload {
    generation: u64,
    minimum_rows: usize,
}

#[derive(Debug)]
pub struct Revisions {
    pub workspace: PathBuf,
    pub rows: Vec<Revision>,
    pub cursor: usize,
    pub revset: String,
    pub loading: bool,
    pub error: Option<String>,
    pub checked: IndexMap<String, String>,
    pub description_draft: Option<(String, String)>,
    reload: Reload,
    snapshot: Snapshot,
    stream: Option<Streaming>,
}

#[derive(Debug)]
struct Streaming {
    pending: Vec<Revision>,
    minimum: usize,
    published: bool,
    has_more: bool,
    requested: bool,
}

impl Revisions {
    pub fn new(workspace: PathBuf, revset: String) -> Self {
        Self {
            workspace,
            revset,
            rows: Vec::new(),
            cursor: 0,
            loading: false,
            error: None,
            checked: IndexMap::new(),
            description_draft: None,
            reload: Reload::default(),
            snapshot: Snapshot::default(),
            stream: None,
        }
    }

    pub fn selected(&self) -> Option<&Revision> {
        self.rows.get(self.cursor)
    }

    #[cfg(test)]
    pub fn request_recorded(&mut self) -> Ticket {
        self.request_recorded_with_minimum(self.rows.len())
    }

    pub fn request_recorded_with_minimum(&mut self, minimum_rows: usize) -> Ticket {
        self.stream = None;
        self.reload = Reload {
            generation: self.reload.generation.wrapping_add(1),
            minimum_rows,
        };
        self.loading = true;
        self.error = None;
        self.refresh_ticket()
    }

    pub fn refresh_ticket(&self) -> Ticket {
        Ticket {
            workspace: self.workspace.clone(),
            generation: self.reload.generation,
        }
    }

    pub fn complete_recorded(
        &mut self,
        ticket: &Ticket,
        result: Result<Vec<Revision>, String>,
    ) -> bool {
        if !self.accepts(ticket) {
            return false;
        }
        self.loading = false;
        match result {
            Ok(rows) => {
                let selected = self.selected().map(|row| {
                    row.identity
                        .clone()
                        .unwrap_or_else(|| (row.change_id.clone(), row.commit_id.clone()))
                });
                self.rows = rows;
                for (commit, change) in self.checked.clone() {
                    if self.rows.iter().any(|row| row.commit_id == commit) || change.contains('/') {
                        continue;
                    }
                    let mut matches = self.rows.iter().filter(|row| row.change_id == change);
                    if let Some(row) = matches.next() {
                        if matches.next().is_none() {
                            if let Some(index) = self.checked.get_index_of(&commit) {
                                self.checked.shift_remove_index(index);
                                self.checked
                                    .shift_insert(index, row.commit_id.clone(), change);
                            }
                        }
                    }
                }
                let fallback = if selected.is_some() {
                    self.cursor.min(self.rows.len().saturating_sub(1))
                } else {
                    self.rows
                        .iter()
                        .position(|row| row.working_copy)
                        .unwrap_or(0)
                };
                self.cursor = selected
                    .and_then(|(change, commit)| {
                        self.rows
                            .iter()
                            .position(|row| {
                                row.identity.as_ref().map_or(&row.commit_id, |id| &id.1) == &commit
                            })
                            .or_else(|| {
                                self.rows.iter().position(|row| {
                                    row.identity.as_ref().map_or(&row.change_id, |id| &id.0)
                                        == &change
                                })
                            })
                    })
                    .unwrap_or(fallback);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        true
    }

    pub fn start_stream(&mut self, ticket: &Ticket) {
        if self.accepts(ticket) {
            self.stream = Some(Streaming {
                pending: Vec::new(),
                minimum: self.reload.minimum_rows,
                published: false,
                has_more: true,
                requested: true,
            });
        }
    }

    pub fn accepts(&self, ticket: &Ticket) -> bool {
        ticket.workspace == self.workspace && ticket.generation == self.reload.generation
    }

    pub fn append_stream(&mut self, ticket: &Ticket, batch: stream::Batch) -> bool {
        if !self.accepts(ticket) {
            return false;
        }
        let Some(stream) = &mut self.stream else {
            return false;
        };
        stream.requested = false;
        stream.has_more = batch.has_more;
        if stream.published {
            self.rows.extend(batch.rows);
        } else {
            stream.pending.extend(batch.rows);
            if stream.has_more && stream.pending.len() < stream.minimum {
                return false;
            }
            stream.published = true;
            let rows = std::mem::take(&mut stream.pending);
            self.complete_recorded(ticket, Ok(rows));
        }
        self.loading = false;
        true
    }

    pub fn stream_needs_more(&self) -> bool {
        self.stream
            .as_ref()
            .is_some_and(|stream| !stream.published && stream.has_more)
    }

    pub fn request_more(&mut self) -> Option<Ticket> {
        let stream = self.stream.as_mut()?;
        if !stream.has_more || stream.requested {
            return None;
        }
        stream.requested = true;
        Some(Ticket {
            workspace: self.workspace.clone(),
            generation: self.reload.generation,
        })
    }

    pub fn has_more(&self) -> bool {
        self.stream.as_ref().is_some_and(|stream| stream.has_more)
    }

    pub fn fail_stream(&mut self, ticket: &Ticket, error: String) -> bool {
        if !self.accepts(ticket) {
            return false;
        }
        self.stream = None;
        self.loading = false;
        self.error = Some(error);
        true
    }

    pub fn initialize_operation(&mut self, operation: String) {
        self.snapshot.operation = operation;
    }

    pub fn request_snapshot(&mut self) -> Option<Ticket> {
        if self.snapshot.running {
            self.snapshot.pending = true;
            return None;
        }
        self.snapshot.running = true;
        self.snapshot.generation = self.snapshot.generation.wrapping_add(1);
        Some(Ticket {
            workspace: self.workspace.clone(),
            generation: self.snapshot.generation,
        })
    }

    pub fn accepts_snapshot(&self, ticket: &Ticket) -> bool {
        ticket.workspace == self.workspace
            && ticket.generation == self.snapshot.generation
            && self.snapshot.running
    }

    pub fn complete_snapshot(
        &mut self,
        ticket: &Ticket,
        result: Result<String, String>,
        cancelled: bool,
    ) -> SnapshotCompletion {
        if ticket.workspace != self.workspace
            || ticket.generation != self.snapshot.generation
            || !self.snapshot.running
        {
            return SnapshotCompletion::default();
        }
        self.snapshot.running = false;
        let pending = std::mem::take(&mut self.snapshot.pending) || cancelled;
        let mut completion = SnapshotCompletion::default();
        if !cancelled {
            match result {
                Ok(operation) if operation != self.snapshot.operation => {
                    self.snapshot.operation = operation;
                    completion.refresh_recorded = true;
                }
                Ok(_) => {}
                Err(error) => {
                    completion.warning =
                        Some(format!("Working copy synchronization failed: {error}"))
                }
            }
        }
        if pending {
            completion.next_snapshot = self.request_snapshot();
        }
        completion
    }

    pub fn syncing(&self) -> bool {
        self.snapshot.running
    }

    #[cfg(test)]
    pub fn change_workspace(&mut self, workspace: PathBuf) {
        self.stream = None;
        self.workspace = workspace;
        self.reload = Reload {
            generation: self.reload.generation.wrapping_add(1),
            ..Reload::default()
        };
        self.snapshot = Snapshot {
            generation: self.snapshot.generation.wrapping_add(1),
            ..Snapshot::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(change: &str, commit: &str, working_copy: bool) -> Revision {
        Revision {
            change_id: change.into(),
            commit_id: commit.into(),
            working_copy,
            ..Revision::default()
        }
    }

    fn model() -> Revisions {
        Revisions::new(PathBuf::from("/workspace-a"), "all()".into())
    }

    #[test]
    fn parses_ansi_graph_without_leaking_machine_prefixes() {
        let rows = parse_log(
            "@  _PREFIX:abc_PREFIX:123 \x1b[31mabc\x1b[0m author\n│  description\n~\n○  \
             _PREFIX:def_PREFIX:456 \x1b[32mdef\x1b[0m other\n"
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].change_id, "abc");
        assert_eq!(rows[0].commit_id, "123");
        assert!(rows[0].working_copy);
        assert_eq!(rows[0].indent, 3);
        assert_eq!(rows[0].lines.len(), 3);
        assert_eq!(rows[0].lines[0].to_string(), "@  abc author");
        assert!(!rows[1].working_copy);
    }

    #[test]
    fn uncoloured_custom_templates_and_split_metadata_keep_content_and_ids() {
        let rows = parse_log(
            concat!(
                "@  _PREFIX:abc/0_PREFIX:123 abc plain author (hidden)\n",
                "│  description contains _PREFIX:literal\n",
                "○  _PRE\x1b[31mFIX:def\x1b[0m_PREFIX:456 def author\n",
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].change_id, "abc/0");
        assert_eq!(rows[0].commit_id, "123");
        assert_eq!(rows[0].indent, 3);
        assert!(rows[0].hidden);
        assert_eq!(rows[0].lines[0].to_string(), "@  abc plain author (hidden)");
        assert_eq!(
            rows[0].lines[1].to_string(),
            "│  description contains _PREFIX:literal"
        );
        assert_eq!(rows[1].change_id, "def");
        assert_eq!(rows[1].commit_id, "456");
        assert_eq!(rows[1].lines[0].to_string(), "○  def author");
    }

    #[test]
    fn history_remains_usable_while_snapshot_is_running() {
        let mut model = model();
        let snapshot = model.request_snapshot().unwrap();
        let recorded = model.request_recorded();
        model.complete_recorded(&recorded, Ok(vec![revision("a", "one", true)]));
        assert!(model.syncing());
        assert!(!model.loading);
        assert_eq!(model.selected().unwrap().commit_id, "one");
        assert!(
            model
                .complete_snapshot(&snapshot, Ok("op1".into()), false)
                .refresh_recorded
        );
    }

    #[test]
    fn repeated_snapshots_coalesce_into_one_followup() {
        let mut model = model();
        let first = model.request_snapshot().unwrap();
        assert!(model.request_snapshot().is_none());
        assert!(model.request_snapshot().is_none());
        let completion = model.complete_snapshot(&first, Ok("op1".into()), false);
        assert!(completion.refresh_recorded);
        let second = completion.next_snapshot.unwrap();
        assert!(model.syncing());
        assert_eq!(second.generation, first.generation + 1);
        let completion = model.complete_snapshot(&second, Ok("op1".into()), false);
        assert!(!completion.refresh_recorded);
        assert!(completion.next_snapshot.is_none());
        assert!(!model.syncing());
    }

    #[test]
    fn old_workspace_and_generation_completions_cannot_replace_current_state() {
        let mut model = model();
        let snapshot = model.request_snapshot().unwrap();
        let old = model.request_recorded();
        model.change_workspace(PathBuf::from("/workspace-b"));
        let new = model.request_recorded();
        assert!(!model.complete_recorded(&old, Err("old failure".into())));
        assert!(model.loading);
        assert!(model.complete_recorded(&new, Ok(vec![revision("b", "two", true)])));
        assert_eq!(
            model.complete_snapshot(&snapshot, Ok("old operation".into()), false),
            SnapshotCompletion::default()
        );
        assert_eq!(model.selected().unwrap().commit_id, "two");
    }

    #[test]
    fn read_refresh_keeps_selection_revset_and_inline_draft() {
        let mut model = model();
        let first = model.request_recorded();
        model.complete_recorded(
            &first,
            Ok(vec![
                revision("a", "one", true),
                revision("b", "two", false),
            ]),
        );
        model.cursor = 1;
        model.description_draft = Some(("b".into(), "unsaved draft".into()));
        let refresh = model.request_recorded();
        model.complete_recorded(
            &refresh,
            Ok(vec![
                revision("b", "rewritten", false),
                revision("a", "one", true),
            ]),
        );
        assert_eq!(model.selected().unwrap().change_id, "b");
        assert_eq!(model.description_draft.as_ref().unwrap().1, "unsaved draft");
        assert_eq!(model.revset, "all()");
    }

    #[test]
    fn refresh_uses_full_identity_when_short_ids_are_reassigned() {
        for replacement in ["other:othercommit", "selected:rewritten"] {
            let mut model = model();
            model.rows = parse_log(
                b"@ _PREFIX:a_PREFIX:1:other:old top\n\
                o _PREFIX:b_PREFIX:2:middle:middlecommit middle\n\
                o _PREFIX:c_PREFIX:3:selected:selectedcommit selected\n",
            )
            .unwrap();
            model.cursor = 2;
            let refresh = model.request_recorded();
            let mut rows = parse_log(
                format!(
                    "@ _PREFIX:c_PREFIX:3:other:new top\no _PREFIX:b_PREFIX:2:middle:middlecommit \
                     middle\no _PREFIX:d_PREFIX:4:{replacement} replacement\n"
                )
                .as_bytes(),
            )
            .unwrap();
            assert_eq!(rows[0].commit_id, "3");
            assert_eq!(rows[0].lines[0].to_string(), "@ top");
            let expected = if replacement.starts_with("selected:") {
                rows.swap(1, 2);
                1
            } else {
                2
            };
            model.complete_recorded(&refresh, Ok(rows));
            assert_eq!(model.cursor, expected);
        }
    }

    #[test]
    fn removed_selection_keeps_position_and_clamps_at_the_end() {
        for cursor in [2, 3] {
            let mut model = model();
            model.rows = (0..4)
                .map(|index| revision(&format!("c{index}"), &format!("k{index}"), index == 0))
                .collect();
            model.cursor = cursor;
            let mut rows = model.rows.clone();
            rows.remove(cursor);
            let refresh = model.request_recorded();
            model.start_stream(&refresh);
            assert!(model.append_stream(
                &refresh,
                stream::Batch {
                    rows,
                    has_more: false
                }
            ));
            assert_eq!(model.cursor, 2);
            assert!(!model.selected().unwrap().working_copy);
        }
    }

    #[test]
    fn initial_selection_finds_working_copy_and_empty_refresh_is_safe() {
        let mut model = model();
        let refresh = model.request_recorded();
        model.complete_recorded(
            &refresh,
            Ok(vec![
                revision("a", "one", false),
                revision("b", "two", true),
            ]),
        );
        assert_eq!(model.cursor, 1);
        let refresh = model.request_recorded();
        model.complete_recorded(&refresh, Ok(Vec::new()));
        assert_eq!(model.cursor, 0);
        assert!(model.selected().is_none());
    }

    #[test]
    fn refresh_can_publish_at_the_visible_boundary_or_retain_all_loaded_rows() {
        let mut model = model();
        model.rows = (0..10)
            .map(|index| revision(&format!("c{index}"), &format!("k{index}"), index == 0))
            .collect();
        let first_batch = model.rows[..2].to_vec();
        let keep = model.request_recorded();
        model.start_stream(&keep);
        assert!(!model.append_stream(
            &keep,
            stream::Batch {
                rows: first_batch.clone(),
                has_more: true
            }
        ));
        assert_eq!(model.rows.len(), 10);
        let visible = model.request_recorded_with_minimum(2);
        model.start_stream(&visible);
        assert!(model.append_stream(
            &visible,
            stream::Batch {
                rows: first_batch,
                has_more: true
            }
        ));
        assert_eq!(model.rows.len(), 2);
        assert!(!model.append_stream(
            &keep,
            stream::Batch {
                rows: Vec::new(),
                has_more: false
            }
        ));
        assert!(model.has_more());
    }

    #[test]
    fn checked_revisions_follow_only_unique_rewrites() {
        let mut model = model();
        model.checked.insert("old".into(), "a".into());
        let request = model.request_recorded();
        model.complete_recorded(&request, Ok(vec![revision("a", "new", true)]));
        assert_eq!(model.checked.get("new").map(String::as_str), Some("a"));
        assert!(!model.checked.contains_key("old"));
        let request = model.request_recorded();
        model.complete_recorded(
            &request,
            Ok(vec![
                revision("a", "fork1", true),
                revision("a", "fork2", false),
            ]),
        );
        assert!(model.checked.contains_key("new"));
        assert!(!model.checked.contains_key("fork1"));
    }

    #[test]
    fn snapshot_failure_keeps_rows_and_cancelled_snapshot_can_retry() {
        let mut model = model();
        model.rows.push(revision("a", "one", true));
        let snapshot = model.request_snapshot().unwrap();
        let completion = model.complete_snapshot(&snapshot, Err("denied".into()), false);
        assert!(completion.warning.unwrap().contains("denied"));
        assert_eq!(model.rows.len(), 1);
        let snapshot = model.request_snapshot().unwrap();
        let completion = model.complete_snapshot(&snapshot, Err("cancelled".into()), true);
        assert!(completion.warning.is_none());
        assert!(completion.next_snapshot.is_some());
    }
}
