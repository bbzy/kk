// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Bootstrap ordinary Git storage before the shared migration cleanup.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use serde::Deserialize;
use serde::Serialize;

use super::MigrationLock;
use super::Result;
use super::atomic_write;
use super::canonical;
use super::fail;
use super::read;
use super::sync_directory;
use super::wrap;
use crate::backend::BackendInitError;
use crate::backend::CommitId;
use crate::default_backend_factories::default_working_copy_factory;
use crate::git;
use crate::git::GitImportOptions;
use crate::git_backend::GitBackend;
use crate::op_store::RefTarget;
use crate::op_store::RemoteRefState;
use crate::ref_name::RefName;
use crate::ref_name::RemoteName;
use crate::ref_name::RemoteRefSymbol;
use crate::ref_name::WorkspaceName;
use crate::store_factories::StoreInitializers;
use crate::repo::Repo as _;
use crate::settings::UserSettings;
use crate::signing_factory::signer_from_settings;

const JOURNAL: &str = "kk-migration.toml";
const LOCK: &str = "kk-migration.lock";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Prepared,
    Relocated,
    Published,
    WorkspaceReady,
    Committed,
}

pub(super) struct Bootstrap {
    root: PathBuf,
    lock: MigrationLock,
}

impl Bootstrap {
    pub(super) fn finish(self) -> Result<()> {
        let directory = git_dir(&self.root)?;
        let owner = self.root.join(".kk").join(JOURNAL);
        if owner.exists() {
            fs::remove_file(owner).map_err(wrap)?;
            sync_directory(&self.root.join(".kk"))?;
        }
        fs::remove_file(directory.join(JOURNAL)).map_err(wrap)?;
        sync_directory(&directory)?;
        drop(self.lock);
        fs::remove_file(directory.join(LOCK)).map_err(wrap)?;
        sync_directory(&directory)
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Inspection {
    head: Option<CommitId>,
    branches: BTreeMap<String, CommitId>,
    tags: BTreeMap<String, CommitId>,
    heads: BTreeSet<CommitId>,
    tracking: BTreeMap<String, String>,
    refs: BTreeMap<String, String>,
    config: Vec<u8>,
    bare_config: Vec<u8>,
    index: Option<Vec<u8>>,
}

#[derive(Deserialize, Serialize)]
struct Journal {
    version: u32,
    root: PathBuf,
    #[serde(with = "super::journal_bytes")]
    config: Option<Vec<u8>>,
    #[serde(with = "super::journal_bytes")]
    bare_config: Option<Vec<u8>>,
    committed: bool,
}

fn git_dir(root: &Path) -> Result<PathBuf> {
    let source = root.join(".git");
    let destination = root.join(".kk/repo/store/git");
    match (source.is_dir(), destination.is_dir()) {
        (true, false) => Ok(source),
        (false, true) => Ok(destination),
        _ => fail("Git migration storage changed; refusing automatic recovery."),
    }
}

pub(super) fn is_incomplete(repo: &Path) -> bool {
    repo.join("store/git").join(JOURNAL).exists()
        || repo
            .parent()
            .and_then(Path::parent)
            .is_some_and(|root| root.join(".git").join(JOURNAL).exists())
}

fn command(settings: &UserSettings, root: &Path) -> Result<Command> {
    let executable: PathBuf = settings.get("git.executable-path").map_err(wrap)?;
    let mut command = Command::new(executable);
    command
        .current_dir(root)
        .args(["-c", "core.fsmonitor=false"])
        .arg("--git-dir")
        .arg(root.join(".git"))
        .arg("--work-tree")
        .arg(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    Ok(command)
}

fn output(settings: &UserSettings, root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let result = command(settings, root)?.args(args).output().map_err(wrap)?;
    if !result.status.success() {
        return fail(format!(
            "Git migration inspection failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    Ok(result.stdout)
}

fn inspect(settings: &UserSettings, root: &Path) -> Result<Inspection> {
    let source = root.join(".git");
    if !source
        .symlink_metadata()
        .map_err(wrap)?
        .file_type()
        .is_dir()
    {
        return fail(
            "Ordinary Git migration requires a .git directory; Git worktrees and external storage \
             are unsupported.",
        );
    }
    let git = gix::open(&source).map_err(wrap)?;
    if git.is_bare() || canonical(git.common_dir())? != canonical(&source)? {
        return fail("Git migration requires an ordinary, single-workspace repository.");
    }
    super::check_git_state(&git)?;
    if !super::collect_worktrees(&source)?.is_empty() {
        return fail("Git linked worktrees are unsupported by ordinary Git migration.");
    }
    super::check_git_submodules(
        &BTreeMap::from([(WorkspaceName::DEFAULT.to_owned(), root.to_owned())]),
        &source,
        &BTreeMap::new(),
        true,
    )?;
    let snapshot = git.config_snapshot();
    if snapshot.boolean("core.sparseCheckout").unwrap_or(false)
        || snapshot
            .boolean("extensions.worktreeConfig")
            .unwrap_or(false)
        || snapshot.string("core.worktree").is_some()
        || snapshot.string("extensions.partialClone").is_some()
        || source.join("objects/info/alternates").exists()
    {
        return fail(
            "Sparse checkout, partial clones, per-worktree configuration, and external Git \
             storage are unsupported by ordinary Git migration.",
        );
    }
    let mut config =
        gix::config::File::from_path_no_includes(source.join("config"), gix::config::Source::Local)
            .map_err(wrap)?;
    if config.sections().any(|section| {
        section.header().name().eq_ignore_ascii_case(b"includeIf")
            || section.header().name().eq_ignore_ascii_case(b"include")
    }) {
        return fail("Git configuration includes are unsupported by ordinary Git migration.");
    }
    if !source
        .join("config")
        .symlink_metadata()
        .map_err(wrap)?
        .is_file()
    {
        return fail("Git migration requires a regular configuration file.");
    }
    for name in git.remote_names() {
        if name == b"git".as_slice() {
            return fail("The remote name 'git' is reserved by kk; rename it before migration.");
        }
    }

    let head = git.head().map_err(wrap)?;
    let head = if head.is_unborn() {
        None
    } else {
        Some(CommitId::from_bytes(
            git.head_id().map_err(wrap)?.as_bytes(),
        ))
    };
    let staged = if head.is_some() {
        let result = command(settings, root)?
            .args([
                "diff-index",
                "--cached",
                "--quiet",
                "--ita-visible-in-index",
                "HEAD",
                "--",
            ])
            .output()
            .map_err(wrap)?;
        match result.status.code() {
            Some(0) => false,
            Some(1) => true,
            _ => {
                return fail(format!(
                    "Cannot inspect Git index: {}",
                    String::from_utf8_lossy(&result.stderr)
                ));
            }
        }
    } else {
        !output(settings, root, &["ls-files", "--stage", "-z"])?.is_empty()
    };
    if staged {
        return fail(
            "Git index has staged changes; commit or unstage them before running kk migrate.",
        );
    }
    let mut result = Inspection {
        head: head.clone(),
        branches: BTreeMap::new(),
        tags: BTreeMap::new(),
        heads: head.into_iter().collect(),
        tracking: BTreeMap::new(),
        refs: BTreeMap::new(),
        config: read(&source.join("config"))?,
        bare_config: Vec::new(),
        index: super::optional_read(&source.join("index"))?,
    };
    let references = git.references().map_err(wrap)?;
    for reference in references.all().map_err(wrap)? {
        let mut reference = reference.map_err(wrap)?;
        let name = std::str::from_utf8(reference.name().as_bstr())
            .map_err(wrap)?
            .to_owned();
        if name == "refs/stash" {
            return fail(
                "Git stash entries must be preserved or removed before running kk migrate.",
            );
        }
        if let Some(target) = reference.target().try_name() {
            if name.starts_with("refs/remotes/") && name.ends_with("/HEAD") {
                result.refs.insert(name, target.to_string());
                continue;
            }
            return fail(format!(
                "Symbolic Git reference {name} cannot be imported losslessly."
            ));
        }
        let oid = reference
            .target()
            .try_id()
            .expect("direct reference")
            .to_owned();
        let object = git.find_object(oid).map_err(wrap)?;
        if object.kind == gix::objs::Kind::Tag {
            return fail(format!(
                "Annotated Git tag {name} cannot be imported losslessly; preserve its annotation \
                 before migration."
            ));
        }
        let id = reference.peel_to_commit().map_err(wrap)?.id;
        let id = CommitId::from_bytes(id.as_bytes());
        if let Some(branch) = name.strip_prefix("refs/heads/") {
            result.branches.insert(branch.to_owned(), id.clone());
        } else if let Some(tag) = name.strip_prefix("refs/tags/") {
            result.tags.insert(tag.to_owned(), id.clone());
        } else if let Some(remote_branch) = name.strip_prefix("refs/remotes/") {
            let Some((remote, branch)) = remote_branch.split_once('/') else {
                return fail(format!("Unsupported Git reference {name}."));
            };
            if remote == "git" || branch == "HEAD" {
                return fail(format!(
                    "Git reference {name} cannot be imported losslessly."
                ));
            }
        } else {
            return fail(format!(
                "Git reference {name} cannot be imported losslessly."
            ));
        }
        result.refs.insert(name, oid.to_string());
        result.heads.insert(id);
    }
    let upstreams = output(
        settings,
        root,
        &[
            "for-each-ref",
            "--format=%(refname:strip=2)%09%(upstream)",
            "refs/heads/",
        ],
    )?;
    for line in std::str::from_utf8(&upstreams).map_err(wrap)?.lines() {
        let (branch, upstream) = line
            .split_once('\t')
            .ok_or_else(|| wrap("Invalid Git upstream record"))?;
        if upstream.is_empty() {
            continue;
        }
        let mapping = upstream
            .strip_prefix("refs/remotes/")
            .and_then(|name| name.split_once('/'));
        let Some((remote, name)) =
            mapping.filter(|(remote, name)| *remote != "git" && *name == branch)
        else {
            return fail(format!(
                "Git upstream {branch} -> {upstream} cannot be represented by same-name kk \
                 tracking."
            ));
        };
        if !result.refs.contains_key(upstream) {
            return fail(format!("Git upstream {upstream} has no recorded target."));
        }
        result.tracking.insert(name.to_owned(), remote.to_owned());
    }
    output(
        settings,
        root,
        &[
            "fsck",
            "--connectivity-only",
            "--no-reflogs",
            "--no-dangling",
        ],
    )?;
    let retained_refs = result
        .branches
        .iter()
        .map(|(name, id)| (format!("refs/heads/{name}"), BTreeSet::from([id.clone()])))
        .chain(
            result
                .tags
                .iter()
                .map(|(name, id)| (format!("refs/tags/{name}"), BTreeSet::from([id.clone()]))),
        )
        .collect();
    super::git_cleanup::inspect_git_import(settings, &git, result.heads.clone(), retained_refs)?;
    config.set_raw_value("core.bare", "true").map_err(wrap)?;
    config
        .set_raw_value("core.logAllRefUpdates", "false")
        .map_err(wrap)?;
    result.bare_config = config.to_string().into_bytes();
    Ok(result)
}

fn write_journal(directory: &Path, journal: &Journal) -> Result<()> {
    atomic_write(
        &directory.join(JOURNAL),
        toml_edit::ser::to_string(journal).map_err(wrap)?.as_bytes(),
    )
}

fn rollback(root: &Path, journal: &Journal) -> Result<()> {
    let metadata = root.join(".kk");
    let owner = metadata.join(JOURNAL);
    if let Ok(stat) = metadata.symlink_metadata() {
        let owned = if owner.exists() {
            read(&owner)? == toml_edit::ser::to_string(journal).map_err(wrap)?.as_bytes()
        } else {
            // Creation may have been interrupted before the ownership marker.
            stat.is_dir() && fs::read_dir(&metadata).map_err(wrap)?.next().is_none()
        };
        if !stat.file_type().is_dir() || !owned {
            return fail(
                "Unexpected .kk metadata; refusing to remove it during Git migration rollback.",
            );
        }
    }
    let directory = git_dir(root)?;
    let config = read(&directory.join("config"))?;
    if Some(&config) != journal.config.as_ref() && Some(&config) != journal.bare_config.as_ref() {
        return fail("Git configuration changed during migration; refusing automatic rollback.");
    }
    let original = journal
        .config
        .as_ref()
        .ok_or_else(|| wrap("Missing Git migration config"))?;
    atomic_write(&directory.join("config"), original)?;
    // This namespace was rejected at preflight and contains only bootstrap roots.
    let keep = directory.join("refs/jj/keep");
    if keep.exists() {
        fs::remove_dir_all(&keep).map_err(wrap)?;
        super::remove_empty_directories(&directory.join("refs/jj"))?;
    }
    if directory != root.join(".git") {
        fs::rename(&directory, root.join(".git")).map_err(wrap)?;
        sync_directory(root)?;
    }
    if metadata.exists() {
        fs::remove_dir_all(metadata).map_err(wrap)?;
    }
    fs::remove_file(root.join(".git").join(JOURNAL)).map_err(wrap)?;
    sync_directory(&root.join(".git"))
}

async fn initialize(
    settings: &UserSettings,
    root: &Path,
    inspection: &Inspection,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<()> {
    let metadata = root.join(".kk");
    fs::create_dir(&metadata).map_err(wrap)?;
    atomic_write(
        &metadata.join(JOURNAL),
        &read(&root.join(".git").join(JOURNAL))?,
    )?;
    let repo_path = metadata.join("repo");
    fs::create_dir(&repo_path).map_err(wrap)?;
    let repo = StoreInitializers {
        backend: &|settings, store| {
            let destination = store.join("git");
            fs::rename(root.join(".git"), &destination)
                .map_err(|err| BackendInitError(err.into()))?;
            atomic_write(&destination.join("config"), &inspection.bare_config)
                .map_err(|err| BackendInitError(err.into()))?;
            sync_directory(root).map_err(|err| BackendInitError(err.into()))?;
            sync_directory(store).map_err(|err| BackendInitError(err.into()))?;
            let git = gix::ThreadSafeRepository::open(&destination)
                .map_err(|err| BackendInitError(err.into()))?;
            let options = crate::default_backend_factories::git_backend_settings(&settings)
                .map_err(|err| BackendInitError(err.into()))?;
            Ok(Box::new(GitBackend::init_with_repo(store, git, &options)?))
        },
        workspace_store: crate::default_backend_factories::default_workspace_store_initializer(),
        op_store: crate::default_backend_factories::default_op_store_initializer(),
        op_heads_store: crate::default_backend_factories::default_op_heads_store_initializer(),
        index_store: crate::default_backend_factories::default_index_store_initializer(),
    }.init_repo(settings, &repo_path, signer_from_settings(settings).map_err(wrap)?)
    .await
    .map_err(wrap)?;
    hook(Step::Relocated)?;
    let backend = git::get_git_backend(repo.store()).map_err(wrap)?;
    backend
        .import_head_commits(&inspection.heads)
        .map_err(wrap)?;
    let mut commits = Vec::new();
    for id in &inspection.heads {
        commits.push(repo.store().get_commit_async(id).await.map_err(wrap)?);
    }
    let mut tx = repo.start_transaction();
    tx.repo_mut().add_heads(&commits).await.map_err(wrap)?;
    git::import_some_refs(
        tx.repo_mut(),
        &GitImportOptions {
            abandon_unreachable_commits: false,
            record_synthetic_predecessors: false,
            remote_auto_track_bookmarks: Default::default(),
        },
        |_, _| true,
    )
    .await
    .map_err(wrap)?;
    for (name, id) in &inspection.branches {
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(name), RefTarget::normal(id.clone()));
    }
    for (name, id) in &inspection.tags {
        tx.repo_mut()
            .set_local_tag_target(RefName::new(name), RefTarget::normal(id.clone()));
    }
    for (name, remote) in &inspection.tracking {
        let symbol = RemoteRefSymbol {
            name: RefName::new(name),
            remote: RemoteName::new(remote),
        };
        let mut reference = tx.repo().get_remote_bookmark(symbol).clone();
        reference.state = RemoteRefState::Tracked;
        tx.repo_mut().set_remote_bookmark(symbol, reference);
    }
    let parent = match &inspection.head {
        Some(id) => repo.store().get_commit_async(id).await.map_err(wrap)?,
        None => repo.store().root_commit().await,
    };
    let working = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], parent.tree())
        .write()
        .await
        .map_err(wrap)?;
    tx.repo_mut()
        .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), working.id().clone())
        .map_err(wrap)?;
    let repo = tx
        .commit("import Git repository for migration")
        .await
        .map_err(wrap)?;
    hook(Step::Published)?;
    let state = metadata.join("working_copy");
    fs::create_dir(&state).map_err(wrap)?;
    let wc = default_working_copy_factory()
        .init_working_copy(
            repo.store().clone(),
            root.to_owned(),
            state.clone(),
            repo.op_id().clone(),
            WorkspaceName::DEFAULT.to_owned(),
            settings,
        )
        .map_err(wrap)?;
    fs::write(state.join("type"), wc.name()).map_err(wrap)?;
    let mut locked = wc.start_mutation().await.map_err(wrap)?;
    locked.reset(&working).await.map_err(wrap)?;
    locked.finish(repo.op_id().clone()).await.map_err(wrap)?;
    repo.loader()
        .workspace_store()
        .add(WorkspaceName::DEFAULT, root)
        .map_err(wrap)?;
    sync_directory(&metadata)?;
    hook(Step::WorkspaceReady)
}

pub(super) async fn prepare(settings: &UserSettings, selected: &Path) -> Result<Option<Bootstrap>> {
    prepare_with_hook(settings, selected, |_| Ok(())).await
}

async fn prepare_with_hook(
    settings: &UserSettings,
    selected: &Path,
    mut hook: impl FnMut(Step) -> Result<()>,
) -> Result<Option<Bootstrap>> {
    let selected = canonical(selected)?;
    let Some(root) = selected.ancestors().find(|path| {
        [".kk", ".jj", ".git"]
            .iter()
            .any(|name| path.join(name).symlink_metadata().is_ok())
    }) else {
        return Ok(None);
    };
    if crate::workspace::has_virtual_git(root) {
        return fail(format!(
            "Legacy virtual Git view at {} is unsupported; use an older kk version supporting `kk \
             virtual-git clean` to remove it before migration",
            root.join(".git").display()
        ));
    }

    let pending = root.join(".git").join(JOURNAL).exists()
        || root.join(".kk/repo/store/git").join(JOURNAL).exists();
    if !pending && (root.join(".kk").exists() || root.join(".jj").exists()) {
        return Ok(None);
    }
    let before = if pending {
        None
    } else {
        Some(inspect(settings, root)?)
    };
    let directory = git_dir(root)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(LOCK))
        .map_err(wrap)?;
    lock.try_lock()
        .map_err(|err| wrap(format!("Git migration is busy: {err}")))?;
    let lock = MigrationLock(lock);
    if pending {
        let journal: Journal =
            toml_edit::de::from_slice(&read(&directory.join(JOURNAL))?).map_err(wrap)?;
        if journal.version != 1
            || journal.root != root
            || journal.config.is_none()
            || journal.bare_config.is_none()
        {
            return fail("Invalid Git migration journal; refusing automatic recovery.");
        }
        if journal.committed {
            if root.join(".git").exists() {
                return fail("Committed Git migration has unexpected source storage.");
            }
            return Ok(Some(Bootstrap {
                root: root.to_owned(),
                lock,
            }));
        }
        rollback(root, &journal)?;
    }
    let current = inspect(settings, root)?;
    if before.as_ref().is_some_and(|before| before != &current) {
        return fail("Git repository changed during preflight; stop writers and retry migration.");
    }
    let mut journal = Journal {
        version: 1,
        root: root.to_owned(),
        config: Some(current.config.clone()),
        bare_config: Some(current.bare_config.clone()),
        committed: false,
    };
    write_journal(&root.join(".git"), &journal)?;
    let initialized = async {
        hook(Step::Prepared)?;
        initialize(settings, root, &current, &mut hook).await
    }
    .await;
    if let Err(error) = initialized {
        rollback(root, &journal)?;
        drop(lock);
        fs::remove_file(root.join(".git").join(LOCK)).map_err(wrap)?;
        return Err(error);
    }
    journal.committed = true;
    write_journal(&git_dir(root)?, &journal)?;
    hook(Step::Committed)?;
    Ok(Some(Bootstrap {
        root: root.to_owned(),
        lock,
    }))
}

#[cfg(test)]
mod tests {
    use std::panic::AssertUnwindSafe;

    use pollster::FutureExt as _;
    use test_case::test_case;

    use super::*;
    use crate::config::StackedConfig;

    struct Fixture {
        directory: tempfile::TempDir,
        settings: UserSettings,
    }

    impl Fixture {
        fn new() -> Self {
            let parent = std::env::var_os("TEMP_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let directory = tempfile::Builder::new()
                .prefix("kk-git-migration-")
                .tempdir_in(parent)
                .unwrap();
            let settings =
                UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None)
                    .unwrap();
            let fixture = Self {
                directory,
                settings,
            };
            fixture.git(&["init", "-q"]);
            fs::write(fixture.root().join("file"), b"original\r\n").unwrap();
            fixture.git(&["add", "file"]);
            fixture.git(&["commit", "-qm", "original"]);
            fs::write(fixture.root().join("file"), b"pending\r\n").unwrap();
            fixture
        }

        fn root(&self) -> &Path {
            self.directory.path()
        }

        fn git(&self, args: &[&str]) {
            let result = Command::new("git")
                .current_dir(self.root())
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.autocrlf=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }

    #[test_case(Step::Prepared)]
    #[test_case(Step::Relocated)]
    #[test_case(Step::Published)]
    #[test_case(Step::WorkspaceReady)]
    fn ordinary_failure_rolls_back(step: Step) {
        let fixture = Fixture::new();
        let before = inspect(&fixture.settings, fixture.root()).unwrap();
        let result = prepare_with_hook(&fixture.settings, fixture.root(), |current| {
            if current == step {
                fail("injected failure")
            } else {
                Ok(())
            }
        })
        .block_on();
        assert!(result.is_err());
        assert!(!fixture.root().join(".kk").exists());
        assert_eq!(inspect(&fixture.settings, fixture.root()).unwrap(), before);
        assert_eq!(
            fs::read(fixture.root().join("file")).unwrap(),
            b"pending\r\n"
        );
        assert!(!fixture.root().join(".git").join(JOURNAL).exists());
    }

    #[test]
    fn rollback_preserves_unowned_metadata() {
        let fixture = Fixture::new();
        let result = prepare_with_hook(&fixture.settings, fixture.root(), |step| {
            if step == Step::Prepared {
                fs::create_dir(fixture.root().join(".kk")).unwrap();
                fs::write(fixture.root().join(".kk/unrelated"), b"keep").unwrap();
            }
            Ok(())
        })
        .block_on();
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("Unexpected .kk metadata")
        );
        assert_eq!(
            fs::read(fixture.root().join(".kk/unrelated")).unwrap(),
            b"keep"
        );
        assert!(fixture.root().join(".git/index").exists());
    }

    #[test_case(Step::Prepared)]
    #[test_case(Step::Relocated)]
    #[test_case(Step::Published)]
    #[test_case(Step::WorkspaceReady)]
    #[test_case(Step::Committed)]
    fn interrupted_bootstrap_recovers(step: Step) {
        let fixture = Fixture::new();
        let interrupted = std::panic::catch_unwind(AssertUnwindSafe(|| {
            prepare_with_hook(&fixture.settings, fixture.root(), |current| {
                assert_ne!(current, step, "injected interruption");
                Ok(())
            })
            .block_on()
        }));
        assert!(interrupted.is_err());
        assert!(is_incomplete(&fixture.root().join(".kk/repo")));
        let result = super::super::migrate(&fixture.settings, fixture.root())
            .block_on()
            .unwrap();
        assert!(result.changed);
        assert!(!fixture.root().join(".git").exists());
        assert!(!is_incomplete(&fixture.root().join(".kk/repo")));
        assert_eq!(
            fs::read(fixture.root().join("file")).unwrap(),
            b"pending\r\n"
        );
        assert!(
            !super::super::migrate(&fixture.settings, fixture.root())
                .block_on()
                .unwrap()
                .changed
        );
    }
}
