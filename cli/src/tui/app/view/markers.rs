use ratatui::text::Line;
use ratatui::text::Span;

use crate::tui::app::Operation;
use crate::tui::operations;
use crate::tui::operations::RewriteKind;
use crate::tui::operations::Source;
use crate::tui::operations::Target;
use crate::tui::theme::Theme;

#[derive(Default)]
pub(super) struct Markers {
    pub inline: Option<Span<'static>>,
    pub before: Option<Line<'static>>,
    pub after: Option<Line<'static>>,
}

pub(super) fn render(
    operation: Option<&Operation>,
    revision: &operations::Revision,
    theme: &Theme,
) -> Markers {
    let mut result = Markers::default();
    let Some(operation) = operation else {
        return result;
    };
    let scope = if matches!(operation, Operation::NewBetween(_)) {
        "new"
    } else {
        operation.scope().trim_start_matches("revisions.")
    };
    let span = |text: String, role| Span::styled(text, theme.style(scope, "", role, false));
    let inline = match operation {
        Operation::Rewrite(rewrite) => (rewrite.marker(revision), "source_marker"),
        Operation::Squash(squash) => (
            squash.marker(revision),
            if squash.current.change == revision.change {
                "target_marker"
            } else {
                "source_marker"
            },
        ),
        Operation::NewBetween(new) => {
            if new.after.iter().any(|item| item.change == revision.change) {
                ("<< after this >>".into(), "source_marker")
            } else if new
                .effective_targets()
                .iter()
                .any(|item| item.change == revision.change)
            {
                (
                    (if new.target == Target::After {
                        "<< after this >>"
                    } else {
                        "<< before this >>"
                    })
                    .into(),
                    "target_marker",
                )
            } else {
                (String::new(), "")
            }
        }
        Operation::SetParents(parents) => {
            if parents.add.contains(&revision.change) {
                ("<< add >>".into(), "source_marker")
            } else if parents.remove.contains(&revision.change) {
                ("<< remove >>".into(), "source_marker")
            } else if parents.parents.contains(&revision.commit) {
                ("<< parent >>".into(), "dimmed")
            } else if parents.target.change == revision.change {
                ("<< to >>".into(), "target_marker")
            } else {
                (String::new(), "")
            }
        }
        Operation::Abandon(abandon) => (
            match abandon.selections.get(&revision.change) {
                Some(true) => "<< abandon descendants of >>",
                Some(false) => "<< abandon >>",
                None => "",
            }
            .into(),
            "source_marker",
        ),
        Operation::Absorb(absorb) => {
            if absorb.source == revision.change {
                ("<< absorb >>".into(), "source_marker")
            } else if absorb.targets.contains(&revision.change) {
                ("<< into >>".into(), "target_marker")
            } else {
                (String::new(), "")
            }
        }
        _ => (String::new(), ""),
    };
    if !inline.0.is_empty() {
        result.inline = Some(span(inline.0, inline.1));
    }
    match operation {
        Operation::Rewrite(rewrite) if rewrite.current.change == revision.change => {
            let action = match rewrite.kind {
                RewriteKind::Rebase => "rebase",
                RewriteKind::Revert => "revert",
                RewriteKind::Duplicate => "duplicate",
            };
            let many = !rewrite.from.is_empty();
            let source = if rewrite.kind == RewriteKind::Duplicate {
                ""
            } else {
                match (
                    if rewrite.kind == RewriteKind::Rebase {
                        rewrite.source
                    } else {
                        Source::Revision
                    },
                    many,
                ) {
                    (Source::Revision, false) => "revision ",
                    (Source::Revision, true) => "revisions ",
                    (Source::Branch, false) => "branch of ",
                    (Source::Branch, true) => "branches of ",
                    (Source::Descendants, false) => "itself and descendants of ",
                    (Source::Descendants, true) => "itself and descendants of each ",
                }
            };
            let target = rewrite.target.label();
            let mut spans = vec![span(format!("<< {target} >>"), "target_marker")];
            if rewrite.target == Target::Insert {
                spans.push(Span::raw(" "));
                spans.push(span(
                    if rewrite.kind == RewriteKind::Duplicate {
                        "duplicate ".into()
                    } else {
                        source.into()
                    },
                    "dimmed",
                ));
                spans.push(span(rewrite.from.join(" "), "change_id"));
                spans.push(span(" between ".into(), "dimmed"));
                spans.push(span(
                    rewrite
                        .insert_start
                        .as_ref()
                        .map_or(String::new(), |item| item.change.clone()),
                    "change_id",
                ));
                spans.push(span(" and ".into(), "dimmed"));
            } else {
                spans.push(span(format!(" {action} {source}"), "dimmed"));
                spans.push(span(rewrite.from.join(" "), "change_id"));
                spans.push(span(format!(" {target} "), "dimmed"));
            }
            spans.push(span(rewrite.current.change.clone(), "change_id"));
            if matches!(rewrite.target, Target::Before | Target::Insert) {
                result.after = Some(Line::from(spans));
            } else {
                result.before = Some(Line::from(spans));
            }
        }
        Operation::DiffRange(diff) => {
            let swapped_same = diff.swapped && diff.from.change == diff.to.change;
            if revision.change == diff.from.change && !swapped_same {
                result.before = Some(Line::from(vec![
                    span("<< from >>".into(), "source_marker"),
                    span(" excluding this revision".into(), "dimmed"),
                ]));
            } else if revision.change == diff.to.change {
                result.before = Some(Line::from(vec![
                    span("<< to >>".into(), "target_marker"),
                    Span::raw(" "),
                    span(" kk diff --from ".into(), "dimmed"),
                    span(diff.from.change.clone(), "change_id"),
                    span(" --to ".into(), "dimmed"),
                    span(diff.to.change.clone(), "change_id"),
                ]));
            }
        }
        Operation::BookmarkTarget(bookmark) if bookmark.revision.change == revision.change => {
            let marker = theme.style("revisions", "", "", true);
            let dim = theme.style("revisions", "", "dimmed", false);
            result.before = Some(Line::from(if let Some(name) = &bookmark.name {
                vec![
                    Span::styled("<< onto >>", marker),
                    Span::styled(" move bookmark ", dim),
                    Span::styled(name.clone(), theme.style("revisions", "", "text", false)),
                ]
            } else {
                vec![
                    Span::styled("<< create on >>", marker),
                    Span::styled(" bookmark", dim),
                ]
            }));
        }
        Operation::Evolution(evolution)
            if evolution.restoring && evolution.target.change == revision.change =>
        {
            if let Some(current) = evolution.current() {
                result.before = Some(Line::from(vec![
                    Span::styled(
                        "<< restore >>",
                        theme.style("evolog", "", "target_marker", false),
                    ),
                    Span::styled(" restore from ", theme.style("evolog", "", "dimmed", false)),
                    Span::styled(
                        current.commit_id.clone(),
                        theme.style("evolog", "", "commit_id", false),
                    ),
                    Span::styled(" into ", theme.style("evolog", "", "dimmed", false)),
                    Span::styled(
                        evolution.target.change.clone(),
                        theme.style("evolog", "", "change_id", false),
                    ),
                ]));
            }
        }
        _ => {}
    }
    result
}
