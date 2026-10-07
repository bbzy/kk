// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Position-ordered traversal for merge-base queries whose heap walk grows long.

use std::collections::BinaryHeap;

use super::entry::GlobalCommitPosition as Pos;

const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const DOMINATED: u8 = 4;

pub(super) const HEAP_STEPS: usize = 512;

/// Include already discovered bases, which can lie above either frontier.
/// Each position needs one mark byte and one occupancy bit (9 MiB total).
pub(super) fn bounded_max(frontier_max: Pos, common: &[Pos]) -> Option<Pos> {
    let max = common
        .first()
        .copied()
        .map_or(frontier_max, |pos| pos.max(frontier_max));
    (max.0 < 8 * 1024 * 1024).then_some(max)
}

struct MergeBaseFrontier {
    marks: Vec<u8>,
    occupied: Vec<u64>,
    live_left: usize,
    live_right: usize,
}

fn live_on(mark: u8, side: u8) -> usize {
    usize::from(mark & (side | DOMINATED) == side)
}

impl MergeBaseFrontier {
    fn mark(&mut self, pos: Pos, mark: u8) {
        let slot = pos.0 as usize;
        let old = self.marks[slot];
        let new = old | mark;
        if old == new {
            return;
        }
        self.marks[slot] = new;
        if old == 0 {
            self.occupied[slot / 64] |= 1 << (slot % 64);
        }
        self.live_left = self.live_left - live_on(old, LEFT) + live_on(new, LEFT);
        self.live_right = self.live_right - live_on(old, RIGHT) + live_on(new, RIGHT);
    }
}

/// Process children before their parents. A common node is maximal exactly
/// when no previously emitted common descendant has marked it as dominated.
pub(super) fn sweep<I: IntoIterator<Item = Pos>>(
    max: Pos,
    left: BinaryHeap<Pos>,
    right: BinaryHeap<Pos>,
    common: Vec<Pos>,
    mut parents: impl FnMut(Pos) -> I,
) -> Vec<Pos> {
    let len = max.0 as usize + 1;
    let mut frontier = MergeBaseFrontier {
        marks: vec![0; len],
        occupied: vec![0; len.div_ceil(64)],
        live_left: 0,
        live_right: 0,
    };
    for pos in left {
        frontier.mark(pos, LEFT);
    }
    for pos in right {
        frontier.mark(pos, RIGHT);
    }
    // Equality in the heap walk removes the node from both queues without
    // expanding its parents. Seed it on both sides to cover its ancestry.
    for pos in common {
        frontier.mark(pos, LEFT | RIGHT);
    }
    let mut bases = Vec::new();
    for word in (0..frontier.occupied.len()).rev() {
        while frontier.occupied[word] != 0 {
            if frontier.live_left == 0 || frontier.live_right == 0 {
                return bases;
            }
            let bit = 63 - frontier.occupied[word].leading_zeros();
            frontier.occupied[word] &= !(1_u64 << bit);
            let slot = word * 64 + bit as usize;
            let pos = Pos(slot as u32);
            let mark = frontier.marks[slot];
            frontier.live_left -= live_on(mark, LEFT);
            frontier.live_right -= live_on(mark, RIGHT);
            let inherited = if mark == LEFT | RIGHT {
                bases.push(pos);
                DOMINATED
            } else {
                mark
            };
            for parent in parents(pos) {
                frontier.mark(parent, inherited);
            }
        }
    }
    bases
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composite::AsCompositeIndex as _;
    use crate::skeleton::tests::index_for;

    #[test]
    fn uncompressed_long_walk_preserves_multiple_bases_and_order() {
        // Two parallel histories start at the same two independent roots.
        let mut parents = vec![vec![], vec![], vec![1, 0], vec![0, 1]];
        for pos in 4..1400 {
            parents.push(vec![pos - 2]);
        }
        // The third common base is popped before the walk switches to marks.
        parents.push(vec![]);
        let index = index_for(&parents);
        let commits = index.as_composite().commits();
        let left = vec![Pos(1398), Pos(1400), Pos(1398)];
        let right = vec![Pos(1399), Pos(1400)];
        assert_eq!(
            commits.common_ancestors_pos(left, right),
            [Pos(1400), Pos(1), Pos(0)]
        );
    }
}
