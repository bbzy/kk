// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Conservative preflight for previously snapshotted leaf workspaces.

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use jj_lib::backend::CommitId;
use jj_lib::derived_data::DerivedData;
use jj_lib::derived_data::DerivedDataStore;
use jj_lib::fsmonitor::FsmonitorSettings;
use jj_lib::fsmonitor::WatchmanConfig;
use jj_lib::fsmonitor::watchman;
use jj_lib::local_working_copy::LocalWorkingCopy;
use jj_lib::local_working_copy::TreeStateSettings;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::settings::UserSettings;
use jj_lib::submodule;
use jj_lib::submodule::Submodule;
use jj_lib::submodule::SubmoduleStates;
use jj_lib::workspace::Workspace;
use jj_local_working_copy::protos::local_working_copy::WatchmanClock;
use jj_local_working_copy::protos::local_working_copy::watchman_clock::WatchmanClock as ClockValue;
use once_cell::unsync::OnceCell;

use super::SubmoduleObservation;
use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::base_ignores_for_workspace;
use crate::command_error::CommandError;
use crate::ui::Ui;

pub(super) fn cache(parent: &WorkspaceCommandHelper) -> io::Result<DerivedData<Vec<String>>> {
    DerivedDataStore::new(parent.repo_path().to_owned())
        .namespace("submodule-snapshots", "watchman-leaf-v5")
}

/// One query captured before any snapshot in an observation pass. A scope may
/// use incremental paths only if its cache proves coverage of `previous_clock`.
/// The query cursor can be newer than that proof only across intervals with
/// no visible changes. Publish both together after the owning snapshot succeeds.
pub(crate) struct SharedQuery {
    root: PathBuf,
    canonical_root: PathBuf,
    config: WatchmanConfig,
    previous_clock: Option<String>,
    previous_cursor: Option<String>,
    clock: String,
    result_clock: watchman::Clock,
    changed_paths: Option<BTreeSet<PathBuf>>,
    cache: DerivedData<Vec<String>>,
    key: Vec<u8>,
    parent_files: Option<String>,
    parent_clock: Option<String>,
    owner_managed: bool,
    parent_snapshotted: std::sync::atomic::AtomicBool,
    complete: std::sync::atomic::AtomicBool,
}

fn shared_cache(
    store: &DerivedDataStore,
    root: &std::path::Path,
) -> Option<(DerivedData<Vec<String>>, Vec<u8>)> {
    let cache = store
        .namespace("submodule-snapshots", "watchman-shared-v3")
        .ok()?;
    let key = jj_lib::content_hash::blake2b_hash(&root.as_os_str().as_encoded_bytes().to_vec());
    Some((cache, key.to_vec()))
}

impl SharedQuery {
    pub(crate) async fn start(parent: &WorkspaceCommandHelper) -> Option<Arc<Self>> {
        let FsmonitorSettings::Watchman(config) =
            FsmonitorSettings::from_settings(parent.settings()).ok()?
        else {
            return None;
        };
        parent.working_copy().downcast_ref::<LocalWorkingCopy>()?;
        let store = DerivedDataStore::new(parent.repo_path().to_owned());
        let root = parent.workspace_root().to_owned();
        let canonical_root = root.canonicalize().ok()?;
        let (cache, key) = shared_cache(&store, &root)?;
        let record: Option<Vec<String>> = cache.get(&key);
        let (previous_clock, parent_files, parent_clock, previous_cursor) = match record.as_deref()
        {
            Some([clock, files, state_clock, cursor]) => (
                Some(clock.clone()),
                Some(files.clone()),
                Some(state_clock.clone()),
                Some(cursor.clone()),
            ),
            // Keep the original reader's cursor intact. It can bound our
            // query on migration, but never proves coverage for this reader.
            None => {
                let legacy = store
                    .namespace::<Vec<String>>("submodule-snapshots", "watchman-shared-v2")
                    .ok()
                    .and_then(|cache| cache.get(&key));
                let cursor = match legacy.as_deref() {
                    Some([clock, _, _]) | Some([_, _, _, clock]) => Some(clock.clone()),
                    _ => None,
                };
                (None, None, None, cursor)
            }
            _ => (None, None, None, None),
        };
        let since = previous_cursor.as_ref().map(|clock| {
            WatchmanClock {
                watchman_clock: Some(ClockValue::StringClock(clock.clone())),
            }
            .into()
        });
        let query_progress = parent
            .settings()
            .progress()
            .stage("Querying Watchman for submodules");
        let result = match watchman::query_changed_files(&root, &config, since).await {
            Ok(result) => result,
            Err(err) => {
                tracing::debug!(
                    ?err,
                    "Shared Watchman query unavailable; using normal snapshot fallback"
                );
                return None;
            }
        };
        drop(query_progress);
        let WatchmanClock {
            watchman_clock: Some(ClockValue::StringClock(clock)),
        } = result.0.clone().into()
        else {
            return None;
        };
        Some(Arc::new(Self {
            root,
            canonical_root,
            config,
            previous_clock,
            previous_cursor,
            clock,
            result_clock: result.0,
            changed_paths: result.1.map(|paths| paths.into_iter().collect()),
            cache,
            key,
            parent_files,
            parent_clock,
            owner_managed: parent.repo().loader().owner_metadata().is_some(),
            parent_snapshotted: std::sync::atomic::AtomicBool::new(false),
            complete: std::sync::atomic::AtomicBool::new(true),
        }))
    }

    pub(super) fn scope_result(
        &self,
        root: &std::path::Path,
        config: &WatchmanConfig,
        covered: bool,
    ) -> Option<(watchman::Clock, Option<Vec<PathBuf>>)> {
        if config != &self.config {
            return None;
        }
        let canonical = root.canonicalize().ok()?;
        let prefix = canonical.strip_prefix(&self.canonical_root).ok()?;
        let paths = if covered {
            self.changed_paths.as_ref().map(|paths| {
                paths
                    .range(prefix.to_owned()..)
                    .take_while(|path| path.starts_with(prefix))
                    .filter_map(|path| {
                        let relative = path.strip_prefix(prefix).ok()?;
                        // Metadata changes must not prevent a leaf snapshot cache hit.
                        if relative.components().next().is_some_and(|component| {
                            [".git", ".kk", ".jj"]
                                .iter()
                                .any(|name| component.as_os_str() == *name)
                        }) {
                            return None;
                        }
                        Some(relative.to_owned())
                    })
                    .collect()
            })
        } else {
            None
        };
        Some((self.result_clock.clone(), paths))
    }

    pub(super) fn previous_clock(&self) -> Option<&str> {
        self.previous_clock.as_deref()
    }

    pub(super) fn is_globally_empty(&self) -> bool {
        self.changed_paths.as_ref().is_some_and(BTreeSet::is_empty)
    }

    pub(super) fn coverage_clock(&self) -> &str {
        // An empty interval extends the proof for every managed module. Keep
        // their shared anchor stable and advance only the next query's cursor.
        if self.owner_managed && self.is_globally_empty() {
            return self.previous_clock.as_deref().unwrap_or(&self.clock);
        }
        &self.clock
    }

    /// A missing proof still requires scanning all files. Across an empty
    /// interval, keep the existing tree clock as a conservative lower bound
    /// so a clean scan need not replace the other reader's file-state token.
    /// Never do this on a fresh Watchman instance or a nonempty delta.
    pub(super) fn rescan_clock(&self, previous: Option<WatchmanClock>) -> watchman::Clock {
        if self.owner_managed
            && self.is_globally_empty()
            && let Some(clock) = previous
            && matches!(clock.watchman_clock, Some(ClockValue::StringClock(_)))
        {
            return clock.into();
        }
        self.result_clock.clone()
    }

    pub(crate) async fn prepare(&self, parent: &WorkspaceCommandHelper) {
        if parent.workspace_root() != self.root {
            return;
        }
        let covered = self.previous_clock.is_some()
            && file_fingerprint(
                parent.workspace(),
                parent.command_helper(),
                None,
                &OnceCell::new(),
            )
            .as_ref()
                == self.parent_files.as_ref();
        if let Some(local) = parent.working_copy().downcast_ref::<LocalWorkingCopy>() {
            let previous_clock = self.parent_clock.as_ref().map(|clock| WatchmanClock {
                watchman_clock: Some(ClockValue::StringClock(clock.clone())),
            });
            let mut result = self
                .scope_result(&self.root, &self.config, covered)
                .unwrap();
            if !covered && self.owner_managed && self.is_globally_empty() {
                result.0 = self.rescan_clock(local.snapshot_coverage_clock().await.ok().flatten());
            }
            local.prepare_shared_watchman_query(previous_clock, self.config.clone(), result);
            if covered
                && file_fingerprint(
                    parent.workspace(),
                    parent.command_helper(),
                    None,
                    &OnceCell::new(),
                )
                .as_ref()
                    != self.parent_files.as_ref()
            {
                local.prepare_shared_watchman_query(
                    None,
                    self.config.clone(),
                    (self.result_clock.clone(), None),
                );
            }
        }
    }

    pub(crate) fn mark_snapshotted(&self, root: &std::path::Path) {
        if root == self.root {
            self.parent_snapshotted
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn mark_incomplete(&self) {
        self.complete
            .store(false, std::sync::atomic::Ordering::Release);
    }

    pub(crate) async fn publish(&self, parent: &WorkspaceCommandHelper) {
        if !self.complete.load(std::sync::atomic::Ordering::Acquire) {
            tracing::debug!("Shared Watchman cursor not cached: incomplete snapshot diagnostics");
            return;
        }
        if !self
            .parent_snapshotted
            .load(std::sync::atomic::Ordering::Acquire)
        {
            tracing::debug!("Shared Watchman cursor not cached: owner did not snapshot");
            return;
        }
        let Some(local) = parent.working_copy().downcast_ref::<LocalWorkingCopy>() else {
            return;
        };
        let configuration = OnceCell::new();
        let Some(files) = file_fingerprint(
            parent.workspace(),
            parent.command_helper(),
            None,
            &configuration,
        ) else {
            return;
        };
        let Some(metadata) = metadata_fingerprint(parent.workspace()).await else {
            tracing::debug!("Shared Watchman cursor not cached: operation state changed");
            return;
        };
        let Some(WatchmanClock {
            watchman_clock: Some(ClockValue::StringClock(state_clock)),
        }) = local.snapshot_coverage_clock().await.ok().flatten()
        else {
            tracing::debug!("Shared Watchman cursor not cached: missing snapshot coverage");
            return;
        };
        if file_fingerprint(
            parent.workspace(),
            parent.command_helper(),
            None,
            &configuration,
        )
        .as_ref()
            != Some(&files)
            || metadata_fingerprint(parent.workspace()).await.as_ref() != Some(&metadata)
        {
            tracing::debug!("Shared Watchman cursor not cached: snapshot sources changed");
            return;
        }
        let clock = self.coverage_clock();
        if Some(clock) == self.previous_clock.as_deref()
            && Some(&self.clock) == self.previous_cursor.as_ref()
            && Some(&files) == self.parent_files.as_ref()
            && Some(&state_clock) == self.parent_clock.as_ref()
        {
            return;
        }
        if let Err(err) = self.cache.put(
            &self.key,
            vec![clock.to_owned(), files, state_clock, self.clock.clone()],
        ) {
            tracing::debug!(?err, "Could not publish shared Watchman cursor");
        }
    }
}

/// Bump the contract when scan semantics change incompatibly. Build IDs,
/// presentation settings and the files that provided a value don't affect
/// the scan. All three readers must use the same settings here.
pub(super) fn snapshot_settings(
    settings: &UserSettings,
    tree: &TreeStateSettings,
) -> Option<Vec<u8>> {
    let mut aliases = Vec::new();
    // As in load_aliases_map, later declarations can override earlier ones
    // even if their parameter names differ. Preserve declaration order.
    for layer in settings.config().layers() {
        if let Some(table) = layer.look_up_table("fileset-aliases").ok()? {
            aliases.extend(
                table
                    .iter()
                    .map(|(name, value)| (name.to_owned(), value.to_string())),
            );
        }
    }
    // TreeStateSettings tolerates an invalid size during checkout. A cached
    // snapshot must never bypass the error for an invalid tracking limit.
    tree.max_new_file_size?;
    let pattern = settings.get_string("snapshot.auto-track").ok()?;
    let merge = settings.merge_options().ok()?;
    Some(
        jj_lib::content_hash::blake2b_hash(&(
            "watchman-snapshot-v3".to_owned(),
            format!("{tree:?}"),
            (pattern, aliases),
            format!("{merge:?}"),
        ))
        .to_vec(),
    )
}

/// Configuration and backend snapshots are immutable for this loaded workspace.
fn configuration_fingerprint(workspace: &Workspace) -> Option<[u8; 64]> {
    let settings = workspace.settings();
    let tree = TreeStateSettings::try_from_user_settings(settings).ok()?;
    let mut inputs = vec![
        snapshot_settings(settings, &tree)?,
        workspace
            .workspace_root()
            .as_os_str()
            .as_encoded_bytes()
            .to_vec(),
    ];
    let backend = jj_lib::git::get_git_backend(workspace.repo_loader().store()).ok()?;
    inputs.push(backend.git_repo().config_snapshot().to_bstring().to_vec());
    Some(jj_lib::content_hash::blake2b_hash(&inputs).into())
}

/// Mutable inputs are still read on both sides of the query.
fn file_fingerprint(
    workspace: &Workspace,
    command: &CommandHelper,
    snapshot_ignores: Option<&jj_lib::gitignore::GitIgnoreFile>,
    configuration: &OnceCell<Option<[u8; 64]>>,
) -> Option<String> {
    fingerprint(workspace, command, snapshot_ignores, configuration, true)
}

fn fingerprint(
    workspace: &Workspace,
    command: &CommandHelper,
    snapshot_ignores: Option<&jj_lib::gitignore::GitIgnoreFile>,
    configuration: &OnceCell<Option<[u8; 64]>>,
    include_file_state: bool,
) -> Option<String> {
    let configuration = configuration
        .get_or_init(|| configuration_fingerprint(workspace))
        .as_ref()?;
    let mut inputs = vec![configuration.to_vec()];
    if workspace.repo_loader().owner_metadata().is_some() {
        let scope = workspace_owner_scope(workspace)?;
        inputs.push(scope.workspace_id().to_vec());
        inputs.push(scope.record("file-collection", b"").ok()??);
        if include_file_state {
            inputs.push(scope.record("file-cache-token", b"").ok()??);
        } else {
            // A new pin updates module-status even when the parent's scan
            // boundaries are identical. Keep checking placement identity,
            // source and loaded status. The module's own proof covers its pin.
            for collection in ["placements", "module-paths"] {
                inputs.push(scope.record_revision(collection).ok()?.to_le_bytes().to_vec());
            }

            let states = SubmoduleStates::load_managed(&scope).ok()?;
            for (path, state) in &states.modules {
                inputs.push(path.as_bytes().to_vec());
                inputs.push(state.url.as_bytes().to_vec());
                inputs.push(vec![u8::from(state.checkout.is_some())]);
            }
        }
    }

    // Includes external ignore contents, not just the path naming that file.
    let ignores = format!(
        "{:?}",
        base_ignores_for_workspace(
            command,
            workspace.workspace_root(),
            workspace.repo_loader().store()
        )
        .ok()?
    );
    if snapshot_ignores.is_some_and(|used| format!("{used:?}") != ignores) {
        return None;
    }
    inputs.push(ignores.into_bytes());
    let metadata = workspace.metadata_dir();
    for name in [
        "repo",
        "working_copy/tree_state",
        "working_copy/tree_state-journal",
        "working_copy/tree_state.cache",
        "working_copy/tree_state.delta",
        "working_copy/tree_state.sparse",
        "working_copy/submodules.toml",
        "working_copy/submodules.db",
        "working_copy/submodules.db-journal",
    ] {
        if !include_file_state && name.starts_with("working_copy/tree_state.") {
            continue;
        }

        let path = metadata.join(name);
        if name == "repo" && path.is_dir() {
            // Owners may store an internal repository directory here; loaded
            // children use a pointer file. Fingerprint the directory identity,
            // without scanning its contents or depending on its mutable mtime.
            let canonical = path.canonicalize().ok()?;
            inputs.push(canonical.as_os_str().as_encoded_bytes().to_vec());
            inputs.push(
                format!(
                    "{:?}",
                    jj_lib::file_util::FileIdentity::from_symlink_path(&canonical).ok()?
                )
                .into_bytes(),
            );
            continue;
        }
        inputs.push(match submodule::observation_file_state(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(_) => return None,
        });
    }
    Some(jj_lib::hex_util::encode_hex(
        &jj_lib::content_hash::blake2b_hash(&inputs),
    ))
}

/// A controlled checkout can replace the owner's file rows without changing
/// its scan boundaries. Never advance either Watchman clock here. The next
/// query must include writes racing with the checkout.
pub(crate) struct CheckoutCoverage {
    cache: DerivedData<Vec<String>>,
    key: Vec<u8>,
    record: [String; 4],
    inputs: String,
}

impl CheckoutCoverage {
    pub(crate) fn capture(
        parent: &WorkspaceCommandHelper,
        checkout: &super::SubmoduleCheckout,
    ) -> Option<Self> {
        // The parent still shares a Watchman query when every child is unloaded.
        if checkout.states.modules.is_empty()
            || !checkout.unload.is_empty()
            || checkout.owner.as_ref().is_some_and(|owner| !owner.moves.is_empty())
        {
            return None;
        }

        let workspace = parent.workspace();
        workspace.repo_loader().owner_metadata()?;
        let FsmonitorSettings::Watchman(_) =
            FsmonitorSettings::from_settings(parent.settings()).ok()?
        else {
            return None;
        };
        let store = DerivedDataStore::new(parent.repo_path().to_owned());
        let (cache, key) = shared_cache(&store, parent.workspace_root())?;
        let record: [String; 4] = cache.get(&key)?.try_into().ok()?;
        let config = OnceCell::new();
        let command = parent.command_helper();
        let inputs = fingerprint(workspace, command, None, &config, false)?;
        let [_, previous_files, _, _] = &record;
        if file_fingerprint(workspace, command, None, &config)? != *previous_files {
            return None;
        }

        Some(Self {
            cache,
            key,
            record,
            inputs,
        })
    }

    pub(crate) async fn publish(mut self, parent: &WorkspaceCommandHelper) -> Option<()> {
        let workspace = parent.workspace();
        let local = parent.working_copy().downcast_ref::<LocalWorkingCopy>()?;
        let command = parent.command_helper();
        let config = OnceCell::new();
        let files = file_fingerprint(workspace, command, None, &config)?;
        let metadata = metadata_fingerprint(workspace).await?;
        let WatchmanClock {
            watchman_clock: Some(ClockValue::StringClock(clock)),
        } = local.checkout_coverage_clock()?
        else {
            return None;
        };
        // As with a normal snapshot, require the published operation and a
        // stable source. The working copy checks its own proof at the next
        // snapshot, including whether every checkout entry preserved it.
        let [_, previous_files, parent_clock, _] = &mut self.record;
        if clock != *parent_clock
            || fingerprint(workspace, command, None, &config, false)? != self.inputs
            || file_fingerprint(workspace, command, None, &config)? != files
            || metadata_fingerprint(workspace).await? != metadata
        {
            return None;
        }

        *previous_files = files;
        self.cache.put(&self.key, self.record.into()).ok()
    }
}

async fn metadata_fingerprint(workspace: &Workspace) -> Option<String> {
    let heads = workspace
        .repo_loader()
        .op_heads_store()
        .get_op_heads()
        .await
        .ok()?;
    if heads.len() != 1 || &heads[0] != workspace.working_copy().operation_id() {
        return None;
    }
    let checkout = if workspace.repo_loader().owner_metadata().is_some() {
        workspace_owner_scope(workspace)?
            .record("checkout", b"")
            .ok()??
    } else {
        submodule::observation_file_state(&workspace.metadata_dir().join("working_copy/checkout"))
            .ok()?
    };
    Some(jj_lib::hex_util::encode_hex(
        &jj_lib::content_hash::blake2b_hash(&(heads[0].to_bytes(), checkout)),
    ))
}

fn workspace_owner_scope(workspace: &Workspace) -> Option<jj_lib::metadata::MetadataScope> {
    use jj_lib::metadata::ROOT;
    let owner = workspace.repo_loader().owner_metadata()?;
    let names = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
        workspace.repo_path().to_owned(),
        owner.scope(ROOT, ROOT),
    );
    let id = names
        .workspace_id(workspace.working_copy().workspace_name())
        .ok()??;
    Some(owner.scope(ROOT, id))
}

#[derive(Clone)]
struct CachedSnapshot {
    files: String,
    metadata: String,
    clock: String,
    coverage: String,
    commit: CommitId,
    change: String,
    tree: String,
}

impl CachedSnapshot {
    fn read(cache: &DerivedData<Vec<String>>, key: &[u8]) -> Option<Self> {
        let record = cache.get(key)?;
        let [files, metadata, clock, coverage, commit, change, tree] = record.as_slice() else {
            return None;
        };
        Some(Self {
            files: files.clone(),
            metadata: metadata.clone(),
            clock: clock.clone(),
            coverage: coverage.clone(),
            commit: CommitId::try_from_hex(commit)?,
            change: change.clone(),
            tree: tree.clone(),
        })
    }

    fn previous_clock(&self) -> WatchmanClock {
        WatchmanClock {
            watchman_clock: Some(ClockValue::StringClock(self.clock.clone())),
        }
    }

    fn publish(&self, cache: &DerivedData<Vec<String>>, key: &[u8]) {
        if let Err(err) = cache.put(
            key,
            vec![
                self.files.clone(),
                self.metadata.clone(),
                self.clock.clone(),
                self.coverage.clone(),
                self.commit.hex(),
                self.change.clone(),
                self.tree.clone(),
            ],
        ) {
            tracing::debug!(?err, "Could not cache submodule snapshot");
        }
    }
}

struct Proof {
    files: String,
    metadata: String,
}

struct Prepared {
    module: Submodule,
    disk: PathBuf,
    expected: CommitId,
    workspace: Workspace,
    config: Option<WatchmanConfig>,
    configuration: OnceCell<Option<[u8; 64]>>,
    key: Vec<u8>,
    record: Option<CachedSnapshot>,
    proof: Option<Proof>,
    query: Option<watchman::ChangesResult>,
    query_prepared: bool,
    repo: Option<Arc<ReadonlyRepo>>,
}

impl Prepared {
    async fn new(
        parent: &WorkspaceCommandHelper,
        ui: &Ui,
        module: Submodule,
        disk: PathBuf,
        expected: CommitId,
        cache: Option<&DerivedData<Vec<String>>>,
    ) -> Result<Self, CommandError> {
        let command = parent.command_helper();
        let (settings, _) = command.settings_for_new_workspace(ui, &disk)?;
        let workspace = command.load_workspace_at(&disk, &settings)?;
        let config = match FsmonitorSettings::from_settings(&settings)? {
            FsmonitorSettings::Watchman(config) => Some(config),
            _ => None,
        };
        let key = if config.is_some() {
            jj_lib::content_hash::blake2b_hash(&disk.as_os_str().as_encoded_bytes().to_vec())
                .to_vec()
        } else {
            Vec::new()
        };
        let record = config
            .as_ref()
            .and(cache)
            .and_then(|cache| CachedSnapshot::read(cache, &key));
        let configuration = OnceCell::new();
        let proof = if config.is_some()
            && workspace
                .working_copy()
                .downcast_ref::<LocalWorkingCopy>()
                .is_some()
            && let Some(record) = &record
            && record.commit.as_bytes().len() == workspace.repo_loader().store().commit_id_length()
            && let Some(files) = file_fingerprint(&workspace, command, None, &configuration)
            && files == record.files
            && let Some(metadata) = metadata_fingerprint(&workspace).await
        {
            Some(Proof { files, metadata })
        } else {
            None
        };
        Ok(Self {
            module,
            disk,
            expected,
            workspace,
            config,
            configuration,
            key,
            record,
            proof,
            query: None,
            query_prepared: false,
            repo: None,
        })
    }

    fn request(&self) -> Option<watchman::ChangesRequest> {
        self.proof.as_ref()?;
        Some(watchman::ChangesRequest {
            root: self.disk.clone(),
            config: self.config.clone()?,
            since: Some(self.record.as_ref()?.previous_clock().into()),
        })
    }

    fn shared_result(
        &self,
        parent: &WorkspaceCommandHelper,
        covered: bool,
    ) -> Option<(watchman::Clock, Option<Vec<PathBuf>>)> {
        let shared = parent.shared_watchman_query.as_ref()?;
        shared.scope_result(&self.disk, self.config.as_ref()?, covered)
    }

    async fn proof_matches(&self, parent: &WorkspaceCommandHelper) -> bool {
        let Some(proof) = &self.proof else {
            return false;
        };
        file_fingerprint(
            &self.workspace,
            parent.command_helper(),
            None,
            &self.configuration,
        )
        .as_ref()
            == Some(&proof.files)
            && metadata_fingerprint(&self.workspace).await.as_ref() == Some(&proof.metadata)
    }

    async fn try_reuse(
        &mut self,
        parent: &WorkspaceCommandHelper,
        cache: Option<&DerivedData<Vec<String>>>,
    ) -> Result<Option<SubmoduleObservation>, CommandError> {
        let Some(Ok(result)) = self.query.take() else {
            return Ok(None);
        };
        if !self.proof_matches(parent).await {
            return Ok(None);
        }
        let record = self
            .record
            .as_ref()
            .expect("query has a cached snapshot")
            .clone();
        if !result.1.as_ref().is_some_and(Vec::is_empty) {
            let local = self
                .workspace
                .working_copy()
                .downcast_ref::<LocalWorkingCopy>()
                .expect("query has a local working copy");
            if self.shared_result(parent, false).is_some() {
                local.prepare_shared_watchman_query(
                    Some(record.previous_clock()),
                    self.config.clone().unwrap(),
                    result,
                );
                if !self.proof_matches(parent).await {
                    local.prepare_shared_watchman_query(
                        None,
                        self.config.clone().unwrap(),
                        self.shared_result(parent, false).unwrap(),
                    );
                }
            } else {
                local.prepare_watchman_query(
                    record.previous_clock(),
                    self.config.clone().unwrap(),
                    result,
                );
            }
            self.query_prepared = true;
            return Ok(None);
        }
        let proof = self.proof.as_ref().unwrap();
        let metadata_changed = proof.metadata != record.metadata;
        let mut actual = record.commit.clone();
        let mut change = record.change.clone();
        if metadata_changed || actual != self.expected {
            let repo = self.workspace.repo_loader().load_at_head(None).await?;
            let current = repo
                .view()
                .get_wc_commit_id(self.workspace.workspace_name())
                .cloned();
            self.repo = Some(repo.clone());
            let Some(current) = current else {
                return Ok(None);
            };
            let commit = repo.store().get_commit_async(&current).await?;
            if repo.op_id() != self.workspace.working_copy().operation_id()
                || commit
                    .tree_ids()
                    .as_resolved()
                    .map(|id| id.hex())
                    .as_deref()
                    != Some(record.tree.as_str())
            {
                return Ok(None);
            }
            actual = current;
            change = commit.change_id().reverse_hex();
        }
        if !self.proof_matches(parent).await {
            return Ok(None);
        }
        if actual != self.expected {
            submodule::retain_commit(
                self.repo
                    .as_ref()
                    .expect("changed pin loaded its operation view")
                    .as_ref(),
                &actual,
            )?;
        }
        let coverage = parent
            .shared_watchman_query
            .as_ref()
            .filter(|_| self.shared_result(parent, false).is_some())
            .map_or_else(|| record.coverage.clone(), |shared| shared.clock.clone());
        if metadata_changed || coverage != record.coverage {
            if let Some(cache) = cache {
                CachedSnapshot {
                    commit: actual.clone(),
                    change: change.clone(),
                    metadata: self.proof.as_ref().unwrap().metadata.clone(),
                    coverage,
                    ..record
                }
                .publish(cache, &self.key);
            }
        }
        if metadata_changed {
            tracing::debug!(
                path = self.module.path.as_internal_file_string(),
                "Reusing submodule file snapshot after metadata update"
            );
        } else {
            tracing::debug!(
                path = self.module.path.as_internal_file_string(),
                "Reusing unchanged submodule snapshot"
            );
        }
        Ok(Some(SubmoduleObservation {
            path: self.module.path.clone(),
            expected: self.expected.clone(),
            actual,
            change_id: change,
        }))
    }

    async fn finish(
        mut self,
        parent: &WorkspaceCommandHelper,
        ui: &Ui,
        cache: Option<&DerivedData<Vec<String>>>,
    ) -> Result<SubmoduleObservation, CommandError> {
        if let Some(observation) = self.try_reuse(parent, cache).await? {
            return Ok(observation);
        }
        if !self.query_prepared
            && let Some(result) = self.shared_result(parent, false)
            && let Some(local) = self
                .workspace
                .working_copy()
                .downcast_ref::<LocalWorkingCopy>()
        {
            local.prepare_shared_watchman_query(None, self.config.clone().unwrap(), result);
        }
        let Self {
            module,
            disk,
            expected,
            workspace,
            config,
            configuration,
            key,
            repo,
            ..
        } = self;
        let command = parent.command_helper();
        let env = command.workspace_environment(ui, &workspace)?;
        let mut child = parent
            .child_workspace_helper_from_workspace(ui, &disk, workspace, env, repo, true)
            .await?;
        let snapshot_ignores = child.maybe_snapshot_with_base_ignores(ui).await?;
        let actual = child.get_wc_commit_id().ok_or_else(|| {
            crate::command_error::user_error("Submodule has no working-copy revision")
        })?;
        let commit = child.repo().store().get_commit_async(actual).await?;
        let change = commit.change_id().reverse_hex();
        if actual != &expected {
            submodule::retain_commit(child.repo().as_ref(), actual)?;
        }
        let coverage = parent
            .shared_watchman_query
            .as_ref()
            .and_then(|shared| {
                shared.scope_result(&disk, config.as_ref()?, false)?;
                Some(shared.clock.clone())
            })
            .unwrap_or_default();
        if let (Some(cache), Some(_), Some(local), Some(tree)) = (
            cache,
            config,
            child.working_copy().downcast_ref::<LocalWorkingCopy>(),
            commit.tree_ids().as_resolved(),
        ) && child.working_copy().operation_id() == child.repo().op_id()
            && SubmoduleStates::load(&disk).is_ok_and(|states| states.modules.is_empty())
            && snapshot_ignores.is_some()
            && let Some(files) = file_fingerprint(
                child.workspace(),
                command,
                snapshot_ignores.as_deref(),
                &configuration,
            )
            && let Some(metadata) = metadata_fingerprint(child.workspace()).await
            && let Some(WatchmanClock {
                watchman_clock: Some(ClockValue::StringClock(clock)),
            }) = local.snapshot_coverage_clock().await.ok().flatten()
            && file_fingerprint(
                child.workspace(),
                command,
                snapshot_ignores.as_deref(),
                &configuration,
            )
            .as_ref()
                == Some(&files)
            && metadata_fingerprint(child.workspace()).await.as_ref() == Some(&metadata)
        {
            CachedSnapshot {
                files,
                metadata,
                clock,
                coverage,
                commit: actual.clone(),
                change: change.clone(),
                tree: tree.hex(),
            }
            .publish(cache, &key);
        }
        Ok(SubmoduleObservation {
            path: module.path,
            expected,
            actual: actual.clone(),
            change_id: change,
        })
    }
}

/// Bound live repository handles while amortizing Watchman connection setup.
pub(super) async fn observe_all(
    parent: &WorkspaceCommandHelper,
    ui: &Ui,
    candidates: Vec<(Submodule, PathBuf, CommitId)>,
) -> Result<Vec<SubmoduleObservation>, CommandError> {
    let cache = cache(parent).ok();
    let mut candidates = candidates.into_iter();
    let mut observations = Vec::new();
    loop {
        let mut prepared = Vec::new();
        for _ in 0..8 {
            let Some((module, disk, expected)) = candidates.next() else {
                break;
            };
            prepared.push(Prepared::new(parent, ui, module, disk, expected, cache.as_ref()).await?);
        }
        if prepared.is_empty() {
            break;
        }
        let mut independent = Vec::new();
        for (index, child) in prepared.iter_mut().enumerate() {
            let covered = child.proof.is_some()
                && parent.shared_watchman_query.as_ref().is_some_and(|shared| {
                    shared.previous_clock.as_ref().is_some_and(|clock| {
                        child
                            .record
                            .as_ref()
                            .is_some_and(|record| &record.coverage == clock)
                    })
                });
            if let Some(result) = child.shared_result(parent, covered) {
                child.query = Some(Ok(result));
            } else if let Some(request) = child.request() {
                independent.push((index, request));
            }
        }
        let (indices, requests): (Vec<_>, Vec<_>) = independent.into_iter().unzip();
        let query_progress = parent
            .settings()
            .progress()
            .stage("Querying Watchman for submodules");
        for (index, result) in indices
            .into_iter()
            .zip(watchman::query_changed_files_many(requests).await)
        {
            prepared[index].query = Some(result);
        }
        drop(query_progress);
        for child in prepared {
            observations.push(child.finish(parent, ui, cache.as_ref()).await?);
        }
    }
    Ok(observations)
}

/// A different target pin still needs checkout, but not another file snapshot.
pub(super) async fn snapshot_before_checkout(
    parent: &WorkspaceCommandHelper,
    ui: &Ui,
    path: &jj_lib::repo_path::RepoPathBuf,
    child: &mut WorkspaceCommandHelper,
) -> Result<(), CommandError> {
    if parent.snapshotted_submodule(path).is_none() {
        return child.maybe_snapshot(ui).await;
    }
    let configuration = OnceCell::new();
    let workspace = child.workspace();
    let key = jj_lib::content_hash::blake2b_hash(
        &workspace
            .workspace_root()
            .as_os_str()
            .as_encoded_bytes()
            .to_vec(),
    );
    let cache = cache(parent).ok();
    let config = FsmonitorSettings::from_settings(child.settings())?;
    if let (Some(cache), FsmonitorSettings::Watchman(config), Some(local)) = (
        cache,
        config,
        child.working_copy().downcast_ref::<LocalWorkingCopy>(),
    ) && let Some(record) = CachedSnapshot::read(&cache, &key)
        && let Some(files) =
            file_fingerprint(workspace, parent.command_helper(), None, &configuration)
        && files == record.files
        && let Some(metadata) = metadata_fingerprint(workspace).await
    {
        let query_progress = parent
            .settings()
            .progress()
            .stage("Querying Watchman for submodules");
        let query = watchman::query_changed_files(
            workspace.workspace_root(),
            &config,
            Some(record.previous_clock().into()),
        )
        .await;
        drop(query_progress);
        if let Ok(result) = query
            && file_fingerprint(workspace, parent.command_helper(), None, &configuration).as_ref()
                == Some(&files)
            && metadata_fingerprint(workspace).await.as_ref() == Some(&metadata)
        {
            if result.1.as_ref().is_some_and(Vec::is_empty)
                && child.repo().op_id() == child.working_copy().operation_id()
                && let Some(id) = child.get_wc_commit_id()
                && child
                    .repo()
                    .store()
                    .get_commit_async(id)
                    .await?
                    .tree_ids()
                    .as_resolved()
                    .map(|id| id.hex())
                    .as_deref()
                    == Some(record.tree.as_str())
            {
                tracing::debug!(
                    path = path.as_internal_file_string(),
                    "Reusing saved submodule snapshot before checkout"
                );
                return Ok(());
            }
            local.prepare_watchman_query(record.previous_clock(), config, result);
        }
    }
    child.maybe_snapshot(ui).await
}
