use std::cell::Cell;

use tempfile::TempDir;

use super::*;
use crate::composite::AsCompositeIndex as _;
use crate::rev_walk::EagerRevWalk;
use crate::skeleton::tests::cached_index;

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
