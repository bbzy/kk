// Copyright 2026 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use super::LineSelection;
use super::SelectionSide;
use super::SquashRangeError;
use crate::diff::ContentDiff;
use crate::diff::DiffHunkKind;

#[derive(Clone, Debug)]
struct Edit {
    old: Range<usize>,
    new: Range<usize>,
}

#[derive(Clone, Debug)]
struct Atom {
    old: Option<usize>,
    new: Option<usize>,
    gap: usize,
}

fn lines(text: &[u8]) -> Vec<&[u8]> {
    text.split_inclusive(|&byte| byte == b'\n').collect()
}

fn line_count(text: &[u8]) -> usize {
    memchr::memchr_iter(b'\n', text).count()
        + usize::from(text.last().is_some_and(|&byte| byte != b'\n'))
}

fn edits(before: &[u8], after: &[u8]) -> Vec<Edit> {
    if before == after {
        return Vec::new();
    }

    let mut old = 0;
    let mut new = 0;
    let mut result = Vec::new();
    for hunk in ContentDiff::by_line([before, after]).hunks() {
        let old_count = line_count(hunk.contents[0]);
        let new_count = line_count(hunk.contents[1]);
        if hunk.kind == DiffHunkKind::Different {
            result.push(Edit {
                old: old..old + old_count,
                new: new..new + new_count,
            });
        }

        old += old_count;
        new += new_count;
    }

    result
}

fn lineage_atoms(edits: &[Edit], before: &[usize], after: &[usize]) -> Vec<Atom> {
    let mut result = Vec::new();
    for edit in edits {
        let old_indices: HashMap<_, _> = edit.old.clone().map(|i| (before[i], i)).collect();
        let mut paired = HashSet::new();
        let mut gaps = vec![edit.old.end; edit.new.len()];
        let mut gap = edit.old.end;
        for i in edit.new.clone().rev() {
            gap = old_indices.get(&after[i]).copied().unwrap_or(gap);
            gaps[i - edit.new.start] = gap;
        }

        for i in edit.new.clone() {
            let old = old_indices.get(&after[i]).copied();
            if let Some(old) = old {
                paired.insert(old);
            }

            result.push(Atom {
                old,
                new: Some(i),
                gap: gaps[i - edit.new.start],
            });
        }

        for i in edit.old.clone() {
            if !paired.contains(&i) {
                result.push(Atom {
                    old: Some(i),
                    new: None,
                    gap: i,
                });
            }
        }
    }

    result
}

fn apply(before: &[u8], after: &[u8], atoms: &[Atom]) -> Result<Vec<u8>, SquashRangeError> {
    let old = lines(before);
    let new = lines(after);
    let removed: HashSet<_> = atoms.iter().filter_map(|atom| atom.old).collect();
    let mut inserted: HashMap<usize, Vec<&[u8]>> = HashMap::new();
    for atom in atoms {
        if let Some(index) = atom.new {
            inserted.entry(atom.gap).or_default().push(new[index]);
        }
    }

    let mut selected_lines = Vec::new();
    for i in 0..=old.len() {
        if let Some(values) = inserted.get(&i) {
            for value in values {
                selected_lines.push(*value);
            }
        }

        if i < old.len() && !removed.contains(&i) {
            selected_lines.push(old[i]);
        }
    }

    if selected_lines
        .iter()
        .rev()
        .skip(1)
        .any(|line| !line.ends_with(b"\n"))
    {
        return Err(SquashRangeError::Invalid(
            "The selection splits a final newline change; include the adjacent line".into(),
        ));
    }

    Ok(selected_lines.concat())
}

fn selected(atom: &Atom, edits: &[Edit], selection: &LineSelection) -> bool {
    let index = match selection.side {
        SelectionSide::Original => atom.old,
        SelectionSide::Modified => atom.new,
    };
    if let Some(index) = index {
        return selection.lines.contains(&index);
    }

    let edit = edits.iter().find(|edit| {
        atom.old.is_some_and(|i| edit.old.contains(&i))
            || atom.new.is_some_and(|i| edit.new.contains(&i))
    });
    let Some(edit) = edit else {
        return false;
    };
    let side = match selection.side {
        SelectionSide::Original => &edit.old,
        SelectionSide::Modified => &edit.new,
    };
    // A complete side of a replacement also owns its unpaired opposite lines.
    if side.is_empty() {
        selection.lines.contains(&side.start)
    } else {
        selection.lines.start <= side.start && selection.lines.end >= side.end
    }
}

/// Project a final selection through its own historical line alignments.
pub(super) fn project(
    snapshots: &[Option<Arc<[u8]>>],
    base_index: usize,
    selection: Option<&[LineSelection]>,
    forward: bool,
) -> Result<Vec<Option<Arc<[u8]>>>, SquashRangeError> {
    // Equal neighbors have identical line identities and projections. Keep the
    // base as a run boundary because whole-file selection treats it separately.
    let (earlier, source) = snapshots.split_at(base_index);
    // A whole-file move needs line identities only to preserve distinct earlier edits.
    if selection.is_none() && (forward || earlier.iter().all(|value| value == &source[0])) {
        let target = if forward {
            &source[0]
        } else {
            source.last().unwrap()
        };
        return Ok(vec![target.clone(); snapshots.len()]);
    }

    let mut runs: Vec<_> = earlier.chunk_by(|a, b| a == b).collect();
    let base_index = runs.len();
    runs.extend(source.chunk_by(|a, b| a == b));
    let text = |index: usize| runs[index][0].as_deref().unwrap_or_default();
    let head_index = runs.len() - 1;
    let base = text(base_index);
    let head = text(head_index);
    for (index, selection) in selection.unwrap_or_default().iter().enumerate() {
        let length = line_count(match selection.side {
            SelectionSide::Original => base,
            SelectionSide::Modified => head,
        });
        if selection.lines.is_empty() || selection.lines.end > length {
            return Err(SquashRangeError::Invalid(format!(
                "Range {}: The line selection is outside the selected side of the range",
                index + 1
            )));
        }
    }

    // Carry identities through each edit so repeated rewrites of one line move
    // together, while unrelated intermediate edits keep their own history.
    let mut next_id = line_count(text(0));
    let mut identities: Vec<Vec<usize>> = vec![(0..next_id).collect()];
    for i in 1..runs.len() {
        let before = &identities[i - 1];
        let mut after = Vec::new();
        let mut offset = 0;
        for edit in edits(text(i - 1), text(i)) {
            after.extend_from_slice(&before[offset..edit.old.start]);
            for index in 0..edit.new.len() {
                if index < edit.old.len() {
                    after.push(before[edit.old.start + index]);
                } else {
                    after.push(next_id);
                    next_id += 1;
                }
            }

            offset = edit.old.end;
        }

        after.extend_from_slice(&before[offset..]);
        identities.push(after);
    }

    let aggregate = edits(base, head);
    let candidates = lineage_atoms(&aggregate, &identities[base_index], &identities[head_index]);
    if let Some(ranges) = selection {
        if ranges.is_empty() {
            return Err(SquashRangeError::Invalid("Empty line selections".into()));
        }

        for (index, range) in ranges.iter().enumerate() {
            if !candidates
                .iter()
                .any(|atom| selected(atom, &aggregate, range))
            {
                return Err(SquashRangeError::Invalid(format!(
                    "Range {}: The line selection does not contain changed lines",
                    index + 1
                )));
            }
        }
    }

    // Adjacent intervals can jointly own an entire replacement side.
    let mut ranges = selection.unwrap_or_default().to_vec();
    ranges.sort_by_key(|range| {
        (
            matches!(range.side, SelectionSide::Modified),
            range.lines.start,
        )
    });
    let mut merged: Vec<LineSelection> = Vec::new();
    for range in ranges {
        if let Some(previous) = merged.last_mut()
            && previous.side == range.side
            && range.lines.start <= previous.lines.end
        {
            previous.lines.end = previous.lines.end.max(range.lines.end);
        } else {
            merged.push(range);
        }
    }

    let selected: Vec<_> = candidates
        .into_iter()
        .filter(|atom| {
            selection.is_none() || merged.iter().any(|range| selected(atom, &aggregate, range))
        })
        .collect();

    let mut selected_ids = HashSet::new();
    for atom in &selected {
        if let Some(i) = atom.old {
            selected_ids.insert(identities[base_index][i]);
        }

        if let Some(i) = atom.new {
            selected_ids.insert(identities[head_index][i]);
        }
    }

    let target_index = if forward { base_index } else { head_index };
    let target = text(target_index);
    let mut result = Vec::with_capacity(snapshots.len());
    for (i, run) in runs.iter().enumerate() {
        if selection.is_none() && i >= base_index {
            result.extend(std::iter::repeat_n(
                runs[target_index][0].clone(),
                run.len(),
            ));
            continue;
        }

        let changes: Vec<_> = lineage_atoms(
            &edits(text(i), target),
            &identities[i],
            &identities[target_index],
        )
        .into_iter()
        .filter(|atom| {
            atom.old
                .is_some_and(|j| selected_ids.contains(&identities[i][j]))
                || atom
                    .new
                    .is_some_and(|j| selected_ids.contains(&identities[target_index][j]))
        })
        .collect();
        let projected = apply(text(i), target, &changes)?;
        let exists = runs[target_index][0].is_some() && (run[0].is_some() || selection.is_none());
        let value = if projected.is_empty() && !exists {
            None
        } else {
            Some(Arc::from(projected))
        };
        result.extend(std::iter::repeat_n(value, run.len()));
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(texts: &[&str]) -> Vec<Option<Arc<[u8]>>> {
        texts
            .iter()
            .map(|text| Some(Arc::from(text.as_bytes())))
            .collect()
    }

    #[test]
    fn line_count_matches_split_with_or_without_trailing_newline() {
        for text in ["", "\n", "\n\n", "a", "a\n", "a\n\nb", "a\r\n\r\n"] {
            let bytes = text.as_bytes();
            assert_eq!(line_count(bytes), lines(bytes).len(), "{text:?}");
        }
    }

    #[test]
    fn repeated_edits_and_unselected_history() {
        let snapshots = history(&["a\nkeep\nb\n", "middle\nkeep\nb\n", "A\nkeep\nB\n"]);
        let selection = LineSelection {
            side: SelectionSide::Modified,
            lines: 0..1,
        };
        assert_eq!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), false).unwrap(),
            history(&["A\nkeep\nb\n", "A\nkeep\nb\n", "A\nkeep\nB\n"])
        );
        assert_eq!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), true).unwrap(),
            history(&["a\nkeep\nb\n", "a\nkeep\nb\n", "a\nkeep\nB\n"])
        );
    }

    #[test]
    fn original_side_deletion_and_crlf() {
        let snapshots = history(&["a\r\nb\r\nc", "a\r\nc"]);
        let selection = LineSelection {
            side: SelectionSide::Original,
            lines: 1..2,
        };
        assert_eq!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), false).unwrap(),
            history(&["a\r\nc", "a\r\nc"])
        );
        assert_eq!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), true).unwrap(),
            history(&["a\r\nb\r\nc", "a\r\nb\r\nc"])
        );
    }

    #[test]
    fn range_selection_does_not_take_earlier_category_changes() {
        let snapshots = history(&["a\nb\n", "A\nb\n", "A\nB\n"]);
        assert_eq!(
            project(&snapshots, 1, None, false).unwrap(),
            history(&["a\nB\n", "A\nB\n", "A\nB\n"])
        );
    }

    #[test]
    fn identical_snapshots_across_base_preserve_earlier_edits() {
        let snapshots = history(&["a\nb\n", "A\nb\n", "A\nb\n", "A\nb\n", "A\nB\n"]);
        assert_eq!(
            project(&snapshots, 2, None, false).unwrap(),
            history(&["a\nB\n", "A\nB\n", "A\nB\n", "A\nB\n", "A\nB\n"])
        );
    }

    #[test]
    fn adjacent_empty_and_absent_snapshots_keep_their_existence() {
        let snapshots = vec![
            Some(Arc::<[u8]>::default()),
            Some(Arc::<[u8]>::default()),
            None,
            None,
            Some(Arc::from(b"x\n".as_slice())),
            Some(Arc::from(b"x\n".as_slice())),
        ];
        let selection = LineSelection {
            side: SelectionSide::Modified,
            lines: 0..1,
        };
        assert_eq!(
            project(&snapshots, 0, Some(&[selection]), true).unwrap(),
            vec![
                Some(Arc::<[u8]>::default()),
                Some(Arc::<[u8]>::default()),
                None,
                None,
                Some(Arc::<[u8]>::default()),
                Some(Arc::<[u8]>::default())
            ]
        );
    }

    #[test]
    fn whole_file_removes_cancelled_intermediate_edits() {
        let snapshots = history(&["a\n", "temporary\n", "a\n"]);
        assert_eq!(
            project(&snapshots, 0, None, false).unwrap(),
            history(&["a\n", "a\n", "a\n"])
        );
    }

    #[test]
    fn inserted_line_tracks_shifted_positions() {
        let snapshots = history(&["one\ntwo\n", "ONE\nnew\ntwo\n", "ONE\nnew\nTWO\n"]);
        let selection = LineSelection {
            side: SelectionSide::Modified,
            lines: 1..2,
        };
        assert_eq!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), false).unwrap(),
            history(&["one\nnew\ntwo\n", "ONE\nnew\ntwo\n", "ONE\nnew\nTWO\n"])
        );
        assert_eq!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), true).unwrap(),
            history(&["one\ntwo\n", "ONE\ntwo\n", "ONE\nTWO\n"])
        );
    }

    #[test]
    fn insertion_cannot_join_an_unterminated_unselected_line() {
        let snapshots = history(&["one", "one\nnew\n"]);
        let selection = LineSelection {
            side: SelectionSide::Modified,
            lines: 1..2,
        };
        assert!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), false)
                .unwrap_err()
                .to_string()
                .contains("final newline")
        );
        assert_eq!(
            project(&snapshots, 0, None, false).unwrap(),
            history(&["one\nnew\n", "one\nnew\n"])
        );
    }

    #[test]
    fn partial_addition_and_deletion_keep_file_existence() {
        let snapshots = vec![None, Some(Arc::from(b"one\ntwo\n".as_slice()))];
        let selection = LineSelection {
            side: SelectionSide::Modified,
            lines: 0..1,
        };
        assert_eq!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), false).unwrap(),
            history(&["one\n", "one\ntwo\n"])
        );
        assert_eq!(
            project(&snapshots, 0, Some(std::slice::from_ref(&selection)), true).unwrap(),
            vec![None, Some(Arc::from(b"two\n".as_slice()))]
        );
    }
    #[test]
    fn adjacent_and_overlapping_ranges_own_replacement_once() {
        let snapshots = history(&["old1\nold2\nold3\n", "new1\nnew2\n"]);
        let ranges = vec![
            LineSelection {
                side: SelectionSide::Modified,
                lines: 1..2,
            },
            LineSelection {
                side: SelectionSide::Modified,
                lines: 0..1,
            },
            LineSelection {
                side: SelectionSide::Modified,
                lines: 0..1,
            },
        ];
        assert_eq!(
            project(&snapshots, 0, Some(&ranges), false).unwrap(),
            history(&["new1\nnew2\n", "new1\nnew2\n"])
        );
        assert_eq!(
            project(&snapshots, 0, Some(&ranges), true).unwrap(),
            history(&["old1\nold2\nold3\n", "old1\nold2\nold3\n"])
        );
    }

    #[test]
    fn multiple_ranges_track_shifted_duplicate_lines_and_crlf() {
        let snapshots = history(&[
            "same\r\nkeep\r\nsame\r\ntail\r\n",
            "FIRST\r\ninserted\r\nkeep\r\nsame\r\ntail\r\n",
            "FIRST\r\ninserted\r\nkeep\r\nLAST\r\ntail\r\n",
        ]);
        let ranges = vec![
            LineSelection {
                side: SelectionSide::Modified,
                lines: 0..1,
            },
            LineSelection {
                side: SelectionSide::Original,
                lines: 2..3,
            },
        ];
        assert_eq!(
            project(&snapshots, 0, Some(&ranges), false).unwrap(),
            history(&[
                "FIRST\r\nkeep\r\nLAST\r\ntail\r\n",
                "FIRST\r\ninserted\r\nkeep\r\nLAST\r\ntail\r\n",
                "FIRST\r\ninserted\r\nkeep\r\nLAST\r\ntail\r\n",
            ])
        );
        assert_eq!(
            project(&snapshots, 0, Some(&ranges), true).unwrap(),
            history(&[
                "same\r\nkeep\r\nsame\r\ntail\r\n",
                "same\r\ninserted\r\nkeep\r\nsame\r\ntail\r\n",
                "same\r\ninserted\r\nkeep\r\nsame\r\ntail\r\n",
            ])
        );
    }

    #[test]
    fn invalid_second_range_is_not_silently_ignored() {
        let snapshots = history(&["a\nkeep\nb\n", "A\nkeep\nB\n"]);
        for lines in [1..2, 3..4, 1..1] {
            let ranges = vec![
                LineSelection {
                    side: SelectionSide::Modified,
                    lines: 0..1,
                },
                LineSelection {
                    side: SelectionSide::Modified,
                    lines,
                },
            ];
            assert!(
                project(&snapshots, 0, Some(&ranges), false)
                    .unwrap_err()
                    .to_string()
                    .contains("Range 2")
            );
        }
    }
}
