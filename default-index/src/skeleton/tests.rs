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

type ChainShape = Option<(u32, u32, Vec<u32>)>;

fn shape(cache: &Skeleton, count: u32) -> Vec<ChainShape> {
    (0..count)
        .map(|pos| {
            cache.node(pos).unwrap().chain.map(|id| {
                let chain = cache.chain(id).unwrap();
                (chain.head, chain.tail, cache.members(id).unwrap())
            })
        })
        .collect()
}

#[test]
fn leaf_extension_reuses_chain_and_writes_bounded_delta() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(10_000);
    let initial = cached_index(dir.path(), &parents);
    let source = initial.as_composite().graph_cache().unwrap();
    let before = source.open(initial.as_composite().commits()).unwrap();
    let id = before.node(1).unwrap().chain.unwrap();
    let old_snapshot = before.snapshot;
    assert_eq!(before.special.len(), 2);
    assert_eq!(before.members(id).unwrap().len(), 9_998);
    drop(before);

    parents.push(vec![9_999]);
    let updated = cached_index(dir.path(), &parents);
    let target = updated.as_composite().graph_cache().unwrap();
    source.update(target, updated.as_composite().commits());
    let after = target
        .clone()
        .readonly()
        .open(updated.as_composite().commits())
        .unwrap();
    assert_eq!(after.node(9_999).unwrap().chain, Some(id));
    assert_eq!(
        after.chain(id).unwrap(),
        Chain {
            head: 10_000,
            first: 9_999,
            tail: 0
        }
    );
    let weight: i64 = after
        .connection
        .query_row(
            "SELECT weight FROM snapshots WHERE id=?1",
            [after.snapshot],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        weight < 12,
        "a leaf extension must not rewrite the long chain: {weight}"
    );

    let old = source.open(initial.as_composite().commits()).unwrap();
    assert_eq!(old.snapshot, old_snapshot);
    assert_eq!(old.chain(id).unwrap().head, 9_999);
    assert_eq!(old.node(9_999).unwrap().chain, None);
}

#[test]
fn splits_merges_multiple_roots_and_snapshot_branches_match_full_builds() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(18);
    let mut current = cached_index(dir.path(), &parents);
    current
        .as_composite()
        .graph_cache()
        .unwrap()
        .open(current.as_composite().commits())
        .unwrap();
    // Fork in the middle, extend both resulting tips, merge and create another
    // disconnected root. Each intermediate version remains independently usable.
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
        let cached = current
            .as_composite()
            .graph_cache()
            .unwrap()
            .open(current.as_composite().commits())
            .unwrap();
        let reference_dir = TempDir::new().unwrap();
        let reference = cached_index(reference_dir.path(), &parents);
        let rebuilt = reference
            .as_composite()
            .graph_cache()
            .unwrap()
            .open(reference.as_composite().commits())
            .unwrap();
        assert_eq!(
            shape(&cached, parents.len() as u32),
            shape(&rebuilt, parents.len() as u32)
        );
        assert_eq!(cached.special, rebuilt.special);
    }
    // A sibling operation has different parents at the same new position.
    let mut sibling = linear(18);
    sibling.push(vec![3]);
    let base = cached_index(dir.path(), &linear(18));
    let branch = cached_index(dir.path(), &sibling);
    base.as_composite().graph_cache().unwrap().update(
        branch.as_composite().graph_cache().unwrap(),
        branch.as_composite().commits(),
    );
    let branch_cache = branch
        .as_composite()
        .graph_cache()
        .unwrap()
        .open(branch.as_composite().commits())
        .unwrap();
    assert!(branch_cache.special.contains(&3));
    let current_cache = current
        .as_composite()
        .graph_cache()
        .unwrap()
        .open(current.as_composite().commits())
        .unwrap();
    assert!(!current_cache.special.contains(&3));
}

#[test]
fn readonly_missing_corrupt_locked_and_wrong_versions_do_not_publish_results() {
    let dir = TempDir::new().unwrap();
    let index = cached_index(dir.path(), &linear(20));
    let source = index.as_composite().graph_cache().unwrap();
    assert!(
        source
            .clone()
            .readonly()
            .open(index.as_composite().commits())
            .is_none()
    );
    assert!(!source.path.exists());
    source.open(index.as_composite().commits()).unwrap();
    let lock = Connection::open(&source.path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let next = cached_index(dir.path(), &linear(21));
    let target = next.as_composite().graph_cache().unwrap();
    assert!(target.open(next.as_composite().commits()).is_none());
    lock.execute_batch("ROLLBACK").unwrap();
    assert!(find_snapshot(&lock, &target.key, 21).unwrap().is_none());
    lock.pragma_update(None, "user_version", 999).unwrap();
    assert!(source.open(index.as_composite().commits()).is_none());
    drop(lock);

    let corrupt = TempDir::new().unwrap();
    let broken = cached_index(corrupt.path(), &linear(20));
    std::fs::write(corrupt.path().join(DATABASE_NAME), b"broken sqlite file").unwrap();
    assert!(
        broken
            .as_composite()
            .graph_cache()
            .unwrap()
            .open(broken.as_composite().commits())
            .is_none()
    );
}

#[test]
fn geometric_merging_bounds_overlay_depth() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(2);
    let mut current = cached_index(dir.path(), &parents);
    current
        .as_composite()
        .graph_cache()
        .unwrap()
        .open(current.as_composite().commits())
        .unwrap();
    for pos in 2..160 {
        parents.push(vec![pos - 1]);
        let next = cached_index(dir.path(), &parents);
        current.as_composite().graph_cache().unwrap().update(
            next.as_composite().graph_cache().unwrap(),
            next.as_composite().commits(),
        );
        current = next;
    }
    let cache = current
        .as_composite()
        .graph_cache()
        .unwrap()
        .open(current.as_composite().commits())
        .unwrap();
    let depth: i64 = cache
        .connection
        .query_row("SELECT count(*) FROM lineage", [], |row| row.get(0))
        .unwrap();
    assert!(depth < 12, "overlay depth: {depth}");
    assert_eq!(cache.special.len(), 2);
    assert_eq!(
        cache
            .members(cache.node(1).unwrap().chain.unwrap())
            .unwrap()
            .len(),
        158
    );
}

#[test]
fn failed_incremental_transaction_preserves_old_snapshot_and_can_retry() {
    let dir = TempDir::new().unwrap();
    let base = cached_index(dir.path(), &linear(10));
    let source = base.as_composite().graph_cache().unwrap();
    source.open(base.as_composite().commits()).unwrap();
    let connection = Connection::open(&source.path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_node BEFORE INSERT ON nodes WHEN NEW.pos=12
         BEGIN SELECT RAISE(ABORT,'injected failure'); END;",
        )
        .unwrap();
    let updated = cached_index(dir.path(), &linear(16));
    let target = updated.as_composite().graph_cache().unwrap();
    source.update(target, updated.as_composite().commits());
    assert!(
        find_snapshot(&connection, &target.key, 16)
            .unwrap()
            .is_none()
    );
    assert!(
        source
            .clone()
            .readonly()
            .open(base.as_composite().commits())
            .is_some()
    );
    connection
        .execute_batch("DROP TRIGGER reject_node")
        .unwrap();
    source.update(target, updated.as_composite().commits());
    assert!(
        target
            .clone()
            .readonly()
            .open(updated.as_composite().commits())
            .is_some()
    );
}

#[test]
fn concurrent_sibling_updates_and_changed_parent_topology_remain_isolated() {
    let dir = TempDir::new().unwrap();
    let base = cached_index(dir.path(), &linear(100));
    let source = base.as_composite().graph_cache().unwrap();
    source.open(base.as_composite().commits()).unwrap();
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
        // A contender may have fallen back on SQLITE_BUSY. A later query must
        // recover it without changing either the old root or its sibling.
        let cache = next
            .as_composite()
            .graph_cache()
            .unwrap()
            .open(next.as_composite().commits())
            .unwrap();
        assert!(cache.special.contains(&parent));
        assert!(!cache.special.contains(&(90 - parent)));
    }
    let mut changed = linear(100);
    changed[40] = vec![];
    let shallow = cached_index(dir.path(), &changed);
    let cache = shallow
        .as_composite()
        .graph_cache()
        .unwrap()
        .open(shallow.as_composite().commits())
        .unwrap();
    assert!(cache.special.contains(&39));
    assert!(cache.special.contains(&40));
    let old = source
        .clone()
        .readonly()
        .open(base.as_composite().commits())
        .unwrap();
    assert_eq!(old.special.len(), 2);
}

/// Standalone diagnostic workload; fixture/index preparation is outside the
/// measured cache operations. Run explicitly through the test harness.
#[test]
#[ignore = "performance workload, not a correctness suite"]
fn maintenance_workload() {
    use std::time::Instant;

    let dir = TempDir::new().unwrap();
    let mut parents = linear(100_000);
    let initial = cached_index(dir.path(), &parents);
    let started = Instant::now();
    let built = initial
        .as_composite()
        .graph_cache()
        .unwrap()
        .open(initial.as_composite().commits())
        .unwrap();
    println!(
        "SKELETON_BENCH build elapsed_ms={} nodes={} chains={}",
        started.elapsed().as_secs_f64() * 1000.0,
        initial.num_commits(),
        built.next_chain
    );
    drop(built);
    let mut previous = initial;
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
            .open(next.as_composite().commits())
            .unwrap();
        let rows: i64 = cache
            .connection
            .query_row(
                "SELECT weight FROM snapshots WHERE id=?1",
                [cache.snapshot],
                |row| row.get(0),
            )
            .unwrap();
        println!(
            "SKELETON_BENCH {name} elapsed_ms={elapsed} added_commits={additions} persisted_overlay_rows={rows}"
        );
        if name == "tip_new" {
            assert!(rows < 12);
        }
        previous = next;
    }
}

#[test]
fn shared_readers_are_snapshot_scoped_and_poisoning_falls_back() {
    use crate::compressed::Reachability;
    let dir = TempDir::new().unwrap();
    let base = cached_index(dir.path(), &linear(20));
    let source = base.as_composite().graph_cache().unwrap();
    let first = source.shared(base.as_composite().commits()).unwrap();
    let second = source
        .clone()
        .shared(base.as_composite().commits())
        .unwrap();
    assert!(Arc::ptr_eq(&first.0, &second.0));
    let mut next_parents = linear(20);
    next_parents.push(vec![10]);
    let next = cached_index(dir.path(), &next_parents);
    let target = next.as_composite().graph_cache().unwrap();
    source.update(target, next.as_composite().commits());
    let next_reader = target.shared(next.as_composite().commits()).unwrap();
    assert!(!Arc::ptr_eq(&first.0, &next_reader.0));
    assert!(!first.is_special(GlobalCommitPosition(10)));
    assert!(next_reader.is_special(GlobalCommitPosition(10)));
    let mut reach = Reachability::new(Some(first.clone()), vec![GlobalCommitPosition(19)]);
    assert!(reach.contains(base.as_composite(), GlobalCommitPosition(15)));
    let _poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = first.0.reader.lock().unwrap();
        panic!("injected poisoned reader");
    }));
    for pos in [0, 18, 4, 19] {
        assert!(reach.contains(base.as_composite(), GlobalCommitPosition(pos)));
    }
}

#[test]
fn topology_queries_do_not_build_missing_caches_or_load_uncompressible_graphs() {
    let dir = TempDir::new().unwrap();
    let index = cached_index(dir.path(), &linear(30));
    let source = index.as_composite().graph_cache().unwrap();
    assert!(source.existing().is_none());
    assert!(!dir.path().join(DATABASE_NAME).exists());
    assert!(source.shared(index.as_composite().commits()).is_some());
    assert!(
        source.existing().is_some(),
        "a miss must not prevent later graph initialization"
    );

    let dir = TempDir::new().unwrap();
    let parents = [vec![], vec![0], vec![0], vec![1, 2], vec![1, 2]];
    let index = cached_index(dir.path(), &parents);
    let source = index.as_composite().graph_cache().unwrap();
    source.open(index.as_composite().commits()).unwrap();
    assert!(source.existing().is_none());
    assert!(
        matches!(source.reader.get(), Some(None)),
        "known uncompressible snapshots should not be reopened"
    );
}

#[test]
fn member_predecessors_respect_split_overlays_and_sparse_positions() {
    let dir = TempDir::new().unwrap();
    let mut parents = linear(40);
    let initial = cached_index(dir.path(), &parents);
    let source = initial.as_composite().graph_cache().unwrap();
    source.shared(initial.as_composite().commits()).unwrap();
    for parent in [10, 20, 30] {
        parents.push(vec![parent]);
        let index = cached_index(dir.path(), &parents);
        let target = index.as_composite().graph_cache().unwrap();
        source.update(target, index.as_composite().commits());
        let shared = target.shared(index.as_composite().commits()).unwrap();
        let cache = target.open(index.as_composite().commits()).unwrap();
        for pos in 0..parents.len() as u32 {
            let Some((id, tail)) = shared.hop(GlobalCommitPosition(pos)) else {
                continue;
            };
            let members = cache.members(id).unwrap();
            for bound in tail.0..=pos {
                let expected = members
                    .iter()
                    .copied()
                    .filter(|&member| member > tail.0 && member <= bound)
                    .max()
                    .unwrap_or(tail.0);
                assert_eq!(
                    shared.floor(id, GlobalCommitPosition(bound), tail).unwrap(),
                    GlobalCommitPosition(expected)
                );
            }
        }
    }
}
