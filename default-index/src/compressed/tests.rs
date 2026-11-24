use tempfile::TempDir;

use super::*;
use crate::composite::AsCompositeIndex as _;
use crate::rev_walk::RevWalkBuilder;
use crate::skeleton::tests::cached_index;

#[test]
fn repeated_sweeps_share_exact_parents_including_octopus_merges() {
    let dir = TempDir::new().unwrap();
    let rows = [vec![], vec![0], vec![0], vec![0], vec![3, 1, 2], vec![4]];
    let cached = cached_index(dir.path(), &rows);
    let index = cached.as_composite();
    let cache = index.sweep_parents.as_ref().unwrap();
    let query = || {
        sweep_merge_bases(
            index,
            Pos(5),
            BinaryHeap::from([Pos(5)]),
            BinaryHeap::from([Pos(2)]),
            vec![],
        )
    };
    assert_eq!(query(), vec![Pos(2)]);
    assert!(cache.table.get().is_none());
    for _ in 0..16 {
        assert_eq!(query(), vec![Pos(2)]);
    }
    let table = cache.table.get().unwrap().as_ref().unwrap();
    let targets = vec![Pos(5), Pos(3), Pos(2), Pos(1), Pos(0)];
    assert_eq!(
        index
            .commits()
            .wide_merge_heads(targets.clone(), cache.loaded()),
        index.commits().heads_pos(targets)
    );
    for i in 0..index.commits().num_commits() {
        let pos = Pos(i);
        assert_eq!(
            table.at(pos),
            index
                .commits()
                .entry_by_pos(pos)
                .parent_positions()
                .as_slice()
        );
    }
}

fn check(parents: &[Vec<u32>]) {
    let dir = TempDir::new().unwrap();
    let cached = cached_index(dir.path(), parents);
    let index = cached.as_composite();
    let reader = index
        .graph_cache()
        .unwrap()
        .shared(index.commits())
        .unwrap();
    let positions: Vec<_> = (0..parents.len() as u32).map(Pos).collect();
    for &head in &positions {
        let mut reachable = Reachability::new(Some(reader.clone()), vec![head]);
        // Deliberately query out of order and more than once.
        for &target in positions.iter().rev().chain(&positions) {
            assert_eq!(
                reachable.contains(index, target),
                index.commits().is_ancestor_pos(target, head),
                "{head:?} -> {target:?}"
            );
        }
        for &root in &positions {
            let actual = Ancestors::new(reader.clone(), vec![head], vec![root])
                .attach(index)
                .collect::<Vec<_>>();
            let expected = RevWalkBuilder::new(index)
                .wanted_heads(vec![head])
                .unwanted_roots(vec![root])
                .ancestors()
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{head:?} ~ {root:?}");
            assert_eq!(
                common_ancestors_with_heap_limit::<1>(index, vec![head], vec![root]),
                index.commits().common_ancestors_pos(vec![head], vec![root])
            );
            assert_eq!(
                common_ancestors(index, vec![head], vec![root]),
                index.commits().common_ancestors_pos(vec![head], vec![root])
            );
        }
    }
    for stride in 1..=5 {
        let candidates: Vec<_> = positions.iter().rev().step_by(stride).copied().collect();
        assert_eq!(
            heads(index, candidates.clone()),
            index.commits().heads_pos(candidates)
        );
    }
}

#[test]
fn chains_interleaved_forks_merges_and_multiple_roots() {
    check(&[
        vec![],
        vec![0],
        vec![1],
        vec![0],
        vec![2],
        vec![3],
        vec![4, 5],
        vec![6],
        vec![],
        vec![8],
        vec![7, 9],
        vec![10],
        vec![11],
        vec![12],
    ]);
    check(
        &(0..50)
            .map(|p| if p == 0 { vec![] } else { vec![p - 1] })
            .collect::<Vec<_>>(),
    );
}

#[test]
fn generated_dags_match_original_algorithms() {
    for seed in 0..12_u64 {
        let mut random = seed + 1;
        let mut parents = vec![vec![]];
        for pos in 1..32 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let first = (random >> 32) as u32 % pos;
            let mut row = vec![first];
            if random & 3 == 0 && pos > 1 {
                let second = (random >> 16) as u32 % pos;
                if first != second {
                    row.push(second);
                }
            }
            parents.push(row);
        }
        check(&parents);
    }
}

#[test]
fn range_filter_order_and_early_consumption() {
    let dir = TempDir::new().unwrap();
    let parents: Vec<_> = (0..10_000)
        .map(|p| if p == 0 { vec![] } else { vec![p - 1] })
        .collect();
    let cached = cached_index(dir.path(), &parents);
    let index = cached.as_composite();
    let reader = index
        .graph_cache()
        .unwrap()
        .shared(index.commits())
        .unwrap();
    let mut walk = Ancestors::new(reader.clone(), vec![Pos(9999)], Vec::new());
    assert_eq!(walk.next(index), Some(Pos(9999)));
    assert_eq!(walk.last, Some(Pos(9999)));
    assert!(walk.excluded.positions.is_none());
    let mut reachable = Reachability::new(Some(reader), vec![Pos(9999)]);
    assert!(reachable.contains(index, Pos(0)));
    assert_eq!(
        reachable.point_visits, 2,
        "ordinary members must not be materialized for membership"
    );
    assert_eq!(reachable.chains.len(), 1);
    let mut visits = Vec::new();
    let result = heads_from_range_and_filter(
        index,
        vec![Pos(100)],
        vec![Pos(9999)],
        &jj_core::revset_backend::PARENTS_RANGE_FULL,
        |pos| {
            visits.push(pos);
            Ok::<_, ()>(pos.0 % 7 == 0)
        },
    )
    .unwrap();
    let mut old_visits = Vec::new();
    let expected = index
        .commits()
        .heads_from_range_and_filter(
            vec![Pos(100)],
            vec![Pos(9999)],
            &jj_core::revset_backend::PARENTS_RANGE_FULL,
            |pos| {
                old_visits.push(pos);
                Ok::<_, ()>(pos.0 % 7 == 0)
            },
        )
        .unwrap();
    assert_eq!(result, expected);
    assert_eq!(visits, old_visits);
}

#[test]
fn multiple_heads_ranges_and_common_ancestors_match_original() {
    let parents = [
        vec![],
        vec![0],
        vec![1],
        vec![0],
        vec![3],
        vec![2, 4],
        vec![5],
        vec![6],
        vec![4],
        vec![8],
        vec![7, 9],
        vec![10],
    ];
    let dir = TempDir::new().unwrap();
    let cached = cached_index(dir.path(), &parents);
    let index = cached.as_composite();
    let reader = index
        .graph_cache()
        .unwrap()
        .shared(index.commits())
        .unwrap();
    let groups = [
        vec![],
        vec![Pos(11)],
        vec![Pos(7), Pos(9)],
        vec![Pos(2), Pos(4), Pos(8)],
        vec![Pos(0), Pos(6)],
    ];
    for wanted in &groups {
        for unwanted in &groups {
            let actual = Ancestors::new(reader.clone(), wanted.clone(), unwanted.clone())
                .attach(index)
                .collect::<Vec<_>>();
            let expected = RevWalkBuilder::new(index)
                .wanted_heads(wanted.clone())
                .unwanted_roots(unwanted.clone())
                .ancestors()
                .collect::<Vec<_>>();
            assert_eq!(actual, expected);
            assert_eq!(
                common_ancestors(index, wanted.clone(), unwanted.clone()),
                index
                    .commits()
                    .common_ancestors_pos(wanted.clone(), unwanted.clone())
            );
            assert_eq!(
                common_ancestors_with_heap_limit::<1>(index, wanted.clone(), unwanted.clone()),
                index
                    .commits()
                    .common_ancestors_pos(wanted.clone(), unwanted.clone())
            );
            for residue in 0..3 {
                let mut seen = Vec::new();
                let actual = heads_from_range_and_filter(
                    index,
                    unwanted.clone(),
                    wanted.clone(),
                    &jj_core::revset_backend::PARENTS_RANGE_FULL,
                    |pos| {
                        seen.push(pos);
                        Ok::<_, ()>(pos.0 % 3 == residue)
                    },
                )
                .unwrap();
                let mut old_seen = Vec::new();
                let expected = index
                    .commits()
                    .heads_from_range_and_filter(
                        unwanted.clone(),
                        wanted.clone(),
                        &jj_core::revset_backend::PARENTS_RANGE_FULL,
                        |pos| {
                            old_seen.push(pos);
                            Ok::<_, ()>(pos.0 % 3 == residue)
                        },
                    )
                    .unwrap();
                assert_eq!(actual, expected);
                assert_eq!(seen, old_seen);
            }
        }
    }
}

#[test]
#[ignore = "performance workload, not a correctness suite"]
fn topology_workload() {
    use std::hint::black_box;
    use std::time::Instant;
    for (name, count, merges) in [
        ("small", 32, false),
        ("long-chain", 100_000, false),
        ("merge-rich", 100_000, true),
        ("interleaved", 100_000, false),
    ] {
        let parents: Vec<_> = (0..count)
            .map(|pos| {
                if name == "interleaved" {
                    if pos < 2 { vec![] } else { vec![pos - 2] }
                } else if pos == 0 {
                    vec![]
                } else if merges && pos > 2 {
                    vec![pos - 1, pos - 3]
                } else {
                    vec![pos - 1]
                }
            })
            .collect();
        let dir = TempDir::new().unwrap();
        let cached = cached_index(dir.path(), &parents);
        let index = cached.as_composite();
        let started = Instant::now();
        let reader = index
            .graph_cache()
            .unwrap()
            .shared(index.commits())
            .unwrap();
        let cold = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        index
            .graph_cache()
            .unwrap()
            .clone()
            .readonly()
            .shared(index.commits())
            .unwrap();
        let warm = started.elapsed().as_secs_f64() * 1000.0;
        let heads = if name == "interleaved" {
            vec![Pos(count - 1), Pos(count - 2)]
        } else {
            vec![Pos(count - 1)]
        };
        let targets: Vec<_> = (0..89).map(|i| Pos(i * (count - 1) / 88)).collect();
        let expected: Vec<_> = RevWalkBuilder::new(index)
            .wanted_heads(heads.clone())
            .ancestors()
            .collect();
        assert_eq!(
            Ancestors::new(reader.clone(), heads.clone(), vec![])
                .attach(index)
                .collect::<Vec<_>>(),
            expected
        );
        use futures::TryStreamExt as _;
        use jj_core::revset_backend::Revset as _;
        use pollster::FutureExt as _;
        let target_ids: Vec<_> = targets
            .iter()
            .map(|&pos| index.commits().entry_by_pos(pos).commit_id())
            .collect();
        for operation in ["membership", "full-output", "heads", "heads-sparse"] {
            for variant in ["original", "compressed"] {
                for iteration in 0..12 {
                    let started = Instant::now();
                    let query = crate::revset_engine::ancestor_query_for_test(
                        index.clone(),
                        heads.clone(),
                        variant == "compressed",
                    );
                    if operation == "heads" || operation == "heads-sparse" {
                        let candidates = if operation == "heads" {
                            (0..count).rev().map(Pos).collect()
                        } else {
                            let mut positions = heads.clone();
                            positions.push(Pos(count / 3));
                            positions.sort_unstable_by(|a, b| b.cmp(a));
                            positions.dedup();
                            positions
                        };
                        let result = if variant == "original" {
                            index.commits().heads_pos(candidates)
                        } else {
                            super::heads(index, candidates)
                        };
                        assert_eq!(black_box(result), heads.clone());
                    } else if operation == "full-output" {
                        let result = query.stream().try_collect::<Vec<_>>().block_on().unwrap();
                        assert_eq!(black_box(result.len()), count as usize);
                    } else {
                        let contains = query.containing_fn();
                        for target in &target_ids {
                            assert!(black_box(contains(target).block_on().unwrap()));
                        }
                    }
                    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                    println!(
                        "{{\"case\":\"{name}\",\"operation\":\"{operation}\",\"count\":{count},\"variant\":\"{variant}\",\"iteration\":{iteration},\"retained\":{},\"elapsed_ms\":{elapsed},\"cold_build_ms\":{cold},\"warm_load_ms\":{warm}}}",
                        iteration >= 2
                    );
                }
            }
        }
    }
}
