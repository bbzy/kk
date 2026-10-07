// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::submodule::PinCollector;
use pollster::FutureExt as _;
use testutils::TestRepo;
use testutils::create_tree_with;
use testutils::repo_path;

#[test]
fn pin_collector_preserves_conflict_terms() {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let pins: Vec<_> = (1..=4)
        .map(|byte| CommitId::from_bytes(&[byte; 20]))
        .collect();
    let trees: Vec<_> = pins
        .iter()
        .map(|pin| {
            create_tree_with(repo, |builder| {
                builder.submodule(repo_path("dir/child"), pin.clone());
            })
        })
        .collect();
    let empty = MergedTree::resolved(repo.store().clone(), repo.store().empty_tree_id().clone());
    let file = create_tree_with(repo, |builder| {
        builder.file(repo_path("dir"), "file instead of directory");
    });
    let merge = |base: &MergedTree, left: &MergedTree, right: &MergedTree| {
        MergedTree::new(
            repo.store().clone(),
            Merge::from_removes_adds(
                [base.tree_ids().as_resolved().unwrap().clone()],
                [
                    left.tree_ids().as_resolved().unwrap().clone(),
                    right.tree_ids().as_resolved().unwrap().clone(),
                ],
            ),
            ConflictLabels::unlabeled(),
        )
    };
    let snapshots = [
        trees[1].clone(),
        merge(&trees[0], &trees[1], &trees[2]),
        merge(&trees[0], &trees[1], &empty),
        merge(&empty, &trees[3], &file),
        merge(&trees[0], &trees[0], &trees[1]),
    ];
    let mut collector = PinCollector::default();
    let mut expected = BTreeSet::new();
    for snapshot in &snapshots {
        for (_, value) in futures::executor::block_on_stream(snapshot.entries()) {
            for value in value.unwrap().iter().flatten() {
                if let TreeValue::GitSubmodule(id) = value {
                    expected.insert(id.clone());
                }
            }
        }

        collector.collect(snapshot).block_on().unwrap();
    }

    assert_eq!(expected, pins[..3].iter().cloned().collect());
    assert_eq!(collector.into_pins(), pins.into_iter().collect());
}

#[cfg(feature = "git")]
#[test]
fn pin_collector_skips_shared_trees_and_retries_read_errors() {
    use std::fs;

    use jj_lib::git_backend::GitBackend;
    use jj_lib::repo_path::RepoPath;
    use testutils::TestRepoBackend;

    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let store = repo.store();
    let old_pin = CommitId::from_bytes(&[1; 20]);
    let new_pin = CommitId::from_bytes(&[2; 20]);
    let first = create_tree_with(repo, |builder| {
        builder.file(repo_path("marker"), "first");
        builder.submodule(repo_path("dir/child"), old_pin.clone());
    });
    let second = create_tree_with(repo, |builder| {
        builder.file(repo_path("marker"), "second");
        builder.submodule(repo_path("dir/child"), old_pin.clone());
        builder.submodule(repo_path("another"), new_pin.clone());
    });
    let moved = create_tree_with(repo, |builder| {
        builder.submodule(repo_path("moved/child"), old_pin.clone());
    });
    let Some(TreeValue::Tree(shared_id)) = first
        .path_value(repo_path("dir"))
        .block_on()
        .unwrap()
        .into_resolved()
        .unwrap()
    else {
        panic!("expected a shared directory tree");
    };
    let backend = store.backend_impl::<GitBackend>().unwrap();
    let hex = shared_id.hex();
    let object = backend
        .git_repo_path()
        .join("objects")
        .join(&hex[..2])
        .join(&hex[2..]);
    let bytes = fs::read(&object).unwrap();
    let mut collector = PinCollector::default();
    collector.collect(&first).block_on().unwrap();
    fs::remove_file(&object).unwrap();
    store.clear_caches();
    assert!(
        store
            .backend()
            .read_tree(RepoPath::root(), &shared_id)
            .block_on()
            .is_err()
    );

    collector.collect(&first).block_on().unwrap();
    collector.collect(&second).block_on().unwrap();
    collector.collect(&moved).block_on().unwrap();
    let expected = BTreeSet::from([old_pin, new_pin]);
    assert_eq!(collector.into_pins(), expected);

    let mut retry = PinCollector::default();
    assert!(retry.collect(&second).block_on().is_err());
    fs::write(&object, bytes).unwrap();
    store.clear_caches();
    retry.collect(&second).block_on().unwrap();
    assert_eq!(retry.into_pins(), expected);
}

#[test]
fn managed_directory_distinguishes_legacy_view_from_independent_git() {
    use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

    let directory = tempfile::tempdir().unwrap();
    let metadata = directory.path().join(".git");
    std::fs::create_dir(&metadata).unwrap();
    std::fs::write(metadata.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    assert!(ManagedModuleWorkingCopy::check_directory(directory.path()).is_err());
    let marker = metadata.join("kk-virtual.toml");
    std::fs::write(&marker, "depth = 1\n").unwrap();
    assert!(ManagedModuleWorkingCopy::check_directory(directory.path()).is_ok());
    assert!(metadata.join("HEAD").exists());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "depth = 1\n");
    std::fs::remove_file(&marker).unwrap();
    assert!(ManagedModuleWorkingCopy::check_directory(directory.path()).is_err());
}
