// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::fs;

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
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::CommitRewriter;
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::shallow::ShallowState;
use pollster::FutureExt as _;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::create_tree;
use testutils::repo_path;

fn options() -> GitSubprocessOptions {
    GitSettings::from_settings(&testutils::user_settings())
        .unwrap()
        .to_subprocess_options()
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
fn test_bundle_rejects_invalid_selection_corruption_and_discarded_history() -> TestResult {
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
    ShallowState {
        discarded: [a.id().clone()].into(),
    }
    .save(receiver.repo_path())?;
    let error = bundle::apply(target_tx.repo_mut(), &file, None, options())
        .block_on()
        .err()
        .unwrap();
    assert!(error.to_string().contains("discarded history"));
    assert!(!target_tx.repo().has_changes());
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
    assert_eq!(&fs::read(&file)?[..8], b"KKBNDL\0\x02");
    let mut tx = receiver_repo.start_transaction();
    let result = bundle::apply(tx.repo_mut(), &file, None, options()).block_on()?;
    assert_eq!(result.commits, 2);
    assert_eq!(result.heads.len(), 2);
    assert!(result.heads.contains(&c));
    assert!(result.heads.contains(&d));
    let receiver_repo = tx.commit("sync branches").block_on()?;
    assert!(
        bundle::sync::missing(receiver_repo.as_ref(), &plan.inventory())
            .block_on()?
            .is_empty()
    );
    let mut tx = receiver_repo.start_transaction();
    bundle::apply(tx.repo_mut(), &file, None, options()).block_on()?;
    assert!(!tx.repo().has_changes());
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
    let mut tx = receiver_repo.start_transaction();
    let result = bundle::apply(tx.repo_mut(), &repair, None, options()).block_on()?;
    assert_eq!(result.commits, 0);
    assert_eq!(result.payloads, 1);
    assert!(result.heads.is_empty());
    assert!(!tx.repo().has_changes());
    assert_eq!(
        fs::read(target_cache.object_path(&pointers[0]))?,
        b"first content\0"
    );
    assert!(
        bundle::sync::missing(tx.repo(), &plan.inventory())
            .block_on()?
            .is_empty()
    );

    // A valid checksum cannot turn an unreferenced payload into a valid repair.
    rewrite_manifest(&repair, |manifest| {
        manifest["lfs_sources"] = serde_json::json!([]);
    })?;
    assert!(
        bundle::apply(tx.repo_mut(), &repair, None, options())
            .block_on()
            .is_err()
    );
    assert!(!tx.repo().has_changes());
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
            lfs: vec![],
        },
        bundle::sync::Missing {
            commits: vec![],
            lfs: vec!["f".repeat(64)],
        },
    ] {
        assert!(plan.pack(tx.repo(), &missing, &file, options()).is_err());
        assert!(!file.exists());
    }
    Ok(())
}
