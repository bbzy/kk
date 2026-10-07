// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Read snapshot metadata before deciding whether file-state rows are needed.

use std::fs;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use jj_core::backend::TreeId;
use jj_core::conflict_labels::ConflictLabels;
use jj_core::conflicts::ConflictMarkerStyle;
use jj_core::merge::MergeBuilder;
use jj_core::merged_tree::MergedTree;
use jj_core::object_id::ObjectId as _;
use jj_core::repo_path::RepoPath;
use jj_local_util::metadata::MetadataScope;
use prost::Message as _;

use super::ExecChangeSetting;
use super::LocalWorkingCopy;
use super::PreparedWatchmanQuery;
use super::TreeState;
use super::TreeStateError;
use super::file_state_cache;
use super::state_db;
use super::watchman_query_sources;
use crate::eol::TargetEolStrategy;
use crate::fsmonitor::FsmonitorSettings;
use crate::fsmonitor::WatchmanConfig;
use crate::fsmonitor::watchman;
use jj_working_copy::working_copy::SnapshotError;
use jj_working_copy::working_copy::SnapshotOptions;
use jj_working_copy::working_copy::SnapshotStats;
use jj_working_copy::working_copy::WorkingCopyStateError;

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct SnapshotProof {
    inputs: Vec<u8>,
    reusable: bool,
}

#[derive(Clone)]
pub(super) struct TreeMetadata {
    pub(super) proto: crate::protos::local_working_copy::TreeState,
    pub(super) tree: MergedTree,
    sources: Option<Vec<Option<file_state_cache::Signature>>>,
}

fn inputs(
    conversion: u64,
    exec: ExecChangeSetting,
    conflict: ConflictMarkerStyle,
    options: &SnapshotOptions<'_>,
) -> Vec<u8> {
    // A reusable scan has no remaining untracked paths, so changing auto-track
    // cannot reveal an old candidate. Forced tracking always bypasses reuse.
    jj_core::content_hash::blake2b_hash(&(
        env!("CARGO_PKG_VERSION").to_owned(),
        (conversion, options.max_new_file_size),
        format!("{exec:?}/{conflict:?}"),
        format!("{:?}", options.base_ignores),
    ))
    .to_vec()
}

impl TreeMetadata {
    fn read(wc: &LocalWorkingCopy) -> Result<Self, WorkingCopyStateError> {
        let before = watchman_query_sources(&wc.state_path, wc.owner_metadata.as_ref());
        let read = || -> io::Result<crate::protos::local_working_copy::TreeState> {
            if let Some(scope) = &wc.owner_metadata {
                return state_db::managed_metadata(scope);
            }
            let path = wc.state_path.join("tree_state");
            let mut file = match File::open(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Ok(crate::protos::local_working_copy::TreeState {
                        tree_ids: vec![wc.store.empty_tree_id().to_bytes()],
                        ..Default::default()
                    });
                }
                Err(err) => return Err(err),
            };
            if state_db::is_database(&mut file)? {
                return state_db::metadata(&path);
            }
            // Legacy protobufs interleave rows and metadata. Their next ordinary
            // save migrates them; keep the existing reader until then.
            let mut proto =
                crate::protos::local_working_copy::TreeState::decode(fs::read(&path)?.as_slice())
                    .map_err(io::Error::other)?;
            proto.file_states.clear();
            Ok(proto)
        };
        let proto = read().map_err(|err| WorkingCopyStateError {
            message: "Failed to read working copy metadata".to_owned(),
            err: err.into(),
        })?;
        #[expect(deprecated)]
        let tree = if proto.tree_ids.is_empty() {
            MergedTree::resolved(wc.store.clone(), TreeId::new(proto.legacy_tree_id.clone()))
        } else {
            MergedTree::new(
                wc.store.clone(),
                proto
                    .tree_ids
                    .iter()
                    .cloned()
                    .map(TreeId::new)
                    .collect::<MergeBuilder<_>>()
                    .build(),
                ConflictLabels::from_vec(proto.conflict_labels.clone()),
            )
        };
        let sources = before.filter(|before| {
            watchman_query_sources(&wc.state_path, wc.owner_metadata.as_ref()).as_ref()
                == Some(before)
        });
        Ok(Self {
            proto,
            tree,
            sources,
        })
    }
}

impl TreeState {
    pub(super) fn record_snapshot_proof(
        &mut self,
        options: &SnapshotOptions<'_>,
        stats: &SnapshotStats,
    ) {
        if !matches!(self.fsmonitor_settings, FsmonitorSettings::Watchman(_)) {
            return;
        }
        self.snapshot_proof = Some(SnapshotProof {
            inputs: inputs(
                self.target_eol_strategy.fingerprint(),
                self.exec_change_setting,
                self.conflict_marker_style,
                options,
            ),
            reusable: self.watchman_clock.is_some()
                && stats.untracked_paths.is_empty()
                && stats.invalid_utf8_paths.is_empty()
                && options
                    .force_tracking_matcher
                    .visit(RepoPath::root())
                    .is_nothing(),
        });
    }

    /// Takes evidence for the pre-checkout state. A dirty in-memory state
    /// must supply its own proof, since the disk token still names older rows.
    pub(super) fn take_checkout_proof(&mut self, tree_state_dirty: bool) -> Option<SnapshotProof> {
        let scope = self.owner_metadata.as_ref()?;
        if scope.module_id() != jj_local_util::metadata::ROOT
            || !matches!(self.fsmonitor_settings, FsmonitorSettings::Watchman(_))
            || self.sparse_patterns.len() != 1
            || !self.sparse_patterns[0].is_root()
            || self.watchman_clock.is_none()
        {
            return None;
        }

        // This proof only describes the owner's files. A shared query must
        // independently validate module coverage and the owner's cursor.
        self.snapshot_proof
            .take()
            .or_else(|| {
                if tree_state_dirty {
                    return None;
                }
                let source = state_db::managed_source(scope)?;
                file_state_cache::snapshot_proof(&self.state_path, source)
            })
            .filter(|proof| proof.reusable)
    }

    pub(super) fn save_snapshot_proof(&self) {
        let Some(proof) = &self.snapshot_proof else {
            return;
        };
        let source = match &self.owner_metadata {
            Some(scope) => state_db::managed_source(scope),
            None => file_state_cache::source_signature(&self.state_path.join("tree_state")),
        };
        if let Some(source) = source {
            file_state_cache::save_snapshot_proof(&self.state_path, source, proof);
        }
    }
}

impl LocalWorkingCopy {
    /// Returns the clock carried by a checkout only if its new file-state
    /// token has a reusable proof. Never infer coverage from the clock alone.
    #[cfg(feature = "git")]
    pub fn checkout_coverage_clock(
        &self,
    ) -> Option<crate::protos::local_working_copy::WatchmanClock> {
        let state = self.tree_state.get()?;
        let proof = state.snapshot_proof.as_ref()?;
        let source = state_db::managed_source(self.owner_metadata.as_ref()?)?;
        let saved = file_state_cache::snapshot_proof(&self.state_path, source)?;
        if !proof.reusable || !saved.reusable || saved.inputs != proof.inputs {
            return None;
        }

        state.watchman_clock.clone()
    }

    pub(super) fn tree_metadata(&self) -> Result<&TreeMetadata, WorkingCopyStateError> {
        self.tree_metadata
            .get_or_try_init(|| TreeMetadata::read(self))
    }

    pub(super) async fn snapshot_unchanged(
        &mut self,
        options: &SnapshotOptions<'_>,
    ) -> Result<Option<MergedTree>, SnapshotError> {
        let FsmonitorSettings::Watchman(config) = &self.tree_state_settings.fsmonitor_settings
        else {
            return Ok(None);
        };
        let metadata = self.tree_metadata()?.clone();
        let sources = watchman_query_sources(&self.state_path, self.owner_metadata.as_ref());
        let proof = sources
            .as_ref()
            .and_then(|sources| file_state_cache::snapshot_proof(&self.state_path, sources[0]?));
        let matches = proof.as_ref().is_some_and(|proof| {
            proof.inputs
                == inputs(
                    TargetEolStrategy::new(
                        self.tree_state_settings.eol_conversion_mode,
                        self.tree_state_settings.checkout_eol,
                    )
                    .fingerprint(),
                    self.tree_state_settings.exec_change_setting,
                    self.tree_state_settings.conflict_marker_style,
                    options,
                )
        });
        let query = self.store.progress().stage("Querying Watchman");
        let result = query_watchman(
            &self.working_copy_path,
            &self.state_path,
            self.owner_metadata.as_ref(),
            metadata.proto.watchman_clock.as_ref(),
            &self.prepared_watchman_query,
            config,
        )
        .await;
        drop(query);
        let mut result = match result {
            Ok(result) => result,
            Err(err) => {
                *self.prepared_watchman_query.lock().unwrap() = Some(PreparedWatchmanQuery {
                    sources: sources.unwrap_or_default(),
                    previous_clock: metadata.proto.watchman_clock.clone(),
                    config: config.clone(),
                    shared: false,
                    result: Err(err),
                });
                return Ok(None);
            }
        };
        let stable = sources.is_some()
            && sources == metadata.sources
            && watchman_query_sources(&self.state_path, self.owner_metadata.as_ref()) == sources;
        // An incomplete snapshot can leave untracked paths absent from later
        // Watchman notifications, especially when the tracking policy changes.
        let can_use_incremental_paths = stable
            && matches
            && proof.as_ref().is_some_and(|proof| proof.reusable)
            && options
                .force_tracking_matcher
                .visit(RepoPath::root())
                .is_nothing();
        if can_use_incremental_paths
            && options.submodule_updates.is_empty()
            && result.1.as_ref().is_some_and(Vec::is_empty)
        {
            tracing::debug!("Reusing working-copy snapshot without loading file states");
            return Ok(Some(metadata.tree.clone()));
        }
        // External ignore/config changes do not necessarily produce Watchman
        // events. Missing or changed input proofs require a complete scan.
        if !can_use_incremental_paths {
            result.1 = None;
        } else if let Some(paths) = &result.1 {
            tracing::debug!(paths = paths.len(), "Using Watchman paths for snapshot");
        }
        let previous_clock = metadata.proto.watchman_clock.clone();
        let prepared = PreparedWatchmanQuery::prepare_shared(
            &self.state_path,
            self.owner_metadata.as_ref(),
            previous_clock,
            config.clone(),
            result,
        );
        *self.prepared_watchman_query.lock().unwrap() = Some(prepared);
        Ok(None)
    }
}

pub(super) async fn query_watchman(
    root: &Path,
    directory: &Path,
    scope: Option<&MetadataScope>,
    previous_clock: Option<&crate::protos::local_working_copy::WatchmanClock>,
    prepared: &std::sync::Mutex<Option<PreparedWatchmanQuery>>,
    config: &WatchmanConfig,
) -> Result<(watchman::Clock, Option<Vec<PathBuf>>), TreeStateError> {
    let prepared = prepared.lock().unwrap().take();
    if let Some(prepared) = prepared
        && &prepared.config == config
    {
        let matches = watchman_query_sources(directory, scope).as_ref() == Some(&prepared.sources)
            && prepared.previous_clock.as_ref() == previous_clock;
        if prepared.shared || matches {
            let mut result = prepared.result?;
            if !matches {
                result.1 = None;
            }
            return Ok(result);
        }
    }
    watchman::query_changed_files(root, config, previous_clock.cloned().map(Into::into))
        .await
        .map_err(TreeStateError::Fsmonitor)
}

#[cfg(all(test, feature = "git"))]
mod tests {
    use std::sync::Arc;

    use jj_core::backend::ChangeId;
    use jj_core::backend::CopyId;
    use jj_core::backend::TreeValue;
    use jj_core::matchers::EverythingMatcher;
    use jj_core::matchers::NothingMatcher;
    use jj_core::merged_tree_builder::MergedTreeBuilder;
    use jj_core::op_store::OperationId;
    use jj_core::ref_name::WorkspaceName;
    use jj_core::repo_path::RepoPath;
    use jj_local_util::metadata::MetadataStore;
    use jj_local_util::metadata::ROOT;
    use pollster::FutureExt as _;

    use super::*;
    use jj_working_copy::gitignore::GitIgnoreFile;
    use crate::local_working_copy::LockedLocalWorkingCopy;
    use jj_config::settings::UserSettings;
    use testutils::TestResult;
    use jj_working_copy::working_copy::WorkingCopy as _;

    struct Fixture {
        _directory: tempfile::TempDir,
        _owner: Arc<jj_local_util::metadata::MetadataSession>,
        wc: LocalWorkingCopy,
    }

    fn clock() -> crate::protos::local_working_copy::WatchmanClock {
        crate::protos::local_working_copy::WatchmanClock {
            watchman_clock: Some(
                crate::protos::local_working_copy::watchman_clock::WatchmanClock::StringClock(
                    "c:preflight-test".to_owned(),
                ),
            ),
        }
    }

    fn options() -> SnapshotOptions<'static> {
        SnapshotOptions {
            cancelled: None,
            submodule_updates: &[],
            base_ignores: GitIgnoreFile::empty(),
            progress: None,
            start_tracking_matcher: &EverythingMatcher,
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: 67108864,
        }
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            Self::new_with_root_scope(false)
        }

        fn new_with_root_scope(root_scope: bool) -> TestResult<Self> {
            let directory = tempfile::tempdir()?;
            File::create(directory.path().join("metadata.db"))?;
            let database = MetadataStore::initialize(&directory.path().join("metadata.db"))?;
            let owner = Arc::new(database.session()?);
            owner.begin()?;
            let module = [2; 16];
            let mut config = jj_config::config::StackedConfig::with_defaults();
            config.add_layer(jj_config::config::ConfigLayer::parse(
                jj_config::config::ConfigSource::User,
                "user.name='Test'\nuser.email='test@example.invalid'\nfsmonitor.backend='watchman'\
                 \nfsmonitor.watchman.register-snapshot-trigger=false\n",
            )?);
            let settings = UserSettings::from_config_and_home_dir(config, None)?;
            let store = crate::tests::managed_store(directory.path(), owner.scope(module, ROOT), &settings)?;
            let root = directory.path().join("working");
            let cache = directory.path().join("cache");
            fs::create_dir(&root)?;
            fs::create_dir(&cache)?;
            for index in 0..1056 {
                fs::write(root.join(format!("file-{index:04}")), "original\n")?;
            }
            let scope = owner.scope(if root_scope { ROOT } else { module }, [1; 16]);
            let mut wc = LocalWorkingCopy::init_managed(
                store.clone(),
                root.clone(),
                cache.clone(),
                OperationId::new(vec![1; 64]),
                WorkspaceName::DEFAULT.to_owned(),
                &settings,
                scope.clone(),
            )?;
            let state = wc.tree_state_mut()?;
            state.fsmonitor_settings = FsmonitorSettings::None;
            let (_, stats) = state.snapshot(&options()).block_on()?;
            state.fsmonitor_settings = FsmonitorSettings::Watchman(WatchmanConfig {
                register_trigger: false,
            });
            state.watchman_clock = Some(clock());
            state.record_snapshot_proof(&options(), &stats);
            state.save()?;
            owner.commit()?;
            let wc = LocalWorkingCopy::load_managed(store, root, cache, &settings, scope)?;
            Ok(Self {
                _directory: directory,
                _owner: owner,
                wc,
            })
        }

        fn prepare(&self, paths: Option<Vec<PathBuf>>) {
            self.wc.prepare_shared_watchman_query(
                Some(clock()),
                WatchmanConfig {
                    register_trigger: false,
                },
                (clock().into(), paths),
            );
        }
    }

    #[test_case::test_case("added", true; "ordinary published")]
    #[test_case::test_case("added", false; "ordinary aborted")]
    #[test_case::test_case(".gitignore", true; "rule changed")]
    fn checkout_proof_is_bound_to_the_published_state(
        added_name: &str,
        publish: bool,
    ) -> TestResult {
        let fixture = Fixture::new_with_root_scope(true)?;
        let scope = fixture.wc.owner_metadata.as_ref().unwrap();
        let old_source = state_db::managed_source(scope).unwrap();
        assert!(file_state_cache::snapshot_proof(&fixture.wc.state_path, old_source).is_some());

        fixture._owner.begin()?;
        let mut locked = fixture.wc.start_mutation().block_on()?;
        let original = locked.old_tree().clone();
        let store = original.store();
        let mut builder = MergedTreeBuilder::new(original.clone());
        for name in [added_name, "file-0001"] {
            let path = RepoPath::from_internal_string(name)?;
            let id = store
                .write_file(path, &mut b"modified\n".as_slice())
                .block_on()?;
            builder.set_or_remove(
                path.to_owned(),
                Some(TreeValue::File {
                    id,
                    executable: false,
                    copy_id: CopyId::placeholder(),
                }),
            );
        }
        builder.set_or_remove(
            RepoPath::from_internal_string("file-0002")?.to_owned(),
            None,
        );
        let expected = builder.write_tree().block_on()?;
        let root = store.root_commit().block_on();
        let mut commit = root.store_commit().as_ref().clone();
        commit.parents = vec![root.id().clone()];
        commit.change_id = ChangeId::new(vec![42; store.change_id_length()]);
        commit.root_tree = expected.tree_ids().clone();
        let commit = store.write_commit(commit, None).block_on()?;
        let stats = locked.check_out(&commit).block_on()?;
        assert_eq!(
            (stats.added_files, stats.updated_files, stats.removed_files),
            (1, 1, 1)
        );
        locked
            .finish(fixture.wc.operation_id().clone())
            .block_on()?;

        let staged_source = state_db::managed_source(scope).unwrap();
        assert!(old_source != staged_source);
        let carries_proof = added_name == "added";
        assert_eq!(
            file_state_cache::snapshot_proof(&fixture.wc.state_path, staged_source).is_some(),
            carries_proof,
        );
        if !publish {
            fixture._owner.abort();
            assert!(state_db::managed_source(scope) == Some(old_source));
            assert!(file_state_cache::snapshot_proof(&fixture.wc.state_path, old_source).is_none());
            return Ok(());
        }
        fixture._owner.commit()?;
        assert!(state_db::managed_source(scope) == Some(staged_source));
        assert_eq!(
            state_db::managed_metadata(scope)?.watchman_clock,
            Some(clock())
        );

        if carries_proof {
            fixture.prepare(Some(Vec::new()));
            let mut locked = fixture.wc.start_mutation().block_on()?;
            let (tree, _) = locked.snapshot(&options()).block_on()?;
            assert_eq!(tree.tree_ids_and_labels(), expected.tree_ids_and_labels());
            assert!(
                locked
                    .downcast_ref::<LockedLocalWorkingCopy>()
                    .unwrap()
                    .wc
                    .tree_state
                    .get()
                    .is_none()
            );
            drop(locked);

            fs::write(
                fixture.wc.working_copy_path.join("file-0003"),
                "reported change\n",
            )?;
            fs::write(
                fixture.wc.working_copy_path.join("file-0004"),
                "outside reported paths\n",
            )?;
            fixture.prepare(Some(vec![PathBuf::from("file-0003")]));
            let mut locked = fixture.wc.start_mutation().block_on()?;
            let (tree, _) = locked.snapshot(&options()).block_on()?;
            let reported = RepoPath::from_internal_string("file-0003")?;
            let unreported = RepoPath::from_internal_string("file-0004")?;
            assert_ne!(
                tree.path_value(reported).block_on()?,
                expected.path_value(reported).block_on()?
            );
            assert_eq!(
                tree.path_value(unreported).block_on()?,
                expected.path_value(unreported).block_on()?
            );
        }
        Ok(())
    }

    #[test]
    fn unchanged_snapshot_and_lock_do_not_load_file_states() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.prepare(Some(Vec::new()));
        let expected = fixture.wc.tree()?.tree_ids_and_labels();
        assert!(fixture.wc.tree_state.get().is_none());
        let mut locked = fixture.wc.start_mutation().block_on()?;
        assert!(
            locked
                .downcast_ref::<LockedLocalWorkingCopy>()
                .unwrap()
                .wc
                .tree_state
                .get()
                .is_none()
        );
        let (tree, stats) = locked.snapshot(&options()).block_on()?;
        assert_eq!(tree.tree_ids_and_labels(), expected);
        assert!(stats.untracked_paths.is_empty());
        assert!(
            locked
                .downcast_ref::<LockedLocalWorkingCopy>()
                .unwrap()
                .wc
                .tree_state
                .get()
                .is_none()
        );
        let wc = locked
            .finish(fixture.wc.operation_id().clone())
            .block_on()?;
        assert!(
            wc.downcast_ref::<LocalWorkingCopy>()
                .unwrap()
                .tree_state
                .get()
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn changed_file_uses_prepared_query_and_loads_states() -> TestResult {
        let fixture = Fixture::new()?;
        let old_tree = fixture.wc.tree()?.tree_ids_and_labels();
        fs::write(fixture.wc.working_copy_path.join("file-0000"), "modified\n")?;
        fixture.prepare(Some(vec![PathBuf::from("file-0000")]));
        let mut locked = fixture.wc.start_mutation().block_on()?;
        let (tree, _) = locked.snapshot(&options()).block_on()?;
        assert_ne!(tree.tree_ids_and_labels(), old_tree);
        assert!(
            locked
                .downcast_ref::<LockedLocalWorkingCopy>()
                .unwrap()
                .wc
                .tree_state
                .get()
                .is_some()
        );
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn tracked_probe_checks_metadata_types_and_racy_files() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        use jj_core::backend::MillisSinceEpoch;

        let mut fixture = Fixture::new()?;
        fixture._owner.begin()?;
        let state = fixture.wc.tree_state_mut()?;
        state.fsmonitor_settings = FsmonitorSettings::None;
        let dir = state.working_copy_path().join("dir");
        fs::create_dir(&dir)?;
        for name in ["size", "link", "exec", "other", "stable"] {
            fs::write(dir.join(name), "old")?;
        }

        state.snapshot(&options()).block_on()?;
        let stable = RepoPath::from_internal_string("dir/stable")?;
        state.own_mtime = state.file_states.all().get(stable).unwrap().mtime;
        let changes = state.snapshot_changes(&options()).unwrap();
        assert!(changes.paths.contains(stable));
        state.own_mtime = MillisSinceEpoch(i64::MAX);
        assert!(state.snapshot_changes(&options()).unwrap().paths.is_empty());

        fs::write(dir.join("size"), "longer")?;
        fs::set_permissions(dir.join("exec"), fs::Permissions::from_mode(0o755))?;
        fs::remove_file(dir.join("link"))?;
        symlink("stable", dir.join("link"))?;
        fs::remove_file(dir.join("other"))?;
        let _listener = UnixListener::bind(dir.join("other"))?;
        let changes = state.snapshot_changes(&options()).unwrap();
        assert!(changes.has_deletions);
        assert_eq!(
            changes
                .paths
                .iter()
                .map(|path| path.as_internal_file_string())
                .collect::<Vec<_>>(),
            ["dir/exec", "dir/link", "dir/other", "dir/size"]
        );
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn tracked_probe_rechecks_names_directories_and_rules() -> TestResult {
        use jj_core::backend::MillisSinceEpoch;

        let mut fixture = Fixture::new()?;
        fixture._owner.begin()?;
        let state = fixture.wc.tree_state_mut()?;
        state.fsmonitor_settings = FsmonitorSettings::None;
        let dir = state.working_copy_path().join("dir");
        fs::create_dir(&dir)?;
        for name in ["a", "b", "c"] {
            fs::write(dir.join(name), "old")?;
        }

        state.snapshot(&options()).block_on()?;
        state.own_mtime = MillisSinceEpoch(i64::MAX);
        let removed = RepoPath::from_internal_string("dir/a")?;
        let added = RepoPath::from_internal_string("dir/d")?;
        let child = RepoPath::from_internal_string("dir/c/new")?;
        fs::rename(dir.join("a"), dir.join("d"))?;
        let changes = state.snapshot_changes(&options()).unwrap();
        assert!(changes.has_deletions);
        assert!(changes.paths.contains(removed));
        assert!(changes.paths.contains(added));
        fs::rename(dir.join("d"), dir.join("a"))?;
        fs::remove_file(dir.join("c"))?;
        fs::create_dir(dir.join("c"))?;
        fs::write(dir.join("c/new"), "new")?;
        let changes = state.snapshot_changes(&options()).unwrap();
        assert!(changes.has_deletions);
        assert!(changes.paths.contains(child));
        fs::write(dir.join("c/.git"), "gitdir: elsewhere")?;
        let changes = state.snapshot_changes(&options()).unwrap();
        assert!(changes.has_deletions);
        assert!(!changes.paths.contains(child));
        fs::rename(dir.join("b"), dir.join(".gitattributes"))?;
        assert!(state.snapshot_changes(&options()).is_none());
        Ok(())
    }

    #[test]
    fn checkout_rechecks_rules_including_excluded_or_deleted_directories() -> TestResult {
        let mut fixture = Fixture::new()?;
        fixture._owner.begin()?;
        let state = fixture.wc.tree_state_mut()?;
        state.fsmonitor_settings = FsmonitorSettings::None;
        let root = state.working_copy_path().to_owned();
        let original = state.current_tree().clone();
        fs::create_dir(root.join("data"))?;
        fs::write(root.join("data/file"), "ordinary file\n")?;
        state.snapshot(&options()).block_on()?;
        let ordinary = state.current_tree().clone();
        let fingerprint = state.conversion_fingerprint.unwrap();
        state.check_out(&original).block_on()?;
        assert_eq!(state.conversion_fingerprint, Some(fingerprint));
        state.check_out(&ordinary).block_on()?;
        assert_eq!(state.conversion_fingerprint, Some(fingerprint));

        fs::write(root.join("data/.gitattributes"), "* -text\n")?;
        state.snapshot(&options()).block_on()?;
        let with_rules = state.current_tree().clone();
        state.snapshot(&options()).block_on()?;
        assert!(state.conversion_fingerprint.is_some());
        state.check_out(&original).block_on()?;
        assert!(state.conversion_fingerprint.is_none());
        assert!(!root.join("data/.gitattributes").exists());

        state.check_out(&ordinary).block_on()?;
        let selected = RepoPath::from_internal_string("data/file")?;
        state
            .set_sparse_patterns(vec![selected.to_owned()])
            .block_on()?;
        state.snapshot(&options()).block_on()?;
        assert!(state.conversion_fingerprint.is_some());
        state.check_out(&with_rules).block_on()?;
        assert!(state.conversion_fingerprint.is_none());
        assert!(!root.join("data/.gitattributes").exists());
        Ok(())
    }

    #[test]
    fn missing_or_corrupt_proof_and_fresh_watch_fall_back() -> TestResult {
        let fixture = Fixture::new()?;
        for proof in [None, Some(b"corrupt proof".as_slice())] {
            let path = fixture.wc.state_path.join("tree_state.snapshot");
            if let Some(bytes) = proof {
                fs::write(&path, bytes)?;
            } else {
                fs::remove_file(&path)?;
            }
            fixture.prepare(Some(Vec::new()));
            let mut locked = fixture.wc.start_mutation().block_on()?;
            locked.snapshot(&options()).block_on()?;
            assert!(
                locked
                    .downcast_ref::<LockedLocalWorkingCopy>()
                    .unwrap()
                    .wc
                    .tree_state
                    .get()
                    .is_some()
            );
        }
        fixture.prepare(None);
        let mut locked = fixture.wc.start_mutation().block_on()?;
        locked.snapshot(&options()).block_on()?;
        assert!(
            locked
                .downcast_ref::<LockedLocalWorkingCopy>()
                .unwrap()
                .wc
                .tree_state
                .get()
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn external_ignores_and_forced_tracking_require_scan() -> TestResult {
        let fixture = Fixture::new()?;
        let mut changed = options();
        changed.base_ignores = changed.base_ignores.chain(
            RepoPath::root(),
            &fixture.wc.working_copy_path.join("external-ignore"),
            b"ignored\n",
        )?;
        for options in [
            changed,
            SnapshotOptions {
                force_tracking_matcher: &EverythingMatcher,
                ..options()
            },
        ] {
            fixture.prepare(Some(Vec::new()));
            let mut locked = fixture.wc.start_mutation().block_on()?;
            locked.snapshot(&options).block_on()?;
            assert!(
                locked
                    .downcast_ref::<LockedLocalWorkingCopy>()
                    .unwrap()
                    .wc
                    .tree_state
                    .get()
                    .is_some()
            );
        }
        Ok(())
    }

    #[test]
    fn outstanding_diagnostics_cannot_be_suppressed() -> TestResult {
        let fixture = Fixture::new()?;
        fixture._owner.begin()?;
        fs::write(fixture.wc.working_copy_path.join("untracked"), "new\n")?;
        let selective = SnapshotOptions {
            start_tracking_matcher: &NothingMatcher,
            ..options()
        };
        fixture.prepare(Some(vec![PathBuf::from("untracked")]));
        let mut locked = fixture.wc.start_mutation().block_on()?;
        let (_, stats) = locked.snapshot(&selective).block_on()?;
        assert!(!stats.untracked_paths.is_empty());
        let local = locked.downcast_mut::<LockedLocalWorkingCopy>().unwrap();
        local.wc.tree_state_mut()?.save()?;
        let source = state_db::managed_source(local.wc.owner_metadata.as_ref().unwrap()).unwrap();
        assert!(
            !file_state_cache::snapshot_proof(&local.wc.state_path, source)
                .unwrap()
                .reusable
        );
        Ok(())
    }

    #[test]
    fn changed_source_rejects_an_empty_prepared_response() -> TestResult {
        let fixture = Fixture::new()?;
        let old_tree = fixture.wc.tree()?.tree_ids_and_labels();
        fixture.prepare(Some(Vec::new()));
        fixture._owner.begin()?;
        fixture.wc.owner_metadata.as_ref().unwrap().set_record(
            "file-cache-token",
            b"",
            Some(vec![7; 16]),
        )?;
        fs::write(
            fixture.wc.working_copy_path.join("file-0000"),
            "changed after query\n",
        )?;
        let mut locked = fixture.wc.start_mutation().block_on()?;
        let (tree, _) = locked.snapshot(&options()).block_on()?;
        assert_ne!(tree.tree_ids_and_labels(), old_tree);
        Ok(())
    }

    #[test]
    fn failed_preflight_uses_full_scan_without_retrying_watchman() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.prepare(Some(Vec::new()));
        fixture
            .wc
            .prepared_watchman_query
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .result = Err(TreeStateError::Fsmonitor(
            io::Error::other("unavailable test service").into(),
        ));
        let expected = fixture.wc.tree()?.tree_ids_and_labels();
        let mut locked = fixture.wc.start_mutation().block_on()?;
        let (tree, _) = locked.snapshot(&options()).block_on()?;
        assert_eq!(tree.tree_ids_and_labels(), expected);
        let local = locked.downcast_ref::<LockedLocalWorkingCopy>().unwrap();
        assert!(local.wc.tree_state.get().is_some());
        assert!(local.wc.prepared_watchman_query.lock().unwrap().is_none());
        Ok(())
    }

    #[test]
    fn missing_legacy_state_retains_empty_state_recovery() -> TestResult {
        let fixture = Fixture::new()?;
        let cache = fixture._directory.path().join("legacy-cache");
        fs::create_dir(&cache)?;
        let expected = fixture.wc.store.empty_merged_tree();
        let local = LocalWorkingCopy {
            state_path: cache.clone(),
            owner_metadata: None,
            tree_state: once_cell::unsync::OnceCell::new(),
            tree_metadata: once_cell::unsync::OnceCell::new(),
            ..fixture.wc
        };
        assert_eq!(
            local.tree()?.tree_ids_and_labels(),
            expected.tree_ids_and_labels()
        );
        assert!(!cache.join("tree_state").exists());
        assert!(local.file_states()?.is_empty());
        assert!(cache.join("tree_state").is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unrepresentable_watchman_paths_keep_reporting_diagnostics() -> TestResult {
        use std::os::unix::ffi::OsStringExt as _;

        let fixture = Fixture::new()?;
        if testutils::check_strict_utf8_fs(&fixture.wc.working_copy_path) {
            return Ok(());
        }
        let path = PathBuf::from(std::ffi::OsString::from_vec(vec![b'f', 0xff]));
        fs::write(fixture.wc.working_copy_path.join(&path), "untracked\n")?;
        for _ in 0..2 {
            fixture.prepare(Some(vec![path.clone()]));
            let mut locked = fixture.wc.start_mutation().block_on()?;
            let (_, stats) = locked.snapshot(&options()).block_on()?;
            assert!(!stats.invalid_utf8_paths.is_empty());
        }
        Ok(())
    }
}
