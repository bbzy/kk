// Copyright 2021 The Jujutsu Authors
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
use std::thread;

use jj_core::ref_name::WorkspaceName;
use jj_core::ref_name::WorkspaceNameBuf;
use jj_lib::default_backend_factories::default_working_copy_factories;
use jj_lib::default_backend_factories::default_working_copy_factory;
use jj_lib::repo::Repo as _;
use jj_lib::workspace::Workspace;
use jj_lib::workspace::WorkspaceLoadError;
use jj_lib::workspace_repair::WorkspaceRepair;
use jj_lib::workspace_repair::WorkspaceRepairError;
use pollster::FutureExt as _;
use testutils::TestEnvironment;
use testutils::TestResult;
use testutils::TestWorkspace;

#[test]
fn test_load_bad_path() {
    let settings = testutils::user_settings();
    let test_env = TestEnvironment::init();
    let workspace_root = test_env.root().to_owned();
    // We haven't created a repo in the workspace_root, so it should fail to load.
    let result = test_env.load_workspace(&settings, &workspace_root);
    assert_matches!(
        result.err(),
        Some(WorkspaceLoadError::NoWorkspaceHere(root)) if root == workspace_root
    );
}

#[test]
fn test_repair_loads_broken_pointer_without_writing() -> TestResult {
    let original = TestWorkspace::init_with_backend(testutils::TestRepoBackend::Simple);
    let linked_root = original.root_dir().join("linked");
    std::fs::create_dir(&linked_root)?;
    let (linked, repo) = Workspace::init_workspace_with_existing_repo(
        &linked_root,
        original.repo_path(),
        &original.repo,
        &*default_working_copy_factory(),
        WorkspaceNameBuf::from("linked"),
        None,
    )
    .block_on()?;
    let original_pointer = std::fs::read(linked.metadata_dir().join("repo"))?;
    let checkout = std::fs::read(linked.metadata_dir().join("working_copy/checkout"))?;
    let tree = std::fs::read(linked.metadata_dir().join("working_copy/tree_state"))?;
    std::fs::write(linked.metadata_dir().join("repo"), "broken")?;
    std::fs::write(linked_root.join("unsaved"), "keep me")?;
    let load = || {
        Workspace::load_for_repair(
            repo.settings(),
            &linked_root,
            original.repo_path(),
            &original.env.default_backend_factories(),
            &default_working_copy_factories(),
        )
    };
    let repair = WorkspaceRepair::prepare(load()?, &repo).block_on()?;
    assert_eq!(
        repair.recorded_commit().id(),
        repo.view().get_wc_commit_id("linked".as_ref()).unwrap()
    );
    assert!(repair.needs_pointer_update());
    assert_eq!(
        std::fs::read_to_string(linked.metadata_dir().join("repo"))?,
        "broken"
    );
    repair.update_repo_pointer()?;
    repair.finish(repo.op_id().clone()).block_on()?;
    assert_eq!(
        std::fs::read(linked.metadata_dir().join("repo"))?,
        original_pointer
    );
    assert_eq!(
        std::fs::read(linked.metadata_dir().join("working_copy/checkout"))?,
        checkout
    );
    assert_eq!(
        std::fs::read(linked.metadata_dir().join("working_copy/tree_state"))?,
        tree
    );
    assert_eq!(
        std::fs::read_to_string(linked_root.join("unsaved"))?,
        "keep me"
    );
    assert!(
        !WorkspaceRepair::prepare(load()?, &repo)
            .block_on()?
            .needs_pointer_update()
    );
    Ok(())
}

#[test]
fn test_repair_rejects_inconsistent_tree_state() -> TestResult {
    let mut original = TestWorkspace::init_with_backend(testutils::TestRepoBackend::Simple);
    std::fs::write(
        original.workspace.workspace_root().join("file"),
        "new content",
    )?;
    original.snapshot()?;
    let result = WorkspaceRepair::prepare(original.workspace, &original.repo).block_on();
    assert_matches!(result.err(), Some(WorkspaceRepairError::TreeMismatch));
    Ok(())
}

#[test]
fn test_repair_preserves_repository_directories() -> TestResult {
    let original = TestWorkspace::init_with_backend(testutils::TestRepoBackend::Simple);
    let linked_root = original.root_dir().join("linked");
    std::fs::create_dir(&linked_root)?;
    let (linked, repo) = Workspace::init_workspace_with_existing_repo(
        &linked_root,
        original.repo_path(),
        &original.repo,
        &*default_working_copy_factory(),
        WorkspaceNameBuf::from("linked"),
        None,
    )
    .block_on()?;
    let pointer = linked.metadata_dir().join("repo");
    std::fs::remove_file(&pointer)?;
    std::fs::create_dir(&pointer)?;
    std::fs::write(pointer.join("keep"), "repository storage")?;
    let result = WorkspaceRepair::prepare(linked, &repo).block_on();
    assert_matches!(
        result.err(),
        Some(WorkspaceRepairError::ProtectedRepoPath(_))
    );
    assert_eq!(
        std::fs::read_to_string(pointer.join("keep"))?,
        "repository storage"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_repair_preserves_symlink_pointer() -> TestResult {
    let original = TestWorkspace::init_with_backend(testutils::TestRepoBackend::Simple);
    let linked_root = original.root_dir().join("linked");
    std::fs::create_dir(&linked_root)?;
    let (linked, repo) = Workspace::init_workspace_with_existing_repo(
        &linked_root,
        original.repo_path(),
        &original.repo,
        &*default_working_copy_factory(),
        WorkspaceNameBuf::from("linked"),
        None,
    )
    .block_on()?;
    let pointer = linked.metadata_dir().join("repo");
    std::fs::remove_file(&pointer)?;
    std::os::unix::fs::symlink(original.repo_path(), &pointer)?;
    let result = WorkspaceRepair::prepare(linked, &repo).block_on();
    assert_matches!(
        result.err(),
        Some(WorkspaceRepairError::ProtectedRepoPath(_))
    );
    assert!(pointer.symlink_metadata()?.is_symlink());
    Ok(())
}

#[test]
fn test_metadata_layout_workspace_and_new_link() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace = TestWorkspace::init_with_backend_and_settings(
        testutils::TestRepoBackend::Simple,
        &settings,
    );
    let root = test_workspace.workspace.workspace_root();
    assert_eq!(test_workspace.workspace.metadata_dir(), root.join(".kk"));
    assert!(!root.join(".jj").exists());
    let workspace = jj_lib::workspace::WorkspaceLoaderFactory::create(
        &jj_lib::workspace::DefaultWorkspaceLoaderFactory,
        root,
    )?
    .load(
        &settings,
        &test_workspace.env.default_backend_factories(),
        &default_working_copy_factories(),
    )?;
    assert_eq!(workspace.metadata_dir(), root.join(".kk"));
    let repo = workspace.repo_loader().load_at_head(None).block_on()?;
    let linked_root = test_workspace.root_dir().join("linked");
    std::fs::create_dir(&linked_root)?;
    let (linked, _) = Workspace::init_workspace_with_existing_repo(
        &linked_root,
        workspace.repo_path(),
        &repo,
        &*default_working_copy_factory(),
        WorkspaceNameBuf::from("linked"),
        None,
    )
    .block_on()?;
    assert_eq!(
        linked.metadata_dir(),
        dunce::canonicalize(linked_root.join(".kk"))?
    );
    assert_eq!(linked.repo_path(), workspace.repo_path());
    assert!(linked.metadata_dir().join("repo").is_file());
    assert!(!linked_root.join(".jj").exists());
    Ok(())
}

#[test]
fn test_metadata_layout_ignores_foreign_jj_and_rejects_invalid_kk() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace = TestWorkspace::init_with_settings(&settings);
    let root = test_workspace.workspace.workspace_root();
    std::fs::create_dir(root.join(".jj"))?;
    let load = || {
        jj_lib::workspace::WorkspaceLoaderFactory::create(
            &jj_lib::workspace::DefaultWorkspaceLoaderFactory,
            root,
        )?
        .load(
            &settings,
            &test_workspace.env.default_backend_factories(),
            &default_working_copy_factories(),
        )
    };
    assert!(load().is_ok());
    std::fs::remove_dir(root.join(".jj"))?;
    std::fs::write(root.join(".jj"), "foreign metadata")?;
    assert!(load().is_ok());
    std::fs::rename(root.join(".kk"), root.join("saved-metadata"))?;
    std::fs::write(root.join(".kk"), "invalid marker")?;
    assert_matches!(load().err(), Some(WorkspaceLoadError::NoWorkspaceHere(_)));
    assert_eq!(
        std::fs::read_to_string(root.join(".jj"))?,
        "foreign metadata"
    );
    Ok(())
}

#[test]
fn test_metadata_layout_rejects_jj_workspace() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace = TestWorkspace::init_with_settings(&settings);
    let root = test_workspace.workspace.workspace_root();
    std::fs::rename(root.join(".kk"), root.join(".jj"))?;

    let result = jj_lib::workspace::WorkspaceLoaderFactory::create(
        &jj_lib::workspace::DefaultWorkspaceLoaderFactory,
        root,
    )
    .and_then(|loader| {
        loader.load(
            &settings,
            &test_workspace.env.default_backend_factories(),
            &default_working_copy_factories(),
        )
    });
    assert_matches!(result.err(), Some(WorkspaceLoadError::NoWorkspaceHere(_)));
    assert!(!jj_lib::workspace::has_workspace_metadata(root));
    assert!(root.join(".jj/repo").is_dir());
    assert!(!root.join(".kk").exists());
    Ok(())
}

#[test]
fn test_metadata_layout_init_preserves_foreign_jj() -> TestResult {
    let settings = testutils::user_settings();
    let test_env = TestEnvironment::init();
    std::fs::create_dir(test_env.root().join(".jj"))?;
    std::fs::write(test_env.root().join(".jj/kept"), "local metadata")?;
    let result = Workspace::init_simple(
        &settings,
        test_env.root(),
        jj_lib::ref_name::WorkspaceName::DEFAULT,
    )
    .block_on();
    assert_matches!(
        result.err(),
        Some(jj_lib::workspace::WorkspaceInitError::DestinationExists(_))
    );
    assert_eq!(
        std::fs::read_to_string(test_env.root().join(".jj/kept"))?,
        "local metadata"
    );
    assert!(!test_env.root().join(".kk").exists());
    Ok(())
}

#[test]
fn test_init_additional_workspace() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace = TestWorkspace::init_with_settings(&settings);
    let workspace = &test_workspace.workspace;

    let ws2_name = WorkspaceNameBuf::from("ws2");
    let ws2_root = test_workspace.root_dir().join("ws2_root");
    std::fs::create_dir(&ws2_root)?;
    let (ws2, repo) = Workspace::init_workspace_with_existing_repo(
        &ws2_root,
        test_workspace.repo_path(),
        &test_workspace.repo,
        &*default_working_copy_factory(),
        ws2_name.clone(),
        Some(WorkspaceName::DEFAULT),
    )
    .block_on()?;
    // The operation is attributed to the workspace it was added from
    assert_eq!(
        repo.operation().metadata().workspace_name.as_deref(),
        Some(WorkspaceName::DEFAULT)
    );
    let wc_commit_id = repo.view().get_wc_commit_id(&ws2_name);
    assert_ne!(wc_commit_id, None);
    let wc_commit_id = wc_commit_id.unwrap();
    let wc_commit = repo.store().get_commit(wc_commit_id)?;
    assert_eq!(
        wc_commit.parent_ids(),
        vec![repo.store().root_commit_id().clone()]
    );
    assert_eq!(ws2.workspace_name(), &ws2_name);
    assert_eq!(
        *ws2.repo_path(),
        dunce::canonicalize(workspace.repo_path())?
    );
    assert_eq!(*ws2.workspace_root(), dunce::canonicalize(&ws2_root)?);

    let repo_file_path = ws2_root.join(".kk").join("repo");
    let repo_file_contents = std::fs::read(&repo_file_path)?;
    let stored_path = String::from_utf8(repo_file_contents)?;
    assert_eq!(stored_path, "../../repo/.kk/repo");

    let same_workspace = test_workspace.env.load_workspace(&settings, &ws2_root);
    assert!(same_workspace.is_ok());
    let same_workspace = same_workspace?;
    assert_eq!(same_workspace.workspace_name(), &ws2_name);
    assert_eq!(
        *same_workspace.repo_path(),
        dunce::canonicalize(workspace.repo_path())?
    );
    assert_eq!(same_workspace.workspace_root(), ws2.workspace_root());
    Ok(())
}

#[test]
fn test_init_additional_workspace_absolute_path_compat() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace = TestWorkspace::init_with_settings(&settings);
    let workspace = &test_workspace.workspace;

    let ws2_name = WorkspaceNameBuf::from("ws2");
    let ws2_root = test_workspace.root_dir().join("ws2_root");
    std::fs::create_dir(&ws2_root)?;
    let (ws2, _repo) = Workspace::init_workspace_with_existing_repo(
        &ws2_root,
        test_workspace.repo_path(),
        &test_workspace.repo,
        &*default_working_copy_factory(),
        ws2_name.clone(),
        None,
    )
    .block_on()?;

    let repo_file_path = ws2_root.join(".kk").join("repo");
    let abs_repo_path = dunce::canonicalize(workspace.repo_path())?;
    std::fs::write(
        &repo_file_path,
        abs_repo_path.as_os_str().as_encoded_bytes(),
    )?;

    let same_workspace = test_workspace.env.load_workspace(&settings, &ws2_root);
    assert!(same_workspace.is_ok());
    let same_workspace = same_workspace?;
    assert_eq!(same_workspace.workspace_name(), &ws2_name);
    assert_eq!(*same_workspace.repo_path(), abs_repo_path);
    assert_eq!(same_workspace.workspace_root(), ws2.workspace_root());
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_init_additional_workspace_non_utf8_path() -> TestResult {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let settings = testutils::user_settings();
    let test_env = TestEnvironment::init();

    if testutils::check_strict_utf8_fs(test_env.root()) {
        eprintln!(
            "Skipping test \"test_init_additional_workspace_non_utf8_path\" due to strict UTF-8 \
             filesystem for path {:?}",
            test_env.root()
        );
        return Ok(());
    }

    let ws1_root = test_env.root().join(OsStr::from_bytes(b"ws1_root\xe0"));
    std::fs::create_dir(&ws1_root)?;
    let (ws1, repo) =
        Workspace::init_simple(&settings, &ws1_root, WorkspaceName::DEFAULT).block_on()?;

    let ws2_name = WorkspaceNameBuf::from("ws2");
    let ws2_root = test_env.root().join(OsStr::from_bytes(b"ws2_root\xe0"));
    std::fs::create_dir(&ws2_root)?;
    let (ws2, _repo) = Workspace::init_workspace_with_existing_repo(
        &ws2_root,
        ws1.repo_path(),
        &repo,
        &*default_working_copy_factory(),
        ws2_name.clone(),
        None,
    )
    .block_on()?;
    assert_eq!(ws2.workspace_name(), &ws2_name);
    assert_eq!(*ws2.repo_path(), dunce::canonicalize(ws1.repo_path())?);
    assert_eq!(*ws2.workspace_root(), dunce::canonicalize(&ws2_root)?);
    let same_workspace = test_env.load_workspace(&settings, &ws2_root);
    let same_workspace = same_workspace?;
    assert_eq!(same_workspace.workspace_name(), &ws2_name);
    assert_eq!(
        *same_workspace.repo_path(),
        dunce::canonicalize(ws1.repo_path())?
    );
    assert_eq!(same_workspace.workspace_root(), ws2.workspace_root());
    Ok(())
}

/// Test cross-thread access to a workspace, which requires it to be Send
#[test]
fn test_sendable() {
    let test_workspace = TestWorkspace::init();
    let root = test_workspace.workspace.workspace_root().to_owned();

    thread::spawn(move || {
        let shared_workspace = test_workspace.workspace;
        assert_eq!(shared_workspace.workspace_root(), &root);
    })
    .join()
    .unwrap();
}
