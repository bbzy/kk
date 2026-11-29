// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use jj_lib::backend::Backend as _;
use jj_lib::backend::CommitId;
use jj_lib::bundle;
use jj_lib::commit::Commit;
use jj_lib::git::GitSettings;
use jj_lib::git::GitSubprocessOptions;
use jj_lib::git::get_git_backend;
use jj_lib::lfs;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::CommitRewriter;
use jj_lib::rewrite::merge_commit_trees;
use pollster::FutureExt as _;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::create_tree;
use testutils::repo_path;

fn options() -> GitSubprocessOptions {
    let mut options = GitSettings::from_settings(&testutils::user_settings())
        .unwrap()
        .to_subprocess_options();
    options.executable_path = std::env::temp_dir().join("kk-bundle-must-not-execute-git");
    options
}

fn apply_snapshot(
    receiver: &TestRepo,
    repo: &Arc<ReadonlyRepo>,
    file: &Path,
) -> TestResult<(Arc<ReadonlyRepo>, bundle::ApplyResult)> {
    bundle::snapshot::stage(repo, file, options(), None).block_on()?;
    bundle::snapshot::recover_boundaries(receiver.repo_path(), repo.loader())?;
    let fresh = receiver
        .env
        .load_repo_at_head(repo.settings(), receiver.repo_path());
    let result = bundle::snapshot::publish(receiver.repo_path(), &fresh).block_on()?;
    Ok((fresh.reload_at_head(None).block_on()?, result))
}

fn transfer_snapshots(
    source: &TestRepo,
    receiver: &TestRepo,
    target: &Arc<ReadonlyRepo>,
    commits: &[Commit],
    name: &str,
) -> TestResult<(Arc<ReadonlyRepo>, bundle::sync::Missing)> {
    let plan = bundle::sync::SyncPlan::prepare(source.repo.as_ref(), commits, source.env.root())
        .block_on()?;
    let missing = bundle::sync::missing(target.as_ref(), &plan.inventory()).block_on()?;
    let file = source.env.root().join(format!("{name}.kkbundle"));
    plan.pack(source.repo.as_ref(), &missing, &file, options())?;
    let bytes = fs::read(&file)?;
    let manifest_size = u64::from_le_bytes(bytes[8..16].try_into()?) as usize;
    let pack = &bytes[24 + manifest_size..];
    assert_eq!(&pack[..4], b"PACK");
    assert_eq!(
        u32::from_be_bytes(pack[8..12].try_into()?) as usize,
        missing.objects.len()
    );
    let (target, _) = apply_snapshot(receiver, target, &file)?;
    Ok((target, missing))
}

#[test]
fn test_snapshot_fetch_request_preserves_legacy_owner_schema() -> TestResult {
    use jj_lib::metadata::{MetadataStore, ROOT};

    for prepared in [false, true] {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("metadata.db");
        fs::File::create(&path)?;
        let metadata = MetadataStore::initialize(&path)?;
        let original = serde_json::json!({"selection": "original"});
        if prepared {
            let owner = metadata.session()?;
            owner.begin()?;
            owner
                .scope(ROOT, ROOT)
                .set_record("state", b"", Some(vec![1]))?;
            owner.prepare_filesystem(&serde_json::to_vec(&serde_json::json!({
                "kind": "snapshot-import", "version": 1,
                "journal": {"commits": [], "boundaries": [], "payloads": 0,
                    "reindex": false, "fetch_request": original}
            }))?)?;
            owner.abort();
        }
        let connection = rusqlite::Connection::open(&path)?;
        connection.execute_batch(
            "ALTER TABLE metadata_records DROP COLUMN generation;
            DROP TABLE metadata_record_deletions; PRAGMA user_version=1;",
        )?;
        let generation = metadata.snapshot()?.generation();
        let pending = metadata.pending_preparation()?;
        assert!(matches!(
            MetadataStore::load(&path, false),
            Err(jj_lib::metadata::MetadataError::Version(1))
        ));
        let other = serde_json::json!({"selection": "different"});
        let result = bundle::snapshot::verify_fetch_request(directory.path(), &other);
        if prepared {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Interrupted history import")
            );
            bundle::snapshot::verify_fetch_request(directory.path(), &original)?;
        } else {
            result?;
        }
        assert_eq!(metadata.snapshot()?.generation(), generation);
        assert_eq!(metadata.pending_preparation()?, pending);
        assert_eq!(
            connection.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            1
        );
    }
    Ok(())
}

#[test]
fn test_snapshot_seed_append_and_deepen_preserve_original_ids() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let large = "unchanged content\n".repeat(65536);
    let a = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("large", &large), ("small", "a")],
    );
    let b = commit(tx.repo_mut(), &[&a], &[("large", &large), ("small", "b")]);
    let c = commit(tx.repo_mut(), &[&b], &[("large", &large), ("small", "c")]);
    let d = commit(tx.repo_mut(), &[&c], &[("large", &large), ("small", "d")]);
    tx.commit("source chain").block_on()?;
    let (target, first) = transfer_snapshots(
        &source,
        &receiver,
        &receiver.repo,
        std::slice::from_ref(&c),
        "seed",
    )?;
    assert_eq!(first.commits, [c.id().hex()]);
    let seed = target.store().get_commit(c.id())?;
    assert_eq!(seed.change_id(), c.change_id());
    assert_eq!(seed.tree_ids(), c.tree_ids());
    assert_eq!(seed.parent_ids(), [target.store().root_commit_id().clone()]);
    let git = get_git_backend(target.store())?.git_repo();
    assert!(
        git.try_find_object(gix::ObjectId::from_bytes_or_panic(b.id().as_bytes()))?
            .is_none()
    );
    let large_id = c
        .tree()
        .path_value(repo_path("large"))
        .block_on()?
        .as_normal()
        .unwrap()
        .clone();
    let jj_lib::backend::TreeValue::File { id: large_id, .. } = large_id else {
        panic!("expected file")
    };
    let (target, increment) = transfer_snapshots(
        &source,
        &receiver,
        &target,
        std::slice::from_ref(&d),
        "append",
    )?;
    assert!(!increment.objects.contains(&large_id.hex()));
    assert_eq!(increment.objects.len(), 3); // commit, root tree, changed blob
    assert_eq!(
        target.store().get_commit(d.id())?.parent_ids(),
        d.parent_ids()
    );

    let (target, _) = transfer_snapshots(
        &source,
        &receiver,
        &target,
        std::slice::from_ref(&b),
        "deepen-b",
    )?;
    assert_eq!(
        target.store().get_commit(c.id())?.parent_ids(),
        c.parent_ids()
    );
    assert_eq!(
        target.store().get_commit(b.id())?.parent_ids(),
        [target.store().root_commit_id().clone()]
    );
    let (target, _) = transfer_snapshots(
        &source,
        &receiver,
        &target,
        std::slice::from_ref(&a),
        "deepen-a",
    )?;
    for original in [&a, &b, &c, &d] {
        let restored = target.store().get_commit(original.id())?;
        assert_eq!(restored.parent_ids(), original.parent_ids());
        assert_eq!(restored.tree_ids(), original.tree_ids());
        assert_eq!(restored.change_id(), original.change_id());
    }
    assert!(
        get_git_backend(target.store())?
            .git_repo()
            .shallow_commits()?
            .is_none()
    );
    Ok(())
}

#[test]
fn test_snapshot_merge_restores_parent_edges_independently_and_shallow_sources_can_send()
-> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let relay = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let root = source.repo.store().root_commit().block_on();
    let a = commit(tx.repo_mut(), &[&root], &[("base", "base")]);
    let b = commit(tx.repo_mut(), &[&a], &[("base", "left")]);
    let c = commit(tx.repo_mut(), &[&a], &[("base", "right")]);
    let tree = merge_commit_trees(tx.repo(), &[b.clone(), c.clone()]).block_on()?;
    let m = tx
        .repo_mut()
        .new_commit(vec![b.id().clone(), c.id().clone()], tree)
        .write_unwrap();
    tx.commit("merge graph").block_on()?;
    let (target, _) = transfer_snapshots(
        &source,
        &receiver,
        &receiver.repo,
        std::slice::from_ref(&m),
        "merge-seed",
    )?;
    let shallow = target.store().get_commit(m.id())?;
    assert!(shallow.has_conflict());
    let plan = bundle::sync::SyncPlan::prepare(target.as_ref(), &[shallow], receiver.env.root())
        .block_on()?;
    let need = bundle::sync::missing(relay.repo.as_ref(), &plan.inventory()).block_on()?;
    let file = receiver.env.root().join("relay.kkbundle");
    plan.pack(target.as_ref(), &need, &file, options())?;
    let (relayed, _) = apply_snapshot(&relay, &relay.repo, &file)?;
    assert_eq!(relayed.store().get_commit(m.id())?.tree_ids(), m.tree_ids());
    let (target, _) = transfer_snapshots(
        &source,
        &receiver,
        &target,
        std::slice::from_ref(&b),
        "one-parent",
    )?;
    assert_eq!(
        target.store().get_commit(m.id())?.parent_ids(),
        [b.id().clone()]
    );
    assert_eq!(
        target.store().get_commit(m.id())?.missing_parent_ids()?,
        [c.id().clone()]
    );
    let (target, _) = transfer_snapshots(&source, &receiver, &target, &[c], "both-parents")?;
    assert_eq!(
        target.store().get_commit(m.id())?.parent_ids(),
        m.parent_ids()
    );
    assert!(target.store().get_commit(m.id())?.has_conflict());
    Ok(())
}

#[test]
fn test_snapshot_recovery_after_boundary_update_and_publication() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let a = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("file", "a")],
    );
    let b = commit(tx.repo_mut(), &[&a], &[("file", "b")]);
    tx.commit("source").block_on()?;
    let (target, _) = transfer_snapshots(
        &source,
        &receiver,
        &receiver.repo,
        std::slice::from_ref(&b),
        "recovery-seed",
    )?;
    let plan = bundle::sync::SyncPlan::prepare(source.repo.as_ref(), &[a], source.env.root())
        .block_on()?;
    let inventory = plan.inventory();
    let need = bundle::sync::missing(target.as_ref(), &inventory).block_on()?;
    let file = source.env.root().join("restore.kkbundle");
    plan.pack(source.repo.as_ref(), &need, &file, options())?;
    let operation = target.op_id().clone();
    let journal_path = receiver.repo_path().join(bundle::snapshot::JOURNAL);
    let disconnected = AtomicBool::new(true);
    let cancel = bundle::sync::Cancellation::new(&disconnected);
    let stage = || {
        bundle::snapshot::stage_in_workspace_cancellable(
            &target,
            &file,
            (&inventory, &need),
            receiver.env.root(),
            cancel,
        )
        .block_on()
    };
    let error = stage().unwrap_err();
    assert!(matches!(
        error,
        bundle::BundleError::Io(ref error)
            if error.kind() == std::io::ErrorKind::ConnectionAborted
    ));
    assert!(!journal_path.exists());

    disconnected.store(false, Ordering::Relaxed);
    stage()?;
    disconnected.store(true, Ordering::Relaxed);
    // The journal is durable. Publication must finish regardless of the peer.
    assert!(cancel.check().is_err());
    let journal = fs::read(&journal_path)?;
    bundle::snapshot::recover_boundaries(receiver.repo_path(), target.loader())?;
    // Retry with the old loader, as after dying between the boundary write and reindex.
    bundle::snapshot::recover_boundaries(receiver.repo_path(), target.loader())?;
    let fresh = receiver
        .env
        .load_repo_at_head(target.settings(), receiver.repo_path());
    assert_eq!(fresh.op_id(), &operation);
    assert_eq!(
        fresh.store().get_commit(b.id())?.parent_ids(),
        b.parent_ids()
    );
    bundle::snapshot::publish(receiver.repo_path(), &fresh).block_on()?;
    let published = fresh.reload_at_head(None).block_on()?;
    // Simulate dying after publication but before journal removal.
    fs::write(&journal_path, journal)?;
    bundle::snapshot::recover_boundaries(receiver.repo_path(), published.loader())?;
    let fresh = receiver
        .env
        .load_repo_at_head(target.settings(), receiver.repo_path());
    bundle::snapshot::publish(receiver.repo_path(), &fresh).block_on()?;
    assert_eq!(
        fresh.reload_at_head(None).block_on()?.op_id(),
        published.op_id()
    );
    assert!(!journal_path.exists());
    Ok(())
}

#[test]
fn test_snapshot_rejects_missing_dependencies_and_corruption() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let empty = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let a = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("same", "same"), ("file", "a")],
    );
    let b = commit(tx.repo_mut(), &[&a], &[("same", "same"), ("file", "b")]);
    tx.commit("source").block_on()?;
    let (target, _) = transfer_snapshots(&source, &receiver, &receiver.repo, &[a], "known")?;
    let plan = bundle::sync::SyncPlan::prepare(
        source.repo.as_ref(),
        std::slice::from_ref(&b),
        source.env.root(),
    )
    .block_on()?;
    let need = bundle::sync::missing(target.as_ref(), &plan.inventory()).block_on()?;
    let file = source.env.root().join("delta.kkbundle");
    plan.pack(source.repo.as_ref(), &need, &file, options())?;
    assert!(
        bundle::snapshot::stage(&empty.repo, &file, options(), None)
            .block_on()
            .is_err()
    );
    assert!(!empty.repo_path().join(bundle::snapshot::JOURNAL).exists());
    let mut bytes = fs::read(&file)?;
    bytes[20] ^= 1;
    fs::write(&file, bytes)?;
    let error = bundle::snapshot::stage(&target, &file, options(), None)
        .block_on()
        .err()
        .unwrap();
    assert!(error.to_string().contains("checksum"));
    assert!(
        !receiver
            .repo_path()
            .join(bundle::snapshot::JOURNAL)
            .exists()
    );
    Ok(())
}

fn commit(repo: &mut MutableRepo, parents: &[&Commit], files: &[(&str, &str)]) -> Commit {
    let files: Vec<_> = files
        .iter()
        .map(|(path, content)| (repo_path(path), *content))
        .collect();
    let tree = create_tree(repo.base_repo(), &files);
    repo.new_commit(parents.iter().map(|c| c.id().clone()).collect(), tree)
        .set_description("bundle test")
        .write_unwrap()
}

#[test]
fn test_bundle_restore_graph_and_repeat() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let root = source.repo.store().root_commit().block_on();
    let mut tx = source.repo.start_transaction();
    let a = commit(tx.repo_mut(), &[&root], &[("base", "base\n")]);
    let b = commit(
        tx.repo_mut(),
        &[&a],
        &[("base", "base\n"), ("left", "left\n")],
    );
    let c = commit(
        tx.repo_mut(),
        &[&a],
        &[("base", "base\n"), ("right", "right\n")],
    );
    let tree = merge_commit_trees(tx.repo(), &[b.clone(), c.clone()]).block_on()?;
    let d = tx
        .repo_mut()
        .new_commit(vec![b.id().clone(), c.id().clone()], tree)
        .write_unwrap();
    let e = tx
        .repo_mut()
        .new_commit(vec![b.id().clone()], b.tree())
        .write_unwrap();
    let repo = tx.commit("source graph").block_on()?;
    let file = source.env.root().join("graph.kkbundle");
    let selected = [a, b, c, d.clone(), e.clone()];
    bundle::pack(
        repo.as_ref(),
        &selected,
        source.env.root(),
        &file,
        options(),
    )
    .block_on()?;
    let mut tx = receiver.repo.start_transaction();
    let result = bundle::apply(tx.repo_mut(), &file, None, options()).block_on()?;
    assert_eq!(result.commits, 5);
    assert_eq!(result.heads.len(), 2);
    assert!(result.heads.contains(&d));
    assert!(result.heads.contains(&e));
    assert!(result.conflicts.is_empty());
    let imported = tx.commit("import graph").block_on()?;
    for original in selected {
        let restored = imported.store().get_commit(original.id())?;
        // Compare persisted Git timestamps, which have second precision.
        let persisted = get_git_backend(repo.store())?
            .read_commit(original.id())
            .block_on()?;
        assert_eq!(restored.store_commit().as_ref(), &persisted);
    }
    assert!(imported.view().local_bookmarks().next().is_none());
    assert!(jj_lib::git::get_all_remote_names(imported.store())?.is_empty());
    let mut tx = imported.start_transaction();
    bundle::apply(tx.repo_mut(), &file, None, options()).block_on()?;
    assert!(!tx.repo().has_changes());
    Ok(())
}

#[test]
fn test_bundle_replay_without_original_parent_matches_rebase() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let a = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("file", "base\n")],
    );
    let b = commit(tx.repo_mut(), &[&a], &[("file", "left\n")]);
    let c = commit(
        tx.repo_mut(),
        &[&a],
        &[("file", "base\n"), ("other", "right\n")],
    );
    let tree = merge_commit_trees(tx.repo(), &[b.clone(), c.clone()]).block_on()?;
    let d = tx
        .repo_mut()
        .new_commit(vec![b.id().clone(), c.id().clone()], tree)
        .write_unwrap();
    let e = tx
        .repo_mut()
        .new_commit(vec![d.id().clone()], d.tree())
        .write_unwrap();
    let selected = [b, c, d, e];
    let file = source.env.root().join("replay.kkbundle");
    bundle::pack(tx.repo(), &selected, source.env.root(), &file, options()).block_on()?;
    let mut target_tx = receiver.repo.start_transaction();
    let x = commit(
        target_tx.repo_mut(),
        &[&receiver.repo.store().root_commit().block_on()],
        &[("file", "destination\n"), ("keep", "untouched\n")],
    );
    let target = target_tx.commit("destination").block_on()?;
    let mut target_tx = target.start_transaction();
    let error = bundle::apply(target_tx.repo_mut(), &file, None, options())
        .block_on()
        .err()
        .unwrap();
    assert!(error.to_string().contains("Original parent"));
    assert!(!target_tx.repo().has_changes());
    let inconsistent = source.env.root().join("inconsistent-baseline.kkbundle");
    fs::copy(&file, &inconsistent)?;
    rewrite_manifest(&inconsistent, |manifest| {
        manifest["commits"][3]["parent_tree"] = manifest["commits"][0]["tree"].clone();
    })?;
    let rejected =
        bundle::apply(target_tx.repo_mut(), &inconsistent, Some(&x), options()).block_on();
    assert!(rejected.err().unwrap().to_string().contains("baseline"));
    assert!(!target_tx.repo().has_changes());
    let result = bundle::apply(target_tx.repo_mut(), &file, Some(&x), options()).block_on()?;
    assert_eq!(result.commits, 4);
    assert!(!result.conflicts.is_empty());
    assert!(!target_tx.repo().index().has_id(a.id()).block_on()?);

    // Build a rebase oracle in the source repository, where all old parents exist.
    let oracle_x = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("file", "destination\n"), ("keep", "untouched\n")],
    );
    let mut oracle = BTreeMap::<CommitId, Commit>::new();
    for original in &selected {
        let parents = original
            .parent_ids()
            .iter()
            .map(|id| {
                if id == a.id() {
                    oracle_x.id().clone()
                } else {
                    oracle[id].id().clone()
                }
            })
            .collect();
        let rebased = CommitRewriter::new(tx.repo_mut(), original.clone(), parents)
            .rebase()
            .block_on()?
            .clear_rewrite_source()
            .generate_new_change_id()
            .write_unwrap();
        oracle.insert(original.id().clone(), rebased);
    }
    let mut actual = result.heads[0].clone();
    assert_eq!(actual.tree_ids(), oracle[selected[3].id()].tree_ids());
    assert_eq!(actual.change_id(), selected[3].change_id());
    actual = target_tx
        .repo()
        .store()
        .get_commit(&actual.parent_ids()[0])?;
    assert_eq!(actual.tree_ids(), oracle[selected[2].id()].tree_ids());
    assert_eq!(actual.parent_ids().len(), 2);
    assert_eq!(actual.change_id(), selected[2].change_id());
    assert!(
        target_tx
            .repo()
            .view()
            .heads()
            .contains(result.heads[0].id())
    );
    assert_eq!(
        target_tx.repo().store().get_commit(x.id())?.tree_ids(),
        x.tree_ids()
    );
    Ok(())
}

#[test]
fn test_bundle_conflict_lfs_base_and_missing_payload() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let cache = lfs::Cache::from_backend(get_git_backend(source.repo.store())?)?;
    let contents = [
        b"base payload\0".as_slice(),
        b"left payload\r\n".as_slice(),
        b"right payload".as_slice(),
    ];
    let mut pointers = Vec::new();
    let mut trees = Vec::new();
    for bytes in contents {
        let encoded = cache
            .clean(&mut futures::io::Cursor::new(bytes))
            .block_on()?;
        pointers.push(lfs::Pointer::parse(&encoded).unwrap());
        trees.push(create_tree(
            &source.repo,
            &[
                (repo_path(".gitattributes"), "*.bin filter=lfs\n"),
                (repo_path("data.bin"), std::str::from_utf8(&encoded)?),
            ],
        ));
    }
    let conflict = MergedTree::merge(Merge::from_vec(vec![
        (trees[1].clone(), "left".to_owned()),
        (trees[0].clone(), "base".to_owned()),
        (trees[2].clone(), "right".to_owned()),
    ]))
    .block_on()?;
    let mut tx = source.repo.start_transaction();
    let a = tx
        .repo_mut()
        .new_commit(vec![source.repo.store().root_commit_id().clone()], conflict)
        .write_unwrap();
    assert!(a.has_conflict());
    let file = source.env.root().join("conflict.kkbundle");
    bundle::pack(
        tx.repo(),
        std::slice::from_ref(&a),
        source.env.root(),
        &file,
        options(),
    )
    .block_on()?;
    let mut target_tx = receiver.repo.start_transaction();
    let result = bundle::apply(target_tx.repo_mut(), &file, None, options()).block_on()?;
    assert_eq!(result.conflicts, [a.id().clone()]);
    assert_eq!(result.heads[0].tree_ids(), a.tree_ids());
    assert_eq!(result.heads[0].tree().labels(), a.tree().labels());
    let target_cache = lfs::Cache::from_backend(get_git_backend(receiver.repo.store())?)?;
    for (pointer, content) in pointers.iter().zip(contents) {
        assert_eq!(fs::read(target_cache.object_path(pointer))?, content);
    }
    fs::remove_file(cache.object_path(&pointers[0]))?;
    let missing = source.env.root().join("missing.kkbundle");
    let error = bundle::pack(tx.repo(), &[a], source.env.root(), &missing, options())
        .block_on()
        .unwrap_err();
    assert!(error.to_string().contains("Missing LFS payload"));
    assert!(!missing.exists());
    Ok(())
}

#[test]
fn test_bundle_checks_integrity_and_allows_previously_pruned_history() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let root = source.repo.store().root_commit().block_on();
    let mut tx = source.repo.start_transaction();
    let a = commit(tx.repo_mut(), &[&root], &[("a", "a")]);
    let b = commit(tx.repo_mut(), &[&a], &[("b", "b")]);
    let c = commit(tx.repo_mut(), &[&b], &[("c", "c")]);
    let file = source.env.root().join("test.kkbundle");
    for selected in [vec![], vec![root.clone()], vec![a.clone(), c]] {
        assert!(
            bundle::pack(tx.repo(), &selected, source.env.root(), &file, options())
                .block_on()
                .is_err()
        );
        assert!(!file.exists());
    }
    bundle::pack(
        tx.repo(),
        &[a.clone(), b],
        source.env.root(),
        &file,
        options(),
    )
    .block_on()?;
    let original_bytes = fs::read(&file)?;
    assert!(
        bundle::pack(
            tx.repo(),
            std::slice::from_ref(&a),
            source.env.root(),
            &file,
            options()
        )
        .block_on()
        .is_err()
    );
    assert_eq!(fs::read(&file)?, original_bytes);
    let mut bad_bytes = original_bytes.clone();
    bad_bytes[30] ^= 1;
    let bad = source.env.root().join("bad.kkbundle");
    fs::write(&bad, bad_bytes)?;
    let mut target_tx = receiver.repo.start_transaction();
    assert!(
        bundle::apply(target_tx.repo_mut(), &bad, None, options())
            .block_on()
            .is_err()
    );
    assert!(!target_tx.repo().has_changes());
    fs::write(
        receiver.repo_path().join("shallow-state"),
        format!("{{\"discarded\":[\"{}\"]}}", a.id().hex()),
    )?;
    bundle::apply(target_tx.repo_mut(), &file, None, options()).block_on()?;
    assert!(target_tx.repo().has_changes());
    Ok(())
}

#[test]
fn test_bundle_preserves_signed_objects_binary_modes_and_gitlinks() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let tree = testutils::create_tree_with(&source.repo, |builder| {
        builder.file(repo_path("binary"), b"\0\xff\r\n\x80");
        builder
            .file(repo_path("executable"), "#!/bin/sh\n")
            .executable(true);
        builder.symlink(repo_path("link"), "binary");
        builder.submodule(
            repo_path("child"),
            CommitId::from_hex("1111111111111111111111111111111111111111"),
        );
    });
    let mut tx = source.repo.start_transaction();
    let original = tx
        .repo_mut()
        .new_commit(
            vec![source.repo.store().root_commit_id().clone()],
            tree.clone(),
        )
        .write_unwrap();
    let backend = get_git_backend(source.repo.store())?;
    let git = backend.git_repo();
    let object = git.find_object(gix::ObjectId::from_bytes_or_panic(original.id().as_bytes()))?;
    let mut raw = object.try_to_commit_ref()?.to_owned().unwrap();
    raw.extra_headers
        .push(("gpgsig".into(), "test signature\nretained bytes\n".into()));
    let signed_id = git.write_object(raw)?.detach();
    let id = CommitId::from_bytes(signed_id.as_bytes());
    backend.import_head_commits([&id])?;
    let signed = source.repo.store().get_commit(&id)?;
    tx.repo_mut().add_head(&signed).block_on()?;
    let file = source.env.root().join("signed.kkbundle");
    bundle::pack(
        tx.repo(),
        std::slice::from_ref(&signed),
        source.env.root(),
        &file,
        options(),
    )
    .block_on()?;
    let mut target = receiver.repo.start_transaction();
    let result = bundle::apply(target.repo_mut(), &file, None, options()).block_on()?;
    assert_eq!(result.heads[0].store_commit(), signed.store_commit());
    assert_eq!(result.heads[0].tree_ids(), tree.tree_ids());
    assert_eq!(
        result.heads[0]
            .tree()
            .path_value(repo_path("executable"))
            .block_on()?,
        tree.path_value(repo_path("executable")).block_on()?
    );
    assert_eq!(
        result.heads[0]
            .tree()
            .path_value(repo_path("link"))
            .block_on()?,
        tree.path_value(repo_path("link")).block_on()?
    );
    Ok(())
}

fn rewrite_manifest(
    path: &std::path::Path,
    edit: impl FnOnce(&mut serde_json::Value),
) -> TestResult {
    let bytes = fs::read(path)?;
    let len = u64::from_le_bytes(bytes[8..16].try_into()?) as usize;
    let mut manifest: serde_json::Value = serde_json::from_slice(&bytes[16..16 + len])?;
    edit(&mut manifest);
    let manifest = serde_json::to_vec(&manifest)?;
    let mut changed = bytes[..8].to_vec();
    changed.extend((manifest.len() as u64).to_le_bytes());
    changed.extend(&manifest);
    changed.extend(&bytes[16 + len..bytes.len() - 32]);
    let mut hash = gix::hash::hasher(gix::hash::Kind::Sha256);
    hash.update(&changed);
    changed.extend(hash.try_finalize().unwrap().as_bytes());
    fs::write(path, changed)?;
    Ok(())
}

#[test]
fn test_bundle_reads_legacy_v2() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let a = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("file", "legacy")],
    );
    let file = source.env.root().join("v2.kkbundle");
    bundle::pack(
        tx.repo(),
        std::slice::from_ref(&a),
        source.env.root(),
        &file,
        options(),
    )
    .block_on()?;
    let mut bytes = fs::read(&file)?;
    bytes[7] = 2;
    fs::write(&file, bytes)?;
    rewrite_manifest(&file, |manifest| {
        let parent = manifest.as_object_mut().unwrap().remove("parent").unwrap();
        manifest["prerequisites"] = serde_json::json!([parent]);
    })?;
    let mut tx = receiver.repo.start_transaction();
    let result = bundle::apply(tx.repo_mut(), &file, None, options()).block_on()?;
    assert_eq!(result.heads[0].id(), a.id());
    assert_eq!(result.heads[0].tree_ids(), a.tree_ids());
    Ok(())
}

#[test]
fn test_bundle_valid_checksum_does_not_bypass_validation() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let original = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("file", "content")],
    );
    let file = source.env.root().join("test.kkbundle");
    bundle::pack(
        tx.repo(),
        std::slice::from_ref(&original),
        source.env.root(),
        &file,
        options(),
    )
    .block_on()?;
    let valid = fs::read(&file)?;
    let mut target = receiver.repo.start_transaction();
    for bad_field in ["parents", "change_id", "tree", "payloads"] {
        fs::write(&file, &valid)?;
        rewrite_manifest(&file, |manifest| match bad_field {
            "parents" => {
                manifest["commits"][0]["parents"][0] = manifest["commits"][0]["id"].clone();
            }
            "change_id" => manifest["commits"][0]["change_id"] = "f".repeat(32).into(),
            "tree" => manifest["commits"][0]["tree"]["labels"] = serde_json::json!(["invalid"]),
            "payloads" => manifest["payloads"] = serde_json::json!([{"oid": "../path", "size": 0}]),
            _ => unreachable!(),
        })?;
        assert!(
            bundle::apply(target.repo_mut(), &file, None, options())
                .block_on()
                .is_err(),
            "{bad_field}"
        );
        assert!(!target.repo().has_changes());
    }
    // Reject truncated files at several framing and payload boundaries.
    for length in [0, 8, 17, valid.len() / 2, valid.len() - 1] {
        fs::write(&file, &valid[..length])?;
        assert!(
            bundle::apply(target.repo_mut(), &file, None, options())
                .block_on()
                .is_err()
        );
        assert!(!target.repo().has_changes());
    }
    Ok(())
}

#[test]
fn test_bundle_sync_multiple_boundaries_and_repeat() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let root = source.repo.store().root_commit().block_on();
    let mut tx = source.repo.start_transaction();
    let a = commit(tx.repo_mut(), &[&root], &[("a", "base a")]);
    let b = commit(tx.repo_mut(), &[&root], &[("b", "base b")]);
    let c = commit(tx.repo_mut(), &[&a], &[("a", "changed a")]);
    let d = commit(tx.repo_mut(), &[&b], &[("b", "changed b")]);
    let source_repo = tx.commit("source branches").block_on()?;
    let base_file = source.env.root().join("bases.kkbundle");
    bundle::pack(
        source_repo.as_ref(),
        &[a.clone(), b.clone()],
        source.env.root(),
        &base_file,
        options(),
    )
    .block_on()?;
    let mut tx = receiver.repo.start_transaction();
    bundle::apply(tx.repo_mut(), &base_file, None, options()).block_on()?;
    let receiver_repo = tx.commit("common bases").block_on()?;
    let plan = bundle::sync::SyncPlan::prepare(
        source_repo.as_ref(),
        &[a, b, c.clone(), d.clone()],
        source.env.root(),
    )
    .block_on()?;
    let missing = bundle::sync::missing(receiver_repo.as_ref(), &plan.inventory()).block_on()?;
    assert_eq!(missing.commits.len(), 2);
    assert!(missing.lfs.is_empty());
    let file = source.env.root().join("sync.kkbundle");
    plan.pack(source_repo.as_ref(), &missing, &file, options())?;
    assert_eq!(&fs::read(&file)?[..8], b"KKBNDL\0\x04");
    let invalid = source.env.root().join("invalid-patch.kkbundle");
    fs::copy(&file, &invalid)?;
    rewrite_manifest(&invalid, |manifest| {
        manifest["commits"][0]["patch"]["version"] = 99.into();
    })?;
    let error = bundle::snapshot::stage(&receiver_repo, &invalid, options(), None)
        .block_on()
        .unwrap_err();
    assert!(format!("{error:?}").contains("Invalid patch baseline"));
    assert!(
        !receiver
            .repo_path()
            .join(bundle::snapshot::JOURNAL)
            .exists()
    );

    let (receiver_repo, result) = apply_snapshot(&receiver, &receiver_repo, &file)?;
    assert_eq!(result.commits, 4);
    assert_eq!(result.heads.len(), 2);
    assert!(result.heads.contains(&c));
    assert!(result.heads.contains(&d));
    assert!(
        bundle::sync::missing(receiver_repo.as_ref(), &plan.inventory())
            .block_on()?
            .is_empty()
    );
    let (repeated, _) = apply_snapshot(&receiver, &receiver_repo, &file)?;
    assert_eq!(receiver_repo.op_id(), repeated.op_id());
    let mut tx = repeated.start_transaction();
    assert!(
        bundle::apply(tx.repo_mut(), &file, Some(&root), options())
            .block_on()
            .is_err()
    );
    Ok(())
}

#[test]
fn test_bundle_sync_repairs_only_missing_historical_lfs() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let cache = lfs::Cache::from_backend(get_git_backend(source.repo.store())?)?;
    let mut tx = source.repo.start_transaction();
    let mut parent = source.repo.store().root_commit().block_on();
    let mut commits = Vec::new();
    let mut pointers = Vec::new();
    for bytes in [
        b"first content\0".as_slice(),
        b"second content\0".as_slice(),
    ] {
        let encoded = cache
            .clean(&mut futures::io::Cursor::new(bytes))
            .block_on()?;
        pointers.push(lfs::Pointer::parse(&encoded).unwrap());
        parent = commit(
            tx.repo_mut(),
            &[&parent],
            &[
                (".gitattributes", "*.bin filter=lfs\n"),
                ("data.bin", std::str::from_utf8(&encoded)?),
            ],
        );
        commits.push(parent.clone());
    }
    let repo = tx.commit("LFS versions").block_on()?;
    let file = source.env.root().join("original.kkbundle");
    bundle::pack(repo.as_ref(), &commits, source.env.root(), &file, options()).block_on()?;
    let mut tx = receiver.repo.start_transaction();
    bundle::apply(tx.repo_mut(), &file, None, options()).block_on()?;
    let receiver_repo = tx.commit("original").block_on()?;
    let target_cache = lfs::Cache::from_backend(get_git_backend(receiver_repo.store())?)?;
    fs::remove_file(target_cache.object_path(&pointers[0]))?;
    fs::remove_file(cache.object_path(&pointers[1]))?;
    let plan =
        bundle::sync::SyncPlan::prepare(repo.as_ref(), &commits, source.env.root()).block_on()?;
    let missing = bundle::sync::missing(receiver_repo.as_ref(), &plan.inventory()).block_on()?;
    assert!(missing.commits.is_empty());
    assert_eq!(missing.lfs, [pointers[0].oid.to_string()]);
    let repair = source.env.root().join("repair.kkbundle");
    plan.pack(repo.as_ref(), &missing, &repair, options())?;
    let (repaired, result) = apply_snapshot(&receiver, &receiver_repo, &repair)?;
    assert_eq!(result.commits, 2);
    assert_eq!(result.payloads, 1);
    assert_eq!(result.heads.len(), 1);
    assert_eq!(receiver_repo.op_id(), repaired.op_id());
    assert_eq!(
        fs::read(target_cache.object_path(&pointers[0]))?,
        b"first content\0"
    );
    assert!(
        bundle::sync::missing(repaired.as_ref(), &plan.inventory())
            .block_on()?
            .is_empty()
    );

    // A valid checksum cannot turn an unreferenced payload into a valid repair.
    rewrite_manifest(&repair, |manifest| {
        manifest["payloads"][0]["pointers"] = serde_json::json!(["0".repeat(40)]);
    })?;
    assert!(
        bundle::snapshot::stage(&repaired, &repair, options(), None)
            .block_on()
            .is_err()
    );
    assert!(
        !receiver
            .repo_path()
            .join(bundle::snapshot::JOURNAL)
            .exists()
    );
    Ok(())
}

#[test]
fn test_sync_keeps_opaque_lfs_metadata_in_selected_trees() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let oid = "a".repeat(64);
    let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 1\n");
    let first = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[
            (".gitattributes", "*.bin filter=lfs\n"),
            ("one.bin", &pointer),
            ("two.bin", &pointer.replace("size 1", "size 2")),
            ("three.bin", &format!("{pointer}ext-0-test required\n")),
        ],
    );
    let last = commit(tx.repo_mut(), &[&first], &[(".kklfs", "opaque content\n")]);
    let repo = tx.commit("opaque LFS declarations").block_on()?;
    let plan = bundle::sync::SyncPlan::prepare(
        repo.as_ref(),
        &[first.clone(), last.clone()],
        source.env.root(),
    )
    .block_on()?;
    assert!(plan.inventory().lfs.is_empty());
    let missing = bundle::sync::missing(receiver.repo.as_ref(), &plan.inventory()).block_on()?;
    let file = source.env.root().join("opaque.kkbundle");
    plan.pack(repo.as_ref(), &missing, &file, options())?;
    let (target, _) = apply_snapshot(&receiver, &receiver.repo, &file)?;
    for input in [first, last] {
        assert_eq!(
            target.store().get_commit(input.id())?.tree_ids(),
            input.tree_ids()
        );
    }
    Ok(())
}

#[test]
fn test_snapshot_available_lfs_preserves_pointers_and_allows_later_repair() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let receiver = TestRepo::init_with_backend(TestRepoBackend::Git);
    let cache = lfs::Cache::from_backend(get_git_backend(source.repo.store())?)?;
    let bytes = b"content fetched later\0";
    let encoded = cache
        .clean(&mut futures::io::Cursor::new(bytes))
        .block_on()?;
    let pointer = lfs::Pointer::parse(&encoded).unwrap();
    fs::remove_file(cache.object_path(&pointer))?;
    let mut tx = source.repo.start_transaction();
    let input = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[
            (".gitattributes", "*.bin filter=lfs\n"),
            ("data.bin", std::str::from_utf8(&encoded)?),
        ],
    );
    let repo = tx.commit("missing payload").block_on()?;
    let mut plan = bundle::sync::SyncPlan::prepare(
        repo.as_ref(),
        std::slice::from_ref(&input),
        source.env.root(),
    )
    .block_on()?;
    let missing = bundle::sync::missing(receiver.repo.as_ref(), &plan.inventory()).block_on()?;
    let strict = source.env.root().join("strict.kkbundle");
    assert!(
        plan.pack(repo.as_ref(), &missing, &strict, options())
            .is_err()
    );
    plan.retain_available_lfs(repo.as_ref())?;
    assert!(plan.inventory().lfs.is_empty());
    let missing = bundle::sync::missing(receiver.repo.as_ref(), &plan.inventory()).block_on()?;
    let file = source.env.root().join("available.kkbundle");
    plan.pack(repo.as_ref(), &missing, &file, options())?;
    let (target, result) = apply_snapshot(&receiver, &receiver.repo, &file)?;
    assert_eq!(result.payloads, 0);
    assert_eq!(result.heads.as_slice(), std::slice::from_ref(&input));
    assert_eq!(
        target.store().get_commit(input.id())?.tree_ids(),
        input.tree_ids()
    );

    cache
        .clean(&mut futures::io::Cursor::new(bytes))
        .block_on()?;
    let mut plan = bundle::sync::SyncPlan::prepare(
        repo.as_ref(),
        std::slice::from_ref(&input),
        source.env.root(),
    )
    .block_on()?;
    plan.retain_available_lfs(repo.as_ref())?;
    let missing = bundle::sync::missing(target.as_ref(), &plan.inventory()).block_on()?;
    assert!(missing.commits.is_empty());
    assert!(missing.objects.is_empty());
    assert_eq!(missing.lfs, [pointer.oid.to_string()]);
    let file = source.env.root().join("repair.kkbundle");
    plan.pack(repo.as_ref(), &missing, &file, options())?;
    let (repaired, result) = apply_snapshot(&receiver, &target, &file)?;
    assert_eq!(result.payloads, 1);
    let target_cache = lfs::Cache::from_backend(get_git_backend(repaired.store())?)?;
    assert_eq!(fs::read(target_cache.object_path(&pointer))?, bytes);
    fs::write(cache.object_path(&pointer), b"corrupt")?;
    assert!(plan.retain_available_lfs(repo.as_ref()).is_err());
    Ok(())
}

#[test]
fn test_bundle_sync_rejects_requests_outside_offer() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let a = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("file", "data")],
    );
    let plan = bundle::sync::SyncPlan::prepare(tx.repo(), &[a], source.env.root()).block_on()?;
    let file = source.env.root().join("bad.kkbundle");
    for missing in [
        bundle::sync::Missing {
            commits: vec!["f".repeat(40)],
            modules: vec![],
            lfs: vec![],
            objects: vec![],
        },
        bundle::sync::Missing {
            commits: vec![],
            modules: vec![],
            lfs: vec!["f".repeat(64)],
            objects: vec![],
        },
    ] {
        assert!(plan.pack(tx.repo(), &missing, &file, options()).is_err());
        assert!(!file.exists());
    }
    Ok(())
}

#[test]
fn test_visible_snapshot_requires_matching_kk_metadata() -> TestResult {
    let source = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut tx = source.repo.start_transaction();
    let commit = commit(
        tx.repo_mut(),
        &[&source.repo.store().root_commit().block_on()],
        &[("file", "data")],
    );
    let repo = tx.commit("source").block_on()?;
    let plan =
        bundle::sync::SyncPlan::prepare(repo.as_ref(), &[commit], source.env.root()).block_on()?;
    let mut inventory = plan.inventory();
    assert!(
        bundle::sync::missing(repo.as_ref(), &inventory)
            .block_on()?
            .is_empty()
    );
    inventory.commits[0].metadata = "00".repeat(32);
    let error = bundle::sync::missing(repo.as_ref(), &inventory)
        .block_on()
        .unwrap_err();
    assert!(error.to_string().contains("metadata differs"));
    Ok(())
}
