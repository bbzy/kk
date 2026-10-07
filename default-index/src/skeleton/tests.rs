use std::collections::HashSet;

use jj_core::backend::ChangeId;
use jj_core::backend::CommitId;
use tempfile::TempDir;

use super::*;
use crate::changed_path::CompositeChangedPathIndex;
use crate::composite::AsCompositeIndex as _;
use crate::mutable::MutableCommitIndexSegment;
use crate::readonly::DefaultReadonlyIndex;
use crate::readonly::FieldLengths;

pub(crate) fn index_for(parents: &[Vec<u32>]) -> DefaultReadonlyIndex {
    let mut segment = MutableCommitIndexSegment::full(FieldLengths {
        commit_id: 4,
        change_id: 16,
    });
    for (pos, parents) in parents.iter().enumerate() {
        segment.add_commit_data(
            CommitId::new((pos as u32).to_le_bytes().to_vec()),
            ChangeId::new((pos as u128).to_le_bytes().to_vec()),
            &parents
                .iter()
                .map(|parent| CommitId::new(parent.to_le_bytes().to_vec()))
                .collect::<Vec<_>>(),
        );
    }
    DefaultReadonlyIndex::from_segment(
        segment.freeze(),
        Arc::new(CompositeChangedPathIndex::null()),
    )
}

pub(crate) fn cached_index(dir: &Path, parents: &[Vec<u32>]) -> DefaultReadonlyIndex {
    let mut index = index_for(parents);
    index.set_graph_cache(GraphCacheSource::for_index(
        dir,
        index.readonly_commits(),
        index.num_commits(),
        true,
    ));
    index
}

fn linear(count: u32) -> Vec<Vec<u32>> {
    (0..count)
        .map(|pos| if pos == 0 { vec![] } else { vec![pos - 1] })
        .collect()
}

fn open(index: &DefaultReadonlyIndex) -> Skeleton {
    index
        .as_composite()
        .graph_cache()
        .unwrap()
        .open(index.as_composite().commits())
        .unwrap()
}

type ChainShape = Option<(u32, u32, Vec<u32>)>;

fn shape(cache: &Skeleton) -> Vec<ChainShape> {
    (0..cache.commits)
        .map(|pos| {
            cache.chain_at(pos).unwrap().map(|id| {
                let edge = cache.edge(id as u64).unwrap();
                (
                    edge.head,
                    edge.tail,
                    cache.data.tree_values(edge.members).unwrap(),
                )
            })
        })
        .collect()
}

fn special(cache: &Skeleton) -> Vec<u32> {
    (0..cache.commits)
        .filter(|&pos| cache.link(pos).unwrap() & ORDINARY == 0)
        .collect()
}

fn reachable_blocks(data: &Storage, root: u64, found: &mut HashSet<u64>) {
    if root == 0 || !found.insert(root) {
        return;
    }
    if data.summary(root).unwrap().height != 0 {
        for child in data.children(root).unwrap() {
            reachable_blocks(data, child, found);
        }
    }
}

#[test]
fn leaf_extension_reuses_chain_and_writes_bounded_delta() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(100_000);
    let base = cached_index(dir.path(), &parents);
    let before = open(&base);
    assert_eq!(special(&before), [0, 99_999]);
    let old = before
        .edge(before.chain_at(99_998).unwrap().unwrap() as u64)
        .unwrap();
    let mut old_blocks = HashSet::new();
    reachable_blocks(&before.data, old.members, &mut old_blocks);
    parents.push(vec![99_999]);
    let next = cached_index(dir.path(), &parents);
    let source = base.as_composite().graph_cache().unwrap();
    let target = next.as_composite().graph_cache().unwrap();
    source.update(target, next.as_composite().commits());
    let after = target
        .clone()
        .readonly()
        .open(next.as_composite().commits())
        .unwrap();
    let last = after.data.segments.last().unwrap();
    assert!(last.dag.len() < 20_000);
    assert!(last.chains.len() < 20_000);
    let edge = after
        .edge(after.chain_at(99_999).unwrap().unwrap() as u64)
        .unwrap();
    assert_eq!((edge.head, edge.first, edge.tail), (100_000, 99_999, 0));
    assert_eq!(after.data.summary(edge.members).unwrap().count, 99_999);
    let mut new_blocks = HashSet::new();
    reachable_blocks(&after.data, edge.members, &mut new_blocks);
    assert!(old_blocks.intersection(&new_blocks).count() > 80);
    assert_eq!(special(&open(&base)), [0, 99_999]);
}

#[test]
fn interior_fork_shares_both_halves_without_member_reassignment() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(100_000);
    let base = cached_index(dir.path(), &parents);
    let before = open(&base);
    let old = before
        .edge(before.chain_at(99_998).unwrap().unwrap() as u64)
        .unwrap();
    let mut old_blocks = HashSet::new();
    reachable_blocks(&before.data, old.members, &mut old_blocks);
    parents.push(vec![50_000]);
    let next = cached_index(dir.path(), &parents);
    base.as_composite().graph_cache().unwrap().update(
        next.as_composite().graph_cache().unwrap(),
        next.as_composite().commits(),
    );
    let after = open(&next);
    assert_eq!(special(&after), [0, 50_000, 99_999, 100_000]);
    let mut new_blocks = HashSet::new();
    for head in [50_000, 99_999] {
        let edge = after.edges(head).unwrap().1[0];
        reachable_blocks(&after.data, edge.members, &mut new_blocks);
        assert!(!after.data.tree_contains(edge.members, 50_000).unwrap());
    }
    assert!(old_blocks.intersection(&new_blocks).count() > 80);
    assert!(after.data.segments.last().unwrap().chains.len() < 20_000);
    // A member's slot retains its sole child, not a chain ID to rewrite.
    for pos in [1, 49_999, 50_001, 99_998] {
        assert_eq!(before.link(pos).unwrap(), after.link(pos).unwrap());
    }
    assert_eq!(special(&before), [0, 99_999]);
}

#[test]
fn splits_merges_multiple_roots_and_snapshot_branches_match_full_builds() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(18);
    let mut current = cached_index(dir.path(), &parents);
    open(&current);
    for added in [
        vec![8],
        vec![18],
        vec![17],
        vec![19, 20],
        vec![21],
        vec![],
        vec![23],
    ] {
        let previous = current;
        parents.push(added);
        current = cached_index(dir.path(), &parents);
        previous.as_composite().graph_cache().unwrap().update(
            current.as_composite().graph_cache().unwrap(),
            current.as_composite().commits(),
        );
        let cached = open(&current);
        let reference = Skeleton::build(current.as_composite().commits()).unwrap();
        assert_eq!(shape(&cached), shape(&reference));
        assert_eq!(special(&cached), special(&reference));
        assert_eq!(cached.nonempty, reference.nonempty);
    }
    let mut sibling = linear(18);
    sibling.push(vec![3]);
    let base = cached_index(dir.path(), &linear(18));
    let branch = cached_index(dir.path(), &sibling);
    base.as_composite().graph_cache().unwrap().update(
        branch.as_composite().graph_cache().unwrap(),
        branch.as_composite().commits(),
    );
    assert!(special(&open(&branch)).contains(&3));
    assert!(!special(&open(&current)).contains(&3));
}

#[test]
fn generated_incremental_topologies_match_fresh_builds() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(8);
    let mut current = cached_index(dir.path(), &parents);
    open(&current);
    let mut random = 0x617d_482b_u64;
    for pos in 8..180_u32 {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        let first = (random >> 32) as u32 % pos;
        let second = random as u32 % pos;
        let added = match pos % 9 {
            0 => vec![],
            1 if first != second => vec![first, second],
            _ => vec![first],
        };
        parents.push(added);
        let next = cached_index(dir.path(), &parents);
        current.as_composite().graph_cache().unwrap().update(
            next.as_composite().graph_cache().unwrap(),
            next.as_composite().commits(),
        );
        let cached = next
            .as_composite()
            .graph_cache()
            .unwrap()
            .load()
            .expect("incremental update must publish without a full-build fallback");
        let reference = Skeleton::build(next.as_composite().commits()).unwrap();
        assert_eq!(shape(&cached), shape(&reference), "position {pos}");
        assert_eq!(special(&cached), special(&reference));
        assert_eq!(cached.nonempty, reference.nonempty);
        current = next;
    }
}

#[test]
fn redundant_and_duplicate_parents_publish_incrementally_in_either_order() {
    for added in [
        vec![19, 10],
        vec![10, 19],
        vec![19, 19],
        vec![19, 10, 5],
        vec![10, 19, 5],
    ] {
        let dir = TempDir::new().unwrap();
        let mut parents = linear(20);
        let base = cached_index(dir.path(), &parents);
        let before = open(&base);
        parents.push(added.clone());
        let next = cached_index(dir.path(), &parents);
        let target = next.as_composite().graph_cache().unwrap();
        base.as_composite()
            .graph_cache()
            .unwrap()
            .update(target, next.as_composite().commits());
        let cache = target
            .load()
            .unwrap_or_else(|error| panic!("parents {added:?}: {error}"));
        let reference = Skeleton::build(next.as_composite().commits()).unwrap();
        assert_eq!(shape(&cache), shape(&reference), "parents {added:?}");
        assert_eq!(special(&cache), special(&reference));
        assert_eq!(cache.nonempty, reference.nonempty);
        assert_eq!(special(&before), [0, 19]);
    }
}

#[test]
fn high_fan_in_update_preserves_parent_order_without_quadratic_edge_writes() {
    let dir = TempDir::new().unwrap();
    let mut parents = vec![vec![]; 5_000];
    let base = cached_index(dir.path(), &parents);
    let mut cache = open(&base);
    parents.push((0..5_000).rev().collect());
    let next = cached_index(dir.path(), &parents);
    cache.extend(5_000, next.as_composite().commits()).unwrap();
    let written = cache.data.segments.last().unwrap().dag.len();
    assert!(
        written < 1_000_000,
        "private builder wrote {written} bytes for 5000 edges"
    );
    let edges = cache.edges(5_000).unwrap().1;
    assert_eq!(
        edges.iter().map(|edge| edge.first).collect::<Vec<_>>(),
        parents[5_000]
    );
    assert!(
        edges
            .iter()
            .all(|edge| edge.first == edge.tail && edge.members == 0)
    );
}

#[test]
fn readonly_missing_corrupt_locked_and_wrong_versions_do_not_publish_results() {
    let dir = TempDir::new().unwrap();
    let base = cached_index(dir.path(), &linear(20));
    let source = base.as_composite().graph_cache().unwrap();
    assert!(
        source
            .clone()
            .readonly()
            .open(base.as_composite().commits())
            .is_none()
    );
    assert!(!source.path.exists());
    open(&base);
    let lock = source.lock().unwrap();
    let next = cached_index(dir.path(), &linear(21));
    let target = next.as_composite().graph_cache().unwrap();
    source.update(target, next.as_composite().commits());
    assert!(!target.manifest().exists());
    assert!(target.open(next.as_composite().commits()).is_none());
    assert!(
        source
            .clone()
            .readonly()
            .open(base.as_composite().commits())
            .is_some()
    );
    drop(lock);
    source.update(target, next.as_composite().commits());
    assert!(target.load().is_ok());
    let good = fs::read(source.manifest()).unwrap();
    let mut wrong = good.clone();
    wrong[0] ^= 1;
    fs::write(source.manifest(), wrong).unwrap();
    assert!(
        source
            .clone()
            .readonly()
            .open(base.as_composite().commits())
            .is_none()
    );
    fs::write(source.manifest(), &good[..good.len() - 1]).unwrap();
    assert!(source.load().is_err());
    fs::write(source.manifest(), good).unwrap();
    let entry = fs::read(source.manifest()).unwrap();
    let data_path = source
        .path
        .join(format!("{}.chains", hex(&entry[232..296])));
    fs::write(data_path, b"truncated member tree").unwrap();
    assert!(source.load().is_err());
}

#[test]
fn geometric_merging_bounds_overlay_depth() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(2);
    let mut current = cached_index(dir.path(), &parents);
    open(&current);
    for pos in 2..160 {
        parents.push(vec![pos - 1]);
        let next = cached_index(dir.path(), &parents);
        current.as_composite().graph_cache().unwrap().update(
            next.as_composite().graph_cache().unwrap(),
            next.as_composite().commits(),
        );
        current = next;
    }
    let cache = open(&current);
    assert!(cache.data.segments.len() < 12);
    assert_eq!(special(&cache), [0, 159]);
    let root = cache
        .edge(cache.chain_at(1).unwrap().unwrap() as u64)
        .unwrap()
        .members;
    assert_eq!(cache.data.tree_values(root).unwrap().len(), 158);
}

#[test]
fn unpublished_data_preserves_old_snapshot_and_can_retry() {
    let dir = TempDir::new().unwrap();
    let base = cached_index(dir.path(), &linear(10));
    let source = base.as_composite().graph_cache().unwrap();
    open(&base);
    let next = cached_index(dir.path(), &linear(16));
    let target = next.as_composite().graph_cache().unwrap();
    let mut unpublished = source.load().unwrap();
    unpublished
        .extend(10, next.as_composite().commits())
        .unwrap();
    // A terminated writer can leave files, but without the final root they are invisible.
    fs::write(
        source.path.join("unpublished.dag"),
        &*unpublished.data.segments.last().unwrap().dag,
    )
    .unwrap();
    assert!(target.load().is_err());
    assert_eq!(special(&source.load().unwrap()), [0, 9]);
    source.update(target, next.as_composite().commits());
    assert_eq!(special(&target.load().unwrap()), [0, 15]);
}

#[test]
fn concurrent_sibling_updates_and_changed_parent_topology_remain_isolated() {
    let dir = TempDir::new().unwrap();
    let base = cached_index(dir.path(), &linear(100));
    let source = base.as_composite().graph_cache().unwrap();
    open(&base);
    std::thread::scope(|scope| {
        for parent in [20, 70] {
            let path = dir.path();
            scope.spawn(move || {
                let mut parents = linear(100);
                parents.push(vec![parent]);
                let next = cached_index(path, &parents);
                source.update(
                    next.as_composite().graph_cache().unwrap(),
                    next.as_composite().commits(),
                );
            });
        }
    });
    for parent in [20, 70] {
        let mut parents = linear(100);
        parents.push(vec![parent]);
        let next = cached_index(dir.path(), &parents);
        let cache = open(&next);
        assert!(special(&cache).contains(&parent));
        assert!(!special(&cache).contains(&(90 - parent)));
    }
    let mut changed = linear(100);
    changed[40] = vec![];
    changed.push(vec![99]);
    let next = cached_index(dir.path(), &changed);
    let target = next.as_composite().graph_cache().unwrap();
    source.update(target, next.as_composite().commits());
    assert!(
        target.load().is_err(),
        "changed prefixes must not reuse old positions"
    );
    let cache = open(&next);
    assert!(special(&cache).contains(&39));
    assert!(special(&cache).contains(&40));
    assert_eq!(special(&source.load().unwrap()), [0, 99]);
}

#[test]
fn shared_readers_are_snapshot_scoped_and_directly_use_loaded_bytes() {
    let dir = TempDir::new().unwrap();
    let base = cached_index(dir.path(), &linear(20));
    let source = base.as_composite().graph_cache().unwrap();
    let first = source.shared(base.as_composite().commits()).unwrap();
    let second = source
        .clone()
        .shared(base.as_composite().commits())
        .unwrap();
    assert!(Arc::ptr_eq(&first.0, &second.0));
    let loaded = source.load().unwrap();
    assert_eq!(loaded.data.segments.len(), first.0.data.segments.len());
    for (a, b) in loaded.data.segments.iter().zip(&first.0.data.segments) {
        assert_eq!(a.dag, b.dag);
        assert_eq!(a.chains, b.chains);
    }
    let mut parents = linear(20);
    parents.push(vec![10]);
    let next = cached_index(dir.path(), &parents);
    source.update(
        next.as_composite().graph_cache().unwrap(),
        next.as_composite().commits(),
    );
    let new = next
        .as_composite()
        .graph_cache()
        .unwrap()
        .shared(next.as_composite().commits())
        .unwrap();
    assert!(!Arc::ptr_eq(&first.0, &new.0));
    assert!(!first.is_special(Pos(10)));
    assert!(new.is_special(Pos(10)));
}

#[test]
fn topology_queries_do_not_build_missing_caches_or_load_uncompressible_graphs() {
    let dir = TempDir::new().unwrap();
    let index = cached_index(dir.path(), &linear(30));
    let source = index.as_composite().graph_cache().unwrap();
    assert!(source.existing().is_none());
    assert!(!source.path.exists());
    assert!(source.shared(index.as_composite().commits()).is_some());
    assert!(source.existing().is_some());
    let other = TempDir::new().unwrap();
    let index = cached_index(
        other.path(),
        &[vec![], vec![0], vec![0], vec![1, 2], vec![1, 2]],
    );
    let source = index.as_composite().graph_cache().unwrap();
    open(&index);
    assert!(source.existing().is_none());
    assert!(matches!(source.reader.get(), Some(None)));
}

#[test]
fn member_predecessors_respect_splits_and_sparse_positions() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(40);
    let base = cached_index(dir.path(), &parents);
    let source = base.as_composite().graph_cache().unwrap();
    open(&base);
    for parent in [10, 20, 30] {
        parents.push(vec![parent]);
        let index = cached_index(dir.path(), &parents);
        source.update(
            index.as_composite().graph_cache().unwrap(),
            index.as_composite().commits(),
        );
        let cache = open(&index);
        let shared = SharedSkeleton(Arc::new(cache.clone()));
        for pos in 0..cache.commits {
            let Some((id, tail)) = shared.hop(Pos(pos)) else {
                continue;
            };
            let members = cache
                .data
                .tree_values(cache.edge(id as u64).unwrap().members)
                .unwrap();
            for bound in tail.0..=pos {
                let expected = members
                    .iter()
                    .copied()
                    .filter(|&member| member <= bound)
                    .max()
                    .unwrap_or(tail.0);
                assert_eq!(shared.floor(id, Pos(bound), tail).unwrap(), Pos(expected));
            }
        }
    }
}

#[test]
fn member_tree_split_join_floor_and_sharing() {
    let mut data = Storage::default();
    data.begin().unwrap();
    let values = (0..1_000_000).map(|pos| pos * 3).collect::<Vec<_>>();
    let original = data.tree_build(&values).unwrap();
    let original_size = data.segments[0].chains.len();
    data.begin().unwrap();
    let mut pieces = Vec::new();
    let mut rest = original;
    for pivot in [0, 3, 30_000, 1_500_000, 2_999_997] {
        let (left, right) = data.tree_split(rest, pivot).unwrap();
        pieces.push(left);
        pieces.push(data.tree_build(&[pivot]).unwrap());
        rest = right;
    }
    pieces.push(rest);
    let mut joined = 0;
    for piece in pieces {
        joined = data.tree_join(joined, piece).unwrap();
    }
    assert_eq!(data.tree_values(original).unwrap(), values);
    assert_eq!(data.tree_values(joined).unwrap(), values);
    assert!(data.segments[1].chains.len() < original_size / 10);
    for pos in [0, 1, 2, 3, 10_001, 1_500_001, 3_000_000] {
        assert_eq!(
            data.tree_floor(joined, pos).unwrap(),
            values.iter().copied().filter(|&p| p <= pos).max()
        );
    }
    for iteration in 0..100 {
        let pivot = (iteration * 7_919 % 1_000_000) * 3;
        let (left, right) = data.tree_split(joined, pivot).unwrap();
        let middle = data.tree_build(&[pivot]).unwrap();
        let prefix = data.tree_join(left, middle).unwrap();
        joined = data.tree_join(prefix, right).unwrap();
    }
    assert!(data.summary(joined).unwrap().height < 6);
    assert_eq!(data.tree_values(joined).unwrap(), values);
}

#[test]
fn directory_handles_byte_boundaries_without_a_global_array() {
    let mut data = Storage::default();
    data.begin().unwrap();
    let mut root = 0;
    let positions = [
        0_u32,
        255,
        256,
        65_535,
        65_536,
        16_777_215,
        16_777_216,
        u32::MAX,
    ];
    for pos in positions {
        root = data
            .directory_set(root, pos, ORDINARY | u64::from(pos))
            .unwrap();
    }
    for pos in positions {
        assert_eq!(
            data.directory_get(root, pos).unwrap(),
            ORDINARY | u64::from(pos)
        );
    }
    assert!(data.directory_get(root, 100).is_err());
    let old = root;
    data.begin().unwrap();
    root = data.directory_set(root, 256, ORDINARY | 999).unwrap();
    assert_eq!(data.directory_get(old, 256).unwrap(), ORDINARY | 256);
    assert_eq!(data.directory_get(root, 256).unwrap(), ORDINARY | 999);
    assert!(data.segments.last().unwrap().dag.len() < 10_000);
}

#[test]
fn collection_preserves_all_published_roots_and_loaded_readers() {
    let dir = TempDir::new().unwrap();
    let index = cached_index(dir.path(), &linear(100));
    let source = index.as_composite().graph_cache().unwrap();
    let loaded = open(&index);
    let original = fs::read(source.manifest()).unwrap();
    let orphan = vec![13; 4096];
    let path = source
        .path
        .join(format!("{}.chains", hex(&Blake2b512::digest(&orphan))));
    fs::write(&path, &orphan).unwrap();
    let _lock = source.lock().unwrap();
    source.collect_unreferenced().unwrap();
    assert!(!path.exists());
    assert_eq!(source.load().unwrap().root, loaded.root);
    assert_eq!(fs::read(source.manifest()).unwrap(), original);
    // Corrupt root metadata must prevent collection rather than drop its files.
    fs::write(source.path.join("broken.root"), b"broken").unwrap();
    fs::write(&path, orphan).unwrap();
    assert!(source.collect_unreferenced().is_err());
    assert!(path.exists());
    assert_eq!(special(&loaded), [0, 99]);
}

/// Retains the previous SQLite maintenance workload's sizes and operations.
#[test]
#[ignore = "performance workload, not a correctness suite"]
fn maintenance_workload() {
    use std::time::Instant;

    let dir = TempDir::new().unwrap();
    let mut parents = linear(100_000);
    let mut previous = cached_index(dir.path(), &parents);
    let started = Instant::now();
    let built = open(&previous);
    println!(
        "BINARY_MAINT build elapsed_ms={} bytes={}",
        started.elapsed().as_secs_f64() * 1000.0,
        built
            .data
            .segments
            .iter()
            .map(|s| s.dag.len() + s.chains.len())
            .sum::<usize>()
    );
    drop(built);
    for (name, additions) in [
        ("tip_new", 1_u32),
        ("fork_new", 1),
        ("rebase_50000", 50_000),
    ] {
        let start = parents.len() as u32;
        for offset in 0..additions {
            let parent = if offset != 0 {
                parents.len() as u32 - 1
            } else if name == "tip_new" {
                start - 1
            } else {
                25_000
            };
            parents.push(vec![parent]);
        }
        let next = cached_index(dir.path(), &parents);
        let started = Instant::now();
        previous.as_composite().graph_cache().unwrap().update(
            next.as_composite().graph_cache().unwrap(),
            next.as_composite().commits(),
        );
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        let cache = next
            .as_composite()
            .graph_cache()
            .unwrap()
            .clone()
            .readonly()
            .load()
            .unwrap();
        let last = cache.data.segments.last().unwrap();
        println!(
            "BINARY_MAINT {name} elapsed_ms={elapsed} added_commits={additions} suffix_dag_bytes={} suffix_chain_bytes={} segments={}",
            last.dag.len(),
            last.chains.len(),
            cache.data.segments.len()
        );
        previous = next;
    }
}
