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
use std::path::Path;
use std::path::PathBuf;

use jj_config::config::StackedConfig;
use jj_core::ref_name::WorkspaceName;
use jj_git_backend::git_backend::GitBackend;
use jj_lib::repo::Repo as _;
use jj_lib::workspace::Workspace;
use pollster::FutureExt as _;
use test_case::test_case;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::assert_tree_eq;
use testutils::write_random_commit;

fn canonicalize(input: &Path) -> (PathBuf, PathBuf) {
    let uncanonical = input.join("..").join(input.file_name().unwrap());
    let canonical = dunce::canonicalize(&uncanonical).unwrap();
    (canonical, uncanonical)
}

#[test]
fn test_init_local() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let (canonical, uncanonical) = canonicalize(temp_dir.path());
    let (workspace, repo) =
        Workspace::init_simple(&settings, &uncanonical, WorkspaceName::DEFAULT).block_on()?;
    assert!(repo.store().backend_impl::<GitBackend>().is_none());
    assert_eq!(workspace.workspace_root(), &canonical);

    // Just test that we can write a commit to the store
    let mut tx = repo.start_transaction();
    write_random_commit(tx.repo_mut());
    Ok(())
}

#[test_case(false; "normal")]
#[test_case(true; "resume_after_publication")]
fn test_owner_migration_preserves_checkout_and_history(interrupted: bool) -> TestResult {
    let fixture = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let settings = fixture.repo.settings();
    let root = fixture.workspace.workspace_root();
    let repository = fixture.repo_path();
    let operation = fixture.repo.op_id().clone();
    let commit = fixture
        .repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    std::fs::write(root.join("dirty"), "unrecorded work")?;
    let marker = root.join(".kk/working_copy/owner");
    if interrupted {
        std::fs::create_dir(&marker)?;
    }
    let result = jj_lib::migration::owner::migrate(settings, repository).block_on();
    if interrupted {
        assert!(result.is_err());
        assert!(jj_lib::migration::owner::pending(repository));
        std::fs::remove_dir(&marker)?;
        assert!(jj_lib::migration::owner::migrate(settings, repository).block_on()?);
    } else {
        assert!(result?);
    }
    assert!(!jj_lib::migration::owner::pending(repository));
    assert!(!jj_lib::migration::owner::migrate(settings, repository).block_on()?);
    let workspace = fixture.env.load_workspace(settings, root)?;
    let repo = workspace.load_at_head().block_on()?;
    assert!(repo.loader().owner_metadata().is_some());
    assert_eq!(repo.op_id(), &operation);
    assert_eq!(
        repo.view().get_wc_commit_id(WorkspaceName::DEFAULT),
        Some(&commit)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("dirty"))?,
        "unrecorded work"
    );
    Ok(())
}

#[test_case(gix::hash::Kind::Sha1 ; "sha1")]
#[test_case(gix::hash::Kind::Sha256; "sha256")]
fn test_owner_migration_preserves_multiple_workspaces(object_hash: gix::hash::Kind) -> TestResult {
    let settings = testutils::user_settings();
    let directory = testutils::new_temp_dir();
    let root = directory.path().join("root");
    let linked_root = directory.path().join("linked");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&linked_root)?;
    let (workspace, repo) =
        Workspace::init_internal_git(&settings, &root, WorkspaceName::DEFAULT, object_hash)
            .block_on()?;
    let (linked, repo) = Workspace::init_workspace_with_existing_repo(
        &linked_root,
        workspace.repo_path(),
        &repo,
        &*jj_lib::default_backend_factories::default_working_copy_factory(),
        "linked".into(),
        None,
    )
    .block_on()?;
    let operation = repo.op_id().clone();
    std::fs::write(root.join("dirty"), "root work")?;
    std::fs::write(linked_root.join("dirty"), "linked work")?;
    assert!(jj_lib::migration::owner::migrate(&settings, workspace.repo_path()).block_on()?);
    for old in [&workspace, &linked] {
        assert_eq!(
            std::fs::read_to_string(old.metadata_dir().join("working_copy/type"))?,
            jj_lib::local_working_copy::LocalWorkingCopy::MANAGED_NAME
        );
    }
    let env = testutils::TestEnvironment::init();
    for path in [&root, &linked_root] {
        let migrated = env.load_workspace(&settings, path)?;
        let repo = migrated.load_at_head().block_on()?;
        assert_eq!(repo.op_id(), &operation);
        assert!(repo.loader().owner_metadata().is_some());
    }
    assert_eq!(std::fs::read_to_string(root.join("dirty"))?, "root work");
    assert_eq!(
        std::fs::read_to_string(linked_root.join("dirty"))?,
        "linked work"
    );
    Ok(())
}

#[test_case(gix::hash::Kind::Sha1 ; "sha1")]
#[test_case(gix::hash::Kind::Sha256; "sha256")]
fn test_init_internal_git(object_hash: gix::hash::Kind) -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let (canonical, uncanonical) = canonicalize(temp_dir.path());
    let (workspace, repo) =
        Workspace::init_internal_git(&settings, &uncanonical, WorkspaceName::DEFAULT, object_hash)
            .block_on()?;
    let git_backend: &GitBackend = repo.store().backend_impl().unwrap();
    let repo_path = canonical.join(".kk").join("repo");
    assert_eq!(workspace.workspace_root(), &canonical);
    assert_eq!(
        git_backend.git_repo_path(),
        canonical.join(PathBuf::from_iter([".kk", "repo", "store", "git"])),
    );
    assert!(git_backend.git_repo().workdir().is_none());
    assert_eq!(
        std::fs::read_to_string(repo_path.join("store").join("git_target"))?,
        "git"
    );

    // Just test that we can write a commit to the store
    let mut tx = repo.start_transaction();
    write_random_commit(tx.repo_mut());
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_init_with_default_config(backend: TestRepoBackend) -> TestResult {
    // Test that we can create a repo without setting any non-default config
    let settings = testutils::user_settings_from_config(StackedConfig::with_defaults());
    let test_workspace = TestWorkspace::init_with_backend_and_settings(backend, &settings);
    let repo = &test_workspace.repo;
    let wc_commit_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap();
    let wc_commit = repo.store().get_commit(wc_commit_id)?;
    assert_eq!(wc_commit.author().name, "".to_string());
    assert_eq!(wc_commit.author().email, "".to_string());
    assert_eq!(wc_commit.committer().name, "".to_string());
    assert_eq!(wc_commit.committer().email, "".to_string());
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_init_checkout(backend: TestRepoBackend) -> TestResult {
    // Test the contents of the working-copy commit after init
    let settings = testutils::user_settings();
    let test_workspace = TestWorkspace::init_with_backend_and_settings(backend, &settings);
    let repo = &test_workspace.repo;
    let wc_commit_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap();
    let wc_commit = repo.store().get_commit(wc_commit_id)?;
    assert_tree_eq!(wc_commit.tree(), repo.store().empty_merged_tree());
    assert_eq!(
        wc_commit.store_commit().parents,
        vec![repo.store().root_commit_id().clone()]
    );
    assert!(wc_commit.store_commit().predecessors.is_empty());
    assert_eq!(wc_commit.description(), "");
    assert_eq!(wc_commit.author().name, settings.user_name());
    assert_eq!(wc_commit.author().email, settings.user_email());
    assert_eq!(wc_commit.committer().name, settings.user_name());
    assert_eq!(wc_commit.committer().email, settings.user_email());
    assert_matches!(
        repo.operation().predecessors_for_commit(wc_commit.id()),
        Some([])
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_init_load_non_utf8_path() -> TestResult {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    use pollster::FutureExt as _;
    use testutils::TestEnvironment;

    let settings = testutils::user_settings();
    let test_env = TestEnvironment::init();

    if testutils::check_strict_utf8_fs(test_env.root()) {
        eprintln!(
            "Skipping test \"test_init_load_non_utf8_path\" due to strict UTF-8 filesystem for \
             path {:?}",
            test_env.root()
        );
        return Ok(());
    }

    // Workspace can be created
    let workspace_root = test_env.root().join(OsStr::from_bytes(b"jj\xe0"));
    std::fs::create_dir(&workspace_root)?;
    Workspace::init_internal_git(&settings, &workspace_root, WorkspaceName::DEFAULT, gix::hash::Kind::default())
        .block_on()?;

    // Workspace can be loaded
    let workspace = test_env.load_workspace(&settings, &workspace_root)?;

    // Just test that we can write a commit to the store
    let repo = workspace.load_at_head().block_on()?;
    let mut tx = repo.start_transaction();
    write_random_commit(tx.repo_mut());
    Ok(())
}
