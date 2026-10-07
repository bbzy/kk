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
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::io::Write as _;
use std::iter;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::slice;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::mpsc;
use std::thread;

use gix::remote::Direction;
use itertools::Itertools as _;
use jj_config::config::ConfigLayer;
use jj_config::config::ConfigSource;
use jj_config::settings::UserSettings;
use jj_core::backend::BackendError;
use jj_core::backend::ChangeId;
use jj_core::backend::CommitId;
use jj_core::backend::MillisSinceEpoch;
use jj_core::backend::Signature;
use jj_core::backend::Timestamp;
use jj_core::commit::Commit;
use jj_core::hex_util;
use jj_core::index::ResolvedChangeTargets;
use jj_core::merge::Diff;
use jj_core::object_id::ObjectId as _;
use jj_core::op_store::ABSENT_REF_TARGET;
use jj_core::op_store::LocalRemoteRefTarget;
use jj_core::op_store::RefTarget;
use jj_core::op_store::RemoteRef;
use jj_core::op_store::RemoteRefState;
use jj_core::ref_name::GitRefNameBuf;
use jj_core::ref_name::RefName;
use jj_core::ref_name::RemoteName;
use jj_core::ref_name::RemoteRefSymbol;
use jj_core::ref_name::WorkspaceName;
use jj_core::str_util::StringExpression;
use jj_core::str_util::StringMatcher;
use jj_git_backend::git_backend::GitBackend;
use jj_lib::commit_builder::CommitBuilder;
use jj_lib::default_backend_factories::default_store_initializers;
use jj_lib::default_backend_factories::default_working_copy_factory;
use jj_lib::default_backend_factories::git_backend_initializer;
use jj_lib::git;
use jj_lib::git::GitFetch;
use jj_lib::git::GitFetchError;
use jj_lib::git::GitFetchRefExpression;
use jj_lib::git::GitImportError;
use jj_lib::git::GitImportOptions;
use jj_lib::git::GitImportStats;
use jj_lib::git::GitPushError;
use jj_lib::git::GitPushOptions;
use jj_lib::git::GitPushRefTargets;
use jj_lib::git::GitPushStats;
use jj_lib::git::GitRefKind;
use jj_lib::git::GitRefUpdate;
use jj_lib::git::GitSettings;
use jj_lib::git::GitSidebandLineTerminator;
use jj_lib::git::GitSubprocessCallback;
use jj_lib::git::GitSubprocessOptions;
use jj_lib::git::IgnoredRefspec;
use jj_lib::git::IgnoredRefspecs;
use jj_lib::git::load_default_fetch_bookmarks;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::signing_factory::signer_from_settings;
use jj_lib::store_factories::StoreInitializers;
use jj_lib::workspace::Workspace;
use maplit::btreemap;
use maplit::hashset;
use pollster::FutureExt as _;
use tempfile::TempDir;
use test_case::test_case;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::base_user_config;
use testutils::commit_transactions;
use testutils::create_random_commit;
use testutils::write_random_commit;
use testutils::write_random_commit_with_parents;

#[derive(Debug)]
struct NullCallback;

impl GitSubprocessCallback for NullCallback {
    fn needs_progress(&self) -> bool {
        false
    }

    fn progress(&mut self, _progress: &git::GitProgress) -> io::Result<()> {
        Ok(())
    }

    fn local_sideband(
        &mut self,
        _message: &[u8],
        _term: Option<GitSidebandLineTerminator>,
    ) -> io::Result<()> {
        Ok(())
    }

    fn remote_sideband(
        &mut self,
        _message: &[u8],
        _term: Option<GitSidebandLineTerminator>,
    ) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn test_managed_module_remote_fetch_uses_owner_metadata() -> TestResult {
    use jj_lib::metadata::MetadataStore;
    use jj_lib::metadata::ROOT;
    use jj_lib::submodule::managed::ManagedModules;
    use jj_lib::submodule::managed_remote::ManagedModuleRemote;

    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let settings = workspace.repo.settings();
    let source = testutils::git::init_bare(workspace.env.root().join("source.git"));
    let first = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"contents",
        "initial",
        &[],
    )
    .commit_id;
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    source.reference(
        "refs/tags/main",
        first,
        gix::refs::transaction::PreviousValue::Any,
        "tag fixture",
    )?;
    let file = tempfile::NamedTempFile::new_in(workspace.env.root())?;
    let metadata = MetadataStore::initialize(file.path())?;
    let owner = Arc::new(metadata.session()?);
    let registry = ManagedModules::new(workspace.env.root().to_owned(), [1; 16], owner.clone());
    owner.begin()?;
    let url = source.path().to_str().unwrap();
    let id = registry.register(ROOT, "module", url)?.id;
    let store = registry.initialize_store(id, settings, source.object_hash())?;
    let options = git::GitSubprocessOptions::from_settings(settings)?;
    let remote = ManagedModuleRemote::new(
        store.clone(),
        registry.repository_scope(id),
        options.clone(),
    );
    remote.configure_origin(url)?;
    let first_id = CommitId::from_bytes(first.as_bytes());
    assert_eq!(
        remote.fetch(&mut NullCallback).block_on()?,
        Some(first_id.clone())
    );
    assert!(
        metadata
            .snapshot()?
            .record(id, ROOT, "remote-heads", b"refs/heads/main")?
            .is_none()
    );
    assert!(
        remote
            .resolve_revision("main", &mut NullCallback)
            .block_on()
            .is_err()
    );
    assert_eq!(
        remote
            .resolve_revision("refs/heads/main", &mut NullCallback)
            .block_on()?,
        first_id
    );
    assert_eq!(
        remote
            .resolve_revision("refs/tags/main", &mut NullCallback)
            .block_on()?,
        first_id
    );
    assert!(remote.is_published(&first_id).block_on()?);
    let mut local = store.get_commit(&first_id)?.store_commit().as_ref().clone();
    local.parents = vec![first_id.clone()];
    local.description = "unpublished module work".to_owned();
    local.change_id = ChangeId::from_bytes(&[9; 16]);
    let (local_id, _) = store.backend().write_commit(local, None).block_on()?;
    assert!(!remote.is_published(&local_id).block_on()?);
    owner.commit()?;
    assert_eq!(
        metadata
            .snapshot()?
            .record(id, ROOT, "remote-heads", b"refs/heads/main")?,
        Some(first_id.to_bytes())
    );
    owner.begin()?;
    source.find_reference("refs/tags/main")?.delete()?;
    remote.fetch(&mut NullCallback).block_on()?;
    assert!(
        registry
            .repository_scope(id)
            .record("remote-heads", b"refs/tags/main")?
            .is_none()
    );
    assert!(
        metadata
            .snapshot()?
            .record(id, ROOT, "remote-heads", b"refs/tags/main")?
            .is_some()
    );
    owner.commit()?;
    assert!(
        metadata
            .snapshot()?
            .record(id, ROOT, "remote-heads", b"refs/tags/main")?
            .is_none()
    );
    let foreign = ManagedModuleRemote::new(store, registry.scope(id), options);
    assert!(foreign.configure_origin(url).is_err());
    let path = registry.git_store_path(id)?;
    assert!(!path.join("extra").exists());
    assert!(!path.parent().unwrap().join("op_store").exists());
    Ok(())
}

fn empty_git_commit(
    git_repo: &gix::Repository,
    ref_name: &str,
    parents: &[gix::ObjectId],
) -> gix::ObjectId {
    let empty_tree_id = git_repo.empty_tree().id().detach();
    testutils::git::write_commit(
        git_repo,
        ref_name,
        empty_tree_id,
        &format!("random commit {}", rand::random::<u32>()),
        parents,
    )
}

fn clone_internal_git_backend(
    settings: &jj_git_backend::git_backend::GitBackendSettings,
    store_path: &Path,
    source: &Path,
) -> Result<GitBackend, Box<jj_git_backend::git_backend::GitBackendInitError>> {
    let object_hash = gix::open(source).unwrap().object_hash();
    let backend = GitBackend::init_internal(
        settings,
        store_path,
        object_hash,
    )?;
    let git_path = backend.git_repo_path().to_owned();
    drop(backend);
    fs::remove_dir_all(&git_path).unwrap();
    let output = Command::new("git")
        .args(["clone", "--bare", "--quiet"])
        .arg(source)
        .arg(&git_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new("git")
        .arg("-C")
        .arg(&git_path)
        .args([
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    testutils::git::fetch(&git_path, "origin");
    Ok(GitBackend::load(
        settings,
        store_path,
    )
    .unwrap())
}

fn jj_id(id: gix::ObjectId) -> CommitId {
    CommitId::from_bytes(id.as_bytes())
}

fn git_id(commit: &Commit) -> gix::ObjectId {
    gix::ObjectId::from_bytes_or_panic(commit.id().as_bytes())
}

fn remote_symbol<'a, N, M>(name: &'a N, remote: &'a M) -> RemoteRefSymbol<'a>
where
    N: AsRef<RefName> + ?Sized,
    M: AsRef<RemoteName> + ?Sized,
{
    RemoteRefSymbol {
        name: name.as_ref(),
        remote: remote.as_ref(),
    }
}

fn get_git_backend(repo: &Arc<ReadonlyRepo>) -> &GitBackend {
    repo.store().backend_impl().unwrap()
}

fn get_git_repo(repo: &Arc<ReadonlyRepo>) -> gix::Repository {
    get_git_backend(repo).git_repo()
}

/// Fetches and imports all refs with the default configuration.
fn fetch_import_all(mut_repo: &mut MutableRepo, remote: &RemoteName) -> GitImportStats {
    let git_settings = GitSettings::from_settings(mut_repo.base_repo().settings()).unwrap();
    let import_options = default_import_options();
    let mut fetcher = GitFetch::new(
        mut_repo,
        git_settings.to_subprocess_options(),
        &import_options,
    )
    .unwrap();
    fetch_all_with(&mut fetcher, remote).unwrap();
    fetcher.import_refs().block_on().unwrap()
}

/// Fetches all refs without importing.
fn fetch_all_with(fetcher: &mut GitFetch, remote: &RemoteName) -> Result<(), GitFetchError> {
    let ref_expr = GitFetchRefExpression {
        bookmark: StringExpression::all(),
        tag: StringExpression::all(),
    };
    fetch_with(fetcher, remote, &ref_expr)
}

/// Fetches the specified refs without importing.
fn fetch_with(
    fetcher: &mut GitFetch,
    remote: &RemoteName,
    ref_expr: &GitFetchRefExpression,
) -> Result<(), GitFetchError> {
    let depth = None;
    fetcher.fetch(remote, ref_expr, &mut NullCallback, depth)
}

fn push_status_rejected_references(push_stats: GitPushStats) -> Vec<GitRefNameBuf> {
    assert!(push_stats.pushed.is_empty());
    assert!(push_stats.remote_rejected.is_empty());
    push_stats
        .rejected
        .into_iter()
        .map(|(reference, _)| reference)
        .collect()
}

#[test]
fn test_import_refs() -> TestResult {
    let test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let git_repo = get_git_repo(repo);
    let import_options = default_import_options();
    let old_heads = repo.view().heads().clone();

    let main = empty_git_commit(&git_repo, "refs/remotes/origin/main", &[]);
    let feature = empty_git_commit(&git_repo, "refs/remotes/origin/feature", &[main]);
    let tag = empty_git_commit(&git_repo, "refs/jj/remote-tags/origin/v1.0", &[main]);
    let local = empty_git_commit(&git_repo, "refs/heads/local-only", &[]);
    git_ref(&git_repo, "refs/tags/local-only", local);
    git_ref(&git_repo, "refs/remotes/origin/HEAD", local);
    testutils::git::set_symbolic_reference(&git_repo, "HEAD", "refs/heads/local-only");

    let mut tx = repo.start_transaction();
    let stats = git::import_some_refs(tx.repo_mut(), &import_options, |_, _| true).block_on()?;
    let repo = tx.commit("import remote refs").block_on()?;
    let view = repo.view();
    assert!(stats.failed_ref_names.is_empty());
    assert!(stats.abandoned_commits.is_empty());
    assert_eq!(view.bookmarks().count(), 2);
    assert_eq!(
        view.get_local_bookmark("main".as_ref()),
        &RefTarget::absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("main", "origin"))
            .target,
        RefTarget::normal(jj_id(main))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature", "origin"))
            .target,
        RefTarget::normal(jj_id(feature))
    );
    assert_eq!(
        view.get_local_tag("v1.0".as_ref()),
        &RefTarget::normal(jj_id(tag))
    );
    assert!(view.get_remote_view("git".as_ref()).is_none());
    assert!(view.get_local_bookmark("local-only".as_ref()).is_absent());
    assert!(view.get_local_tag("local-only".as_ref()).is_absent());
    assert!(
        view.get_git_ref("refs/heads/local-only".as_ref())
            .is_absent()
    );
    assert!(
        view.get_git_ref("refs/tags/local-only".as_ref())
            .is_absent()
    );
    assert_eq!(view.git_refs().len(), 2);
    let expected_heads =
        HashSet::from_iter(old_heads.into_iter().chain([jj_id(feature), jj_id(tag)]));
    assert_eq!(*view.heads(), expected_heads);
    assert!(!repo.index().has_id(&jj_id(local)).block_on()?);

    Ok(())
}

#[test]
fn test_import_refs_reimport() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let git_repo = get_git_repo(&test_repo.repo);
    let import_options = auto_track_import_options();
    let main = empty_git_commit(&git_repo, "refs/remotes/origin/main", &[]);
    let feature = empty_git_commit(&git_repo, "refs/remotes/origin/feature", &[main]);
    let mut tx = test_repo.repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    let local = create_random_commit(tx.repo_mut())
        .set_parents(vec![jj_id(feature)])
        .write_unwrap();
    tx.repo_mut()
        .set_local_bookmark_target("feature".as_ref(), RefTarget::normal(local.id().clone()));
    let repo = tx.commit("local update").block_on()?;

    let remote = empty_git_commit(&git_repo, "refs/remotes/origin/feature", &[feature]);
    delete_git_ref(&git_repo, "refs/remotes/origin/main");
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    let repo = tx.commit("remote update").block_on()?;
    assert!(repo.view().get_local_bookmark("main".as_ref()).is_absent());
    assert_eq!(
        repo.view().get_local_bookmark("feature".as_ref()),
        &RefTarget::from_legacy_form([jj_id(feature)], [local.id().clone(), jj_id(remote)])
    );
    assert_eq!(
        repo.view()
            .get_remote_bookmark(remote_symbol("feature", "origin"))
            .target,
        RefTarget::normal(jj_id(remote))
    );

    let mut tx = repo.start_transaction();
    let stats = git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    assert!(stats.abandoned_commits.is_empty());
    assert!(stats.rewritten_commit_ids.is_empty());
    assert!(!tx.repo().has_changes());
    Ok(())
}

#[test]
fn test_import_refs_reimport_head_removed() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let git_repo = get_git_repo(&test_repo.repo);
    let import_options = default_import_options();
    let remote = empty_git_commit(&git_repo, "refs/remotes/origin/main", &[]);
    let local = empty_git_commit(&git_repo, "refs/heads/main", &[remote]);
    testutils::git::set_symbolic_reference(&git_repo, "HEAD", "refs/heads/main");
    let mut tx = test_repo.repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    let repo = tx.commit("import remote").block_on()?;
    delete_git_ref(&git_repo, "refs/heads/main");
    git_ref(&git_repo, "refs/tags/local", local);
    let mut tx = repo.start_transaction();
    let stats = git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    assert!(stats.abandoned_commits.is_empty());
    assert!(!tx.repo().has_changes());
    assert!(repo.view().get_remote_view("git".as_ref()).is_none());
    Ok(())
}

#[test]
fn test_import_refs_reimport_with_deleted_remote_ref() -> TestResult {
    let test_workspace = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let git_repo = get_git_repo(repo);
    let import_options = auto_track_import_options();

    let commit_base = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[]);
    let commit_main = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[commit_base]);
    let commit_remote_only = empty_git_commit(
        &git_repo,
        "refs/remotes/origin/feature-remote-only",
        &[commit_base],
    );
    let commit_remote_and_local = empty_git_commit(
        &git_repo,
        "refs/remotes/origin/feature-remote-and-local",
        &[commit_base],
    );
    git_ref(
        &git_repo,
        "refs/remotes/upstream/feature-remote-and-local",
        commit_remote_and_local,
    );

    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;

    let expected_heads = hashset! {
            jj_id(commit_main),
            jj_id(commit_remote_only),
            jj_id(commit_remote_and_local),
    };
    let view = repo.view();
    assert_eq!(*view.heads(), expected_heads);
    assert_eq!(view.bookmarks().count(), 3);
    // Even though the git repo does not have a local bookmark for
    // `feature-remote-only`, jj creates one. This follows the model explained
    // in docs/bookmarks.md.
    assert_eq!(
        view.get_local_bookmark("feature-remote-only".as_ref()),
        &RefTarget::normal(jj_id(commit_remote_only))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-only", "upstream")),
        &RemoteRef::absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-only", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_only)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        view.get_local_bookmark("feature-remote-and-local".as_ref()),
        &RefTarget::normal(jj_id(commit_remote_and_local))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-and-local", "upstream")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_and_local)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-and-local", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_and_local)),
            state: RemoteRefState::Tracked,
        },
    );
    assert!(view.get_local_bookmark("main".as_ref()).is_present()); // bookmark #3 of 3

    // Simulate fetching from a remote where feature-remote-only and
    // feature-remote-and-local bookmarks were deleted. This leads to the
    // following import deleting the corresponding local bookmarks.
    delete_git_ref(&git_repo, "refs/remotes/origin/feature-remote-only");
    delete_git_ref(&git_repo, "refs/remotes/origin/feature-remote-and-local");

    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;

    let view = repo.view();
    // The local bookmarks were indeed deleted
    assert_eq!(view.bookmarks().count(), 2);
    assert!(view.get_local_bookmark("main".as_ref()).is_present());
    assert!(
        view.get_local_bookmark("feature-remote-only".as_ref())
            .is_absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-only", "origin")),
        &RemoteRef::absent()
    );
    assert!(
        view.get_local_bookmark("feature-remote-and-local".as_ref())
            .is_absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-and-local", "upstream")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_and_local)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-and-local", "origin")),
        &RemoteRef::absent()
    );
    let expected_heads = hashset! {
            jj_id(commit_main),
            // Neither commit_remote_only nor commit_remote_and_local should be
            // listed as a head. commit_remote_only was never affected by #864,
            // but commit_remote_and_local was.
    };
    assert_eq!(*view.heads(), expected_heads);
    Ok(())
}

/// This test is nearly identical to the previous one, except the bookmarks are
/// moved sideways instead of being deleted.
#[test]
fn test_import_refs_reimport_with_moved_remote_ref() -> TestResult {
    let test_workspace = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let git_repo = get_git_repo(repo);
    let import_options = auto_track_import_options();

    let commit_base = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[]);
    let commit_main = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[commit_base]);
    let commit_remote_only = empty_git_commit(
        &git_repo,
        "refs/remotes/origin/feature-remote-only",
        &[commit_base],
    );
    let commit_remote_and_local = empty_git_commit(
        &git_repo,
        "refs/remotes/origin/feature-remote-and-local",
        &[commit_base],
    );
    git_ref(
        &git_repo,
        "refs/remotes/upstream/feature-remote-and-local",
        commit_remote_and_local,
    );

    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;

    let expected_heads = hashset! {
            jj_id(commit_main),
            jj_id(dbg!(commit_remote_only)),
            jj_id(dbg!(commit_remote_and_local)),
    };
    let view = repo.view();
    assert_eq!(*view.heads(), expected_heads);
    assert_eq!(view.bookmarks().count(), 3);
    // Even though the git repo does not have a local bookmark for
    // `feature-remote-only`, jj creates one. This follows the model explained
    // in docs/bookmarks.md.
    assert_eq!(
        view.get_local_bookmark("feature-remote-only".as_ref()),
        &RefTarget::normal(jj_id(commit_remote_only))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-only", "upstream")),
        &RemoteRef::absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-only", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_only)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        view.get_local_bookmark("feature-remote-and-local".as_ref()),
        &RefTarget::normal(jj_id(commit_remote_and_local))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-and-local", "upstream")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_and_local)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-and-local", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_and_local)),
            state: RemoteRefState::Tracked,
        },
    );
    assert!(view.get_local_bookmark("main".as_ref()).is_present()); // bookmark #3 of 3

    // Simulate fetching from a remote where feature-remote-only and
    // feature-remote-and-local bookmarks were moved. This leads to the
    // following import moving the corresponding local bookmarks.
    delete_git_ref(&git_repo, "refs/remotes/origin/feature-remote-only");
    delete_git_ref(&git_repo, "refs/remotes/origin/feature-remote-and-local");
    let new_commit_remote_only = empty_git_commit(
        &git_repo,
        "refs/remotes/origin/feature-remote-only",
        &[commit_base],
    );
    let new_commit_remote_and_local = empty_git_commit(
        &git_repo,
        "refs/remotes/origin/feature-remote-and-local",
        &[commit_base],
    );

    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;

    let view = repo.view();
    assert_eq!(view.bookmarks().count(), 3);
    // The local bookmarks are moved
    assert_eq!(
        view.get_local_bookmark("feature-remote-only".as_ref()),
        &RefTarget::normal(jj_id(new_commit_remote_only))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-only", "upstream")),
        &RemoteRef::absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-only", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(new_commit_remote_only)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        view.get_local_bookmark("feature-remote-and-local".as_ref()),
        &RefTarget::normal(jj_id(new_commit_remote_and_local))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-and-local", "upstream")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_and_local)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-remote-and-local", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(new_commit_remote_and_local)),
            state: RemoteRefState::Tracked,
        },
    );
    assert!(view.get_local_bookmark("main".as_ref()).is_present()); // bookmark #3 of 3
    let expected_heads = hashset! {
            jj_id(commit_main),
            jj_id(new_commit_remote_and_local),
            jj_id(new_commit_remote_only),
            // Neither commit_remote_only nor commit_remote_and_local should be
            // listed as a head. commit_remote_only was never affected by #864,
            // but commit_remote_and_local was.
    };
    assert_eq!(*view.heads(), expected_heads);
    Ok(())
}

#[test]
fn test_import_refs_reimport_with_moved_untracked_remote_ref() -> TestResult {
    let test_workspace = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let git_repo = get_git_repo(repo);
    let import_options = default_import_options();

    // The base commit doesn't have a reference.
    let remote_ref_name = "refs/remotes/origin/feature";
    let commit_base = empty_git_commit(&git_repo, remote_ref_name, &[]);
    let commit_remote_t0 = empty_git_commit(&git_repo, remote_ref_name, &[commit_base]);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let view = repo.view();

    assert_eq!(*view.heads(), hashset! { jj_id(commit_remote_t0) });
    assert_eq!(view.local_bookmarks().count(), 0);
    assert_eq!(view.all_remote_bookmarks().count(), 1);
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_t0)),
            state: RemoteRefState::New,
        },
    );

    // Move the reference remotely and fetch the changes.
    delete_git_ref(&git_repo, remote_ref_name);
    let commit_remote_t1 = empty_git_commit(&git_repo, remote_ref_name, &[commit_base]);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let view = repo.view();

    // commit_remote_t0 should be abandoned, but commit_base shouldn't because
    // it's the ancestor of commit_remote_t1.
    assert_eq!(*view.heads(), hashset! { jj_id(commit_remote_t1) });
    assert_eq!(view.local_bookmarks().count(), 0);
    assert_eq!(view.all_remote_bookmarks().count(), 1);
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_t1)),
            state: RemoteRefState::New,
        },
    );
    Ok(())
}

#[test]
fn test_import_refs_reimport_with_deleted_untracked_intermediate_remote_ref() -> TestResult {
    let test_workspace = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let git_repo = get_git_repo(repo);
    let import_options = default_import_options();

    // Set up linear graph:
    // o feature-b@origin
    // o feature-a@origin
    let remote_ref_name_a = "refs/remotes/origin/feature-a";
    let remote_ref_name_b = "refs/remotes/origin/feature-b";
    let commit_remote_a = empty_git_commit(&git_repo, remote_ref_name_a, &[]);
    let commit_remote_b = empty_git_commit(&git_repo, remote_ref_name_b, &[commit_remote_a]);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let view = repo.view();

    assert_eq!(*view.heads(), hashset! { jj_id(commit_remote_b) });
    assert_eq!(view.local_bookmarks().count(), 0);
    assert_eq!(view.all_remote_bookmarks().count(), 2);
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-a", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_a)),
            state: RemoteRefState::New,
        },
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-b", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_b)),
            state: RemoteRefState::New,
        },
    );

    // Delete feature-a remotely and fetch the changes.
    delete_git_ref(&git_repo, remote_ref_name_a);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let view = repo.view();

    // No commits should be abandoned because feature-a is pinned by feature-b.
    // Otherwise, feature-b would have to be rebased locally even though the
    // user haven't made any modifications to these commits yet.
    assert_eq!(*view.heads(), hashset! { jj_id(commit_remote_b) });
    assert_eq!(view.local_bookmarks().count(), 0);
    assert_eq!(view.all_remote_bookmarks().count(), 1);
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-b", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_b)),
            state: RemoteRefState::New,
        },
    );
    Ok(())
}

#[test]
fn test_import_refs_reimport_with_deleted_abandoned_untracked_remote_ref() -> TestResult {
    let test_workspace = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let git_repo = get_git_repo(repo);
    let import_options = default_import_options();

    // Set up linear graph:
    // o feature-b@origin
    // o feature-a@origin
    let remote_ref_name_a = "refs/remotes/origin/feature-a";
    let remote_ref_name_b = "refs/remotes/origin/feature-b";
    let commit_remote_a = empty_git_commit(&git_repo, remote_ref_name_a, &[]);
    let commit_remote_b = empty_git_commit(&git_repo, remote_ref_name_b, &[commit_remote_a]);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let view = repo.view();

    assert_eq!(*view.heads(), hashset! { jj_id(commit_remote_b) });
    assert_eq!(view.local_bookmarks().count(), 0);
    assert_eq!(view.all_remote_bookmarks().count(), 2);
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-a", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_a)),
            state: RemoteRefState::New,
        },
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-b", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_b)),
            state: RemoteRefState::New,
        },
    );

    // Abandon feature-b locally:
    // x feature-b@origin (hidden)
    // o feature-a@origin
    let mut tx = repo.start_transaction();
    let jj_commit_remote_b = tx.repo().store().get_commit(&jj_id(commit_remote_b))?;
    tx.repo_mut().record_abandoned_commit(&jj_commit_remote_b);
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let view = repo.view();
    assert_eq!(*view.heads(), hashset! { jj_id(commit_remote_a) });
    assert_eq!(view.local_bookmarks().count(), 0);
    assert_eq!(view.all_remote_bookmarks().count(), 2);

    // Delete feature-a remotely and fetch the changes.
    delete_git_ref(&git_repo, remote_ref_name_a);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let view = repo.view();

    // The feature-a commit should be abandoned. Since feature-b has already
    // been abandoned, there are no descendant commits to be rebased.
    assert_eq!(
        *view.heads(),
        hashset! { repo.store().root_commit_id().clone() }
    );
    assert_eq!(view.local_bookmarks().count(), 0);
    assert_eq!(view.all_remote_bookmarks().count(), 1);
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature-b", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit_remote_b)),
            state: RemoteRefState::New,
        },
    );
    Ok(())
}

#[test]
fn test_import_refs_reimport_absent_tracked_remote_bookmarks() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = default_import_options();
    let absent_tracked_ref = RemoteRef {
        target: RefTarget::absent(),
        state: RemoteRefState::Tracked,
    };

    // Set up absent tracked refs.
    let mut tx = repo.start_transaction();
    let commit1 = write_random_commit(tx.repo_mut());
    let commit2 = write_random_commit_with_parents(tx.repo_mut(), &[&commit1]);
    tx.repo_mut()
        .set_local_bookmark_target("foo".as_ref(), RefTarget::normal(commit1.id().clone()));
    tx.repo_mut()
        .set_remote_bookmark(remote_symbol("foo", "origin"), absent_tracked_ref.clone());
    tx.repo_mut()
        .set_remote_bookmark(remote_symbol("foo", "upstream"), absent_tracked_ref.clone());
    let repo = tx.commit("test").block_on()?;

    // Import with no change.
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    let repo = tx.commit("test").block_on()?;

    // Absent tracked remote refs shouldn't be deleted.
    assert_eq!(
        repo.view().all_remote_bookmarks().collect_vec(),
        vec![
            (remote_symbol("foo", "origin"), &absent_tracked_ref),
            (remote_symbol("foo", "upstream"), &absent_tracked_ref),
        ]
    );

    // foo: commit1
    // foo@origin: absent -> commit2 (= descendant of commit1)
    git_repo.reference(
        "refs/remotes/origin/foo",
        git_id(&commit2),
        gix::refs::transaction::PreviousValue::Any,
        "test",
    )?;
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    let repo = tx.commit("test").block_on()?;

    // Tracked refs should be merged and their state should be preserved.
    assert_eq!(
        repo.view().get_local_bookmark("foo".as_ref()),
        &RefTarget::normal(commit2.id().clone())
    );
    assert_eq!(
        repo.view()
            .get_remote_bookmark(remote_symbol("foo", "origin")),
        &RemoteRef {
            target: RefTarget::normal(commit2.id().clone()),
            state: RemoteRefState::Tracked,
        }
    );
    assert_eq!(
        repo.view()
            .get_remote_bookmark(remote_symbol("foo", "upstream")),
        &absent_tracked_ref
    );
    Ok(())
}

#[test]
fn test_import_refs_reimport_absent_tracked_remote_tags() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = upstream_track_import_options();
    let absent_tracked_ref = RemoteRef {
        target: RefTarget::absent(),
        state: RemoteRefState::Tracked,
    };

    // Set up absent tracked refs.
    let mut tx = repo.start_transaction();
    let commit1 = write_random_commit(tx.repo_mut());
    let commit2 = write_random_commit(tx.repo_mut());
    let commit3 = write_random_commit(tx.repo_mut());
    tx.repo_mut()
        .set_local_tag_target("bar".as_ref(), RefTarget::normal(commit1.id().clone()));
    tx.repo_mut()
        .set_local_tag_target("foo".as_ref(), RefTarget::normal(commit2.id().clone()));
    tx.repo_mut()
        .set_remote_tag(remote_symbol("bar", "upstream"), absent_tracked_ref.clone());
    tx.repo_mut()
        .set_remote_tag(remote_symbol("foo", "upstream"), absent_tracked_ref.clone());
    let repo = tx.commit("test").block_on()?;

    // Import with no change.
    let mut tx = repo.start_transaction();
    git::import_some_refs(tx.repo_mut(), &import_options, |kind, symbol| {
        kind == GitRefKind::Tag && symbol.remote == "upstream"
    })
    .block_on()?;
    let repo = tx.commit("test").block_on()?;

    // Absent tracked remote refs shouldn't be deleted.
    assert_eq!(
        repo.view().all_remote_tags().collect_vec(),
        vec![
            (remote_symbol("bar", "upstream"), &absent_tracked_ref),
            (remote_symbol("foo", "upstream"), &absent_tracked_ref),
        ]
    );

    // foo: commit2
    // foo@upstream: absent -> commit3 (= sibling of commit4)
    git_repo.reference(
        "refs/jj/remote-tags/upstream/foo",
        git_id(&commit3),
        gix::refs::transaction::PreviousValue::Any,
        "test",
    )?;
    let mut tx = repo.start_transaction();
    git::import_some_refs(tx.repo_mut(), &import_options, |kind, symbol| {
        kind == GitRefKind::Tag && symbol.remote == "upstream"
    })
    .block_on()?;
    let repo = tx.commit("test").block_on()?;

    // Tracked refs should be merged and their state should be preserved.
    assert_eq!(
        repo.view().get_local_tag("foo".as_ref()),
        &RefTarget::from_vec(vec![
            Some(commit2.id().clone()),
            None,
            Some(commit3.id().clone()),
        ]),
    );
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("bar", "upstream")),
        &absent_tracked_ref
    );
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("foo", "upstream")),
        &RemoteRef {
            target: RefTarget::normal(commit3.id().clone()),
            state: RemoteRefState::Tracked,
        }
    );
    Ok(())
}

#[test]
fn test_import_refs_reimport_remote_tags_deleted() -> TestResult {
    let test_workspace = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let import_options = default_import_options();

    // Set up tags that don't exist in Git repo.
    let mut tx = repo.start_transaction();
    let commit1 = write_random_commit(tx.repo_mut());
    let target1 = RefTarget::normal(commit1.id().clone());
    let remote_ref1 = RemoteRef {
        target: target1.clone(),
        state: RemoteRefState::Tracked,
    };
    tx.repo_mut()
        .set_local_tag_target("tag1".as_ref(), target1.clone());
    tx.repo_mut()
        .set_remote_tag(remote_symbol("tag1", "git"), remote_ref1.clone());
    tx.repo_mut()
        .set_remote_tag(remote_symbol("tag1", "origin"), remote_ref1.clone());
    tx.repo_mut()
        .set_git_ref_target("refs/tags/tag1".as_ref(), target1.clone());
    let repo = tx.commit("test").block_on()?;
    let repo = repo.reload_at_head(None).block_on()?;

    // Import "deleted" tags from Git repo.
    let mut tx = repo.start_transaction();
    let stats = git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    assert!(stats.changed_remote_tags.is_empty());

    // The synthetic remote is ignored; real remote tags change only through fetch.
    assert_eq!(repo.view().get_local_tag("tag1".as_ref()), &target1);
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag1", "git")),
        &RemoteRef::absent()
    );
    // Since Git doesn't have real remote tags, other remote tags shouldn't be
    // updated.
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag1", "origin")),
        &remote_ref1
    );
    Ok(())
}

#[test]
fn test_import_refs_reimport_all_from_root_removed() -> TestResult {
    // Test that if a chain of commits all the way from the root gets unreferenced,
    // we abandon the whole stack, but not including the root commit.
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = upstream_track_import_options();

    let commit = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[]);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    // Test the setup
    assert!(tx.repo().view().heads().contains(&jj_id(commit)));

    // Remove all git refs and re-import
    git_repo
        .find_reference("refs/remotes/upstream/main")?
        .delete()?;
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    assert!(!tx.repo().view().heads().contains(&jj_id(commit)));
    Ok(())
}

#[test]
fn test_import_refs_reimport_abandoning_disabled() -> TestResult {
    // Test that we don't abandoned unreachable commits if configured not to
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = GitImportOptions {
        abandon_unreachable_commits: false,
        ..upstream_track_import_options()
    };

    let commit1 = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[]);
    let commit2 = empty_git_commit(&git_repo, "refs/remotes/upstream/delete-me", &[commit1]);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    // Test the setup
    assert!(tx.repo().view().heads().contains(&jj_id(commit2)));

    // Remove the `delete-me` bookmark and re-import
    git_repo
        .find_reference("refs/remotes/upstream/delete-me")?
        .delete()?;
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    assert!(tx.repo().view().heads().contains(&jj_id(commit2)));
    Ok(())
}

#[test]
fn test_import_refs_reimport_conflicted_remote_bookmark() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = upstream_track_import_options();

    let commit1 = empty_git_commit(&git_repo, "refs/remotes/upstream/commit1", &[]);
    git_ref(&git_repo, "refs/remotes/origin/main", commit1);
    let mut tx1 = repo.start_transaction();
    git::import_refs(tx1.repo_mut(), &import_options).block_on()?;

    let commit2 = empty_git_commit(&git_repo, "refs/remotes/upstream/commit2", &[]);
    git_ref(&git_repo, "refs/remotes/origin/main", commit2);
    let mut tx2 = repo.start_transaction();
    git::import_refs(tx2.repo_mut(), &import_options).block_on()?;

    // Remote bookmark can diverge by divergent operations (like `jj git fetch`)
    let repo = commit_transactions(vec![tx1, tx2]);
    assert_eq!(
        repo.view().get_git_ref("refs/remotes/origin/main".as_ref()),
        &RefTarget::from_legacy_form([], [jj_id(commit1), jj_id(commit2)]),
    );
    assert_eq!(
        repo.view()
            .get_remote_bookmark(remote_symbol("main", "origin")),
        &RemoteRef {
            target: RefTarget::from_legacy_form([], [jj_id(commit1), jj_id(commit2)]),
            state: RemoteRefState::New,
        },
    );

    // The conflict can be resolved by importing the current Git state
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    assert_eq!(
        repo.view().get_git_ref("refs/remotes/origin/main".as_ref()),
        &RefTarget::normal(jj_id(commit2)),
    );
    assert_eq!(
        repo.view()
            .get_remote_bookmark(remote_symbol("main", "origin")),
        &RemoteRef {
            target: RefTarget::normal(jj_id(commit2)),
            state: RemoteRefState::New,
        },
    );
    Ok(())
}

#[test]
fn test_import_refs_reserved_remote_name() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = default_import_options();

    empty_git_commit(&git_repo, "refs/remotes/git/main", &[]);
    empty_git_commit(&git_repo, "refs/remotes/gita/main", &[]);

    let mut tx = repo.start_transaction();
    let stats = git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    assert_eq!(stats.failed_ref_names, ["refs/remotes/git/main"]);
    let view = tx.repo().view();
    assert_eq!(
        view.git_refs().keys().collect_vec(),
        ["refs/remotes/gita/main"]
    );
    assert_eq!(
        view.all_remote_bookmarks()
            .map(|(symbol, _)| symbol)
            .collect_vec(),
        [remote_symbol("main", "gita")]
    );
    Ok(())
}

#[test]
fn test_import_some_refs() -> TestResult {
    let test_workspace = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let git_repo = get_git_repo(repo);
    let import_options = auto_track_import_options();

    let commit_main = empty_git_commit(&git_repo, "refs/remotes/origin/main", &[]);
    let commit_feat1 = empty_git_commit(&git_repo, "refs/remotes/origin/feature1", &[commit_main]);
    let commit_feat2 = empty_git_commit(&git_repo, "refs/remotes/origin/feature2", &[commit_feat1]);
    let commit_feat3 = empty_git_commit(&git_repo, "refs/remotes/origin/feature3", &[commit_feat1]);
    let commit_feat4 = empty_git_commit(&git_repo, "refs/remotes/origin/feature4", &[commit_feat3]);
    let commit_ign = empty_git_commit(&git_repo, "refs/remotes/origin/ignored", &[]);

    // Import bookmarks feature1, feature2, and feature3.
    let mut tx = repo.start_transaction();
    git::import_some_refs(tx.repo_mut(), &import_options, |kind, symbol| {
        kind == GitRefKind::Bookmark
            && symbol.remote == "origin"
            && symbol.name.as_str().starts_with("feature")
    })
    .block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;

    // There are two heads, feature2 and feature4.
    let view = repo.view();
    let expected_heads = hashset! {
            jj_id(commit_feat2),
            jj_id(commit_feat4),
    };
    assert_eq!(*view.heads(), expected_heads);

    // Check that bookmarks feature[1-4] have been locally imported and are known to
    // be present on origin as well.
    assert_eq!(view.bookmarks().count(), 4);
    let commit_feat1_remote_ref = RemoteRef {
        target: RefTarget::normal(jj_id(commit_feat1)),
        state: RemoteRefState::Tracked,
    };
    let commit_feat2_remote_ref = RemoteRef {
        target: RefTarget::normal(jj_id(commit_feat2)),
        state: RemoteRefState::Tracked,
    };
    let commit_feat3_remote_ref = RemoteRef {
        target: RefTarget::normal(jj_id(commit_feat3)),
        state: RemoteRefState::Tracked,
    };
    let commit_feat4_remote_ref = RemoteRef {
        target: RefTarget::normal(jj_id(commit_feat4)),
        state: RemoteRefState::Tracked,
    };
    assert_eq!(
        view.get_local_bookmark("feature1".as_ref()),
        &RefTarget::normal(jj_id(commit_feat1))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature1", "origin")),
        &commit_feat1_remote_ref
    );
    assert_eq!(
        view.get_local_bookmark("feature2".as_ref()),
        &RefTarget::normal(jj_id(commit_feat2))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature2", "origin")),
        &commit_feat2_remote_ref
    );
    assert_eq!(
        view.get_local_bookmark("feature3".as_ref()),
        &RefTarget::normal(jj_id(commit_feat3))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature3", "origin")),
        &commit_feat3_remote_ref
    );
    assert_eq!(
        view.get_local_bookmark("feature4".as_ref()),
        &RefTarget::normal(jj_id(commit_feat4))
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("feature4", "origin")),
        &commit_feat4_remote_ref
    );
    assert!(view.get_local_bookmark("main".as_ref()).is_absent());
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("main", "git")),
        &RemoteRef::absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("main", "origin")),
        &RemoteRef::absent()
    );
    assert!(!view.heads().contains(&jj_id(commit_main)));
    assert!(view.get_local_bookmark("ignored".as_ref()).is_absent());
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("ignored", "git")),
        &RemoteRef::absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("ignored", "origin")),
        &RemoteRef::absent()
    );
    assert!(!view.heads().contains(&jj_id(commit_ign)));

    // Delete bookmark feature1, feature3 and feature4 in git repository and import
    // bookmark feature2 only. That should have no impact on the jj repository.
    delete_git_ref(&git_repo, "refs/remotes/origin/feature1");
    delete_git_ref(&git_repo, "refs/remotes/origin/feature3");
    delete_git_ref(&git_repo, "refs/remotes/origin/feature4");
    let mut tx = repo.start_transaction();
    git::import_some_refs(tx.repo_mut(), &import_options, |kind, symbol| {
        kind == GitRefKind::Bookmark && symbol.remote == "origin" && symbol.name == "feature2"
    })
    .block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;

    // feature2 and feature4 will still be heads, and all four bookmarks should be
    // present.
    let view = repo.view();
    assert_eq!(view.bookmarks().count(), 4);
    assert_eq!(*view.heads(), expected_heads);

    // Import feature1: this should cause the bookmark to be deleted, but the
    // corresponding commit should stay because it is reachable from feature2.
    let mut tx = repo.start_transaction();
    git::import_some_refs(tx.repo_mut(), &import_options, |kind, symbol| {
        kind == GitRefKind::Bookmark && symbol.remote == "origin" && symbol.name == "feature1"
    })
    .block_on()?;
    // No descendant should be rewritten.
    assert_eq!(tx.repo_mut().rebase_descendants().block_on()?, 0);
    let repo = tx.commit("test").block_on()?;

    // feature2 and feature4 should still be the heads, and all three bookmarks
    // feature2, feature3, and feature3 should exist.
    let view = repo.view();
    assert_eq!(view.bookmarks().count(), 3);
    assert_eq!(*view.heads(), expected_heads);

    // Import feature3: this should cause the bookmark to be deleted, but
    // feature4 should be left alone even though it is no longer in git.
    let mut tx = repo.start_transaction();
    git::import_some_refs(tx.repo_mut(), &import_options, |kind, symbol| {
        kind == GitRefKind::Bookmark && symbol.remote == "origin" && symbol.name == "feature3"
    })
    .block_on()?;
    // No descendant should be rewritten
    assert_eq!(tx.repo_mut().rebase_descendants().block_on()?, 0);
    let repo = tx.commit("test").block_on()?;

    // feature2 and feature4 should still be the heads, and both bookmarks
    // should exist.
    let view = repo.view();
    assert_eq!(view.bookmarks().count(), 2);
    assert_eq!(*view.heads(), expected_heads);

    // Import feature4: both the head and the bookmark will disappear.
    let mut tx = repo.start_transaction();
    git::import_some_refs(tx.repo_mut(), &import_options, |kind, symbol| {
        kind == GitRefKind::Bookmark && symbol.remote == "origin" && symbol.name == "feature4"
    })
    .block_on()?;
    // No descendant should be rewritten
    assert_eq!(tx.repo_mut().rebase_descendants().block_on()?, 0);
    let repo = tx.commit("test").block_on()?;

    // feature2 should now be the only head and only bookmark.
    let view = repo.view();
    assert_eq!(view.bookmarks().count(), 1);
    let expected_heads = hashset! {
            jj_id(commit_feat2),
    };
    assert_eq!(*view.heads(), expected_heads);
    Ok(())
}

fn git_ref(git_repo: &gix::Repository, name: &str, target: gix::ObjectId) {
    git_repo
        .reference(name, target, gix::refs::transaction::PreviousValue::Any, "")
        .unwrap();
}

fn delete_git_ref(git_repo: &gix::Repository, name: &str) {
    git_repo.find_reference(name).unwrap().delete().unwrap();
}

struct GitRepoData {
    _temp_dir: TempDir,
    origin_repo: gix::Repository,
    git_repo: gix::Repository,
    repo: Arc<ReadonlyRepo>,
}

impl GitRepoData {
    fn create() -> Self {
        let settings = testutils::user_settings();
        let temp_dir = testutils::new_temp_dir();
        let origin_repo_dir = temp_dir.path().join("source");
        let origin_repo = testutils::git::init_bare(&origin_repo_dir);
        let jj_repo_dir = temp_dir.path().join("jj");
        std::fs::create_dir(&jj_repo_dir).unwrap();
        let store_initializers = StoreInitializers {
            backend: &git_backend_initializer(|git_settings, store_path| {
                clone_internal_git_backend(git_settings, store_path, &origin_repo_dir)
            }),
            ..default_store_initializers()
        };
        let repo = store_initializers
            .init_repo(
                &settings,
                &jj_repo_dir,
                signer_from_settings(&settings).unwrap(),
            )
            .block_on()
            .unwrap();
        let git_repo = get_git_repo(&repo);
        Self {
            _temp_dir: temp_dir,
            origin_repo,
            git_repo,
            repo,
        }
    }
}

#[test]
fn test_import_refs_empty_git_repo() -> TestResult {
    let test_data = GitRepoData::create();
    let import_options = default_import_options();
    let heads_before = test_data.repo.view().heads().clone();
    let mut tx = test_data.repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    assert_eq!(*repo.view().heads(), heads_before);
    assert_eq!(repo.view().bookmarks().count(), 0);
    assert_eq!(repo.view().local_tags().count(), 0);
    assert_eq!(repo.view().git_refs().len(), 0);
    assert!(repo.view().git_head(WorkspaceName::DEFAULT).is_absent());
    Ok(())
}

#[test]
fn test_import_refs_missing_git_commit() -> TestResult {
    let test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &test_workspace.repo;
    let git_repo = get_git_repo(repo);
    let import_options = upstream_track_import_options();

    let commit1 = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[]);
    empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[commit1]);
    let shard = hex_util::encode_hex(&commit1.as_bytes()[..1]);
    let object_basename = hex_util::encode_hex(&commit1.as_bytes()[1..]);
    let object_store_path = git_repo.path().join("objects");
    let object_file = object_store_path.join(&shard).join(object_basename);
    let backup_object_file = object_store_path.join(&shard).join("backup");
    assert!(object_file.exists());

    // Missing commit is ancestor of ref
    testutils::git::set_symbolic_reference(&git_repo, "HEAD", "refs/remotes/upstream/unborn");
    fs::rename(&object_file, &backup_object_file)?;
    let mut tx = repo.start_transaction();
    let result = git::import_refs(tx.repo_mut(), &import_options).block_on();
    assert_matches!(
        result,
        Err(GitImportError::MissingRefAncestor {
            symbol,
            err: BackendError::ObjectNotFound { .. }
        }) if symbol == remote_symbol("main", "upstream")
    );

    // Missing commit is pointed to by ref: the ref is ignored as we don't know
    // if the missing object is a commit or not.
    fs::rename(&backup_object_file, &object_file)?;
    git_repo.reference(
        "refs/remotes/upstream/main",
        commit1,
        gix::refs::transaction::PreviousValue::Any,
        "test",
    )?;
    testutils::git::set_symbolic_reference(&git_repo, "HEAD", "refs/remotes/upstream/unborn");
    fs::rename(&object_file, &backup_object_file)?;
    let mut tx = repo.start_transaction();
    let result = git::import_refs(tx.repo_mut(), &import_options).block_on();
    assert!(result.is_ok());

    Ok(())
}

#[test]
fn test_init() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let git_repo_dir = temp_dir.path().join("git");
    let jj_repo_dir = temp_dir.path().join("jj");
    let git_repo = testutils::git::init_bare(git_repo_dir);
    let initial_git_commit = empty_git_commit(&git_repo, "refs/heads/main", &[]);
    std::fs::create_dir(&jj_repo_dir)?;
    let store_initializers = StoreInitializers {
        backend: &git_backend_initializer(|git_settings, store_path| {
            clone_internal_git_backend(git_settings, store_path, git_repo.path())
        }),
        ..default_store_initializers()
    };
    let repo = &store_initializers
        .init_repo(&settings, &jj_repo_dir, signer_from_settings(&settings)?)
        .block_on()?;
    // The refs were *not* imported -- it's the caller's responsibility to import
    // any refs they care about.
    assert!(!repo.view().heads().contains(&jj_id(initial_git_commit)));
    Ok(())
}

#[test]
fn test_fetch_empty_repo() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();

    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    fetch_all_with(&mut fetcher, "origin".as_ref())?;
    let default_branch = fetcher.get_default_branch("origin".as_ref())?;
    let stats = fetcher.import_refs().block_on()?;
    // No default bookmark and no refs
    assert_eq!(default_branch, None);
    assert!(stats.abandoned_commits.is_empty());
    assert!(stats.rewritten_commit_ids.is_empty());
    assert_eq!(*tx.repo().view().git_refs(), btreemap! {});
    assert_eq!(tx.repo().view().bookmarks().count(), 0);
    Ok(())
}

#[test]
fn test_fetch_initial_commit_head_is_not_set() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let initial_git_commit = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);

    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    fetch_all_with(&mut fetcher, "origin".as_ref())?;
    let default_branch = fetcher.get_default_branch("origin".as_ref())?;
    let stats = fetcher.import_refs().block_on()?;
    // No default bookmark because the origin repo's HEAD wasn't set
    assert_eq!(default_branch, None);
    assert!(stats.abandoned_commits.is_empty());
    assert!(stats.rewritten_commit_ids.is_empty());
    let repo = tx.commit("test").block_on()?;
    // The initial commit is visible after git_fetch().
    let view = repo.view();
    assert!(view.heads().contains(&jj_id(initial_git_commit)));
    let initial_commit_target = RefTarget::normal(jj_id(initial_git_commit));
    let initial_commit_remote_ref = RemoteRef {
        target: initial_commit_target.clone(),
        state: RemoteRefState::New,
    };
    assert_eq!(
        view.bookmarks().collect::<BTreeMap<_, _>>(),
        btreemap! {
            "main".as_ref() => LocalRemoteRefTarget {
                local_target: &ABSENT_REF_TARGET,
                remote_refs: vec![
                    ("origin".as_ref(), &initial_commit_remote_ref),
                ],
            },
        }
    );

    Ok(())
}

#[test]
fn test_fetch_initial_commit_head_is_set() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let initial_git_commit = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);
    testutils::git::set_symbolic_reference(&test_data.origin_repo, "HEAD", "refs/heads/main");
    let new_git_commit = empty_git_commit(
        &test_data.origin_repo,
        "refs/heads/main",
        &[initial_git_commit],
    );
    test_data.origin_repo.reference(
        "refs/tags/v1.0",
        new_git_commit,
        gix::refs::transaction::PreviousValue::MustNotExist,
        "",
    )?;

    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    fetch_all_with(&mut fetcher, "origin".as_ref())?;
    let default_branch = fetcher.get_default_branch("origin".as_ref())?;
    let stats = fetcher.import_refs().block_on()?;

    assert_eq!(default_branch, Some("main".into()));
    assert!(stats.abandoned_commits.is_empty());
    assert!(stats.rewritten_commit_ids.is_empty());
    Ok(())
}

#[test]
fn test_fetch_success() -> TestResult {
    let mut test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = auto_track_import_options();
    let initial_git_commit = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);

    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options.clone(), &import_options)?;
    fetch_all_with(&mut fetcher, "origin".as_ref())?;
    fetcher.import_refs().block_on()?;
    test_data.repo = tx.commit("test").block_on()?;

    testutils::git::set_symbolic_reference(&test_data.origin_repo, "HEAD", "refs/heads/main");
    let new_git_commit = empty_git_commit(
        &test_data.origin_repo,
        "refs/heads/main",
        &[initial_git_commit],
    );
    test_data.origin_repo.reference(
        "refs/tags/v1.0",
        new_git_commit,
        gix::refs::transaction::PreviousValue::MustNotExist,
        "",
    )?;

    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    fetch_all_with(&mut fetcher, "origin".as_ref())?;
    let default_branch = fetcher.get_default_branch("origin".as_ref())?;
    let stats = fetcher.import_refs().block_on()?;
    // The default bookmark is "main"
    assert_eq!(default_branch, Some("main".into()));
    assert!(stats.abandoned_commits.is_empty());
    assert!(stats.rewritten_commit_ids.is_empty());
    let repo = tx.commit("test").block_on()?;
    // The new commit is visible after we fetch again
    let view = repo.view();
    assert!(view.heads().contains(&jj_id(new_git_commit)));
    let new_commit_target = RefTarget::normal(jj_id(new_git_commit));
    let new_commit_remote_ref = RemoteRef {
        target: new_commit_target.clone(),
        state: RemoteRefState::Tracked,
    };
    assert_eq!(
        view.bookmarks().collect::<BTreeMap<_, _>>(),
        btreemap! {
            "main".as_ref() => LocalRemoteRefTarget {
                local_target: &new_commit_target,
                remote_refs: vec![
                    ("origin".as_ref(), &new_commit_remote_ref),
                ],
            },
        }
    );
    assert_eq!(
        view.local_tags().collect_vec(),
        vec![("v1.0".as_ref(), &new_commit_target)],
    );
    assert_eq!(
        view.all_remote_tags().collect_vec(),
        vec![(remote_symbol("v1.0", "origin"), &new_commit_remote_ref)]
    );

    Ok(())
}

#[test]
fn test_fetch_prune_deleted_ref() -> TestResult {
    let test_data = GitRepoData::create();
    let commit = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);

    let mut tx = test_data.repo.start_transaction();
    fetch_import_all(tx.repo_mut(), "origin".as_ref());
    tx.repo_mut()
        .track_remote_bookmark(remote_symbol("main", "origin"))
        .block_on()?;
    // Test the setup
    assert!(tx.repo().get_local_bookmark("main".as_ref()).is_present());
    assert!(
        tx.repo()
            .get_remote_bookmark(remote_symbol("main", "origin"))
            .is_present()
    );

    test_data
        .origin_repo
        .find_reference("refs/heads/main")?
        .delete()?;
    // After re-fetching, the bookmark should be deleted
    let stats = fetch_import_all(tx.repo_mut(), "origin".as_ref());
    assert_eq!(
        stats.abandoned_commits.iter().map(Commit::id).collect_vec(),
        vec![&jj_id(commit)]
    );
    assert!(stats.rewritten_commit_ids.is_empty());
    assert!(tx.repo().get_local_bookmark("main".as_ref()).is_absent());
    assert_eq!(
        tx.repo_mut()
            .get_remote_bookmark(remote_symbol("main", "origin")),
        &RemoteRef::absent()
    );
    Ok(())
}

#[test]
fn test_fetch_no_default_branch() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let initial_git_commit = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);

    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options.clone(), &import_options)?;
    fetch_all_with(&mut fetcher, "origin".as_ref())?;
    fetcher.import_refs().block_on()?;

    empty_git_commit(
        &test_data.origin_repo,
        "refs/heads/main",
        &[initial_git_commit],
    );
    // It's actually not enough to have a detached HEAD, it also needs to point to a
    // commit without a bookmark (that's possibly a bug in Git *and* libgit2), so
    // we point it to initial_git_commit.
    testutils::git::set_head_to_id(&test_data.origin_repo, initial_git_commit);

    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    fetch_all_with(&mut fetcher, "origin".as_ref())?;
    let default_branch = fetcher.get_default_branch("origin".as_ref())?;
    fetcher.import_refs().block_on()?;
    // There is no default bookmark
    assert_eq!(default_branch, None);
    Ok(())
}

#[test]
fn test_fetch_empty_refspecs() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);

    // Base refspecs shouldn't be respected
    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    let ref_expr = GitFetchRefExpression {
        bookmark: StringExpression::none(),
        tag: StringExpression::none(),
    };
    fetch_with(&mut fetcher, "origin".as_ref(), &ref_expr)?;
    fetcher.import_refs().block_on()?;
    assert_eq!(
        tx.repo_mut()
            .get_remote_bookmark(remote_symbol("main", "origin")),
        &RemoteRef::absent()
    );
    // No remote refs should have been fetched
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    assert_eq!(
        tx.repo_mut()
            .get_remote_bookmark(remote_symbol("main", "origin")),
        &RemoteRef::absent()
    );
    Ok(())
}

#[test]
fn test_fetch_environment_options() -> TestResult {
    let temp_dir = testutils::new_temp_dir();
    let test_data = GitRepoData::create();

    let import_options = default_import_options();
    let mut subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let trace_path = temp_dir.path().join("git-trace.log");
    subprocess_options
        .environment
        .insert("GIT_TRACE".into(), trace_path.clone().into());

    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    fetch_all_with(&mut fetcher, "origin".as_ref())?;

    assert!(trace_path.exists());
    Ok(())
}

#[test]
fn test_load_default_fetch_bookmarks() -> TestResult {
    let mut test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let git_repo = get_git_repo(&test_repo.repo);
    let config = git_repo.config_snapshot().clone();

    // NB: gix doesn't seem to round-trip some of these refspecs even though
    // they parse fine, so we'll update the config file here directly
    std::fs::OpenOptions::new()
        .append(true)
        .open(
            config
                .meta()
                .path
                .as_ref()
                .expect("failed to find config file"),
        )
        .expect("failed to open config file")
        .write_all(
            br#"
            [remote "origin"]
            url = /dev/null
            # Valid
            fetch = +refs/heads/main:refs/remotes/origin/main
            fetch = +refs/heads/foo*:refs/remotes/origin/foo*
            fetch = ^refs/heads/excluded
            fetch = ^refs/heads/fooqux
            # Invalid
            fetch = +refs/heads/src-only
            fetch = refs/heads/non-forced
            fetch = refs/heads/non-forced:refs/remotes/origin/non-forced
            fetch = +refs/heads/wrong-dst:refs/remotes/tags/wrong-dst
            fetch = +refs/heads/wrong-remote:refs/remotes/origin2/wrong-remote
            fetch = +refs/tags/wrong-src:refs/remotes/origin/wrong-src
            fetch = ^refs/tags/unsupported

            [remote "positive-only"]
            url = /dev/null
            fetch = +refs/heads/*:refs/remotes/positive-only/*
            "#,
        )
        .expect("failed to update config file");

    // Reload after Git configuration change.
    test_repo.repo = test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());
    let git_repo = get_git_repo(&test_repo.repo);

    let (IgnoredRefspecs(ignored_refspecs), bookmark_expr) =
        load_default_fetch_bookmarks("origin".as_ref(), &git_repo)
            .expect("failed to load refspecs");

    let mut warnings = String::new();
    for IgnoredRefspec { refspec, reason } in ignored_refspecs {
        warnings.push_str(reason);
        warnings.push_str(": ");
        warnings.push_str(&String::from_utf8_lossy(&refspec));
        warnings.push('\n');
    }

    insta::assert_snapshot!(warnings, @"
    fetch-only refspecs are not supported: refs/heads/non-forced
    fetch-only refspecs are not supported: refs/heads/src-only
    only refs/heads/ is supported for refspec sources: ^refs/tags/unsupported
    non-forced refspecs are not supported: refs/heads/non-forced:refs/remotes/origin/non-forced
    remote renaming not supported: +refs/heads/wrong-dst:refs/remotes/tags/wrong-dst
    remote renaming not supported: +refs/heads/wrong-remote:refs/remotes/origin2/wrong-remote
    only refs/heads/ is supported for refspec sources: +refs/tags/wrong-src:refs/remotes/origin/wrong-src
    ");

    insta::assert_debug_snapshot!(bookmark_expr, @r#"
    Intersection(
        Union(
            Pattern(
                Glob(
                    GlobPattern(
                        "foo*",
                    ),
                ),
            ),
            Pattern(
                Exact(
                    "main",
                ),
            ),
        ),
        NotIn(
            Union(
                Pattern(
                    Exact(
                        "excluded",
                    ),
                ),
                Pattern(
                    Exact(
                        "fooqux",
                    ),
                ),
            ),
        ),
    )
    "#);

    let (IgnoredRefspecs(ignored_refspecs), bookmark_expr) =
        load_default_fetch_bookmarks("positive-only".as_ref(), &git_repo)
            .expect("failed to load refspecs");
    assert!(ignored_refspecs.is_empty());
    insta::assert_debug_snapshot!(bookmark_expr, @r#"
    Pattern(
        Glob(
            GlobPattern(
                "*",
            ),
        ),
    )
    "#);
    Ok(())
}

#[test]
fn test_load_default_fetch_bookmarks_invalid_configuration() -> TestResult {
    let mut test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let git_repo = get_git_repo(&test_repo.repo);
    let config = git_repo.config_snapshot().clone();

    // These refspecs are already rejected by gix, but we want to assert the error
    // reporting here
    std::fs::OpenOptions::new()
        .append(true)
        .open(
            config
                .meta()
                .path
                .as_ref()
                .expect("failed to find config file"),
        )
        .expect("failed to open config file")
        .write_all(
            br#"
            [remote "first"]
            url = /dev/null
            fetch = +refs/heads/bad*pattern*:refs/remotes/heads/bad*pattern*
            [remote "second"]
            url = /dev/null
            fetch = +refs/heads/badpattern?:refs/remotes/heads/badpattern?
            [remote "third"]
            url = /dev/null
            fetch = +refs/heads/bad[pat]:refs/remotes/heads/bad[pat]
            "#,
        )
        .expect("failed to update config file");

    // Reload after Git configuration change.
    test_repo.repo = test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());
    let git_repo = get_git_repo(&test_repo.repo);

    let first_err = load_default_fetch_bookmarks("first".as_ref(), &git_repo).unwrap_err();
    let second_err = load_default_fetch_bookmarks("second".as_ref(), &git_repo).unwrap_err();
    let third_err = load_default_fetch_bookmarks("third".as_ref(), &git_repo).unwrap_err();

    insta::assert_snapshot!(format!("{first_err:#?}\n{second_err:#?}\n{third_err:#?}"), @r#"
    InvalidRemoteConfiguration(
        RemoteNameBuf(
            "first",
        ),
        fetch ref-spec under `remote.first` was invalid, input="first"
        
        Caused by:
            0: Could not parse refspec, input="+refs/heads/bad*pattern*:refs/remotes/heads/bad*pattern*", key="remote.<name>.fetch"
            1: refspec patterns may only contain a single '*' character, input="refs/heads/bad*pattern*",
    )
    InvalidRemoteConfiguration(
        RemoteNameBuf(
            "second",
        ),
        fetch ref-spec under `remote.second` was invalid, input="second"
        
        Caused by:
            0: Could not parse refspec, input="+refs/heads/badpattern?:refs/remotes/heads/badpattern?", key="remote.<name>.fetch"
            1: Reference name contains invalid byte: "?",
    )
    InvalidRemoteConfiguration(
        RemoteNameBuf(
            "third",
        ),
        fetch ref-spec under `remote.third` was invalid, input="third"
        
        Caused by:
            0: Could not parse refspec, input="+refs/heads/bad[pat]:refs/remotes/heads/bad[pat]", key="remote.<name>.fetch"
            1: Reference name contains invalid byte: "[",
    )
    "#);
    Ok(())
}

#[test]
fn test_fetch_no_such_remote() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    let result = fetch_all_with(&mut fetcher, "invalid-remote".as_ref());
    assert_matches!(result, Err(GitFetchError::NoSuchRemote(_)));
    Ok(())
}

#[test]
fn test_fetch_multiple_branches() -> TestResult {
    let test_data = GitRepoData::create();
    let _initial_git_commit = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();

    let mut tx = test_data.repo.start_transaction();
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)?;
    let ref_expr = GitFetchRefExpression {
        bookmark: StringExpression::union_all(vec![
            StringExpression::exact("main"),
            StringExpression::exact("noexist1"),
            StringExpression::exact("noexist2"),
        ]),
        tag: StringExpression::none(),
    };
    fetch_with(&mut fetcher, "origin".as_ref(), &ref_expr)?;
    let stats = fetcher.import_refs().block_on()?;

    assert_eq!(
        stats
            .changed_remote_bookmarks
            .iter()
            .map(|update| &update.symbol)
            .collect_vec(),
        [remote_symbol("main", "origin")]
    );
    Ok(())
}

#[test]
fn test_fetch_prune_deleted_refs_with_explicit_patterns() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let fetch_import = |mut_repo: &mut MutableRepo| -> TestResult {
        let mut fetcher = GitFetch::new(mut_repo, subprocess_options.clone(), &import_options)?;
        let ref_expr = GitFetchRefExpression {
            bookmark: StringExpression::exact("main"),
            tag: StringExpression::exact("v1"),
        };
        fetch_with(&mut fetcher, "origin".as_ref(), &ref_expr)?;
        fetcher.import_refs().block_on()?;
        Ok(())
    };

    empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);
    empty_git_commit(&test_data.origin_repo, "refs/tags/v1", &[]);
    // Keep the remote nonempty after deleting refs
    empty_git_commit(&test_data.origin_repo, "refs/heads/keep", &[]);

    let mut tx = test_data.repo.start_transaction();
    fetch_import(tx.repo_mut())?;

    assert!(
        tx.repo()
            .get_remote_bookmark(remote_symbol("main", "origin"))
            .is_present()
    );
    assert!(
        tx.repo()
            .get_remote_tag(remote_symbol("v1", "origin"))
            .is_present()
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference("refs/remotes/origin/main")?
            .is_some(),
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference("refs/jj/remote-tags/origin/v1")?
            .is_some()
    );

    delete_git_ref(&test_data.origin_repo, "refs/heads/main");
    delete_git_ref(&test_data.origin_repo, "refs/tags/v1");
    fetch_import(tx.repo_mut())?;

    // Deleted bookmarks and tags should be pruned
    assert!(
        tx.repo()
            .get_remote_bookmark(remote_symbol("main", "origin"))
            .is_absent()
    );
    assert!(
        tx.repo()
            .get_remote_tag(remote_symbol("v1", "origin"))
            .is_absent()
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference("refs/remotes/origin/main")?
            .is_none(),
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference("refs/jj/remote-tags/origin/v1")?
            .is_none()
    );

    Ok(())
}

#[test_case("foo/bar", "foo"; "nested to parent")]
#[test_case("foo", "foo/bar"; "parent to nested")]
fn test_fetch_prune_renamed_bookmark_with_path_conflict(
    old_name: &str,
    new_name: &str,
) -> TestResult {
    let test_data = GitRepoData::create();
    let old_ref = format!("refs/heads/{old_name}");
    let new_ref = format!("refs/heads/{new_name}");
    let commit = empty_git_commit(&test_data.origin_repo, &old_ref, &[]);

    let mut tx = test_data.repo.start_transaction();
    fetch_import_all(tx.repo_mut(), "origin".as_ref());
    assert!(
        tx.repo()
            .get_remote_bookmark(remote_symbol(old_name, "origin"))
            .is_present()
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference(&format!("refs/remotes/origin/{old_name}"))?
            .is_some()
    );

    // The old and new ref names conflict in Git's loose ref storage.
    delete_git_ref(&test_data.origin_repo, &old_ref);
    git_ref(&test_data.origin_repo, &new_ref, commit);

    fetch_import_all(tx.repo_mut(), "origin".as_ref());
    assert!(
        tx.repo()
            .get_remote_bookmark(remote_symbol(old_name, "origin"))
            .is_absent()
    );
    assert!(
        tx.repo()
            .get_remote_bookmark(remote_symbol(new_name, "origin"))
            .is_present()
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference(&format!("refs/remotes/origin/{new_name}"))?
            .is_some()
    );

    Ok(())
}

#[test_case("foo/bar", "foo"; "nested to parent")]
#[test_case("foo", "foo/bar"; "parent to nested")]
fn test_fetch_prune_renamed_tag_with_path_conflict(old_name: &str, new_name: &str) -> TestResult {
    let test_data = GitRepoData::create();
    let old_ref = format!("refs/tags/{old_name}");
    let new_ref = format!("refs/tags/{new_name}");
    let commit = empty_git_commit(&test_data.origin_repo, &old_ref, &[]);

    let mut tx = test_data.repo.start_transaction();
    fetch_import_all(tx.repo_mut(), "origin".as_ref());
    assert!(
        tx.repo()
            .get_remote_tag(remote_symbol(old_name, "origin"))
            .is_present()
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference(&format!("refs/jj/remote-tags/origin/{old_name}"))?
            .is_some()
    );

    // The old and new ref names conflict in Git's loose ref storage.
    delete_git_ref(&test_data.origin_repo, &old_ref);
    git_ref(&test_data.origin_repo, &new_ref, commit);

    fetch_import_all(tx.repo_mut(), "origin".as_ref());
    assert!(
        tx.repo()
            .get_remote_tag(remote_symbol(old_name, "origin"))
            .is_absent()
    );
    assert!(
        tx.repo()
            .get_remote_tag(remote_symbol(new_name, "origin"))
            .is_present()
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference(&format!("refs/jj/remote-tags/origin/{new_name}"))?
            .is_some()
    );

    Ok(())
}

#[test]
fn test_fetch_local_remote_conflicts() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = auto_track_import_options();

    let fetch_import = |mut_repo: &mut MutableRepo| {
        let mut fetcher =
            GitFetch::new(mut_repo, subprocess_options.clone(), &import_options).unwrap();
        fetch_all_with(&mut fetcher, "origin".as_ref()).unwrap();
        fetcher.import_refs().block_on().unwrap()
    };

    // Create bookmark and tag at remote.
    let commit1 = empty_git_commit(&test_data.origin_repo, "refs/heads/bookmark", &[]);
    git_ref(&test_data.origin_repo, "refs/tags/tag", commit1);

    // Create bookmark and tag of the same name locally.
    let mut tx = test_data.repo.start_transaction();
    let commit2 = write_random_commit(tx.repo_mut());
    let target2 = RefTarget::normal(commit2.id().clone());
    let commit3 = write_random_commit(tx.repo_mut());
    let target3 = RefTarget::normal(commit3.id().clone());
    tx.repo_mut()
        .set_local_bookmark_target("bookmark".as_ref(), target2.clone());
    tx.repo_mut()
        .set_local_tag_target("tag".as_ref(), target3.clone());

    // Fetch and track bookmark and tag.
    let stats = fetch_import(tx.repo_mut());
    let repo = tx.commit("test").block_on()?;
    assert_eq!(stats.changed_remote_bookmarks.len(), 1);
    assert_eq!(stats.changed_remote_tags.len(), 1);

    let conflicted_target2 =
        RefTarget::from_vec(vec![Some(commit2.id().clone()), None, Some(jj_id(commit1))]);
    let conflicted_target3 =
        RefTarget::from_vec(vec![Some(commit3.id().clone()), None, Some(jj_id(commit1))]);
    assert_eq!(
        repo.view().get_local_bookmark("bookmark".as_ref()),
        &conflicted_target2
    );
    assert_eq!(
        repo.view().get_local_tag("tag".as_ref()),
        &conflicted_target3
    );
    Ok(())
}

#[test]
fn test_fetch_with_tag_changes() -> TestResult {
    let test_data = GitRepoData::create();

    // Create tagged commit at remote.
    let commit1 = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);
    git_ref(&test_data.origin_repo, "refs/tags/tag1", commit1);
    let target1 = RefTarget::normal(jj_id(commit1));
    let remote_ref1 = RemoteRef {
        target: target1.clone(),
        state: RemoteRefState::Tracked,
    };

    // Set up tags that don't exist in Git repo.
    let mut tx = test_data.repo.start_transaction();
    let commit2 = write_random_commit(tx.repo_mut());
    let target2 = RefTarget::normal(commit2.id().clone());
    let remote_ref2 = RemoteRef {
        target: target2.clone(),
        state: RemoteRefState::Tracked,
    };
    tx.repo_mut()
        .set_local_tag_target("tag2".as_ref(), target2.clone());
    tx.repo_mut()
        .set_remote_tag(remote_symbol("tag2", "git"), remote_ref2.clone());
    tx.repo_mut()
        .set_remote_tag(remote_symbol("tag2", "origin"), remote_ref2.clone());
    let repo = tx.commit("test").block_on()?;

    // Fetch and import refs.
    let mut tx = repo.start_transaction();
    let stats = fetch_import_all(tx.repo_mut(), "origin".as_ref());
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    assert_eq!(stats.changed_remote_tags.len(), 2);
    assert_eq!(
        stats.changed_remote_tags[0].symbol,
        remote_symbol("tag1", "origin")
    );
    assert_eq!(
        stats.changed_remote_tags[1].symbol,
        remote_symbol("tag2", "origin")
    );

    // Fetched tags should be mapped to remote tags, then merged to local tags.
    assert_eq!(repo.view().get_local_tag("tag1".as_ref()), &target1);
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag1", "origin")),
        &remote_ref1
    );
    assert!(repo.view().get_local_tag("tag2".as_ref()).is_absent());
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag2", "origin")),
        &RemoteRef::absent()
    );
    Ok(())
}

#[test]
fn test_fetch_with_explicit_tag_patterns() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();

    let fetch_import = |mut_repo: &mut MutableRepo, tag: StringExpression| {
        let mut fetcher =
            GitFetch::new(mut_repo, subprocess_options.clone(), &import_options).unwrap();
        let ref_expr = GitFetchRefExpression {
            // Include all bookmarks to ensure that tags should never be fetched
            // implicitly.
            bookmark: StringExpression::all(),
            tag,
        };
        fetch_with(&mut fetcher, "origin".as_ref(), &ref_expr).unwrap();
        fetcher.import_refs().block_on().unwrap()
    };

    // Create tagged commit at remote: tag1 could be fetched implicitly by
    // following the main branch. tag1 isn't.
    let commit1 = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);
    git_ref(&test_data.origin_repo, "refs/tags/tag1", commit1);
    let commit2 = empty_git_commit(&test_data.origin_repo, "refs/tags/tag2", &[]);
    let target1 = RefTarget::normal(jj_id(commit1));
    let target2 = RefTarget::normal(jj_id(commit2));
    let remote_ref1 = RemoteRef {
        target: target1.clone(),
        state: RemoteRefState::Tracked,
    };
    let remote_ref2 = RemoteRef {
        target: target2.clone(),
        state: RemoteRefState::Tracked,
    };

    // Fetch "tag2". "tag1" shouldn't be fetched implicitly.
    let mut tx = test_data.repo.start_transaction();
    let stats = fetch_import(tx.repo_mut(), StringExpression::exact("tag2"));
    let repo = tx.commit("test").block_on()?;
    assert_eq!(stats.changed_remote_tags.len(), 1);
    assert_eq!(
        stats.changed_remote_tags[0].symbol,
        remote_symbol("tag2", "origin")
    );

    assert!(repo.view().get_local_tag("tag1".as_ref()).is_absent());
    assert_eq!(repo.view().get_local_tag("tag2".as_ref()), &target2);
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag2", "origin")),
        &remote_ref2
    );
    // commit1 is fetched by "main", commit2 is by "tag2"
    assert_eq!(
        *repo.view().heads(),
        hashset! { jj_id(commit1), jj_id(commit2) }
    );

    // Fetch "tag1". "tag2" should be unchanged.
    let mut tx = repo.start_transaction();
    let stats = fetch_import(tx.repo_mut(), StringExpression::exact("tag1"));
    let repo = tx.commit("test").block_on()?;
    assert_eq!(stats.changed_remote_tags.len(), 1);
    assert_eq!(
        stats.changed_remote_tags[0].symbol,
        remote_symbol("tag1", "origin")
    );

    assert_eq!(repo.view().get_local_tag("tag1".as_ref()), &target1);
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag1", "origin")),
        &remote_ref1
    );
    assert_eq!(repo.view().get_local_tag("tag2".as_ref()), &target2);
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag2", "origin")),
        &remote_ref2
    );
    assert_eq!(
        *repo.view().heads(),
        hashset! { jj_id(commit1), jj_id(commit2) }
    );
    Ok(())
}

#[test]
fn test_fetch_annotated_tags_without_local_mirrors() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();

    let fetch_import = |mut_repo: &mut MutableRepo| {
        let mut fetcher =
            GitFetch::new(mut_repo, subprocess_options.clone(), &import_options).unwrap();
        let ref_expr = GitFetchRefExpression {
            bookmark: StringExpression::none(),
            tag: StringExpression::all(),
        };
        fetch_with(&mut fetcher, "origin".as_ref(), &ref_expr).unwrap();
        fetcher.import_refs().block_on().unwrap()
    };

    // Create tags at remote
    let commit1 = empty_git_commit(&test_data.origin_repo, "refs/tags/tag1", &[]);
    let commit2 = empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);
    let commit3 = empty_git_commit(&test_data.origin_repo, "refs/tags/tag3.4", &[]);
    let kind = gix::object::Kind::Commit;
    let constraint = gix::refs::transaction::PreviousValue::MustNotExist;
    let tag2_oid = test_data
        .origin_repo
        .tag("tag2", commit2, kind, None, "", constraint)?
        .id();
    let target1 = RefTarget::normal(jj_id(commit1));
    let target2 = RefTarget::normal(jj_id(commit2));
    let target3 = RefTarget::normal(jj_id(commit3));
    let remote_ref1 = RemoteRef {
        target: target1.clone(),
        state: RemoteRefState::Tracked,
    };
    let remote_ref2 = RemoteRef {
        target: target2.clone(),
        state: RemoteRefState::Tracked,
    };
    let remote_ref3 = RemoteRef {
        target: target3.clone(),
        state: RemoteRefState::Tracked,
    };

    // Fetch tags, merge remote tags, update one of merged local tags, and
    // export local tags to Git
    let mut tx = test_data.repo.start_transaction();
    fetch_import(tx.repo_mut());
    let commit4 = write_random_commit(tx.repo_mut());
    let target4 = RefTarget::normal(commit4.id().clone());
    tx.repo_mut()
        .set_local_tag_target("tag3.4".as_ref(), target4.clone());
    let repo = tx.commit("test").block_on()?;

    assert_eq!(repo.view().get_local_tag("tag1".as_ref()), &target1);
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag1", "origin")),
        &remote_ref1
    );
    assert_eq!(repo.view().get_local_tag("tag2".as_ref()), &target2);
    assert_eq!(
        repo.view().get_remote_tag(remote_symbol("tag2", "origin")),
        &remote_ref2
    );
    assert_eq!(repo.view().get_local_tag("tag3.4".as_ref()), &target4);
    assert_eq!(
        repo.view()
            .get_remote_tag(remote_symbol("tag3.4", "origin")),
        &remote_ref3
    );

    assert_eq!(
        test_data
            .git_repo
            .find_reference("refs/jj/remote-tags/origin/tag1")?
            .id(),
        commit1
    );
    // The remote cache preserves the original annotated tag object.
    assert_eq!(
        test_data
            .git_repo
            .find_reference("refs/jj/remote-tags/origin/tag2")?
            .id(),
        tag2_oid
    );
    // Moving a local tag leaves the fetched remote tag unchanged.
    assert_eq!(
        test_data
            .git_repo
            .find_reference("refs/jj/remote-tags/origin/tag3.4")?
            .id(),
        commit3
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference("refs/tags/tag2")?
            .is_none()
    );
    assert!(repo.view().get_remote_view("git".as_ref()).is_none());
    Ok(())
}

#[test]
fn test_fetch_ignores_configured_refspecs() -> TestResult {
    let test_data = GitRepoData::create();

    let mut remote = test_data.git_repo.find_remote("origin")?;
    remote.replace_refspecs(
        [
            "+refs/heads/*:refs/unusual/bookmarks/*",
            "+refs/tags/*:refs/unusual/tags/*",
        ],
        gix::remote::Direction::Fetch,
    )?;
    let mut config = test_data.git_repo.config_snapshot().clone();
    remote.save_as_to("origin", &mut config)?;
    git::save_git_config(&config)?;

    empty_git_commit(&test_data.origin_repo, "refs/heads/main", &[]);
    empty_git_commit(&test_data.origin_repo, "refs/tags/v1", &[]);

    let mut tx = test_data.repo.start_transaction();
    fetch_import_all(tx.repo_mut(), "origin".as_ref());
    assert!(
        tx.repo()
            .get_remote_bookmark(remote_symbol("main", "origin"))
            .is_present()
    );
    assert!(
        tx.repo()
            .get_remote_tag(remote_symbol("v1", "origin"))
            .is_present()
    );

    // Extra refs shouldn't be created by the configured refspecs
    assert!(
        test_data
            .git_repo
            .try_find_reference("refs/unusual/bookmarks/main")?
            .is_none()
    );
    assert!(
        test_data
            .git_repo
            .try_find_reference("refs/unusual/tags/v1")?
            .is_none(),
    );

    Ok(())
}

struct PushTestSetup {
    source_repo_dir: PathBuf,
    jj_repo: Arc<ReadonlyRepo>,
    main_commit: Commit,
    child_of_main_commit: Commit,
    parent_of_main_commit: Commit,
    sideways_commit: Commit,
}

/// Set up a situation where `main` is at `main_commit`, the child of
/// `parent_of_main_commit`, both in the source repo and in jj's clone of the
/// repo. In jj's clone, there are also two more commits, `child_of_main_commit`
/// and `sideways_commit`, arranged as follows:
///
/// o    child_of_main_commit
/// o    main_commit
/// o    parent_of_main_commit
/// | o  sideways_commit
/// |/
/// ~    root
fn set_up_push_repos(settings: &UserSettings, temp_dir: &TempDir) -> PushTestSetup {
    let source_repo_dir = temp_dir.path().join("source");
    let jj_repo_dir = temp_dir.path().join("jj");
    let source_repo = testutils::git::init_bare(&source_repo_dir);
    let parent_of_initial_git_commit = empty_git_commit(&source_repo, "refs/heads/main", &[]);
    let initial_git_commit = empty_git_commit(
        &source_repo,
        "refs/heads/main",
        &[parent_of_initial_git_commit],
    );
    std::fs::create_dir(&jj_repo_dir).unwrap();
    let store_initializers = StoreInitializers {
        backend: &git_backend_initializer(|git_settings, store_path| {
            clone_internal_git_backend(git_settings, store_path, &source_repo_dir)
        }),
        ..default_store_initializers()
    };
    let jj_repo = store_initializers
        .init_repo(
            settings,
            &jj_repo_dir,
            signer_from_settings(settings).unwrap(),
        )
        .block_on()
        .unwrap();
    get_git_backend(&jj_repo)
        .import_head_commits(&[jj_id(initial_git_commit)])
        .unwrap();
    let main_commit = jj_repo
        .store()
        .get_commit(&jj_id(initial_git_commit))
        .unwrap();
    let parent_of_main_commit = jj_repo
        .store()
        .get_commit(&jj_id(parent_of_initial_git_commit))
        .unwrap();
    let mut tx = jj_repo.start_transaction();
    let sideways_commit = write_random_commit(tx.repo_mut());
    let child_of_main_commit = write_random_commit_with_parents(tx.repo_mut(), &[&main_commit]);
    tx.repo_mut().set_git_ref_target(
        "refs/remotes/origin/main".as_ref(),
        RefTarget::normal(main_commit.id().clone()),
    );
    tx.repo_mut().set_remote_bookmark(
        remote_symbol("main", "origin"),
        RemoteRef {
            target: RefTarget::normal(main_commit.id().clone()),
            // Caller expects the main bookmark is tracked. The corresponding local bookmark will
            // be created (or left as deleted) by caller.
            state: RemoteRefState::Tracked,
        },
    );
    let jj_repo = tx.commit("test").block_on().unwrap();
    PushTestSetup {
        source_repo_dir: source_repo_dir.clone(),
        jj_repo,
        main_commit,
        child_of_main_commit,
        parent_of_main_commit,
        sideways_commit,
    }
}

#[test]
fn test_push_bookmarks_success() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let clone_repo = get_git_repo(&setup.jj_repo);
    let mut tx = setup.jj_repo.start_transaction();
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;

    let targets = GitPushRefTargets {
        bookmarks: vec![(
            "main".into(),
            Diff::new(
                Some(setup.main_commit.id().clone()),
                Some(setup.child_of_main_commit.id().clone()),
            ),
        )],
        tags: vec![],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    insta::assert_debug_snapshot!(stats, @r#"
    GitPushStats {
        pushed: [
            GitRefNameBuf(
                "refs/heads/main",
            ),
        ],
        rejected: [],
        remote_rejected: [],
    }
    "#);

    // Check that the ref got updated in the source repo
    let source_repo = testutils::git::open(&setup.source_repo_dir);
    let new_target = source_repo.find_reference("refs/heads/main")?;
    let new_oid = git_id(&setup.child_of_main_commit);
    assert_eq!(new_target.target().id(), new_oid);

    // Successful push updates the real remote-tracking ref
    let local_target = clone_repo.find_reference("refs/remotes/origin/main")?;
    assert_eq!(local_target.target().id(), new_oid);

    // Check that the repo view got updated
    let view = tx.repo().view();
    assert_eq!(
        *view.get_git_ref("refs/remotes/origin/main".as_ref()),
        RefTarget::normal(setup.child_of_main_commit.id().clone()),
    );
    assert_eq!(
        *view.get_remote_bookmark(remote_symbol("main", "origin")),
        RemoteRef {
            target: RefTarget::normal(setup.child_of_main_commit.id().clone()),
            state: RemoteRefState::Tracked,
        },
    );

    Ok(())
}

#[test]
fn test_query_remote_branch_deletions_race() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let source = testutils::git::open(&setup.source_repo_dir);
    empty_git_commit(&source, "refs/heads/other", &[]);
    let options = GitSubprocessOptions::from_settings(&settings)?;
    let targets = git::query_remote_branch_deletions(
        setup.jj_repo.as_ref(),
        options.clone(),
        "origin".as_ref(),
        &["main".to_owned(), "other".to_owned()],
        &mut NullCallback,
    )?;
    assert_eq!(
        targets.bookmarks[0].1.before.as_ref(),
        Some(setup.main_commit.id())
    );
    let moved = empty_git_commit(&source, "refs/heads/main", &[git_id(&setup.main_commit)]);
    let mut tx = setup.jj_repo.start_transaction();
    let stats = git::push_refs(
        tx.repo_mut(),
        options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    assert!(!stats.all_ok());
    assert!(!stats.pushed.is_empty());
    assert!(source.find_reference("refs/heads/other").is_err());
    assert_eq!(source.find_reference("refs/heads/main")?.id(), moved);
    assert_eq!(
        tx.repo()
            .view()
            .get_remote_bookmark(remote_symbol("main", "origin"))
            .target
            .as_normal(),
        Some(setup.main_commit.id())
    );
    Ok(())
}

#[test]
fn test_push_bookmarks_deletion() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let mut tx = setup.jj_repo.start_transaction();
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;

    let source_repo = testutils::git::open(&setup.source_repo_dir);
    // Test the setup
    assert!(source_repo.find_reference("refs/heads/main").is_ok());

    let targets = GitPushRefTargets {
        bookmarks: vec![(
            "main".into(),
            Diff::new(Some(setup.main_commit.id().clone()), None),
        )],
        tags: vec![],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    insta::assert_debug_snapshot!(stats, @r#"
    GitPushStats {
        pushed: [
            GitRefNameBuf(
                "refs/heads/main",
            ),
        ],
        rejected: [],
        remote_rejected: [],
    }
    "#);

    // Check that the ref got deleted in the source repo
    assert!(source_repo.find_reference("refs/heads/main").is_err());

    // Check that the repo view got updated
    let view = tx.repo().view();
    assert!(
        view.get_git_ref("refs/remotes/origin/main".as_ref())
            .is_absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("main", "origin")),
        &RemoteRef::absent()
    );

    Ok(())
}

#[test]
fn test_push_bookmarks_mixed_deletion_and_addition() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let mut tx = setup.jj_repo.start_transaction();
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;

    let targets = GitPushRefTargets {
        bookmarks: vec![
            (
                "main".into(),
                Diff::new(Some(setup.main_commit.id().clone()), None),
            ),
            (
                "topic".into(),
                Diff::new(None, Some(setup.child_of_main_commit.id().clone())),
            ),
        ],
        tags: vec![],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    insta::assert_debug_snapshot!(stats, @r#"
    GitPushStats {
        pushed: [
            GitRefNameBuf(
                "refs/heads/main",
            ),
            GitRefNameBuf(
                "refs/heads/topic",
            ),
        ],
        rejected: [],
        remote_rejected: [],
    }
    "#);

    // Check that the topic ref got updated in the source repo
    let source_repo = testutils::git::open(&setup.source_repo_dir);
    let new_target = source_repo.find_reference("refs/heads/topic")?;
    assert_eq!(
        new_target.target().id(),
        git_id(&setup.child_of_main_commit)
    );

    // Check that the main ref got deleted in the source repo
    assert!(source_repo.find_reference("refs/heads/main").is_err());

    // Check that the repo view got updated
    let view = tx.repo().view();
    assert!(
        view.get_git_ref("refs/remotes/origin/main".as_ref())
            .is_absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("main", "origin")),
        &RemoteRef::absent()
    );
    assert!(
        view.get_git_ref("refs/remotes/origin/topic".as_ref())
            .is_present(),
    );
    assert_eq!(
        *view.get_remote_bookmark(remote_symbol("topic", "origin")),
        RemoteRef {
            target: RefTarget::normal(setup.child_of_main_commit.id().clone()),
            state: RemoteRefState::Tracked,
        },
    );

    Ok(())
}

#[test]
fn test_push_bookmarks_not_fast_forward() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let mut tx = setup.jj_repo.start_transaction();
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;

    let targets = GitPushRefTargets {
        bookmarks: vec![(
            "main".into(),
            Diff::new(
                Some(setup.main_commit.id().clone()),
                Some(setup.sideways_commit.id().clone()),
            ),
        )],
        tags: vec![],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    insta::assert_debug_snapshot!(stats, @r#"
    GitPushStats {
        pushed: [
            GitRefNameBuf(
                "refs/heads/main",
            ),
        ],
        rejected: [],
        remote_rejected: [],
    }
    "#);

    // Check that the ref got updated in the source repo
    let source_repo = testutils::git::open(&setup.source_repo_dir);
    let new_target = source_repo.find_reference("refs/heads/main")?;
    assert_eq!(new_target.target().id(), git_id(&setup.sideways_commit));
    Ok(())
}

#[test]
fn test_push_bookmarks_partial_success() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let mut tx = setup.jj_repo.start_transaction();
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;

    let targets = GitPushRefTargets {
        bookmarks: vec![
            (
                "main".into(),
                Diff::new(
                    Some(setup.main_commit.id().clone()),
                    Some(setup.child_of_main_commit.id().clone()),
                ),
            ),
            (
                "other".into(),
                Diff::new(
                    Some(setup.main_commit.id().clone()), // bad old state
                    Some(setup.child_of_main_commit.id().clone()),
                ),
            ),
        ],
        tags: vec![],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    insta::assert_debug_snapshot!(stats, @r#"
    GitPushStats {
        pushed: [
            GitRefNameBuf(
                "refs/heads/main",
            ),
        ],
        rejected: [
            (
                GitRefNameBuf(
                    "refs/heads/other",
                ),
                Some(
                    "stale info",
                ),
            ),
        ],
        remote_rejected: [],
    }
    "#);

    // Check that the repo view got updated only for the pushed refs
    let view = tx.repo().view();
    assert_eq!(
        *view.get_git_ref("refs/remotes/origin/main".as_ref()),
        RefTarget::normal(setup.child_of_main_commit.id().clone())
    );
    assert_eq!(
        *view.get_remote_bookmark(remote_symbol("main", "origin")),
        RemoteRef {
            target: RefTarget::normal(setup.child_of_main_commit.id().clone()),
            state: RemoteRefState::Tracked,
        }
    );
    assert_eq!(
        view.get_git_ref("refs/remotes/origin/other".as_ref()),
        &RefTarget::absent()
    );
    assert_eq!(
        view.get_remote_bookmark(remote_symbol("other", "origin")),
        &RemoteRef::absent()
    );

    Ok(())
}

#[test]
fn test_push_bookmarks_unmapped_refs() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let subprocess_options = GitSubprocessOptions::from_settings(test_repo.repo.settings())?;
    let remote_git_repo = testutils::git::init_bare(test_repo.env.root().join("remote"));

    // Add remote with refspecs that map only specific branch
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let mut remote = git_repo
        .remote_at(remote_git_repo.path().to_str().unwrap())?
        .with_refspecs(
            ["+refs/heads/dummy:refs/remotes/origin/dummy"],
            gix::remote::Direction::Fetch,
        )?;
    let mut config = git_repo.config_snapshot().clone();
    remote.save_as_to("origin", &mut config).unwrap();
    git::save_git_config(&config)?;
    // Reload after Git configuration change.
    let repo = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    let git_repo = get_git_repo(&repo);

    let mut tx = repo.start_transaction();
    let commit1 = write_random_commit(tx.repo_mut());
    let commit2a = write_random_commit(tx.repo_mut());
    let commit2b = write_random_commit(tx.repo_mut());
    // Add conflicting remote bookmark
    git_repo.reference(
        "refs/remotes/origin/bookmark2",
        git_id(&commit2a),
        gix::refs::transaction::PreviousValue::MustNotExist,
        "",
    )?;
    let targets = GitPushRefTargets {
        bookmarks: vec![
            (
                "bookmark1".into(),
                Diff::new(None, Some(commit1.id().clone())),
            ),
            (
                "bookmark2".into(),
                Diff::new(None, Some(commit2b.id().clone())),
            ),
        ],
        tags: vec![],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    insta::assert_debug_snapshot!(stats, @r#"
    GitPushStats {
        pushed: [
            GitRefNameBuf(
                "refs/heads/bookmark1",
            ),
            GitRefNameBuf(
                "refs/heads/bookmark2",
            ),
        ],
        rejected: [],
        remote_rejected: [],
    }
    "#);

    Ok(())
}

#[test]
fn test_push_bookmarks_unexported_refs() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let subprocess_options = GitSubprocessOptions::from_settings(test_repo.repo.settings())?;
    let remote_git_repo = testutils::git::init_bare(test_repo.env.root().join("remote"));

    // Add remote with refspecs that map only specific branch
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let mut remote = git_repo
        .remote_at(remote_git_repo.path().to_str().unwrap())?
        .with_refspecs(
            ["+refs/heads/dummy:refs/remotes/origin/dummy"],
            gix::remote::Direction::Fetch,
        )?;
    let mut config = git_repo.config_snapshot().clone();
    remote.save_as_to("origin", &mut config).unwrap();
    git::save_git_config(&config)?;
    // Reload after Git configuration change
    let repo = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    let git_repo = get_git_repo(&repo);

    // Fetch bookmark without exporting to Git
    let old_oid = empty_git_commit(&remote_git_repo, "refs/heads/feature", &[]);
    let mut tx = repo.start_transaction();
    fetch_import_all(tx.repo_mut(), "origin".as_ref());
    assert!(
        git_repo
            .try_find_reference("refs/remotes/origin/feature")?
            .is_some()
    );

    // Push bookmark change
    let old_commit = tx.repo().store().get_commit(&jj_id(old_oid))?;
    let new_commit = write_random_commit_with_parents(tx.repo_mut(), &[&old_commit]);
    let targets = GitPushRefTargets {
        bookmarks: vec![(
            "feature".into(),
            Diff::new(Some(old_commit.id().clone()), Some(new_commit.id().clone())),
        )],
        tags: vec![],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;

    assert_eq!(
        remote_git_repo.find_reference("refs/heads/feature")?.id(),
        git_id(&new_commit)
    );
    assert!(stats.all_ok(), "{stats:?}");
    assert_eq!(
        tx.repo()
            .view()
            .get_remote_bookmark(remote_symbol("feature", "origin"))
            .target,
        RefTarget::normal(new_commit.id().clone())
    );

    Ok(())
}

#[test_case("foo/bar", "foo"; "nested to parent")]
#[test_case("foo", "foo/bar"; "parent to nested")]
fn test_push_bookmarks_renamed_with_path_conflict(old_name: &str, new_name: &str) -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let origin_repo = test_data.origin_repo;

    let commit = empty_git_commit(&origin_repo, &format!("refs/heads/{old_name}"), &[]);
    let mut tx = test_data.repo.start_transaction();
    fetch_import_all(tx.repo_mut(), "origin".as_ref());

    // Rename and push the bookmark
    for (name, update) in [
        (old_name, Diff::new(Some(jj_id(commit)), None)),
        (new_name, Diff::new(None, Some(jj_id(commit)))),
    ] {
        let targets = GitPushRefTargets {
            bookmarks: vec![(name.into(), update)],
            tags: vec![],
        };
        let stats = git::push_refs(
            tx.repo_mut(),
            subprocess_options.clone(),
            "origin".as_ref(),
            &targets,
            &mut NullCallback,
            &GitPushOptions::default(),
        )?;
        assert!(stats.all_ok(), "{stats:?}");
    }

    // Fetching only the replacement should work without pruning the old name
    let ref_expr = GitFetchRefExpression {
        bookmark: StringExpression::exact(new_name),
        tag: StringExpression::none(),
    };
    let mut fetcher = GitFetch::new(tx.repo_mut(), subprocess_options.clone(), &import_options)?;
    fetch_with(&mut fetcher, "origin".as_ref(), &ref_expr)?;
    fetcher.import_refs().block_on()?;

    Ok(())
}

#[test]
fn test_push_new_tags() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let origin_repo = test_data.origin_repo;
    let git_repo = test_data.git_repo;

    // Create lightweight and annotated tags pointing to the same commit.
    let commit1_oid = empty_git_commit(&git_repo, "refs/tags/lightweight", &[]);
    let kind = gix::object::Kind::Commit;
    let constraint = gix::refs::transaction::PreviousValue::MustNotExist;
    let annotated_tag1_oid = git_repo
        .tag("annotated", commit1_oid, kind, None, "", constraint)?
        .id()
        .detach();
    let mut tx = test_data.repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;

    let update = Diff::new(None, Some(jj_id(commit1_oid)));
    let targets = GitPushRefTargets {
        bookmarks: vec![],
        tags: vec![
            ("lightweight".into(), update.clone()),
            ("annotated".into(), update.clone()),
        ],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    assert_eq!(stats.pushed.len(), 2);
    assert!(stats.all_ok());

    // Lightweight and annotated tags should be created in the remote repo.
    assert_eq!(
        origin_repo.find_reference("refs/tags/lightweight")?.id(),
        commit1_oid
    );
    assert_eq!(
        origin_repo.find_reference("refs/tags/annotated")?.id(),
        annotated_tag1_oid
    );

    // Remote tags should also be recorded locally.
    let view = tx.repo().view();
    assert_eq!(
        *view.get_remote_tag(remote_symbol("lightweight", "origin")),
        RemoteRef {
            target: RefTarget::normal(jj_id(commit1_oid)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        *view.get_remote_tag(remote_symbol("annotated", "origin")),
        RemoteRef {
            target: RefTarget::normal(jj_id(commit1_oid)),
            state: RemoteRefState::Tracked,
        },
    );

    // There should be no changes to be imported from the Git repo.
    let repo = tx.commit("test").block_on()?;
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    assert!(!tx.repo().has_changes());
    Ok(())
}

#[test]
fn test_push_deleted_tags() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let origin_repo = test_data.origin_repo;

    // Create lightweight and annotated tags remotely.
    let commit1_oid = empty_git_commit(&origin_repo, "refs/tags/lightweight", &[]);
    let kind = gix::object::Kind::Commit;
    let constraint = gix::refs::transaction::PreviousValue::MustNotExist;
    origin_repo.tag("annotated", commit1_oid, kind, None, "", constraint)?;

    // Fetch and delete local tags.
    let mut tx = test_data.repo.start_transaction();
    fetch_import_all(tx.repo_mut(), "origin".as_ref());
    tx.repo_mut()
        .set_local_tag_target("lightweight".as_ref(), RefTarget::absent());
    tx.repo_mut()
        .set_local_tag_target("annotated".as_ref(), RefTarget::absent());
    testutils::git::publish_refs(tx.repo());
    // Remote tags should still exist locally.
    let view = tx.repo().view();
    assert_eq!(
        *view.get_remote_tag(remote_symbol("lightweight", "origin")),
        RemoteRef {
            target: RefTarget::normal(jj_id(commit1_oid)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        *view.get_remote_tag(remote_symbol("annotated", "origin")),
        RemoteRef {
            target: RefTarget::normal(jj_id(commit1_oid)),
            state: RemoteRefState::Tracked,
        },
    );

    let update = Diff::new(Some(jj_id(commit1_oid)), None);
    let targets = GitPushRefTargets {
        bookmarks: vec![],
        tags: vec![
            ("lightweight".into(), update.clone()),
            ("annotated".into(), update.clone()),
        ],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    assert_eq!(stats.pushed.len(), 2);
    assert!(stats.all_ok());

    // Lightweight and annotated tags should be deleted in the remote repo.
    assert!(
        origin_repo
            .try_find_reference("refs/tags/lightweight")?
            .is_none()
    );
    assert!(
        origin_repo
            .try_find_reference("refs/tags/annotated")?
            .is_none()
    );

    // Remote tags should also be deleted locally.
    let view = tx.repo().view();
    assert_eq!(
        *view.get_remote_tag(remote_symbol("lightweight", "origin")),
        RemoteRef::absent()
    );
    assert_eq!(
        *view.get_remote_tag(remote_symbol("annotated", "origin")),
        RemoteRef::absent()
    );

    // There should be no changes to be imported from the Git repo.
    let repo = tx.commit("test").block_on()?;
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    assert!(!tx.repo().has_changes());
    Ok(())
}

#[test]
fn test_push_moved_tags_without_fetching() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let origin_repo = test_data.origin_repo;
    let git_repo = test_data.git_repo;

    // Create lightweight and annotated tags pointing to the same commit.
    let commit1_oid = empty_git_commit(&git_repo, "refs/tags/lightweight", &[]);
    let kind = gix::object::Kind::Commit;
    let constraint = gix::refs::transaction::PreviousValue::MustNotExist;
    git_repo.tag("annotated", commit1_oid, kind, None, "", constraint)?;
    let mut tx = test_data.repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;

    // Push new tags
    let update = Diff::new(None, Some(jj_id(commit1_oid)));
    let targets = GitPushRefTargets {
        bookmarks: vec![],
        tags: vec![
            ("lightweight".into(), update.clone()),
            ("annotated".into(), update.clone()),
        ],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options.clone(),
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    assert_eq!(stats.pushed.len(), 2);
    assert!(stats.all_ok());

    // Move pushed tags
    let commit2_oid = empty_git_commit(&git_repo, "refs/tags/lightweight", &[commit1_oid]);
    let kind = gix::object::Kind::Commit;
    let constraint = gix::refs::transaction::PreviousValue::MustExist;
    let annotated_tag2_oid = git_repo
        .tag("annotated", commit2_oid, kind, None, "", constraint)?
        .id()
        .detach();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;

    // Push moved tags
    let update = Diff::new(Some(jj_id(commit1_oid)), Some(jj_id(commit2_oid)));
    let targets = GitPushRefTargets {
        bookmarks: vec![],
        tags: vec![
            ("lightweight".into(), update.clone()),
            ("annotated".into(), update.clone()),
        ],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options.clone(),
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    assert_eq!(stats.pushed.len(), 2);
    assert!(stats.all_ok());

    // Lightweight and annotated tags should be updated in the remote repo.
    assert_eq!(
        origin_repo.find_reference("refs/tags/lightweight")?.id(),
        commit2_oid
    );
    assert_eq!(
        origin_repo.find_reference("refs/tags/annotated")?.id(),
        annotated_tag2_oid
    );

    // Remote tags should also be recorded locally.
    let view = tx.repo().view();
    assert_eq!(
        *view.get_remote_tag(remote_symbol("lightweight", "origin")),
        RemoteRef {
            target: RefTarget::normal(jj_id(commit2_oid)),
            state: RemoteRefState::Tracked,
        },
    );
    assert_eq!(
        *view.get_remote_tag(remote_symbol("annotated", "origin")),
        RemoteRef {
            target: RefTarget::normal(jj_id(commit2_oid)),
            state: RemoteRefState::Tracked,
        },
    );

    // There should be no changes to be imported from the Git repo.
    let repo = tx.commit("test").block_on()?;
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    assert!(!tx.repo().has_changes());
    Ok(())
}

#[test]
fn test_push_deleted_tags_without_fetching() -> TestResult {
    let test_data = GitRepoData::create();
    let subprocess_options = GitSubprocessOptions::from_settings(test_data.repo.settings())?;
    let import_options = default_import_options();
    let origin_repo = test_data.origin_repo;
    let git_repo = test_data.git_repo;

    // Create lightweight and annotated tags pointing to the same commit.
    let commit1_oid = empty_git_commit(&git_repo, "refs/tags/lightweight", &[]);
    let kind = gix::object::Kind::Commit;
    let constraint = gix::refs::transaction::PreviousValue::MustNotExist;
    git_repo.tag("annotated", commit1_oid, kind, None, "", constraint)?;
    let mut tx = test_data.repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;

    // Push new tags
    let update = Diff::new(None, Some(jj_id(commit1_oid)));
    let targets = GitPushRefTargets {
        bookmarks: vec![],
        tags: vec![
            ("lightweight".into(), update.clone()),
            ("annotated".into(), update.clone()),
        ],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options.clone(),
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    assert_eq!(stats.pushed.len(), 2);
    assert!(stats.all_ok());

    // Delete pushed tags
    tx.repo_mut()
        .set_local_tag_target("lightweight".as_ref(), RefTarget::absent());
    tx.repo_mut()
        .set_local_tag_target("annotated".as_ref(), RefTarget::absent());
    testutils::git::publish_refs(tx.repo());

    // Push deleted tags
    let update = Diff::new(Some(jj_id(commit1_oid)), None);
    let targets = GitPushRefTargets {
        bookmarks: vec![],
        tags: vec![
            ("lightweight".into(), update.clone()),
            ("annotated".into(), update.clone()),
        ],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        subprocess_options.clone(),
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    assert_eq!(stats.pushed.len(), 2);
    assert!(stats.all_ok());

    // Lightweight and annotated tags should be deleted in the remote repo.
    assert!(
        origin_repo
            .try_find_reference("refs/tags/lightweight")?
            .is_none()
    );
    assert!(
        origin_repo
            .try_find_reference("refs/tags/annotated")?
            .is_none()
    );

    // Remote tags should also be deleted locally.
    let view = tx.repo().view();
    assert_eq!(
        *view.get_remote_tag(remote_symbol("lightweight", "origin")),
        RemoteRef::absent()
    );
    assert_eq!(
        *view.get_remote_tag(remote_symbol("annotated", "origin")),
        RemoteRef::absent()
    );

    // There should be no changes to be imported from the Git repo.
    let repo = tx.commit("test").block_on()?;
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    assert!(!tx.repo().has_changes());
    Ok(())
}

// TODO(ilyagr): More tests for push safety checks were originally planned. We
// may want to add tests for when a bookmark unexpectedly moved backwards or
// unexpectedly does not exist for bookmark deletion.

#[test]
fn test_push_updates_unexpectedly_moved_sideways_on_remote() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);

    // The main bookmark is actually at `main_commit` on the remote. If we expect
    // it to be at `sideways_commit`, it unexpectedly moved sideways from our
    // perspective.
    //
    // We cannot delete it or move it anywhere else. However, "moving" it to the
    // same place it already is is OK, following the behavior in
    // `test_merge_ref_targets`.
    //
    // For each test, we check that the push succeeds if and only if the bookmark
    // conflict `jj git fetch` would generate resolves to the push destination.

    let attempt_push_expecting_sideways = |target: Option<&Commit>| {
        let subprocess_options = GitSubprocessOptions::from_settings(&settings).unwrap();
        let targets = [GitRefUpdate {
            qualified_name: "refs/heads/main".into(),
            targets: Diff::new(Some(&setup.sideways_commit), target)
                .map(|commit| commit.map(git_id)),
        }];
        git::push_updates(
            setup.jj_repo.as_ref(),
            subprocess_options,
            "origin".as_ref(),
            &targets,
            &mut NullCallback,
            &GitPushOptions::default(),
        )
    };

    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_sideways(None)?),
        vec!["refs/heads/main".to_owned()],
    );

    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_sideways(Some(
            &setup.child_of_main_commit
        ))?),
        vec!["refs/heads/main".to_owned()]
    );

    // Here, the local bookmark hasn't moved from `sideways_commit` from our
    // perspective, but it moved to `main` on the remote. So, the conflict
    // resolves to `main`.
    //
    // `jj` should not actually attempt a push in this case, but if it did, the
    // push should fail.
    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_sideways(Some(
            &setup.sideways_commit
        ))?),
        vec!["refs/heads/main".to_owned()]
    );

    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_sideways(Some(
            &setup.parent_of_main_commit
        ))?),
        vec!["refs/heads/main".to_owned()]
    );

    // Moving the bookmark to the same place it already is is OK.
    let stats = attempt_push_expecting_sideways(Some(&setup.main_commit))?;
    insta::assert_debug_snapshot!(stats, @r#"
    GitPushStats {
        pushed: [
            GitRefNameBuf(
                "refs/heads/main",
            ),
        ],
        rejected: [],
        remote_rejected: [],
    }
    "#);
    Ok(())
}

#[test]
fn test_push_updates_unexpectedly_moved_forward_on_remote() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);

    // The main bookmark is actually at `main_commit` on the remote. If we
    // expected it to be at `parent_of_commit`, it unexpectedly moved forward
    // from our perspective.
    //
    // We cannot delete it or move it sideways. (TODO: Moving it backwards is
    // also disallowed; there is currently no test for this). However, "moving"
    // it *forwards* is OK. This is allowed *only* in this test, i.e. if the
    // actual location is the descendant of the expected location, and the new
    // location is the descendant of that.
    //
    // For each test, we check that the push succeeds if and only if the bookmark
    // conflict `jj git fetch` would generate resolves to the push destination.

    let attempt_push_expecting_parent = |target: Option<&Commit>| {
        let subprocess_options = GitSubprocessOptions::from_settings(&settings).unwrap();
        let targets = [GitRefUpdate {
            qualified_name: "refs/heads/main".into(),
            targets: Diff::new(Some(&setup.parent_of_main_commit), target)
                .map(|commit| commit.map(git_id)),
        }];
        git::push_updates(
            setup.jj_repo.as_ref(),
            subprocess_options,
            "origin".as_ref(),
            &targets,
            &mut NullCallback,
            &GitPushOptions::default(),
        )
    };

    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_parent(None)?),
        ["refs/heads/main"].map(GitRefNameBuf::from)
    );

    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_parent(Some(
            &setup.sideways_commit
        ))?),
        ["refs/heads/main"].map(GitRefNameBuf::from)
    );

    // Here, the local bookmark hasn't moved from `parent_of_main_commit`, but it
    // moved to `main` on the remote. So, the conflict resolves to `main`.
    //
    // `jj` should not actually attempt a push in this case, but if it did, the push
    // should fail.
    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_parent(Some(
            &setup.parent_of_main_commit
        ))?),
        ["refs/heads/main"].map(GitRefNameBuf::from)
    );

    // git is strict about honoring the expected location on --force-with-lease
    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_parent(Some(
            &setup.child_of_main_commit
        ))?),
        ["refs/heads/main"].map(GitRefNameBuf::from)
    );
    Ok(())
}

#[test]
fn test_push_updates_unexpectedly_exists_on_remote() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);

    // The main bookmark is actually at `main_commit` on the remote. In this test,
    // we expect it to not exist on the remote at all.
    //
    // We cannot move the bookmark backwards or sideways, but we *can* move it
    // forward (as a special case).
    //
    // For each test, we check that the push succeeds if and only if the bookmark
    // conflict `jj git fetch` would generate resolves to the push destination.

    let attempt_push_expecting_absence = |target: Option<&Commit>| {
        let subprocess_options = GitSubprocessOptions::from_settings(&settings).unwrap();
        let targets = [GitRefUpdate {
            qualified_name: "refs/heads/main".into(),
            targets: Diff::new(None, target).map(|commit| commit.map(git_id)),
        }];
        git::push_updates(
            setup.jj_repo.as_ref(),
            subprocess_options,
            "origin".as_ref(),
            &targets,
            &mut NullCallback,
            &GitPushOptions::default(),
        )
    };

    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_absence(Some(
            &setup.parent_of_main_commit
        ))?),
        ["refs/heads/main"].map(GitRefNameBuf::from)
    );

    // Git is strict with enforcing the expected location
    assert_eq!(
        push_status_rejected_references(attempt_push_expecting_absence(Some(
            &setup.child_of_main_commit
        ))?),
        ["refs/heads/main"].map(GitRefNameBuf::from)
    );
    Ok(())
}

#[test]
fn test_push_updates_success() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;
    let clone_repo = get_git_repo(&setup.jj_repo);
    let stats = git::push_updates(
        setup.jj_repo.as_ref(),
        subprocess_options,
        "origin".as_ref(),
        &[GitRefUpdate {
            qualified_name: "refs/heads/main".into(),
            targets: Diff::new(&setup.main_commit, &setup.child_of_main_commit)
                .map(|commit| Some(git_id(commit))),
        }],
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    insta::assert_debug_snapshot!(stats, @r#"
    GitPushStats {
        pushed: [
            GitRefNameBuf(
                "refs/heads/main",
            ),
        ],
        rejected: [],
        remote_rejected: [],
    }
    "#);

    // Check that the ref got updated in the source repo
    let source_repo = testutils::git::open(&setup.source_repo_dir);
    let new_target = source_repo.find_reference("refs/heads/main")?;
    let new_oid = git_id(&setup.child_of_main_commit);
    assert_eq!(new_target.target().id(), new_oid);

    // Successful push updates the real remote-tracking ref
    let new_target = clone_repo.find_reference("refs/remotes/origin/main")?;
    assert_eq!(new_target.target().id(), git_id(&setup.main_commit));
    Ok(())
}

#[test]
fn test_push_updates_empty() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;
    let stats = git::push_updates(
        setup.jj_repo.as_ref(),
        subprocess_options,
        "origin".as_ref(),
        &[],
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;
    assert!(stats.pushed.is_empty());
    assert!(stats.rejected.is_empty());
    assert!(stats.remote_rejected.is_empty());
    Ok(())
}

#[test]
fn test_push_updates_no_such_remote() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;
    let result = git::push_updates(
        setup.jj_repo.as_ref(),
        subprocess_options,
        "invalid-remote".as_ref(),
        &[GitRefUpdate {
            qualified_name: "refs/heads/main".into(),
            targets: Diff::new(&setup.main_commit, &setup.child_of_main_commit)
                .map(|commit| Some(git_id(commit))),
        }],
        &mut NullCallback,
        &GitPushOptions::default(),
    );
    assert_matches!(result, Err(GitPushError::NoSuchRemote(_)));
    Ok(())
}

#[test]
fn test_push_updates_invalid_remote() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let subprocess_options = GitSubprocessOptions::from_settings(&settings)?;
    let result = git::push_updates(
        setup.jj_repo.as_ref(),
        subprocess_options,
        "http://invalid-remote".as_ref(),
        &[GitRefUpdate {
            qualified_name: "refs/heads/main".into(),
            targets: Diff::new(&setup.main_commit, &setup.child_of_main_commit)
                .map(|commit| Some(git_id(commit))),
        }],
        &mut NullCallback,
        &GitPushOptions::default(),
    );
    assert_matches!(result, Err(GitPushError::NoSuchRemote(_)));
    Ok(())
}

#[test]
fn test_push_environment_options() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let mut tx = setup.jj_repo.start_transaction();
    let mut subprocess_options = GitSubprocessOptions::from_settings(&settings)?;

    let trace_path = temp_dir.path().join("git-trace.log");
    subprocess_options
        .environment
        .insert("GIT_TRACE".into(), trace_path.clone().into());

    let targets = GitPushRefTargets {
        bookmarks: vec![(
            "main".into(),
            Diff::new(
                Some(setup.main_commit.id().clone()),
                Some(setup.child_of_main_commit.id().clone()),
            ),
        )],
        tags: vec![],
    };

    git::push_refs(
        tx.repo_mut(),
        subprocess_options,
        "origin".as_ref(),
        &targets,
        &mut NullCallback,
        &GitPushOptions::default(),
    )?;

    assert!(trace_path.exists());
    Ok(())
}

#[test]
fn test_bulk_update_extra_on_import_refs() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = upstream_track_import_options();

    let count_extra_tables = || {
        let extra_dir = test_repo.repo_path().join("store").join("extra");
        extra_dir
            .read_dir()
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().metadata().unwrap().is_file())
            .count()
    };
    let import_refs = |repo: &Arc<ReadonlyRepo>| {
        let mut tx = repo.start_transaction();
        git::import_refs(tx.repo_mut(), &import_options)
            .block_on()
            .unwrap();
        tx.repo_mut().rebase_descendants().block_on().unwrap();
        tx.commit("test").block_on().unwrap()
    };

    // Extra metadata table shouldn't be created per read_commit() call. The number
    // of the table files should be way smaller than the number of the heads.
    let mut commit = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[]);
    for _ in 1..10 {
        commit = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[commit]);
    }
    let repo = import_refs(repo);
    assert_eq!(count_extra_tables(), 2); // empty + imported_heads == 2

    // Noop import shouldn't create a table file.
    let repo = import_refs(&repo);
    assert_eq!(count_extra_tables(), 2);

    // Importing new head should add exactly one table file.
    for _ in 0..10 {
        commit = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[commit]);
    }
    let repo = import_refs(&repo);
    assert_eq!(count_extra_tables(), 3);

    drop(repo); // silence clippy
    Ok(())
}

#[test]
fn test_rewrite_imported_commit() -> TestResult {
    let test_repo = TestRepo::init_with_backend_and_settings(
        TestRepoBackend::Git,
        &user_settings_without_change_id(),
    );
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = upstream_track_import_options();

    // Import git commit, which generates change id from the commit id.
    let git_commit = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[]);
    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let imported_commit = repo.store().get_commit(&jj_id(git_commit))?;

    // Try to create identical commit with different change id.
    let mut tx = repo.start_transaction();
    let authored_commit = tx
        .repo_mut()
        .new_commit(
            imported_commit.parent_ids().to_vec(),
            imported_commit.tree(),
        )
        .set_author(imported_commit.author().clone())
        .set_committer(imported_commit.committer().clone())
        .set_description(imported_commit.description())
        .write_unwrap();
    let repo = tx.commit("test").block_on()?;

    // Imported commit shouldn't be reused, and the timestamp of the authored
    // commit should be adjusted to create new commit.
    assert_ne!(imported_commit.id(), authored_commit.id());
    assert_ne!(
        imported_commit.committer().timestamp,
        authored_commit.committer().timestamp,
    );

    // The index should be consistent with the store.
    assert_eq!(
        repo.resolve_change_id(imported_commit.change_id())
            .block_on()?
            .and_then(ResolvedChangeTargets::into_visible),
        Some(vec![imported_commit.id().clone()]),
    );
    assert_eq!(
        repo.resolve_change_id(authored_commit.change_id())
            .block_on()?
            .and_then(ResolvedChangeTargets::into_visible),
        Some(vec![authored_commit.id().clone()]),
    );
    Ok(())
}

#[test]
fn test_concurrent_write_commit() -> TestResult {
    let settings = &testutils::user_settings();
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let test_env = &test_repo.env;
    let repo = &test_repo.repo;

    // Try to create identical commits with different change ids. Timestamp of the
    // commits should be adjusted such that each commit has a unique commit id.
    let num_thread = 8;
    let (sender, receiver) = mpsc::channel();
    thread::scope(|s| {
        let barrier = Arc::new(Barrier::new(num_thread));
        for i in 0..num_thread {
            let repo = test_env.load_repo_at_head(settings, test_repo.repo_path()); // unshare loader
            let barrier = barrier.clone();
            let sender = sender.clone();
            s.spawn(move || {
                barrier.wait();
                let mut tx = repo.start_transaction();
                let commit = create_rooted_commit(tx.repo_mut())
                    .set_description("racy commit")
                    .write_unwrap();
                tx.commit(format!("writer {i}")).block_on().unwrap();
                sender
                    .send((commit.id().clone(), commit.change_id().clone()))
                    .unwrap();
            });
        }
    });

    drop(sender);
    let mut commit_change_ids: BTreeMap<CommitId, HashSet<ChangeId>> = BTreeMap::new();
    for (commit_id, change_id) in receiver {
        commit_change_ids
            .entry(commit_id)
            .or_default()
            .insert(change_id);
    }

    // Ideally, each commit should have unique commit/change ids.
    assert_eq!(commit_change_ids.len(), num_thread);

    // All unique commits should be preserved.
    let repo = repo
        .reload_at_head(Some(WorkspaceName::DEFAULT))
        .block_on()?;
    for (commit_id, change_ids) in &commit_change_ids {
        let commit = repo.store().get_commit(commit_id)?;
        assert_eq!(commit.id(), commit_id);
        assert!(change_ids.contains(commit.change_id()));
    }

    // The index should be consistent with the store.
    for commit_id in commit_change_ids.keys() {
        assert!(repo.index().has_id(commit_id).block_on()?);
        let commit = repo.store().get_commit(commit_id)?;
        assert_eq!(
            repo.resolve_change_id(commit.change_id())
                .block_on()?
                .and_then(ResolvedChangeTargets::into_visible),
            Some(vec![commit_id.clone()]),
        );
    }
    Ok(())
}

#[test]
// TODO: Fix flaky test on Windows
#[cfg_attr(windows, ignore)]
fn test_concurrent_read_write_commit() -> TestResult {
    let settings = user_settings_without_change_id();
    // The expected commit ids below are SHA-1
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::GitSha1);
    let test_env = &test_repo.env;
    let repo = &test_repo.repo;

    // Create unique commits and load them concurrently. In this test, we assume
    // that writer doesn't fall back to timestamp adjustment, so the expected
    // commit ids are static. If reader could interrupt in the timestamp
    // adjustment loop, this assumption wouldn't apply.
    let commit_ids = [
        "c5c6efd6ac240102e7f047234c3cade55eedd621",
        "9f7a96a6c9d044b228f3321a365bdd3514e6033a",
        "aa7867ad0c566df5bbb708d8d6ddc88eefeea0ff",
        "930a76e333d5cc17f40a649c3470cb99aae24a0c",
        "88e9a719df4f0cc3daa740b814e271341f6ea9f4",
        "4883bdc57448a53b4eef1af85e34b85b9ee31aee",
        "308345f8d058848e83beed166704faac2ecd4541",
        "9e35ff61ea8d1d4ef7f01edc5fd23873cc301b30",
        "8010ac8c65548dd619e7c83551d983d724dda216",
        "bbe593d556ea31acf778465227f340af7e627b2b",
        "2f6800f4b8e8fc4c42dc0e417896463d13673654",
        "a3a7e4fcddeaa11bb84f66f3428f107f65eb3268",
        "96e17ff3a7ee1b67ddfa5619b2bf5380b80f619a",
        "34613f7609524c54cc990ada1bdef3dcad0fd29f",
        "95867e5aed6b62abc2cd6258da9fee8873accfd3",
        "7635ce107ae7ba71821b8cd74a1405ca6d9e49ac",
    ]
    .into_iter()
    .map(CommitId::from_hex)
    .collect_vec();
    let num_reader_thread = 8;
    thread::scope(|s| {
        let barrier = Arc::new(Barrier::new(commit_ids.len() + num_reader_thread));

        // Writer assigns random change id
        for (i, commit_id) in commit_ids.iter().enumerate() {
            let repo = test_env.load_repo_at_head(&settings, test_repo.repo_path()); // unshare loader
            let barrier = barrier.clone();
            s.spawn(move || {
                barrier.wait();
                let mut tx = repo.start_transaction();
                let commit = create_rooted_commit(tx.repo_mut())
                    .set_description(format!("commit {i}"))
                    .write_unwrap();
                tx.commit(format!("writer {i}")).block_on().unwrap();
                assert_eq!(commit.id(), commit_id);
            });
        }

        // Reader may generate change id (if not yet assigned by the writer)
        for i in 0..num_reader_thread {
            let mut repo = test_env.load_repo_at_head(&settings, test_repo.repo_path()); // unshare loader
            let barrier = barrier.clone();
            let mut pending_commit_ids = commit_ids.clone();
            pending_commit_ids.rotate_left(i); // start lookup from different place
            s.spawn(move || {
                barrier.wait();
                // This loop should finish within a couple of retries, but terminate in case
                // it doesn't.
                for _ in 0..100 {
                    if pending_commit_ids.is_empty() {
                        break;
                    }
                    repo = repo
                        .reload_at_head(Some(WorkspaceName::DEFAULT))
                        .block_on()
                        .unwrap();
                    let git_backend = get_git_backend(&repo);
                    let mut tx = repo.start_transaction();
                    pending_commit_ids = pending_commit_ids
                        .into_iter()
                        .filter_map(|commit_id| {
                            match git_backend.import_head_commits([&commit_id]) {
                                Ok(()) => {
                                    // update index as git::import_refs() would do
                                    let commit = repo.store().get_commit(&commit_id).unwrap();
                                    tx.repo_mut().add_head(&commit).block_on().unwrap();
                                    None
                                }
                                Err(BackendError::ObjectNotFound { .. }) => Some(commit_id),
                                Err(err) => {
                                    eprintln!(
                                        "import error in reader {i} (maybe lock contention?): {}",
                                        iter::successors(
                                            Some(&err as &dyn std::error::Error),
                                            |e| e.source(),
                                        )
                                        .join(": ")
                                    );
                                    Some(commit_id)
                                }
                            }
                        })
                        .collect_vec();
                    if tx.repo().has_changes() {
                        tx.commit(format!("reader {i}")).block_on().unwrap();
                    }
                    thread::yield_now();
                }
                if !pending_commit_ids.is_empty() {
                    // It's not an error if some of the readers couldn't observe the commits. It's
                    // unlikely, but possible if the git backend had strong negative object cache
                    // for example.
                    eprintln!(
                        "reader {i} couldn't observe the following commits: \
                         {pending_commit_ids:#?}"
                    );
                }
            });
        }
    });

    // The index should be consistent with the store.
    let repo = repo
        .reload_at_head(Some(WorkspaceName::DEFAULT))
        .block_on()?;
    for commit_id in &commit_ids {
        assert!(repo.index().has_id(commit_id).block_on()?);
        let commit = repo.store().get_commit(commit_id)?;
        assert_eq!(
            repo.resolve_change_id(commit.change_id())
                .block_on()?
                .and_then(ResolvedChangeTargets::into_visible),
            Some(vec![commit_id.clone()]),
        );
    }
    Ok(())
}

fn create_rooted_commit(mut_repo: &mut MutableRepo) -> CommitBuilder<'_> {
    let signature = Signature {
        name: "Test User".to_owned(),
        email: "test.user@example.com".to_owned(),
        timestamp: Timestamp {
            // avoid underflow during timestamp adjustment
            timestamp: MillisSinceEpoch(1_000_000),
            tz_offset: 0,
        },
    };
    mut_repo
        .new_commit(
            vec![mut_repo.store().root_commit_id().clone()],
            mut_repo.store().empty_merged_tree(),
        )
        .set_author(signature.clone())
        .set_committer(signature)
}

#[test]
fn test_shallow_commits_lack_parents() -> TestResult {
    let settings = testutils::user_settings();
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let test_env = &test_repo.env;
    let repo = &test_repo.repo;
    let git_repo = get_git_repo(repo);
    let import_options = upstream_track_import_options();

    // D   E (`main`)
    // |   |
    // B   C // shallow boundary
    // | /
    // A
    // |
    // git_root
    let git_root = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[]);

    let a = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[git_root]);

    let b = empty_git_commit(&git_repo, "refs/remotes/upstream/feature", &[a]);
    let c = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[a]);

    let d = empty_git_commit(&git_repo, "refs/remotes/upstream/feature", &[b]);
    let e = empty_git_commit(&git_repo, "refs/remotes/upstream/main", &[c]);

    testutils::git::set_symbolic_reference(&git_repo, "HEAD", "refs/remotes/upstream/main");

    let make_shallow = |repo, mut shallow_commits: Vec<_>| {
        let shallow_file = get_git_backend(repo).git_repo().shallow_file();
        shallow_commits.sort();
        let mut buf = Vec::<u8>::new();
        for commit in shallow_commits {
            writeln!(buf, "{commit}").unwrap();
        }
        fs::write(shallow_file.unwrap(), buf).unwrap();
        // Changing parent links invalidates existing index segments, even when
        // none of the imported refs move. This is also required by unshallow.
        repo.index_store()
            .downcast_ref::<jj_lib::default_index::DefaultIndexStore>()
            .unwrap()
            .reinit()
            .unwrap();
        // Reload the repo to invalidate mtime-based in-memory cache
        test_env.load_repo_at_head(&settings, test_repo.repo_path())
    };
    let repo = make_shallow(repo, vec![b, c]);

    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    let repo = tx.commit("import").block_on()?;
    let store = repo.store();
    let root = store.root_commit_id();

    let expected_heads = hashset! {
        jj_id(d),
        jj_id(e),
    };
    assert_eq!(*repo.view().heads(), expected_heads);

    let parents = |store: &Arc<jj_core::store::Store>, commit| {
        let commit = store.get_commit(&jj_id(commit)).unwrap();
        commit.parent_ids().to_vec()
    };

    assert_eq!(
        parents(store, b),
        vec![root.clone()],
        "shallow commits have the root commit as a parent"
    );
    assert_eq!(
        parents(store, c),
        vec![root.clone()],
        "shallow commits have the root commit as a parent"
    );

    // deepen the shallow clone
    let repo = make_shallow(&repo, vec![a]);

    let mut tx = repo.start_transaction();
    git::import_refs(tx.repo_mut(), &import_options).block_on()?;
    let repo = tx.commit("import").block_on()?;
    let store = repo.store();
    let root = store.root_commit_id();

    assert_eq!(
        parents(store, a),
        vec![root.clone()],
        "shallow commits have the root commit as a parent"
    );
    assert_eq!(
        parents(store, b),
        vec![jj_id(a)],
        "unshallowed commits have parents"
    );
    assert_eq!(
        parents(store, c),
        vec![jj_id(a)],
        "unshallowed commits have correct parents"
    );
    assert!(repo.index().has_id(&jj_id(a)).block_on()?);
    Ok(())
}

#[test]
fn test_remote_remove_refs() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);

    let mut tx = test_repo.repo.start_transaction();
    git::add_remote(tx.repo_mut(), "foo".as_ref(), "https://example.com/", None)?;
    let _repo = tx.commit("test").block_on()?;
    // Reload after Git configuration change.
    let repo = &test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());

    let git_repo = get_git_repo(repo);
    empty_git_commit(&git_repo, "refs/remotes/foo/a", &[]);
    empty_git_commit(&git_repo, "refs/remotes/foo/x/y", &[]);
    let commit_foobar_a = empty_git_commit(&git_repo, "refs/remotes/foobar/a", &[]);
    empty_git_commit(&git_repo, "refs/jj/remote-tags/foo/x/y", &[]);
    let commit_tag_foobar_a = empty_git_commit(&git_repo, "refs/jj/remote-tags/foobar/a", &[]);

    let mut tx = repo.start_transaction();
    git::remove_remote(tx.repo_mut(), "foo".as_ref())?;
    let repo = &tx.commit("remove").block_on()?;

    let git_repo = get_git_repo(repo);
    // remote bookmarks
    assert!(git_repo.try_find_reference("refs/remotes/foo/a")?.is_none());
    assert!(
        git_repo
            .try_find_reference("refs/remotes/foo/x/y")?
            .is_none()
    );
    assert_eq!(
        git_repo.find_reference("refs/remotes/foobar/a")?.id(),
        commit_foobar_a,
    );

    // remote tags
    assert!(
        git_repo
            .try_find_reference("refs/jj/remote-tags/foo/x/y")?
            .is_none()
    );
    assert_eq!(
        git_repo
            .find_reference("refs/jj/remote-tags/foobar/a")?
            .id(),
        commit_tag_foobar_a,
    );
    Ok(())
}

#[test]
fn test_remote_rename_refs() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);

    let mut tx = test_repo.repo.start_transaction();
    git::add_remote(tx.repo_mut(), "foo".as_ref(), "https://example.com/", None)?;
    let _repo = tx.commit("test").block_on()?;
    // Reload after Git configuration change.
    let repo = &test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());

    let git_repo = get_git_repo(repo);
    let commit_foo_a = empty_git_commit(&git_repo, "refs/remotes/foo/a", &[]);
    let commit_foo_x_y = empty_git_commit(&git_repo, "refs/remotes/foo/x/y", &[]);
    let commit_foobar_a = empty_git_commit(&git_repo, "refs/remotes/foobar/a", &[]);
    let commit_tag_foo_x_y = empty_git_commit(&git_repo, "refs/jj/remote-tags/foo/x/y", &[]);
    let commit_tag_foobar_a = empty_git_commit(&git_repo, "refs/jj/remote-tags/foobar/a", &[]);

    // Add a branch config section with `rebase = true` referencing the remote.
    // This is standard git config and should not prevent renaming.
    {
        let config_path = git_repo.path().join("config");
        let mut config = std::fs::read_to_string(&config_path).unwrap();
        config.push_str(
            r#"
            [branch "main"]
            remote = foo
            merge = refs/heads/main
            rebase = true
           "#,
        );
        std::fs::write(&config_path, config).unwrap();
    }
    // Reload to pick up the config change.
    let repo = &test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());

    let mut tx = repo.start_transaction();
    git::rename_remote(tx.repo_mut(), "foo".as_ref(), "bar".as_ref())?;
    let repo = &tx.commit("rename").block_on()?;

    let git_repo = get_git_repo(repo);
    // remote bookmarks
    assert!(git_repo.try_find_reference("refs/remotes/foo/a")?.is_none());
    assert!(
        git_repo
            .try_find_reference("refs/remotes/foo/x/y")?
            .is_none()
    );
    assert_eq!(
        git_repo.find_reference("refs/remotes/bar/a")?.id(),
        commit_foo_a,
    );
    assert_eq!(
        git_repo.find_reference("refs/remotes/bar/x/y")?.id(),
        commit_foo_x_y,
    );
    assert_eq!(
        git_repo.find_reference("refs/remotes/foobar/a")?.id(),
        commit_foobar_a,
    );

    // remote tags
    assert!(
        git_repo
            .try_find_reference("refs/jj/remote-tags/foo/x/y")?
            .is_none()
    );
    assert_eq!(
        git_repo.find_reference("refs/jj/remote-tags/bar/x/y")?.id(),
        commit_tag_foo_x_y,
    );
    assert_eq!(
        git_repo
            .find_reference("refs/jj/remote-tags/foobar/a")?
            .id(),
        commit_tag_foobar_a,
    );
    Ok(())
}

fn user_settings_without_change_id() -> UserSettings {
    let mut config = base_user_config();
    let mut layer = ConfigLayer::empty(ConfigSource::Default);
    layer
        .set_value("git.write-change-id-header", false)
        .unwrap();
    config.add_layer(layer);
    testutils::user_settings_from_config(config)
}

#[test]
fn test_push_updates_with_options() -> TestResult {
    let settings = testutils::user_settings();
    let temp_dir = testutils::new_temp_dir();
    let setup = set_up_push_repos(&settings, &temp_dir);
    let git_settings = GitSettings::from_settings(&settings)?;

    std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&setup.source_repo_dir)
        .args(["config", "receive.advertisePushOptions", "true"])
        .output()?;

    // Set up pre-receive hook to echo back received options
    let hooks_dir = setup.source_repo_dir.join("hooks");
    fs::create_dir_all(&hooks_dir)?;
    let hook_path = hooks_dir.join("pre-receive");
    let hook_content = r#"#!/bin/sh
    if [ -n "$GIT_PUSH_OPTION_COUNT" ] && [ "$GIT_PUSH_OPTION_COUNT" -gt 0 ]; then
        i=0
        while [ $i -lt "$GIT_PUSH_OPTION_COUNT" ]; do
            eval "option_value=\$GIT_PUSH_OPTION_$i"
            echo "Push-Option: $option_value"
            i=$((i + 1))
        done
    fi
    "#;
    fs::write(&hook_path, hook_content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o700))?;
    }

    let remote_output = Arc::new(std::sync::Mutex::new(Vec::new()));
    struct CapturingCallback {
        output: Arc<std::sync::Mutex<Vec<u8>>>,
    }
    impl GitSubprocessCallback for CapturingCallback {
        fn needs_progress(&self) -> bool {
            false
        }
        fn progress(&mut self, _progress: &git::GitProgress) -> std::io::Result<()> {
            Ok(())
        }
        fn local_sideband(
            &mut self,
            _message: &[u8],
            _term: Option<GitSidebandLineTerminator>,
        ) -> std::io::Result<()> {
            Ok(())
        }
        fn remote_sideband(
            &mut self,
            message: &[u8],
            _term: Option<GitSidebandLineTerminator>,
        ) -> std::io::Result<()> {
            if let Ok(mut output) = self.output.lock() {
                output.extend_from_slice(message);
            }
            Ok(())
        }
    }
    let mut callback = CapturingCallback {
        output: remote_output.clone(),
    };

    let result = git::push_updates(
        setup.jj_repo.as_ref(),
        git_settings.to_subprocess_options(),
        "origin".as_ref(),
        &[GitRefUpdate {
            qualified_name: "refs/heads/main".into(),
            targets: Diff::new(&setup.main_commit, &setup.child_of_main_commit)
                .map(|commit| Some(git_id(commit))),
        }],
        &mut callback,
        &GitPushOptions {
            remote_push_options: vec![
                "merge_request.create".to_owned(),
                "merge_request.draft".to_owned(),
            ],
        },
    )?;

    let stats = result;
    assert_eq!(
        stats.pushed,
        vec![jj_core::ref_name::GitRefNameBuf::from("refs/heads/main")]
    );
    assert!(stats.all_ok(), "{stats:?}");

    let captured_bytes = remote_output.lock().unwrap();
    let captured_string = String::from_utf8_lossy(&captured_bytes);
    assert!(captured_string.contains("Push-Option: merge_request.create"));
    assert!(captured_string.contains("Push-Option: merge_request.draft"));
    Ok(())
}

fn upstream_track_import_options() -> GitImportOptions {
    GitImportOptions {
        remote_auto_track_bookmarks: HashMap::from([("upstream".into(), StringMatcher::all())]),
        ..default_import_options()
    }
}

fn auto_track_import_options() -> GitImportOptions {
    let remotes_used_in_tests = ["origin", "upstream"];
    let auto_track_bookmarks = remotes_used_in_tests
        .into_iter()
        .map(|name| (name.into(), StringMatcher::all()))
        .collect();
    GitImportOptions {
        // don't use `auto_local_bookmark: bool` which is deprecated
        remote_auto_track_bookmarks: auto_track_bookmarks,
        ..default_import_options()
    }
}

fn default_import_options() -> GitImportOptions {
    GitImportOptions {
        abandon_unreachable_commits: true,
        record_synthetic_predecessors: true,
        remote_auto_track_bookmarks: HashMap::new(),
    }
}

#[track_caller]
fn assert_fetch_and_push_urls(
    repo: &Arc<ReadonlyRepo>,
    remote_name: &str,
    expected_fetch_url: Option<&str>,
    expected_push_url: Option<&str>,
) {
    let git_repo = get_git_repo(repo);
    let remote = git_repo
        .find_remote(remote_name)
        .expect("unable to find remote");
    let actual_fetch_url = remote.url(Direction::Fetch);
    let actual_push_url = remote.url(Direction::Push);

    let expected_fetch_url = expected_fetch_url
        .map(|u| gix::Url::try_from(u).expect("failed to parse the expected fetch url"));
    let expected_push_url = expected_push_url
        .map(|u| gix::Url::try_from(u).expect("failed to parse the expected push url"));

    assert_eq!(actual_fetch_url, expected_fetch_url.as_ref());
    assert_eq!(actual_push_url, expected_push_url.as_ref());
}

#[test]
fn test_set_remote_urls() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;

    let mut tx = repo.start_transaction();
    let remote_name = "foo";
    git::add_remote(
        tx.repo_mut(),
        remote_name.as_ref(),
        "https://example.com/repo/path",
        None,
    )?;

    // test initial state after adding the remote
    let repo = &test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());

    assert_fetch_and_push_urls(
        repo,
        remote_name,
        Some("https://example.com/repo/path"),
        Some("https://example.com/repo/path"),
    );

    // test setting just the push url

    git::set_remote_urls(
        repo.store(),
        remote_name.as_ref(),
        None,
        Some("git@example.com:repo/path"),
    )?;
    let repo = &test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());
    assert_fetch_and_push_urls(
        repo,
        remote_name,
        Some("https://example.com/repo/path"),
        Some("git@example.com:repo/path"),
    );

    // test setting just the fetch url

    git::set_remote_urls(
        repo.store(),
        remote_name.as_ref(),
        Some("https://example.com/repo/path2"),
        None,
    )?;
    let repo = &test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());
    assert_fetch_and_push_urls(
        repo,
        remote_name,
        Some("https://example.com/repo/path2"),
        Some("git@example.com:repo/path"),
    );

    // test setting both the fetch and push urls

    git::set_remote_urls(
        repo.store(),
        remote_name.as_ref(),
        Some("https://example.com/repo/path3"),
        Some("git@example.com:repo/path3"),
    )?;
    let repo = &test_repo
        .env
        .load_repo_at_head(&testutils::user_settings(), test_repo.repo_path());
    assert_fetch_and_push_urls(
        repo,
        remote_name,
        Some("https://example.com/repo/path3"),
        Some("git@example.com:repo/path3"),
    );
    Ok(())
}

#[test]
fn test_remote_name_validation() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);

    let try_add_remote = |name: &str| {
        let mut tx = test_repo.repo.start_transaction();
        git::add_remote(tx.repo_mut(), name.as_ref(), "https://example.com/", None)
    };

    // Valid remote name
    try_add_remote("origin")?;

    // Empty remote name
    assert_matches!(
        try_add_remote(""),
        Err(git::GitRemoteManagementError::RemoteName(
            git::GitRemoteNameError::InvalidName(_)
        ))
    );

    // Whitespace in remote name
    assert_matches!(
        try_add_remote("my remote"),
        Err(git::GitRemoteManagementError::RemoteName(
            git::GitRemoteNameError::InvalidName(_)
        ))
    );

    // Tab in remote name
    assert_matches!(
        try_add_remote("my\tremote"),
        Err(git::GitRemoteManagementError::RemoteName(
            git::GitRemoteNameError::InvalidName(_)
        ))
    );

    // Newline in remote name
    assert_matches!(
        try_add_remote("my\nremote"),
        Err(git::GitRemoteManagementError::RemoteName(
            git::GitRemoteNameError::InvalidName(_)
        ))
    );

    // Leading whitespace
    assert_matches!(
        try_add_remote(" origin"),
        Err(git::GitRemoteManagementError::RemoteName(
            git::GitRemoteNameError::InvalidName(_)
        ))
    );

    // Slash in remote name (jj-specific restriction)
    assert_matches!(
        try_add_remote("foo/bar"),
        Err(git::GitRemoteManagementError::RemoteName(
            git::GitRemoteNameError::WithSlash(_)
        ))
    );

    // Reserved name for local git repo
    assert_matches!(
        try_add_remote("git"),
        Err(git::GitRemoteManagementError::RemoteName(
            git::GitRemoteNameError::ReservedName
        ))
    );

    Ok(())
}
