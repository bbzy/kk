// Copyright 2026 The kk Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::fs;

use jj_lib::backend::TreeValue;
use jj_lib::files;
use jj_lib::git::get_git_backend;
use jj_lib::lfs::Cache;
use jj_lib::lfs::Pointer;
use jj_lib::lfs::PushScanner;
use jj_lib::lfs::has_push_objects;
use jj_lib::lfs::list_files;
use jj_lib::local_working_copy::LockedLocalWorkingCopy;
use jj_lib::local_working_copy::TreeState;
use jj_lib::local_working_copy::TreeStateSettings;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::working_copy::SnapshotOptions;
use pollster::FutureExt as _;
use prost::Message as _;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::assert_tree_eq;
use testutils::commit_with_tree;
use testutils::create_tree;
use testutils::create_tree_with;
use testutils::empty_snapshot_options;
use testutils::repo_path;

fn read_blob(tree: &MergedTree, name: &str) -> Vec<u8> {
    let path = repo_path(name);
    let value = tree.path_value(path).block_on().unwrap();
    let Some(TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("expected a resolved file at {name}");
    };
    testutils::read_file(tree.store(), path, id)
}

fn automatic_options() -> SnapshotOptions<'static> {
    SnapshotOptions {
        max_new_file_size: 128,
        ..empty_snapshot_options()
    }
}

#[test]
fn test_push_objects_follow_selected_history_and_shallow_boundaries() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 100\n",
        "a".repeat(64)
    );
    let tree = create_tree(repo, &[(repo_path("asset.bin"), &pointer)]);
    let parent = commit_with_tree(repo.store(), tree);
    assert!(has_push_objects(repo.as_ref(), &parent)?);

    let mut tx = repo.start_transaction();
    let child = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], repo.store().empty_merged_tree())
        .write()
        .block_on()?;
    assert!(has_push_objects(repo.as_ref(), &child)?);
    let ordinary = commit_with_tree(
        repo.store(),
        create_tree(repo, &[(repo_path("ordinary"), &"x".repeat(8192))]),
    );
    assert!(!has_push_objects(repo.as_ref(), &ordinary)?);
    let gitlink = commit_with_tree(
        repo.store(),
        create_tree_with(repo, |builder| {
            builder.submodule(repo_path("child"), parent.id().clone());
        }),
    );
    assert!(!has_push_objects(repo.as_ref(), &gitlink)?);
    assert!(!has_push_objects(
        repo.as_ref(),
        &repo.store().root_commit().block_on()
    )?);

    // The historical pointer must not be visited beyond an explicit boundary.
    let backend = get_git_backend(repo.store())?;
    fs::write(
        backend.git_repo_path().join("shallow"),
        format!("{}\n", child.id().hex()),
    )?;
    assert!(!has_push_objects(repo.as_ref(), &child)?);
    fs::remove_file(backend.git_repo_path().join("shallow"))?;
    assert!(has_push_objects(repo.as_ref(), &child)?);
    Ok(())
}

#[test]
fn test_lfs_directory_summary_recovers_missing_and_corrupt_blocks() -> TestResult {
    for corrupt in [false, true] {
        let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
        let root = workspace.workspace.workspace_root().to_owned();
        fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
        fs::write(root.join("file.bin"), b"payload".repeat(100))?;
        let tree = workspace.snapshot()?;
        let repo_path = workspace.repo_path();
        assert!(repo_path.join("lfs-directory-state/v2").is_dir());
        let blocks = repo_path.join("derived-data/blocks");
        if corrupt {
            for shard in fs::read_dir(&blocks)? {
                for block in fs::read_dir(shard?.path())? {
                    fs::write(block?.path(), b"corrupt derived block")?;
                }
            }
        } else {
            fs::remove_dir_all(&blocks)?;
        }

        let reloaded = workspace
            .env
            .load_repo_at_head(workspace.repo.settings(), repo_path);
        let tree = MergedTree::new(
            reloaded.store().clone(),
            tree.tree_ids().clone(),
            jj_lib::conflict_labels::ConflictLabels::unlabeled(),
        );
        let mut tx = reloaded.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(vec![reloaded.store().root_commit_id().clone()], tree)
            .set_description("rebuild directory summary")
            .write()
            .block_on()?;
        assert!(has_push_objects(tx.repo_mut(), &commit)?);
        let repo = tx.commit("rebuild directory summary").block_on()?;
        assert!(blocks.is_dir());
        assert_eq!(
            list_files(repo.store(), &root, &commit.tree())
                .block_on()?
                .len(),
            1
        );
    }
    Ok(())
}

#[test]
fn test_push_cache_rebuilds_missing_blocks_and_preserves_source_errors() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 100\n",
        "b".repeat(64)
    );
    let tree = create_tree(repo, &[(repo_path("asset"), &pointer)]);
    let parent = commit_with_tree(repo.store(), tree);
    assert!(PushScanner::load(repo.as_ref())?.scan(&parent)?.is_needed());
    let backend = get_git_backend(repo.store())?;
    let root = backend.git_repo_path().parent().unwrap().parent().unwrap();
    let blocks = root.join("derived-data/blocks");
    fs::remove_dir_all(&blocks)?;
    // Index checksums still match, but every referenced block has disappeared.
    assert!(PushScanner::load(repo.as_ref())?.scan(&parent)?.is_needed());
    let mut tx = repo.start_transaction();
    let child = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], repo.store().empty_merged_tree())
        .write()
        .block_on()?;
    // The historical blob can disappear after caching without affecting an
    // already-complete manifest. Recovery must report its absence if needed.
    let oid = backend
        .git_repo()
        .write_blob(pointer.as_bytes())?
        .detach()
        .to_string();
    fs::remove_file(
        backend
            .git_repo_path()
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..]),
    )?;
    assert!(PushScanner::load(repo.as_ref())?.scan(&parent)?.is_needed());
    assert!(PushScanner::load(repo.as_ref())?.scan(&child)?.is_needed());
    fs::remove_dir_all(&blocks)?;
    assert!(PushScanner::load(repo.as_ref())?.scan(&child).is_err());
    Ok(())
}

#[test]
fn test_push_cache_is_optional_and_shared_between_scanners() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let ordinary = commit_with_tree(
        repo.store(),
        create_tree(repo, &[(repo_path("plain"), "ordinary")]),
    );
    let mut first = PushScanner::load(repo.as_ref())?;
    let mut second = PushScanner::load(repo.as_ref())?;
    assert!(!first.scan(&ordinary)?.is_needed());
    assert!(!second.scan(&ordinary)?.is_needed());
    let backend = get_git_backend(repo.store())?;
    let root = backend.git_repo_path().parent().unwrap().parent().unwrap();
    for name in ["lfs-objects", "lfs-history", "lfs-targets", "derived-data"] {
        let path = root.join(name);
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::write(path, b"unwritable cache directory")?;
    }
    assert!(
        !PushScanner::load(repo.as_ref())?
            .scan(&ordinary)?
            .is_needed()
    );
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
        "a".repeat(64)
    );
    let lfs = commit_with_tree(
        repo.store(),
        create_tree(repo, &[(repo_path("asset"), &pointer)]),
    );
    assert!(PushScanner::load(repo.as_ref())?.scan(&lfs)?.is_needed());
    Ok(())
}

#[test]
fn test_lfs_generated_manifest_lifecycle() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"exact\r\n\0bytes".repeat(100);
    fs::write(root.join("asset with spaces.bin"), &payload)?;
    // Generated metadata must be included even when new ordinary files matching
    // the same ignore pattern would be left untracked.
    fs::write(root.join(".gitignore"), ".kklfs\n")?;
    let (tree, stats) = workspace.snapshot_with_options(&automatic_options())?;
    assert!(stats.untracked_paths.is_empty());
    let encoded = read_blob(&tree, "asset with spaces.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let manifest = read_blob(&tree, ".kklfs");
    assert!(manifest.starts_with(b"# Generated by kk. Do not edit manually.\n"));
    assert!(String::from_utf8(manifest.clone())?.contains("asset with spaces.bin"));
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    assert_eq!(fs::read(cache.object_path(&pointer))?, payload);
    assert_eq!(fs::read(root.join("asset with spaces.bin"))?, payload);
    let before = fs::metadata(root.join(".kklfs"))?.modified()?;
    assert_tree_eq!(
        tree,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    assert_eq!(fs::metadata(root.join(".kklfs"))?.modified()?, before);
    assert_eq!(
        list_files(workspace.repo.store(), &root, &tree)
            .block_on()?
            .len(),
        1
    );

    fs::write(root.join("asset with spaces.bin"), b"small")?;
    let small = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(Pointer::parse(&read_blob(&small, "asset with spaces.bin")).is_some());
    assert_eq!(read_blob(&small, ".kklfs"), manifest);
    fs::write(root.join("asset with spaces.bin"), b"")?;
    let truncated = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(read_blob(&truncated, "asset with spaces.bin").is_empty());
    assert_eq!(read_blob(&truncated, ".kklfs"), manifest);
    fs::write(root.join("asset with spaces.bin"), b"tiny")?;
    let grown = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(Pointer::parse(&read_blob(&grown, "asset with spaces.bin")).is_some());
    fs::remove_file(root.join("asset with spaces.bin"))?;
    let empty = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(
        empty
            .path_value(repo_path(".kklfs"))
            .block_on()?
            .is_absent()
    );
    assert!(!root.join(".kklfs").exists());
    Ok(())
}

#[test]
fn test_lfs_size_threshold_preserves_tracked_files() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"ordinary contents".repeat(100);
    fs::write(root.join("large.bin"), &payload)?;
    fs::write(root.join("growing.bin"), b"small")?;
    fs::create_dir(root.join("ignored"))?;
    fs::write(root.join("ignored/tracked.bin"), &payload)?;
    let ordinary = workspace.snapshot()?;
    assert_tree_eq!(
        ordinary,
        workspace.snapshot_with_options(&automatic_options())?.0
    );

    let modified_payload = b"modified ordinary contents".repeat(100);
    fs::write(root.join("large.bin"), &modified_payload)?;
    fs::write(root.join("growing.bin"), &modified_payload)?;
    fs::write(root.join("ignored/tracked.bin"), &modified_payload)?;
    fs::write(root.join(".gitignore"), "ignored/\n")?;
    let modified = workspace.snapshot_with_options(&automatic_options())?.0;
    for name in ["large.bin", "growing.bin", "ignored/tracked.bin"] {
        assert_eq!(read_blob(&modified, name), modified_payload);
    }
    assert!(
        modified
            .path_value(repo_path(".kklfs"))
            .block_on()?
            .is_absent()
    );
    assert!(!root.join(".kklfs").exists());
    assert_tree_eq!(
        modified,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_new_files_respect_size_threshold_and_ignores() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let options = automatic_options();
    let threshold_payload = vec![b'x'; options.max_new_file_size as usize];
    let large_payload = vec![b'y'; options.max_new_file_size as usize + 1];
    fs::write(root.join("threshold.bin"), &threshold_payload)?;
    fs::write(root.join("large.bin"), &large_payload)?;
    fs::write(root.join(".gitignore"), "ignored.bin\nignored/\n")?;
    fs::write(root.join("ignored.bin"), &large_payload)?;
    fs::create_dir(root.join("ignored"))?;
    fs::write(root.join("ignored/large.bin"), &large_payload)?;
    let tree = workspace.snapshot_with_options(&options)?.0;
    assert_eq!(read_blob(&tree, "threshold.bin"), threshold_payload);
    assert!(Pointer::parse(&read_blob(&tree, "large.bin")).is_some());
    for name in ["ignored.bin", "ignored/large.bin"] {
        assert!(tree.path_value(repo_path(name)).block_on()?.is_absent());
    }
    assert_eq!(
        String::from_utf8(read_blob(&tree, ".kklfs"))?,
        "# Generated by kk. Do not edit manually.\nfiles = [\"large.bin\"]\n"
    );
    assert_tree_eq!(tree, workspace.snapshot_with_options(&options)?.0);
    Ok(())
}

#[test]
fn test_lfs_generated_manifest_attribute_handoff() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"ordinary contents".repeat(100);
    fs::write(root.join("file.bin"), &payload)?;
    let converted = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(Pointer::parse(&read_blob(&converted, "file.bin")).is_some());

    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    let attributed = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(
        read_blob(&attributed, "file.bin"),
        read_blob(&converted, "file.bin")
    );
    assert!(!root.join(".kklfs").exists());
    fs::remove_file(root.join(".gitattributes"))?;
    let restored = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(
        read_blob(&restored, "file.bin"),
        read_blob(&converted, "file.bin")
    );
    assert_eq!(
        read_blob(&restored, ".kklfs"),
        read_blob(&converted, ".kklfs")
    );
    assert_tree_eq!(
        restored,
        workspace.snapshot_with_options(&automatic_options())?.0
    );

    fs::write(root.join(".gitattributes"), "*.bin -filter\n")?;
    let disabled = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(read_blob(&disabled, "file.bin"), payload);
    assert!(!root.join(".kklfs").exists());
    Ok(())
}

#[test]
fn test_lfs_ignores_local_attributes_and_keeps_shared_manifest() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join("file.bin"), b"payload".repeat(100))?;
    let first = workspace.snapshot_with_options(&automatic_options())?.0;
    let backend = get_git_backend(workspace.repo.store())?;
    fs::create_dir_all(backend.git_repo_path().join("info"))?;
    fs::write(
        backend.git_repo_path().join("info/attributes"),
        "*.bin filter=lfs\n",
    )?;
    let second = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_tree_eq!(first, second);
    fs::write(root.join("small.bin"), "small")?;
    let with_small = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(!String::from_utf8(read_blob(&with_small, ".kklfs"))?.contains("small.bin"));
    assert_eq!(read_blob(&with_small, "small.bin"), b"small");
    assert_tree_eq!(
        with_small,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_manifest_checkout_missing_cache_and_literal_pointer() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"payload".repeat(100);
    fs::write(root.join("file.bin"), &payload)?;
    let tree = workspace.snapshot_with_options(&automatic_options())?.0;
    let encoded = read_blob(&tree, "file.bin");
    fs::write(root.join("literal.txt"), &encoded)?;
    let tree = workspace.snapshot()?;
    let commit = commit_with_tree(workspace.repo.store(), tree.clone());
    let empty = commit_with_tree(
        workspace.repo.store(),
        workspace.repo.store().empty_merged_tree(),
    );
    let op = workspace.repo.op_id().clone();
    workspace
        .workspace
        .check_out(op.clone(), None, &empty)
        .block_on()?;
    workspace
        .workspace
        .check_out(op.clone(), None, &commit)
        .block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, payload);
    assert_eq!(fs::read(root.join("literal.txt"))?, encoded);
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    let pointer = Pointer::parse(&encoded).unwrap();
    fs::remove_file(cache.object_path(&pointer))?;
    workspace
        .workspace
        .check_out(op.clone(), None, &empty)
        .block_on()?;
    workspace
        .workspace
        .check_out(op, None, &commit)
        .block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    assert_tree_eq!(
        tree,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    fs::write(root.join(".gitattributes"), "file.bin -filter\n")?;
    assert!(
        workspace
            .snapshot_with_options(&automatic_options())
            .is_err()
    );
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    cache.clean(&mut payload.as_slice()).block_on()?;
    let ordinary = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(read_blob(&ordinary, "file.bin"), payload);
    assert_eq!(fs::read(root.join("file.bin"))?, payload);
    assert_tree_eq!(
        ordinary,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_manifest_protects_non_generated_files_and_cache_failure() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join("file.bin"), b"payload".repeat(100))?;
    fs::write(root.join(".kklfs"), "user-owned contents\n")?;
    assert!(
        workspace
            .snapshot_with_options(&automatic_options())
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(root.join(".kklfs"))?,
        "user-owned contents\n"
    );
    fs::remove_file(root.join(".kklfs"))?;
    let backend = get_git_backend(workspace.repo.store())?;
    fs::write(backend.git_repo_path().join("lfs"), "not a directory")?;
    assert!(
        workspace
            .snapshot_with_options(&automatic_options())
            .is_err()
    );
    assert!(!root.join(".kklfs").exists());
    Ok(())
}

#[test]
fn test_lfs_manifest_sparse_preserves_unmaterialized_paths() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join("left.bin"), b"left".repeat(100))?;
    fs::write(root.join("right.bin"), b"right\r\n".repeat(100))?;
    let tree = workspace.snapshot_with_options(&automatic_options())?.0;
    let mut locked = workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked
        .locked_wc()
        .set_sparse_patterns(vec![repo_path("left.bin").to_owned()])
        .block_on()?;
    locked.finish(workspace.repo.op_id().clone()).block_on()?;
    assert!(!root.join("right.bin").exists());
    assert!(!root.join(".kklfs").exists());
    assert_tree_eq!(
        tree,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    fs::remove_file(root.join("left.bin"))?;
    let deleted = workspace.snapshot_with_options(&automatic_options())?.0;
    let manifest = String::from_utf8(read_blob(&deleted, ".kklfs"))?;
    assert!(!manifest.contains("left.bin"));
    assert!(manifest.contains("right.bin"));
    let mut locked = workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked
        .locked_wc()
        .set_sparse_patterns(vec![
            repo_path(".kklfs").to_owned(),
            repo_path(".gitattributes").to_owned(),
        ])
        .block_on()?;
    locked.finish(workspace.repo.op_id().clone()).block_on()?;
    fs::write(
        root.join(".gitattributes"),
        "right.bin -filter text eol=lf\n",
    )?;
    let ordinary = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(read_blob(&ordinary, "right.bin"), b"right\n".repeat(100));
    assert!(!root.join("right.bin").exists());
    assert!(!root.join(".kklfs").exists());
    Ok(())
}

#[test]
fn test_lfs_manifest_merge_reconciles_generated_records() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 100\n",
        "a".repeat(64)
    );
    let left = create_tree(
        &workspace.repo,
        &[
            (repo_path("left.bin"), &pointer),
            (
                repo_path(".kklfs"),
                "# Generated by kk. Do not edit manually.\nfiles = [\"left.bin\"]\n",
            ),
        ],
    );
    let right = create_tree(
        &workspace.repo,
        &[
            (repo_path("right.bin"), &pointer),
            (
                repo_path(".kklfs"),
                "# Generated by kk. Do not edit manually.\nfiles = [\"right.bin\"]\n",
            ),
        ],
    );
    let tree = MergedTree::merge(Merge::from_removes_adds(
        vec![(workspace.repo.store().empty_merged_tree(), "base".into())],
        vec![(left, "left".into()), (right, "right".into())],
    ))
    .block_on()?;
    let commit = commit_with_tree(workspace.repo.store(), tree);
    workspace
        .workspace
        .check_out(workspace.repo.op_id().clone(), None, &commit)
        .block_on()?;
    let merged = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(
        merged
            .path_value(repo_path(".kklfs"))
            .block_on()?
            .is_resolved()
    );
    let manifest = String::from_utf8(read_blob(&merged, ".kklfs"))?;
    assert!(manifest.contains("left.bin") && manifest.contains("right.bin"));
    assert_eq!(
        list_files(workspace.repo.store(), &root, &merged)
            .block_on()?
            .len(),
        2
    );
    assert_tree_eq!(
        merged,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_attributes_and_large_snapshot() -> TestResult {
    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = test_workspace.workspace.workspace_root().to_owned();
    fs::create_dir(root.join("nested"))?;
    fs::write(
        root.join(".gitattributes"),
        "[attr]media filter=lfs -text\n*.bin media\nraw.bin -filter\n",
    )?;
    fs::write(root.join("nested/.gitattributes"), "*.bin -filter\n")?;
    let payload = b"large\r\n\0".repeat(10000);
    fs::write(root.join("large.bin"), &payload)?;
    fs::write(root.join("empty.bin"), b"")?;
    fs::write(root.join("raw.bin"), &payload)?;
    fs::write(root.join("nested/file.bin"), &payload)?;
    let (tree, stats) = test_workspace.snapshot_with_options(&SnapshotOptions {
        max_new_file_size: 128,
        ..empty_snapshot_options()
    })?;
    assert!(stats.untracked_paths.is_empty());
    assert_eq!(read_blob(&tree, "raw.bin"), payload);
    assert_eq!(read_blob(&tree, "nested/file.bin"), payload);
    let encoded = read_blob(&tree, "large.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    assert_eq!(pointer.size, payload.len() as u64);
    assert!(read_blob(&tree, "empty.bin").is_empty());
    let cache = Cache::from_backend(get_git_backend(test_workspace.repo.store())?)?;
    assert_eq!(fs::read(cache.object_path(&pointer))?, payload);
    assert_eq!(fs::read(root.join("large.bin"))?, payload);
    let listed = list_files(test_workspace.repo.store(), &root, &tree).block_on()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path.as_ref(), repo_path("large.bin"));
    assert_eq!(listed[0].pointer, pointer);
    assert!(listed[0].cached);
    assert!(!listed[0].conflicted);
    assert_tree_eq!(
        tree,
        test_workspace
            .snapshot_with_options(&SnapshotOptions {
                max_new_file_size: 128,
                ..empty_snapshot_options()
            })?
            .0
    );

    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    let (converted, stats) = test_workspace.snapshot_with_options(&SnapshotOptions {
        max_new_file_size: 128,
        ..empty_snapshot_options()
    })?;
    assert!(stats.untracked_paths.is_empty());
    assert_eq!(read_blob(&converted, "raw.bin"), encoded);
    let backend = get_git_backend(test_workspace.repo.store())?;
    fs::create_dir_all(backend.git_repo_path().join("info"))?;
    fs::write(
        backend.git_repo_path().join("info/attributes"),
        "nested/*.bin filter=lfs\n",
    )?;
    let (with_local_attributes, stats) =
        test_workspace.snapshot_with_options(&SnapshotOptions {
            max_new_file_size: 128,
            ..empty_snapshot_options()
        })?;
    assert!(stats.untracked_paths.is_empty());
    assert_eq!(
        read_blob(&with_local_attributes, "nested/file.bin"),
        payload
    );
    let listed =
        list_files(test_workspace.repo.store(), &root, &with_local_attributes).block_on()?;
    assert_eq!(
        listed
            .iter()
            .map(|entry| entry.path.as_internal_file_string())
            .collect::<Vec<_>>(),
        ["large.bin", "raw.bin"]
    );
    Ok(())
}

#[test]
fn test_lfs_checkout_missing_cache_and_same_revision_materialization() -> TestResult {
    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = test_workspace.workspace.workspace_root().to_owned();
    let payload = b"keep\r\nexact\0bytes";
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), payload)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(root.join("file.bin"), fs::Permissions::from_mode(0o755))?;
    }
    let tree = test_workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let repo = test_workspace.repo.clone();
    let cache = Cache::from_backend(get_git_backend(repo.store())?)?;
    fs::remove_file(cache.object_path(&pointer))?;
    let commit = commit_with_tree(repo.store(), tree.clone());
    let empty = commit_with_tree(repo.store(), repo.store().empty_merged_tree());
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &empty)
        .block_on()?;
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);

    cache.clean(&mut payload.as_slice()).block_on()?;
    let stats = test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(stats.updated_files, 1);
    assert_eq!(fs::read(root.join("file.bin"))?, payload);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_ne!(
            fs::metadata(root.join("file.bin"))?.permissions().mode() & 0o111,
            0
        );
    }
    assert_tree_eq!(tree, test_workspace.snapshot()?);

    fs::write(root.join("file.bin"), b"user edits")?;
    let mut locked = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    assert_eq!(
        locked
            .locked_wc()
            .downcast_mut::<LockedLocalWorkingCopy>()
            .unwrap()
            .checkout_lfs()
            .block_on()?
            .updated_files,
        0
    );
    locked.finish(repo.op_id().clone()).block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, b"user edits");

    fs::write(root.join("file.bin"), &encoded)?;
    fs::write(cache.object_path(&pointer), vec![0; pointer.size as usize])?;
    let mut locked = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    assert!(
        locked
            .locked_wc()
            .downcast_mut::<LockedLocalWorkingCopy>()
            .unwrap()
            .checkout_lfs()
            .block_on()
            .is_err()
    );
    drop(locked);
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    Ok(())
}

#[test]
fn test_lfs_snapshot_materializes_cache_without_fsmonitor_changes() -> TestResult {
    for automatic in [false, true] {
        let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
        let root = workspace.workspace.workspace_root().to_owned();
        let payload = b"exact\r\n\0bytes".repeat(100);
        if !automatic {
            fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
        }
        fs::write(root.join("file.bin"), &payload)?;
        let tree = workspace.snapshot_with_options(&automatic_options())?.0;
        let encoded = read_blob(&tree, "file.bin");
        let pointer = Pointer::parse(&encoded).unwrap();
        let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
        fs::remove_file(cache.object_path(&pointer))?;
        fs::write(root.join("file.bin"), &encoded)?;
        assert_tree_eq!(
            tree,
            workspace.snapshot_with_options(&automatic_options())?.0
        );
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);

        // Simulate another workspace filling the shared cache, without changing
        // this workspace's files or the fsmonitor's list of changed paths.
        cache.clean(&mut payload.as_slice()).block_on()?;
        let settings = TreeStateSettings {
            fsmonitor_settings: jj_lib::fsmonitor::FsmonitorSettings::Test {
                changed_files: Vec::new(),
            },
            ..TreeStateSettings::try_from_user_settings(workspace.repo.settings())?
        };
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        assert!(state.snapshot(&automatic_options()).block_on()?.0);
        assert_tree_eq!(tree, state.current_tree().clone());
        assert_eq!(fs::read(root.join("file.bin"))?, payload);
        state.save()?;
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        assert!(!state.snapshot(&automatic_options()).block_on()?.0);
        assert_tree_eq!(tree, state.current_tree().clone());

        // An unchanged sparse selection also refreshes cached pointers.
        fs::write(root.join("file.bin"), &encoded)?;
        let repo = workspace.repo.clone();
        let mut locked = workspace
            .workspace
            .start_working_copy_mutation()
            .block_on()?;
        let patterns = locked.locked_wc().sparse_patterns()?.to_vec();
        assert_eq!(
            locked
                .locked_wc()
                .set_sparse_patterns(patterns)
                .block_on()?
                .updated_files,
            1
        );
        locked.finish(repo.op_id().clone()).block_on()?;
        assert_eq!(fs::read(root.join("file.bin"))?, payload);
    }
    Ok(())
}

#[test]
fn test_lfs_pending_state_bootstrap_and_recovery() -> TestResult {
    use jj_local_working_copy::protos::local_working_copy as proto;

    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"pending content".repeat(100);
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), &payload)?;
    let tree = workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    fs::remove_file(cache.object_path(&pointer))?;
    fs::write(root.join("file.bin"), &encoded)?;
    assert_tree_eq!(tree, workspace.snapshot()?);
    let settings = TreeStateSettings {
        fsmonitor_settings: jj_lib::fsmonitor::FsmonitorSettings::Test {
            changed_files: Vec::new(),
        },
        ..TreeStateSettings::try_from_user_settings(workspace.repo.settings())?
    };
    let state_path = root.join(".kk/working_copy/tree_state");
    let saved = proto::TreeState::decode(fs::read(&state_path)?.as_slice())?;
    assert_eq!(saved.pending_lfs_checkout.as_ref().unwrap().files.len(), 1);
    for pending in [
        None,
        Some(proto::PendingLfsCheckout {
            files: vec![proto::PendingLfsFile {
                path: "file.bin".to_owned(),
                pointer: b"invalid cached pointer".to_vec(),
            }],
        }),
        Some(proto::PendingLfsCheckout {
            files: vec![proto::PendingLfsFile {
                path: "../outside".to_owned(),
                pointer: encoded.clone(),
            }],
        }),
    ] {
        let mut old = saved.clone();
        old.pending_lfs_checkout = pending;
        fs::write(&state_path, old.encode_to_vec())?;
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        assert!(state.snapshot(&empty_snapshot_options()).block_on()?.0);
        state.save()?;
        let rebuilt = proto::TreeState::decode(fs::read(&state_path)?.as_slice())?;
        assert_eq!(rebuilt.pending_lfs_checkout, saved.pending_lfs_checkout);
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        assert!(!state.snapshot(&empty_snapshot_options()).block_on()?.0);
    }
    Ok(())
}

#[test]
fn test_lfs_pending_state_tracks_working_files() -> TestResult {
    use jj_local_working_copy::protos::local_working_copy as proto;

    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"pending content".repeat(100);
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), &payload)?;
    let tree = workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    fs::remove_file(cache.object_path(&pointer))?;
    let pending_paths = || -> TestResult<Vec<String>> {
        let state = proto::TreeState::decode(
            fs::read(root.join(".kk/working_copy/tree_state"))?.as_slice(),
        )?;
        Ok(state
            .pending_lfs_checkout
            .unwrap()
            .files
            .into_iter()
            .map(|entry| entry.path)
            .collect())
    };
    assert!(pending_paths()?.is_empty());
    fs::write(root.join("literal.txt"), &encoded)?;
    fs::write(root.join("file.bin"), &encoded)?;
    workspace.snapshot()?;
    assert_eq!(pending_paths()?, vec!["file.bin"]);

    fs::write(root.join("file.bin"), b"user edit")?;
    workspace.snapshot()?;
    assert!(pending_paths()?.is_empty());
    fs::write(root.join("file.bin"), &encoded)?;
    workspace.snapshot()?;
    assert_eq!(pending_paths()?, vec!["file.bin"]);
    fs::remove_file(root.join("file.bin"))?;
    workspace.snapshot()?;
    assert!(pending_paths()?.is_empty());

    fs::write(root.join("file.bin"), &encoded)?;
    workspace.snapshot()?;
    assert_eq!(pending_paths()?, vec!["file.bin"]);
    cache.clean(&mut payload.as_slice()).block_on()?;
    workspace.snapshot()?;
    assert!(pending_paths()?.is_empty());
    assert_eq!(fs::read(root.join("file.bin"))?, payload);
    assert_eq!(fs::read(root.join("literal.txt"))?, encoded);
    Ok(())
}

#[test]
fn test_lfs_pending_state_preserves_external_edits_without_notifications() -> TestResult {
    for deleted in [false, true] {
        let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
        let root = workspace.workspace.workspace_root().to_owned();
        let payload = b"cached content".repeat(100);
        fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
        fs::write(root.join("file.bin"), &payload)?;
        let tree = workspace.snapshot()?;
        let encoded = read_blob(&tree, "file.bin");
        let pointer = Pointer::parse(&encoded).unwrap();
        let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
        fs::remove_file(cache.object_path(&pointer))?;
        fs::write(root.join("file.bin"), &encoded)?;
        assert_tree_eq!(tree, workspace.snapshot()?);
        cache.clean(&mut payload.as_slice()).block_on()?;
        if deleted {
            fs::remove_file(root.join("file.bin"))?;
        } else {
            fs::write(root.join("file.bin"), b"external edit")?;
        }
        let settings = TreeStateSettings {
            fsmonitor_settings: jj_lib::fsmonitor::FsmonitorSettings::Test {
                changed_files: Vec::new(),
            },
            ..TreeStateSettings::try_from_user_settings(workspace.repo.settings())?
        };
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        // Pruning the list must be saved even though no tree or file changed.
        assert!(state.snapshot(&empty_snapshot_options()).block_on()?.0);
        state.save()?;
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        assert!(!state.snapshot(&empty_snapshot_options()).block_on()?.0);
        if deleted {
            assert!(!root.join("file.bin").exists());
        } else {
            assert_eq!(fs::read(root.join("file.bin"))?, b"external edit");
        }
    }
    Ok(())
}

#[test]
fn test_lfs_pending_state_follows_sparse_reset_and_recover() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"cached content".repeat(100);
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), &payload)?;
    let tree = workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    fs::remove_file(cache.object_path(&pointer))?;
    fs::write(root.join("file.bin"), &encoded)?;
    assert_tree_eq!(tree, workspace.snapshot()?);
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        root.join(".kk/working_copy"),
        &settings,
    )?;
    state
        .set_sparse_patterns(vec![repo_path(".gitattributes").to_owned()])
        .block_on()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    let saved = jj_local_working_copy::protos::local_working_copy::TreeState::decode(
        fs::read(root.join(".kk/working_copy/tree_state"))?.as_slice(),
    )?;
    assert!(saved.pending_lfs_checkout.unwrap().files.is_empty());
    cache.clean(&mut payload.as_slice()).block_on()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert!(!root.join("file.bin").exists());
    state
        .set_sparse_patterns(vec![repo_path("").to_owned()])
        .block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, payload);

    for recover in [false, true] {
        fs::remove_file(cache.object_path(&pointer))?;
        fs::write(root.join("file.bin"), &encoded)?;
        state.snapshot(&empty_snapshot_options()).block_on()?;
        if recover {
            state.recover(&tree).block_on()?;
        } else {
            state.reset(&tree).block_on()?;
        }
        state.snapshot(&empty_snapshot_options()).block_on()?;
        state.save()?;
        cache.clean(&mut payload.as_slice()).block_on()?;
        let no_changes = TreeStateSettings {
            fsmonitor_settings: jj_lib::fsmonitor::FsmonitorSettings::Test {
                changed_files: Vec::new(),
            },
            ..settings.clone()
        };
        let mut reloaded = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &no_changes,
        )?;
        assert!(reloaded.snapshot(&empty_snapshot_options()).block_on()?.0);
        assert_eq!(fs::read(root.join("file.bin"))?, payload);
    }
    Ok(())
}

#[test]
fn test_lfs_pointer_merges_are_atomic_and_resolutions_are_cleaned() -> TestResult {
    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = test_workspace.repo.clone();
    let base = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 3\n",
        "a".repeat(64)
    );
    let left = base.replace(&"a".repeat(64), &"b".repeat(64));
    let right = base.replace("size 3", "size 4");
    assert!(
        files::try_merge(
            &Merge::from_removes_adds(
                vec![base.as_bytes()],
                vec![left.as_bytes(), right.as_bytes()]
            ),
            repo.store().merge_options()
        )
        .is_none()
    );
    let attributes = repo_path(".gitattributes");
    let path = repo_path("file.bin");
    let make_tree = |content: &str| {
        create_tree(
            &repo,
            &[(attributes, "*.bin filter=lfs -text\n"), (path, content)],
        )
    };
    let tree = MergedTree::merge(Merge::from_removes_adds(
        vec![(make_tree(&base), "base".into())],
        vec![
            (make_tree(&left), "left".into()),
            (make_tree(&right), "right".into()),
        ],
    ))
    .block_on()?;
    assert!(!tree.path_value(path).block_on()?.is_resolved());
    let listed = list_files(
        repo.store(),
        test_workspace.workspace.workspace_root(),
        &tree,
    )
    .block_on()?;
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|entry| entry.path.as_ref() == path && entry.conflicted && !entry.cached)
    );
    assert_eq!(listed[0].pointer, Pointer::parse(left.as_bytes()).unwrap());
    assert_eq!(listed[1].pointer, Pointer::parse(right.as_bytes()).unwrap());
    let commit = commit_with_tree(repo.store(), tree.clone());
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_tree_eq!(tree, test_workspace.snapshot()?);
    let payload = b"resolved\r\nreal contents\0".repeat(10000);
    fs::write(
        test_workspace
            .workspace
            .workspace_root()
            .join(".gitattributes"),
        "*.bin -filter\n",
    )?;
    let err = test_workspace.snapshot().unwrap_err();
    let jj_lib::working_copy::SnapshotError::Other { err, .. } = err else {
        panic!("expected an unresolved LFS transition error");
    };
    assert!(err.to_string().contains("Resolve the LFS conflict"));
    fs::write(
        test_workspace
            .workspace
            .workspace_root()
            .join(".gitattributes"),
        "*.bin filter=lfs -text\n",
    )?;
    fs::write(
        test_workspace.workspace.workspace_root().join("file.bin"),
        &payload,
    )?;
    let resolved = test_workspace.snapshot()?;
    let encoded = read_blob(&resolved, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(repo.store())?)?;
    assert_eq!(fs::read(cache.object_path(&pointer))?, payload);
    // Resolved payloads must never have been written as ordinary Git blobs.
    assert!(
        get_git_backend(repo.store())?
            .git_repo()
            .find_object(
                gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, &payload)
                    .map_err(std::io::Error::other)?
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn test_lfs_only_uses_case_sensitive_project_attributes() -> TestResult {
    use std::io::Write as _;

    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let backend = get_git_backend(workspace.repo.store())?;
    let info = backend.git_repo_path().join("info/attributes");
    fs::create_dir_all(&info)?; // Reading this as an attribute file would fail.
    let external = root.join("external-attributes");
    fs::write(&external, "*.bin filter=lfs\n")?;
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(backend.git_repo_path().join("config"))?;
    writeln!(
        config,
        "[core]\nignoreCase = true\nattributesFile = {}",
        external.display()
    )?;
    fs::write(root.join(".gitattributes"), "*.BIN filter=lfs\n")?;
    fs::write(root.join("upper.BIN"), "upper payload")?;
    fs::write(root.join("lower.bin"), "lower payload")?;
    let tree = workspace.snapshot()?;
    assert!(Pointer::parse(&read_blob(&tree, "upper.BIN")).is_some());
    assert_eq!(read_blob(&tree, "lower.bin"), b"lower payload");
    assert_tree_eq!(tree, workspace.snapshot()?);
    Ok(())
}

#[test]
fn test_write_time_lfs_presence_does_not_read_blobs_at_push() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let backend = get_git_backend(repo.store())?;
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
        "a".repeat(64)
    );
    for (contents, expected) in [("ordinary", false), (pointer.as_str(), true)] {
        let tree = create_tree(repo, &[(repo_path("file"), contents)]);
        let commit = commit_with_tree(repo.store(), tree);
        let oid = backend
            .git_repo()
            .write_blob(contents.as_bytes())?
            .detach()
            .to_string();
        fs::remove_file(
            backend
                .git_repo_path()
                .join("objects")
                .join(&oid[..2])
                .join(&oid[2..]),
        )?;
        assert_eq!(has_push_objects(repo.as_ref(), &commit)?, expected);
    }
    Ok(())
}
