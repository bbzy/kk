// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Snapshots managed modules without constructing independent KK repositories.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use futures::future::LocalBoxFuture;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::config::ConfigGetResultExt as _;
use jj_lib::fsmonitor::FsmonitorSettings;
use jj_lib::local_working_copy::TreeStateSettings;
use jj_lib::matchers::Matcher;
use jj_lib::matchers::NothingMatcher;
use jj_lib::metadata::Identity;
use jj_lib::metadata::ROOT;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::settings::UserSettings;
use jj_lib::submodule;
use jj_lib::submodule::ModulesFile;
use jj_lib::submodule::Submodule;
use jj_lib::submodule::SubmoduleStates;
use jj_lib::submodule::managed::ManagedModules;
use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;
use jj_lib::working_copy::SnapshotOptions;
use jj_lib::working_copy::SnapshotStats;
use jj_lib::working_copy::UntrackedReason;

use super::SubmoduleObservation;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::base_ignores_for_workspace_with_home;
use crate::cli_util::print_snapshot_stats;
use crate::command_error::CommandError;
use crate::command_error::internal_error;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::ui::Ui;

struct Observer<'a> {
    syncing: bool,
    settings: &'a UserSettings,
    home: Option<PathBuf>,
    registry: &'a ManagedModules,
    owner_change: ChangeId,
    tree_settings: TreeStateSettings,
    tracking_matcher: Box<dyn Matcher>,
    max_new_file_size: u64,
    cache: PathBuf,
    #[cfg(feature = "watchman")]
    query: Option<std::sync::Arc<super::snapshot::SharedQuery>>,
    #[cfg(feature = "watchman")]
    settings_fingerprint: Option<Vec<u8>>,
    #[cfg(feature = "watchman")]
    native_context: Option<jj_lib::submodule::managed_inputs::Context>,
    #[cfg(feature = "watchman")]
    preloaded_records: std::sync::Mutex<jj_lib::metadata::MetadataProjections>,
}

struct ModuleTask {
    declaration: Submodule,
    disk: PathBuf,
    expected: CommitId,
    id: Identity,
}

struct ModuleSnapshot {
    id: CommitId,
    change: ChangeId,
}

enum SnapshotMessage {
    Report(PathBuf, SnapshotStats),
    Finished(Result<ModuleSnapshot, CommandError>),
}

type Report<'a> = dyn Fn(PathBuf, SnapshotStats) -> Result<(), CommandError> + 'a;

#[cfg(feature = "watchman")]
#[derive(serde::Deserialize, serde::Serialize)]
struct SnapshotProof {
    coverage: String,
    clock: String,
    files: String,
    #[serde(default)]
    reusable_leaf: bool,
    #[serde(default)]
    reusable_subtree: bool,
    #[serde(default)]
    native: Option<NativeSnapshot>,
}

// Both readers must lose their proofs together on checkout, unload or
// recovery. Keep one metadata record and leave the legacy fields at the
// top level for older readers, which ignore the new field. They still
// validate their own settings, coverage, checkout and file-state token.
#[cfg(feature = "watchman")]
impl SnapshotProof {
    fn read(bytes: &[u8]) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Record {
            watchman_v3: SnapshotProof,
        }
        Some(serde_json::from_slice::<Record>(bytes).ok()?.watchman_v3)
    }

    fn encode(&self, previous: Option<&[u8]>) -> serde_json::Result<Vec<u8>> {
        #[derive(serde::Serialize)]
        struct Record<'a> {
            #[serde(flatten)]
            legacy: Option<SnapshotProof>,
            watchman_v3: &'a SnapshotProof,
        }
        let legacy = previous
            .and_then(|bytes| serde_json::from_slice::<Self>(bytes).ok())
            .filter(|old| old.clock == self.clock);
        serde_json::to_vec(&Record {
            legacy,
            watchman_v3: self,
        })
    }
}

#[cfg(feature = "watchman")]
#[derive(serde::Deserialize, serde::Serialize)]
struct NativeSnapshot {
    state: String,
    change: Vec<u8>,
    inputs: jj_lib::submodule::managed_inputs::Inputs,
    #[serde(default)]
    structure: Option<String>,
    #[serde(default)]
    children: Vec<NativeChild>,
}

#[cfg(feature = "watchman")]
fn scan_settings(parent: &WorkspaceCommandHelper, tree: &TreeStateSettings) -> Option<Vec<u8>> {
    let settings = super::snapshot::snapshot_settings(parent.settings(), tree)?;
    let syncing = parent.command_helper().is_bundle_sync();
    Some(jj_lib::content_hash::blake2b_hash(&(settings, syncing)).to_vec())
}

#[cfg(feature = "watchman")]
struct FileInputs(Vec<Vec<u8>>);

#[cfg(feature = "watchman")]
impl FileInputs {
    fn read(
        settings: Vec<u8>,
        home: Option<&Path>,
        disk: &Path,
        store: &jj_lib::store::Store,
        scope: &jj_lib::metadata::MetadataScope,
        used_ignores: Option<&jj_lib::gitignore::GitIgnoreFile>,
    ) -> Option<Self> {
        let backend = jj_lib::git::get_git_backend(store).ok()?;
        let ignores = base_ignores_for_workspace_with_home(home, disk, store).ok()?;
        let ignores = format!("{ignores:?}");
        if used_ignores.is_some_and(|used| format!("{used:?}") != ignores) {
            return None;
        }

        Some(Self(vec![
            settings,
            disk.as_os_str().as_encoded_bytes().to_vec(),
            backend.git_repo().config_snapshot().to_bstring().to_vec(),
            ignores.into_bytes(),
            scope.record("file-collection", b"").ok()??,
        ]))
    }

    fn fingerprint(&mut self, scope: &jj_lib::metadata::MetadataScope) -> Option<String> {
        let len = self.0.len();
        self.0.extend([
            scope.record("file-cache-token", b"").ok()??,
            scope.record("module-checkout", b"").ok()??,
        ]);
        let hash = jj_lib::content_hash::blake2b_hash(&self.0);
        self.0.truncate(len);
        Some(jj_lib::hex_util::encode_hex(&hash))
    }
}

/// Keep the original scan inputs in memory only. Preparation still discards
/// both persisted proofs, so recovery after any interruption must rescan.
#[cfg(feature = "watchman")]
#[derive(Default)]
pub(super) struct CheckoutCoverage {
    settings: std::sync::OnceLock<Option<Vec<u8>>>,
    modules: Vec<ModuleCoverage>,
}

#[cfg(feature = "watchman")]
struct ModuleCoverage {
    scope: jj_lib::metadata::MetadataScope,
    inputs: FileInputs,
    proof: SnapshotProof,
}

#[cfg(feature = "watchman")]
impl CheckoutCoverage {
    pub(super) fn capture(
        &mut self,
        parent: &WorkspaceCommandHelper,
        scope: jj_lib::metadata::MetadataScope,
        disk: &Path,
        store: &jj_lib::store::Store,
    ) {
        let settings = self.settings.get_or_init(|| {
            let tree = TreeStateSettings::try_from_user_settings(parent.settings()).ok()?;
            if !matches!(
                tree.fsmonitor_settings,
                jj_lib::fsmonitor::FsmonitorSettings::Watchman(_)
            ) {
                return None;
            }

            scan_settings(parent, &tree)
        });
        if let Some(settings) = settings {
            let home = parent.command_helper().config_env().home_dir();
            self.modules
                .extend(ModuleCoverage::capture(settings, home, scope, disk, store));
        }
    }

    pub(super) fn publish(self, update: &jj_lib::submodule::managed_update::ManagedModuleUpdate) {
        for module in self.modules {
            if update.preserved_snapshot_coverage(module.scope.module_id()) {
                // A missing proof simply forces a full scan on the next command.
                let _ = module.publish();
            }
        }
    }
}

#[cfg(feature = "watchman")]
impl ModuleCoverage {
    fn capture(
        settings: &[u8],
        home: Option<&Path>,
        scope: jj_lib::metadata::MetadataScope,
        disk: &Path,
        store: &jj_lib::store::Store,
    ) -> Option<Self> {
        let mut proof = SnapshotProof::read(&scope.record("snapshot-proof", b"").ok()??)?;
        if !proof.reusable_subtree {
            return None;
        }

        let mut inputs = FileInputs::read(settings.to_vec(), home, disk, store, &scope, None)?;
        if inputs.fingerprint(&scope)? != proof.files {
            return None;
        }

        proof.native = None;
        proof.reusable_leaf = false;
        proof.reusable_subtree = false;
        Some(Self {
            scope,
            inputs,
            proof,
        })
    }

    fn publish(mut self) -> Option<()> {
        // Carry only the starting clock. The next snapshot checks it against
        // the shared query and the saved tree before using any changed paths.
        self.proof.files = self.inputs.fingerprint(&self.scope)?;
        let encoded = self.proof.encode(None).ok()?;
        self.scope
            .set_record("snapshot-proof", b"", Some(encoded))
            .ok()
    }
}

#[cfg(feature = "watchman")]
#[derive(serde::Deserialize, serde::Serialize)]
struct NativeChild {
    id: Identity,
    disk: PathBuf,
    commit: Vec<u8>,
}

#[cfg(feature = "watchman")]
const NATIVE_POINTS: [(&str, &[u8]); 4] = [
    ("snapshot-proof", b""),
    ("file-collection", b""),
    ("file-cache-token", b""),
    ("module-checkout", b""),
];

#[cfg(feature = "watchman")]
const NATIVE_COLLECTIONS: [&str; 3] = ["module-status", "placements", "module-paths"];

pub(super) async fn observe_all(
    parent: &WorkspaceCommandHelper,
    ui: &Ui,
    registry: &ManagedModules,
    candidates: Vec<(Submodule, PathBuf, CommitId)>,
) -> Result<Vec<SubmoduleObservation>, CommandError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let current = parent
        .repo()
        .store()
        .get_commit_async(
            parent
                .get_wc_commit_id()
                .ok_or_else(|| user_error("No owner working-copy revision"))?,
        )
        .await?;
    let syncing = parent.command_helper().is_bundle_sync();
    let tree_settings = TreeStateSettings::try_from_user_settings(parent.settings())?;
    #[cfg(feature = "watchman")]
    let settings_fingerprint = parent
        .shared_watchman_query
        .as_ref()
        .and_then(|_| scan_settings(parent, &tree_settings));
    let observer = Observer {
        syncing,
        settings: parent.settings(),
        home: parent
            .command_helper()
            .config_env()
            .home_dir()
            .map(Path::to_owned),
        registry,
        owner_change: current.change_id().clone(),
        tree_settings,
        tracking_matcher: parent.env().auto_tracking_matcher(ui)?,
        max_new_file_size: parent.env().max_new_file_size()?,
        cache: parent.workspace().metadata_dir().join("managed-cache"),
        #[cfg(feature = "watchman")]
        query: parent.shared_watchman_query.clone(),
        #[cfg(feature = "watchman")]
        native_context: parent.shared_watchman_query.as_ref().and_then(|_| {
            jj_lib::submodule::managed_inputs::Context::new(
                parent.repo().store(),
                parent.command_helper().config_env().home_dir(),
            )
        }),
        #[cfg(feature = "watchman")]
        preloaded_records: Default::default(),
        #[cfg(feature = "watchman")]
        settings_fingerprint,
    };
    let placements: BTreeMap<_, _> = registry.placements(ROOT)?.into_iter().collect();
    let tasks = candidates
        .into_iter()
        .map(|(declaration, disk, expected)| {
            let id = *placements
                .get(&declaration.path)
                .ok_or_else(|| user_error("Managed module placement changed"))?;
            Ok(ModuleTask {
                declaration,
                disk,
                expected,
                id,
            })
        })
        .collect::<Result<Vec<_>, CommandError>>()?;
    let cpus = std::thread::available_parallelism().map_or(1, |count| count.get());
    // Without a monitor each worker opens a store and waits for the shared
    // Rayon pool to scan its files. Overlap more of those waits on large hosts,
    // but bound the number of open stores and concurrent diagnostics.
    let limit = if observer.tree_settings.fsmonitor_settings == FsmonitorSettings::None {
        (cpus / 4).clamp(4, 8)
    } else {
        4
    };
    let available = cpus.saturating_sub(1).clamp(1, limit).min(tasks.len());
    let seeded = parent
        .settings()
        .get::<u64>("debug.randomness-seed")
        .optional()?
        .is_some();
    let workers = if available > 1
        && !seeded
        && tasks
            .iter()
            .map(|task| task.id)
            .collect::<HashSet<_>>()
            .len()
            == tasks.len()
        && roots_are_disjoint(tasks.iter().map(|task| task.disk.as_path()))
    {
        available
    } else {
        1
    };
    let report = |disk, stats: SnapshotStats| -> Result<(), CommandError> {
        print_snapshot_stats(
            ui,
            &stats,
            &jj_lib::ui_path::RepoPathUiConverter::Fs {
                cwd: parent.command_helper().cwd().to_owned(),
                base: disk,
            },
        )?;
        Ok(())
    };
    let progress = ui.progress().start(
        "Snapshotting submodules",
        "submodules",
        Some(tasks.len() as u64),
    );
    let results = if workers == 1 {
        let mut results = Vec::with_capacity(tasks.len());
        for task in &tasks {
            results.push(
                observer
                    .snapshot_module(task.id, task.disk.clone(), &report)
                    .await?,
            );
            progress.advance(1);
        }
        results
    } else {
        observer.snapshot_batch(&tasks, workers, &report, &progress)?
    };
    let mut observations = Vec::with_capacity(tasks.len());
    for (task, actual) in tasks.iter().zip(results) {
        observations.push(SubmoduleObservation {
            path: task.declaration.path.clone(),
            expected: task.expected.clone(),
            actual: actual.id,
            change_id: actual.change.reverse_hex(),
        });
    }
    Ok(observations)
}

fn roots_are_disjoint<'a>(paths: impl Iterator<Item = &'a Path>) -> bool {
    let mut roots = HashSet::new();
    let mut parents = HashSet::new();
    for path in paths {
        let Ok(identity) = jj_lib::file_util::FileIdentity::from_symlink_path(path)
            .and_then(|identity| identity.persistent_id())
        else {
            return false;
        };
        if !roots.insert(identity) {
            return false;
        }
        parents.extend(path.ancestors().skip(1).map(Path::to_owned));
    }
    for path in parents {
        let Ok(identity) = jj_lib::file_util::FileIdentity::from_symlink_path(path)
            .and_then(|identity| identity.persistent_id())
        else {
            return false;
        };
        if roots.contains(&identity) {
            return false;
        }
    }
    true
}

impl Observer<'_> {
    fn snapshot_batch(
        &self,
        tasks: &[ModuleTask],
        workers: usize,
        emit: &Report<'_>,
        progress: &jj_lib::progress::Task,
    ) -> Result<Vec<ModuleSnapshot>, CommandError> {
        #[cfg(feature = "watchman")]
        {
            *self.preloaded_records.lock().unwrap() = self.preload_native_records(tasks);
        }

        // Snapshot uses blocking Rayon scopes internally. Each worker may
        // queue one message so a slow sibling doesn't stall every worker.
        // Keep diagnostics bounded and consume them in declaration order.
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|threads| {
            let mut handles = Vec::with_capacity(workers);
            let mut receivers = Vec::with_capacity(workers);
            for index in 0..workers {
                let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                receivers.push(receiver);
                let cancelled = &cancelled;
                handles.push(threads.spawn(move || {
                    for task in tasks.iter().skip(index).step_by(workers) {
                        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        let report = |disk, stats| {
                            sender
                                .send(SnapshotMessage::Report(disk, stats))
                                .map_err(|_| {
                                    internal_error("Module diagnostic receiver disconnected")
                                })
                        };
                        let result = pollster::block_on(self.snapshot_module(
                            task.id,
                            task.disk.clone(),
                            &report,
                        ));
                        progress.advance(1);
                        let failed = result.is_err();
                        if sender.send(SnapshotMessage::Finished(result)).is_err() || failed {
                            break;
                        }
                    }
                }));
            }

            let mut error = None;
            let mut results = Vec::with_capacity(tasks.len());
            for receiver in receivers.iter().cycle().take(tasks.len()) {
                loop {
                    match receiver.recv() {
                        Ok(SnapshotMessage::Report(disk, stats)) => {
                            if error.is_none() {
                                error = emit(disk, stats).err();
                            }
                        }
                        Ok(SnapshotMessage::Finished(result)) => {
                            match result {
                                Ok(result) => results.push(result),
                                Err(err) if error.is_none() => error = Some(err),
                                Err(_) => {}
                            }
                            break;
                        }
                        Err(_) => {
                            if error.is_none() {
                                error = Some(internal_error("Module snapshot worker disconnected"));
                            }
                            break;
                        }
                    }
                    if error.is_some() {
                        cancelled.store(true, std::sync::atomic::Ordering::Release);
                    }
                }
                if error.is_some() {
                    cancelled.store(true, std::sync::atomic::Ordering::Release);
                }
            }

            // Drain every report stream even after errors, so no worker remains
            // blocked while the scoped threads are joined.
            for handle in handles {
                handle
                    .join()
                    .unwrap_or_else(|error| std::panic::resume_unwind(error));
            }
            match error {
                Some(error) => Err(error),
                None => Ok(results),
            }
        })
    }

    fn snapshot_module<'a>(
        &'a self,
        id: Identity,
        disk: PathBuf,
        report: &'a Report<'a>,
    ) -> LocalBoxFuture<'a, Result<ModuleSnapshot, CommandError>> {
        Box::pin(async move {
            let scope = self.registry.scope(id);
            #[cfg(feature = "watchman")]
            if let Some(snapshot) = self.reuse_native_snapshot(id, &disk, &scope)? {
                return Ok(snapshot);
            }
            let mut states = SubmoduleStates::load_managed(&scope)?;
            let placements: BTreeMap<_, _> = self.registry.placements(id)?.into_iter().collect();
            #[cfg(feature = "watchman")]
            let native_before = self.native_context.as_ref().and_then(|_| {
                jj_lib::submodule::managed_inputs::Prepared::new(
                    self.registry.git_store_path(id).ok()?,
                )
            });
            let store = self.registry.load_store(id, self.settings).map_err(|err| {
                user_error_with_message(format!("Failed to open module {}", disk.display()), err)
            })?;
            let current_id = ManagedModuleWorkingCopy::loaded_commit(&scope)
                .map_err(|err| {
                    user_error_with_message("Failed to read managed module checkout", err)
                })?
                .ok_or_else(|| user_error("Managed module was unloaded during snapshot"))?;
            let current = store.get_commit_async(&current_id).await?;
            let mut updates = Vec::new();
            #[cfg(feature = "watchman")]
            let mut snapshot_children = Vec::new();
            if !states.modules.is_empty() {
                let modules = if self.syncing {
                    ModulesFile::discover_in(&disk)?
                } else {
                    ModulesFile::load(&disk)?.modules()?
                };
                for declaration in modules {
                    let Some(state) = states
                        .modules
                        .get(declaration.path.as_internal_file_string())
                    else {
                        continue;
                    };
                    if state.checkout.is_none() {
                        continue;
                    }
                    let Some(child_id) = placements.get(&declaration.path) else {
                        continue;
                    };
                    let source =
                        match submodule::resolve_url_for_store(&disk, &store, &declaration.url) {
                            Ok(source) => source,
                            Err(_) if self.syncing => continue,
                            Err(err) => return Err(err.into()),
                        };
                    let Some(child) = self.registry.find(id, &declaration.name, &source)? else {
                        continue;
                    };
                    if child.id != *child_id {
                        continue;
                    }
                    let child_scope = self.registry.scope(*child_id);
                    if ManagedModuleWorkingCopy::loaded_commit(&child_scope)
                        .map_err(|err| {
                            user_error_with_message("Failed to read nested module checkout", err)
                        })?
                        .is_none()
                    {
                        continue;
                    }
                    let child_disk = submodule::child_path(&disk, &declaration.path)?;
                    if !child_disk.is_dir() {
                        continue;
                    }
                    let value = current.tree().path_value(&declaration.path).await?;
                    let Some(TreeValue::GitSubmodule(expected)) = value.as_normal() else {
                        continue;
                    };
                    let actual = self
                        .snapshot_module(*child_id, child_disk.clone(), report)
                        .await?;
                    #[cfg(feature = "watchman")]
                    snapshot_children.push(NativeChild {
                        id: *child_id,
                        disk: child_disk,
                        commit: actual.id.to_bytes(),
                    });
                    if let Some(mut state) = states
                        .modules
                        .get_mut(declaration.path.as_internal_file_string())
                    {
                        state.observed_change = Some(actual.change.reverse_hex());
                        if &actual.id != expected {
                            state.recorded = Some(actual.id.hex());
                        }
                    }
                    if &actual.id != expected {
                        updates.push((declaration.path, actual.id));
                    }
                }
            }
            #[cfg(feature = "watchman")]
            let native_before = native_before.and_then(|before| {
                let backend = jj_lib::git::get_git_backend(&store).ok()?;
                before.with_ignore(crate::cli_util::git_excludes_file_path(
                    self.home.as_deref(),
                    &disk,
                    &backend.git_repo().config_snapshot(),
                ))
            });
            #[cfg(feature = "watchman")]
            let fingerprint = self.file_fingerprint(&disk, &store, &scope, None);
            #[cfg(feature = "watchman")]
            let mut shared_result = None;
            #[cfg(feature = "watchman")]
            if let (Some(query), jj_lib::fsmonitor::FsmonitorSettings::Watchman(config)) =
                (&self.query, &self.tree_settings.fsmonitor_settings)
            {
                use jj_local_working_copy::protos::local_working_copy::WatchmanClock;
                use jj_local_working_copy::protos::local_working_copy::watchman_clock::WatchmanClock as Clock;
                let saved = scope.record("snapshot-proof", b"").ok().flatten();
                let proof = saved.as_deref().and_then(SnapshotProof::read);
                let covered = proof.as_ref().is_some_and(|proof| {
                    Some(proof.coverage.as_str()) == query.previous_clock()
                        && fingerprint.as_ref() == Some(&proof.files)
                });
                if let Some(result) = query.scope_result(&disk, config, covered) {
                    if covered
                        && states.modules.is_empty()
                        && placements.is_empty()
                        && proof.as_ref().is_some_and(|proof| proof.reusable_leaf)
                        && result.1.as_ref().is_some_and(Vec::is_empty)
                    {
                        ManagedModuleWorkingCopy::check_directory(&disk)?;
                        let mut proof = proof.expect("covered leaf proof");
                        let ignores = base_ignores_for_workspace_with_home(
                            self.home.as_deref(),
                            &disk,
                            &store,
                        )?;
                        proof.native = native_before.and_then(|before| {
                            self.native_snapshot(
                                before,
                                &disk,
                                &scope,
                                &current,
                                &ignores,
                                &proof.files,
                            )
                        });
                        proof.coverage = query.coverage_clock().to_owned();
                        let encoded = proof.encode(saved.as_deref()).map_err(|err| {
                            user_error_with_message("Failed to encode module snapshot proof", err)
                        })?;
                        if saved.as_ref() != Some(&encoded) {
                            scope
                                .set_record("snapshot-proof", b"", Some(encoded))
                                .map_err(|err| {
                                    user_error_with_message(
                                        "Failed to advance module snapshot proof",
                                        err,
                                    )
                                })?;
                        }
                        return Ok(ModuleSnapshot {
                            id: current.id().clone(),
                            change: current.change_id().clone(),
                        });
                    }
                    let previous = proof.filter(|_| covered).map(|proof| WatchmanClock {
                        watchman_clock: Some(Clock::StringClock(proof.clock)),
                    });
                    shared_result = Some((query, previous, config.clone(), result));
                }
            }
            let cache = self.cache.join(jj_lib::hex_util::encode_hex(&id));
            std::fs::create_dir_all(&cache)?;
            let mut module = ManagedModuleWorkingCopy::load(
                store.clone(),
                disk.clone(),
                cache,
                &self.tree_settings,
                scope.clone(),
            )
            .map_err(|err| {
                user_error_with_message("Failed to load managed module file state", err)
            })?;
            #[cfg(feature = "watchman")]
            if let Some((query, previous, config, mut result)) = shared_result {
                if previous.is_none() {
                    result.0 = query.rescan_clock(module.snapshot_coverage_clock());
                }
                module.prepare_shared_watchman_query(previous, config, result);
            }
            let options = SnapshotOptions {
                cancelled: None,
                submodule_updates: &updates,
                base_ignores: base_ignores_for_workspace_with_home(
                    self.home.as_deref(),
                    &disk,
                    &store,
                )?,
                progress: None,
                start_tracking_matcher: self.tracking_matcher.as_ref(),
                force_tracking_matcher: &NothingMatcher,
                max_new_file_size: self.max_new_file_size,
            };
            let (commit, mut stats) = module
                .snapshot(&self.owner_change, self.settings, &options)
                .await
                .map_err(|err| {
                    user_error_with_message(
                        format!("Failed to snapshot module {}", disk.display()),
                        err,
                    )
                })?;
            #[cfg(feature = "watchman")]
            let reusable_subtree =
                stats.untracked_paths.is_empty() && stats.invalid_utf8_paths.is_empty();
            #[cfg(feature = "watchman")]
            if !reusable_subtree && let Some(query) = &self.query {
                query.mark_incomplete();
            }
            #[cfg(feature = "watchman")]
            let reusable_leaf = states.modules.is_empty()
                && placements.is_empty()
                && stats.untracked_paths.is_empty()
                && stats.invalid_utf8_paths.is_empty();
            stats
                .untracked_paths
                .retain(|_, reason| !matches!(reason, UntrackedReason::FileNotAutoTracked));
            if !stats.untracked_paths.is_empty() || !stats.invalid_utf8_paths.is_empty() {
                report(disk.clone(), stats)?;
            }
            states.save_managed(&scope)?;
            #[cfg(feature = "watchman")]
            {
                use jj_local_working_copy::protos::local_working_copy::watchman_clock::WatchmanClock as Clock;
                let proof = self.query.as_ref().and_then(|query| {
                    let Clock::StringClock(clock) =
                        module.snapshot_coverage_clock()?.watchman_clock?
                    else {
                        return None;
                    };
                    let files =
                        self.file_fingerprint(&disk, &store, &scope, Some(&options.base_ignores))?;
                    let native = if reusable_subtree {
                        native_before.and_then(|before| {
                            self.native_snapshot(
                                before,
                                &disk,
                                &scope,
                                &commit,
                                &options.base_ignores,
                                &files,
                            )
                        })
                    } else {
                        None
                    };
                    let native = native.map(|native| NativeSnapshot {
                        children: snapshot_children,
                        ..native
                    });
                    Some(SnapshotProof {
                        coverage: query.coverage_clock().to_owned(),
                        clock,
                        files,
                        reusable_leaf,
                        reusable_subtree,
                        native,
                    })
                });
                let previous = scope.record("snapshot-proof", b"").map_err(|err| {
                    user_error_with_message("Failed to read module snapshot proof", err)
                })?;
                let encoded = proof
                    .map(|proof| proof.encode(previous.as_deref()))
                    .transpose()
                    .map_err(|err| {
                        user_error_with_message("Failed to encode module snapshot proof", err)
                    })?;
                if previous != encoded {
                    scope
                        .set_record("snapshot-proof", b"", encoded)
                        .map_err(|err| {
                            user_error_with_message("Failed to prepare module snapshot proof", err)
                        })?;
                }
            }
            Ok(ModuleSnapshot {
                id: commit.id().clone(),
                change: commit.change_id().clone(),
            })
        })
    }

    #[cfg(feature = "watchman")]
    fn native_snapshot(
        &self,
        before: jj_lib::submodule::managed_inputs::Prepared,
        disk: &Path,
        scope: &jj_lib::metadata::MetadataScope,
        commit: &jj_lib::commit::Commit,
        ignores: &jj_lib::gitignore::GitIgnoreFile,
        files: &str,
    ) -> Option<NativeSnapshot> {
        let context = self.native_context.as_ref()?;
        if self
            .file_fingerprint(disk, commit.store(), scope, Some(ignores))?
            .as_str()
            != files
        {
            return None;
        }
        Some(NativeSnapshot {
            state: self.state_fingerprint(disk, scope)?,
            change: commit.change_id().as_bytes().to_vec(),
            inputs: before.finish(context, commit.store(), ignores)?,
            structure: self.structure_fingerprint(scope)?,
            children: Vec::new(),
        })
    }

    #[cfg(feature = "watchman")]
    fn preload_native_records(
        &self,
        tasks: &[ModuleTask],
    ) -> jj_lib::metadata::MetadataProjections {
        let (Some(query), Some(_), jj_lib::fsmonitor::FsmonitorSettings::Watchman(config)) = (
            &self.query,
            &self.native_context,
            &self.tree_settings.fsmonitor_settings,
        ) else {
            return Default::default();
        };
        if query.previous_clock().is_none() {
            return Default::default();
        }
        let modules = tasks
            .iter()
            .filter(|task| {
                query.is_globally_empty()
                    || query
                        .scope_result(&task.disk, config, true)
                        .is_some_and(|(_, paths)| paths.is_some_and(|paths| paths.is_empty()))
            })
            .map(|task| task.id)
            .collect::<Vec<_>>();
        if modules.is_empty() {
            return Default::default();
        }

        let mut records = self
            .registry
            .project_records(&modules, &NATIVE_POINTS, &NATIVE_COLLECTIONS)
            .unwrap_or_default();

        // Use proofs only as hints for a second batch. Bound speculative reads
        // by the number of eligible roots, even for a wide or stale subtree.
        // The recursive path still validates every proof and its actual inputs.
        let children = records
            .values()
            .filter(|record| record.collections_nonempty.contains(&true))
            .filter_map(|record| SnapshotProof::read(record.values.first()?.as_deref()?))
            .filter(|proof| {
                proof.reusable_subtree && Some(proof.coverage.as_str()) == query.previous_clock()
            })
            .filter_map(|proof| proof.native)
            .flat_map(|native| native.children)
            .map(|child| child.id)
            .filter(|id| !records.contains_key(id))
            .take(modules.len())
            .collect::<Vec<_>>();
        if children.len() < 2 {
            return records;
        }

        if let Ok(nested) =
            self.registry
                .project_records(&children, &NATIVE_POINTS, &NATIVE_COLLECTIONS)
        {
            records.extend(nested);
        }

        records
    }

    #[cfg(feature = "watchman")]
    fn reuse_native_snapshot(
        &self,
        id: Identity,
        disk: &Path,
        scope: &jj_lib::metadata::MetadataScope,
    ) -> Result<Option<ModuleSnapshot>, CommandError> {
        self.reuse_native_subtree(id, disk, scope, &mut HashSet::new())
    }

    #[cfg(feature = "watchman")]
    fn structure_fingerprint(
        &self,
        scope: &jj_lib::metadata::MetadataScope,
    ) -> Option<Option<String>> {
        let inputs = NATIVE_COLLECTIONS
            .iter()
            .map(|kind| Some((kind.to_string(), scope.records(kind, b"").ok()?)))
            .collect::<Option<Vec<_>>>()?;
        Some(
            inputs
                .iter()
                .any(|(_, records)| !records.is_empty())
                .then(|| {
                    jj_lib::hex_util::encode_hex(&jj_lib::content_hash::blake2b_hash(&inputs))
                }),
        )
    }

    #[cfg(feature = "watchman")]
    fn reuse_native_subtree(
        &self,
        id: Identity,
        disk: &Path,
        scope: &jj_lib::metadata::MetadataScope,
        visited: &mut HashSet<Identity>,
    ) -> Result<Option<ModuleSnapshot>, CommandError> {
        if !visited.insert(id) {
            return Ok(None);
        }
        let (Some(query), Some(context), jj_lib::fsmonitor::FsmonitorSettings::Watchman(config)) = (
            &self.query,
            &self.native_context,
            &self.tree_settings.fsmonitor_settings,
        ) else {
            return Ok(None);
        };
        if query.previous_clock().is_none()
            || !query
                .scope_result(disk, config, true)
                .is_some_and(|(_, paths)| paths.is_some_and(|paths| paths.is_empty()))
        {
            return Ok(None);
        }

        // If an ancestor later fails validation, a second visit must see any
        // proof updates already staged during the first visit.
        let preloaded = self.preloaded_records.lock().unwrap().remove(&id);
        let Some(projection) = preloaded.or_else(|| {
            self.registry
                .project_records(&[id], &NATIVE_POINTS, &NATIVE_COLLECTIONS)
                .ok()?
                .remove(&id)
        }) else {
            return Ok(None);
        };
        let [Some(encoded), Some(collection), Some(token), Some(checkout)] =
            projection.values.as_slice()
        else {
            return Ok(None);
        };
        let Some(mut proof) = SnapshotProof::read(encoded) else {
            return Ok(None);
        };
        let Some(native) = proof.native.as_ref() else {
            return Ok(None);
        };
        if (!proof.reusable_leaf && !proof.reusable_subtree)
            || Some(proof.coverage.as_str()) != query.previous_clock()
            || native.change.len() != self.owner_change.as_bytes().len()
            || self
                .state_fingerprint_values(disk, collection, token, checkout)
                .as_ref()
                != Some(&native.state)
            || !native
                .inputs
                .matches(context, self.registry.git_store_path(id)?)
        {
            return Ok(None);
        }
        match &native.structure {
            Some(expected)
                if self.structure_fingerprint(scope).flatten().as_ref() != Some(expected) =>
            {
                return Ok(None);
            }
            None if projection.collections_nonempty.as_slice() != [false, false, false]
                || !native.children.is_empty()
                || !proof.reusable_leaf =>
            {
                return Ok(None);
            }
            _ => {}
        }
        // Validate descendants using their small records and external inputs.
        // No Git stores, commit trees, or file-state collections are opened.
        for child in &native.children {
            if child.disk == disk || !child.disk.starts_with(disk) {
                return Ok(None);
            }
            let Some(snapshot) = self.reuse_native_subtree(
                child.id,
                &child.disk,
                &self.registry.scope(child.id),
                visited,
            )?
            else {
                return Ok(None);
            };
            if snapshot.id.as_bytes() != child.commit.as_slice() {
                return Ok(None);
            }
        }
        ManagedModuleWorkingCopy::check_directory(disk)?;
        let Some(current) =
            ManagedModuleWorkingCopy::loaded_commit_from_record(checkout).map_err(|error| {
                user_error_with_message("Failed to read managed module checkout", error)
            })?
        else {
            return Ok(None);
        };
        let change = ChangeId::from_bytes(&native.change);
        if proof.coverage != query.coverage_clock() {
            proof.coverage = query.coverage_clock().to_owned();
            let bytes = proof.encode(Some(encoded)).map_err(|error| {
                user_error_with_message("Failed to encode module snapshot proof", error)
            })?;
            scope
                .set_record("snapshot-proof", b"", Some(bytes))
                .map_err(|error| {
                    user_error_with_message("Failed to advance module snapshot proof", error)
                })?;
        }
        tracing::debug!(?disk, "Reusing managed module without opening Git");
        Ok(Some(ModuleSnapshot {
            id: current,
            change,
        }))
    }

    #[cfg(feature = "watchman")]
    fn state_fingerprint(
        &self,
        disk: &Path,
        scope: &jj_lib::metadata::MetadataScope,
    ) -> Option<String> {
        self.state_fingerprint_values(
            disk,
            &scope.record("file-collection", b"").ok()??,
            &scope.record("file-cache-token", b"").ok()??,
            &scope.record("module-checkout", b"").ok()??,
        )
    }

    #[cfg(feature = "watchman")]
    fn state_fingerprint_values(
        &self,
        disk: &Path,
        collection: &[u8],
        token: &[u8],
        checkout: &[u8],
    ) -> Option<String> {
        let inputs = vec![
            self.settings_fingerprint.clone()?,
            disk.as_os_str().as_encoded_bytes().to_vec(),
            collection.to_vec(),
            token.to_vec(),
            checkout.to_vec(),
        ];
        Some(jj_lib::hex_util::encode_hex(
            &jj_lib::content_hash::blake2b_hash(&inputs),
        ))
    }

    #[cfg(feature = "watchman")]
    fn file_fingerprint(
        &self,
        disk: &std::path::Path,
        store: &jj_lib::store::Store,
        scope: &jj_lib::metadata::MetadataScope,
        used_ignores: Option<&jj_lib::gitignore::GitIgnoreFile>,
    ) -> Option<String> {
        FileInputs::read(
            self.settings_fingerprint.clone()?,
            self.home.as_deref(),
            disk,
            store,
            scope,
            used_ignores,
        )?
        .fingerprint(scope)
    }
}
