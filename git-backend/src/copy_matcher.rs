// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Detect rewrites for the managed backend's fixed ToGit conversion policy.

use std::hash::BuildHasher;
use std::hash::RandomState;

use gix::bstr::BStr;
use gix::bstr::BString;
use gix::bstr::ByteSlice as _;
use gix::diff::blob;
use gix::diff::blob::ResourceKind;
use gix::diff::tree::visit::Relation;
use gix::object::tree::EntryMode;
use gix::object::tree::diff::Action;
use gix::object::tree::diff::Change;

use crate::copy_records::TreeCopyRecord;
use crate::copy_records::rewrites;

const SUMMARY_BUDGET: usize = 64 * 1024 * 1024;
const LARGE_TRACKER: usize = 100_000;

struct Entry {
    path: BString,
    id: gix::ObjectId,
    mode: EntryMode,
    eligible: bool,
    used: bool,
}

impl Entry {
    fn new(path: &BStr, id: gix::Id<'_>, mode: EntryMode, relation: Option<Relation>) -> Self {
        let id = id.detach();
        Self {
            path: path.into(),
            eligible: matches!(relation, Some(Relation::ChildOfParent(_)))
                || id != gix::ObjectId::empty_blob(id.kind()),
            id,
            mode,
            used: false,
        }
    }

    fn name(&self) -> &[u8] {
        self.path.rsplit(|&b| b == b'/').next().unwrap()
    }

    fn set(
        &self,
        cache: &mut blob::Platform,
        side: ResourceKind,
        repo: &gix::Repository,
    ) -> gix::Result<()> {
        cache.set_resource(
            self.id,
            self.mode.kind(),
            self.path.as_bstr(),
            side,
            &repo.objects,
        )?;
        Ok(())
    }
}

fn record(src: &Entry, dst: &Entry) -> TreeCopyRecord {
    TreeCopyRecord {
        source: src.path.to_vec(),
        target: dst.path.to_vec(),
        source_file: src.id.as_bytes().to_vec(),
    }
}

pub(crate) fn detect(
    root: &gix::Tree<'_>,
    head: &gix::Tree<'_>,
    platform: &mut blob::Platform,
) -> gix::Result<Option<Vec<TreeCopyRecord>>> {
    let policy = rewrites();
    let mut records = Vec::new();
    let (mut additions, mut deletions, mut modifications) = (Vec::new(), Vec::new(), Vec::new());
    let mut inferred_directories = 0;
    let mut visited = 0;
    // Delegate exact renames, including directory/child associations, to the
    // existing tracker. Fuzzy renames never establish directory associations.
    root.changes()?
        .options(|opts| {
            opts.track_path().track_rewrites(Some(gix::diff::Rewrites {
                copies: None,
                percentage: None,
                ..policy
            }));
        })
        .for_each_to_obtain_tree_with_cache(head, platform, |change| {
            visited += 1;
            match change {
                Change::Rewrite {
                    source_location,
                    source_entry_mode,
                    source_id,
                    location,
                    entry_mode,
                    id,
                    ..
                } => {
                    visited += 1;
                    if source_entry_mode.is_blob() && entry_mode.is_blob() {
                        records.push(TreeCopyRecord {
                            source: source_location.to_vec(),
                            target: location.to_vec(),
                            source_file: source_id.as_bytes().to_vec(),
                        });
                    } else if entry_mode.is_tree() && source_id.detach() != id.detach() {
                        // gix consumes these parents *after* the fuzzy rename limit check.
                        inferred_directories += 1;
                    }
                }
                Change::Addition {
                    location,
                    entry_mode,
                    id,
                    relation,
                } => {
                    if !entry_mode.is_tree() || relation.is_some() {
                        additions.push(Entry::new(location, id, entry_mode, relation));
                    }
                }
                Change::Deletion {
                    location,
                    entry_mode,
                    id,
                    relation,
                } => {
                    if !entry_mode.is_tree() || relation.is_some() {
                        deletions.push(Entry::new(location, id, entry_mode, relation));
                    }
                }
                Change::Modification {
                    location,
                    entry_mode,
                    id,
                    ..
                } => {
                    if !entry_mode.is_tree() {
                        modifications.push(Entry::new(location, id, entry_mode, None));
                    }
                }
            }
            Ok(if visited >= LARGE_TRACKER {
                Action::Break(())
            } else {
                Action::Continue(())
            })
        })?;
    if visited >= LARGE_TRACKER {
        return Ok(None);
    }
    if additions.is_empty() {
        tracing::debug!(
            compared = 0,
            rejected = 0,
            exact_diffs = 0,
            "copy similarity candidates"
        );
        return Ok(Some(records));
    }
    for entries in [&mut additions, &mut deletions, &mut modifications] {
        entries.sort_unstable_by(|a, b| a.id.cmp(&b.id).then_with(|| a.path.cmp(&b.path)));
    }

    let mut scorer = Scorer::new(platform, root.repo);
    let limit = policy.limit.saturating_pow(2);
    if (deletions.len() + inferred_directories)
        .saturating_mul(additions.len() + inferred_directories)
        <= limit
    {
        scorer.match_files(
            &mut additions,
            &mut deletions,
            true,
            policy.percentage.unwrap(),
            &mut records,
        )?;
    }

    // Modified sources may be reused. Even a non-blob identity match consumes
    // its destination before gix decides whether the fuzzy copy pass is limited.
    for dst in additions.iter_mut().filter(|dst| dst.eligible && !dst.used) {
        let start = modifications.partition_point(|src| src.id < dst.id);
        let equal = modifications[start..]
            .iter()
            .take_while(|src| src.id == dst.id)
            .filter(|src| {
                src.mode.kind() == dst.mode.kind() || (src.mode.is_blob() && dst.mode.is_blob())
            });
        let mut first = None;
        for src in equal {
            first.get_or_insert(src);
            if src.name() == dst.name() {
                first = Some(src);
                break;
            }
        }
        if let Some(src) = first {
            dst.used = true;
            if dst.mode.is_blob() {
                records.push(record(src, dst));
            }
        }
    }

    let remaining = additions.iter().filter(|dst| !dst.used).count();
    if modifications.len().saturating_mul(remaining) <= limit {
        scorer.match_files(
            &mut additions,
            &mut modifications,
            false,
            policy.copies.unwrap().percentage.unwrap(),
            &mut records,
        )?;
    }
    tracing::debug!(
        compared = scorer.compared,
        rejected = scorer.rejected,
        exact_diffs = scorer.exact,
        "copy similarity candidates"
    );
    Ok(Some(records))
}

// Weight by bytes, including line endings. A hash collision can only make
// the bound more generous: a positive match always requires the real diff.
type Summary = Vec<(u64, usize)>;

fn summarize(data: &[u8], hashes: &RandomState, budget: usize) -> Option<Summary> {
    let count = data.iter().filter(|&&b| b == b'\n').count()
        + usize::from(!data.is_empty() && !data.ends_with(b"\n"));
    if count > budget / size_of::<(u64, usize)>() {
        return None;
    }
    let mut lines = Vec::with_capacity(count);
    for line in blob::sources::byte_lines(data) {
        lines.push((hashes.hash_one(line), line.len()));
    }
    lines.sort_unstable_by_key(|&(hash, _)| hash);
    lines.dedup_by(|later, earlier| {
        if later.0 == earlier.0 {
            earlier.1 += later.1;
            true
        } else {
            false
        }
    });
    Some(lines)
}

fn common_bytes(mut left: &[(u64, usize)], mut right: &[(u64, usize)]) -> usize {
    let mut common = 0;
    while let (Some(a), Some(b)) = (left.first(), right.first()) {
        match a.0.cmp(&b.0) {
            std::cmp::Ordering::Less => left = &left[1..],
            std::cmp::Ordering::Greater => right = &right[1..],
            std::cmp::Ordering::Equal => {
                common += a.1.min(b.1);
                left = &left[1..];
                right = &right[1..];
            }
        }
    }
    common
}

struct Scorer<'a> {
    platform: &'a mut blob::Platform,
    repo: &'a gix::Repository,
    hashes: RandomState,
    compared: usize,
    rejected: usize,
    exact: usize,
}

impl<'a> Scorer<'a> {
    fn new(platform: &'a mut blob::Platform, repo: &'a gix::Repository) -> Self {
        Self {
            platform,
            repo,
            hashes: RandomState::new(),
            compared: 0,
            rejected: 0,
            exact: 0,
        }
    }

    fn match_files(
        &mut self,
        destinations: &mut [Entry],
        sources: &mut [Entry],
        consume: bool,
        threshold: f32,
        records: &mut Vec<TreeCopyRecord>,
    ) -> gix::Result<()> {
        if destinations.is_empty() || sources.is_empty() {
            return Ok(());
        }
        // The source summaries live for one pass. Only the current destination
        // is pinned. Account for vector capacity even after duplicate removal.
        let mut summaries: Vec<Option<Option<Summary>>> =
            (0..sources.len()).map(|_| None).collect();
        let mut available =
            SUMMARY_BUDGET / 2 - summaries.capacity() * size_of::<Option<Option<Summary>>>();
        for dst in destinations
            .iter_mut()
            .filter(|dst| dst.eligible && !dst.used && dst.mode.is_blob())
        {
            let mut loaded = false;
            let mut dst_summary = None;
            let mut best: Option<(usize, f32, bool)> = None;
            for (index, src) in sources
                .iter()
                .enumerate()
                .filter(|(_, src)| !src.used && src.mode.is_blob())
            {
                if !loaded {
                    dst.set(self.platform, ResourceKind::NewOrDestination, self.repo)?;
                    loaded = true;
                }
                src.set(self.platform, ResourceKind::OldOrSource, self.repo)?;
                let prep = self.platform.prepare_diff()?;
                let blob::platform::prepare_diff::Operation::InternalDiff { algorithm } =
                    prep.operation
                else {
                    continue;
                };
                self.compared += 1;
                let old = prep.old.data.as_slice().unwrap_or_default();
                let new = prep.new.data.as_slice().unwrap_or_default();
                let total = old.len().max(new.len()) as f32;
                if (old.len().min(new.len()) as f32) < threshold * total {
                    self.rejected += 1;
                    continue;
                }
                let new_lines = dst_summary
                    .get_or_insert_with(|| summarize(new, &self.hashes, SUMMARY_BUDGET / 2));
                let old_lines = summaries[index].get_or_insert_with(|| {
                    let lines = summarize(old, &self.hashes, available)?;
                    available -= lines.capacity() * size_of::<(u64, usize)>();
                    Some(lines)
                });
                if let (Some(a), Some(b)) = (old_lines, new_lines) {
                    if common_bytes(a, b) as f32 / total < threshold {
                        self.rejected += 1;
                        continue;
                    }
                }
                self.exact += 1;
                let tokens =
                    blob::InternedInput::new(prep.old.intern_source(), prep.new.intern_source());
                let diff = blob::Diff::compute(algorithm, &tokens);
                let removed: usize = diff
                    .hunks()
                    .flat_map(|h| h.before)
                    .map(|n| tokens.interner[tokens.before[n as usize]].len())
                    .sum();
                let score = (old.len() - removed) as f32 / total;
                let same_name = src.name() == dst.name();
                if score >= threshold
                    && best.is_none_or(|(_, prev, preferred)| {
                        score > prev || (score == prev && same_name && !preferred)
                    })
                {
                    best = Some((index, score, same_name));
                }
            }
            if let Some((index, _, _)) = best {
                records.push(record(&sources[index], dst));
                dst.used = true;
                sources[index].used = consume;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upper_bound_counts_complete_lines_and_repetitions() {
        let hashes = RandomState::new();
        let summary = |text| summarize(text, &hashes, usize::MAX).unwrap();
        let left = summary(b"a\na\nline\r\nx");
        let right = summary(b"a\nline\nx\nx");
        assert_eq!(common_bytes(&left, &right), 3);
        assert_eq!(common_bytes(&summary(b""), &right), 0);
        let required = size_of::<(u64, usize)>() * 2;
        assert!(summarize(b"a\nb", &hashes, required - 1).is_none());
        assert!(summarize(b"a\nb", &hashes, required).is_some());
    }
}
