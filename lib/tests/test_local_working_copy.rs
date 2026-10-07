// Copyright 2020 The Jujutsu Authors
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

use std::assert_matches;
use std::convert::Infallible;
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use bstr::BString;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;
use gix::odb::pack::FindExt as _;
use indoc::indoc;
use itertools::Itertools as _;
use jj_core::backend::CopyId;
use jj_core::backend::TreeValue;
use jj_core::conflict_labels::ConflictLabels;
use jj_core::conflicts::ConflictMaterializeOptions;
use jj_core::files::FileMergeHunkLevel;
use jj_core::files::MergeOptions;
use jj_core::matchers::FilesMatcher;
use jj_core::merge::Merge;
use jj_core::merge::SameChange;
use jj_core::merged_tree::MergedTree;
use jj_core::merged_tree_builder::MergedTreeBuilder;
use jj_core::object_id::ObjectId as _;
use jj_core::op_store::OperationId;
use jj_core::ref_name::WorkspaceName;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_git_backend::secret_backend::SecretBackend;
use jj_config::config::ConfigLayer;
use jj_config::config::ConfigSource;
use jj_lib::git::get_git_backend;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::merge_commit_trees;
use jj_config::settings::UserSettings;
use jj_local_util::file_util;
use jj_local_util::file_util::check_symlink_support;
use jj_local_util::file_util::symlink_dir;
use jj_local_util::file_util::symlink_file;
use jj_local_working_copy::fsmonitor::FsmonitorSettings;
use jj_local_working_copy::local_working_copy::LocalWorkingCopy;
use jj_local_working_copy::local_working_copy::LockedLocalWorkingCopy;
use jj_local_working_copy::local_working_copy::TreeState;
use jj_local_working_copy::local_working_copy::TreeStateSettings;
use jj_local_working_copy::protos::local_working_copy as working_copy_proto;
use jj_working_copy::gitignore::GitIgnoreFile;
use jj_working_copy::working_copy::CheckoutError;
use jj_working_copy::working_copy::CheckoutStats;
use jj_working_copy::working_copy::SnapshotOptions;
use jj_working_copy::working_copy::UntrackedReason;
use jj_working_copy::working_copy::WorkingCopy as _;
use pollster::FutureExt as _;
use prost::Message as _;
use test_case::test_case;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::assert_tree_eq;
use testutils::commit_with_tree;
use testutils::create_tree;
use testutils::create_tree_with;
use testutils::empty_snapshot_options;
use testutils::repo_path;
use testutils::repo_path_buf;
use testutils::repo_path_component;
use testutils::write_random_commit;

fn check_icase_fs(dir: &Path) -> bool {
    let test_file = tempfile::Builder::new()
        .prefix("icase-")
        .tempfile_in(dir)
        .unwrap();
    let orig_name = test_file.path().file_name().unwrap().to_str().unwrap();
    let upper_name = orig_name.to_ascii_uppercase();
    assert_ne!(orig_name, upper_name);
    dir.join(upper_name).try_exists().unwrap()
}

/// Returns true if the directory appears to ignore some unicode zero-width
/// characters, as in HFS+.
fn check_hfs_plus(dir: &Path) -> bool {
    let test_file = tempfile::Builder::new()
        .prefix("hfs-plus-\u{200c}-")
        .tempfile_in(dir)
        .unwrap();
    let orig_name = test_file.path().file_name().unwrap().to_str().unwrap();
    let stripped_name = orig_name.replace('\u{200c}', "");
    assert_ne!(orig_name, stripped_name);
    dir.join(stripped_name).try_exists().unwrap()
}

/// Returns true if the directory appears to support Windows short file names.
fn check_vfat(dir: &Path) -> bool {
    let _test_file = tempfile::Builder::new()
        .prefix("vfattest-")
        .tempfile_in(dir)
        .unwrap();
    let short_name = "VFATTE~1";
    dir.join(short_name).try_exists().unwrap()
}

fn to_owned_path_vec(paths: &[&RepoPath]) -> Vec<RepoPathBuf> {
    paths.iter().map(|&path| path.to_owned()).collect()
}

#[test_case("none", false)]
#[test_case("none", true)]
#[test_case("empty", false)]
#[test_case("empty", true)]
#[test_case("nested", false)]
#[test_case("nested", true)]
fn test_gitlink_updates_preserve_ordinary_snapshot_paths(mode: &str, edit: bool) -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let root = workspace.workspace.workspace_root().to_owned();
    let state_path = workspace.env.root().join("gitlink-state");
    std::fs::create_dir(&state_path)?;
    let settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    let mut tx = repo.start_transaction();
    let before = write_random_commit(tx.repo_mut()).id().clone();
    let after = write_random_commit(tx.repo_mut()).id().clone();
    let ordinary = repo_path("ordinary.txt");
    let module = repo_path_buf("module");
    let base = create_tree(repo, &[(ordinary, "unchanged\n")]);
    let mut builder = MergedTreeBuilder::new(base);
    builder.set_or_remove(module.clone(), Some(TreeValue::GitSubmodule(before)));
    let tree = builder.write_tree().block_on()?;
    let mut state = TreeState::init(
        repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    state.check_out(&tree).block_on()?;
    std::fs::create_dir(root.join("assets"))?;
    std::fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    std::fs::write(
        root.join("assets/payload.bin"),
        "already materialized parent payload\n",
    )?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    let manifest = std::fs::read(root.join(".kklfs")).ok();
    let payload_value = state
        .current_tree()
        .path_value(repo_path("assets/payload.bin"))
        .block_on()?;
    let Some(TreeValue::File { id, .. }) = payload_value.as_normal() else {
        panic!("parent LFS file lost");
    };
    assert!(
        jj_lib::lfs::Pointer::parse(&testutils::read_file(
            repo.store(),
            repo_path("assets/payload.bin"),
            id
        ))
        .is_some()
    );
    let cache_store = jj_core::derived_data::DerivedDataStore::new_lfs(
        workspace.workspace.repo_path().to_owned(),
    );
    let cache = cache_store.lfs_cache().unwrap().clone();
    let scope = state_path.as_os_str().as_encoded_bytes().to_vec();
    let (index, valid) = jj_core::lfs_directory::DirectoryIndex::load(
        cache.clone(),
        scope.clone(),
        state
            .current_tree()
            .tree_ids()
            .as_resolved()
            .unwrap()
            .as_bytes(),
    )?;
    assert!(
        valid,
        "initial snapshot must publish its directory identity"
    );
    let stable_root = index.root;
    let stable_assets = index.entry(index.root, "assets")?;
    assert!(
        stable_assets.is_some(),
        "materialized LFS subtree must be indexed"
    );
    let ordinary_state = state.file_states().get(ordinary).unwrap();
    let mut observed_settings = settings;
    if mode != "none" {
        let mut paths = Vec::new();
        if mode == "nested" {
            paths.push(PathBuf::from("module/file"));
        }
        if edit {
            paths.push(PathBuf::from("ordinary.txt"));
        }
        observed_settings.fsmonitor_settings = FsmonitorSettings::Test {
            changed_files: paths,
        };
    }
    let mut state = TreeState::load(
        repo.store().clone(),
        root.clone(),
        state_path,
        &observed_settings,
    )?;
    std::fs::create_dir_all(root.join("module"))?;
    std::fs::write(root.join("module/file"), "belongs to child\n")?;
    if edit {
        std::fs::write(root.join("ordinary.txt"), "ordinary edit\n")?;
    }
    let updates = [(module.clone(), after.clone())];
    let options = SnapshotOptions {
        submodule_updates: &updates,
        ..empty_snapshot_options()
    };
    assert!(state.snapshot(&options).block_on()?.0);
    let (index, valid) = jj_core::lfs_directory::DirectoryIndex::load(
        cache,
        scope,
        state
            .current_tree()
            .tree_ids()
            .as_resolved()
            .unwrap()
            .as_bytes(),
    )?;
    assert!(valid, "new tree must update the existing directory mapping");
    assert_eq!(
        index.root, stable_root,
        "Git OID changes must not replace the stable directory identity"
    );
    assert_eq!(index.entry(index.root, "assets")?, stable_assets);
    assert_eq!(
        std::fs::read(root.join("assets/payload.bin"))?,
        b"already materialized parent payload\n"
    );
    assert_eq!(std::fs::read(root.join(".kklfs")).ok(), manifest);
    assert_eq!(
        state
            .current_tree()
            .path_value(&module)
            .block_on()?
            .as_normal(),
        Some(&TreeValue::GitSubmodule(after))
    );
    assert!(state.file_states().get(repo_path("module/file")).is_none());
    if edit {
        let value = state.current_tree().path_value(ordinary).block_on()?;
        let Some(TreeValue::File { id, .. }) = value.as_normal() else {
            panic!("ordinary file lost");
        };
        assert_eq!(
            testutils::read_file(repo.store(), ordinary, id),
            b"ordinary edit\n"
        );
    } else {
        assert_eq!(state.file_states().get(ordinary).unwrap(), ordinary_state);
    }
    Ok(())
}

#[test]
fn test_sparse_observation_reloads_full_state_under_mutation_lock() -> TestResult {
    let mut workspace = TestWorkspace::init();
    let repo = workspace.repo.clone();
    let root = workspace.workspace.workspace_root().to_owned();
    let current: &LocalWorkingCopy = workspace.workspace.working_copy().downcast_ref().unwrap();
    let observer = LocalWorkingCopy::load(
        repo.store().clone(),
        root,
        current.state_path().to_owned(),
        repo.settings(),
    )?;
    assert_eq!(observer.sparse_patterns()?, [RepoPathBuf::root()]);
    let patterns = vec![repo_path_buf("selected")];
    let mut locked = workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked
        .locked_wc()
        .set_sparse_patterns(patterns.clone())
        .block_on()?;
    locked.finish(repo.op_id().clone()).block_on()?;
    assert_eq!(observer.sparse_patterns()?, [RepoPathBuf::root()]);
    let locked = observer.start_mutation().block_on()?;
    assert_eq!(locked.sparse_patterns()?, patterns);
    Ok(())
}

#[test_case(1; "owned states")]
#[test_case(4128; "cached states")]
fn test_save_failure_preserves_file_states_for_retry(file_count: usize) -> TestResult {
    let mut workspace = TestWorkspace::init();
    let root = workspace.workspace.workspace_root().to_owned();
    for index in 0..file_count {
        std::fs::write(root.join(format!("file-{index:05}")), "contents")?;
    }
    workspace.snapshot()?;
    let wc: &LocalWorkingCopy = workspace.workspace.working_copy().downcast_ref().unwrap();
    let state_path = wc.state_path().to_owned();
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    let before = state
        .file_states()
        .iter()
        .map(|(path, state)| (path.to_owned(), state))
        .collect_vec();
    let source = state_path.join("tree_state");
    std::fs::remove_file(&source)?;
    std::fs::create_dir(&source)?;
    assert!(state.save().is_err());
    assert_eq!(
        state
            .file_states()
            .iter()
            .map(|(path, state)| (path.to_owned(), state))
            .collect_vec(),
        before
    );

    std::fs::remove_dir(&source)?;
    state.save()?;
    let reloaded = TreeState::load(workspace.repo.store().clone(), root, state_path, &settings)?;
    assert_eq!(
        reloaded
            .file_states()
            .iter()
            .map(|(path, state)| (path.to_owned(), state))
            .collect_vec(),
        before
    );
    Ok(())
}

#[test]
fn test_root() -> TestResult {
    // Test that the working copy is clean and empty after init.
    let mut test_workspace = TestWorkspace::init();

    let wc = test_workspace.workspace.working_copy();
    assert_eq!(wc.sparse_patterns()?, vec![RepoPathBuf::root()]);
    let new_tree = test_workspace.snapshot()?;
    let repo = &test_workspace.repo;
    let wc_commit_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap();
    let wc_commit = repo.store().get_commit(wc_commit_id)?;
    assert_tree_eq!(new_tree, wc_commit.tree());
    assert_tree_eq!(new_tree, repo.store().empty_merged_tree());
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_managed_working_copy_publishes_only_with_owner() -> TestResult {
    use jj_local_util::metadata::MetadataStore;
    use jj_local_util::metadata::ROOT;

    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let root = workspace.workspace.workspace_root().to_owned();
    let cache = workspace.env.root().join("owner-working-copy-cache");
    std::fs::create_dir(&cache)?;
    let file = tempfile::NamedTempFile::new_in(workspace.env.root())?;
    let metadata = MetadataStore::initialize(file.path())?;
    let owner = metadata.session()?;
    let scope = owner.scope(ROOT, [1; 16]);
    owner.begin()?;
    let wc = LocalWorkingCopy::init_managed(
        repo.store().clone(),
        root.clone(),
        cache.clone(),
        repo.op_id().clone(),
        WorkspaceName::DEFAULT.to_owned(),
        repo.settings(),
        scope.clone(),
    )?;
    owner.commit()?;
    assert!(!cache.join("checkout").exists());
    assert!(!cache.join("tree_state").exists());
    std::fs::write(root.join("file"), "managed content")?;
    for index in 0..1100 {
        std::fs::write(root.join(format!("cached-{index:04}")), "content")?;
    }
    owner.begin()?;
    let mut locked = wc.start_mutation().block_on()?;
    let (pending_tree, _) = locked.snapshot(&empty_snapshot_options()).block_on()?;
    let provisional = locked.finish(repo.op_id().clone()).block_on()?;
    let aborted_token = scope.record("file-cache-token", b"")?;
    assert!(cache.join("tree_state.cache").is_file());
    assert!(
        metadata
            .snapshot()?
            .record(ROOT, [1; 16], "file-states", b"file")?
            .is_none()
    );
    owner.abort();
    drop(provisional);
    let restored = LocalWorkingCopy::load_managed(
        repo.store().clone(),
        root.clone(),
        cache.clone(),
        repo.settings(),
        scope.clone(),
    )?;
    assert_ne!(restored.tree()?.tree_ids(), pending_tree.tree_ids());
    owner.begin()?;
    let mut locked = restored.start_mutation().block_on()?;
    let (retry_tree, _) = locked.snapshot(&empty_snapshot_options()).block_on()?;
    locked.finish(repo.op_id().clone()).block_on()?;
    owner.commit()?;
    assert_ne!(scope.record("file-cache-token", b"")?, aborted_token);
    let committed = LocalWorkingCopy::load_managed(
        repo.store().clone(),
        root,
        cache.clone(),
        repo.settings(),
        scope,
    )?;
    assert_tree_eq!(committed.tree()?.clone(), retry_tree);
    assert!(!cache.join("checkout").exists());
    assert!(!cache.join("tree_state").exists());
    Ok(())
}

#[test]
fn test_cancelled_directory_scan_can_be_retried() -> TestResult {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use jj_lib::working_copy::SnapshotError;

    let test = TestWorkspace::init();
    let wc = test.workspace.working_copy();
    let old = wc.tree()?;
    for index in 0..32 {
        std::fs::write(
            test.workspace
                .workspace_root()
                .join(format!("file-{index}")),
            "contents",
        )?;
    }
    let checks = AtomicUsize::new(0);
    let cancelled = || checks.fetch_add(1, Ordering::Relaxed) >= 5;
    let mut locked = wc.start_mutation().block_on()?;
    let options = SnapshotOptions {
        cancelled: Some(&cancelled),
        ..empty_snapshot_options()
    };
    assert!(matches!(
        locked.snapshot(&options).block_on(),
        Err(SnapshotError::Cancelled)
    ));
    drop(locked);
    assert_eq!(wc.tree()?.tree_ids(), old.tree_ids());
    let mut retry = wc.start_mutation().block_on()?;
    let (tree, _) = retry.snapshot(&empty_snapshot_options()).block_on()?;
    assert_ne!(tree.tree_ids(), old.tree_ids());
    Ok(())
}

#[test]
fn test_managed_working_copy_owner_bootstrap_and_snapshot_publication() -> TestResult {
    use jj_lib::default_backend_factories::default_backend_factories;
    use jj_lib::default_backend_factories::default_working_copy_factories;
    use jj_lib::metadata::ROOT;
    use jj_lib::workspace::DefaultWorkspaceLoaderFactory;
    use jj_lib::workspace::Workspace;
    use jj_lib::workspace::WorkspaceLoaderFactory as _;

    let template = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = template.env.root().join("managed-owner");
    std::fs::create_dir(&root)?;
    let factories = default_backend_factories();
    let (workspace, repo) = Workspace::init_owned_internal_git(
        template.repo.settings(),
        &root,
        WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &factories,
    )
    .block_on()?;
    let owner = repo.loader().owner_metadata().unwrap();
    assert!(Arc::ptr_eq(
        owner,
        &factories.owner_session(workspace.repo_path())?
    ));
    let scope = owner.scope(ROOT, ROOT);
    let database = scope.database_path()?;
    let metadata = jj_lib::metadata::MetadataStore::load(&database, false)?;
    assert_eq!(metadata.snapshot()?.generation(), 1);
    std::fs::write(root.join("file"), "owner contents")?;
    let mut locked = workspace.working_copy().start_mutation().block_on()?;
    let (tree, _) = locked.snapshot(&empty_snapshot_options()).block_on()?;
    let old = repo.store().get_commit(
        repo.view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap(),
    )?;
    let mut transaction = repo.start_transaction();
    let commit = transaction
        .repo_mut()
        .rewrite_commit(&old).block_on()
        .set_tree(tree.clone())
        .write()
        .block_on()?;
    transaction
        .repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())?;
    transaction.repo_mut().rebase_descendants().block_on()?;
    let updated = transaction.commit("snapshot owner").block_on()?;
    locked.finish(updated.op_id().clone()).block_on()?;
    let workspace_id = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
        workspace.repo_path().to_owned(),
        scope,
    )
    .workspace_id(WorkspaceName::DEFAULT)?
    .unwrap();
    assert!(
        metadata
            .snapshot()?
            .record(ROOT, workspace_id, "file-states", b"file")?
            .is_none()
    );
    assert_eq!(metadata.snapshot()?.generation(), 1);
    factories.finish_owner_metadata(true)?;
    assert_eq!(metadata.snapshot()?.generation(), 2);

    let fresh_factories = default_backend_factories();
    let loaded = DefaultWorkspaceLoaderFactory.create(&root)?.load(
        template.repo.settings(),
        &fresh_factories,
        &default_working_copy_factories(),
    )?;
    assert_eq!(loaded.working_copy().operation_id(), updated.op_id());
    assert_tree_eq!(loaded.working_copy().tree()?.clone(), tree);
    for relative in [
        "working_copy/checkout",
        "working_copy/tree_state",
        "repo/store/extra",
    ] {
        assert!(!root.join(".kk").join(relative).exists());
    }
    Ok(())
}

#[test_case::test_case(false, false; "loaded")]
#[test_case::test_case(true, false; "cached")]
#[test_case::test_case(false, true; "loaded under cached ancestor")]
#[test_case::test_case(true, true; "cached under cached ancestor")]
fn test_managed_module_update_recovers_without_replaying_files(
    cached_update: bool,
    cached_ancestor: bool,
) -> TestResult {
    use jj_lib::backend::ChangeId;
    use jj_lib::metadata::MetadataStore;
    use jj_lib::metadata::ROOT;
    use jj_lib::submodule::managed::ManagedModules;
    use jj_lib::submodule::managed_update::ManagedModuleUpdate;
    use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

    let fixture = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = fixture.env.root().join("owner");
    std::fs::create_dir(&root)?;
    std::fs::File::create(root.join("metadata.db"))?;
    let database = MetadataStore::initialize(&root.join("metadata.db"))?;
    let owner = Arc::new(database.session()?);
    owner.begin()?;
    let registry = ManagedModules::new(root.clone(), [1; 16], owner.clone());
    let settings = TreeStateSettings::try_from_user_settings(fixture.repo.settings())?;
    let (ancestor, directory) = if cached_ancestor {
        let ancestor = registry.register(ROOT, "outer", "outer-source")?.id;
        registry.place(ROOT, repo_path("outer"), ancestor)?;
        let store =
            registry.initialize_store(ancestor, fixture.repo.settings(), gix::hash::Kind::Sha1)?;
        let directory = root.join("outer");
        let derived = root
            .join(".kk/managed-cache")
            .join(jj_lib::hex_util::encode_hex(&ancestor));
        std::fs::create_dir(&directory)?;
        std::fs::create_dir_all(&derived)?;
        let (module, _) = ManagedModuleWorkingCopy::initialize(
            store.clone(),
            directory.clone(),
            derived,
            &settings,
            registry.scope(ancestor),
            store.root_commit_id(),
        )
        .block_on()?;
        drop(module);
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(ancestor), false)?;
        let cached = root
            .join(".kk/managed-cache/unloaded")
            .join(jj_lib::hex_util::encode_hex(&ancestor));
        std::fs::create_dir_all(cached.parent().unwrap())?;
        std::fs::rename(directory, &cached)?;
        (ancestor, cached)
    } else {
        (ROOT, root.clone())
    };
    let id = registry.register(ancestor, "child", "source")?.id;
    registry.place(ancestor, repo_path("child"), id)?;
    let store = registry.initialize_store(id, fixture.repo.settings(), gix::hash::Kind::Sha1)?;
    let original_disk = directory.join("child");
    let mut disk = original_disk.clone();
    let cache = root
        .join(".kk/managed-cache")
        .join(jj_lib::hex_util::encode_hex(&id));
    std::fs::create_dir(&disk)?;
    std::fs::create_dir_all(&cache)?;
    let (mut module, _) = ManagedModuleWorkingCopy::initialize(
        store.clone(),
        disk.clone(),
        cache,
        &settings,
        registry.scope(id),
        store.root_commit_id(),
    )
    .block_on()?;
    std::fs::write(disk.join("file"), "initial contents")?;
    std::fs::write(disk.join("untouched"), "stable contents")?;
    let unchanged_identity =
        file_util::FileIdentity::from_symlink_path(disk.join("untouched"))?.persistent_id()?;
    let (first, _) = module
        .snapshot(
            &ChangeId::new(vec![1; store.change_id_length()]),
            fixture.repo.settings(),
            &empty_snapshot_options(),
        )
        .block_on()?;
    owner.commit()?;
    drop(module);
    let cached_relative =
        PathBuf::from(".kk/managed-cache/unloaded").join(jj_lib::hex_util::encode_hex(&id));
    let cached = root.join(&cached_relative);
    std::fs::create_dir_all(cached.parent().unwrap())?;
    if cached_update {
        owner.begin()?;
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), false)?;
        owner.commit()?;
        std::fs::rename(&disk, &cached)?;
        disk = cached.clone();
    }
    owner.begin()?;
    let mut builder = testutils::TestTreeBuilder::new(store.clone());
    builder.file(repo_path("file"), "target contents");
    builder.file(repo_path("untouched"), "stable contents");
    let mut target = first.store_commit().as_ref().clone();
    target.root_tree = builder.write_merged_tree().into_tree_ids_and_labels().0;
    target.parents = vec![first.id().clone()];
    let target = store.write_commit(target, None).block_on()?;
    ManagedModuleWorkingCopy::prepare_pin(&registry.scope(id), target.id())?;
    let before = database.snapshot()?.generation();
    let mut update = ManagedModuleUpdate::lock(&root, root.clone(), [1; 16], owner.clone())?;
    update
        .prepare(&[(id, target.id().clone())], fixture.repo.settings())
        .block_on()?;
    assert_eq!(database.snapshot()?.generation(), before);
    update.apply(fixture.repo.settings()).block_on()?;
    assert_eq!(
        std::fs::read_to_string(disk.join("file"))?,
        "target contents"
    );
    assert_eq!(
        file_util::FileIdentity::from_symlink_path(disk.join("untouched"))?.persistent_id()?,
        unchanged_identity
    );
    assert_eq!(update.publish()?, before + 1);
    assert_eq!(
        ManagedModuleWorkingCopy::checkout_state(&registry.scope(id))?,
        Some((target.id().clone(), !cached_update))
    );

    owner.begin()?;
    ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), false)?;
    owner.commit()?;
    if !cached_update {
        std::fs::rename(&disk, &cached)?;
    }
    disk = original_disk.clone();
    owner.begin()?;
    ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), true)?;
    let before_restore = database.snapshot()?.generation();
    let mut restore = ManagedModuleUpdate::lock(&root, root.clone(), [1; 16], owner.clone())?;
    restore.stage_moves(&[(
        cached_relative,
        original_disk.strip_prefix(&root)?.to_owned(),
    )])?;
    restore
        .prepare(&[(id, first.id().clone())], fixture.repo.settings())
        .block_on()?;
    restore.apply(fixture.repo.settings()).block_on()?;
    assert_eq!(
        std::fs::read_to_string(disk.join("file"))?,
        "initial contents"
    );
    assert_eq!(
        file_util::FileIdentity::from_symlink_path(disk.join("untouched"))?.persistent_id()?,
        unchanged_identity
    );
    assert_eq!(database.snapshot()?.generation(), before_restore);
    assert_eq!(restore.publish()?, before_restore + 1);
    if cached_update {
        owner.begin()?;
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), false)?;
        owner.commit()?;
        std::fs::rename(&disk, &cached)?;
        disk = cached;
    }
    let before_recovery = database.snapshot()?.generation();
    owner.begin()?;
    owner.scope(ROOT, [1; 16]).set_record(
        "test-owner-checkout",
        b"",
        Some(b"intended root operation".to_vec()),
    )?;
    let mut interrupted = ManagedModuleUpdate::lock(&root, root.clone(), [1; 16], owner.clone())?;
    interrupted
        .prepare(&[(id, target.id().clone())], fixture.repo.settings())
        .block_on()?;
    std::fs::write(disk.join("file"), "user edit after interrupted update")?;
    owner.abort();
    drop(interrupted);
    let resumed_owner = Arc::new(database.session()?);
    let mut resumed =
        ManagedModuleUpdate::lock(&root, root.clone(), [1; 16], resumed_owner.clone())?;
    assert!(resumed.resume()?);
    resumed.recover(fixture.repo.settings()).block_on()?;
    assert_eq!(
        std::fs::read_to_string(disk.join("file"))?,
        "user edit after interrupted update"
    );
    assert_eq!(database.snapshot()?.generation(), before_recovery);
    assert_eq!(resumed.publish()?, before_recovery + 1);
    let registry = ManagedModules::new(root.clone(), [1; 16], resumed_owner.clone());
    assert_eq!(
        ManagedModuleWorkingCopy::checkout_state(&registry.scope(id))?,
        Some((target.id().clone(), !cached_update))
    );
    assert_eq!(
        database
            .snapshot()?
            .record(ROOT, [1; 16], "test-owner-checkout", b"")?,
        Some(b"intended root operation".to_vec())
    );
    assert!(resumed_owner.pending_preparation()?.is_none());

    resumed_owner.begin()?;
    let mut interrupted =
        ManagedModuleUpdate::lock(&root, root.clone(), [1; 16], resumed_owner.clone())?;
    interrupted
        .prepare(&[(id, first.id().clone())], fixture.repo.settings())
        .block_on()?;
    std::fs::rename(&disk, root.join("saved-child"))?;
    std::fs::create_dir(&disk)?;
    std::fs::write(disk.join("local"), "replacement directory contents")?;
    resumed_owner.abort();
    drop(interrupted);
    let final_owner = Arc::new(database.session()?);
    let mut resumed = ManagedModuleUpdate::lock(&root, root.clone(), [1; 16], final_owner.clone())?;
    assert!(resumed.resume()?);
    assert!(resumed.recover(fixture.repo.settings()).block_on().is_err());
    assert!(resumed.publish().is_err());
    assert_eq!(
        std::fs::read_to_string(disk.join("local"))?,
        "replacement directory contents"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("saved-child/file"))?,
        "user edit after interrupted update"
    );
    assert_eq!(database.snapshot()?.generation(), before_recovery + 1);
    assert!(final_owner.pending_preparation()?.is_some());
    Ok(())
}

#[test_case::test_case(true, false; "legacy loaded")]
#[test_case::test_case(false, false; "legacy cached")]
#[test_case::test_case(true, true; "managed loaded")]
#[test_case::test_case(false, true; "managed cached")]
fn test_managed_module_import_preserves_dirty_files(loaded: bool, managed: bool) -> TestResult {
    use jj_lib::backend::ChangeId;
    use jj_lib::submodule::managed::ManagedModules;
    use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;
    use jj_local_util::metadata::MetadataStore;
    use jj_local_util::metadata::ROOT;

    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let settings = workspace.repo.settings();
    let root = workspace.env.root().join("imported-module");
    let legacy = workspace.env.root().join("legacy-tree-state");
    let cache = workspace.env.root().join("imported-tree-cache");
    for path in [&root, &legacy, &cache] {
        std::fs::create_dir(path)?;
    }
    let file = tempfile::NamedTempFile::new_in(workspace.env.root())?;
    let metadata = MetadataStore::initialize(file.path())?;
    let owner = Arc::new(metadata.session()?);
    let modules = ManagedModules::new(workspace.env.root().to_owned(), [1; 16], owner.clone());
    owner.begin()?;
    let identity = modules.register(ROOT, "module", "source")?.id;
    let scope = modules.scope(identity);
    let store = modules.initialize_store(identity, settings, gix::hash::Kind::Sha1)?;
    let tree_settings = TreeStateSettings::try_from_user_settings(settings)?;
    let source_scope = owner.scope(ROOT, [2; 16]);
    let mut tree = if managed {
        TreeState::init_managed(
            store.clone(),
            root.clone(),
            legacy.clone(),
            &tree_settings,
            source_scope.clone(),
        )?
    } else {
        TreeState::init(store.clone(), root.clone(), legacy.clone(), &tree_settings)?
    };
    std::fs::write(root.join("file"), "recorded content")?;
    tree.snapshot(&empty_snapshot_options()).block_on()?;
    let root_commit = store.get_commit(store.root_commit_id())?;
    let mut data = root_commit.store_commit().as_ref().clone();
    data.parents = vec![root_commit.id().clone()];
    data.change_id = ChangeId::new(vec![2; store.change_id_length()]);
    data.root_tree = tree.current_tree().clone().into_tree_ids_and_labels().0;
    let original = store.write_commit(data, None).block_on()?;
    tree.save()?;
    drop(tree);
    owner.commit()?;
    let source = if managed {
        owner.begin()?;
        source_scope.set_record("future-workspace-state", b"opaque", Some(vec![0, 255]))?;
        owner.commit()?;
        None
    } else {
        Some(std::fs::read(legacy.join("tree_state"))?)
    };
    let source_records: Vec<_> = metadata
        .snapshot()?
        .export()?
        .records
        .into_iter()
        .filter(|record| record.module == ROOT && record.workspace == [2; 16])
        .collect();
    std::fs::write(root.join("file"), "unrecorded dirty content")?;
    let change = ChangeId::new(vec![3; store.change_id_length()]);

    for publish in [false, true] {
        owner.begin()?;
        if managed {
            assert!(
                ManagedModuleWorkingCopy::stage_managed(
                    &store,
                    &scope,
                    original.id(),
                    Some(&change),
                    loaded,
                )
                .block_on()
                .is_err()
            );
            assert!(scope.record("module-checkout", b"")?.is_none());
        }
        if managed {
            for record in &source_records {
                scope.set_record(&record.kind, &record.key, Some(record.value.clone()))?;
            }
        }
        for _ in 0..2 {
            if managed {
                ManagedModuleWorkingCopy::stage_managed(
                    &store,
                    &scope,
                    original.id(),
                    Some(&change),
                    loaded,
                )
                .block_on()?;
            } else {
                ManagedModuleWorkingCopy::stage_legacy(
                    &store,
                    &legacy,
                    &scope,
                    original.id(),
                    Some(&change),
                    loaded,
                )
                .block_on()?;
            }
        }
        if managed {
            let checkout = scope.record("module-checkout", b"")?;
            assert!(
                ManagedModuleWorkingCopy::stage_managed(
                    &store,
                    &scope,
                    original.id(),
                    Some(&change),
                    !loaded,
                )
                .block_on()
                .is_err()
            );
            assert_eq!(scope.record("module-checkout", b"")?, checkout);
        }
        assert!(
            metadata
                .snapshot()?
                .record(identity, [1; 16], "module-checkout", b"")?
                .is_none()
        );
        if let Some(source) = &source {
            assert_eq!(&std::fs::read(legacy.join("tree_state"))?, source);
        } else {
            let unchanged: Vec<_> = metadata
                .snapshot()?
                .export()?
                .records
                .into_iter()
                .filter(|record| record.module == ROOT && record.workspace == [2; 16])
                .collect();
            assert_eq!(unchanged, source_records);
            assert_eq!(
                scope.record("future-workspace-state", b"opaque")?,
                Some(vec![0, 255])
            );
        }
        assert_eq!(
            std::fs::read_to_string(root.join("file"))?,
            "unrecorded dirty content"
        );
        if publish {
            owner.commit()?;
        } else {
            owner.abort();
            assert!(scope.record("module-checkout", b"")?.is_none());
        }
    }
    assert_eq!(
        ManagedModuleWorkingCopy::loaded_commit(&scope)?,
        loaded.then(|| original.id().clone())
    );
    let mut imported = ManagedModuleWorkingCopy::load(
        store.clone(),
        root.clone(),
        cache,
        &tree_settings,
        scope.clone(),
    )?;
    assert_eq!(imported.commit_id(), *original.id());
    owner.begin()?;
    if loaded {
        let (updated, _) = imported
            .snapshot(&change, settings, &empty_snapshot_options())
            .block_on()?;
        assert_ne!(updated.id(), original.id());
        assert_eq!(updated.change_id(), original.change_id());
        assert_eq!(updated.parent_ids(), original.parent_ids());
    } else {
        assert!(
            imported
                .snapshot(&change, settings, &empty_snapshot_options())
                .block_on()
                .is_err()
        );
    }
    owner.abort();
    assert!(!root.join(".kk").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("file"))?,
        "unrecorded dirty content"
    );
    Ok(())
}

#[test]
fn test_managed_module_snapshot_has_no_independent_repository() -> TestResult {
    use jj_lib::backend::ChangeId;
    use jj_lib::submodule::managed::ManagedModules;
    use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;
    use jj_local_util::metadata::MetadataStore;
    use jj_local_util::metadata::ROOT;

    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let root = workspace.env.root().join("managed-module");
    let cache = workspace.env.root().join("module-cache");
    for path in [&root, &cache] {
        std::fs::create_dir(path)?;
    }
    let file = tempfile::NamedTempFile::new_in(workspace.env.root())?;
    let metadata = MetadataStore::initialize(file.path())?;
    let owner = Arc::new(metadata.session()?);
    let modules = ManagedModules::new(workspace.env.root().to_owned(), [1; 16], owner.clone());
    owner.begin()?;
    let identity = modules.register(ROOT, "module", "source")?.id;
    let scope = modules.scope(identity);
    let git_store = modules.git_store_path(identity)?;
    let store = modules.initialize_store(identity, repo.settings(), gix::hash::Kind::Sha1)?;
    let initial = store.root_commit_id().clone();
    let settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    let (mut module, _) = ManagedModuleWorkingCopy::initialize(
        store.clone(),
        root.clone(),
        cache.clone(),
        &settings,
        scope.clone(),
        &initial,
    )
    .block_on()?;
    owner.commit()?;
    let first_change = ChangeId::new(vec![1; store.change_id_length()]);
    let second_change = ChangeId::new(vec![2; store.change_id_length()]);
    std::fs::write(root.join("file"), "first edit")?;
    owner.begin()?;
    let (first, _) = module
        .snapshot(&first_change, repo.settings(), &empty_snapshot_options())
        .block_on()?;
    assert_eq!(first.parent_ids(), &[initial.clone()]);
    assert!(
        metadata
            .snapshot()?
            .record(identity, [1; 16], "file-states", b"file")?
            .is_none()
    );
    owner.commit()?;
    std::fs::write(root.join("file"), "second edit in same owner change")?;
    owner.begin()?;
    let (rewritten, _) = module
        .snapshot(&first_change, repo.settings(), &empty_snapshot_options())
        .block_on()?;
    assert_ne!(rewritten.id(), first.id());
    assert_eq!(rewritten.change_id(), first.change_id());
    assert_eq!(rewritten.parent_ids(), first.parent_ids());
    owner.commit()?;

    owner.begin()?;
    ManagedModuleWorkingCopy::prepare_pin(&scope, first.id())?;
    module.check_out(first.id()).block_on()?;
    owner.commit()?;
    assert_eq!(std::fs::read_to_string(root.join("file"))?, "first edit");
    std::fs::write(root.join("file"), "edit after historical checkout")?;
    owner.begin()?;
    let (rewritten, _) = module
        .snapshot(&first_change, repo.settings(), &empty_snapshot_options())
        .block_on()?;
    assert_eq!(rewritten.change_id(), first.change_id());
    assert_eq!(rewritten.parent_ids(), first.parent_ids());
    owner.commit()?;

    owner.begin()?;
    let (unchanged, _) = module
        .snapshot(&second_change, repo.settings(), &empty_snapshot_options())
        .block_on()?;
    assert_eq!(unchanged.id(), rewritten.id());
    owner.commit()?;
    std::fs::write(root.join("file"), "edit after owner new")?;
    owner.begin()?;
    let (next, _) = module
        .snapshot(&second_change, repo.settings(), &empty_snapshot_options())
        .block_on()?;
    assert_ne!(next.change_id(), rewritten.change_id());
    assert_eq!(next.parent_ids(), &[rewritten.id().clone()]);
    owner.abort();
    drop(module);
    drop(store);
    let store = modules.load_store(identity, repo.settings())?;
    let module = ManagedModuleWorkingCopy::load(
        store.clone(),
        root.clone(),
        cache.clone(),
        &settings,
        scope.clone(),
    )?;
    assert_eq!(module.commit_id(), rewritten.id().clone());
    drop(module);

    owner.begin()?;
    let mut proto = working_copy_proto::TreeState::decode(
        scope.record("tree-metadata", b"")?.unwrap().as_slice(),
    )?;
    proto.watchman_clock = Some(working_copy_proto::WatchmanClock {
        watchman_clock: Some(
            working_copy_proto::watchman_clock::WatchmanClock::StringClock("c:stale".into()),
        ),
    });
    scope.set_record("tree-metadata", b"", Some(proto.encode_to_vec()))?;
    scope.set_record("snapshot-proof", b"", Some(b"stale proof".to_vec()))?;
    let mut module = ManagedModuleWorkingCopy::load(
        store.clone(),
        root.clone(),
        cache.clone(),
        &settings,
        scope.clone(),
    )?;
    module.recover(first.id()).block_on()?;
    assert_eq!(
        std::fs::read_to_string(root.join("file"))?,
        "edit after owner new"
    );
    let recovered = working_copy_proto::TreeState::decode(
        scope.record("tree-metadata", b"")?.unwrap().as_slice(),
    )?;
    assert_eq!(recovered.watchman_clock, None);
    assert!(scope.record("snapshot-proof", b"")?.is_none());
    owner.commit()?;
    owner.begin()?;
    let (captured, _) = module
        .snapshot(&second_change, repo.settings(), &empty_snapshot_options())
        .block_on()?;
    assert_eq!(captured.parent_ids(), &[first.id().clone()]);
    let value = captured.tree().path_value(repo_path("file")).block_on()?;
    let Some(TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("missing recovered local file")
    };
    assert_eq!(
        testutils::read_file(&store, repo_path("file"), id),
        b"edit after owner new"
    );
    owner.commit()?;
    owner.begin()?;
    ManagedModuleWorkingCopy::set_loaded(&scope, false)?;
    let rebuilt = workspace.env.root().join("rebuilt-module");
    std::fs::create_dir(&rebuilt)?;
    let (mut recreated, _) = ManagedModuleWorkingCopy::recreate_missing(
        store.clone(),
        rebuilt.clone(),
        cache.clone(),
        &settings,
        scope.clone(),
        captured.id(),
    )
    .block_on()?;
    assert_eq!(
        std::fs::read_to_string(rebuilt.join("file"))?,
        "edit after owner new"
    );
    std::fs::write(rebuilt.join("file"), "edit after cache recreation")?;
    let (edited, _) = recreated
        .snapshot(&second_change, repo.settings(), &empty_snapshot_options())
        .block_on()?;
    assert_eq!(edited.change_id(), captured.change_id());
    assert_eq!(edited.parent_ids(), captured.parent_ids());
    assert_eq!(
        std::fs::read_to_string(root.join("file"))?,
        "edit after owner new"
    );
    owner.commit()?;
    for path in [
        root.join(".kk"),
        cache.join("checkout"),
        cache.join("tree_state"),
        git_store.join("extra"),
    ] {
        assert!(!path.exists(), "Unexpected independent metadata: {path:?}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_file_state_cache_snapshot_changes_and_recovery() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    for index in 0..4128 {
        std::fs::write(root.join(format!("file-{index:05}")), "original")?;
    }
    std::fs::create_dir(root.join("nested"))?;
    std::fs::write(root.join("nested/tracked"), "original")?;
    std::fs::write(root.join("nested/untouched"), "original")?;
    let initial = workspace.snapshot()?;
    let wc: &LocalWorkingCopy = workspace.workspace.working_copy().downcast_ref().unwrap();
    let cache = wc.state_path().join("tree_state.cache");
    assert!(cache.is_file());
    assert_tree_eq!(initial, workspace.snapshot()?);
    std::fs::write(root.join("nested/tracked"), "nested modification")?;
    let edited = workspace.snapshot()?;
    let value = edited.path_value(repo_path("nested/tracked")).block_on()?;
    let Some(TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("expected nested file");
    };
    assert_eq!(
        testutils::read_file(workspace.repo.store(), repo_path("nested/tracked"), id),
        b"nested modification"
    );
    assert_tree_eq!(edited, workspace.snapshot()?);

    // A newly nested repository removes tracked paths even though their files
    // remain present. Such probe deletions require the directory traversal.
    std::fs::create_dir(root.join("nested/.kk"))?;
    let nested = workspace.snapshot()?;
    for name in ["nested/tracked", "nested/untouched"] {
        assert!(nested.path_value(repo_path(name)).block_on()?.is_absent());
    }
    std::fs::remove_dir(root.join("nested/.kk"))?;
    assert_tree_eq!(edited, workspace.snapshot()?);

    std::fs::write(root.join("file-00000"), "modified contents")?;
    std::fs::remove_file(root.join("file-00001"))?;
    std::fs::rename(root.join("file-00002"), root.join("renamed"))?;
    std::fs::set_permissions(
        root.join("file-00003"),
        std::fs::Permissions::from_mode(0o755),
    )?;
    let changed = workspace.snapshot()?;
    let value = changed.path_value(repo_path("file-00000")).block_on()?;
    let Some(TreeValue::File { id, .. }) = value.as_resolved().unwrap() else {
        panic!("expected file");
    };
    assert_eq!(
        testutils::read_file(workspace.repo.store(), repo_path("file-00000"), id),
        b"modified contents"
    );
    for name in ["file-00001", "file-00002"] {
        assert!(changed.path_value(repo_path(name)).block_on()?.is_absent());
    }
    assert!(
        !changed
            .path_value(repo_path("renamed"))
            .block_on()?
            .is_absent()
    );
    assert_matches!(
        changed
            .path_value(repo_path("file-00003"))
            .block_on()?
            .as_resolved(),
        Some(Some(TreeValue::File {
            executable: true,
            ..
        }))
    );
    let mut bytes = std::fs::read(&cache)?;
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&cache, bytes)?;
    assert_tree_eq!(changed, workspace.snapshot()?);
    assert_tree_eq!(changed, workspace.snapshot()?);
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_checkout_file_transitions(backend: TestRepoBackend) -> TestResult {
    // Tests switching between commits where a certain path is of one type in one
    // commit and another type in the other. Includes a "missing" type, so we cover
    // additions and removals as well.

    let mut test_workspace = TestWorkspace::init_with_backend(backend);
    let repo = &test_workspace.repo;
    let store = repo.store().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Kind {
        Missing,
        Normal,
        Executable,
        // Executable, but same content as Normal, to test transition where only the bit changed
        ExecutableNormalContent,
        Conflict,
        // Same content as Executable, to test that transition preserves the executable bit
        ConflictedExecutableContent,
        Symlink,
        Tree,
        GitSubmodule,
    }

    fn write_path(
        repo: &Arc<ReadonlyRepo>,
        tree_builder: &mut MergedTreeBuilder,
        kind: Kind,
        path: &RepoPath,
    ) {
        let store = repo.store();
        let copy_id = CopyId::placeholder();
        let value = match kind {
            Kind::Missing => Merge::absent(),
            Kind::Normal => {
                let id = testutils::write_file(store, path, "normal file contents");
                Merge::normal(TreeValue::File {
                    id,
                    executable: false,
                    copy_id,
                })
            }
            Kind::Executable => {
                let id: jj_core::backend::FileId =
                    testutils::write_file(store, path, "executable file contents");
                Merge::normal(TreeValue::File {
                    id,
                    executable: true,
                    copy_id,
                })
            }
            Kind::ExecutableNormalContent => {
                let id = testutils::write_file(store, path, "normal file contents");
                Merge::normal(TreeValue::File {
                    id,
                    executable: true,
                    copy_id,
                })
            }
            Kind::Conflict => {
                let base_file_id = testutils::write_file(store, path, "base file contents");
                let left_file_id = testutils::write_file(store, path, "left file contents");
                let right_file_id = testutils::write_file(store, path, "right file contents");
                Merge::from_removes_adds(
                    vec![Some(TreeValue::File {
                        id: base_file_id,
                        executable: false,
                        copy_id: copy_id.clone(),
                    })],
                    vec![
                        Some(TreeValue::File {
                            id: left_file_id,
                            executable: false,
                            copy_id: copy_id.clone(),
                        }),
                        Some(TreeValue::File {
                            id: right_file_id,
                            executable: false,
                            copy_id: copy_id.clone(),
                        }),
                    ],
                )
            }
            Kind::ConflictedExecutableContent => {
                let base_file_id = testutils::write_file(store, path, "executable file contents");
                let left_file_id =
                    testutils::write_file(store, path, "left executable file contents");
                let right_file_id =
                    testutils::write_file(store, path, "right executable file contents");
                Merge::from_removes_adds(
                    vec![Some(TreeValue::File {
                        id: base_file_id,
                        executable: true,
                        copy_id: copy_id.clone(),
                    })],
                    vec![
                        Some(TreeValue::File {
                            id: left_file_id,
                            executable: true,
                            copy_id: copy_id.clone(),
                        }),
                        Some(TreeValue::File {
                            id: right_file_id,
                            executable: true,
                            copy_id: copy_id.clone(),
                        }),
                    ],
                )
            }
            Kind::Symlink => {
                let id = store.write_symlink(path, "target").block_on().unwrap();
                Merge::normal(TreeValue::Symlink(id))
            }
            Kind::Tree => {
                let file_path = path.join(repo_path_component("file"));
                let id = testutils::write_file(store, &file_path, "normal file contents");
                let value = TreeValue::File {
                    id,
                    executable: false,
                    copy_id: copy_id.clone(),
                };
                tree_builder.set_or_remove(file_path, Some(value));
                return;
            }
            Kind::GitSubmodule => {
                let mut tx = repo.start_transaction();
                let id = write_random_commit(tx.repo_mut()).id().clone();
                tx.commit("test").block_on().unwrap();
                Merge::normal(TreeValue::GitSubmodule(id))
            }
        };
        tree_builder
            .set_or_remove_merge(path.to_owned(), value)
            .unwrap();
    }

    let mut kinds = vec![
        Kind::Missing,
        Kind::Normal,
        Kind::Executable,
        Kind::ExecutableNormalContent,
        Kind::Conflict,
        Kind::ConflictedExecutableContent,
        Kind::Tree,
    ];
    kinds.push(Kind::Symlink);
    if backend == TestRepoBackend::Git {
        kinds.push(Kind::GitSubmodule);
    }
    // Some of the paths are 2-sided conflicts, so the builders need a base tree
    // with the same number of sides.
    let base_tree = MergedTree::new(
        store.clone(),
        Merge::repeated(store.empty_tree_id().clone(), 2),
        ConflictLabels::unlabeled(),
    );
    let mut left_tree_builder = MergedTreeBuilder::new(base_tree.clone());
    let mut right_tree_builder = MergedTreeBuilder::new(base_tree);
    let mut files = vec![];
    for left_kind in &kinds {
        for right_kind in &kinds {
            let path = repo_path_buf(format!("{left_kind:?}_{right_kind:?}"));
            write_path(repo, &mut left_tree_builder, *left_kind, &path);
            write_path(repo, &mut right_tree_builder, *right_kind, &path);
            files.push((*left_kind, *right_kind, path.clone()));
        }
    }
    let left_tree = left_tree_builder.write_tree().block_on()?;
    let right_tree = right_tree_builder.write_tree().block_on()?;
    let left_commit = commit_with_tree(&store, left_tree);
    let right_commit = commit_with_tree(&store, right_tree.clone());

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &left_commit)
        .block_on()?;
    ws.check_out(repo.op_id().clone(), None, &right_commit)
        .block_on()?;

    // Check that the working copy is clean.
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, right_tree);

    for (_left_kind, right_kind, path) in &files {
        let wc_path = workspace_root.join(path.as_internal_file_string());
        let maybe_metadata = wc_path.symlink_metadata();
        match right_kind {
            Kind::Missing => {
                assert!(maybe_metadata.is_err(), "{path:?} should not exist");
            }
            Kind::Normal => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_file(), "{path:?} should be a file");
                #[cfg(unix)]
                assert_eq!(
                    metadata.permissions().mode() & 0o111,
                    0,
                    "{path:?} should not be executable"
                );
            }
            Kind::Executable | Kind::ExecutableNormalContent => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_file(), "{path:?} should be a file");
                #[cfg(unix)]
                assert_ne!(
                    metadata.permissions().mode() & 0o111,
                    0,
                    "{path:?} should be executable"
                );
            }
            Kind::Conflict => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_file(), "{path:?} should be a file");
                #[cfg(unix)]
                assert_eq!(
                    metadata.permissions().mode() & 0o111,
                    0,
                    "{path:?} should not be executable"
                );
            }
            Kind::ConflictedExecutableContent => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_file(), "{path:?} should be a file");
                #[cfg(unix)]
                assert_ne!(
                    metadata.permissions().mode() & 0o111,
                    0,
                    "{path:?} should be executable"
                );
            }
            Kind::Symlink => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                if check_symlink_support().unwrap_or(false) {
                    assert!(
                        metadata.file_type().is_symlink(),
                        "{path:?} should be a symlink"
                    );
                }
            }
            Kind::Tree => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_dir(), "{path:?} should be a directory");
            }
            Kind::GitSubmodule => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_dir(), "{path:?} should be a directory");
            }
        }
    }
    Ok(())
}

#[test]
fn test_checkout_no_op() -> TestResult {
    // Check out another commit with the same tree that's already checked out. The
    // recorded operation should be updated even though the tree is unchanged.
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();

    let file_path = repo_path("file");

    let tree = create_tree(&repo, &[(file_path, "contents")]);
    let commit1 = commit_with_tree(repo.store(), tree.clone());
    let commit2 = commit_with_tree(repo.store(), tree);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    // Test the setup: the file should exist on in the tree state.
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(file_path));

    // Update to commit2 (same tree as commit1)
    let new_op_id = OperationId::from_bytes(b"whatever");
    let stats = ws.check_out(new_op_id.clone(), None, &commit2).block_on()?;
    assert_eq!(stats, CheckoutStats::default());

    // The tree state is unchanged but the recorded operation id is updated.
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(file_path));
    assert_eq!(*wc.operation_id(), new_op_id);
    Ok(())
}

#[test_case("0", u64::MAX; "unlimited")]
#[test_case("128", 128; "bytes")]
#[test_case("\"1KiB\"", 1024; "human size")]
fn test_checkout_initializes_conversion_fingerprint(configured: &str, limit: u64) -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &work.repo;
    let root = work.workspace.workspace_root().to_owned();
    let state_path = work.env.root().join("checkout-state");
    std::fs::create_dir(&state_path)?;
    let mut config = testutils::base_user_config();
    config.add_layer(ConfigLayer::parse(
        ConfigSource::Repo,
        &format!("[snapshot]\nmax-new-file-size = {configured}\n"),
    )?);
    let user_settings = UserSettings::from_config_and_home_dir(config, None)?;
    let settings = TreeStateSettings {
        eol_conversion_mode: jj_lib::eol::EolConversionMode::None,
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: Vec::new(),
        },
        ..TreeStateSettings::try_from_user_settings(&user_settings)?
    };
    assert_eq!(settings.max_new_file_size, Some(limit));
    let tree = create_tree(repo, &[(repo_path("file"), "a\r\n")]);
    let mut state = TreeState::init(
        repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    assert_eq!(state.check_out(&tree).block_on()?.skipped_files, 0);
    state.save()?;
    let saved = working_copy_proto::TreeState::decode(
        crate::read_tree_state(state_path.join("tree_state"))?.as_slice(),
    )?;
    assert!(saved.conversion_fingerprint.is_some());

    let mut state = TreeState::load(
        repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    let options = SnapshotOptions {
        max_new_file_size: limit,
        ..empty_snapshot_options()
    };
    // A quiet monitor must not cause a state save just to initialize settings.
    assert!(!state.snapshot(&options).block_on()?.0);
    assert_tree_eq!(state.current_tree(), tree);

    let changed_limit = SnapshotOptions {
        max_new_file_size: limit - 1,
        ..empty_snapshot_options()
    };
    assert!(state.snapshot(&changed_limit).block_on()?.0);

    // Changing settings must still recheck tracked files without monitor events.
    let settings = TreeStateSettings {
        eol_conversion_mode: jj_lib::eol::EolConversionMode::Input,
        ..settings
    };
    let mut state = TreeState::load(repo.store().clone(), root, state_path, &settings)?;
    assert!(state.snapshot(&options).block_on()?.0);
    let value = state
        .current_tree()
        .path_value(repo_path("file"))
        .block_on()?;
    let Some(TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("expected a regular file");
    };
    assert_eq!(
        testutils::read_file(repo.store(), repo_path("file"), id),
        b"a\n"
    );
    Ok(())
}

#[test_case("sparse")]
#[test_case("skipped")]
#[test_case("existing")]
#[test_case("monitored")]
#[test_case("unconfigured")]
fn test_checkout_preserves_unknown_conversion_fingerprint(case: &str) -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &work.repo;
    let root = work.workspace.workspace_root().to_owned();
    let state_path = work.env.root().join("checkout-state");
    std::fs::create_dir(&state_path)?;
    let settings = TreeStateSettings {
        max_new_file_size: (case != "unconfigured").then_some(1024),
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: Vec::new(),
        },
        ..TreeStateSettings::try_from_user_settings(repo.settings())?
    };
    let tree = create_tree(repo, &[(repo_path("dir/file"), "contents")]);
    let mut state = TreeState::init(
        repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    match case {
        "sparse" => {
            state
                .set_sparse_patterns(vec![repo_path("dir").to_owned()])
                .block_on()?;
        }
        "skipped" => {
            std::fs::create_dir(root.join("dir"))?;
            std::fs::write(root.join("dir/file"), "user contents")?;
        }
        "existing" | "monitored" => {
            if case == "existing" {
                state.check_out(&tree).block_on()?;
                state.save()?;
            }
            let path = state_path.join("tree_state");
            let mut saved =
                working_copy_proto::TreeState::decode(crate::read_tree_state(&path)?.as_slice())?;
            saved.conversion_fingerprint = None;
            if case == "monitored" {
                saved.watchman_clock = Some(working_copy_proto::WatchmanClock {
                    watchman_clock: Some(
                        working_copy_proto::watchman_clock::WatchmanClock::StringClock(
                            "c:1:1".to_owned(),
                        ),
                    ),
                });
            }
            std::fs::write(path, saved.encode_to_vec())?;
            state = TreeState::load(
                repo.store().clone(),
                root.clone(),
                state_path.clone(),
                &settings,
            )?;
        }
        _ => {}
    }
    assert_eq!(
        state.check_out(&tree).block_on()?.skipped_files,
        u32::from(case == "skipped")
    );
    state.save()?;
    let saved = working_copy_proto::TreeState::decode(
        crate::read_tree_state(state_path.join("tree_state"))?.as_slice(),
    )?;
    assert_eq!(saved.conversion_fingerprint, None);
    let options = SnapshotOptions {
        max_new_file_size: 1024,
        ..empty_snapshot_options()
    };
    assert!(state.snapshot(&options).block_on()?.0);
    Ok(())
}

// Test case for issue #2165
#[test]
fn test_conflict_subdirectory() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;

    let path = repo_path("sub/file");
    let empty_tree = create_tree(repo, &[]);
    let tree1 = create_tree(repo, &[(path, "0")]);
    let commit1 = commit_with_tree(repo.store(), tree1.clone());
    let tree2 = create_tree(repo, &[(path, "1")]);
    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (tree1, "tree 1".into()),
        (empty_tree, "empty".into()),
        (tree2, "tree 2".into()),
    ]))
    .block_on()?;
    let merged_commit = commit_with_tree(repo.store(), merged_tree);
    let repo = &test_workspace.repo;
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    ws.check_out(repo.op_id().clone(), None, &merged_commit)
        .block_on()?;
    Ok(())
}

#[test]
fn test_acl() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace =
        TestWorkspace::init_with_backend_and_settings(TestRepoBackend::Git, &settings);
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let secret_modified_path = repo_path("secret/modified");
    let secret_added_path = repo_path("secret/added");
    let secret_deleted_path = repo_path("secret/deleted");
    let became_secret_path = repo_path("file1");
    let became_public_path = repo_path("file2");
    let tree1 = create_tree(
        repo,
        &[
            (secret_modified_path, "0"),
            (secret_deleted_path, "0"),
            (became_secret_path, "public"),
            (became_public_path, "secret"),
        ],
    );
    let tree2 = create_tree(
        repo,
        &[
            (secret_modified_path, "1"),
            (secret_added_path, "1"),
            (became_secret_path, "secret"),
            (became_public_path, "public"),
        ],
    );
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);
    SecretBackend::adopt_git_repo(&workspace_root);

    let mut ws = test_workspace
        .env
        .load_workspace(&settings, &workspace_root)?;
    // Reload commits from the store associated with the workspace
    let repo = ws.load_at(repo.operation()).block_on()?;
    let commit1 = repo.store().get_commit(commit1.id())?;
    let commit2 = repo.store().get_commit(commit2.id())?;

    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    assert!(
        !secret_modified_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !secret_added_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !secret_deleted_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        became_secret_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !became_public_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert!(
        !secret_modified_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !secret_added_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !secret_deleted_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !became_secret_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        became_public_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    Ok(())
}

#[test]
fn test_merged_tree_builder_file_directory_transition() -> TestResult {
    let test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let store = repo.store();
    let mut ws = test_workspace.workspace;
    let workspace_root = ws.workspace_root().to_owned();
    let mut check_out_tree = |tree: &MergedTree| {
        let commit = commit_with_tree(repo.store(), tree.clone());
        ws.check_out(repo.op_id().clone(), None, &commit)
            .block_on()
            .unwrap();
    };

    let parent_path = repo_path("foo/bar");
    let child_path = repo_path("foo/bar/baz");

    // Add file at parent_path
    let mut tree_builder = MergedTreeBuilder::new(store.empty_merged_tree());
    tree_builder.set_or_remove(
        parent_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(store, parent_path, ""),
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let tree = tree_builder.write_tree().block_on()?;
    check_out_tree(&tree);
    assert!(parent_path.to_fs_path_unchecked(&workspace_root).is_file());
    assert!(!child_path.to_fs_path_unchecked(&workspace_root).exists());

    // Turn parent_path into directory, add file at child_path
    let mut tree_builder = MergedTreeBuilder::new(tree);
    tree_builder.set_or_remove(parent_path.to_owned(), None);
    tree_builder.set_or_remove(
        child_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(store, child_path, ""),
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let tree = tree_builder.write_tree().block_on()?;
    check_out_tree(&tree);
    assert!(parent_path.to_fs_path_unchecked(&workspace_root).is_dir());
    assert!(child_path.to_fs_path_unchecked(&workspace_root).is_file());

    // Turn parent_path back to file
    let mut tree_builder = MergedTreeBuilder::new(tree);
    tree_builder.set_or_remove(child_path.to_owned(), None);
    tree_builder.set_or_remove(
        parent_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(store, parent_path, ""),
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let tree = tree_builder.write_tree().block_on()?;
    check_out_tree(&tree);
    assert!(parent_path.to_fs_path_unchecked(&workspace_root).is_file());
    assert!(!child_path.to_fs_path_unchecked(&workspace_root).exists());
    Ok(())
}

#[test]
fn test_conflicting_changes_on_disk() -> TestResult {
    let test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let mut ws = test_workspace.workspace;
    let workspace_root = ws.workspace_root().to_owned();

    // file on disk conflicts with file in target commit
    let file_file_path = repo_path("file-file");
    // file on disk conflicts with directory in target commit
    let file_dir_path = repo_path("file-dir");
    // directory on disk conflicts with file in target commit
    let dir_file_path = repo_path("dir-file");
    let tree = create_tree(
        repo,
        &[
            (file_file_path, "committed contents"),
            (
                &file_dir_path.join(repo_path_component("file")),
                "committed contents",
            ),
            (dir_file_path, "committed contents"),
        ],
    );
    let commit = commit_with_tree(repo.store(), tree);

    std::fs::write(
        file_file_path.to_fs_path_unchecked(&workspace_root),
        "contents on disk",
    )?;
    std::fs::write(
        file_dir_path.to_fs_path_unchecked(&workspace_root),
        "contents on disk",
    )?;
    std::fs::create_dir(dir_file_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::write(
        dir_file_path
            .to_fs_path_unchecked(&workspace_root)
            .join("file"),
        "contents on disk",
    )?;

    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 0,
            added_files: 3,
            removed_files: 0,
            skipped_files: 3
        }
    );

    assert_eq!(
        std::fs::read_to_string(file_file_path.to_fs_path_unchecked(&workspace_root)).ok(),
        Some("contents on disk".to_string())
    );
    assert_eq!(
        std::fs::read_to_string(file_dir_path.to_fs_path_unchecked(&workspace_root)).ok(),
        Some("contents on disk".to_string())
    );
    assert_eq!(
        std::fs::read_to_string(
            dir_file_path
                .to_fs_path_unchecked(&workspace_root)
                .join("file")
        )
        .ok(),
        Some("contents on disk".to_string())
    );
    Ok(())
}

#[test]
fn test_reset() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let op_id = repo.op_id().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let ignored_path = repo_path("ignored");
    let gitignore_path = repo_path(".gitignore");

    let tree_without_file = create_tree(repo, &[(gitignore_path, "ignored\n")]);
    let commit_without_file = commit_with_tree(repo.store(), tree_without_file.clone());
    let tree_with_file = create_tree(
        repo,
        &[(gitignore_path, "ignored\n"), (ignored_path, "code")],
    );
    let commit_with_file = commit_with_tree(repo.store(), tree_with_file.clone());

    let ws = &mut test_workspace.workspace;
    let commit = commit_with_tree(repo.store(), tree_with_file.clone());
    ws.check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // Test the setup: the file should exist on disk and in the tree state.
    assert!(ignored_path.to_fs_path_unchecked(&workspace_root).is_file());
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(ignored_path));

    // After we reset to the commit without the file, it should still exist on disk,
    // but it should not be in the tree state, and it should not get added when we
    // commit the working copy (because it's ignored).
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws
        .locked_wc()
        .reset(&commit_without_file)
        .block_on()?;
    locked_ws.finish(op_id.clone()).block_on()?;
    assert!(ignored_path.to_fs_path_unchecked(&workspace_root).is_file());
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(!wc.file_states()?.contains_path(ignored_path));
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree_without_file);

    // Now test the opposite direction: resetting to a commit where the file is
    // tracked. The file should become tracked (even though it's ignored).
    let ws = &mut test_workspace.workspace;
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit_with_file).block_on()?;
    locked_ws.finish(op_id.clone()).block_on()?;
    assert!(ignored_path.to_fs_path_unchecked(&workspace_root).is_file());
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(ignored_path));
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree_with_file);
    Ok(())
}

#[test]
fn test_checkout_discard() -> TestResult {
    // Start a mutation, do a checkout, and then discard the mutation. The working
    // copy files should remain changed, but the state files should not be
    // written.
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file1_path = repo_path("file1");
    let file2_path = repo_path("file2");

    let store = repo.store();
    let tree1 = create_tree(&repo, &[(file1_path, "contents")]);
    let tree2 = create_tree(&repo, &[(file2_path, "contents")]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    let state_path = wc.state_path().to_path_buf();

    // Test the setup: the file should exist on disk and in the tree state.
    assert!(file1_path.to_fs_path_unchecked(&workspace_root).is_file());
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(file1_path));

    // Start a checkout
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().check_out(&commit2).block_on()?;
    // The change should be reflected in the working copy but not saved
    assert!(!file1_path.to_fs_path_unchecked(&workspace_root).is_file());
    assert!(file2_path.to_fs_path_unchecked(&workspace_root).is_file());
    let reloaded_wc = LocalWorkingCopy::load(
        store.clone(),
        workspace_root.clone(),
        state_path.clone(),
        repo.settings(),
    )?;
    assert!(reloaded_wc.file_states()?.contains_path(file1_path));
    assert!(!reloaded_wc.file_states()?.contains_path(file2_path));
    drop(locked_ws);

    // The change should remain in the working copy, but not in memory and not saved
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(file1_path));
    assert!(!wc.file_states()?.contains_path(file2_path));
    assert!(!file1_path.to_fs_path_unchecked(&workspace_root).is_file());
    assert!(file2_path.to_fs_path_unchecked(&workspace_root).is_file());
    let reloaded_wc =
        LocalWorkingCopy::load(store.clone(), workspace_root, state_path, repo.settings())?;
    assert!(reloaded_wc.file_states()?.contains_path(file1_path));
    assert!(!reloaded_wc.file_states()?.contains_path(file2_path));
    Ok(())
}

#[test]
fn test_snapshot_file_directory_transition() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let to_ws_path = |path: &RepoPath| path.to_fs_path(&workspace_root).unwrap();

    // file <-> directory transition at root and sub directories
    let file1_path = repo_path("foo/bar");
    let file2_path = repo_path("sub/bar/baz");
    let file1p_path = file1_path.parent().unwrap();
    let file2p_path = file2_path.parent().unwrap();

    let tree1 = create_tree(&repo, &[(file1p_path, "1p"), (file2p_path, "2p")]);
    let tree2 = create_tree(&repo, &[(file1_path, "1"), (file2_path, "2")]);
    let commit1 = commit_with_tree(repo.store(), tree1.clone());
    let commit2 = commit_with_tree(repo.store(), tree2.clone());

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    // file -> directory
    std::fs::remove_file(to_ws_path(file1p_path))?;
    std::fs::remove_file(to_ws_path(file2p_path))?;
    std::fs::create_dir(to_ws_path(file1p_path))?;
    std::fs::create_dir(to_ws_path(file2p_path))?;
    std::fs::write(to_ws_path(file1_path), "1")?;
    std::fs::write(to_ws_path(file2_path), "2")?;
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree2);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;

    // directory -> file
    std::fs::remove_file(to_ws_path(file1_path))?;
    std::fs::remove_file(to_ws_path(file2_path))?;
    std::fs::remove_dir(to_ws_path(file1p_path))?;
    std::fs::remove_dir(to_ws_path(file2p_path))?;
    std::fs::write(to_ws_path(file1p_path), "1p")?;
    std::fs::write(to_ws_path(file2p_path), "2p")?;
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree1);
    Ok(())
}

#[test]
fn test_materialize_snapshot_conflicted_files() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo.clone();
    let ws = &mut test_workspace.workspace;
    let workspace_root = ws.workspace_root().to_owned();

    // Create tree with 3-sided conflict, with file1 and file2 having different
    // conflicts:
    // file1: A - A + A - B + C
    // file2: A - B + C - D + D
    let file1_path = repo_path("file1");
    let file2_path = repo_path("file2");
    let side1_tree = create_tree(repo, &[(file1_path, "a\n"), (file2_path, "1\n")]);
    let base1_tree = create_tree(repo, &[(file1_path, "a\n"), (file2_path, "2\n")]);
    let side2_tree = create_tree(repo, &[(file1_path, "a\n"), (file2_path, "4\n")]);
    let base2_tree = create_tree(repo, &[(file1_path, "b\n"), (file2_path, "3\n")]);
    let side3_tree = create_tree(repo, &[(file1_path, "c\n"), (file2_path, "3\n")]);
    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (side1_tree, "side 1".into()),
        (base1_tree, "base 1".into()),
        (side2_tree, "side 2".into()),
        (base2_tree, "base 2".into()),
        (side3_tree, "side 3".into()),
    ]))
    .block_on()?;
    let commit = commit_with_tree(repo.store(), merged_tree.clone());

    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 0,
            added_files: 2,
            removed_files: 0,
            skipped_files: 0
        }
    );

    // Even though the tree-level conflict is a 3-sided conflict, each file is
    // materialized as a 2-sided conflict.
    let file1_value = merged_tree.path_value(file1_path).block_on()?;
    let file2_value = merged_tree.path_value(file2_path).block_on()?;
    assert_eq!(file1_value.num_sides(), 3);
    assert_eq!(file2_value.num_sides(), 3);
    insta::assert_snapshot!(
        std::fs::read_to_string(file1_path.to_fs_path_unchecked(&workspace_root)).ok().unwrap(),
        @r"
    <<<<<<< conflict 1 of 1
    %%%%%%% diff from: base 2
    \\\\\\\        to: side 2
    -b
    +a
    +++++++ side 3
    c
    >>>>>>> conflict 1 of 1 ends
    ");
    insta::assert_snapshot!(
        std::fs::read_to_string(file2_path.to_fs_path_unchecked(&workspace_root)).ok().unwrap(),
        @r"
    <<<<<<< conflict 1 of 1
    %%%%%%% diff from: base 1
    \\\\\\\        to: side 1
    -2
    +1
    +++++++ side 2
    4
    >>>>>>> conflict 1 of 1 ends
    ");

    // Editing a conflicted file should correctly propagate updates to each of
    // the conflicting trees.
    testutils::write_working_copy_file(
        &workspace_root,
        file1_path,
        indoc! {"
            <<<<<<< conflict 1 of 1
            %%%%%%% diff from base to side #1
            -b_edited
            +a_edited
            +++++++ side #2
            c_edited
            >>>>>>> conflict 1 of 1 ends
        "},
    );

    let edited_tree = test_workspace.snapshot()?;
    let edited_file_value = edited_tree.path_value(file1_path).block_on()?;
    let edited_file_values = edited_file_value.iter().flatten().collect_vec();
    assert_eq!(edited_file_values.len(), 5);

    let get_file_id = |value: &TreeValue| match value {
        TreeValue::File { id, .. } => id.clone(),
        _ => panic!("unexpected value: {value:#?}"),
    };
    // The file IDs with indices 0 and 1 are the original unedited file values
    // which were simplified.
    let edited_file_file_id_0 = get_file_id(edited_file_values[0]);
    assert_eq!(
        testutils::read_file(repo.store(), file1_path, &edited_file_file_id_0),
        b"a\n"
    );
    assert_eq!(edited_file_values[0], edited_file_values[1]);
    let edited_file_file_id_2 = get_file_id(edited_file_values[2]);
    assert_eq!(
        testutils::read_file(repo.store(), file1_path, &edited_file_file_id_2),
        b"a_edited\n"
    );
    let edited_file_file_id_3 = get_file_id(edited_file_values[3]);
    assert_eq!(
        testutils::read_file(repo.store(), file1_path, &edited_file_file_id_3),
        b"b_edited\n"
    );
    let edited_file_file_id_4 = get_file_id(edited_file_values[4]);
    assert_eq!(
        testutils::read_file(repo.store(), file1_path, &edited_file_file_id_4),
        b"c_edited\n"
    );
    Ok(())
}

#[test]
fn test_materialize_snapshot_unchanged_conflicts() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Both sides change "line 3" differently, right side deletes "line 5".
    let base_content = indoc! {"
        line 1
        line 2
        line 3
        line 4
        line 5
    "};
    let left_content = indoc! {"
        line 1
        line 2
        left 3.1
        left 3.2
        left 3.3
        line 4
        line 5
    "};
    let right_content = indoc! {"
        line 1
        line 2
        right 3.1
        line 4
    "};
    let file_path = repo_path("file");
    let base_tree = create_tree(repo, &[(file_path, base_content)]);
    let left_tree = create_tree(repo, &[(file_path, left_content)]);
    let right_tree = create_tree(repo, &[(file_path, right_content)]);
    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (left_tree, "left".into()),
        (base_tree, "base".into()),
        (right_tree, "right".into()),
    ]))
    .block_on()?;
    let commit = commit_with_tree(repo.store(), merged_tree.clone());

    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // "line 5" should be deleted from the checked-out content.
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let materialized_content = std::fs::read_to_string(&disk_path)?;
    insta::assert_snapshot!(materialized_content, @r"
    line 1
    line 2
    <<<<<<< conflict 1 of 1
    +++++++ left
    left 3.1
    left 3.2
    left 3.3
    %%%%%%% diff from: base
    \\\\\\\        to: right
    -line 3
    +right 3.1
    >>>>>>> conflict 1 of 1 ends
    line 4
    ");

    let merged_tree_with_labels = MergedTree::new(
        merged_tree.store().clone(),
        merged_tree.tree_ids().clone(),
        ConflictLabels::from_vec(vec![
            "left label".into(),
            "base label".into(),
            "right label".into(),
        ]),
    );
    let commit_with_labels = commit_with_tree(repo.store(), merged_tree_with_labels.clone());

    // When checking out a commit with the same conflicts but different labels, the
    // file should still be updated.
    let stats = test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit_with_labels)
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 1,
            ..CheckoutStats::default()
        }
    );
    let materialized_content = std::fs::read_to_string(&disk_path)?;
    insta::assert_snapshot!(materialized_content, @r"
    line 1
    line 2
    <<<<<<< conflict 1 of 1
    +++++++ left label
    left 3.1
    left 3.2
    left 3.3
    %%%%%%% diff from: base label
    \\\\\\\        to: right label
    -line 3
    +right 3.1
    >>>>>>> conflict 1 of 1 ends
    line 4
    ");

    // Update mtime to bypass file state comparison.
    let file = File::options().write(true).open(&disk_path)?;
    file.set_modified(SystemTime::now() + Duration::from_secs(1))?;
    drop(file);

    // Unchanged snapshot should be identical to the original even if "line 5"
    // could be deleted from all sides.
    let snapshotted_tree = test_workspace.snapshot()?;
    assert_tree_eq!(snapshotted_tree, merged_tree_with_labels);
    Ok(())
}

struct SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: Option<&'static str>,
    parent1_contents: Option<&'static str>,
    parent2_contents: Option<&'static str>,
    // Edit the conflict contents of the conflict file. The input is the parsed hunks of the
    // conflict file. The contents of the conflict file will be replaced by the hunks returned.
    get_new_merge_hunks: fn(Vec<Merge<BString>>) -> Vec<Merge<BString>>,

    expected_file_contents: Merge<Option<&'static str>>,
}

#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        for (i, side) in hunks[0].iter_mut().enumerate() {
            if i == 0 {
                side.extend(b"appended\n");
            }
        }
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        None,
        Some("parent2\n"),
    ]),
}; "no base contents parent 1 appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        for (i, side) in hunks[0].iter_mut().enumerate() {
            if i == 2 {
                side.extend(b"appended\n");
            }
        }
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\n"),
        None,
        Some("parent2\nappended\n"),
    ]),
}; "no base contents parent 2 appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        for (i, side) in hunks[0].iter_mut().enumerate() {
            if i == 0 || i == 2 {
                side.extend(b"appended\n");
            }
        }
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        None,
        Some("parent2\nappended\n"),
    ]),
}; "no base contents both parents appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks.push(Merge::resolved(BString::from("appended\n")));
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        // The file in the base change is also modified to preserve the materialized conflict.
        Some("appended\n"),
        Some("parent2\nappended\n"),
    ]),
}; "no base contents a new resolved hunk appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        for side in &mut hunks[0] {
            side.extend(b"appended\n");
        }
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        // The file in the base change is also modified to preserve the materialized conflict.
        Some("appended\n"),
        Some("parent2\nappended\n"),
    ]),
}; "no base contents all sides of the existing hunk appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks[0].iter_mut().nth(1).unwrap().extend(b"new base\n");
        hunks
    },
    // If the user adds contents to the absent side of a conflict hunk, we consider the conflict resolved.
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\n"),
        // The file in the base change is modified to preserve the materialized conflict.
        Some("new base\n"),
        Some("parent2\n"),
    ]),
}; "no base contents base side appended only")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks.insert(0, Merge::resolved(BString::from("prepended\n")));
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("prepended\nparent1\n"),
        // The file in the base change is also modified to preserve the materialized conflict.
        Some("prepended\n"),
        Some("prepended\nparent2\n"),
    ]),
}; "no base contents a new resolved hunk prepended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: Some("base\n"),
    parent1_contents: None,
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks.push(Merge::resolved(BString::from("appended\n")));
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        // The file in the parent1 change is also modified to preserve the materialized conflict.
        Some("appended\n"),
        Some("base\nappended\n"),
        Some("parent2\nappended\n"),
    ]),
}; "file removed in parent1 a resolved hunk appended in merge")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: Some("base\n"),
    parent1_contents: Some("parent1\n"),
    parent2_contents: None,
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks.push(Merge::resolved(BString::from("appended\n")));
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        Some("base\nappended\n"),
        // The file in the parent2 change is also modified to preserve the materialized conflict.
        Some("appended\n"),
    ]),
}; "file removed in parent2 a resolved hunk appended in merge")]
fn test_snapshot_modified_materialized_conflict(
    SnapshotModifiedMaterializedConflictTestConfig {
        base_contents,
        parent1_contents,
        parent2_contents,
        get_new_merge_hunks,
        expected_file_contents,
    }: SnapshotModifiedMaterializedConflictTestConfig,
) -> TestResult {
    // In this test, we create the following commits, checkout the merge commit,
    // modify the merge contents, snapshot, and verify if the new merged tree is
    // correct.

    // D
    // |\
    // B C
    // |/
    // A

    // We can't use the tokio runtime here because the test backend will create
    // the tokio runtime in TestWorkspace::init, and tokio will panic if the
    // tokio runtime is dropped in an async context. See
    // https://docs.rs/tokio/1.47.1/tokio/runtime/struct.Handle.html#panics-2
    // for details.
    let mut test_workspace = TestWorkspace::init();
    let file_repo_path = repo_path("test-file");
    let file_disk_path = file_repo_path.to_fs_path(test_workspace.workspace.workspace_root())?;

    // Create the commits with given contents.
    let mut tx = test_workspace.repo.start_transaction();
    let tree = create_tree(
        &test_workspace.repo,
        base_contents
            .map(|contents| (file_repo_path, contents))
            .as_slice(),
    );
    let base_commit = tx
        .repo_mut()
        .new_commit(
            vec![test_workspace.repo.store().root_commit_id().clone()],
            tree,
        )
        .write_unwrap();
    let tree = create_tree(
        &test_workspace.repo,
        &parent1_contents
            .map(|contents| (file_repo_path, contents))
            .into_iter()
            .collect::<Vec<_>>(),
    );
    let parent1_commit = tx
        .repo_mut()
        .new_commit(vec![base_commit.id().clone()], tree)
        .write_unwrap();
    let tree = create_tree(
        &test_workspace.repo,
        &parent2_contents
            .map(|contents| (file_repo_path, contents))
            .into_iter()
            .collect::<Vec<_>>(),
    );
    let parent2_commit = tx
        .repo_mut()
        .new_commit(vec![base_commit.id().clone()], tree)
        .write_unwrap();
    // Update the repo to pick up the new commits.
    test_workspace.repo = tx.commit("create parent commits").block_on()?;

    // Create the merge commit.
    let tree =
        merge_commit_trees(&*test_workspace.repo, &[parent1_commit, parent2_commit]).block_on()?;
    let merge_commit = commit_with_tree(test_workspace.repo.store(), tree);

    // Checkout the merge commit.
    test_workspace
        .workspace
        .check_out(test_workspace.repo.op_id().clone(), None, &merge_commit)
        .block_on()?;
    let contents = std::fs::read(&file_disk_path)?;
    let hunks = jj_core::conflicts::parse_conflict(
        &contents,
        2,
        jj_core::conflicts::MIN_CONFLICT_MARKER_LEN,
    )
    .unwrap();
    let hunks = get_new_merge_hunks(hunks);
    let mut new_contents = vec![];
    for hunk in hunks {
        jj_core::conflicts::materialize_merge_result(
            &hunk,
            &ConflictLabels::unlabeled(),
            &mut new_contents,
            &ConflictMaterializeOptions {
                marker_style: jj_core::conflicts::ConflictMarkerStyle::Diff,
                marker_len: None,
                merge: MergeOptions {
                    hunk_level: FileMergeHunkLevel::Line,
                    same_change: SameChange::Accept,
                },
            },
        )?;
    }
    std::fs::write(&file_disk_path, new_contents)?;

    // Snapshot.
    let tree = test_workspace.snapshot()?;
    let actual_file_contents = tree
        .path_value(file_repo_path)
        .block_on()?
        .try_map_async(async |tree_value| {
            let Some(tree_value) = tree_value else {
                return Ok::<_, Infallible>(None);
            };
            let TreeValue::File { id, .. } = tree_value else {
                panic!("All sides of the conflict should be either a file or absent.");
            };
            let mut contents = vec![];
            test_workspace
                .repo
                .store()
                .read_file(file_repo_path, id)
                .await
                .unwrap()
                .read_to_end(&mut contents)
                .await
                .unwrap();
            Ok::<_, Infallible>(Some(String::from_utf8(contents).unwrap()))
        })
        .block_on()?;
    let expected_file_contents =
        expected_file_contents.map(|contents| contents.as_deref().map(str::to_string));
    assert_eq!(actual_file_contents, expected_file_contents);
    Ok(())
}

#[test]
fn test_snapshot_racy_timestamps() -> TestResult {
    // Tests that file modifications are detected even if they happen the same
    // millisecond as the updated working copy state.
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = workspace_root.join("file");
    let mut previous_tree = repo.store().empty_merged_tree();
    for i in 0..100 {
        std::fs::write(&file_path, format!("contents {i}").as_bytes())?;
        let mut locked_ws = test_workspace
            .workspace
            .start_working_copy_mutation()
            .block_on()?;
        let (new_tree, _stats) = locked_ws
            .locked_wc()
            .snapshot(&empty_snapshot_options())
            .block_on()?;
        assert_ne!(new_tree.tree_ids(), previous_tree.tree_ids());
        previous_tree = new_tree;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_snapshot_special_file() -> TestResult {
    // Tests that we ignore when special files (such as sockets and pipes) exist on
    // disk.
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let ws = &mut test_workspace.workspace;

    let file1_path = repo_path("file1");
    let file1_disk_path = file1_path.to_fs_path_unchecked(&workspace_root);
    std::fs::write(&file1_disk_path, "contents".as_bytes())?;
    let file2_path = repo_path("file2");
    let file2_disk_path = file2_path.to_fs_path_unchecked(&workspace_root);
    std::fs::write(file2_disk_path, "contents".as_bytes())?;

    let fifo_disk_path = workspace_root.join("fifo");
    nix::unistd::mkfifo(&fifo_disk_path, nix::sys::stat::Mode::S_IRWXU)?;
    assert!(fifo_disk_path.exists());
    assert!(!fifo_disk_path.is_file());

    // Snapshot the working copy with the socket file
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    let (tree, _stats) = locked_ws
        .locked_wc()
        .snapshot(&empty_snapshot_options())
        .block_on()?;
    locked_ws
        .finish(OperationId::from_hex("abc123"))
        .block_on()?;
    // Only the regular files should be in the tree
    assert_eq!(
        tree.entries()
            .map(|(path, _value)| path)
            .collect::<Vec<_>>()
            .block_on(),
        to_owned_path_vec(&[file1_path, file2_path])
    );
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert_eq!(
        wc.file_states()?.paths().collect_vec(),
        vec![file1_path, file2_path]
    );

    // Replace a regular file by a socket and snapshot the working copy again
    std::fs::remove_file(&file1_disk_path)?;
    nix::unistd::mkfifo(&file1_disk_path, nix::sys::stat::Mode::S_IRWXU)?;
    let tree = test_workspace.snapshot()?;
    // Only the regular file should be in the tree
    assert_eq!(
        tree.entries()
            .map(|(path, _value)| path)
            .collect::<Vec<_>>()
            .block_on(),
        to_owned_path_vec(&[file2_path])
    );
    let ws = &mut test_workspace.workspace;
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert_eq!(wc.file_states()?.paths().collect_vec(), vec![file2_path]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_snapshot_non_utf8_path() -> TestResult {
    // Tests that paths that can't be represented as RepoPaths are skipped
    // instead of failing the whole snapshot. #9774
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    if testutils::check_strict_utf8_fs(&workspace_root) {
        eprintln!(
            "Skipping test \"test_snapshot_non_utf8_path\" due to strict UTF-8 filesystem for \
             path {workspace_root:?}"
        );
        return Ok(());
    }

    let file_path = repo_path("file");
    std::fs::write(file_path.to_fs_path_unchecked(&workspace_root), "contents")?;
    let bad_file_name = OsStr::from_bytes(b"file\xe0");
    std::fs::write(workspace_root.join(bad_file_name), "contents")?;
    let bad_dir_name = OsStr::from_bytes(b"dir\xe0");
    let bad_dir_disk_path = workspace_root.join(bad_dir_name);
    std::fs::create_dir(&bad_dir_disk_path)?;
    std::fs::write(bad_dir_disk_path.join("file"), "contents")?;

    let ws = &mut test_workspace.workspace;
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    let (tree, stats) = locked_ws
        .locked_wc()
        .snapshot(&empty_snapshot_options())
        .block_on()?;
    locked_ws
        .finish(OperationId::from_hex("abc123"))
        .block_on()?;

    // Only the path with a valid UTF-8 name should be in the tree. The
    // directory isn't descended into, so it's reported as a single path.
    assert_eq!(
        tree.entries()
            .map(|(path, _value)| path)
            .collect::<Vec<_>>()
            .block_on(),
        to_owned_path_vec(&[file_path])
    );
    assert_eq!(
        stats.invalid_utf8_paths,
        [
            (RepoPathBuf::root(), bad_dir_name.to_owned()),
            (RepoPathBuf::root(), bad_file_name.to_owned()),
        ]
        .into()
    );
    assert!(stats.untracked_paths.is_empty());
    Ok(())
}

#[test]
fn test_gitignores() -> TestResult {
    // Tests that .gitignore files are respected.

    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let gitignore_path = repo_path(".gitignore");
    let added_path = repo_path("added");
    let modified_path = repo_path("modified");
    let removed_path = repo_path("removed");
    let ignored_path = repo_path("ignored");
    let subdir_modified_path = repo_path("dir/modified");
    let subdir_ignored_path = repo_path("dir/ignored");

    testutils::write_working_copy_file(&workspace_root, gitignore_path, "ignored\n");
    testutils::write_working_copy_file(&workspace_root, modified_path, "1");
    testutils::write_working_copy_file(&workspace_root, removed_path, "1");
    std::fs::create_dir(workspace_root.join("dir"))?;
    testutils::write_working_copy_file(&workspace_root, subdir_modified_path, "1");

    let tree1 = test_workspace.snapshot()?;
    let files1 = tree1
        .entries()
        .map(|(name, _value)| name)
        .collect::<Vec<_>>()
        .block_on();
    assert_eq!(
        files1,
        to_owned_path_vec(&[
            gitignore_path,
            subdir_modified_path,
            modified_path,
            removed_path,
        ])
    );

    testutils::write_working_copy_file(
        &workspace_root,
        gitignore_path,
        "ignored\nmodified\nremoved\n",
    );
    testutils::write_working_copy_file(&workspace_root, added_path, "2");
    testutils::write_working_copy_file(&workspace_root, modified_path, "2");
    std::fs::remove_file(removed_path.to_fs_path_unchecked(&workspace_root))?;
    testutils::write_working_copy_file(&workspace_root, ignored_path, "2");
    testutils::write_working_copy_file(&workspace_root, subdir_modified_path, "2");
    testutils::write_working_copy_file(&workspace_root, subdir_ignored_path, "2");

    let tree2 = test_workspace.snapshot()?;
    let files2 = tree2
        .entries()
        .map(|(name, _value)| name)
        .collect::<Vec<_>>()
        .block_on();
    assert_eq!(
        files2,
        to_owned_path_vec(&[
            gitignore_path,
            added_path,
            subdir_modified_path,
            modified_path,
        ])
    );
    Ok(())
}

#[test]
fn test_gitignores_walk() -> TestResult {
    // Tests that .gitignore files are respected.

    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let gitignore_path = repo_path(".gitignore");
    let ignored_path = repo_path("ignore_dir/file");
    let subdir_not_ignored_path = repo_path("subdir/ignore_dir/file");

    let nested_gitignore_path = repo_path("nested/dir/.gitignore");
    let nested_ignored_path = repo_path("nested/dir/ignored");
    let also_ignored_path = repo_path("nested/dir/also_ignored");
    let nested_path = repo_path("nested/dir/ignore_dir");

    testutils::write_working_copy_file(
        &workspace_root,
        gitignore_path,
        "/ignore_dir\n/**/also_ignored",
    );
    testutils::write_working_copy_file(&workspace_root, ignored_path, "1");
    testutils::write_working_copy_file(&workspace_root, subdir_not_ignored_path, "1");

    testutils::write_working_copy_file(&workspace_root, nested_gitignore_path, "/ignored\n");
    testutils::write_working_copy_file(&workspace_root, nested_ignored_path, "2");
    testutils::write_working_copy_file(&workspace_root, also_ignored_path, "2");
    testutils::write_working_copy_file(&workspace_root, nested_path, "2");

    let tree1 = test_workspace.snapshot()?;
    let files1 = tree1
        .entries()
        .map(|(name, _value)| name)
        .collect::<Vec<_>>()
        .block_on();
    assert_eq!(
        files1,
        to_owned_path_vec(&[
            gitignore_path,
            nested_gitignore_path,
            nested_path,
            subdir_not_ignored_path,
        ])
    );
    Ok(())
}

#[test]
fn test_gitignores_in_ignored_dir() -> TestResult {
    // Tests that .gitignore files in an ignored directory are ignored, i.e. that
    // they cannot override the ignores from the parent

    let mut test_workspace = TestWorkspace::init();
    let op_id = test_workspace.repo.op_id().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let gitignore_path = repo_path(".gitignore");
    let nested_gitignore_path = repo_path("ignored/.gitignore");
    let ignored_path = repo_path("ignored/file");

    let tree1 = create_tree(&test_workspace.repo, &[(gitignore_path, "ignored\n")]);
    let commit1 = commit_with_tree(test_workspace.repo.store(), tree1.clone());
    let ws = &mut test_workspace.workspace;
    ws.check_out(op_id.clone(), None, &commit1).block_on()?;

    testutils::write_working_copy_file(&workspace_root, nested_gitignore_path, "!file\n");
    testutils::write_working_copy_file(&workspace_root, ignored_path, "contents");

    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree1);

    // The nested .gitignore is ignored even if it's tracked
    let tree2 = create_tree(
        &test_workspace.repo,
        &[
            (gitignore_path, "ignored\n"),
            (nested_gitignore_path, "!file\n"),
        ],
    );
    let commit2 = commit_with_tree(test_workspace.repo.store(), tree2.clone());
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked_ws.locked_wc().reset(&commit2).block_on()?;
    locked_ws
        .finish(OperationId::from_hex("abc123"))
        .block_on()?;

    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree2);
    Ok(())
}

#[test]
fn test_gitignores_checkout_never_overwrites_ignored() -> TestResult {
    // Tests that a .gitignore'd file doesn't get overwritten if check out a commit
    // where the file is tracked.

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Write an ignored file called "modified" to disk
    let gitignore_path = repo_path(".gitignore");
    testutils::write_working_copy_file(&workspace_root, gitignore_path, "modified\n");
    let modified_path = repo_path("modified");
    testutils::write_working_copy_file(&workspace_root, modified_path, "garbage");

    // Create a tree that adds the same file but with different contents
    let tree = create_tree(repo, &[(modified_path, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Now check out the tree that adds the file "modified" with contents
    // "contents". The exiting contents ("garbage") shouldn't be replaced in the
    // working copy.
    let ws = &mut test_workspace.workspace;
    assert!(
        ws.check_out(repo.op_id().clone(), None, &commit)
            .block_on()
            .is_ok()
    );

    // Check that the old contents are in the working copy
    let path = workspace_root.join("modified");
    assert!(path.is_file());
    assert_eq!(std::fs::read(&path)?, b"garbage");
    Ok(())
}

#[test]
fn test_gitignores_ignored_directory_already_tracked() -> TestResult {
    // Tests that a .gitignore'd directory that already has a tracked file in it
    // does not get removed when snapshotting the working directory.

    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let repo = test_workspace.repo.clone();

    let gitignore_path = repo_path(".gitignore");
    let unchanged_normal_path = repo_path("ignored/unchanged_normal");
    let modified_normal_path = repo_path("ignored/modified_normal");
    let deleted_normal_path = repo_path("ignored/deleted_normal");
    let unchanged_executable_path = repo_path("ignored/unchanged_executable");
    let modified_executable_path = repo_path("ignored/modified_executable");
    let deleted_executable_path = repo_path("ignored/deleted_executable");
    let unchanged_symlink_path = repo_path("ignored/unchanged_symlink");
    let modified_symlink_path = repo_path("ignored/modified_symlink");
    let deleted_symlink_path = repo_path("ignored/deleted_symlink");
    let first_nested_path = repo_path("ignored/a/shared");
    let second_nested_path = repo_path("ignored/b/shared");
    let tree = create_tree_with(&repo, |builder| {
        builder.file(gitignore_path, "/ignored/\n");
        builder.file(first_nested_path, "first");
        builder.file(second_nested_path, "second");
        builder.file(unchanged_normal_path, "contents");
        builder.file(modified_normal_path, "contents");
        builder.file(deleted_normal_path, "contents");
        builder
            .file(unchanged_executable_path, "contents")
            .executable(true);
        builder
            .file(modified_executable_path, "contents")
            .executable(true);
        builder
            .file(deleted_executable_path, "contents")
            .executable(true);
        builder.symlink(unchanged_symlink_path, "contents");
        builder.symlink(modified_symlink_path, "contents");
        builder.symlink(deleted_symlink_path, "contents");
    });
    let commit = commit_with_tree(repo.store(), tree);

    // Check out the tree with the files in `ignored/`
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // Make some changes inside the ignored directory and check that they are
    // detected when we snapshot. The files that are still there should not be
    // deleted from the resulting tree.
    std::fs::write(
        modified_normal_path.to_fs_path_unchecked(&workspace_root),
        "modified",
    )?;
    std::fs::remove_file(deleted_normal_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::write(
        modified_executable_path.to_fs_path_unchecked(&workspace_root),
        "modified",
    )?;
    std::fs::remove_file(deleted_executable_path.to_fs_path_unchecked(&workspace_root))?;
    let fs_path = modified_symlink_path.to_fs_path_unchecked(&workspace_root);
    std::fs::remove_file(&fs_path)?;
    if check_symlink_support().unwrap_or(false) {
        symlink_file("modified", &fs_path)?;
    } else {
        std::fs::write(fs_path, "modified")?;
    }
    std::fs::remove_file(deleted_symlink_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::write(
        first_nested_path.to_fs_path_unchecked(&workspace_root),
        "updated",
    )?;
    std::fs::write(
        second_nested_path.to_fs_path_unchecked(&workspace_root),
        "first",
    )?;
    let visited = std::sync::Mutex::new(Vec::new());
    let record = |path: &RepoPath| visited.lock().unwrap().push(path.to_owned());
    let (new_tree, _) = test_workspace.snapshot_with_options(&SnapshotOptions {
        progress: Some(&record),
        ..empty_snapshot_options()
    })?;
    let paths = visited.into_inner().unwrap();
    for tracked in [first_nested_path, second_nested_path, modified_normal_path] {
        assert_eq!(
            paths.iter().filter(|path| path.as_ref() == tracked).count(),
            1
        );
    }
    let expected_tree = create_tree_with(&repo, |builder| {
        builder.file(gitignore_path, "/ignored/\n");
        builder.file(first_nested_path, "updated");
        builder.file(second_nested_path, "first");
        builder.file(unchanged_normal_path, "contents");
        builder.file(modified_normal_path, "modified");
        builder
            .file(unchanged_executable_path, "contents")
            .executable(true);
        builder
            .file(modified_executable_path, "modified")
            .executable(true);
        builder.symlink(unchanged_symlink_path, "contents");
        builder.symlink(modified_symlink_path, "modified");
    });
    assert_tree_eq!(new_tree, expected_tree);
    Ok(())
}

#[test]
fn test_dotgit_ignored() -> TestResult {
    // Tests that .git directories and files are always ignored (we could accept
    // them if the backend is not git).

    let mut test_workspace = TestWorkspace::init();
    let store = test_workspace.repo.store().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Test with a .git/ directory (with a file in, since we don't write empty
    // trees)
    let dotgit_path = workspace_root.join(".git");
    std::fs::create_dir(&dotgit_path)?;
    testutils::write_working_copy_file(&workspace_root, repo_path(".git/file"), "contents");
    let new_tree = test_workspace.snapshot()?;
    let empty_tree = store.empty_merged_tree();
    assert_tree_eq!(new_tree, empty_tree);
    std::fs::remove_dir_all(&dotgit_path)?;

    // Test with a .git file
    testutils::write_working_copy_file(&workspace_root, repo_path(".git"), "contents");
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, empty_tree);
    std::fs::remove_file(workspace_root.join(".git"))?;

    // Test a nested repository foo/ containing .git and f.
    let foo_path = workspace_root.join("foo");
    std::fs::create_dir(&foo_path)?;
    testutils::write_working_copy_file(&workspace_root, repo_path("foo/.git"), "");
    testutils::write_working_copy_file(&workspace_root, repo_path("foo/f"), "contents");
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, empty_tree);
    std::fs::remove_dir_all(&foo_path)?;
    Ok(())
}

#[test_case(".GIT", ".git"; "git")]
#[test_case(".JJ", ".jj"; "jj")]
#[test_case(".KK", ".kk"; "kk")]
#[test_case(".KK", ".kk"; "kk unicode alias")]
fn test_nested_repo_ignored_icase_fs(marker: &str, reserved: &str) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let nested = workspace_root.join("nested");
    std::fs::create_dir_all(nested.join(marker))?;
    std::fs::write(nested.join("file"), "contents")?;

    let new_tree = test_workspace.snapshot()?;
    if nested.join(reserved).exists() {
        assert_tree_eq!(new_tree, test_workspace.repo.store().empty_merged_tree());
    } else {
        assert_ne!(
            *new_tree.tree_ids(),
            test_workspace.repo.store().empty_merged_tree_id()
        );
    }
    Ok(())
}

#[test_case(".git"; "git")]
#[test_case(".kk"; "kk")]
#[test_case(".jj"; "jj")]
fn test_tracked_directory_becoming_nested_repository_is_removed(marker: &str) -> TestResult {
    let mut workspace = TestWorkspace::init();
    let root = workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(root.join("nested"))?;
    std::fs::write(root.join("nested/file"), "tracked contents")?;
    assert!(
        workspace
            .snapshot()?
            .path_value(repo_path("nested/file"))
            .block_on()?
            .is_present()
    );

    std::fs::create_dir(root.join("nested").join(marker))?;
    // A nested repository's ignore rules must not be read by the outer scan.
    std::fs::write(root.join("nested/.gitignore"), [0xff])?;
    let tree = workspace.snapshot()?;
    assert_tree_eq!(tree, workspace.repo.store().empty_merged_tree());
    Ok(())
}

#[test_case(""; "ignore nothing")]
#[test_case("/*\n"; "ignore all")]
fn test_git_submodule(gitignore_content: &str) -> TestResult {
    // Tests that git submodules are ignored.

    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = test_workspace.repo.clone();
    let store = repo.store().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let base_ignores = GitIgnoreFile::empty().chain(
        RepoPath::root(),
        Path::new(""),
        gitignore_content.as_bytes(),
    )?;
    let snapshot_options = SnapshotOptions {
        base_ignores,
        ..empty_snapshot_options()
    };
    let mut tx = repo.start_transaction();

    // Add files in sub directory. Sub directories are traversed differently
    // depending on .gitignore. #5246
    let added_path = repo_path("sub/added");
    let submodule_path = repo_path("sub/module");
    let added_submodule_path = repo_path("sub/module/added");

    let mut tree_builder = MergedTreeBuilder::new(store.empty_merged_tree());

    tree_builder.set_or_remove(
        added_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(repo.store(), added_path, "added\n"),
            executable: false,
            copy_id: CopyId::new(vec![]),
        }),
    );

    let submodule_id1 = write_random_commit(tx.repo_mut()).id().clone();

    tree_builder.set_or_remove(
        submodule_path.to_owned(),
        Some(TreeValue::GitSubmodule(submodule_id1)),
    );

    let tree_id1 = tree_builder.write_tree().block_on()?;
    let commit1 = commit_with_tree(repo.store(), tree_id1.clone());

    let mut tree_builder = MergedTreeBuilder::new(tree_id1.clone());
    let submodule_id2 = write_random_commit(tx.repo_mut()).id().clone();
    tree_builder.set_or_remove(
        submodule_path.to_owned(),
        Some(TreeValue::GitSubmodule(submodule_id2)),
    );
    let tree_id2 = tree_builder.write_tree().block_on()?;
    let commit2 = commit_with_tree(repo.store(), tree_id2.clone());

    // A commit with a file instead of the submodule at the same path
    let mut tree_builder = MergedTreeBuilder::new(store.empty_merged_tree());
    tree_builder.set_or_remove(
        submodule_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(
                repo.store(),
                submodule_path,
                "file with same path as submodule\n",
            ),
            executable: false,
            copy_id: CopyId::new(vec![]),
        }),
    );
    let tree_id3 = tree_builder.write_tree().block_on()?;
    let commit3_file_clash = commit_with_tree(repo.store(), tree_id3.clone());

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    testutils::write_working_copy_file(
        &workspace_root,
        added_submodule_path,
        "i am a file in a submodule\n",
    );

    // Check that the files present in the submodule are not tracked
    // when we snapshot
    let (new_tree, _stats) = test_workspace.snapshot_with_options(&snapshot_options)?;
    assert_tree_eq!(new_tree, tree_id1);

    // Check that the files in the submodule are not deleted
    let file_in_submodule_path = added_submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        file_in_submodule_path.metadata().is_ok(),
        "{file_in_submodule_path:?} should exist"
    );

    // Check out new commit updating the submodule, which shouldn't fail because
    // of existing submodule files
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;

    // Check that the files in the submodule are not deleted
    let file_in_submodule_path = added_submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        file_in_submodule_path.metadata().is_ok(),
        "{file_in_submodule_path:?} should exist"
    );

    // Check that the files present in the submodule are not tracked
    // when we snapshot
    let (new_tree, _stats) = test_workspace.snapshot_with_options(&snapshot_options)?;
    assert_tree_eq!(new_tree, tree_id2);

    // Check out the empty tree, which shouldn't fail
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &store.root_commit().block_on())
        .block_on()?;
    assert_eq!(stats.skipped_files, 0, "Empty tree should checkout cleanly");

    // Start with an empty submodule directory and check out a commit without
    // the submodule
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    std::fs::remove_file(added_submodule_path.to_fs_path_unchecked(&workspace_root))?;
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &store.root_commit().block_on())
        .block_on()?;

    // Check that the empty submodule directory was removed
    let submodule_dir = submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        submodule_dir.metadata().is_err(),
        "{submodule_dir:?} should not exist"
    );

    // Go back to a commit with the submodule
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;

    // Check that the empty submodule directory was created
    let submodule_dir = submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        submodule_dir.metadata().is_ok(),
        "{submodule_dir:?} should exist"
    );
    assert_eq!(stats.skipped_files, 0);

    // Restore submodule contents (pretend that the user did `git submodule update`)
    testutils::write_working_copy_file(
        &workspace_root,
        added_submodule_path,
        "i am a file in a submodule\n",
    );

    // Check that the files in the submodule are not deleted after checking out
    // a commit without the submodule
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &store.root_commit().block_on())
        .block_on()?;
    let file_in_submodule_path = added_submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        file_in_submodule_path.metadata().is_ok(),
        "{file_in_submodule_path:?} should exist"
    );

    // Check that checking out a submodule over an existing directory with the
    // same path does not result in a conflict and that the submodule is still
    // recorded as a submodule in the commit
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.skipped_files, 0);
    let (new_tree, _stats) = test_workspace.snapshot_with_options(&snapshot_options)?;
    assert_tree_eq!(new_tree, tree_id2);

    // Restore submodule contents (pretend that the user did `git submodule update`)
    testutils::write_working_copy_file(
        &workspace_root,
        added_submodule_path,
        "i am a file in a submodule\n",
    );

    // Check out a commit which tries to place a file at the same path
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit3_file_clash)
        .block_on()?;

    // Check that the submodule is not replaced by the file, preserving the
    // user's existing submodule files
    let file_in_submodule_path = added_submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        file_in_submodule_path.metadata().is_ok(),
        "{file_in_submodule_path:?} should exist"
    );
    Ok(())
}

#[test]
fn test_check_out_grouped_removals_and_directory_replacement() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let tree1 = create_tree(
        repo,
        &[
            (repo_path("a/first"), "first"),
            (repo_path("a/second"), "second"),
            (repo_path("a/nested/file"), "nested"),
            (repo_path("b/first"), "first"),
            (repo_path("b/second"), "second"),
            (repo_path("c/nested/first"), "first"),
            (repo_path("c/nested/second"), "second"),
            (repo_path("keep"), "keep"),
        ],
    );
    let tree2 = create_tree(
        repo,
        &[(repo_path("a"), "replacement"), (repo_path("keep"), "keep")],
    );
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    std::fs::write(workspace_root.join("b/untracked"), "leave me")?;

    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.skipped_files, 0);
    assert_eq!(std::fs::read(workspace_root.join("a"))?, b"replacement");
    assert_eq!(std::fs::read(workspace_root.join("keep"))?, b"keep");
    assert_eq!(
        std::fs::read(workspace_root.join("b/untracked"))?,
        b"leave me"
    );
    assert!(!workspace_root.join("b/first").exists());
    assert!(!workspace_root.join("b/second").exists());
    assert!(!workspace_root.join("c").exists());
    Ok(())
}

#[test]
fn test_check_out_reserved_hard_link_after_removals() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let tree1 = create_tree(
        repo,
        &[
            (repo_path("a/first"), "first"),
            (repo_path("a/second"), "second"),
        ],
    );
    let tree2 = create_tree(repo, &[(repo_path("a/z_alias"), "replacement")]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    let reserved = workspace_root.join("a/.git");
    let alias = workspace_root.join("a/z_alias");
    std::fs::write(&reserved, "protected")?;
    std::fs::hard_link(&reserved, &alias)?;

    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    assert!(!workspace_root.join("a/first").exists());
    assert!(!workspace_root.join("a/second").exists());
    assert_eq!(std::fs::read(&reserved)?, b"protected");
    assert_eq!(std::fs::read(&alias)?, b"protected");
    Ok(())
}

#[test]
fn test_check_out_existing_file_cannot_be_removed() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path("file");
    let tree1 = create_tree(repo, &[(file_path, "0")]);
    let tree2 = create_tree(repo, &[(file_path, "1")]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    // Make the parent directory readonly.
    let writable_dir_perm = workspace_root.symlink_metadata()?.permissions();
    let mut readonly_dir_perm = writable_dir_perm.clone();
    readonly_dir_perm.set_readonly(true);

    std::fs::set_permissions(&workspace_root, readonly_dir_perm)?;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    std::fs::set_permissions(&workspace_root, writable_dir_perm)?;

    // TODO: find a way to trigger the error on Windows
    if !cfg!(windows) {
        assert_matches!(
            result,
            Err(CheckoutError::Other { message, .. }) if message.contains("Failed to remove")
        );
    }
    Ok(())
}

#[test]
fn test_check_out_existing_file_replaced_with_directory() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path("file");
    let tree1 = create_tree(repo, &[(file_path, "0")]);
    let tree2 = create_tree(repo, &[(file_path, "1")]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    std::fs::remove_file(file_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::create_dir(file_path.to_fs_path_unchecked(&workspace_root))?;

    // Checkout doesn't fail, but the file should be skipped.
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.skipped_files, 1);
    assert!(file_path.to_fs_path_unchecked(&workspace_root).is_dir());
    Ok(())
}

#[test]
fn test_check_out_existing_directory_symlink() -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Creates a symlink in working directory, and a tree that will add a file
    // under the symlinked directory.
    symlink_dir("..", workspace_root.join("parent"))?;

    // Test two file paths writing to the same directory to ensure that
    // any directory creation optimizations which depend on how
    // `parent/escaped1` behaved don't allow `parent/escaped2` to be
    // created
    let file_path1 = repo_path("parent/escaped1");
    let file_path2 = repo_path("parent/escaped2");
    let tree = create_tree(repo, &[(file_path1, "contents"), (file_path2, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout doesn't fail, but the file should be skipped.
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(stats.skipped_files, 2);

    // Therefore, "../escaped*" paths shouldn't be created.
    assert!(!workspace_root.parent().unwrap().join("escaped1").exists());
    assert!(!workspace_root.parent().unwrap().join("escaped2").exists());
    Ok(())
}

#[test]
fn test_check_out_existing_directory_symlink_icase_fs() -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let is_icase_fs = check_icase_fs(&workspace_root);

    // Creates a symlink in working directory, and a tree that will add a file
    // under the symlinked directory.
    symlink_dir("..", workspace_root.join("parent"))?;

    let file_path1 = repo_path("PARENT/escaped1");
    let file_path2 = repo_path("PARENT/escaped2");
    let tree = create_tree(repo, &[(file_path1, "contents"), (file_path2, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout doesn't fail, but the file should be skipped on icase fs.
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    if is_icase_fs {
        assert_eq!(stats.skipped_files, 2);
    } else {
        assert_eq!(stats.skipped_files, 0);
    }

    // Therefore, "../escaped*" paths shouldn't be created.
    assert!(!workspace_root.parent().unwrap().join("escaped1").exists());
    assert!(!workspace_root.parent().unwrap().join("escaped2").exists());
    Ok(())
}

#[test_case(false; "symlink target does not exist")]
#[test_case(true; "symlink target exists")]
fn test_check_out_existing_file_symlink_icase_fs(victim_exists: bool) -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let is_icase_fs = check_icase_fs(&workspace_root);

    // Creates a symlink in working directory, and a tree that will overwrite
    // the symlink content.
    symlink_file(
        PathBuf::from_iter(["..", "pwned"]),
        workspace_root.join("parent"),
    )?;
    let victim_file_path = workspace_root.parent().unwrap().join("pwned");
    if victim_exists {
        std::fs::write(&victim_file_path, "old")?;
    }
    assert_eq!(workspace_root.join("parent").exists(), victim_exists);

    let file_path = repo_path("PARENT");
    let tree = create_tree(repo, &[(file_path, "bad")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout doesn't fail, but the file should be skipped on icase fs.
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    if is_icase_fs {
        assert_eq!(stats.skipped_files, 1);
    } else {
        assert_eq!(stats.skipped_files, 0);
    }

    // Therefore, "../pwned" shouldn't be updated.
    if victim_exists {
        assert_eq!(std::fs::read(&victim_file_path)?, b"old");
    } else {
        assert!(!victim_file_path.exists());
    }
    Ok(())
}

#[test]
fn test_check_out_file_removal_over_existing_directory_symlink() -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path("parent/escaped");
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Check out "parent/escaped".
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    // Pretend that "parent" was a symlink, which might be created by
    // e.g. checking out "PARENT" on case-insensitive fs. The file
    // "parent/escaped" would be skipped in that case.
    std::fs::remove_file(file_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::remove_dir(workspace_root.join("parent"))?;
    symlink_dir("..", workspace_root.join("parent"))?;
    let victim_file_path = workspace_root.parent().unwrap().join("escaped");
    std::fs::write(&victim_file_path, "")?;
    assert!(file_path.to_fs_path_unchecked(&workspace_root).exists());

    // Check out empty tree, which tries to remove "parent/escaped".
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.skipped_files, 1);

    // "../escaped" shouldn't be removed.
    assert!(victim_file_path.exists());
    Ok(())
}

#[test_case(".git"; "reserved .git dir")]
#[test_case(".jj"; "reserved .jj dir")]
#[test_case(".kk"; "reserved .kk dir")]
#[test_case("symlink"; "looped")]
#[test_case("unknown"; "dead")]
#[cfg_attr(windows, ignore = "Windows impl follows symlink")] // FIXME
fn test_check_out_symlink_unusual_target(link_target: &str) -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;

    let symlink_path = repo_path("symlink");
    let symlink_disk_path = symlink_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree_with(repo, |builder| {
        builder.symlink(symlink_path, link_target);
    });
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Check out tree containing symlink
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    assert_eq!(stats.added_files, 1);

    // Symlink should be created
    assert_eq!(symlink_disk_path.read_link()?.as_os_str(), link_target);

    // Check out empty tree
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.removed_files, 1);

    // Symlink should be deleted
    assert_matches!(
        symlink_disk_path.symlink_metadata().map_err(|e| e.kind()),
        Err(io::ErrorKind::NotFound)
    );
    Ok(())
}

#[test_case("../pwned"; "escape from root")]
#[test_case("sub/../../pwned"; "escape from sub dir")]
fn test_check_out_malformed_file_path(file_path_str: &str) {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path(file_path_str);
    let tree = create_tree(repo, &[(file_path, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout should fail
    let ws = &mut test_workspace.workspace;
    let result = ws.check_out(repo.op_id().clone(), None, &commit).block_on();
    assert_matches!(result, Err(CheckoutError::InvalidRepoPath(_)));

    // Therefore, "pwned" file shouldn't be created.
    assert!(!workspace_root.join(file_path_str).exists());
    assert!(!workspace_root.parent().unwrap().join("pwned").exists());
}

#[test_case(r"sub\..\../pwned"; "path separator")]
#[test_case("d:/pwned"; "drive letter")]
fn test_check_out_malformed_file_path_windows(file_path_str: &str) {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path(file_path_str);
    let tree = create_tree(repo, &[(file_path, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout should fail on Windows
    let ws = &mut test_workspace.workspace;
    let result = ws.check_out(repo.op_id().clone(), None, &commit).block_on();
    if cfg!(windows) {
        assert_matches!(result, Err(CheckoutError::InvalidRepoPath(_)));
    } else {
        assert_matches!(result, Ok(_));
    }

    // Therefore, "pwned" file shouldn't be created.
    if cfg!(windows) {
        assert!(!workspace_root.join(file_path_str).exists());
    }
    assert!(!workspace_root.parent().unwrap().join("pwned").exists());
}

#[test_case(".git"; "root .git file")]
#[test_case(".jj"; "root .jj file")]
#[test_case(".kk"; "root .kk file")]
#[test_case(".git/pwned"; "root .git dir")]
#[test_case(".jj/pwned"; "root .jj dir")]
#[test_case(".kk/pwned"; "root .kk dir")]
#[test_case("sub/.git"; "sub .git file")]
#[test_case("sub/.jj"; "sub .jj file")]
#[test_case("sub/.kk"; "sub .kk file")]
#[test_case("sub/.git/pwned"; "sub .git dir")]
#[test_case("sub/.jj/pwned"; "sub .jj dir")]
#[test_case("sub/.kk/pwned"; "sub .kk dir")]
fn test_check_out_reserved_file_path(file_path_str: &str) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;

    let file_path = repo_path(file_path_str);
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));

    // Therefore, "pwned" file shouldn't be created.
    if ![".git", ".kk"].contains(&file_path_str) {
        assert!(!disk_path.exists());
    }
    assert!(!workspace_root.join(".git").join("pwned").exists());
    assert!(!workspace_root.join(".kk").join("pwned").exists());
    assert!(!workspace_root.join(".jj").join("pwned").exists());
    assert!(!workspace_root.join("sub").join(".git").exists());
    assert!(!workspace_root.join("sub").join(".kk").exists());
    assert!(!workspace_root.join("sub").join(".jj").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    if ![".git", ".kk"].contains(&file_path_str) {
        std::fs::create_dir_all(disk_path.parent().unwrap())?;
        std::fs::write(&disk_path, "")?;
    }

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));

    // The existing file shouldn't be removed.
    assert!(disk_path.exists());
    Ok(())
}

#[test_case(".Git/pwned"; "root .git dir")]
#[test_case(".jJ/pwned"; "root .jj dir")]
#[test_case(".kK/pwned"; "root .kk dir")]
#[test_case("sub/.GIt"; "sub .git file")]
#[test_case("sub/.JJ"; "sub .jj file")]
#[test_case("sub/.KK"; "sub .kk file")]
#[test_case("sub/.gIT/pwned"; "sub .git dir")]
#[test_case("sub/.Jj/pwned"; "sub .jj dir")]
#[test_case("sub/.Kk/pwned"; "sub .kk dir")]
fn test_check_out_reserved_file_path_icase_fs(file_path_str: &str) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;
    let is_icase_fs = check_icase_fs(&workspace_root);

    let file_path = repo_path(file_path_str);
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail on icase fs.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    if is_icase_fs {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // Therefore, "pwned" file shouldn't be created.
    if is_icase_fs {
        assert!(!disk_path.exists());
    }
    assert!(!workspace_root.join(".git").join("pwned").exists());
    assert!(!workspace_root.join(".kk").join("pwned").exists());
    assert!(!workspace_root.join(".jj").join("pwned").exists());
    assert!(!workspace_root.join("sub").join(".git").exists());
    assert!(!workspace_root.join("sub").join(".kk").exists());
    assert!(!workspace_root.join("sub").join(".jj").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    std::fs::create_dir_all(disk_path.parent().unwrap())?;
    std::fs::write(&disk_path, "")?;

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    if is_icase_fs {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // The existing file shouldn't be removed on icase fs.
    if is_icase_fs {
        assert!(disk_path.exists());
    }
    Ok(())
}

// Here we don't test ignored characters exhaustively because our implementation
// isn't using deny list.
#[test_case("\u{200c}.git/pwned"; "root .git dir")]
#[test_case(".\u{200d}jj/pwned"; "root .jj dir")]
#[test_case(".\u{200d}kk/pwned"; "root .kk dir")]
#[test_case("sub/.g\u{200c}it"; "sub .git file")]
#[test_case("sub/.jj\u{200d}"; "sub .jj file")]
#[test_case("sub/.kk\u{200d}"; "sub .kk file")]
#[test_case("sub/.gi\u{200e}t/pwned"; "sub .git dir")]
#[test_case("sub/.jj\u{200f}/pwned"; "sub .jj dir")]
#[test_case("sub/.kk\u{200f}/pwned"; "sub .kk dir")]
fn test_check_out_reserved_file_path_hfs_plus(file_path_str: &str) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;
    let is_hfs_plus = check_hfs_plus(&workspace_root);

    let file_path = repo_path(file_path_str);
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail on HFS+-like fs.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    if is_hfs_plus {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // Therefore, "pwned" file shouldn't be created.
    if is_hfs_plus {
        assert!(!disk_path.exists());
    }
    assert!(!workspace_root.join(".git").join("pwned").exists());
    assert!(!workspace_root.join(".kk").join("pwned").exists());
    assert!(!workspace_root.join(".jj").join("pwned").exists());
    assert!(!workspace_root.join("sub").join(".git").exists());
    assert!(!workspace_root.join("sub").join(".kk").exists());
    assert!(!workspace_root.join("sub").join(".jj").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    std::fs::create_dir_all(disk_path.parent().unwrap())?;
    std::fs::write(&disk_path, "")?;

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    if is_hfs_plus {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // The existing file shouldn't be removed on HFS+-like fs.
    if is_hfs_plus {
        assert!(disk_path.exists());
    }
    Ok(())
}

#[test_case(".git/pwned", &["GIT~1/pwned", "GI2837~1/pwned"]; "root .git dir short name")]
#[test_case(".jj/pwned", &["JJ~1/pwned", "JJ2E09~1/pwned"]; "root .jj dir short name")]
#[test_case(".kk/pwned", &["KK~1/pwned", "KK2E09~1/pwned"]; "root .kk dir short name")]
#[test_case(".git/pwned", &[".GIT./pwned"]; "root .git dir trailing dots")]
#[test_case(".jj/pwned", &[".JJ../pwned"]; "root .jj dir trailing dots")]
#[test_case(".kk/pwned", &[".KK../pwned"]; "root .kk dir trailing dots")]
#[test_case("sub/.git", &["sub/.GIT.."]; "sub .git file trailing dots")]
#[test_case("sub/.jj", &["sub/.JJ."]; "sub .jj file trailing dots")]
#[test_case("sub/.kk", &["sub/.KK."]; "sub .kk file trailing dots")]
// TODO: Add more weird patterns?
// - https://en.wikipedia.org/wiki/8.3_filename
// - See is_ntfs_dotgit() of Git and pathauditor of Mercurial
fn test_check_out_reserved_file_path_vfat(
    vfat_path_str: &str,
    file_path_strs: &[&str],
) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;
    let is_vfat = check_vfat(&workspace_root);

    let vfat_disk_path = workspace_root.join(vfat_path_str);
    let file_paths = file_path_strs.iter().map(|&s| repo_path(s)).collect_vec();
    let tree1 = create_tree_with(repo, |builder| {
        for path in file_paths {
            builder.file(path, "contents");
        }
    });
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail on VFAT-like fs.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    if is_vfat {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // Therefore, "pwned" file shouldn't be created.
    if is_vfat {
        assert!(!vfat_disk_path.exists());
    }
    assert!(!workspace_root.join(".git").join("pwned").exists());
    assert!(!workspace_root.join(".kk").join("pwned").exists());
    assert!(!workspace_root.join(".jj").join("pwned").exists());
    assert!(!workspace_root.join("sub").join(".git").exists());
    assert!(!workspace_root.join("sub").join(".kk").exists());
    assert!(!workspace_root.join("sub").join(".jj").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    if is_vfat {
        std::fs::create_dir_all(vfat_disk_path.parent().unwrap())?;
        std::fs::write(&vfat_disk_path, "")?;
    }

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    if is_vfat {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // The existing file shouldn't be removed on VFAT-like fs.
    if is_vfat {
        assert!(vfat_disk_path.exists());
    }
    Ok(())
}

#[test_case(".git"; "root .git file")]
#[test_case(".git/pwned"; "root .git dir")]
fn test_check_out_reserved_file_path_dot_git_symlink(file_path_str: &str) -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Create symlink .git -> ../git-repo
    let git_repo_dir = test_workspace.env.root().join("git-repo");
    let dot_git_path = workspace_root.join(".git");
    std::fs::create_dir(&git_repo_dir)?;
    symlink_dir(&git_repo_dir, &dot_git_path)?;
    assert!(dot_git_path.exists());

    let file_path = repo_path(file_path_str);
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));

    // Therefore, "pwned" file shouldn't be created.
    assert!(!git_repo_dir.join("pwned").exists());
    assert!(!dot_git_path.join("pwned").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    if file_path_str != ".git" {
        std::fs::write(&disk_path, "")?;
    }

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));

    // The existing file shouldn't be removed.
    assert!(disk_path.exists());
    Ok(())
}

#[test]
fn test_replace_fsmonitor_settings() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let modified_path = repo_path("modified");
    let deleted_path = repo_path("deleted");
    let unreported_path = repo_path("unreported");
    let added_path = repo_path("nested/added");
    for path in [modified_path, deleted_path, unreported_path] {
        testutils::write_working_copy_file(&workspace_root, path, "old\n");
    }
    test_workspace.snapshot()?;
    testutils::write_working_copy_file(&workspace_root, modified_path, "modified\n");
    std::fs::remove_file(deleted_path.to_fs_path(&workspace_root)?)?;
    testutils::write_working_copy_file(&workspace_root, unreported_path, "unreported change\n");
    testutils::write_working_copy_file(&workspace_root, added_path, "added\n");

    let injected_settings = FsmonitorSettings::Test {
        changed_files: [modified_path, deleted_path, added_path]
            .map(|path| path.to_fs_path_unchecked(Path::new("")))
            .to_vec(),
    };
    let mut locked_wc = test_workspace
        .workspace
        .working_copy()
        .start_mutation()
        .block_on()?;
    let old_settings = locked_wc
        .downcast_mut::<LockedLocalWorkingCopy>()
        .unwrap()
        .replace_fsmonitor_settings(injected_settings.clone());
    assert_eq!(old_settings, FsmonitorSettings::None);

    // The already-loaded tree state must use the injected list for additions,
    // modifications, and deletions, leaving unreported changes untouched.
    let expected_tree = create_tree(
        &repo,
        &[
            (modified_path, "modified\n"),
            (unreported_path, "old\n"),
            (added_path, "added\n"),
        ],
    );
    let (tree, _) = locked_wc.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(tree, expected_tree);

    // Starting another mutation reloads the tree state from the working copy's
    // settings, which must also retain the injected monitor.
    let wc = locked_wc.finish(repo.op_id().clone()).block_on()?;
    let mut locked_wc = wc.start_mutation().block_on()?;
    let (tree, _) = locked_wc.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(tree, expected_tree);

    let replaced_settings = locked_wc
        .downcast_mut::<LockedLocalWorkingCopy>()
        .unwrap()
        .replace_fsmonitor_settings(old_settings);
    assert_eq!(replaced_settings, injected_settings);

    // Restoring the previous monitor resumes full scanning and picks up the
    // change omitted from the injected list.
    let expected_tree = create_tree(
        &repo,
        &[
            (modified_path, "modified\n"),
            (unreported_path, "unreported change\n"),
            (added_path, "added\n"),
        ],
    );
    let (tree, _) = locked_wc.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(tree, expected_tree);
    locked_wc.finish(repo.op_id().clone()).block_on()?;
    Ok(())
}

#[test]
fn test_fsmonitor() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let workspace_root = test_repo.env.root().join("workspace");
    let state_path = test_repo.env.root().join("state");
    std::fs::create_dir(&workspace_root)?;
    std::fs::create_dir(&state_path)?;
    let tree_state_settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    TreeState::init(
        repo.store().clone(),
        workspace_root.clone(),
        state_path.clone(),
        &tree_state_settings,
    )?;
    // Seed the tree state with a clock from an earlier monitor query.
    let tree_state_path = state_path.join("tree_state");
    let old_watchman_clock = working_copy_proto::WatchmanClock {
        watchman_clock: Some(
            working_copy_proto::watchman_clock::WatchmanClock::StringClock("c:1:1".to_string()),
        ),
    };
    let mut proto = working_copy_proto::TreeState::decode(
        crate::read_tree_state(&tree_state_path)?.as_slice(),
    )?;
    proto.watchman_clock = Some(old_watchman_clock.clone());
    std::fs::write(&tree_state_path, proto.encode_to_vec())?;

    let foo_path = repo_path("foo");
    let bar_path = repo_path("bar");
    let nested_path = repo_path("path/to/nested");
    testutils::write_working_copy_file(&workspace_root, foo_path, "foo\n");
    testutils::write_working_copy_file(&workspace_root, bar_path, "bar\n");
    testutils::write_working_copy_file(&workspace_root, nested_path, "nested\n");

    let ignored_path = repo_path("path/to/ignored");
    let gitignore_path = repo_path("path/.gitignore");
    testutils::write_working_copy_file(&workspace_root, ignored_path, "ignored\n");
    testutils::write_working_copy_file(&workspace_root, gitignore_path, "to/ignored\n");

    let snapshot = |paths: &[&RepoPath]| {
        let changed_files = paths
            .iter()
            .map(|p| p.to_fs_path_unchecked(Path::new("")))
            .collect();
        let settings = TreeStateSettings {
            fsmonitor_settings: FsmonitorSettings::Test { changed_files },
            ..tree_state_settings.clone()
        };
        let mut tree_state = TreeState::load(
            repo.store().clone(),
            workspace_root.clone(),
            state_path.clone(),
            &settings,
        )
        .unwrap();
        let (is_dirty, _) = tree_state
            .snapshot(&empty_snapshot_options())
            .block_on()
            .unwrap();
        (is_dirty, tree_state)
    };

    let (is_dirty, mut tree_state) = snapshot(&[]);
    // An empty response should not require saving the tree state.
    assert!(!is_dirty);
    assert_tree_eq!(*tree_state.current_tree(), repo.store().empty_merged_tree());
    // Saving explicitly verifies that the in-memory clock was retained.
    tree_state.save()?;
    let proto = working_copy_proto::TreeState::decode(
        crate::read_tree_state(&tree_state_path)?.as_slice(),
    )?;
    assert_eq!(proto.watchman_clock, Some(old_watchman_clock));

    let (_, tree_state) = snapshot(&[foo_path]);
    insta::assert_snapshot!(testutils::dump_tree(tree_state.current_tree()), @r#"
    merged tree (sides: 1)
      tree 2a5341b103917cfdb48a
        file "foo" (e99c2057c15160add351): "foo\n"
    "#);

    let (_, mut tree_state) = snapshot(&[foo_path, bar_path, nested_path, ignored_path]);
    insta::assert_snapshot!(testutils::dump_tree(tree_state.current_tree()), @r#"
    merged tree (sides: 1)
      tree 1c5c336421714b1df7bb
        file "bar" (94cc973e7e1aefb7eff6): "bar\n"
        file "foo" (e99c2057c15160add351): "foo\n"
        file "path/to/nested" (6209060941cd770c8d46): "nested\n"
    "#);
    tree_state.save()?;

    testutils::write_working_copy_file(&workspace_root, foo_path, "updated foo\n");
    testutils::write_working_copy_file(&workspace_root, bar_path, "updated bar\n");
    let (_, tree_state) = snapshot(&[foo_path]);
    insta::assert_snapshot!(testutils::dump_tree(tree_state.current_tree()), @r#"
    merged tree (sides: 1)
      tree f653dfa18d0b025bdb9e
        file "bar" (94cc973e7e1aefb7eff6): "bar\n"
        file "foo" (e0fbd106147cc04ccd05): "updated foo\n"
        file "path/to/nested" (6209060941cd770c8d46): "nested\n"
    "#);

    std::fs::remove_file(foo_path.to_fs_path_unchecked(&workspace_root))?;
    let (_, mut tree_state) = snapshot(&[foo_path]);
    insta::assert_snapshot!(testutils::dump_tree(tree_state.current_tree()), @r#"
    merged tree (sides: 1)
      tree b7416fc248a038b920c3
        file "bar" (94cc973e7e1aefb7eff6): "bar\n"
        file "path/to/nested" (6209060941cd770c8d46): "nested\n"
    "#);
    tree_state.save()?;

    let neighbor_path = repo_path("path/to/neighbor");
    testutils::write_working_copy_file(&workspace_root, neighbor_path, "recorded neighbor\n");
    let (_, mut tree_state) = snapshot(&[neighbor_path]);
    tree_state.save()?;

    std::fs::remove_file(nested_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::remove_file(neighbor_path.to_fs_path_unchecked(&workspace_root))?;
    let (_, mut tree_state) = snapshot(&[nested_path]);
    assert_tree_eq!(
        *tree_state.current_tree(),
        create_tree(
            repo,
            &[(bar_path, "bar\n"), (neighbor_path, "recorded neighbor\n")]
        ),
    );
    tree_state.save()?;

    let child_path = repo_path("path/to/neighbor/child");
    testutils::write_working_copy_file(&workspace_root, child_path, "replacement child\n");
    let (_, tree_state) = snapshot(&[neighbor_path, child_path]);
    assert_tree_eq!(
        *tree_state.current_tree(),
        create_tree(
            repo,
            &[(bar_path, "bar\n"), (child_path, "replacement child\n")]
        ),
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test_case("Foo.txt", "foo.txt", None; "full")]
#[test_case("Foo.txt", "foo.txt", Some(&["Foo.txt"]); "old_name_event")]
#[test_case("Foo.txt", "foo.txt", Some(&["foo.txt"]); "new_name_event")]
#[test_case("Foo.txt", "foo.txt", Some(&["Foo.txt", "foo.txt"]); "both_events")]
#[test_case("Å.txt", "å.txt", None; "unicode_full")]
#[test_case("Å.txt", "å.txt", Some(&["å.txt"]); "unicode_new_name_event")]
fn test_snapshot_macos_alias_of_tracked_file(
    old_name: &str,
    new_name: &str,
    changed: Option<&[&str]>,
) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let root = test_repo.env.root().join("workspace");
    let state = test_repo.env.root().join("state");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&state)?;
    let full_scan = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::None,
        ..TreeStateSettings::try_from_user_settings(repo.settings())?
    };
    TreeState::init(repo.store().clone(), root.clone(), state.clone(), &full_scan)?;
    let load = |settings| TreeState::load(repo.store().clone(), root.clone(), state.clone(), settings);
    let old = repo_path(old_name);
    let new = repo_path(new_name);
    testutils::write_working_copy_file(&root, old, "original\n");
    let mut original = load(&full_scan)?;
    original.snapshot(&empty_snapshot_options()).block_on()?;
    original.save()?;

    if !root.join(new_name).exists() {
        // A case-sensitive volume keeps both spellings when both exist.
        testutils::write_working_copy_file(&root, new, "second file\n");
        let mut snapshot = load(&full_scan)?;
        snapshot.snapshot(&empty_snapshot_options()).block_on()?;
        assert_tree_eq!(
            *snapshot.current_tree(),
            create_tree(repo, &[(old, "original\n"), (new, "second file\n")]),
        );
        return Ok(());
    }

    std::fs::rename(root.join(old_name), root.join("intermediate.txt"))?;
    std::fs::rename(root.join("intermediate.txt"), root.join(new_name))?;
    let scan = TreeStateSettings {
        fsmonitor_settings: changed.map_or(FsmonitorSettings::None, |paths| {
            FsmonitorSettings::Test {
                changed_files: paths.iter().map(PathBuf::from).collect(),
            }
        }),
        ..full_scan.clone()
    };
    let mut snapshot = load(&scan)?;
    snapshot.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(*snapshot.current_tree(), *original.current_tree());
    assert!(snapshot.file_states().contains_path(old));
    assert!(!snapshot.file_states().contains_path(new));
    snapshot.save()?;

    testutils::write_working_copy_file(&root, new, "different contents\n");
    let mut snapshot = load(&scan)?;
    snapshot.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(
        *snapshot.current_tree(),
        create_tree(repo, &[(old, "different contents\n")]),
    );
    assert!(!snapshot.file_states().contains_path(new));
    assert_eq!(std::fs::read_dir(&root)?.count(), 1);
    assert_eq!(
        std::fs::read_dir(&root)?.next().unwrap()?.file_name(),
        new_name
    );
    Ok(())
}

#[test]
fn test_checkout_case_only_parent_rename_with_blocked_addition() -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &work.repo;
    let root = work.workspace.workspace_root().to_owned();
    let state_path = work.env.root().join("checkout-alias-state");
    std::fs::create_dir(&state_path)?;
    let settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    let mut state = TreeState::init(repo.store().clone(), root.clone(), state_path, &settings)?;
    let old = repo_path("docs/Ecs/tracked");
    let new = repo_path("Docs/Ecs/tracked");
    let sibling = repo_path("docs/unchanged");
    let occupied = repo_path("occupied");
    let before = create_tree(repo, &[(old, "before"), (sibling, "keep")]);
    let after = create_tree(
        repo,
        &[(new, "after"), (sibling, "keep"), (occupied, "incoming")],
    );

    state.check_out(&before).block_on()?;
    std::fs::write(root.join("occupied"), "untracked")?;
    let stats = state.check_out(&after).block_on()?;
    assert_eq!(stats.skipped_files, 1);
    assert_eq!(std::fs::read(root.join("Docs/Ecs/tracked"))?, b"after");
    assert_eq!(std::fs::read(root.join("occupied"))?, b"untracked");
    state.snapshot(&empty_snapshot_options()).block_on()?;
    let expected = create_tree(
        repo,
        &[(new, "after"), (sibling, "keep"), (occupied, "untracked")],
    );
    assert_tree_eq!(*state.current_tree(), expected);

    // An exact-path monitor from an older writer can record both spellings.
    let duplicate = create_tree(repo, &[(old, "after"), (new, "after"), (sibling, "keep")]);
    state.check_out(&duplicate).block_on()?;
    let retained = create_tree(repo, &[(new, "after"), (sibling, "keep")]);
    let stats = state.check_out(&retained).block_on()?;
    assert_eq!(stats.skipped_files, 0);
    assert_eq!(std::fs::read(root.join("Docs/Ecs/tracked"))?, b"after");
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(*state.current_tree(), retained);
    Ok(())
}

#[test_case(false, false; "full scan")]
#[test_case(true, false; "monitor")]
#[test_case(true, true; "sparse monitor")]
fn test_snapshot_directory_spellings(monitor: bool, sparse: bool) -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &work.repo;
    let root = work.workspace.workspace_root().to_owned();
    let state_path = work.env.root().join("alias-state");
    std::fs::create_dir(&state_path)?;
    let settings = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::None,
        ..TreeStateSettings::try_from_user_settings(repo.settings())?
    };
    let mut state = TreeState::init(
        repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    let upper = repo_path("Docs/Ecs/upper");
    let lower = repo_path("docs/nested/lower");
    let removed = repo_path("docs/removed");
    let tree = create_tree(
        repo,
        &[(upper, "upper"), (lower, "lower"), (removed, "remove")],
    );
    if sparse {
        state
            .set_sparse_patterns(vec![lower.to_owned()])
            .block_on()?;
    }
    state.check_out(&tree).block_on()?;
    state.save()?;

    let disk = if root.join("DOCS/nested/lower").exists() {
        // Force the physical spelling independently of checkout order.
        std::fs::rename(root.join("docs"), root.join("intermediate"))?;
        std::fs::rename(root.join("intermediate"), root.join("Docs"))?;
        "Docs"
    } else {
        "docs"
    };
    let settings = TreeStateSettings {
        fsmonitor_settings: if monitor {
            FsmonitorSettings::Test {
                changed_files: ["nested/lower", "removed", "new"]
                    .map(|name| PathBuf::from(disk).join(name))
                    .to_vec(),
            }
        } else {
            FsmonitorSettings::None
        },
        ..settings
    };
    let load = || {
        TreeState::load(
            repo.store().clone(),
            root.clone(),
            state_path.clone(),
            &settings,
        )
    };
    let mut state = load()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(*state.current_tree(), tree);
    state.save()?;

    std::fs::write(root.join(disk).join("nested/lower"), "edited lower")?;
    let mut expected = vec![(upper, "upper"), (lower, "edited lower")];
    let new_name = format!("{disk}/new");
    if sparse {
        expected.push((removed, "remove"));
    } else {
        std::fs::remove_file(root.join(disk).join("removed"))?;
        std::fs::write(root.join(disk).join("new"), "new")?;
        expected.push((repo_path(&new_name), "new"));
    }

    let mut state = load()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(*state.current_tree(), create_tree(repo, &expected));
    state.save()?;
    if monitor && !sparse {
        std::fs::remove_dir_all(root.join(disk))?;
        let removed_dir = TreeStateSettings {
            fsmonitor_settings: FsmonitorSettings::Test {
                // Watchman reports deleted leaves using their last physical spelling.
                changed_files: ["Ecs/upper", "nested/lower", "new"]
                    .map(|name| PathBuf::from(disk).join(name))
                    .to_vec(),
            },
            ..settings
        };
        let mut state = TreeState::load(repo.store().clone(), root, state_path, &removed_dir)?;
        state.snapshot(&empty_snapshot_options()).block_on()?;
        let remaining = if disk == "Docs" {
            vec![]
        } else {
            vec![(upper, "upper")]
        };
        assert_tree_eq!(*state.current_tree(), create_tree(repo, &remaining));
    }
    Ok(())
}

#[test]
fn track_ignored_with_flag_and_fsmonitor() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let workspace_root = test_repo.env.root().join("workspace");
    let state_path = test_repo.env.root().join("state");
    std::fs::create_dir(&workspace_root)?;
    std::fs::create_dir(&state_path)?;
    let tree_state_settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    TreeState::init(
        repo.store().clone(),
        workspace_root.clone(),
        state_path.clone(),
        &tree_state_settings,
    )?;

    let ignored_path = repo_path("file.ignored");
    let gitignore_path = repo_path(".gitignore");
    testutils::write_working_copy_file(&workspace_root, ignored_path, "contents\n");
    testutils::write_working_copy_file(&workspace_root, gitignore_path, "*.ignored\n");

    let snapshot = |paths: &[&RepoPath], matcher: Option<&FilesMatcher>| {
        let changed_files = paths
            .iter()
            .map(|p| p.to_fs_path_unchecked(Path::new("")))
            .collect();
        let settings = TreeStateSettings {
            fsmonitor_settings: FsmonitorSettings::Test { changed_files },
            ..tree_state_settings.clone()
        };
        let mut tree_state = TreeState::load(
            repo.store().clone(),
            workspace_root.clone(),
            state_path.clone(),
            &settings,
        )
        .unwrap();
        let mut options = empty_snapshot_options();
        if let Some(matcher) = matcher {
            options.force_tracking_matcher = matcher;
        }
        tree_state.snapshot(&options).block_on().unwrap();
        tree_state.save().unwrap();
        tree_state
    };

    let tree_state = snapshot(&[], None);
    assert_tree_eq!(*tree_state.current_tree(), repo.store().empty_merged_tree());

    let tree_state = snapshot(&[ignored_path], None);
    assert_tree_eq!(*tree_state.current_tree(), repo.store().empty_merged_tree());

    // Simulate `jj file track --include-ignored`.
    let force_tracking_matcher = FilesMatcher::new([ignored_path]);
    let tree_state = snapshot(&[], Some(&force_tracking_matcher));

    let expected_tree = create_tree(repo, &[(ignored_path, "contents\n")]);
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);
    Ok(())
}

#[test]
fn fsmonitor_gitignore_rescan_subtree() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let workspace_root = test_repo.env.root().join("workspace");
    let state_path = test_repo.env.root().join("state");
    std::fs::create_dir(&workspace_root)?;
    std::fs::create_dir(&state_path)?;
    let tree_state_settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    TreeState::init(
        repo.store().clone(),
        workspace_root.clone(),
        state_path.clone(),
        &tree_state_settings,
    )?;

    let ignored_path = repo_path("file.ignored");
    let gitignore_path = repo_path(".gitignore");
    testutils::write_working_copy_file(&workspace_root, ignored_path, "contents\n");
    testutils::write_working_copy_file(&workspace_root, gitignore_path, "*.ignored\n");

    let snapshot = |paths: &[&RepoPath]| {
        let changed_files = paths
            .iter()
            .map(|p| p.to_fs_path_unchecked(Path::new("")))
            .collect();
        let settings = TreeStateSettings {
            fsmonitor_settings: FsmonitorSettings::Test { changed_files },
            ..tree_state_settings.clone()
        };
        let mut tree_state = TreeState::load(
            repo.store().clone(),
            workspace_root.clone(),
            state_path.clone(),
            &settings,
        )
        .unwrap();
        tree_state
            .snapshot(&empty_snapshot_options())
            .block_on()
            .unwrap();
        tree_state.save().unwrap();
        tree_state
    };

    let tree_state = snapshot(&[gitignore_path, ignored_path]);
    let expected_tree = create_tree(repo, &[(gitignore_path, "*.ignored\n")]);
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);

    testutils::write_working_copy_file(&workspace_root, gitignore_path, "");
    let tree_state = snapshot(&[gitignore_path]);
    let expected_tree = create_tree(repo, &[(gitignore_path, ""), (ignored_path, "contents\n")]);
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);
    Ok(())
}

#[test]
fn test_snapshot_max_new_file_size() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let small_path = repo_path("small");
    let large_path = repo_path("large");
    let limit: usize = 1024;
    std::fs::write(
        small_path.to_fs_path_unchecked(&workspace_root),
        vec![0; limit],
    )?;
    let options = SnapshotOptions {
        max_new_file_size: limit as u64,
        ..empty_snapshot_options()
    };
    test_workspace
        .snapshot_with_options(&options)
        .expect("files exactly matching the size limit should succeed");
    std::fs::write(
        small_path.to_fs_path_unchecked(&workspace_root),
        vec![0; limit + 1],
    )?;
    let (old_tree, _stats) = test_workspace
        .snapshot_with_options(&options)
        .expect("existing files may grow beyond the size limit");

    // A new file of 1KiB + 1 bytes should be left untracked
    std::fs::write(
        large_path.to_fs_path_unchecked(&workspace_root),
        vec![0; limit + 1],
    )?;
    let (new_tree, stats) = test_workspace
        .snapshot_with_options(&options)
        .expect("snapshot should not fail because of new files beyond the size limit");
    assert_tree_eq!(new_tree, old_tree);
    assert_eq!(
        stats
            .untracked_paths
            .keys()
            .map(AsRef::as_ref)
            .collect_vec(),
        [large_path]
    );
    assert_matches!(
        stats.untracked_paths.values().next().unwrap(),
        UntrackedReason::FileTooLarge { size, .. } if *size == (limit as u64) + 1
    );

    // A file in sub directory should also be caught
    let sub_large_path = repo_path("sub/large");
    std::fs::create_dir(
        sub_large_path
            .parent()
            .unwrap()
            .to_fs_path_unchecked(&workspace_root),
    )?;
    std::fs::rename(
        large_path.to_fs_path_unchecked(&workspace_root),
        sub_large_path.to_fs_path_unchecked(&workspace_root),
    )?;
    let (new_tree, stats) = test_workspace
        .snapshot_with_options(&options)
        .expect("snapshot should not fail because of new files beyond the size limit");
    assert_tree_eq!(new_tree, old_tree);
    assert_eq!(
        stats
            .untracked_paths
            .keys()
            .map(AsRef::as_ref)
            .collect_vec(),
        [sub_large_path]
    );
    assert_matches!(
        stats.untracked_paths.values().next().unwrap(),
        UntrackedReason::FileTooLarge { .. }
    );
    Ok(())
}

#[test]
fn test_snapshot_symlink_use_forward_slash() -> TestResult {
    if !file_util::check_symlink_support()? {
        eprintln!("Symlink not supported. Skip the test.");
    }
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let target = repo_path("target/link/target.txt");
    let target_path = target.to_fs_path(&workspace_root)?;
    std::fs::create_dir_all(target_path.parent().unwrap())?;
    std::fs::write(&target_path, "a\n")?;
    let link = repo_path("link/link.txt");
    let link_path = link.to_fs_path(&workspace_root)?;
    let link_contents = "../target/link/target.txt";
    std::fs::create_dir_all(link_path.parent().unwrap())?;
    symlink_file(link_contents, link_path)?;

    let tree = test_workspace
        .snapshot()
        .expect("Snapshot with symlink should succeed.");
    let tree_value = tree
        .path_value(link)
        .block_on()
        .expect("Failed to retrieve the MergedTreeValue from the path.")
        .into_resolved()
        .expect("Shouldn't have conflicts.")
        .expect("The link path should exist.");
    let TreeValue::Symlink(symlink_id) = tree_value.clone() else {
        panic!(
            "Expect {} to be a symlink, but got {:?}",
            link.as_internal_file_string(),
            tree_value
        );
    };
    let actual_link_contents = test_workspace
        .repo
        .store()
        .read_symlink(link, &symlink_id)
        .block_on()?;

    assert!(
        !actual_link_contents.contains('\\'),
        r#"Expect the symlink in the Store to use "/" as the separator, but got {actual_link_contents}."#
    );
    Ok(())
}

fn is_verbatim_path(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    prefix.kind().is_verbatim()
}

#[cfg(windows)]
fn absolute_path_to_verbatim_path(input: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::path::Prefix;

    use bstr::ByteSlice as _;

    assert!(input.is_absolute());
    let input = input.canonicalize().unwrap();

    let mut components = input.components();
    let Component::Prefix(prefix_component) = components.next().unwrap() else {
        panic!("target should be an absolute path after being canonicalized");
    };
    let mut verbatim_path = match prefix_component.kind() {
        // C: -> \\?\Global\C:
        // \\?\C: -> \\?\Global\C:
        //
        // Prefix the path with `Global`, so that when we read back the symlink, it's still a
        // verbatim path. The symlink to a `\\?\C:` prefixed path (e.g. `\\?\C:\file.txt`)
        // will be converted to a non-verbatim path (e.g. `C:\file.txt`) when calling
        // `read_link()`.
        Prefix::Disk(disk) | Prefix::VerbatimDisk(disk) => {
            let mut verbatim_prefix = OsString::from(r"\\?\Global\");
            verbatim_prefix.push([disk].to_os_str().unwrap());
            verbatim_prefix.push(":");
            verbatim_prefix
        }
        _ => panic!("Unsupported path: {}", input.display()),
    };
    verbatim_path.push(components.as_path().as_os_str());
    let verbatim_path = PathBuf::from(verbatim_path);
    assert!(is_verbatim_path(&verbatim_path));
    verbatim_path
}

#[test_case(|link, target| file_util::relative_path(link.parent().unwrap(), target); "relative")]
#[test_case(|_, target| {
    assert!(target.is_absolute());
    target.to_owned()
}; "absolute")]
#[cfg_attr(
    windows,
    test_case(|_, target: &Path| absolute_path_to_verbatim_path(target); "verbatim absolute")
)]
fn test_snapshot_and_update_valid_symlink(
    get_link_target: impl FnOnce(&Path, &Path) -> PathBuf,
) -> TestResult {
    if !file_util::check_symlink_support()? {
        eprintln!("Symlink not supported. Skip the test.");
    }
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let target = repo_path("target/link/target.txt");
    let target_path = target.to_fs_path(&workspace_root)?;
    std::fs::create_dir_all(target_path.parent().unwrap())?;
    // Unique contents that it's unlikely that we match accidentally.
    let file_contents = b"18bHZD165T@C\n";
    std::fs::write(&target_path, file_contents)?;
    let link = repo_path("link/link.txt");
    let link_path = link.to_fs_path(&workspace_root)?;
    let link_contents = get_link_target(&link_path, &target_path);
    std::fs::create_dir_all(link_path.parent().unwrap())?;
    symlink_file(&link_contents, &link_path)?;
    std::fs::read_link(&link_path).expect("The symlink itself should exist.");
    assert_eq!(std::fs::read(&link_path)?, file_contents);
    assert_eq!(
        is_verbatim_path(&std::fs::read_link(&link_path)?),
        is_verbatim_path(&link_contents),
        "Make sure that when we test with a verbatim path, it's still a verbatim path in the \
         Store when snapshotting."
    );

    let tree = test_workspace
        .snapshot()
        .expect("Snapshot with symlink should succeed.");
    let commit = commit_with_tree(test_workspace.repo.store(), tree);

    // Checkout the root commit to clear the workspace.
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let root_commit = test_workspace.repo.store().root_commit().block_on();
    locked_ws.locked_wc().check_out(&root_commit).block_on()?;
    locked_ws
        .finish(test_workspace.repo.op_id().clone())
        .block_on()?;

    assert!(!std::fs::exists(&link_path)?);
    assert!(std::fs::read_link(&link_path).is_err());

    // Checkout the original commit back.
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked_ws.locked_wc().check_out(&commit).block_on()?;
    locked_ws
        .finish(test_workspace.repo.op_id().clone())
        .block_on()?;

    let actual_target = std::fs::read_link(&link_path).expect("The symlink itself should exist.");
    let actual_contents = std::fs::read(&link_path).unwrap_or_else(|e| {
        panic!(
            "Failed to read from the symlink at {}, which points to {}: {e:?}",
            link_path.display(),
            actual_target.display()
        )
    });
    assert_eq!(actual_contents, file_contents);
    assert_eq!(
        is_verbatim_path(&std::fs::read_link(&link_path)?),
        is_verbatim_path(&link_contents),
        "When we checkout a symlink to a verbatim path, it should still point to a verbatim path."
    );
    Ok(())
}

#[test]
fn test_always_store_empty_tree() -> TestResult {
    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let git_backend = get_git_backend(test_workspace.repo.store())?;
    let git_repo = git_backend.git_repo();
    let empty_tree_id = gix::ObjectId::empty_tree(git_repo.object_hash());

    test_workspace.snapshot()?;

    let mut buf = Vec::new();
    // Use objects.find as it doesn't short-circuit when asked for the empty tree
    let (empty_tree, _) = git_repo
        .objects
        .find(&empty_tree_id, &mut buf)
        .expect("empty tree should be stored in the git repo");
    assert_eq!(empty_tree.kind, gix::objs::Kind::Tree);
    assert!(empty_tree.data.is_empty());
    Ok(())
}

#[test]
#[cfg(feature = "watchman")]
fn test_shared_watchman_query_rejects_stale_scope_without_another_rpc() -> TestResult {
    use jj_lib::fsmonitor::WatchmanConfig;
    use jj_lib::fsmonitor::watchman;

    let workspace = TestWorkspace::init();
    let local = workspace
        .workspace
        .working_copy()
        .downcast_ref::<LocalWorkingCopy>()
        .unwrap();
    let config = WatchmanConfig {
        register_trigger: false,
    };
    let clock = |value: &str| working_copy_proto::WatchmanClock {
        watchman_clock: Some(
            working_copy_proto::watchman_clock::WatchmanClock::StringClock(value.to_owned()),
        ),
    };
    let anchor = clock("c:shared-anchor");
    let result = || (watchman::Clock::from(anchor.clone()), Some(Vec::new()));

    // A matching, unchanged scope may use the shared incremental response.
    local.prepare_shared_watchman_query(None, config.clone(), result());
    let reused = local.query_watchman(&config).block_on()?;
    assert_eq!(working_copy_proto::WatchmanClock::from(reused.0), anchor);
    assert_eq!(reused.1, Some(Vec::new()));

    // A restored/changed scope clock must crawl, keeping the earlier root anchor.
    local.prepare_shared_watchman_query(Some(clock("c:old-scope")), config.clone(), result());
    let stale = local.query_watchman(&config).block_on()?;
    assert_eq!(working_copy_proto::WatchmanClock::from(stale.0), anchor);
    assert_eq!(stale.1, None);

    // Concurrent state changes also force a crawl. No Watchman daemon is needed:
    // an accidental second RPC would fail this test in a service-free environment.
    local.prepare_shared_watchman_query(None, config.clone(), result());
    std::fs::write(
        local.state_path().join("tree_state.sparse"),
        "changed after preflight",
    )?;
    let changed = local.query_watchman(&config).block_on()?;
    assert_eq!(working_copy_proto::WatchmanClock::from(changed.0), anchor);
    assert_eq!(changed.1, None);
    Ok(())
}
