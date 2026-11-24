use std::cell::Cell;

use tempfile::TempDir;

use super::*;
use crate::composite::AsCompositeIndex as _;
use crate::rev_walk::EagerRevWalk;
use crate::skeleton::tests::cached_index;

#[test]
fn compact_target_sets_match_position_bitsets_with_shared_ids() {
    let mut ids = TargetIds::new();
    let mut random = 0x369a_784b_u64;
    for _ in 0..4 {
        let mut compact = EdgeTargetSet::default();
        let mut reference = PositionsBitSet::with_max_pos(GlobalCommitPosition(1_000_000));
        for _ in 0..2_000 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let position = GlobalCommitPosition(((random >> 32) % 257) as u32 * 3_899);
            assert_eq!(
                compact.get_set(position, &mut ids),
                reference.get_set(position),
            );
        }
    }
    assert_eq!(ids.len(), 257);
}

#[test]
fn sparse_eighty_nine_targets_use_two_inline_words() {
    let mut ids = TargetIds::new();
    let mut targets = EdgeTargetSet::default();
    assert!(targets.words.is_empty());
    assert!(ids.is_empty());
    for number in 0..89 {
        let position = GlobalCommitPosition(number * 10_000);
        assert!(!targets.get_set(position, &mut ids));
        assert!(targets.get_set(position, &mut ids));
    }
    assert_eq!(ids.len(), 89);
    assert_eq!(targets.words.len(), 2);
    assert!(!targets.words.spilled());
}

#[test]
fn compact_sets_grow_across_word_and_inline_boundaries_independently() {
    let mut ids = TargetIds::new();
    let mut first = EdgeTargetSet::default();
    let mut second = EdgeTargetSet::default();
    for number in 0..129 {
        let position = GlobalCommitPosition(1_000_000 - number * 7_000);
        assert!(!first.get_set(position, &mut ids));
        if number == 63 {
            assert_eq!(first.words.len(), 1);
        } else if number == 64 {
            assert_eq!(first.words.len(), 2);
        } else if number == 127 {
            assert!(!first.words.spilled());
        }
    }
    assert_eq!(first.words.len(), 3);
    assert!(first.words.spilled());
    let last = GlobalCommitPosition(1_000_000 - 128 * 7_000);
    assert!(!second.get_set(last, &mut ids));
    assert!(second.get_set(last, &mut ids));
    assert!(first.get_set(last, &mut ids));
    assert_eq!(ids.len(), 129);
}

#[test]
fn missing_targets_share_deduplication_without_becoming_selected() {
    let dir = TempDir::new().unwrap();
    let parents = vec![
        vec![],
        vec![0],
        vec![0],
        vec![1, 2],
        vec![3],
        vec![3, 1],
        vec![4, 5],
    ];
    let cached = cached_index(dir.path(), &parents);
    for compressed in [false, true] {
        let mut index = cached.as_composite().clone();
        if !compressed {
            index.set_graph_cache(None);
        }
        for skip in [false, true] {
            let input = [6, 1].into_iter().map(|pos| Ok(GlobalCommitPosition(pos)));
            let mut walk = RevsetGraphWalk::new(Box::new(EagerRevWalk::new(input)), skip);
            let first = walk.next(&index).unwrap().unwrap();
            let id = |pos| {
                index
                    .commits()
                    .entry_by_pos(GlobalCommitPosition(pos))
                    .commit_id()
            };
            assert_eq!(
                first.1,
                vec![GraphEdge::indirect(id(1)), GraphEdge::missing(id(2))]
            );
            assert_eq!(walk.target_ids.len(), 2);
            assert!(walk.target_ids.contains_key(&GlobalCommitPosition(2)));
            assert_eq!(
                walk.next(&index).unwrap().unwrap().1,
                vec![GraphEdge::missing(id(0))]
            );
            assert!(walk.next(&index).is_none());
        }
    }
}

#[test]
fn directly_selected_parents_do_not_allocate_target_ids() {
    let dir = TempDir::new().unwrap();
    let parents = vec![vec![], vec![0], vec![0], vec![1, 2]];
    let cached = cached_index(dir.path(), &parents);
    let input = (0..4).rev().map(|pos| Ok(GlobalCommitPosition(pos)));
    let mut walk = RevsetGraphWalk::new(Box::new(EagerRevWalk::new(input)), true);
    while let Some(node) = walk.next(cached.as_composite()) {
        node.unwrap();
    }
    assert!(walk.target_ids.is_empty());
}

#[test]
fn compact_dedup_does_not_read_later_revset_errors_early() {
    let dir = TempDir::new().unwrap();
    let parents: Vec<_> = (0..100)
        .map(|pos| if pos == 0 { vec![] } else { vec![pos - 1] })
        .collect();
    let cached = cached_index(dir.path(), &parents);
    let consumed = Cell::new(0);
    let input = [
        Ok(GlobalCommitPosition(99)),
        Ok(GlobalCommitPosition(50)),
        Err(RevsetEvaluationError::Other("later error".into())),
    ]
    .into_iter()
    .inspect(|_| consumed.set(consumed.get() + 1));
    let mut walk = RevsetGraphWalk::new(Box::new(EagerRevWalk::new(input)), true);
    walk.next(cached.as_composite()).unwrap().unwrap();
    assert_eq!(consumed.get(), 2);
    assert!(walk.next(cached.as_composite()).unwrap().is_err());
    assert_eq!(consumed.get(), 3);
}

fn graph(index: &CompositeIndex, selected: &[u32], skip: bool) -> Vec<GraphNode<CommitId>> {
    let input = selected
        .iter()
        .copied()
        .rev()
        .map(|pos| Ok(GlobalCommitPosition(pos)));
    let mut walk = RevsetGraphWalk::new(Box::new(EagerRevWalk::new(input)), skip);
    let mut result = vec![];
    while let Some(node) = walk.next(index) {
        result.push(node.unwrap());
    }
    result
}

#[test]
fn compressed_walk_matches_parent_walk_for_random_dags_and_selections() {
    let mut random = 0x2a3f_876d_u64;
    for _ in 0..12 {
        let dir = TempDir::new().unwrap();
        let mut parents = vec![vec![]];
        for pos in 1..16_u32 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let mut chosen = vec![(random as u32) % pos];
            if random >> 60 == 0 {
                chosen.clear();
            } else if random >> 62 == 0 {
                let other = ((random >> 32) as u32) % pos;
                if !chosen.contains(&other) {
                    chosen.push(other);
                }
            }
            parents.push(chosen);
        }
        let cached = cached_index(dir.path(), &parents);
        let mut ordinary = cached.as_composite().clone();
        ordinary.set_graph_cache(None);
        for _ in 0..24 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let selected: Vec<_> = (0..16).filter(|pos| random & (1 << pos) != 0).collect();
            for skip in [false, true] {
                assert_eq!(
                    graph(cached.as_composite(), &selected, skip),
                    graph(&ordinary, &selected, skip),
                    "parents={parents:?}, selected={selected:?}, skip={skip}"
                );
            }
        }
    }
}

#[test]
fn long_interleaved_chains_skip_members_and_keep_selected_interior_nodes() {
    let dir = TempDir::new().unwrap();
    let mut parents = vec![vec![], vec![0], vec![0]];
    for pos in 3..20_003 {
        parents.push(vec![pos - 2]);
    }
    parents.push(vec![20_001, 20_002]);
    let cached = cached_index(dir.path(), &parents);
    let mut ordinary = cached.as_composite().clone();
    ordinary.set_graph_cache(None);
    for selected in [
        vec![0, 73, 2_002, 20_003],
        vec![73, 2_002, 20_003],
        vec![20_003],
    ] {
        for skip in [false, true] {
            assert_eq!(
                graph(cached.as_composite(), &selected, skip),
                graph(&ordinary, &selected, skip)
            );
        }
    }
    let input = [20_003, 0]
        .into_iter()
        .map(|pos| Ok(GlobalCommitPosition(pos)));
    let mut walk = RevsetGraphWalk::new(Box::new(EagerRevWalk::new(input)), true);
    walk.next(cached.as_composite()).unwrap().unwrap();
    assert!(walk.skeleton.is_some());
    assert!(
        walk.edges.len() < 10,
        "must not materialize all hidden chain members"
    );
}

#[test]
fn jump_does_not_consume_revset_beyond_nearest_selected_chain_member() {
    let dir = TempDir::new().unwrap();
    let parents: Vec<_> = (0..100)
        .map(|pos| if pos == 0 { vec![] } else { vec![pos - 1] })
        .collect();
    let cached = cached_index(dir.path(), &parents);
    let consumed = Cell::new(0);
    let input = [99, 50, 0].into_iter().map(|pos| {
        consumed.set(consumed.get() + 1);
        Ok(GlobalCommitPosition(pos))
    });
    let mut walk = RevsetGraphWalk::new(Box::new(EagerRevWalk::new(input)), false);
    let first = walk.next(cached.as_composite()).unwrap().unwrap();
    assert_eq!(consumed.get(), 2);
    assert_eq!(
        first.1,
        vec![GraphEdge::indirect(
            cached
                .as_composite()
                .commits()
                .entry_by_pos(GlobalCommitPosition(50))
                .commit_id()
        )]
    );
}

#[test]
fn no_cache_is_built_when_no_selected_ancestor_can_be_reached() {
    let dir = TempDir::new().unwrap();
    let parents: Vec<_> = (0..1_000)
        .map(|pos| if pos == 0 { vec![] } else { vec![pos - 1] })
        .collect();
    let cached = cached_index(dir.path(), &parents);
    let mut ordinary = cached.as_composite().clone();
    ordinary.set_graph_cache(None);
    assert_eq!(
        graph(cached.as_composite(), &[999], true),
        graph(&ordinary, &[999], true)
    );
    assert!(!dir.path().join("skeleton.sqlite").exists());
}

#[test]
fn repeated_target_positions_keep_current_edge_kinds_and_missing_edges() {
    let dir = TempDir::new().unwrap();
    let index = cached_index(dir.path(), &[vec![], vec![0], vec![0], vec![1]]);
    let commits = index.as_composite().commits();
    let mut walk = RevsetGraphWalk::new(Box::new(EagerRevWalk::new(std::iter::empty())), true);
    let ancestor = GlobalCommitPosition(1);
    let tip = GlobalCommitPosition(3);
    let sibling = GlobalCommitPosition(2);
    let mut first = vec![
        GraphEdge::indirect(tip),
        GraphEdge::direct(ancestor),
        GraphEdge::indirect(sibling),
    ];
    walk.remove_transitive_edges(commits, &mut first);
    assert_eq!(
        first,
        [GraphEdge::indirect(tip), GraphEdge::indirect(sibling)]
    );
    let mut second = vec![
        GraphEdge::direct(tip),
        GraphEdge::missing(ancestor),
        GraphEdge::indirect(ancestor),
        GraphEdge::direct(sibling),
    ];
    walk.remove_transitive_edges(commits, &mut second);
    assert_eq!(
        second,
        [
            GraphEdge::direct(tip),
            GraphEdge::missing(ancestor),
            GraphEdge::direct(sibling)
        ]
    );
}

#[test]
fn wide_merge_keeps_order_edge_kinds_and_missing_ancestors() {
    let dir = TempDir::new().unwrap();
    let mut parents = vec![vec![]];
    parents.extend((1..=8).map(|_| vec![0]));
    parents.push(vec![2, 5]);
    let index = cached_index(dir.path(), &parents);
    let mut walk = RevsetGraphWalk::new(Box::new(EagerRevWalk::new(std::iter::empty())), true);
    let pos = GlobalCommitPosition;
    let mut edges = vec![
        GraphEdge::direct(pos(3)),
        GraphEdge::missing(pos(2)),
        GraphEdge::indirect(pos(8)),
        GraphEdge::direct(pos(2)),
        GraphEdge::indirect(pos(1)),
        GraphEdge::direct(pos(9)),
        GraphEdge::direct(pos(4)),
        GraphEdge::direct(pos(5)),
        GraphEdge::indirect(pos(6)),
        GraphEdge::direct(pos(7)),
        GraphEdge::indirect(pos(3)),
    ];
    walk.remove_transitive_edges(index.as_composite().commits(), &mut edges);
    assert_eq!(
        edges,
        [
            GraphEdge::direct(pos(3)),
            GraphEdge::missing(pos(2)),
            GraphEdge::indirect(pos(8)),
            GraphEdge::indirect(pos(1)),
            GraphEdge::direct(pos(9)),
            GraphEdge::direct(pos(4)),
            GraphEdge::indirect(pos(6)),
            GraphEdge::direct(pos(7)),
            GraphEdge::indirect(pos(3)),
        ]
    );

    let mut reordered: Vec<_> = (1..=9).map(|n| GraphEdge::indirect(pos(n))).collect();
    reordered.extend([GraphEdge::missing(pos(5)), GraphEdge::direct(pos(9))]);
    walk.remove_transitive_edges(index.as_composite().commits(), &mut reordered);
    assert_eq!(walk.wide_heads.len(), 1);
    assert_eq!(
        reordered,
        [
            GraphEdge::indirect(pos(1)),
            GraphEdge::indirect(pos(3)),
            GraphEdge::indirect(pos(4)),
            GraphEdge::indirect(pos(6)),
            GraphEdge::indirect(pos(7)),
            GraphEdge::indirect(pos(8)),
            GraphEdge::indirect(pos(9)),
            GraphEdge::missing(pos(5)),
            GraphEdge::direct(pos(9)),
        ]
    );
}

#[test]
fn wide_heads_match_heap_across_bitmap_words() {
    use crate::skeleton::tests::index_for;

    // Two independent histories, with a merge whose parents straddle word boundaries.
    let mut parents = vec![vec![], vec![]];
    parents.extend((2..140).map(|pos| vec![pos - 2]));
    parents.push(vec![67, 130]);
    let index = index_for(&parents);
    let commits = index.as_composite().commits();
    for positions in [
        vec![140, 139, 131, 130, 129, 68, 67, 66, 65, 4, 3],
        vec![138, 137, 132, 131, 130, 69, 68, 67, 66, 5],
        vec![139, 138],
        vec![1, 0],
        vec![0],
        vec![],
    ] {
        let targets: Vec<_> = positions.into_iter().map(GlobalCommitPosition).collect();
        assert_eq!(
            commits.wide_merge_heads(targets.clone()),
            commits.heads_pos(targets)
        );
    }
}
