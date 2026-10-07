// Copyright 2022 The Jujutsu Authors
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
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fmt::Debug;
use std::io;
use std::io::Write as _;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use bstr::ByteVec as _;
use clap::ArgMatches;
use clap::Command;
use clap::builder::MapValueParser;
use clap::builder::NonEmptyStringValueParser;
use clap::builder::TypedValueParser as _;
use clap::builder::ValueParserFactory;
use clap::error::ContextKind;
use clap::error::ContextValue;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::future::try_join_all;
use futures::stream;
use indexmap::IndexMap;
use indexmap::IndexSet;
use indoc::indoc;
use indoc::writedoc;
use itertools::Itertools as _;
use jj_frontend::runner::RebaseReason;
use jj_frontend::runner::RunnerError;
use jj_frontend::runner::RunnerEvent;
use jj_frontend::runner::RunnerEventHandler;
use jj_frontend::runner::RunnerOptions;
use jj_frontend::runner::SnapshotConfig;
use jj_frontend::runner::StaleWorkingCopyError;
use jj_frontend::runner::WorkingCopyNotWritableReason;
use jj_frontend::workspace_env::WorkspaceEnvironment;
use jj_frontend::workspace_env::WorkspaceEnvironmentDiagnostics;
use jj_lib::backend::BackendResult;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::backend::MergedTreeValue;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::config::ConfigGetError;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigMigrationRule;
use jj_lib::config::ConfigNamePathBuf;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::default_backend_factories::default_backend_factories;
use jj_lib::default_backend_factories::default_working_copy_factories;
use jj_lib::default_backend_factories::default_workspace_loader_factory;
use jj_lib::fileset;
use jj_lib::fileset::FilesetAliasesMap;
use jj_lib::fileset::FilesetDiagnostics;
use jj_lib::fileset::FilesetExpression;
use jj_lib::fileset::FilesetParseContext;
use jj_lib::gitignore::GitIgnoreError;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::id_prefix::IdPrefixContext;
use jj_lib::matchers::Matcher;
use jj_lib::matchers::NothingMatcher;
use jj_lib::merge::Diff;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::HexPrefix;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store;
use jj_lib::op_store::OpStoreError;
use jj_lib::op_store::OperationId;
use jj_lib::op_store::RefTarget;
use jj_lib::op_walk;
use jj_lib::op_walk::OpsetEvaluationError;
use jj_lib::operation::Operation;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RefNameBuf;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::CheckOutCommitError;
use jj_lib::repo::EditCommitError;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo;
use jj_lib::repo::RepoLoader;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetAliasesMap;
use jj_lib::revset::RevsetDiagnostics;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetExtensions;
use jj_lib::revset::RevsetFilterPredicate;
use jj_lib::revset::RevsetFunction;
use jj_lib::revset::RevsetParseContext;
use jj_lib::revset::RevsetStreamExt as _;
use jj_lib::revset::SymbolResolverExtension;
use jj_lib::revset::UserRevsetExpression;
use jj_lib::rewrite::RebaseOptions;
use jj_lib::rewrite::restore_tree;
use jj_lib::settings::HumanByteSize;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::store_factories::StoreFactories;
use jj_lib::store_factories::StoreLoadError;
use jj_lib::store_factories::merge_factories_map;
use jj_lib::str_util::StringMatcher;
use jj_lib::template_parser;
use jj_lib::template_parser::TemplateAliasesMap;
use jj_lib::template_parser::TemplateDiagnostics;
use jj_lib::transaction::Transaction;
use jj_lib::ui_path::RepoPathUiConverter;
use jj_lib::ui_path::UiPathParseError;
use jj_lib::working_copy::CheckoutStats;
use jj_lib::working_copy::LockedWorkingCopy;
use jj_lib::working_copy::SnapshotOptions;
use jj_lib::working_copy::SnapshotProgress;
use jj_lib::working_copy::SnapshotStats;
use jj_lib::working_copy::UntrackedReason;
use jj_lib::working_copy::WorkingCopy;
use jj_lib::working_copy::WorkingCopyFactory;
use jj_lib::workspace;
use jj_lib::workspace::LockedWorkspace;
use jj_lib::workspace::WorkingCopyFactories;
use jj_lib::workspace::WorkingCopyFreshness;
use jj_lib::workspace::Workspace;
use jj_lib::workspace::WorkspaceLoadError;
use jj_lib::workspace::WorkspaceLoader;
use jj_lib::workspace::WorkspaceLoaderFactory;
use jj_lib::workspace::get_working_copy_factory;
use pollster::FutureExt as _;
use jj_frontend::runner::ReadonlyUserRepo;
use tracing::instrument;
use tracing_chrome::ChromeLayerBuilder;
use tracing_subscriber::prelude::*;

use crate::cli_args::GlobalArgs;
use crate::cli_args::command_name;
use crate::cli_args::expand_args;
use crate::cli_args::expand_args_for_completion;
use crate::cli_args::parse_args;
use crate::cli_args::parse_early_args;
use crate::cli_args::to_string_args;
use crate::cli_args::warn_if_args_mismatch;
use crate::command_error::CommandError;
use crate::command_error::handle_command_result;
use crate::command_error::internal_error;
use crate::command_error::internal_error_with_message;
use crate::command_error::print_parse_diagnostics;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::commit_templater::CommitTemplateLanguage;
use crate::commit_templater::CommitTemplateLanguageExtension;
use crate::config::ConfigEnv;
use crate::config::RawConfig;
use crate::config::config_from_environment;
use crate::config::load_aliases_map;
use crate::description_util::TextEditor;
use crate::diff_util;
use crate::diff_util::DiffFormat;
use crate::diff_util::DiffFormatArgs;
use crate::diff_util::DiffRenderer;
use crate::formatter::FormatRecorder;
use crate::formatter::Formatter;
use crate::formatter::FormatterExt as _;
use crate::merge_tools::DiffEditor;
use crate::merge_tools::MergeEditor;
use crate::merge_tools::MergeToolConfigError;
use crate::operation_templater::OperationTemplateLanguage;
use crate::operation_templater::OperationTemplateLanguageExtension;
use crate::revset_util;
use crate::revset_util::RevsetExpressionEvaluator;
use crate::revset_util::parse_union_name_patterns;
use crate::template_builder;
use crate::template_builder::TemplateLanguage;
use crate::template_value::TemplateValue;
use crate::templater::TemplateRenderer;
use crate::text_util;
use crate::ui::Ui;

const SHORT_CHANGE_ID_TEMPLATE_TEXT: &str = "format_short_change_id_with_change_offset(self)";

#[derive(Clone)]
struct ChromeTracingFlushGuard {
    _inner: Option<Rc<tracing_chrome::FlushGuard>>,
}

impl Debug for ChromeTracingFlushGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Self { _inner } = self;
        f.debug_struct("ChromeTracingFlushGuard")
            .finish_non_exhaustive()
    }
}

/// Handle to initialize or change tracing subscription.
#[derive(Clone, Debug)]
pub struct TracingSubscription {
    reload_log_filter: tracing_subscriber::reload::Handle<
        tracing_subscriber::EnvFilter,
        tracing_subscriber::Registry,
    >,
    _chrome_tracing_flush_guard: ChromeTracingFlushGuard,
}

impl TracingSubscription {
    const ENV_VAR_NAME: &str = "KK_LOG";

    /// Initializes tracing with the default configuration. This should be
    /// called as early as possible.
    pub fn init() -> Self {
        let filter = tracing_subscriber::EnvFilter::builder()
            .with_default_directive(tracing::metadata::LevelFilter::ERROR.into())
            .with_env_var(Self::ENV_VAR_NAME)
            .from_env_lossy()
            .add_directive("kk_lfs_checkout=warn".parse().expect("valid log directive"));
        let (filter, reload_log_filter) = tracing_subscriber::reload::Layer::new(filter);

        let (chrome_tracing_layer, chrome_tracing_flush_guard) = match std::env::var("KK_TRACE") {
            Ok(filename) => {
                let filename = if filename.is_empty() {
                    format!(
                        "jj-trace-{}.json",
                        SystemTime::now()
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .unwrap()
                            .as_secs(),
                    )
                } else {
                    filename
                };
                let include_args = std::env::var("KK_TRACE_INCLUDE_ARGS").is_ok();
                let (layer, guard) = ChromeLayerBuilder::new()
                    .file(filename)
                    .include_args(include_args)
                    .build();
                (
                    Some(layer),
                    ChromeTracingFlushGuard {
                        _inner: Some(Rc::new(guard)),
                    },
                )
            }
            Err(_) => (None, ChromeTracingFlushGuard { _inner: None }),
        };

        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::Layer::default()
                    .with_writer(std::io::stderr)
                    .with_filter(filter),
            )
            .with(chrome_tracing_layer)
            .init();
        Self {
            reload_log_filter,
            _chrome_tracing_flush_guard: chrome_tracing_flush_guard,
        }
    }

    pub fn enable_debug_logging(&self) -> Result<(), CommandError> {
        self.reload_log_filter
            .modify(|filter| {
                // The default is INFO.
                // Our own crates are allowlisted for DEBUG logging.
                // This ensures that other crates' logging doesn't show up by default.
                *filter = tracing_subscriber::EnvFilter::builder()
                    .with_default_directive(tracing::metadata::LevelFilter::INFO.into())
                    .with_env_var(Self::ENV_VAR_NAME)
                    .from_env_lossy()
                    .add_directive("jj_cli=debug".parse().unwrap())
                    .add_directive("jj_config=debug".parse().unwrap())
                    .add_directive("jj_core=debug".parse().unwrap())
                    .add_directive("jj_default_index=debug".parse().unwrap())
                    .add_directive("jj_dsl=debug".parse().unwrap())
                    .add_directive("jj_frontend=debug".parse().unwrap())
                    .add_directive("jj_git_backend=debug".parse().unwrap())
                    .add_directive("jj_lib=debug".parse().unwrap())
                    .add_directive("jj_local_util=debug".parse().unwrap())
                    .add_directive("jj_local_working_copy=debug".parse().unwrap())
                    .add_directive("jj_simple_stores=debug".parse().unwrap())
                    .add_directive("jj_working_copy=debug".parse().unwrap());
            })
            .map_err(|err| internal_error_with_message("failed to enable debug logging", err))?;
        tracing::info!("debug logging enabled");
        Ok(())
    }
}

#[derive(Clone)]
pub struct CommandHelper {
    data: Rc<CommandHelperData>,
}

struct CommandHelperData {
    snapshot_cancel: std::cell::RefCell<Option<Arc<SnapshotCancellation>>>,
    repository_locks: std::cell::RefCell<HashMap<PathBuf, std::fs::File>>,
    released_repository_paths: std::cell::RefCell<BTreeSet<PathBuf>>,
    owner_workspace_lock: std::cell::RefCell<Option<jj_lib::lock::FileLock>>,
    app: Command,
    cwd: PathBuf,
    string_args: Vec<String>,
    matches: ArgMatches,
    global_args: GlobalArgs,
    config_env: ConfigEnv,
    config_migrations: Vec<ConfigMigrationRule>,
    raw_config: RawConfig,
    settings: UserSettings,
    revset_extensions: Arc<RevsetExtensions>,
    commit_template_extensions: Vec<Arc<dyn CommitTemplateLanguageExtension>>,
    operation_template_extensions: Vec<Arc<dyn OperationTemplateLanguageExtension>>,
    maybe_workspace_loader: Result<Box<dyn WorkspaceLoader>, CommandError>,
    store_factories: StoreFactories,
    working_copy_factories: WorkingCopyFactories,
    workspace_loader_factory: Box<dyn WorkspaceLoaderFactory>,
}

/// One background scan has a single asynchronous waiter. Directory workers
/// only read the atomic flag, including while the executor is busy scanning.
#[derive(Default)]
pub(crate) struct SnapshotCancellation {
    flag: std::sync::atomic::AtomicBool,
    wake: tokio::sync::Notify,
}

impl SnapshotCancellation {
    pub(crate) fn cancel(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::Relaxed);
        self.wake.notify_one();
    }

    pub(crate) fn flag(&self) -> &std::sync::atomic::AtomicBool {
        &self.flag
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Inputs sent to the TUI writer thread before it loads extensions and opens
/// an owner metadata session.
pub(crate) struct TuiWriteSeed {
    root: PathBuf,
    cwd: PathBuf,
    globals: Vec<String>,
    raw: RawConfig,
    env: ConfigEnv,
}

impl TuiWriteSeed {
    pub(crate) fn command(
        &self,
        name: &str,
        args: &[String],
    ) -> Result<CommandHelper, CommandError> {
        let factory = default_workspace_loader_factory();
        let loader = invoking_workspace_loader(factory.as_ref(), &self.root)
            .map_err(|err| map_workspace_load_error(err, None))?;

        let app = crate::commands::default_app();
        let mut string_args = vec!["kk".to_owned()];
        string_args.extend_from_slice(&self.globals);
        string_args.extend_from_slice(args);
        let (matches, parsed) =
            parse_args(&app, &string_args).map_err(|err| user_error(err.to_string()))?;

        let mut config_env = self.env.clone();
        config_env.set_tui_command(name);
        let mut config = config_env.resolve_config(&self.raw)?;
        let config_migrations = crate::config::default_config_migrations();
        jj_lib::config::migrate(&mut config, &config_migrations)?;
        let settings = UserSettings::from_config_and_home_dir(
            config,
            config_env.home_dir().map(ToOwned::to_owned),
        )?;
        Ok(CommandHelper {
            data: Rc::new(CommandHelperData {
                snapshot_cancel: Default::default(),
                repository_locks: Default::default(),
                released_repository_paths: Default::default(),
                owner_workspace_lock: Default::default(),
                app,
                cwd: self.cwd.clone(),
                string_args,
                matches,
                global_args: parsed.global_args,
                config_env,
                config_migrations,
                raw_config: self.raw.clone(),
                settings,
                revset_extensions: Default::default(),
                commit_template_extensions: vec![],
                operation_template_extensions: vec![],
                maybe_workspace_loader: Ok(loader),
                store_factories: default_backend_factories(),
                working_copy_factories: default_working_copy_factories(),
                workspace_loader_factory: factory,
            }),
        })
    }
}

impl CommandHelper {
    pub(crate) fn tui_write_seed(&self, root: PathBuf, globals: &[OsString]) -> TuiWriteSeed {
        TuiWriteSeed {
            root,
            cwd: self.cwd().to_owned(),
            globals: globals
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect(),
            raw: self.data.raw_config.clone(),
            env: self.data.config_env.clone(),
        }
    }
    #[cfg(feature = "git")]
    pub(crate) async fn init_owner_workspace(
        &self,
        settings: &UserSettings,
        root: &Path,
        name: &WorkspaceName,
        hash: gix::hash::Kind,
    ) -> Result<(Workspace, Arc<ReadonlyRepo>), CommandError> {
        Ok(Workspace::init_owned_internal_git(
            settings,
            root,
            name,
            hash,
            &self.data.store_factories,
        )
        .await?)
    }

    #[cfg(feature = "git")]
    pub(crate) fn discard_clone_destination(&self, repository: &Path) {
        self.data.store_factories.discard_owner_session(repository);
        self.data.repository_locks.borrow_mut().remove(repository);
    }

    #[cfg(feature = "git")]
    fn owner_write_intent(&self) -> bool {
        let Some((name, args)) = self.data.matches.subcommand() else {
            return false;
        };
        let mut leaf = args;
        while let Some((_, nested)) = leaf.subcommand() {
            leaf = nested;
        }
        if leaf
            .try_get_one::<bool>("dry_run")
            .ok()
            .flatten()
            .copied()
            .unwrap_or(false)
        {
            return false;
        }
        let nested = args.subcommand_name();
        if matches!(name, "root" | "version" | "help" | "config")
            || (name == "workspace" && nested == Some("root"))
            || (name == "util" && nested == Some("backend"))
            || (name == "lfs" && nested == Some("list"))
            || (name == "file" && matches!(nested, Some("size" | "content")))
            || (name == "debug"
                && matches!(
                    nested,
                    Some("index" | "object" | "working-copy" | "stacked-table" | "template")
                ))
        {
            return false;
        }
        let reads = matches!(
            name,
            "log" | "diff" | "show" | "status" | "evolog" | "interdiff"
        ) || matches!(
            (name, nested),
            ("operation", Some("log" | "show" | "diff"))
                | ("file", Some("list" | "show" | "annotate"))
                | (
                    "bookmark" | "tag" | "remote" | "workspace" | "submodule",
                    Some("list")
                )
                | ("sparse", Some("list"))
                | (
                    "debug",
                    Some(
                        "copy-detection"
                            | "fileset"
                            | "index-changed-paths"
                            | "local-working-copy"
                            | "revset"
                            | "tree"
                    )
                )
        );
        !reads
            || (!self.data.global_args.ignore_working_copy
                && self.data.global_args.at_operation.is_none())
    }

    /// Release locks before running a subprocess that may itself use KK. The
    /// caller must reopen its workspace before performing another operation.
    pub(crate) fn release_repository_locks(&self) {
        self.data.owner_workspace_lock.borrow_mut().take();
        let mut locks = self.data.repository_locks.borrow_mut();
        self.data
            .released_repository_paths
            .borrow_mut()
            .extend(locks.keys().cloned());
        locks.clear();
    }

    /// Publishes a completed transaction that must survive a later command error.
    /// Repository locks remain held so the caller can continue using its helpers.
    pub(crate) fn publish_repository_metadata(&self) -> Result<(), CommandError> {
        self.data
            .store_factories
            .finish_owner_metadata(true)
            .map_err(|error| user_error_with_message("Cannot publish repository metadata", error))
    }

    /// Ends workspace preparation before rendering a potentially blocked read.
    /// Keep maintenance guards so the loaded repository remains safe to read.
    pub(crate) fn finish_workspace_read_preparation(&self) -> Result<(), CommandError> {
        self.publish_repository_metadata()?;
        self.data.owner_workspace_lock.borrow_mut().take();
        Ok(())
    }

    /// Publishes the completed phase, including checkout metadata, before an
    /// external evaluator can start another KK operation in this workspace.
    pub(crate) fn finish_repository_phase(&self) -> Result<(), CommandError> {
        self.publish_repository_metadata()?;
        self.release_repository_locks();
        Ok(())
    }

    /// Keep the shared maintenance locks alive while streaming a loaded operation.
    pub(crate) fn retain_repository_locks(&self) -> io::Result<Vec<std::fs::File>> {
        self.data
            .repository_locks
            .borrow()
            .values()
            .map(std::fs::File::try_clone)
            .collect()
    }

    /// Close a request in a long-lived repository session before taking new input.
    pub(crate) fn finish_session_request(&self, success: bool) -> Result<(), CommandError> {
        let result = self.data.store_factories.finish_owner_metadata(success);
        self.release_repository_locks();
        result.map_err(|err| user_error_with_message("Cannot finish repository request", err))
    }

    pub(crate) fn is_bundle_sync(&self) -> bool {
        self.matches().subcommand_name() == Some("sync-current")
            || self
                .matches()
                .subcommand_matches("bundle")
                .is_some_and(|args| {
                    matches!(
                        args.subcommand_name(),
                        Some("sync-to" | "sync-from" | "sync-receive")
                    )
                })
    }

    fn is_snapshot_import_command(&self) -> bool {
        self.data
            .matches
            .subcommand_matches("bundle")
            .is_some_and(|matches| {
                matches!(
                    matches.subcommand_name(),
                    Some("apply" | "sync-receive" | "sync-from")
                )
            })
            || self.data.matches.subcommand_name() == Some("sync-from-git")
    }

    fn is_partial_fetch(&self) -> bool {
        self.data
            .matches
            .subcommand_matches("fetch")
            .is_some_and(|matches| {
                matches.get_flag("snapshot")
                    || matches.get_one::<u32>("depth").is_some()
                    || matches.get_many::<String>("commits").is_some()
            })
    }

    // Hold the lock through the current phase, including transaction
    // publication. Multiple workspaces in one command share the same lock.
    pub(crate) fn lock_repository(&self, path: &Path) -> Result<(), CommandError> {
        self.lock_repository_impl(path, false)
    }

    pub(crate) fn set_snapshot_cancel(&self, cancel: Option<Arc<SnapshotCancellation>>) {
        *self.data.snapshot_cancel.borrow_mut() = cancel;
    }

    pub(crate) fn lock_repository_impl(
        &self,
        path: &Path,
        read_only: bool,
    ) -> Result<(), CommandError> {
        self.lock_repository_phase(path, read_only, false)
    }

    /// Enter a fresh phase for a fetch which may replace history boundaries
    /// and invalidate indices. Never upgrade an in-use shared guard in place.
    pub(crate) fn lock_fetch_maintenance(&self, path: &Path) -> Result<(), CommandError> {
        debug_assert!(self.data.repository_locks.borrow().is_empty());
        self.lock_repository_phase(path, false, true)
    }

    fn lock_repository_phase(
        &self,
        path: &Path,
        read_only: bool,
        fetch_maintenance: bool,
    ) -> Result<(), CommandError> {
        let path = dunce::canonicalize(path).map_err(|err| {
            user_error_with_message(format!("Cannot access repository {}", path.display()), err)
        })?;
        let shallow = self.data.matches.subcommand_name() == Some("shallow");
        let unshallow = self
            .data
            .matches
            .subcommand_matches("fetch")
            .is_some_and(|matches| matches.get_flag("unshallow"));
        let snapshot_import = self.is_snapshot_import_command();
        let workspace_maintenance = self
            .data
            .matches
            .subcommand_matches("workspace")
            .is_some_and(|matches| matches!(matches.subcommand_name(), Some("prune" | "repair")));
        #[cfg(feature = "git")]
        let owner_migration = !read_only
            && self.owner_write_intent()
            && (jj_lib::migration::owner::pending(&path)
                || (!workspace_maintenance
                    && std::fs::read_to_string(path.join("store/type"))
                        .ok()
                        .is_some_and(|marker| {
                            jj_lib::migration::owner::is_legacy_backend(&marker)
                        })
                    && jj_lib::migration::owner::root_repository(&path).map_err(|error| {
                        user_error_with_message("Cannot resolve metadata owner", error)
                    })? == path
                    && !jj_lib::migration::owner::maintenance_pending(&path).map_err(
                        |error| user_error_with_message("Cannot inspect legacy maintenance", error),
                    )?));
        #[cfg(not(feature = "git"))]
        let owner_migration = false;
        #[cfg(feature = "git")]
        let history_upgrade = !owner_migration
            && !workspace_maintenance
            && !jj_lib::migration::owner::pending(&path)
            && jj_lib::migration::history::needs_upgrade(&path)
                .map_err(|error| user_error_with_message("Cannot inspect history layout", error))?
            && !jj_lib::migration::owner::maintenance_pending(&path).map_err(|error| {
                user_error_with_message("Cannot inspect pending history maintenance", error)
            })?;
        #[cfg(not(feature = "git"))]
        let history_upgrade = false;
        #[cfg(feature = "git")]
        if history_upgrade && (read_only || !self.owner_write_intent()) {
            return Err(user_error(
                "History metadata needs upgrading; run `kk status` once.",
            ));
        }
        let mut locks = self.data.repository_locks.borrow_mut();
        let new_phase = !locks.contains_key(&path);
        if new_phase {
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(!read_only)
                .create(!read_only)
                .truncate(false)
                .open(path.join("maintenance.lock"))
                .map_err(|err| {
                    if read_only && err.kind() == io::ErrorKind::NotFound {
                        user_error("Repository maintenance lock is missing.").hinted(
                            "Run a regular repository command to initialize the maintenance lock.",
                        )
                    } else {
                        err.into()
                    }
                })?;
            let gc = self
                .data
                .matches
                .subcommand_matches("util")
                .is_some_and(|matches| matches.subcommand_name() == Some("gc"));
            let result = if shallow
                || workspace_maintenance
                || unshallow
                || fetch_maintenance
                || snapshot_import
                || gc
                || owner_migration
                || history_upgrade
            {
                lock.try_lock()
            } else {
                lock.try_lock_shared()
            };
            let result = match result {
                Err(std::fs::TryLockError::WouldBlock)
                    if self.data.matches.subcommand_name() == Some("sync-from-git") =>
                {
                    let wait = self
                        .settings()
                        .progress()
                        .stage("Waiting for repository maintenance lock");
                    wait.detail(&path.join("maintenance.lock").to_string_lossy());
                    lock.lock().map_err(std::fs::TryLockError::Error)
                }
                result => result,
            };
            result.map_err(|err| {
                user_error(format!("Cannot lock repository for maintenance: {err}"))
            })?;
            locks.insert(path.clone(), lock);
        }
        #[cfg(feature = "git")]
        if owner_migration {
            // A command can first inspect the repository through a read-only
            // helper and later decide to write. Upgrade that existing guard too.
            locks
                .get(&path)
                .expect("repository lock was acquired")
                .try_lock()
                .map_err(|error| {
                    user_error_with_message(
                        "Cannot acquire exclusive metadata migration lock",
                        error,
                    )
                })?;
            jj_lib::migration::owner::migrate(self.settings(), &path)
                .block_on()
                .map_err(|error| {
                    user_error_with_message("Cannot migrate repository metadata", error)
                })?;
        } else if jj_lib::migration::owner::pending(&path) {
            return Err(user_error(
                "Owner metadata migration is incomplete; run a writing command such as `kk \
                 status` to resume.",
            ));
        }
        #[cfg(feature = "git")]
        if history_upgrade {
            locks
                .get(&path)
                .expect("repository lock was acquired")
                .try_lock()
                .map_err(|error| user_error_with_message("Cannot lock history migration", error))?;
            jj_lib::migration::history::upgrade(&path).map_err(|error| {
                user_error_with_message("Cannot upgrade history metadata", error)
            })?;
            self.data
                .store_factories
                .refresh_owner_session(&path)
                .map_err(|error| {
                    user_error_with_message("Cannot refresh upgraded history metadata", error)
                })?;
        }
        if !read_only {
            self.lock_owner_workspace(&path)?;
        }
        if new_phase && self.data.released_repository_paths.borrow().contains(&path) {
            self.data
                .store_factories
                .refresh_owner_session(&path)
                .map_err(|error| {
                    user_error_with_message("Cannot refresh repository metadata", error)
                })?;
            self.data
                .released_repository_paths
                .borrow_mut()
                .remove(&path);
        }
        if path.join("shallow-journal").exists() && !shallow {
            return Err(user_error(
                "Interrupted shallow maintenance; run `kk shallow` to resume",
            ));
        }
        if path.join("shallow-fetch-journal").exists() && new_phase && !fetch_maintenance {
            return Err(user_error(
                "Interrupted shallow fetch. Retry the original fetch.",
            ));
        }
        if path.join("unshallow-journal").exists() && !unshallow {
            return Err(user_error(
                "Interrupted history restoration; rerun the original `kk fetch --unshallow` \
                 command",
            ));
        }
        #[cfg(feature = "git")]
        if new_phase && snapshot_import {
            jj_lib::bundle::snapshot::verify_import_request(&path, None).map_err(user_error)?;
        }
        // Partial fetch checks the exact selection before entering recovery.
        if path.join("bundle-import-journal").exists()
            && !snapshot_import
            && !self.is_partial_fetch()
        {
            return Err(user_error(
                "Interrupted snapshot import; retry bundle sync-to, bundle sync-from, bundle \
                 apply, or sync-from-git to resume",
            ));
        }
        Ok(())
    }

    // Establish the invoking workspace's view only after preceding commands have
    // published. Taking the working-copy lock during snapshot is too late: module
    // observation can already have read its baseline from the owner session.
    // Other workspaces keep independent command locks and can run concurrently.
    fn lock_owner_workspace(&self, repository: &Path) -> Result<(), CommandError> {
        let Ok(loader) = &self.data.maybe_workspace_loader else {
            return Ok(());
        };
        if loader.repo_path() != repository {
            return Ok(());
        }
        let mut guard = self.data.owner_workspace_lock.borrow_mut();
        if guard.is_some() {
            return Ok(());
        }
        let state = loader.metadata_dir().join("working_copy");
        if std::fs::read(state.join("type")).ok().as_deref()
            != Some(jj_lib::local_working_copy::LocalWorkingCopy::MANAGED_NAME.as_bytes())
        {
            return Ok(());
        }
        let _progress = self
            .settings()
            .progress()
            .stage("Waiting for owner workspace lock");
        let path = state.join("owner-command.lock");
        let lock_error = |err| user_error_with_message("Cannot lock owner workspace", err);
        *guard = Some(
            if let Some(cancel) = self.data.snapshot_cancel.borrow().as_ref() {
                loop {
                    if cancel.is_cancelled() {
                        return Err(user_error("Snapshot cancelled"));
                    }
                    if let Some(lock) =
                        jj_lib::lock::FileLock::try_lock(path.clone()).map_err(lock_error)?
                    {
                        break lock;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(8));
                }
            } else {
                jj_lib::lock::FileLock::lock(path).map_err(lock_error)?
            },
        );
        Ok(())
    }

    pub fn app(&self) -> &Command {
        &self.data.app
    }

    /// Canonical form of the current working directory path.
    ///
    /// A loaded `Workspace::workspace_root()` also returns a canonical path, so
    /// relative paths can be easily computed from these paths.
    pub fn cwd(&self) -> &Path {
        &self.data.cwd
    }

    pub fn string_args(&self) -> &Vec<String> {
        &self.data.string_args
    }

    pub fn matches(&self) -> &ArgMatches {
        &self.data.matches
    }

    pub fn global_args(&self) -> &GlobalArgs {
        &self.data.global_args
    }

    pub fn config_env(&self) -> &ConfigEnv {
        &self.data.config_env
    }

    /// Unprocessed (or unresolved) configuration data.
    ///
    /// Use this only if the unmodified config data is needed. For example, `kk
    /// config set` should use this to write updated data back to file.
    pub fn raw_config(&self) -> &RawConfig {
        &self.data.raw_config
    }

    /// Settings for the current command and workspace.
    ///
    /// This may be different from the settings for new workspace created by
    /// e.g. `kk init`. There may be conditional variables and repo config
    /// loaded for the cwd workspace.
    pub fn settings(&self) -> &UserSettings {
        &self.data.settings
    }

    /// Resolves configuration for new workspace located at the specified path.
    pub fn settings_for_new_workspace(
        &self,
        ui: &Ui,
        workspace_root: &Path,
    ) -> Result<(UserSettings, ConfigEnv), CommandError> {
        let repo_path = jj_lib::workspace::workspace_metadata_dir(workspace_root).join("repo");
        let repo_path = if repo_path.is_file() {
            self.new_workspace_loader_at(workspace_root)?
                .repo_path()
                .to_owned()
        } else {
            repo_path
        };
        self.settings_for_workspace_repository(ui, workspace_root, &repo_path)
    }

    pub(crate) fn tui_command_settings(&self, name: &str) -> Result<UserSettings, CommandError> {
        let mut env = self.data.config_env.clone();
        env.set_tui_command(name);
        let mut config = env.resolve_config(&self.data.raw_config)?;
        jj_lib::config::migrate(&mut config, &self.data.config_migrations)?;
        Ok(self.settings().with_new_config(config)?)
    }

    pub(crate) fn settings_for_workspace_repository(
        &self,
        ui: &Ui,
        workspace_root: &Path,
        repo_path: &Path,
    ) -> Result<(UserSettings, ConfigEnv), CommandError> {
        let mut config_env = self.data.config_env.clone();
        let mut raw_config = self.data.raw_config.clone();
        config_env.reset_repo_path(repo_path);
        config_env.reload_repo_config(ui, &mut raw_config)?;
        config_env.reset_workspace_path(workspace_root)?;
        config_env.reload_workspace_config(ui, &mut raw_config)?;
        let mut config = config_env.resolve_config(&raw_config)?;
        // No migration messages here, which would usually be emitted before.
        jj_lib::config::migrate(&mut config, &self.data.config_migrations)?;
        Ok((self.data.settings.with_new_config(config)?, config_env))
    }

    /// Loads text editor from the settings.
    pub fn text_editor(&self) -> Result<TextEditor, ConfigGetError> {
        TextEditor::from_settings(self.settings())
    }

    pub fn revset_extensions(&self) -> &Arc<RevsetExtensions> {
        &self.data.revset_extensions
    }

    /// Parses template of the given language into evaluation tree.
    ///
    /// This function also loads template aliases from the settings. Use
    /// `WorkspaceCommandHelper::parse_template()` if you've already
    /// instantiated the workspace helper.
    pub fn parse_template<'a, C, L>(
        &self,
        ui: &Ui,
        language: &L,
        template_text: &str,
    ) -> Result<TemplateRenderer<'a, C>, CommandError>
    where
        C: Clone + TemplateValue,
        L: TemplateLanguage<'a> + ?Sized,
    {
        let mut diagnostics = TemplateDiagnostics::new();
        let aliases = load_template_aliases(ui, self.settings().config())?;
        let template =
            template_builder::parse(language, &mut diagnostics, template_text, &aliases)?;
        print_parse_diagnostics(ui, "In template expression", &diagnostics)?;
        Ok(template)
    }

    /// Options for the [`WorkspaceCommandHelper`] derived from the global
    /// arguments.
    pub fn runner_options(&self) -> RunnerOptions {
        let global_args = self.global_args();
        RunnerOptions {
            ignore_working_copy: global_args.ignore_working_copy,
            integrate_operation: !global_args.no_integrate_operation,
            ignore_immutable: global_args.ignore_immutable,
            transaction_attributes: command_args_to_transaction_attribute(self.string_args()),
        }
    }

    pub fn workspace_loader(&self) -> Result<&dyn WorkspaceLoader, CommandError> {
        self.data
            .maybe_workspace_loader
            .as_deref()
            .map_err(Clone::clone)
    }

    fn new_workspace_loader_at(
        &self,
        workspace_root: &Path,
    ) -> Result<Box<dyn WorkspaceLoader>, CommandError> {
        self.data
            .workspace_loader_factory
            .create(workspace_root)
            .map_err(|err| map_workspace_load_error(err, None))
    }

    /// Loads workspace and repo, then snapshots the working copy if allowed.
    #[instrument(skip(self, ui))]
    pub async fn workspace_helper(&self, ui: &Ui) -> Result<WorkspaceCommandHelper, CommandError> {
        let (workspace_command, stats, _) = self.workspace_helper_with_stats(ui).await?;
        print_snapshot_stats(ui, &stats, workspace_command.env().path_converter())?;
        Ok(workspace_command)
    }

    /// Loads workspace and repo, then snapshots the working copy if allowed.
    /// Returns [`SnapshotStats`] and a bool indicating if a snapshot was taken.
    ///
    /// Note that unless you have a good reason not to do so, you should always
    /// call [`print_snapshot_stats`] with the [`SnapshotStats`] returned by
    /// this function to present possible untracked files to the user.
    #[instrument(skip(self, ui))]
    pub async fn workspace_helper_with_stats(
        &self,
        ui: &Ui,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats, bool), CommandError> {
        self.workspace_helper_with_stats_impl(ui, false).await
    }

    /// Snapshots without preparing presentation templates that this command never renders.
    pub(crate) async fn workspace_helper_for_snapshot(
        &self,
        ui: &Ui,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats, bool), CommandError> {
        self.workspace_helper_with_stats_impl(ui, true).await
    }

    async fn workspace_helper_with_stats_impl(
        &self,
        ui: &Ui,
        snapshot_only: bool,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats, bool), CommandError> {
        let workspace = self.load_workspace()?;
        let env = self.workspace_environment(ui, &workspace)?;
        let workspace_command = self
            .load_from_workspace_impl(ui, workspace, env, snapshot_only)
            .await?;
        self.snapshot_loaded_workspace(ui, workspace_command).await
    }

    pub(crate) async fn snapshot_loaded_workspace(
        &self,
        ui: &Ui,
        mut workspace_command: WorkspaceCommandHelper,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats, bool), CommandError> {
        if !self.is_working_copy_writable() {
            return Ok((workspace_command, SnapshotStats::default(), false));
        }

        let old_repo = workspace_command.repo().clone();
        let snapshot_config = workspace_command.load_snapshot_config(ui)?;
        let (workspace_command, stats) = match workspace_command
            .snapshot_working_copy(ui, &snapshot_config)
            .await
        {
            Ok(stats) => (workspace_command, stats),
            Err(err @ RunnerError::StaleWorkingCopy(_)) => {
                let auto_update_stale = workspace_command.settings().get_bool("snapshot.auto-update-stale")?;
                if !auto_update_stale {
                    return Err(err.into());
                }

                // We detected the working copy was stale and the client is configured to
                // auto-update-stale, so let's do that now. We need to do it up here, not at a
                // lower level (e.g. inside snapshot_working_copy()) to avoid recursive locking
                // of the working copy.
                let WorkspaceCommandHelper {
                    runner: WorkspaceOperationRunner { workspace, .. },
                    env,
                    ..
                } = workspace_command;
                self.recover_stale_working_copy_impl(ui, workspace, env)
                    .await?
            }
            Err(err) => return Err(err.into()),
        };

        let changed = old_repo.op_id() != workspace_command.repo().op_id();
        Ok((workspace_command, stats, changed))
    }

    /// Loads workspace and repo, but never snapshots the working copy. Most
    /// commands should use `workspace_helper()` instead.
    #[instrument(skip(self, ui))]
    pub async fn workspace_helper_no_snapshot(
        &self,
        ui: &Ui,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let workspace = self.load_workspace()?;
        let env = self.workspace_environment(ui, &workspace)?;
        self.load_from_workspace(ui, workspace, env).await
    }

    /// Loads an explicitly selected or unique operation without reconciling
    /// concurrent operations, snapshotting, or updating a stale workspace.
    pub async fn workspace_helper_readonly(
        &self,
        ui: &Ui,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let workspace = self.load_workspace_impl(true, false)?;
        self.workspace_helper_readonly_from(ui, workspace).await
    }

    /// Loads recorded repository state for an already locked workspace without
    /// reconciling operations or snapshotting files.
    pub(crate) async fn workspace_helper_readonly_from(
        &self,
        ui: &Ui,
        workspace: Workspace,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let env = self.workspace_environment(ui, &workspace)?;
        let loader = workspace.repo_loader();
        let operation = if let Some(op_str) = &self.data.global_args.at_operation {
            op_walk::resolve_op_for_load(loader, op_str).await?
        } else {
            let heads = loader.op_heads_store().get_op_heads().await?;
            let [head] = heads.as_slice() else {
                return Err(
                    user_error("This command requires a single operation head.").hinted(
                        "Reconcile operations with `kk status`, or use --at-operation if the \
                         command supports it.",
                    ),
                );
            };
            loader.load_operation(head).await?
        };
        let repo = loader.load_at_readonly(&operation).await?;
        WorkspaceCommandHelper::new(ui, workspace, repo, env, self.runner_options(), false)
    }

    async fn load_from_workspace(
        &self,
        ui: &Ui,
        workspace: Workspace,
        env: WorkspaceCommandEnvironment,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        self.load_from_workspace_impl(ui, workspace, env, false)
            .await
    }

    async fn load_from_workspace_impl(
        &self,
        ui: &Ui,
        workspace: Workspace,
        env: WorkspaceCommandEnvironment,
        snapshot_only: bool,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let op_head =
            self.resolve_operation(ui, workspace.repo_loader(), workspace.workspace_name())?;
        let repo = workspace.load_at(&op_head).await?;
        self.prepare_loaded_workspace(ui, workspace, repo, env, snapshot_only).await
    }

    pub(crate) async fn prepare_loaded_workspace(
        &self,
        ui: &Ui,
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
        mut env: WorkspaceCommandEnvironment,
        snapshot_only: bool,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        if let Err(err) = jj_frontend::revset_util::try_resolve_trunk_alias(
            repo.as_ref(),
            &env.revset_parse_context(),
        )
        .await
        {
            // The fallback can be builtin_trunk() if we're willing to support
            // inferred trunk forever. (#7990)
            let fallback = "root()";
            writeln!(
                ui.warning_default(),
                "Failed to resolve `revset-aliases.trunk()`: {err}"
            )?;
            writeln!(
                ui.warning_no_heading(),
                "The `trunk()` alias is temporarily set to `{fallback}`."
            )?;
            writeln!(
                ui.hint_default(),
                "Use `kk config edit --repo` to adjust the `trunk()` alias."
            )?;
            let base_env = Arc::make_mut(&mut env.base);
            base_env
                .revset_aliases_map_mut()
                .insert("trunk()", fallback, None)
                .expect("valid syntax");
            // Any warnings were already reported when the expressions were first
            // loaded, and the fallback can't add new ones.
            base_env.reload_revset_expressions(&mut WorkspaceEnvironmentDiagnostics::new())?;
        }
        let may_snapshot_working_copy = self.is_working_copy_writable();
        if snapshot_only {
            return WorkspaceCommandHelper::new_for_snapshot(
                workspace,
                repo,
                env,
                self.runner_options(),
                may_snapshot_working_copy,
            );
        }
        WorkspaceCommandHelper::new(
            ui,
            workspace,
            repo,
            env,
            self.runner_options(),
            may_snapshot_working_copy,
        )
    }

    pub fn get_working_copy_factory(&self) -> Result<&dyn WorkingCopyFactory, CommandError> {
        let loader = self.workspace_loader()?;

        // We convert StoreLoadError -> WorkspaceLoadError -> CommandError
        let factory: Result<_, WorkspaceLoadError> =
            get_working_copy_factory(loader, &self.data.working_copy_factories)
                .map_err(|e| e.into());
        let factory = factory.map_err(|err| {
            map_workspace_load_error(err, self.data.global_args.repository.as_deref())
        })?;
        Ok(factory)
    }

    /// Loads workspace for the current command.
    #[instrument(skip_all)]
    pub fn load_workspace(&self) -> Result<Workspace, CommandError> {
        self.load_workspace_impl(false, self.is_snapshot_import_command())
    }

    /// Loads workspace storage without permitting repository metadata writes.
    pub(crate) fn load_workspace_readonly(&self) -> Result<Workspace, CommandError> {
        self.load_workspace_impl(true, false)
    }

    /// Only after acquiring exclusive maintenance and verifying the request.
    pub(crate) fn load_workspace_for_fetch_recovery(&self) -> Result<Workspace, CommandError> {
        self.load_workspace_impl(false, true)
    }

    fn load_workspace_impl(
        &self,
        read_only: bool,
        allow_snapshot_recovery: bool,
    ) -> Result<Workspace, CommandError> {
        let loader = self.workspace_loader()?;
        self.lock_repository_impl(loader.repo_path(), read_only)?;
        #[cfg(feature = "git")]
        if read_only
            && std::fs::read_to_string(loader.repo_path().join("store/type"))
                .is_ok_and(|marker| marker.trim() == jj_lib::git_backend::GitBackend::MANAGED_NAME)
        {
            self.data
                .store_factories
                .owner_session_readonly(loader.repo_path())
                .map_err(|error| {
                    user_error_with_message("Cannot open read-only owner metadata", error)
                })?;
        }
        let workspace = if let Some(("shallow", args)) = self.data.matches.subcommand() {
            loader.load_for_shallow(
                &self.data.settings,
                &self.data.store_factories,
                &self.data.working_copy_factories,
                !args.get_flag("dry_run"),
            )
        } else if allow_snapshot_recovery {
            loader.load_for_snapshot_import(
                &self.data.settings,
                &self.data.store_factories,
                &self.data.working_copy_factories,
            )
        } else {
            loader.load(
                &self.data.settings,
                &self.data.store_factories,
                &self.data.working_copy_factories,
            )
        };
        workspace.map_err(|err| {
            map_workspace_load_error(err, self.data.global_args.repository.as_deref())
        })
    }

    /// Loads permanent submodule repository metadata before recreating a working copy.
    #[cfg(feature = "git")]
    pub(crate) fn load_submodule_repository(
        &self,
        settings: &UserSettings,
        path: &Path,
    ) -> Result<RepoLoader, CommandError> {
        self.lock_repository(path)?;
        self.data.store_factories.load_repo(settings, path).map_err(
            |err| {
                crate::command_error::user_error_with_message(
                    "Failed to load stored submodule repository",
                    err,
                )
            },
        )
    }

    /// Loads workspace located at the specified path.
    #[instrument(skip(self, settings))]
    pub fn load_workspace_at(
        &self,
        workspace_root: &Path,
        settings: &UserSettings,
    ) -> Result<Workspace, CommandError> {
        let loader = self.new_workspace_loader_at(workspace_root)?;
        self.lock_repository(loader.repo_path())?;
        let workspace = if let Some(("shallow", args)) = self.data.matches.subcommand() {
            loader.load_for_shallow(
                settings,
                &self.data.store_factories,
                &self.data.working_copy_factories,
                !args.get_flag("dry_run"),
            )
        } else if self.is_snapshot_import_command() {
            loader.load_for_snapshot_import(
                settings,
                &self.data.store_factories,
                &self.data.working_copy_factories,
            )
        } else {
            loader.load(
                settings,
                &self.data.store_factories,
                &self.data.working_copy_factories,
            )
        };
        workspace.map_err(|err| map_workspace_load_error(err, None))
    }

    /// Loads a repair target without following its possibly broken repo pointer.
    pub(crate) fn load_workspace_for_repair(
        &self,
        ui: &Ui,
        workspace_root: &Path,
        repo_path: &Path,
    ) -> Result<Workspace, CommandError> {
        self.lock_repository(repo_path)?;
        let (settings, _) =
            self.settings_for_workspace_repository(ui, workspace_root, repo_path)?;
        Workspace::load_for_repair(
            &settings,
            workspace_root,
            repo_path,
            &self.data.store_factories,
            &self.data.working_copy_factories,
        )
        .map_err(|err| {
            user_error_with_message(
                format!(
                    "Cannot load workspace metadata at '{}'.",
                    workspace_root.display(),
                ),
                err,
            )
        })
    }

    /// Note that unless you have a good reason not to do so, you should always
    /// call [`print_snapshot_stats`] with the [`SnapshotStats`] returned by
    /// this function to present possible untracked files to the user.
    pub async fn recover_stale_working_copy(
        &self,
        ui: &Ui,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats), CommandError> {
        let workspace = self.load_workspace()?;
        self.recover_stale_working_copy_from(ui, workspace).await
    }

    pub(crate) async fn recover_stale_working_copy_from(
        &self,
        ui: &Ui,
        workspace: Workspace,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats), CommandError> {
        let env = self.workspace_environment(ui, &workspace)?;
        self.recover_stale_working_copy_impl(ui, workspace, env)
            .await
    }

    async fn recover_stale_working_copy_impl(
        &self,
        ui: &Ui,
        workspace: Workspace,
        env: WorkspaceCommandEnvironment,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats), CommandError> {
        let op_id = workspace.working_copy().operation_id();
        match workspace.repo_loader().load_operation(op_id).await {
            Ok(op) => {
                // self.for_workable_repo(), but reuse loaded env.
                let repo = workspace.load_at(&op).await?;
                let options = self.runner_options();
                let may_snapshot_working_copy = !options.ignore_working_copy;
                let mut workspace_command = WorkspaceCommandHelper::new(
                    ui,
                    workspace,
                    repo,
                    env,
                    options,
                    may_snapshot_working_copy,
                )?;
                workspace_command.check_working_copy_writable()?;
                let snapshot_config = workspace_command.load_snapshot_config(ui)?;

                // Snapshot the current working copy on top of the last known working-copy
                // operation, then merge the divergent operations. The wc_commit_id of the
                // merged repo wouldn't change because the old one wins, but it's probably
                // fine if we picked the new wc_commit_id.
                let stale_stats = workspace_command
                    .snapshot_working_copy(ui, &snapshot_config)
                    .await?;

                let stale_wc_commit = workspace_command.get_wc_commit().await?.unwrap();

                let WorkspaceCommandHelper {
                    runner: WorkspaceOperationRunner { workspace, .. },
                    env,
                    ..
                } = workspace_command;
                let mut workspace_command = self.load_from_workspace(ui, workspace, env).await?;
                let repo = workspace_command.runner.user_repo.repo();
                let desired_wc_commit = workspace_command
                    .runner
                    .prepare_working_copy_mutation()
                    .await?;
                let mut locked_ws = workspace_command
                    .runner
                    .workspace
                    .start_working_copy_mutation()
                    .await?;
                match WorkingCopyFreshness::check_stale(
                    locked_ws.locked_wc(),
                    &desired_wc_commit,
                    repo,
                )
                .await?
                {
                    WorkingCopyFreshness::Fresh | WorkingCopyFreshness::Updated(_) => {
                        drop(locked_ws);
                        writeln!(
                            ui.status(),
                            "Attempted recovery, but the working copy is not stale."
                        )?;
                    }
                    WorkingCopyFreshness::WorkingCopyStale
                    | WorkingCopyFreshness::SiblingOperation => {
                        #[cfg(feature = "git")]
                        let mut submodule_checkout = {
                            drop(locked_ws);
                            crate::commands::submodule::protect_gitlinks(
                                &workspace_command,
                                &stale_wc_commit,
                                &desired_wc_commit,
                                &[],
                            )
                            .await?;
                            crate::commands::submodule::prepare_checkout(
                                ui,
                                &workspace_command,
                                Some(&stale_wc_commit),
                                &desired_wc_commit,
                                true,
                                false,
                            )
                            .await?
                        };
                        #[cfg(feature = "git")]
                        crate::commands::submodule::unload_before_checkout(
                            &workspace_command,
                            &mut submodule_checkout,
                        )
                        .await?;
                        #[cfg(feature = "git")]
                        let locked_ws = workspace_command
                            .runner
                            .workspace
                            .start_working_copy_mutation()
                            .await?;
                        let stats = update_stale_working_copy(
                            locked_ws,
                            workspace_command.runner.user_repo.repo().op_id().clone(),
                            &stale_wc_commit,
                            &desired_wc_commit,
                        )
                        .await?;
                        #[cfg(feature = "git")]
                        crate::commands::submodule::finish_checkout(
                            ui,
                            &mut workspace_command,
                            submodule_checkout,
                        )
                        .await?;
                        workspace_command
                            .print_updated_working_copy_stats(
                                ui,
                                Some(&stale_wc_commit),
                                &desired_wc_commit,
                                &stats,
                            )
                            .await?;
                        writeln!(
                            ui.status(),
                            "Updated working copy to fresh commit {}",
                            short_commit_hash(desired_wc_commit.id())
                        )?;
                    }
                }

                // Snapshot again after updating the stale working copy.
                let fresh_stats = workspace_command
                    .snapshot_working_copy(ui, &snapshot_config)
                    .await?;
                let merged_stats = {
                    let SnapshotStats {
                        mut untracked_paths,
                        mut invalid_utf8_paths,
                    } = stale_stats;
                    untracked_paths.extend(fresh_stats.untracked_paths);
                    invalid_utf8_paths.extend(fresh_stats.invalid_utf8_paths);
                    SnapshotStats {
                        untracked_paths,
                        invalid_utf8_paths,
                    }
                };
                Ok((workspace_command, merged_stats))
            }
            Err(e @ OpStoreError::ObjectNotFound { .. }) => {
                writeln!(
                    ui.status(),
                    "Failed to read working copy's current operation; attempting recovery. Error \
                     message from read attempt: {e}"
                )?;

                let mut workspace_command = self.load_from_workspace(ui, workspace, env).await?;
                let snapshot_config = workspace_command.load_snapshot_config(ui)?;
                let stats = workspace_command
                    .create_and_check_out_recovery_commit(ui, &snapshot_config)
                    .await?;
                Ok((workspace_command, stats))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Loads command environment for the given `workspace`.
    pub fn workspace_environment(
        &self,
        ui: &Ui,
        workspace: &Workspace,
    ) -> Result<WorkspaceCommandEnvironment, CommandError> {
        WorkspaceCommandEnvironment::new(ui, self, workspace)
    }

    /// Returns true if the working copy to be loaded is writable, and therefore
    /// should usually be snapshotted.
    pub fn is_working_copy_writable(&self) -> bool {
        self.is_at_head_operation() && !self.data.global_args.ignore_working_copy
    }

    /// Returns true if the current operation is considered to be the head.
    pub fn is_at_head_operation(&self) -> bool {
        // TODO: should we accept --at-op=<head_id> as the head op? or should we
        // make --at-op=@ imply --ignore-working-copy (i.e. not at the head.)
        matches!(
            self.data.global_args.at_operation.as_deref(),
            None | Some("@")
        )
    }

    /// Resolves the current operation from the command-line argument.
    ///
    /// If no `--at-operation` is specified, the head operations will be
    /// loaded. If there are multiple heads, they'll be merged.
    #[instrument(skip_all)]
    pub fn resolve_operation(
        &self,
        ui: &Ui,
        repo_loader: &RepoLoader,
        workspace_name: &WorkspaceName,
    ) -> Result<Operation, CommandError> {
        if let Some(op_str) = &self.data.global_args.at_operation {
            Ok(op_walk::resolve_op_for_load(repo_loader, op_str).block_on()?)
        } else {
            op_heads_store::resolve_op_heads(
                repo_loader.op_heads_store().as_ref(),
                repo_loader.op_store(),
                async |op_heads| {
                    writeln!(
                        ui.status(),
                        "Concurrent modification detected, resolving automatically.",
                    )?;
                    // TODO: It may be helpful to print each operation we're merging here
                    let transaction_description = "reconcile divergent operations";
                    merge_operations(
                        Some(ui),
                        repo_loader,
                        op_heads,
                        Some(workspace_name),
                        Some(transaction_description),
                        &self.data.string_args,
                    )
                    .await
                },
            )
            .block_on()
        }
    }

    /// Creates helper for the repo whose view is supposed to be in sync with
    /// the working copy. If `--ignore-working-copy` is not specified, the
    /// returned helper will attempt to update the working copy.
    #[instrument(skip_all)]
    pub fn for_workable_repo(
        &self,
        ui: &Ui,
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let env = self.workspace_environment(ui, &workspace)?;
        // No is_at_head_operation() check here because the repo isn't loaded at
        // the specified operation.
        let options = self.runner_options();
        let may_snapshot_working_copy = !options.ignore_working_copy;
        WorkspaceCommandHelper::new(ui, workspace, repo, env, options, may_snapshot_working_copy)
    }
}

/// If `operations` is empty returns the root operation, if it contains a single
/// entry returns that entry, otherwise merges the operations into a single
/// operation. If `ui` is set, reports the number of rebased descendants.
pub async fn merge_operations(
    ui: Option<&Ui>,
    repo_loader: &RepoLoader,
    operations: Vec<Operation>,
    workspace_name: Option<&WorkspaceName>,
    transaction_description: Option<&str>,
    command_args: &[String],
) -> Result<Operation, CommandError> {
    let transaction_attributes = command_args_to_transaction_attribute(command_args);
    let (merged_repo, num_rebased) = repo_loader
        .merge_operations(
            operations,
            workspace_name,
            transaction_description,
            transaction_attributes,
        )
        .await?;
    if let Some(ui) = ui
        && num_rebased > 0
    {
        writeln!(
            ui.status(),
            "Rebased {num_rebased} descendant commits onto commits rewritten by other operation.",
        )?;
    }
    Ok(merged_repo.operation().clone())
}

/// A advanceable bookmark to satisfy the "advance-bookmarks" feature.
///
/// This is a helper for `WorkspaceCommandTransaction`. It provides a
/// type-safe way to separate the work of checking whether a bookmark
/// can be advanced and actually advancing it. Advancing the bookmark
/// never fails, but can't be done until the new `CommitId` is
/// available. Splitting the work in this way also allows us to
/// identify eligible bookmarks without actually moving them and
/// return config errors to the user early.
pub struct AdvanceableBookmark {
    name: RefNameBuf,
    old_commit_id: CommitId,
}

/// Parses advance-bookmarks settings into matcher.
///
/// Settings are configured in the kk config.toml as lists of string matcher
/// expressions for enabled and disabled bookmarks. Example:
/// ```toml
/// [experimental-advance-branches]
/// # Enable the feature for all branches except "main".
/// enabled-branches = ["*"]
/// disabled-branches = ["main"]
/// ```
fn load_advance_bookmarks_matcher(
    ui: &Ui,
    settings: &UserSettings,
) -> Result<Option<StringMatcher>, CommandError> {
    let get_setting = |setting_key: &str| -> Result<Vec<String>, _> {
        let name = ConfigNamePathBuf::from_iter(["experimental-advance-branches", setting_key]);
        settings.get(&name)
    };
    // TODO: When we stabilize this feature, enabled/disabled patterns can be
    // combined into a single matcher expression.
    let enabled_names = get_setting("enabled-branches")?;
    let disabled_names = get_setting("disabled-branches")?;
    let enabled_expr = parse_union_name_patterns(ui, &enabled_names)?;
    let disabled_expr = parse_union_name_patterns(ui, &disabled_names)?;
    if enabled_names.is_empty() {
        Ok(None)
    } else {
        let expr = enabled_expr.intersection(disabled_expr.negated());
        Ok(Some(expr.to_matcher()))
    }
}

fn print_workspace_environment_diagnostics(
    ui: &Ui,
    diagnostics: &WorkspaceEnvironmentDiagnostics,
) -> io::Result<()> {
    let WorkspaceEnvironmentDiagnostics {
        immutable_heads,
        short_prefixes,
    } = diagnostics;
    print_parse_diagnostics(ui, "In `revset-aliases.immutable_heads()`", immutable_heads)?;
    print_parse_diagnostics(ui, "In `revsets.short-prefixes`", short_prefixes)?;
    Ok(())
}

/// [`WorkspaceEnvironment`] plus CLI-specific configuration such as templates.
pub struct WorkspaceCommandEnvironment {
    base: Arc<WorkspaceEnvironment>,
    command: CommandHelper,
    template_aliases_map: TemplateAliasesMap,
}

#[cfg(feature = "git")]
pub(crate) fn base_ignores_for_workspace(
    command: &CommandHelper,
    workspace_root: &Path,
    store: &Store,
) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
    base_ignores_for_workspace_with_home(command.config_env().home_dir(), workspace_root, store)
}

#[cfg(feature = "git")]
pub(crate) fn git_excludes_file_path(
    home_dir: Option<&Path>,
    workspace_root: &Path,
    config: &gix::config::File,
) -> Option<PathBuf> {
    fn xdg_config_home() -> Option<PathBuf> {
        if let Ok(x) = std::env::var("XDG_CONFIG_HOME")
            && !x.is_empty()
        {
            return Some(PathBuf::from(x));
        }
        etcetera::home_dir().ok().map(|home| home.join(".config"))
    }

    // TODO: maybe use path() and interpolate(), which can process non-utf-8
    // path on Unix.
    if let Some(value) = config.string("core.excludesFile") {
        let path = str::from_utf8(&value)
            .ok()
            .map(|value| jj_lib::file_util::expand_home_path(value, home_dir))?;
        // The configured path is usually absolute, but if it's relative,
        // the "git" command would read the file at the work-tree directory.
        Some(workspace_root.join(path))
    } else {
        xdg_config_home().map(|x| x.join("git").join("ignore"))
    }
}

#[cfg(feature = "git")]
pub(crate) fn base_ignores_for_workspace_with_home(
    home_dir: Option<&Path>,
    workspace_root: &Path,
    store: &Store,
) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
    let mut git_ignores = GitIgnoreFile::empty();
    if let Ok(git_backend) = jj_lib::git::get_git_backend(store) {
        let git_repo = git_backend.git_repo();
        if let Some(excludes_file_path) =
            git_excludes_file_path(home_dir, workspace_root, &git_repo.config_snapshot())
        {
            git_ignores = git_ignores.chain_with_file(RepoPath::root(), excludes_file_path)?;
        }
    } else if let Ok(git_config) = gix::config::File::from_globals()
        && let Some(excludes_file_path) =
            git_excludes_file_path(home_dir, workspace_root, &git_config)
    {
        git_ignores = git_ignores.chain_with_file(RepoPath::root(), excludes_file_path)?;
    }
    Ok(git_ignores)
}

impl WorkspaceCommandEnvironment {
    #[instrument(skip_all)]
    fn new(ui: &Ui, command: &CommandHelper, workspace: &Workspace) -> Result<Self, CommandError> {
        let settings = workspace.settings();
        let fileset_aliases_map = load_fileset_aliases(ui, settings.config())?;
        let revset_aliases_map = load_revset_aliases(ui, settings.config())?;
        let template_aliases_map = load_template_aliases(ui, settings.config())?;
        let mut diagnostics = WorkspaceEnvironmentDiagnostics::new();
        let result = WorkspaceEnvironment::new(
            &mut diagnostics,
            workspace,
            command.cwd(),
            command.revset_extensions().clone(),
            fileset_aliases_map,
            revset_aliases_map,
        );
        print_workspace_environment_diagnostics(ui, &diagnostics)?;
        let base = result?;
        Ok(Self {
            base: Arc::new(base),
            command: command.clone(),
            template_aliases_map,
        })
    }

    pub(crate) fn path_converter(&self) -> &RepoPathUiConverter {
        self.base.path_converter()
    }

    pub(crate) fn cwd(&self) -> &Path {
        self.base.cwd()
    }

    pub fn workspace_root(&self) -> &Path {
        self.base.workspace_root()
    }

    pub fn workspace_name(&self) -> &WorkspaceName {
        self.base.workspace_name()
    }

    /// Parsing context for fileset expressions specified by command arguments.
    pub(crate) fn fileset_parse_context(&self) -> FilesetParseContext<'_> {
        self.base.fileset_parse_context()
    }

    /// Parsing context for fileset expressions loaded from config files.
    pub(crate) fn fileset_parse_context_for_config(&self) -> FilesetParseContext<'_> {
        self.base.fileset_parse_context_for_config()
    }

    pub(crate) fn revset_parse_context(&self) -> RevsetParseContext<'_> {
        self.base.revset_parse_context()
    }

    /// Creates fresh new context which manages cache of short commit/change ID
    /// prefixes. New context should be created per repo view (or operation.)
    pub fn new_id_prefix_context(&self) -> IdPrefixContext {
        self.base.new_id_prefix_context()
    }

    /// User-configured expression defining the immutable set.
    pub fn immutable_expression(&self) -> Arc<UserRevsetExpression> {
        self.base.immutable_expression()
    }

    /// User-configured expression defining the heads of the immutable set.
    pub fn immutable_heads_expression(&self) -> &Arc<UserRevsetExpression> {
        self.base.immutable_heads_expression()
    }

    /// User-configured conflict marker style for materializing conflicts
    pub fn conflict_marker_style(&self) -> ConflictMarkerStyle {
        self.base.conflict_marker_style()
    }

    pub fn auto_tracking_matcher(&self, ui: &Ui) -> Result<Box<dyn Matcher>, CommandError> {
        let mut diagnostics = FilesetDiagnostics::new();
        let pattern = self.base.settings().get_string("snapshot.auto-track")?;
        let context = self.fileset_parse_context_for_config();
        let expression = fileset::parse(&mut diagnostics, &pattern, &context)?;
        print_parse_diagnostics(ui, "In `snapshot.auto-track`", &diagnostics)?;
        Ok(expression.to_matcher())
    }

    pub fn snapshot_options_with_start_tracking_matcher<'a>(
        &self,
        store: &Store,
        start_tracking_matcher: &'a dyn Matcher,
    ) -> Result<SnapshotOptions<'a>, CommandError> {
        Ok(SnapshotOptions {
            cancelled: None,
            submodule_updates: &[],
            base_ignores: self.base_ignores(store)?,
            progress: None,
            start_tracking_matcher,
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: self.max_new_file_size()?,
        })
    }

    /// Size limit for new files to be tracked by snapshots, from
    /// `snapshot.max-new-file-size`.
    pub fn max_new_file_size(&self) -> Result<u64, ConfigGetError> {
        let HumanByteSize(max_new_file_size) = self
            .base
            .settings()
            .get_value_with("snapshot.max-new-file-size", TryInto::try_into)?;
        if max_new_file_size == 0 {
            Ok(u64::MAX)
        } else {
            Ok(max_new_file_size)
        }
    }

    #[cfg(not(feature = "git"))]
    pub fn base_ignores(&self, _store: &Store) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
        Ok(GitIgnoreFile::empty())
    }

    #[cfg(feature = "git")]
    #[instrument(skip_all)]
    pub fn base_ignores(&self, store: &Store) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
        base_ignores_for_workspace(&self.command, self.workspace_root(), store)
    }

    pub fn template_aliases_map(&self) -> &TemplateAliasesMap {
        &self.template_aliases_map
    }

    /// Parses template that is validated by `WorkspaceCommandHelper::new()`.
    fn reparse_valid_template<'a, C, L>(
        &self,
        language: &L,
        template_text: &str,
    ) -> TemplateRenderer<'a, C>
    where
        C: Clone + TemplateValue,
        L: TemplateLanguage<'a> + ?Sized,
    {
        template_builder::parse(
            language,
            &mut TemplateDiagnostics::new(),
            template_text,
            &self.template_aliases_map,
        )
        .expect("parse error should be confined by WorkspaceCommandHelper::new()")
    }

    /// Parses template of the given language into evaluation tree.
    pub fn parse_template<'a, C, L>(
        &self,
        ui: &Ui,
        language: &L,
        template_text: &str,
    ) -> Result<TemplateRenderer<'a, C>, CommandError>
    where
        C: Clone + TemplateValue,
        L: TemplateLanguage<'a> + ?Sized,
    {
        let mut diagnostics = TemplateDiagnostics::new();
        let template = template_builder::parse(
            language,
            &mut diagnostics,
            template_text,
            &self.template_aliases_map,
        )?;
        print_parse_diagnostics(ui, "In template expression", &diagnostics)?;
        Ok(template)
    }

    pub fn resolve_immutable_expression(
        &self,
        repo: &dyn Repo,
        ignore_immutable: bool,
    ) -> Result<Arc<jj_lib::revset::ResolvedRevsetExpression>, RunnerError> {
        self.base
            .resolve_immutable_expression(repo, ignore_immutable).block_on()
    }

    /// Creates commit template language environment for this workspace and the
    /// given `repo`.
    pub fn commit_template_language<'a>(
        &'a self,
        repo: &'a dyn Repo,
        id_prefix_context: &'a IdPrefixContext,
    ) -> CommitTemplateLanguage<'a> {
        CommitTemplateLanguage::new(
            repo,
            self.path_converter(),
            self.workspace_name(),
            self.revset_parse_context(),
            id_prefix_context,
            self.immutable_expression(),
            self.conflict_marker_style(),
            &self.command.data.commit_template_extensions,
        )
    }

    pub fn operation_template_extensions(&self) -> &[Arc<dyn OperationTemplateLanguageExtension>] {
        &self.command.data.operation_template_extensions
    }
}

/// Parses template of the given language into evaluation tree and checks
/// whether it is corresponds to a `json(...)` or `... ++ json(...) ++ ...`
/// template. Emitting a warning about `ui.log-word-wrap` possibly mangling
/// the output if so.
///
/// Note that this assumes that `ui.log-word-wrap` is enabled, only use it
/// in contexts where this is true.
pub fn check_json_word_wrap_mangling(
    ui: &Ui,
    env: &WorkspaceCommandEnvironment,
    template_text: &str,
) -> Result<(), CommandError> {
    let node = template_parser::parse(template_text, &env.template_aliases_map)?;
    if template_parser::contains_top_level_json_call(&node.kind) {
        writeln!(
            ui.warning_default(),
            "Using `json` with `ui.log-word-wrap=true` may wrap its output, which might not be \
             desired",
        )?;
    }
    Ok(())
}

/// Prints [`RunnerEvent`]s for the CLI.
struct CliRunnerEventHandler<'a> {
    ui: &'a Ui,
    reporter: WorkspaceReporter<'a>,
}

impl<'a> CliRunnerEventHandler<'a> {
    fn new(
        ui: &'a Ui,
        env: &'a WorkspaceCommandEnvironment,
        commit_summary_template_text: &'a str,
    ) -> Self {
        Self {
            ui,
            reporter: WorkspaceReporter {
                env,
                commit_summary_template_text,
            },
        }
    }

    async fn print_event(&self, event: RunnerEvent) -> Result<(), CommandError> {
        let ui = self.ui;
        match event {
            RunnerEvent::NothingChanged => writeln!(ui.status(), "Nothing changed.")?,
            RunnerEvent::DescendantsRebased {
                num_rebased,
                reason,
            } => match reason {
                RebaseReason::RewrittenCommits => {
                    writeln!(ui.status(), "Rebased {num_rebased} descendant commits.")?;
                }
                RebaseReason::RewrittenInGit => writeln!(
                    ui.status(),
                    "Rebased {num_rebased} descendant commits off of commits rewritten from Git."
                )?,
                RebaseReason::WorkingCopySnapshot => writeln!(
                    ui.status(),
                    "Rebased {num_rebased} descendant commits onto updated working copy."
                )?,
            },
            RunnerEvent::OperationLeftUnpublished { op_id, is_snapshot } => {
                let kind = if is_snapshot {
                    "Snapshot operation"
                } else {
                    "Operation"
                };
                writeln!(
                    ui.status(),
                    "{kind} left uncommitted because --no-integrate-operation was requested: {}",
                    short_operation_hash(&op_id)
                )?;
            }
            RunnerEvent::SnapshotOnImmutableWorkingCopy { new_wc_commit: _ } => writeln!(
                ui.warning_default(),
                "The working-copy commit is immutable; a new commit has been created on top of it.",
            )?,
            RunnerEvent::WorkingCopyBecameImmutable { new_wc_commit: _ } => writeln!(
                ui.warning_default(),
                "The working-copy commit became immutable; a new commit has been created on top \
                 of it.",
            )?,
            RunnerEvent::WorkingCopyUpdated {
                repo,
                old_commit,
                new_commit,
                stats,
            } => {
                self.reporter
                    .print_updated_working_copy_stats(
                        ui,
                        repo.repo().as_ref(),
                        repo.id_prefix_context(),
                        old_commit.as_ref(),
                        &new_commit,
                        &stats,
                    )
                    .await?;
            }
            RunnerEvent::TransactionFinished { old_repo, new_repo, workspace_removal_expected } => {
                self.reporter
                    .report_repo_changes(
                        ui,
                        &old_repo,
                        new_repo.repo(),
                        new_repo.id_prefix_context(),
                        workspace_removal_expected,
                    )
                    .await?;
            }
            RunnerEvent::UserIdentityNotConfigured {
                missing_name,
                missing_email,
            } => {
                let not_configured_msg = match (missing_name, missing_email) {
                    (true, true) => "Name and email not configured.",
                    (true, false) => "Name not configured.",
                    (false, true) => "Email not configured.",
                    (false, false) => return Ok(()),
                };
                writeln!(
                    ui.warning_default(),
                    "{not_configured_msg} Until configured, your commits will be created with the \
                     empty identity, and can't be pushed to remotes."
                )?;
                writeln!(ui.hint_default(), "To configure, run:")?;
                if missing_name {
                    writeln!(
                        ui.hint_no_heading(),
                        r#"  kk config set --user user.name "Some One""#
                    )?;
                }
                if missing_email {
                    writeln!(
                        ui.hint_no_heading(),
                        r#"  kk config set --user user.email "someone@example.com""#
                    )?;
                }
            }
            #[cfg(feature = "git")]
            RunnerEvent::JjConflictFilesInWorkingCopy => {
                writeln!(
                    ui.warning_default(),
                    "The working copy contains '.jjconflict' files. These files are used by `jj` \
                     internally and should not be present in the working copy."
                )?;
                writeln!(
                    ui.hint_default(),
                    "You may have used a regular `git` command to check out a conflicted commit."
                )?;
                writeln!(
                    ui.hint_default(),
                    "You can use `jj abandon` to discard the working copy changes."
                )?;
            }
            #[cfg(feature = "git")]
            RunnerEvent::GitHeadImported { first_import } => {
                if first_import {
                    // Don't print verbose message on initial checkout.
                } else {
                    writeln!(
                        ui.status(),
                        "Reset the working copy parent to the new Git HEAD."
                    )?;
                }
            }
            #[cfg(feature = "git")]
            RunnerEvent::GitRefsImported(stats) => {
                crate::git_util::print_git_import_stats_summary(ui, &stats)?;
            }
            #[cfg(feature = "git")]
            RunnerEvent::GitRefsImportFinished => writeln!(
                ui.status(),
                "Done importing changes from the underlying Git repo."
            )?,
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl RunnerEventHandler for CliRunnerEventHandler<'_> {
    async fn event(
        &mut self,
        event: RunnerEvent,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.print_event(event)
            .await
            .map_err(|err| CliEventHandlerError(err).into())
    }

    fn snapshot_progress(&self) -> Option<Box<SnapshotProgress<'_>>> {
        let progress = crate::progress::snapshot_progress(self.ui)?;
        Some(Box::new(progress))
    }
}

/// [`CommandError`] from the CLI's handling of a [`RunnerEvent`]. It's
/// converted back to the original error when the [`RunnerError`] is converted
/// to a [`CommandError`].
#[derive(Debug)]
pub(crate) struct CliEventHandlerError(pub(crate) CommandError);

impl fmt::Display for CliEventHandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0.error, f)
    }
}

impl std::error::Error for CliEventHandlerError {}

/// Runs the operations that commands (or other user interfaces) perform on a
/// workspace before and after modifying the repo: snapshotting the working
/// copy, importing from and exporting to Git, finishing transactions, and
/// updating the working copy.
pub struct WorkspaceOperationRunner {
    workspace: Workspace,
    user_repo: ReadonlyUserRepo,
    env: Arc<WorkspaceEnvironment>,
    options: RunnerOptions,
    /// Whether to snapshot changes from the working copy and Git refs.
    may_snapshot_working_copy: bool,
    /// Whether to export changes back to the working copy and Git refs.
    may_update_working_copy: bool,
}

impl WorkspaceOperationRunner {
    /// Creates a runner for `workspace` with `repo` loaded. If
    /// `may_snapshot_working_copy` is false, the working copy will be neither
    /// snapshotted nor updated.
    pub fn new(
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
        env: Arc<WorkspaceEnvironment>,
        options: RunnerOptions,
        may_snapshot_working_copy: bool,
    ) -> Self {
        let may_update_working_copy = may_snapshot_working_copy && options.integrate_operation;
        Self {
            workspace,
            user_repo: ReadonlyUserRepo::new(repo, env.new_id_prefix_context()),
            env,
            options,
            may_snapshot_working_copy,
            may_update_working_copy,
        }
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn repo(&self) -> &Arc<ReadonlyRepo> {
        self.user_repo.repo()
    }

    pub fn env(&self) -> &Arc<WorkspaceEnvironment> {
        &self.env
    }

    pub fn options(&self) -> &RunnerOptions {
        &self.options
    }

    fn workspace_name(&self) -> &WorkspaceName {
        self.workspace.workspace_name()
    }

    fn workspace_root(&self) -> &Path {
        self.workspace.workspace_root()
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.workspace.settings()
    }

    /// Starts a transaction on the current repo, with this workspace's name
    /// and the operation attributes from [`RunnerOptions`].
    fn start_transaction(&self) -> Transaction {
        self.options
            .start_transaction(self.user_repo.repo(), self.workspace.workspace_name())
    }

    /// Rebases descendants of rewritten commits, except those that are
    /// immutable.
    async fn rebase_mutable_descendants(&self, tx: &mut Transaction) -> Result<usize, RunnerError> {
        rebase_mutable_descendants(&self.env, &self.options, tx).await
    }

    pub fn check_working_copy_writable(&self) -> Result<(), RunnerError> {
        if self.may_update_working_copy {
            Ok(())
        } else {
            let reason = if self.options.ignore_working_copy {
                WorkingCopyNotWritableReason::IgnoringWorkingCopy
            } else if !self.options.integrate_operation {
                WorkingCopyNotWritableReason::NotIntegratingOperations
            } else {
                WorkingCopyNotWritableReason::NotAtHeadOperation
            };
            Err(RunnerError::WorkingCopyNotWritable(reason))
        }
    }

    async fn prepare_working_copy_mutation(&self) -> Result<Commit, RunnerError> {
        self.check_working_copy_writable()?;
        self.get_wc_commit()
            .await?
            .ok_or(RunnerError::NothingCheckedOut)
    }

    pub async fn start_working_copy_mutation(
        &mut self,
    ) -> Result<(LockedWorkspace<'_>, Commit), RunnerError> {
        let wc_commit = self.prepare_working_copy_mutation().await?;
        let mut locked_ws = self.workspace.start_working_copy_mutation().await?;
        if wc_commit.tree().tree_ids_and_labels()
            != locked_ws.locked_wc().old_tree().tree_ids_and_labels()
        {
            return Err(RunnerError::ConcurrentWorkingCopyOperation);
        }
        Ok((locked_ws, wc_commit))
    }

    fn get_wc_commit_id(&self) -> Option<&CommitId> {
        self.repo().view().get_wc_commit_id(self.workspace_name())
    }

    async fn get_wc_commit(&self) -> BackendResult<Option<Commit>> {
        if let Some(id) = self.get_wc_commit_id() {
            let commit = self.repo().store().get_commit_async(id).await?;
            Ok(Some(commit))
        } else {
            Ok(None)
        }
    }

    #[instrument(skip_all)]
    async fn snapshot_working_copy(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
        locked_wc: Box<dyn LockedWorkingCopy>,
        cancel: Option<Arc<SnapshotCancellation>>,
        #[cfg(feature = "git")] submodule_owner_scope: Option<jj_lib::metadata::MetadataScope>,
        #[cfg(feature = "git")] snapshotted_submodules: &mut BTreeMap<RepoPathBuf, CommitId>,
        #[cfg(feature = "git")] snapshot: (Vec<crate::commands::submodule::SubmoduleObservation>, jj_lib::submodule::SubmoduleStates),
    ) -> Result<SnapshotStats, RunnerError> {
        assert!(self.may_snapshot_working_copy);
        #[cfg(feature = "git")]
        let (submodule_observations, mut submodule_states) = snapshot;
        #[cfg(feature = "git")]
        let submodule_root = self.workspace_root().to_owned();
        let workspace_name = self.workspace_name().to_owned();
        let repo = self.repo().clone();
        let options = config.snapshot_options();

        // Compare working-copy tree and operation with repo's, and reload as needed.
        let mut locked_ws = LockedWorkspace::new(&mut self.workspace, locked_wc);

        let Some((repo, wc_commit)) =
            handle_stale_working_copy(locked_ws.locked_wc(), repo, &workspace_name).await?
        else {
            // If the workspace has been deleted, it's unclear what to do, so we just skip
            // committing the working copy.
            return Ok(SnapshotStats::default());
        };

        if !Arc::ptr_eq(self.user_repo.repo(), &repo) {
            self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
        }
        #[cfg(feature = "git")]
        let mut submodule_updates = Vec::new();
        #[cfg(feature = "git")]
        let mut submodule_states_changed = false;
        #[cfg(feature = "git")]
        for observation in submodule_observations {
            let value = wc_commit
                .tree()
                .path_value(&observation.path)
                .await
                ?;
            if matches!(value.as_normal(), Some(TreeValue::GitSubmodule(id)) if *id == observation.expected)
            {
                snapshotted_submodules
                    .insert(observation.path.clone(), observation.actual.clone());
                if let Some(mut state) = submodule_states
                    .modules
                    .get_mut(observation.path.as_internal_file_string())
                {
                    if state.observed_change.as_ref() != Some(&observation.change_id) {
                        state.observed_change = Some(observation.change_id);
                        submodule_states_changed = true;
                    }
                    if observation.actual != observation.expected {
                        state.recorded = Some(observation.actual.hex());
                        submodule_states_changed = true;
                    }
                }

                if observation.actual != observation.expected {
                    submodule_updates.push((observation.path, observation.actual));
                }
            }
        }
        let (new_tree, stats) = {
            let mut options = options;
            #[cfg(feature = "git")]
            {
                options.submodule_updates = &submodule_updates;
            }
            let progress = event_handler.snapshot_progress();
            options.progress = progress.as_deref();
            if let Some(cancel) = cancel {
                let check = || cancel.is_cancelled();
                options.cancelled = Some(&check);
                options.check_cancelled()?;
                // Only interrupt collection. Publication and working-copy
                // finalization run to completion once they have started.
                let result = tokio::select! {
                    biased;
                    () = cancel.wake.notified() => {
                        return Err(jj_lib::working_copy::SnapshotError::Cancelled.into());
                    }
                    result = locked_ws.locked_wc().snapshot(&options) => result?,
                };
                options.check_cancelled()?;
                result
            } else {
                locked_ws.locked_wc().snapshot(&options).await?
            }
        };
        if new_tree.tree_ids_and_labels() != wc_commit.tree().tree_ids_and_labels() {
            let mut tx = self
                .options
                .start_transaction(self.user_repo.repo(), &workspace_name);
            tx.set_is_snapshot(true);
            let immutable_expr = self
                .env
                .resolve_immutable_expression(tx.repo(), self.options.ignore_immutable)
                .await?;
            let wc_immutable = !immutable_expr
                .intersection(&RevsetExpression::commit(wc_commit.id().clone()))
                .evaluate(tx.repo())?
                .is_empty()
                .await?;
            let mut_repo = tx.repo_mut();
            let new_wc_commit;
            if wc_immutable || !wc_commit.missing_parent_ids()?.is_empty() {
                new_wc_commit = mut_repo
                    .new_commit(vec![wc_commit.id().clone()], new_tree.clone())
                    .write()
                    .await?;
                if wc_immutable {
                event_handler
                    .event(RunnerEvent::SnapshotOnImmutableWorkingCopy {
                        new_wc_commit: new_wc_commit.clone(),
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
                }
            } else {
                new_wc_commit = mut_repo
                    .rewrite_commit(&wc_commit)
                    .await
                    .set_tree(new_tree.clone())
                    .write()
                    .await?;
            }
            mut_repo.set_wc_commit(workspace_name.clone(), new_wc_commit.id().clone())?;

            // Rebase descendants
            let num_rebased = mut_repo.rebase_descendants().await?;
            if num_rebased > 0 {
                event_handler
                    .event(RunnerEvent::DescendantsRebased {
                        num_rebased,
                        reason: RebaseReason::WorkingCopySnapshot,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }


            let repo = self
                .options
                .maybe_commit_transaction(tx, "snapshot working copy")
                .await?;
            self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
            if !self.options.integrate_operation {
                event_handler
                    .event(RunnerEvent::OperationLeftUnpublished {
                        op_id: self.user_repo.repo().op_id().clone(),
                        is_snapshot: true,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
        }


        if self.options.integrate_operation {
            #[cfg(feature = "git")]
            if submodule_states_changed {
                match &submodule_owner_scope { Some(scope) => submodule_states.save_managed(scope), None => submodule_states.save(&submodule_root) }
                    .map_err(|err| RunnerError::EventHandling(Box::new(CliEventHandlerError(err.into()))))?;
            }
            locked_ws
                .finish(self.user_repo.repo().op_id().clone())
                .await?;
        }
        Ok(stats)
    }

}

/// Provides utilities for writing a command that works on a [`Workspace`]
/// (which most commands do).
pub struct WorkspaceCommandHelper {
    runner: WorkspaceOperationRunner,
    env: WorkspaceCommandEnvironment,
    // TODO: Parsed template can be cached if it doesn't capture 'repo lifetime
    commit_summary_template_text: String,
    op_summary_template_text: String,
    #[cfg(feature = "git")]
    snapshotted_submodules: BTreeMap<RepoPathBuf, CommitId>,
    #[cfg(all(feature = "git", feature = "watchman"))]
    pub(crate) shared_watchman_query:
        Option<Arc<crate::commands::submodule::snapshot::SharedQuery>>,
}

impl WorkspaceCommandHelper {
    #[instrument(skip_all)]
    fn new(
        ui: &Ui,
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
        env: WorkspaceCommandEnvironment,
        options: RunnerOptions,
        may_snapshot_working_copy: bool,
    ) -> Result<Self, CommandError> {
        let helper =
            Self::new_for_snapshot(workspace, repo, env, options, may_snapshot_working_copy)?;
        // Parse summary templates before commands that may display them.
        helper.parse_operation_template(ui, &helper.op_summary_template_text)?;
        {
            let language = helper.commit_template_language();
            let language = match helper.env.command.matches().subcommand_name() {
                Some("diff" | "log" | "show") => language.for_summary_validation(),
                _ => language,
            };
            helper.parse_template::<Commit, _>(
                ui,
                &language,
                &helper.commit_summary_template_text,
            )?;
            helper.parse_template::<Commit, _>(ui, &language, SHORT_CHANGE_ID_TEMPLATE_TEXT)?;
        }
        Ok(helper)
    }

    /// Snapshot-only children never render summary templates. Keep their
    /// construction independent of presentation and its revision queries.
    fn new_for_snapshot(
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
        env: WorkspaceCommandEnvironment,
        options: RunnerOptions,
        may_snapshot_working_copy: bool,
    ) -> Result<Self, CommandError> {
        let settings = workspace.settings();
        let commit_summary_template_text = settings.get_string("templates.commit_summary")?;
        let op_summary_template_text = settings.get_string("templates.op_summary")?;
        let runner = WorkspaceOperationRunner::new(
            workspace,
            repo,
            env.base.clone(),
            options,
            may_snapshot_working_copy,
        );
        let helper = Self {
            runner,
            env,
            commit_summary_template_text,
            op_summary_template_text,
            #[cfg(feature = "git")]
            snapshotted_submodules: BTreeMap::new(),
            #[cfg(all(feature = "git", feature = "watchman"))]
            shared_watchman_query: None,
        };
        Ok(helper)
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.runner.settings()
    }

    pub fn check_working_copy_writable(&self) -> Result<(), RunnerError> {
        self.runner.check_working_copy_writable()
    }

    pub async fn start_working_copy_mutation(
        &mut self,
    ) -> Result<(LockedWorkspace<'_>, Commit), RunnerError> {
        self.runner.start_working_copy_mutation().await
    }

    pub fn get_wc_commit_id(&self) -> Option<&CommitId> {
        self.runner.get_wc_commit_id()
    }

    pub async fn get_wc_commit(&self) -> BackendResult<Option<Commit>> {
        self.runner.get_wc_commit().await
    }

    /// Snapshots the working copy without importing from Git, printing events
    /// to `ui`. See [`WorkspaceOperationRunner::snapshot_working_copy()`].
    async fn snapshot_working_copy(
        &mut self,
        ui: &Ui,
        config: &SnapshotConfig,
    ) -> Result<SnapshotStats, RunnerError> {
        #[cfg(all(feature = "git", feature = "watchman"))]
        let owner = self.shared_watchman_query.is_none();
        let mut result = self.snapshot_working_copy_inner(ui, config).await;
        #[cfg(all(feature = "git", feature = "watchman"))]
        if let Ok(stats) = &result
            && (!stats.untracked_paths.is_empty() || !stats.invalid_utf8_paths.is_empty())
            && let Some(query) = &self.shared_watchman_query
        {
            query.mark_incomplete();
        }
        #[cfg(all(feature = "git", feature = "watchman"))]
        if owner
            && let Some(query) = self.shared_watchman_query.take()
            && result.is_ok()
        {
            query.publish(self).await;
        }
        if let Some(metadata) = self.workspace().repo_loader().owner_metadata() {
            if result.is_ok() {
                if metadata.has_pending_changes()
                    && let Err(err) = metadata.commit()
                {
                    result = Err(RunnerError::EventHandling(Box::new(CliEventHandlerError(
                        user_error_with_message("Failed to publish owner metadata", err),
                    ))));
                }
            } else {
                metadata.abort();
            }
        }
        result
    }

    async fn snapshot_working_copy_inner(
        &mut self,
        ui: &Ui,
        config: &SnapshotConfig,
    ) -> Result<SnapshotStats, RunnerError> {
        #[cfg(feature = "git")]
        self.snapshotted_submodules.clear();
        #[cfg(feature = "git")]
        let task = crate::commands::submodule::prepare_submodule_observation(self)
            .await
            .map_err(|err| RunnerError::EventHandling(Box::new(CliEventHandlerError(err))))?;
        #[cfg(all(feature = "git", feature = "watchman"))]
        if self.shared_watchman_query.is_none() && task.requires_shared_watchman_query() {
            self.shared_watchman_query =
                crate::commands::submodule::snapshot::SharedQuery::start(self).await;
        }
        #[cfg(all(feature = "git", feature = "watchman"))]
        if let Some(query) = &self.shared_watchman_query {
            query.prepare(self).await;
        }
        #[cfg(feature = "git")]
        let scope = crate::commands::submodule::owner_scope(self).map_err(|err| RunnerError::EventHandling(Box::new(CliEventHandlerError(err))))?;
        let locked_wc = self.runner.workspace.working_copy().start_mutation().await?;
        #[cfg(feature = "git")]
        let snapshot = crate::commands::submodule::finish_submodule_observation(task, ui, self)
            .await
            .map_err(|err| RunnerError::EventHandling(Box::new(CliEventHandlerError(err))))?;
        let cancel = self.env.command.data.snapshot_cancel.borrow().clone();
        let mut event_handler =
            CliRunnerEventHandler::new(ui, &self.env, &self.commit_summary_template_text);
        let stats = self.runner
            .snapshot_working_copy(&mut event_handler, config, locked_wc, cancel, #[cfg(feature = "git")] scope, #[cfg(feature = "git")] &mut self.snapshotted_submodules, #[cfg(feature = "git")] snapshot)
            .await?;
        #[cfg(all(feature = "git", feature = "watchman"))]
        if self.runner.options.integrate_operation && let Some(query) = &self.shared_watchman_query {
            query.mark_snapshotted(self.workspace_root());
        }
        Ok(stats)
    }

    async fn finish_transaction(
        &mut self,
        ui: &Ui,
        mut tx: Transaction,
        description: impl Into<String>,
        options: FinishWorkspaceTransactionOptions,
    ) -> Result<CheckoutStats, CommandError> {
        let FinishWorkspaceTransactionOptions { checkout_requested, restore_cached_modules, gitlinks_only, owner_moves, owner_targets, sync_module_paths, require_current, workspace_removal_expected } = options;
        if !tx.repo().has_changes() {
            CliRunnerEventHandler::new(ui, &self.env, &self.commit_summary_template_text)
                .event(RunnerEvent::NothingChanged)
                .await
                .map_err(RunnerError::EventHandling)?;
            return Ok(CheckoutStats::default());
        }
        let num_rebased = self.runner.rebase_mutable_descendants(&mut tx).await?;
        if num_rebased > 0 {
            CliRunnerEventHandler::new(ui, &self.env, &self.commit_summary_template_text)
                .event(RunnerEvent::DescendantsRebased {
                    num_rebased,
                    reason: RebaseReason::RewrittenCommits,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }
        let old_repo = tx.base_repo().clone();

        let maybe_old_wc_commit = old_repo
            .view()
            .get_wc_commit_id(self.workspace_name())
            .map(|commit_id| tx.base_repo().store().get_commit(commit_id))
            .transpose()?;
        let maybe_new_wc_commit = tx
            .repo()
            .view()
            .get_wc_commit_id(self.workspace_name())
            .map(|commit_id| tx.repo().store().get_commit(commit_id))
            .transpose()?;
        // Create a new mutable working-copy commit to reduce unintended states.
        // This isn't strictly required for correctness, so symbol resolution
        // failures can be ignored. snapshot_working_copy() ensures that the
        // working-copy commit is mutable.
        let maybe_new_wc_commit = if let Some(wc_commit) = &maybe_new_wc_commit
            && let Ok(immutable_expr) = self.runner
                .env
                .resolve_immutable_expression(tx.repo(), self.runner.options.ignore_immutable)
                .await
            && !immutable_expr
                .intersection(&RevsetExpression::commit(wc_commit.id().clone()))
                .evaluate(tx.repo())?
                .is_empty()
                .await?
        {
            let new_wc_commit = tx
                .repo_mut()
                .new_commit(vec![wc_commit.id().clone()], wc_commit.tree())
                .write()
                .await?;
            tx.repo_mut()
                .set_wc_commit(self.workspace_name().to_owned(), new_wc_commit.id().clone())?;
            CliRunnerEventHandler::new(ui, &self.env, &self.commit_summary_template_text)
                .event(RunnerEvent::WorkingCopyBecameImmutable {
                    new_wc_commit: new_wc_commit.clone(),
                })
                .await
                .map_err(RunnerError::EventHandling)?;
            Some(new_wc_commit)
        } else {
            maybe_new_wc_commit
        };


        #[cfg(feature = "git")]
        if self.runner.may_update_working_copy
            && !gitlinks_only
            && let (Some(old), Some(new)) = (&maybe_old_wc_commit, &maybe_new_wc_commit)
        {
            crate::commands::submodule::protect_gitlinks(self, old, new, &owner_moves).await?;
        }

        #[cfg(feature = "git")]
        let mut submodule_checkout = if self.runner.may_update_working_copy
            && sync_module_paths.is_none()
            && !(gitlinks_only && self.workspace().repo_loader().owner_metadata().is_some())
            && let Some(new) = &maybe_new_wc_commit
        {
            let force = (checkout_requested
                && maybe_old_wc_commit
                    .as_ref()
                    .is_none_or(|old| old.id() != new.id()))
                || maybe_old_wc_commit
                    .as_ref()
                    .is_none_or(|old| old.change_id() != new.change_id());
            Some(
                crate::commands::submodule::prepare_checkout(
                    ui,
                    self,
                    maybe_old_wc_commit.as_ref(),
                    new,
                    force,
                    restore_cached_modules,
                )
                .await?,
            )
        } else {
            None
        };

        #[cfg(feature = "git")]
        if !owner_moves.is_empty() || !owner_targets.is_empty() {
            if self.workspace().repo_loader().owner_metadata().is_none() {
                return Err(internal_error(
                    "Module directory moves require owner metadata",
                ));
            }
            submodule_checkout
                .as_mut()
                .ok_or_else(|| {
                    internal_error("Module directory moves require a working-copy checkout")
                })?
                .extend_owner_updates(owner_moves, owner_targets);
        }
        let repo = self.runner
            .options
            .maybe_commit_transaction_checked(tx, description, require_current)
            .await?;
        self.runner.user_repo = ReadonlyUserRepo::new(repo, self.runner.env.new_id_prefix_context());

        // Update working copy before reporting repo changes, so that
        // potential errors while reporting changes (broken pipe, etc)
        // don't leave the working copy in a stale state.
        let mut checkout_stats = CheckoutStats::default();
        if self.runner.may_update_working_copy {
            if let Some(new_commit) = &maybe_new_wc_commit {
                #[cfg(feature = "git")]
                if let Some(paths) = &sync_module_paths {
                    // Retire old placements only after the new workspace revision is published.
                    crate::commands::submodule::sync_checkout::reconcile_managed(
                        self, new_commit, paths,
                    )
                    .await
                    .map_err(user_error)?;
                    submodule_checkout = Some(
                        crate::commands::submodule::prepare_checkout(
                            ui,
                            self,
                            maybe_old_wc_commit.as_ref(),
                            new_commit,
                            true,
                            restore_cached_modules,
                        )
                        .await?,
                    );
                }
                #[cfg(feature = "git")]
                if let Some(checkout) = &mut submodule_checkout {
                    crate::commands::submodule::unload_before_checkout(self, checkout).await?;
                }

                // A path restore can replace files without requesting a revision switch.
                #[cfg(all(feature = "git", feature = "watchman"))]
                let coverage = if let Some(checkout) = &submodule_checkout
                    && maybe_old_wc_commit
                        .as_ref()
                        .is_some_and(|old| old.tree_ids() != new_commit.tree_ids())
                {
                    crate::commands::submodule::snapshot::CheckoutCoverage::capture(self, checkout)
                } else {
                    None
                };
                checkout_stats = update_working_copy(
                    self.runner.user_repo.repo(),
                    &mut self.runner.workspace,
                    maybe_old_wc_commit.as_ref(),
                    new_commit,
                )
                .await?;
                CliRunnerEventHandler::new(ui, &self.env, &self.commit_summary_template_text)
                    .event(RunnerEvent::WorkingCopyUpdated {
                        repo: self.runner.user_repo.clone(),
                        old_commit: maybe_old_wc_commit.clone(),
                        new_commit: new_commit.clone(),
                        stats: checkout_stats.clone(),
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
                #[cfg(feature = "git")]
                if let Some(checkout) = submodule_checkout {
                    crate::commands::submodule::finish_checkout(ui, self, checkout).await?;
                }

                #[cfg(all(feature = "git", feature = "watchman"))]
                if let Some(coverage) = coverage
                    && checkout_stats.updated_files > 0
                    && checkout_stats.skipped_files == 0
                    && checkout_stats.added_files == 0
                    && checkout_stats.removed_files == 0
                {
                    let _ = coverage.publish(self).await;
                }
            } else {
                // It seems the workspace was deleted, so we shouldn't try to
                // update it.
            }
        }

        CliRunnerEventHandler::new(ui, &self.env, &self.commit_summary_template_text)
            .event(RunnerEvent::TransactionFinished {
                workspace_removal_expected,
                old_repo,
                new_repo: self.runner.user_repo.clone(),
            })
            .await
            .map_err(RunnerError::EventHandling)?;

        if !self.runner.options.integrate_operation {
            CliRunnerEventHandler::new(ui, &self.env, &self.commit_summary_template_text)
                .event(RunnerEvent::OperationLeftUnpublished {
                    op_id: self.repo().op_id().clone(),
                    is_snapshot: false,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }

        let settings = self.settings();
        let missing_name = settings.user_name().is_empty();
        let missing_email = settings.user_email().is_empty();
        if missing_name || missing_email {
            CliRunnerEventHandler::new(ui, &self.env, &self.commit_summary_template_text)
                .event(RunnerEvent::UserIdentityNotConfigured {
                    missing_name,
                    missing_email,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }
        Ok(checkout_stats)
    }

    /// Snapshots the working copy if allowed, and synchronizes Git refs if the
    /// working copy is colocated with Git.
    #[instrument(skip_all)]
    pub async fn maybe_snapshot(&mut self, ui: &Ui) -> Result<(), CommandError> {
        self.maybe_snapshot_with_base_ignores(ui).await?;
        Ok(())
    }

    pub(crate) async fn maybe_snapshot_with_base_ignores(
        &mut self,
        ui: &Ui,
    ) -> Result<Option<Arc<GitIgnoreFile>>, CommandError> {
        if !self.runner.may_snapshot_working_copy {
            return Ok(None);
        }
        let config = self.load_snapshot_config(ui)?;
        let stats = self
            .snapshot_working_copy(ui, &config)
            .await?;
        print_snapshot_stats(ui, &stats, self.env().path_converter())?;
        Ok(Some(config.base_ignores))
    }

    pub fn repo(&self) -> &Arc<ReadonlyRepo> {
        self.runner.user_repo.repo()
    }

    pub fn repo_path(&self) -> &Path {
        self.runner.workspace.repo_path()
    }

    pub fn workspace(&self) -> &Workspace {
        &self.runner.workspace
    }

    pub fn working_copy(&self) -> &dyn WorkingCopy {
        self.runner.workspace.working_copy()
    }

    #[cfg(feature = "git")]
    pub(crate) fn command_helper(&self) -> &CommandHelper {
        &self.env.command
    }

    #[cfg(feature = "git")]
    pub(crate) fn snapshotted_submodule(&self, path: &RepoPathBuf) -> Option<&CommitId> {
        self.snapshotted_submodules.get(path)
    }

    #[cfg(feature = "git")]
    pub(crate) fn clear_snapshotted_submodules(&mut self) {
        self.snapshotted_submodules.clear();
    }

    #[cfg(feature = "git")]
    pub(crate) async fn child_workspace_helper(
        &self,
        ui: &Ui,
        root: &Path,
    ) -> Result<Self, CommandError> {
        let command = &self.env.command;
        let (settings, _) = command.settings_for_new_workspace(ui, root)?;
        let workspace = command.load_workspace_at(root, &settings)?;
        let env = command.workspace_environment(ui, &workspace)?;
        self.child_workspace_helper_from_workspace(ui, root, workspace, env, None, false)
            .await
    }

    #[cfg(feature = "git")]
    pub(crate) async fn child_workspace_helper_from_workspace(
        &self,
        ui: &Ui,
        root: &Path,
        workspace: Workspace,
        env: WorkspaceCommandEnvironment,
        loaded_repo: Option<Arc<ReadonlyRepo>>,
        snapshot_only: bool,
    ) -> Result<Self, CommandError> {
        if workspace.workspace_root() != root
            || (workspace.repo_path() != workspace.metadata_dir().join("repo")
                && !workspace
                    .repo_path()
                    .starts_with(jj_lib::submodule::storage_directory(self.workspace_root())?))
        {
            return Err(user_error(
                "Submodules require an internal kk repository owned by this workspace.",
            ));
        }
        let repo = if let Some(repo) = loaded_repo {
            repo
        } else if self.runner.may_snapshot_working_copy {
            workspace.repo_loader().load_at_head(None).await?
        } else {
            // Read-only parent commands must not reconcile child operation heads.
            let operation = workspace
                .repo_loader()
                .load_operation(workspace.working_copy().operation_id())
                .await?;
            workspace.repo_loader().load_at(&operation).await?
        };
        let options = self.env.command.runner_options();
        #[cfg_attr(not(feature = "watchman"), expect(unused_mut))]
        let mut child = if snapshot_only {
            Self::new_for_snapshot(
                workspace,
                repo,
                env,
                options,
                self.runner.may_snapshot_working_copy,
            )?
        } else {
            Self::new(
                ui,
                workspace,
                repo,
                env,
                options,
                self.runner.may_snapshot_working_copy,
            )?
        };
        #[cfg(feature = "watchman")]
        if snapshot_only {
            child.shared_watchman_query = self.shared_watchman_query.clone();
        }
        Ok(child)
    }

    #[cfg(feature = "git")]
    pub(crate) async fn child_workspace_helper_readonly(
        &self,
        ui: &Ui,
        root: &Path,
    ) -> Result<Self, CommandError> {
        let command = &self.env.command;
        let (settings, _) = command.settings_for_new_workspace(ui, root)?;
        let workspace = command.load_workspace_at(root, &settings)?;
        if workspace.workspace_root() != root
            || (workspace.repo_path() != workspace.metadata_dir().join("repo")
                && !workspace
                    .repo_path()
                    .starts_with(jj_lib::submodule::storage_directory(self.workspace_root())?))
        {
            return Err(user_error(
                "Submodules require an internal kk repository owned by this workspace.",
            ));
        }

        let operation = workspace
            .repo_loader()
            .load_operation(workspace.working_copy().operation_id())
            .await?;
        let repo = workspace.repo_loader().load_at(&operation).await?;
        let mut child = command.for_workable_repo(ui, workspace, repo)?;
        child.runner.may_snapshot_working_copy = false;
        Ok(child)
    }

    #[cfg(feature = "git")]
    pub(crate) async fn check_out_submodule(
        &mut self,
        commit: &Commit,
    ) -> Result<(), CommandError> {
        self.check_working_copy_writable()?;
        let old = self.runner.prepare_working_copy_mutation().await?;
        let mut tx = self.repo().start_transaction();
        tx.repo_mut().add_head(commit).await?;
        tx.repo_mut()
            .edit(self.workspace_name().to_owned(), commit)
            .await?;
        tx.repo_mut().rebase_descendants().await?;
        let repo = tx.commit("check out submodule commit").await?;
        let stats = self.runner
            .workspace
            .check_out(repo.op_id().clone(), Some(&old.tree()), commit)
            .await
            .map_err(|err| {
                crate::command_error::user_error_with_message("Failed to check out submodule", err)
            })?;
        self.runner.user_repo = ReadonlyUserRepo::new(repo, self.runner.env.new_id_prefix_context());
        if stats.skipped_files != 0 {
            return Err(user_error(
                "Submodule checkout was blocked by existing files. Resolve them and retry the \
                 checkout.",
            ));
        }
        Ok(())
    }

    #[cfg(feature = "git")]
    pub(crate) async fn recheck_out_submodules(
        &mut self,
        ui: &Ui,
        commit: &Commit,
    ) -> Result<(), CommandError> {
        if !self.runner.may_update_working_copy {
            return Ok(());
        }

        let mut checkout = crate::commands::submodule::prepare_checkout(
            ui,
            self,
            Some(commit),
            commit,
            true,
            false,
        )
        .await?;
        crate::commands::submodule::unload_before_checkout(self, &mut checkout).await?;
        crate::commands::submodule::finish_checkout(ui, self, checkout).await
    }

    pub fn env(&self) -> &WorkspaceCommandEnvironment {
        &self.env
    }

    async fn create_and_check_out_recovery_commit(
        &mut self,
        ui: &Ui,
        snapshot_config: &SnapshotConfig,
    ) -> Result<SnapshotStats, CommandError> {
        self.check_working_copy_writable()?;

        let workspace_name = self.workspace_name().to_owned();
        let mut locked_ws = self.runner.workspace.start_working_copy_mutation().await?;
        let (repo, new_commit) = workspace::create_and_check_out_recovery_commit(
            locked_ws.locked_wc(),
            self.runner.user_repo.repo(),
            workspace_name,
            "RECOVERY COMMIT FROM `kk workspace update-stale`

This commit contains changes that were written to the working copy by an
operation that was subsequently lost (or was at least unavailable when you ran
`kk workspace update-stale`). Because the operation was lost, we don't know
what the parent commits are supposed to be. That means that the diff compared
to the current parents may contain changes from multiple commits.
",
        )
        .await?;

        writeln!(
            ui.status(),
            "Created and checked out recovery commit {}",
            short_commit_hash(new_commit.id())
        )?;
        locked_ws.finish(repo.op_id().clone()).await?;
        self.runner.user_repo =
            ReadonlyUserRepo::new(repo, self.runner.env.new_id_prefix_context());

        let stats = self.snapshot_working_copy(ui, snapshot_config).await?;
        Ok(stats)
    }

    pub fn workspace_root(&self) -> &Path {
        self.runner.workspace.workspace_root()
    }

    pub fn workspace_name(&self) -> &WorkspaceName {
        self.runner.workspace.workspace_name()
    }

    pub fn format_file_path(&self, file: &RepoPath) -> String {
        self.path_converter().format_file_path(file)
    }

    /// Parses a path relative to cwd into a RepoPath, which is relative to the
    /// workspace root.
    pub fn parse_file_path(&self, input: &str) -> Result<RepoPathBuf, UiPathParseError> {
        self.path_converter().parse_file_path(input)
    }

    /// Parses the given strings as file patterns.
    pub fn parse_file_patterns(
        &self,
        ui: &Ui,
        values: &[String],
    ) -> Result<FilesetExpression, CommandError> {
        // TODO: This function might be superseded by parse_union_filesets(),
        // but it would be weird if parse_union_*() had a special case for the
        // empty arguments.
        if values.is_empty() {
            Ok(FilesetExpression::all())
        } else {
            self.parse_union_filesets(ui, values)
        }
    }

    /// Parses the given fileset expressions and concatenates them all.
    pub fn parse_union_filesets(
        &self,
        ui: &Ui,
        file_args: &[String], // TODO: introduce FileArg newtype?
    ) -> Result<FilesetExpression, CommandError> {
        let mut diagnostics = FilesetDiagnostics::new();
        let context = self.env.fileset_parse_context();
        let expressions: Vec<_> = file_args
            .iter()
            .map(|arg| fileset::parse_maybe_bare(&mut diagnostics, arg, &context))
            .try_collect()?;
        print_parse_diagnostics(ui, "In fileset expression", &diagnostics)?;
        Ok(FilesetExpression::union_all(expressions))
    }

    /// Loads configuration needed by [`Self::snapshot_working_copy()`].
    fn load_snapshot_config(&self, ui: &Ui) -> Result<SnapshotConfig, CommandError> {
        let auto_tracking_matcher = self.env.auto_tracking_matcher(ui)?;
        let base_ignores = self.base_ignores()?;
        let max_new_file_size = self.env.max_new_file_size()?;
        Ok(SnapshotConfig {
            auto_tracking_matcher,
            base_ignores,
            max_new_file_size,
        })
    }

    pub fn snapshot_options_with_start_tracking_matcher<'a>(
        &self,
        start_tracking_matcher: &'a dyn Matcher,
    ) -> Result<SnapshotOptions<'a>, CommandError> {
        self.env.snapshot_options_with_start_tracking_matcher(
            self.repo().store(),
            start_tracking_matcher,
        )
    }

    pub(crate) fn path_converter(&self) -> &RepoPathUiConverter {
        self.env.path_converter()
    }

    pub fn base_ignores(&self) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
        self.env.base_ignores(self.repo().store())
    }

    /// Creates textual diff renderer of the specified `formats`.
    pub fn diff_renderer(&self, formats: Vec<DiffFormat>) -> DiffRenderer<'_> {
        DiffRenderer::new(
            self.repo().as_ref(),
            self.path_converter(),
            self.env.conflict_marker_style(),
            formats,
        )
    }

    /// Loads textual diff renderer from the settings and command arguments.
    pub fn diff_renderer_for(
        &self,
        args: &DiffFormatArgs,
    ) -> Result<DiffRenderer<'_>, CommandError> {
        let formats = diff_util::diff_formats_for(self.settings(), args)?;
        Ok(self.diff_renderer(formats))
    }

    /// Loads textual diff renderer from the settings and log-like command
    /// arguments. Returns `Ok(None)` if there are no command arguments that
    /// enable patch output.
    pub fn diff_renderer_for_log(
        &self,
        args: &DiffFormatArgs,
        patch: bool,
    ) -> Result<Option<DiffRenderer<'_>>, CommandError> {
        let formats = diff_util::diff_formats_for_log(self.settings(), args, patch)?;
        Ok((!formats.is_empty()).then(|| self.diff_renderer(formats)))
    }

    /// Loads diff editor from the settings.
    ///
    /// If the `tool_name` isn't specified, the default editor will be returned.
    pub fn diff_editor(
        &self,
        ui: &Ui,
        tool_name: Option<&str>,
    ) -> Result<DiffEditor, CommandError> {
        let base_ignores = self.base_ignores()?;
        let conflict_marker_style = self.env.conflict_marker_style();
        if let Some(name) = tool_name {
            Ok(DiffEditor::with_name(
                name,
                self.settings(),
                base_ignores,
                conflict_marker_style,
            )?)
        } else {
            Ok(DiffEditor::from_settings(
                ui,
                self.settings(),
                base_ignores,
                conflict_marker_style,
            )?)
        }
    }

    /// Conditionally loads diff editor from the settings.
    ///
    /// If the `tool_name` is specified, interactive session is implied.
    pub fn diff_selector(
        &self,
        ui: &Ui,
        tool_name: Option<&str>,
        force_interactive: bool,
    ) -> Result<DiffSelector, CommandError> {
        if tool_name.is_some() || force_interactive {
            Ok(DiffSelector::Interactive(self.diff_editor(ui, tool_name)?))
        } else {
            Ok(DiffSelector::NonInteractive)
        }
    }

    /// Loads 3-way merge editor from the settings.
    ///
    /// If the `tool_name` isn't specified, the default editor will be returned.
    pub fn merge_editor(
        &self,
        ui: &Ui,
        tool_name: Option<&str>,
    ) -> Result<MergeEditor, MergeToolConfigError> {
        let conflict_marker_style = self.env.conflict_marker_style();
        if let Some(name) = tool_name {
            MergeEditor::with_name(
                name,
                self.settings(),
                self.path_converter().clone(),
                conflict_marker_style,
            )
        } else {
            MergeEditor::from_settings(
                ui,
                self.settings(),
                self.path_converter().clone(),
                conflict_marker_style,
            )
        }
    }

    /// Loads text editor from the settings.
    pub fn text_editor(&self) -> Result<TextEditor, ConfigGetError> {
        TextEditor::from_settings(self.settings())
    }

    pub fn resolve_single_op(&self, op_str: &str) -> Result<Operation, OpsetEvaluationError> {
        op_walk::resolve_op_with_repo(self.repo(), op_str).block_on()
    }

    /// Resolves a revset to a single revision. Returns an error if the revset
    /// is empty or has multiple revisions.
    pub async fn resolve_single_rev(
        &self,
        ui: &Ui,
        revision_arg: &RevisionArg,
    ) -> Result<Commit, CommandError> {
        let expression = self.parse_revset(ui, revision_arg)?;
        revset_util::evaluate_revset_to_single_commit(&expression)
            .await
            .map_err(|err| {
                err.to_command_error(revision_arg.as_ref(), &self.commit_summary_template())
            })
    }

    /// Evaluates revset expressions to set of commit IDs. The
    /// returned set preserves the order of the input expressions.
    pub async fn resolve_revsets_ordered(
        &self,
        ui: &Ui,
        revision_args: &[RevisionArg],
    ) -> Result<IndexSet<CommitId>, CommandError> {
        let mut all_commits = IndexSet::new();
        for revision_arg in revision_args {
            let expression = self.parse_revset(ui, revision_arg)?;
            let mut stream = expression.evaluate_to_commit_ids().await?;
            while let Some(commit_id) = stream.try_next().await? {
                all_commits.insert(commit_id);
            }
        }
        Ok(all_commits)
    }

    /// Evaluates revset expressions to non-empty set of commit IDs. The
    /// returned set preserves the order of the input expressions.
    pub async fn resolve_some_revsets(
        &self,
        ui: &Ui,
        revision_args: &[RevisionArg],
    ) -> Result<IndexSet<CommitId>, CommandError> {
        let all_commits = self.resolve_revsets_ordered(ui, revision_args).await?;
        if all_commits.is_empty() {
            Err(user_error("Empty revision set"))
        } else {
            Ok(all_commits)
        }
    }

    pub fn parse_revset(
        &self,
        ui: &Ui,
        revision_arg: &RevisionArg,
    ) -> Result<RevsetExpressionEvaluator<'_>, CommandError> {
        let mut diagnostics = RevsetDiagnostics::new();
        let context = self.env.revset_parse_context();
        let expression = revset::parse(&mut diagnostics, revision_arg.as_ref(), &context)?;
        print_parse_diagnostics(ui, "In revset expression", &diagnostics)?;
        Ok(self.attach_revset_evaluator(expression))
    }

    /// Parses the given revset expressions and concatenates them all.
    pub fn parse_union_revsets(
        &self,
        ui: &Ui,
        revision_args: &[RevisionArg],
    ) -> Result<RevsetExpressionEvaluator<'_>, CommandError> {
        let mut diagnostics = RevsetDiagnostics::new();
        let context = self.env.revset_parse_context();
        let expressions: Vec<_> = revision_args
            .iter()
            .map(|arg| revset::parse(&mut diagnostics, arg.as_ref(), &context))
            .try_collect()?;
        print_parse_diagnostics(ui, "In revset expression", &diagnostics)?;
        let expression = RevsetExpression::union_all(&expressions);
        Ok(self.attach_revset_evaluator(expression))
    }

    pub fn attach_revset_evaluator(
        &self,
        expression: Arc<UserRevsetExpression>,
    ) -> RevsetExpressionEvaluator<'_> {
        RevsetExpressionEvaluator::new(
            self.repo().as_ref(),
            self.env.command.revset_extensions().clone(),
            self.id_prefix_context(),
            expression,
        )
    }

    pub fn id_prefix_context(&self) -> &IdPrefixContext {
        self.runner.user_repo.id_prefix_context()
    }

    /// Adds hyperlink overrides for `jj arrange`, since they do not work in the
    /// TUI.
    ///
    /// See <https://github.com/ratatui/ansi-to-tui/issues/82> and the comment
    /// in `cli/src/commands/arrange.rs`. This method should be removed once the
    /// issue is fixed.
    pub fn add_hyperlink_template_overrides_for_arrange(&mut self) {
        self.env
            .template_aliases_map
            .insert("hyperlink(url, text, fallback)", "fallback", None)
            .expect("literal template alias declaration should be valid");
        // Always use the text instead of the URL. If a user doesn't like this
        // and wants the URL to show instead, then they should use the
        // 3-argument version with `fallback`.
        self.env
            .template_aliases_map
            .insert("hyperlink(url, text)", "text", None)
            .expect("literal template alias declaration should be valid");
    }

    /// Parses template of the given language into evaluation tree.
    pub fn parse_template<'a, C, L>(
        &self,
        ui: &Ui,
        language: &L,
        template_text: &str,
    ) -> Result<TemplateRenderer<'a, C>, CommandError>
    where
        C: Clone + TemplateValue,
        L: TemplateLanguage<'a> + ?Sized,
    {
        self.env.parse_template(ui, language, template_text)
    }

    /// Parses commit template into evaluation tree.
    pub fn parse_commit_template(
        &self,
        ui: &Ui,
        template_text: &str,
    ) -> Result<TemplateRenderer<'_, Commit>, CommandError> {
        let language = self.commit_template_language();
        self.parse_template(ui, &language, template_text)
    }

    /// Parses commit template into evaluation tree.
    pub fn parse_operation_template(
        &self,
        ui: &Ui,
        template_text: &str,
    ) -> Result<TemplateRenderer<'_, Operation>, CommandError> {
        let language = self.operation_template_language();
        self.parse_template(ui, &language, template_text)
    }

    /// Creates commit template language environment for this workspace.
    pub fn commit_template_language(&self) -> CommitTemplateLanguage<'_> {
        self.env
            .commit_template_language(self.repo().as_ref(), self.id_prefix_context())
    }

    /// Creates operation template language environment for this workspace.
    pub fn operation_template_language(&self) -> OperationTemplateLanguage {
        OperationTemplateLanguage::new(
            self.runner.workspace.repo_loader(),
            Some(self.repo().op_id()),
            self.env.cwd(),
            self.env.operation_template_extensions(),
        )
    }

    /// Template for one-line summary of a commit.
    pub fn commit_summary_template(&self) -> TemplateRenderer<'_, Commit> {
        let language = self.commit_template_language();
        self.env
            .reparse_valid_template(&language, &self.commit_summary_template_text)
            .labeled(["commit"])
    }

    /// Template for one-line summary of an operation.
    pub fn operation_summary_template(&self) -> TemplateRenderer<'_, Operation> {
        let language = self.operation_template_language();
        self.env
            .reparse_valid_template(&language, &self.op_summary_template_text)
            .labeled(["operation"])
    }

    pub fn short_change_id_template(&self) -> TemplateRenderer<'_, Commit> {
        let language = self.commit_template_language();
        self.env
            .reparse_valid_template(&language, SHORT_CHANGE_ID_TEMPLATE_TEXT)
            .labeled(["commit"])
    }

    /// Returns one-line summary of the given `commit`.
    ///
    /// Use `write_commit_summary()` to get colorized output. Use
    /// `commit_summary_template()` if you have many commits to process.
    pub fn format_commit_summary(&self, commit: &Commit) -> String {
        let output = self.commit_summary_template().format_plain_text(commit);
        output.into_string_lossy()
    }

    /// Writes one-line summary of the given `commit`.
    ///
    /// Use `commit_summary_template()` if you have many commits to process.
    #[instrument(skip_all)]
    pub fn write_commit_summary(
        &self,
        formatter: &mut dyn Formatter,
        commit: &Commit,
    ) -> std::io::Result<()> {
        self.commit_summary_template().format(commit, formatter)
    }

    pub async fn check_rewritable<'a>(
        &self,
        commits: impl IntoIterator<Item = &'a CommitId>,
    ) -> Result<(), CommandError> {
        let commit_ids = commits.into_iter().cloned().collect_vec();
        let to_rewrite_expr = RevsetExpression::commits(commit_ids);
        self.check_rewritable_expr(&to_rewrite_expr).await
    }

    pub async fn check_rewritable_expr(
        &self,
        to_rewrite_expr: &Arc<ResolvedRevsetExpression>,
    ) -> Result<(), CommandError> {
        let repo = self.repo().as_ref();
        let mut selected = to_rewrite_expr.clone().evaluate(repo)?.stream();
        while let Some(id) = selected.try_next().await? {
            repo.store()
                .get_commit_async(&id)
                .await?
                .require_complete_parents()?;
        }
        self.check_immutable_expr(to_rewrite_expr).await
    }

    /// Checks immutability after the caller has checked parent availability.
    pub(crate) async fn check_immutable_expr(
        &self,
        to_rewrite_expr: &Arc<ResolvedRevsetExpression>,
    ) -> Result<(), CommandError> {
        let repo = self.repo().as_ref();
        let immutable_expr = self
            .env
            .base
            .resolve_immutable_expression(repo, self.runner.options.ignore_immutable)
            .await?;
        let Some(commit_id) = immutable_expr
            .intersection(to_rewrite_expr)
            .evaluate(repo)?
            .stream()
            .try_next()
            .await?
        else {
            return Ok(());
        };
        let error = if &commit_id == repo.store().root_commit_id() {
            user_error(format!("The root commit {commit_id:.12} is immutable"))
        } else {
            let mut error = user_error(format!("Commit {commit_id:.12} is immutable"));
            let commit = repo.store().get_commit_async(&commit_id).await?;
            error.add_formatted_hint_with(|formatter| {
                write!(formatter, "Could not modify commit: ")?;
                self.write_commit_summary(formatter, &commit)?;
                Ok(())
            });
            error.add_hint("Immutable commits are used to protect shared history.");
            error.add_hint(indoc::indoc! {"
                For more information, see:
                      - https://docs.jj-vcs.dev/latest/config/#set-of-immutable-commits
                      - `kk help -k config`, \"Set of immutable commits\""});

            let (lower_bound, upper_bound) = immutable_expr
                .intersection(&to_rewrite_expr.descendants())
                .evaluate(repo)?
                .count_estimate()
                .await?;
            let exact = upper_bound == Some(lower_bound);
            let or_more = if exact { "" } else { " or more" };
            error.add_hint(format!(
                "This operation would rewrite {lower_bound}{or_more} immutable commits."
            ));

            error
        };
        Err(error)
    }

    fn reporter(&self) -> WorkspaceReporter<'_> {
        WorkspaceReporter {
            env: &self.env,
            commit_summary_template_text: &self.commit_summary_template_text,
        }
    }

    async fn print_updated_working_copy_stats(
        &self,
        ui: &Ui,
        maybe_old_commit: Option<&Commit>,
        new_commit: &Commit,
        stats: &CheckoutStats,
    ) -> Result<(), CommandError> {
        self.reporter()
            .print_updated_working_copy_stats(
                ui,
                self.repo().as_ref(),
                self.id_prefix_context(),
                maybe_old_commit,
                new_commit,
                stats,
            )
            .await
    }

    pub async fn report_repo_conflicts(
        &self,
        fmt: &mut dyn Formatter,
        repo: &ReadonlyRepo,
        conflicted_commits: Vec<CommitId>,
    ) -> Result<(), CommandError> {
        self.reporter()
            .report_repo_conflicts(fmt, repo, self.id_prefix_context(), conflicted_commits)
            .await
    }

    pub fn start_transaction(&mut self) -> WorkspaceCommandTransaction<'_> {
        let tx = self
            .runner
            .options
            .start_transaction(self.repo(), self.workspace_name());
        let id_prefix_context = self.runner.user_repo.id_prefix_context().clone();
        WorkspaceCommandTransaction {
            helper: self,
            tx,
            id_prefix_context,
            checkout_requested: false,
            restore_cached_modules: false,
            gitlinks_only: false,
            sync_module_paths: None,
            owner_moves: Vec::new(),
            owner_targets: Vec::new(),
            workspace_removal_expected: false,
        }
    }

    /// Identifies bookmarks which are eligible to be moved automatically
    /// during `jj commit` and `jj new`. Whether a bookmark is eligible is
    /// determined by its target and the user and repo config for
    /// "advance-bookmarks".
    ///
    /// Returns a Vec of bookmarks in `repo` that point to any of the `from`
    /// commits and that are eligible to advance. The `from` commits are
    /// typically the parents of the target commit of `jj commit` or `jj new`.
    ///
    /// Bookmarks are not moved until
    /// `WorkspaceCommandTransaction::advance_bookmarks()` is called with the
    /// `AdvanceableBookmark`s returned by this function.
    ///
    /// Returns an empty `std::Vec` if no bookmarks are eligible to advance.
    pub fn get_advanceable_bookmarks<'a>(
        &self,
        ui: &Ui,
        from: impl IntoIterator<Item = &'a CommitId>,
    ) -> Result<Vec<AdvanceableBookmark>, CommandError> {
        let Some(ab_matcher) = load_advance_bookmarks_matcher(ui, self.settings())? else {
            // Return early if we know that there's no work to do.
            return Ok(Vec::new());
        };

        let mut advanceable_bookmarks = Vec::new();
        for from_commit in from {
            for (name, _) in self.repo().view().local_bookmarks_for_commit(from_commit) {
                if ab_matcher.is_match(name.as_str()) {
                    advanceable_bookmarks.push(AdvanceableBookmark {
                        name: name.to_owned(),
                        old_commit_id: from_commit.clone(),
                    });
                }
            }
        }

        Ok(advanceable_bookmarks)
    }
}

/// Reports changes to the repo and the working copy using the workspace's
/// templates.
struct WorkspaceReporter<'a> {
    env: &'a WorkspaceCommandEnvironment,
    commit_summary_template_text: &'a str,
}

impl WorkspaceReporter<'_> {
    fn commit_summary_template<'b>(
        &'b self,
        repo: &'b dyn Repo,
        id_prefix_context: &'b IdPrefixContext,
    ) -> TemplateRenderer<'b, Commit> {
        let language = self.env.commit_template_language(repo, id_prefix_context);
        self.env
            .reparse_valid_template(&language, self.commit_summary_template_text)
            .labeled(["commit"])
    }

    fn short_change_id_template<'b>(
        &'b self,
        repo: &'b dyn Repo,
        id_prefix_context: &'b IdPrefixContext,
    ) -> TemplateRenderer<'b, Commit> {
        let language = self.env.commit_template_language(repo, id_prefix_context);
        self.env
            .reparse_valid_template(&language, SHORT_CHANGE_ID_TEMPLATE_TEXT)
            .labeled(["commit"])
    }

    async fn print_updated_working_copy_stats(
        &self,
        ui: &Ui,
        repo: &dyn Repo,
        id_prefix_context: &IdPrefixContext,
        maybe_old_commit: Option<&Commit>,
        new_commit: &Commit,
        stats: &CheckoutStats,
    ) -> Result<(), CommandError> {
        if Some(new_commit) != maybe_old_commit
            && let Some(mut formatter) = ui.status_formatter()
        {
            let template = self.commit_summary_template(repo, id_prefix_context);
            write!(formatter, "Working copy  (@) now at: ")?;
            template.format(new_commit, formatter.as_mut())?;
            writeln!(formatter)?;
            for parent in new_commit.parents().block_on()? {
                //                "Working copy  (@) now at: "
                write!(formatter, "Parent commit (@-)      : ")?;
                template.format(&parent, formatter.as_mut())?;
                writeln!(formatter)?;
            }
        }
        print_checkout_stats(ui, stats, new_commit)?;
        if Some(new_commit) != maybe_old_commit
            && let Some(mut formatter) = ui.status_formatter()
            && new_commit.has_conflict()
        {
            let conflicts = new_commit.tree().conflicts().collect().await;
            writeln!(
                formatter.labeled("warning").with_heading("Warning: "),
                "There are unresolved conflicts at these paths:"
            )?;
            print_conflicted_paths(conflicts, formatter.as_mut(), self.env.path_converter())?;
        }
        Ok(())
    }

    /// Inform the user about important changes to the repo since the previous
    /// operation (when `old_repo` was loaded).
    async fn report_repo_changes(
        &self,
        ui: &Ui,
        old_repo: &ReadonlyRepo,
        new_repo: &ReadonlyRepo,
        id_prefix_context: &IdPrefixContext,
        workspace_removal_expected: bool,
    ) -> Result<(), CommandError> {
        let Some(mut fmt) = ui.status_formatter() else {
            return Ok(());
        };
        let old_view = old_repo.view();
        let new_view = new_repo.view();

        let workspace_name = self.env.workspace_name();
        if !workspace_removal_expected
            && old_view.wc_commit_ids().contains_key(workspace_name)
            && !new_view.wc_commit_ids().contains_key(workspace_name)
        {
            writeln!(
                fmt.labeled("warning").with_heading("Warning: "),
                "The current workspace '{}' no longer exists after this operation. The working \
                 copy was left untouched.",
                workspace_name.as_symbol(),
            )?;
            writeln!(
                fmt.labeled("hint").with_heading("Hint: "),
                "Run `kk workspace repair` to register an existing workspace directory again, or \
                 `kk undo` to undo the operation.",
            )?;
        }

        let old_heads = RevsetExpression::commits(old_view.heads().iter().cloned().collect());
        let new_heads = RevsetExpression::commits(new_view.heads().iter().cloned().collect());
        // Filter the revsets by conflicts instead of reading all commits and doing the
        // filtering here. That way, we can afford to evaluate the revset even if there
        // are millions of commits added to the repo, assuming the revset engine can
        // efficiently skip non-conflicting commits. Filter out empty commits mostly so
        // `kk new <conflicted commit>` doesn't result in a message about new conflicts.
        let conflicts = RevsetExpression::filter(RevsetFilterPredicate::HasConflict).filtered(
            RevsetFilterPredicate::FileOrUnknown(FilesetExpression::all()),
        );
        let removed_conflicts_expr = new_heads.range(&old_heads).intersection(&conflicts);
        let added_conflicts_expr = old_heads.range(&new_heads).intersection(&conflicts);

        let get_commits =
            async |expr: Arc<ResolvedRevsetExpression>| -> Result<Vec<Commit>, CommandError> {
                let commits = expr
                    .evaluate(new_repo)?
                    .stream()
                    .commits(new_repo.store())
                    .try_collect()
                    .await?;
                Ok(commits)
            };
        let removed_conflict_commits = get_commits(removed_conflicts_expr).await?;
        let added_conflict_commits = get_commits(added_conflicts_expr).await?;

        fn commits_by_change_id(commits: &[Commit]) -> IndexMap<&ChangeId, Vec<&Commit>> {
            let mut result: IndexMap<&ChangeId, Vec<&Commit>> = IndexMap::new();
            for commit in commits {
                result.entry(commit.change_id()).or_default().push(commit);
            }
            result
        }
        let removed_conflicts_by_change_id = commits_by_change_id(&removed_conflict_commits);
        let added_conflicts_by_change_id = commits_by_change_id(&added_conflict_commits);
        let mut resolved_conflicts_by_change_id = removed_conflicts_by_change_id.clone();
        resolved_conflicts_by_change_id
            .retain(|change_id, _commits| !added_conflicts_by_change_id.contains_key(change_id));
        let mut new_conflicts_by_change_id = added_conflicts_by_change_id.clone();
        new_conflicts_by_change_id
            .retain(|change_id, _commits| !removed_conflicts_by_change_id.contains_key(change_id));

        // TODO: Also report new divergence and maybe resolved divergence
        if !resolved_conflicts_by_change_id.is_empty() {
            // TODO: Report resolved and abandoned numbers separately. However,
            // that involves resolving the change_id among the visible commits in the new
            // repo, which isn't currently supported by Google's revset engine.
            let num_resolved: usize = resolved_conflicts_by_change_id
                .values()
                .map(|commits| commits.len())
                .sum();
            writeln!(
                fmt,
                "Existing conflicts were resolved or abandoned from {num_resolved} commits."
            )?;
        }
        if !new_conflicts_by_change_id.is_empty() {
            let num_conflicted: usize = new_conflicts_by_change_id
                .values()
                .map(|commits| commits.len())
                .sum();
            writeln!(fmt, "New conflicts appeared in {num_conflicted} commits:")?;
            print_updated_commits(
                fmt.as_mut(),
                &self.commit_summary_template(new_repo, id_prefix_context),
                new_conflicts_by_change_id.values().flatten().copied(),
            )?;
        }

        // Hint that the user might want to `kk new` to the first conflict commit to
        // resolve conflicts. Only show the hints if there were any new or resolved
        // conflicts, and only if there are still some conflicts.
        if !(added_conflict_commits.is_empty()
            || resolved_conflicts_by_change_id.is_empty() && new_conflicts_by_change_id.is_empty())
        {
            // If the user just resolved some conflict and squashed them in, there won't be
            // any new conflicts. Clarify to them that there are still some other conflicts
            // to resolve. (We don't mention conflicts in commits that weren't affected by
            // the operation, however.)
            if new_conflicts_by_change_id.is_empty() {
                writeln!(
                    fmt,
                    "There are still unresolved conflicts in rebased descendants.",
                )?;
            }

            self.report_repo_conflicts(
                fmt.as_mut(),
                new_repo,
                id_prefix_context,
                added_conflict_commits
                    .iter()
                    .map(|commit| commit.id().clone())
                    .collect(),
            )
            .await?;
        }

        Ok(())
    }

    async fn report_repo_conflicts(
        &self,
        fmt: &mut dyn Formatter,
        repo: &ReadonlyRepo,
        id_prefix_context: &IdPrefixContext,
        conflicted_commits: Vec<CommitId>,
    ) -> Result<(), CommandError> {
        if !self
            .env
            .base
            .settings()
            .get_bool("hints.resolving-conflicts")?
            || conflicted_commits.is_empty()
        {
            return Ok(());
        }

        let only_one_conflicted_commit = conflicted_commits.len() == 1;
        let root_conflicts_revset = RevsetExpression::commits(conflicted_commits)
            .roots()
            .evaluate(repo)?;

        let root_conflict_commits: Vec<_> = root_conflicts_revset
            .stream()
            .commits(repo.store())
            .try_collect()
            .await?;

        // The common part of these strings is not extracted, to avoid i18n issues.
        let instruction = if only_one_conflicted_commit {
            indoc! {"
            To resolve the conflicts, start by creating a commit on top of
            the conflicted commit:
            "}
        } else if root_conflict_commits.len() == 1 {
            indoc! {"
            To resolve the conflicts, start by creating a commit on top of
            the first conflicted commit:
            "}
        } else {
            indoc! {"
            To resolve the conflicts, start by creating a commit on top of
            one of the first conflicted commits:
            "}
        };
        write!(fmt.labeled("hint").with_heading("Hint: "), "{instruction}")?;
        let format_short_change_id = self.short_change_id_template(repo, id_prefix_context);
        {
            let mut fmt = fmt.labeled("hint");
            for commit in &root_conflict_commits {
                write!(fmt, "  kk new ")?;
                format_short_change_id.format(commit, *fmt)?;
                writeln!(fmt)?;
            }
        }
        writedoc!(
            fmt.labeled("hint"),
            "
            Then use `kk resolve`, or edit the conflict markers in the file directly.
            Once the conflicts are resolved, you can inspect the result with `kk diff`.
            Then run `kk squash` to move the resolution into the conflicted commit.
            ",
        )?;
        Ok(())
    }
}

/// An ongoing [`Transaction`] tied to a particular workspace.
///
/// `WorkspaceCommandTransaction`s are created with
/// [`WorkspaceCommandHelper::start_transaction`] and committed with
/// [`WorkspaceCommandTransaction::finish`]. The inner `Transaction` can also be
/// extracted using [`WorkspaceCommandTransaction::into_inner`] in situations
/// where finer-grained control over the `Transaction` is necessary.
#[must_use]
pub struct WorkspaceCommandTransaction<'a> {
    helper: &'a mut WorkspaceCommandHelper,
    tx: Transaction,
    /// Context for the current MutableRepo state. Its index is built lazily.
    id_prefix_context: Arc<IdPrefixContext>,
    checkout_requested: bool,
    restore_cached_modules: bool,
    gitlinks_only: bool,
    sync_module_paths: Option<Vec<PathBuf>>,
    owner_moves: Vec<(PathBuf, PathBuf)>,
    owner_targets: Vec<(jj_lib::metadata::Identity, CommitId)>,
    workspace_removal_expected: bool,
}

struct FinishWorkspaceTransactionOptions {
    checkout_requested: bool,
    restore_cached_modules: bool,
    gitlinks_only: bool,
    sync_module_paths: Option<Vec<PathBuf>>,
    owner_moves: Vec<(PathBuf, PathBuf)>,
    owner_targets: Vec<(jj_lib::metadata::Identity, CommitId)>,
    require_current: bool,
    workspace_removal_expected: bool,
}

impl WorkspaceCommandTransaction<'_> {
    /// For an existing gitlink-only rewrite whose caller coordinates module
    /// writes. Native parent checkout preserves those working directories.
    #[cfg(feature = "git")]
    pub(crate) fn mark_gitlink_only_update(&mut self) {
        self.gitlinks_only = true;
    }

    #[cfg(feature = "git")]
    pub(crate) fn set_sync_module_paths(&mut self, paths: Vec<PathBuf>) {
        self.sync_module_paths = Some(paths);
    }

    /// Includes a module directory move in the parent checkout's durable plan.
    #[cfg(feature = "git")]
    pub(crate) fn add_owner_module_move(&mut self, source: PathBuf, destination: PathBuf) {
        self.owner_moves.push((source, destination));
    }

    /// Includes a preflighted module checkout in the owner's durable plan.
    #[cfg(feature = "git")]
    pub(crate) fn add_owner_module_target(
        &mut self,
        id: jj_lib::metadata::Identity,
        pin: CommitId,
    ) {
        self.owner_targets.push((id, pin));
    }

    /// Suppresses the missing-workspace warning for intentional removal.
    pub(crate) fn expect_workspace_removal(&mut self) {
        self.workspace_removal_expected = true;
    }

    /// Workspace helper that may use the base repo.
    pub fn base_workspace_helper(&self) -> &WorkspaceCommandHelper {
        self.helper
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.helper.settings()
    }

    pub fn base_repo(&self) -> &Arc<ReadonlyRepo> {
        self.tx.base_repo()
    }

    pub fn repo(&self) -> &MutableRepo {
        self.tx.repo()
    }

    pub fn repo_mut(&mut self) -> &mut MutableRepo {
        self.invalidate_id_prefix_context();
        self.tx.repo_mut()
    }

    /// Attributes the operation to the given workspace instead of the
    /// helper's workspace.
    pub fn set_workspace_name(&mut self, workspace_name: &WorkspaceName) {
        self.tx.set_workspace_name(workspace_name);
    }

    pub fn request_submodule_checkout(&mut self) {
        self.checkout_requested = true;
        self.restore_cached_modules = true;
    }

    pub fn check_out(&mut self, commit: &Commit) -> Result<Commit, CheckOutCommitError> {
        self.checkout_requested = true;
        let name = self.helper.workspace_name().to_owned();
        self.invalidate_id_prefix_context();
        self.tx.repo_mut().check_out(name, commit).block_on()
    }

    pub fn edit(&mut self, commit: &Commit) -> Result<(), EditCommitError> {
        self.checkout_requested = true;
        let name = self.helper.workspace_name().to_owned();
        self.invalidate_id_prefix_context();
        self.tx.repo_mut().edit(name, commit).block_on()
    }

    fn invalidate_id_prefix_context(&mut self) {
        self.id_prefix_context = Arc::new(self.helper.env.new_id_prefix_context());
    }

    pub fn format_commit_summary(&self, commit: &Commit) -> String {
        let output = self.commit_summary_template().format_plain_text(commit);
        output.into_string_lossy()
    }

    pub fn write_commit_summary(
        &self,
        formatter: &mut dyn Formatter,
        commit: &Commit,
    ) -> std::io::Result<()> {
        self.commit_summary_template().format(commit, formatter)
    }

    /// Template for one-line summary of a commit within transaction.
    pub fn commit_summary_template(&self) -> TemplateRenderer<'_, Commit> {
        let language = self.commit_template_language();
        self.helper
            .env
            .reparse_valid_template(&language, &self.helper.commit_summary_template_text)
            .labeled(["commit"])
    }

    /// Creates commit template language environment capturing the current
    /// transaction state.
    pub fn commit_template_language(&self) -> CommitTemplateLanguage<'_> {
        self.helper
            .env
            .commit_template_language(self.tx.repo(), &self.id_prefix_context)
    }

    /// Parses commit template with the current transaction state.
    pub fn parse_commit_template(
        &self,
        ui: &Ui,
        template_text: &str,
    ) -> Result<TemplateRenderer<'_, Commit>, CommandError> {
        let language = self.commit_template_language();
        self.helper.env.parse_template(ui, &language, template_text)
    }

    pub async fn finish(self, ui: &Ui, description: impl Into<String>) -> Result<(), CommandError> {
        self.finish_with_checkout_stats(ui, description).await.map(|_| ())
    }

    pub(crate) async fn finish_with_checkout_stats(
        self,
        ui: &Ui,
        description: impl Into<String>,
    ) -> Result<CheckoutStats, CommandError> {
        self.finish_with_options(ui, description, false).await
    }

    pub(crate) async fn finish_if_current(
        self,
        ui: &Ui,
        description: impl Into<String>,
    ) -> Result<(), CommandError> {
        self.finish_with_options(ui, description, true)
            .await
            .map(|_| ())
    }

    async fn finish_with_options(
        self,
        ui: &Ui,
        description: impl Into<String>,
        require_current: bool,
    ) -> Result<CheckoutStats, CommandError> {
        let Self { helper, tx, checkout_requested, restore_cached_modules, gitlinks_only, owner_moves, owner_targets, sync_module_paths, workspace_removal_expected, .. } = self;
        helper.finish_transaction(ui, tx, description, FinishWorkspaceTransactionOptions {
            checkout_requested, restore_cached_modules, gitlinks_only, owner_moves, owner_targets, sync_module_paths, require_current, workspace_removal_expected,
        }).await
    }

    /// Returns the wrapped [`Transaction`] for circumstances where
    /// finer-grained control is needed. The caller becomes responsible for
    /// finishing the `Transaction`, including rebasing descendants and updating
    /// the working copy, if applicable.
    pub fn into_inner(self) -> Transaction {
        self.tx
    }

    /// Moves each bookmark in `bookmarks` from an old commit it's associated
    /// with (configured by `get_advanceable_bookmarks`) to the `move_to`
    /// commit. If the bookmark is conflicted before the update, it will
    /// remain conflicted after the update, but the conflict will involve
    /// the `move_to` commit instead of the old commit.
    pub async fn advance_bookmarks(
        &mut self,
        bookmarks: Vec<AdvanceableBookmark>,
        move_to: &CommitId,
    ) -> Result<(), CommandError> {
        for bookmark in bookmarks {
            // This removes the old commit ID from the bookmark's RefTarget and
            // replaces it with the `move_to` ID.
            self.repo_mut()
                .merge_local_bookmark(
                    &bookmark.name,
                    &RefTarget::normal(bookmark.old_commit_id),
                    &RefTarget::normal(move_to.clone()),
                )
                .await?;
        }
        Ok(())
    }
}

pub fn find_workspace_dir(cwd: &Path) -> &Path {
    cwd.ancestors()
        .find(|path| jj_lib::workspace::has_workspace_metadata(path))
        .unwrap_or(cwd)
}

// Redirect only the invoking CLI workspace. Internal loaders must still be able
// to finish interrupted legacy maintenance in each child's original store.
fn invoking_workspace_loader(
    factory: &dyn WorkspaceLoaderFactory,
    root: &Path,
) -> Result<Box<dyn WorkspaceLoader>, WorkspaceLoadError> {
    #[cfg(feature = "git")]
    {
        let alias_error = |source| {
            WorkspaceLoadError::Path(jj_lib::file_util::PathError {
                path: root.join(".kk/managed-module"),
                source,
            })
        };
        if let Some(alias) = jj_lib::submodule::managed_adoption::alias::ModuleAlias::read(root)
            .map_err(alias_error)?
        {
            let owner = alias.owner_root(root).map_err(alias_error)?;
            return factory.create(&owner);
        }
    }
    let loader = factory.create(root)?;
    #[cfg(feature = "git")]
    {
        let owner =
            jj_lib::migration::owner::root_repository(loader.repo_path()).map_err(|error| {
                WorkspaceLoadError::Path(jj_lib::file_util::PathError {
                    path: loader.repo_path().to_owned(),
                    source: io::Error::other(error),
                })
            })?;
        if owner != loader.repo_path() {
            for ancestor in root.ancestors().skip(1) {
                if let Ok(parent) = factory.create(ancestor)
                    && parent.repo_path() == owner
                {
                    return Ok(parent);
                }
            }
            return Err(WorkspaceLoadError::Path(jj_lib::file_util::PathError {
                path: root.to_owned(),
                source: io::Error::other(
                    "Shared submodule must be accessed through its owner workspace",
                ),
            }));
        }
    }
    Ok(loader)
}

fn map_workspace_load_error(err: WorkspaceLoadError, user_wc_path: Option<&str>) -> CommandError {
    match err {
        WorkspaceLoadError::GitWorkingDirectory => user_error(err).hinted(
            "For a colocated Jujutsu repository, run `kk migrate` to convert all its workspaces \
             in place. Otherwise, use jj to access it.",
        ),
        WorkspaceLoadError::NoWorkspaceHere(wc_path) => {
            // Prefer user-specified path instead of absolute wc_path if any.
            let short_wc_path = user_wc_path.map_or(wc_path.as_ref(), Path::new);
            let message = format!(r#"There is no kk repo in "{}""#, short_wc_path.display());
            let git_dir = wc_path.join(".git");
            if git_dir.is_dir() {
                user_error(message).hinted(
                    "It looks like this is a Git repository. Run `kk migrate` to convert it in \
                     place, or use `kk clone` for a separate workspace.",
                )
            } else {
                user_error(message)
            }
        }
        WorkspaceLoadError::RepoDoesNotExist(repo_dir) => user_error(format!(
            "The repository directory at {} is missing. Was it moved?",
            repo_dir.display(),
        )),
        WorkspaceLoadError::StoreLoadError(err @ StoreLoadError::UnsupportedType { .. }) => {
            internal_error_with_message(
                "This version of the kk binary doesn't support this type of repo",
                err,
            )
        }
        WorkspaceLoadError::StoreLoadError(StoreLoadError::Backend(err)) => {
            #[cfg(feature = "git")]
            if matches!(
                err.0
                    .downcast_ref::<jj_lib::git_backend::GitBackendLoadError>(),
                Some(jj_lib::git_backend::GitBackendLoadError::UnsupportedLayout)
            ) {
                return user_error(err).hinted(
                    "For a colocated Jujutsu repository, run `kk migrate` to convert all its \
                     workspaces in place. External Git backing remains unsupported.",
                );
            }

            internal_error_with_message("The repository appears broken or inaccessible", err)
        }
        WorkspaceLoadError::StoreLoadError(err @ StoreLoadError::ReadError { .. }) => {
            internal_error_with_message("The repository appears broken or inaccessible", err)
        }
        WorkspaceLoadError::StoreLoadError(StoreLoadError::Signing(err)) => user_error(err),
        WorkspaceLoadError::WorkingCopyState(err) => internal_error(err),
        WorkspaceLoadError::DecodeRepoPath(_) | WorkspaceLoadError::Path(_) => user_error(err),
    }
}

pub fn start_repo_transaction(
    repo: &Arc<ReadonlyRepo>,
    workspace_name: &WorkspaceName,
    string_args: &[String],
) -> Transaction {
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(workspace_name);
    for (key, value) in command_args_to_transaction_attribute(string_args) {
        tx.set_attribute(key, value);
    }
    tx
}

fn command_args_to_transaction_attribute(command_args: &[String]) -> Vec<(String, String)> {
    if command_args.is_empty() {
        return vec![];
    }
    // TODO: Either do better shell-escaping here or store the values in some list
    // type (which we currently don't have).
    let shell_escape = |arg: &String| {
        if arg.as_bytes().iter().all(|b| {
            matches!(b,
                b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b','
                | b'-'
                | b'.'
                | b'/'
                | b':'
                | b'@'
                | b'_'
            )
        }) {
            arg.clone()
        } else {
            format!("'{}'", arg.replace('\'', "\\'"))
        }
    };
    let mut quoted_strings = vec!["kk".to_string()];
    quoted_strings.extend(command_args.iter().skip(1).map(shell_escape));
    vec![("args".to_string(), quoted_strings.join(" "))]
}

async fn rebase_mutable_descendants(
    env: &WorkspaceEnvironment,
    options: &RunnerOptions,
    tx: &mut Transaction,
) -> Result<usize, RunnerError> {
    // Commands like "kk fetch" can update immutable commits to reflect the
    // remote changes. Their immutable descendants shouldn't be rebased. We use
    // tx.base_repo() here because we're interested in existing immutable
    // commits that are still reachable.
    let mut num_rebased = 0;
    let immutable = env
        .resolve_immutable_expression(tx.base_repo().as_ref(), options.ignore_immutable)
        .await?;
    tx.repo_mut()
        .rebase_descendants_with_options(
            &immutable,
            &RebaseOptions::default(),
            |_old_commit, _rebased_commit| num_rebased += 1,
        )
        .await?;
    Ok(num_rebased)
}

/// Check if the working copy is stale and reload the repo if the repo is ahead
/// of the working copy.
///
/// Returns Ok(None) if the workspace doesn't exist in the repo (presumably
/// because it was deleted).
async fn handle_stale_working_copy(
    locked_wc: &mut dyn LockedWorkingCopy,
    repo: Arc<ReadonlyRepo>,
    workspace_name: &WorkspaceName,
) -> Result<Option<(Arc<ReadonlyRepo>, Commit)>, RunnerError> {
    let get_wc_commit = |repo: &ReadonlyRepo| -> BackendResult<Option<_>> {
        repo.view()
            .get_wc_commit_id(workspace_name)
            .map(|id| repo.store().get_commit(id))
            .transpose()
    };
    let Some(wc_commit) = get_wc_commit(&repo)? else {
        return Ok(None);
    };
    let old_op_id = locked_wc.old_operation_id().clone();
    match WorkingCopyFreshness::check_stale(locked_wc, &wc_commit, &repo).await {
        Ok(WorkingCopyFreshness::Fresh) => Ok(Some((repo, wc_commit))),
        Ok(WorkingCopyFreshness::Updated(wc_operation)) => {
            let repo = repo.reload_at(&wc_operation).await?;
            if let Some(wc_commit) = get_wc_commit(&repo)? {
                Ok(Some((repo, wc_commit)))
            } else {
                Ok(None)
            }
        }
        Ok(WorkingCopyFreshness::WorkingCopyStale) => Err(StaleWorkingCopyError::Stale {
            wc_op_id: old_op_id,
        }
        .into()),
        Ok(WorkingCopyFreshness::SiblingOperation) => {
            Err(StaleWorkingCopyError::SiblingOperation {
                repo_op_id: repo.op_id().clone(),
                wc_op_id: old_op_id,
            }
            .into())
        }
        Err(err @ OpStoreError::ObjectNotFound { .. }) => {
            Err(StaleWorkingCopyError::OperationNotFound(err).into())
        }
        Err(err) => Err(err.into()),
    }
}

async fn update_stale_working_copy(
    mut locked_ws: LockedWorkspace<'_>,
    op_id: OperationId,
    stale_commit: &Commit,
    new_commit: &Commit,
) -> Result<CheckoutStats, CommandError> {
    // The same check as start_working_copy_mutation(), but with the stale
    // working-copy commit.
    if stale_commit.tree().tree_ids_and_labels()
        != locked_ws.locked_wc().old_tree().tree_ids_and_labels()
    {
        return Err(RunnerError::ConcurrentWorkingCopyOperation.into());
    }
    let stats = locked_ws
        .locked_wc()
        .check_out(new_commit)
        .await
        .map_err(|err| {
            internal_error_with_message(
                format!("Failed to check out commit {}", new_commit.id().hex()),
                err,
            )
        })?;
    locked_ws.finish(op_id).await?;

    Ok(stats)
}

/// Prints a list of commits by the given summary template. The list may be
/// elided. Use this to show created, rewritten, or abandoned commits.
pub fn print_updated_commits<'a>(
    formatter: &mut dyn Formatter,
    template: &TemplateRenderer<Commit>,
    commits: impl IntoIterator<Item = &'a Commit>,
) -> io::Result<()> {
    let mut commits = commits.into_iter().fuse();
    for commit in commits.by_ref().take(10) {
        write!(formatter, "  ")?;
        template.format(commit, formatter)?;
        writeln!(formatter)?;
    }
    if commits.next().is_some() {
        writeln!(formatter, "  ...")?;
    }
    Ok(())
}

#[instrument(skip_all)]
pub fn print_conflicted_paths(
    conflicts: Vec<(RepoPathBuf, BackendResult<MergedTreeValue>)>,
    formatter: &mut dyn Formatter,
    path_converter: &RepoPathUiConverter,
) -> Result<(), CommandError> {
    let formatted_paths = conflicts
        .iter()
        .map(|(path, _conflict)| path_converter.format_file_path(path))
        .collect_vec();
    let max_path_len = formatted_paths.iter().map(|p| p.len()).max().unwrap_or(0);
    let formatted_paths = formatted_paths
        .into_iter()
        .map(|p| format!("{:width$}", p, width = max_path_len.min(32) + 3));

    for ((_, conflict), formatted_path) in std::iter::zip(conflicts, formatted_paths) {
        // TODO: Display the error for the path instead of failing the whole command if
        // `conflict` is an error?
        let conflict = conflict?.simplify();
        let sides = conflict.num_sides();
        let n_adds = conflict.adds().flatten().count();
        let deletions = sides - n_adds;

        let mut seen_objects = BTreeMap::new(); // Sort for consistency and easier testing
        if deletions > 0 {
            seen_objects.insert(
                format!(
                    // Starting with a number sorts this first
                    "{deletions} deletion{}",
                    if deletions > 1 { "s" } else { "" }
                ),
                "normal", // Deletions don't interfere with `kk resolve` or diff display
            );
        }
        // TODO: We might decide it's OK for `kk resolve` to ignore special files in the
        // `removes` of a conflict (see e.g. https://github.com/jj-vcs/jj/pull/978). In
        // that case, `conflict.removes` should be removed below.
        for term in itertools::chain(conflict.removes(), conflict.adds()).flatten() {
            seen_objects.insert(
                match term {
                    TreeValue::File {
                        executable: false, ..
                    } => continue,
                    TreeValue::File {
                        executable: true, ..
                    } => "an executable",
                    TreeValue::Symlink(_) => "a symlink",
                    TreeValue::Tree(_) => "a directory",
                    TreeValue::GitSubmodule(_) => "a git submodule",
                }
                .to_string(),
                "difficult",
            );
        }

        write!(formatter, "{formatted_path} ")?;
        {
            let mut formatter = formatter.labeled("conflict_description");
            let print_pair = |formatter: &mut dyn Formatter, (text, label): &(String, &str)| {
                write!(formatter.labeled(label), "{text}")
            };
            print_pair(
                *formatter,
                &(
                    format!("{sides}-sided"),
                    if sides > 2 { "difficult" } else { "normal" },
                ),
            )?;
            write!(formatter, " conflict")?;

            if !seen_objects.is_empty() {
                write!(formatter, " including ")?;
                let seen_objects = seen_objects.into_iter().collect_vec();
                match &seen_objects[..] {
                    [] => unreachable!(),
                    [only] => print_pair(*formatter, only)?,
                    [first, middle @ .., last] => {
                        print_pair(*formatter, first)?;
                        for pair in middle {
                            write!(formatter, ", ")?;
                            print_pair(*formatter, pair)?;
                        }
                        write!(formatter, " and ")?;
                        print_pair(*formatter, last)?;
                    }
                }
            }
        }
        writeln!(formatter)?;
    }
    Ok(())
}

/// Build human-readable messages explaining why the file was not tracked
fn build_untracked_reason_message(reason: &UntrackedReason) -> Option<String> {
    match reason {
        UntrackedReason::FileTooLarge { size, max_size } => {
            // Show both exact and human bytes sizes to avoid something
            // like '1.0MiB, maximum size allowed is ~1.0MiB'
            let size_approx = HumanByteSize(*size);
            let max_size_approx = HumanByteSize(*max_size);
            Some(format!(
                "{size_approx} ({size} bytes); the maximum size allowed is {max_size_approx} \
                 ({max_size} bytes)",
            ))
        }
        // Paths with UntrackedReason::FileNotAutoTracked shouldn't be warned about
        // every time we make a snapshot. These paths will be printed by
        // "kk status" instead.
        UntrackedReason::FileNotAutoTracked => None,
    }
}

/// Print a warning to the user, listing untracked files that he may care about
pub fn print_untracked_files(
    ui: &Ui,
    untracked_paths: &BTreeMap<RepoPathBuf, UntrackedReason>,
    path_converter: &RepoPathUiConverter,
) -> io::Result<()> {
    let mut untracked_paths = untracked_paths
        .iter()
        .filter_map(|(path, reason)| build_untracked_reason_message(reason).map(|m| (path, m)))
        .peekable();

    if untracked_paths.peek().is_some() {
        writeln!(ui.warning_default(), "Refused to snapshot some files:")?;
        let mut formatter = ui.stderr_formatter();
        for (path, message) in untracked_paths {
            let ui_path = path_converter.format_file_path(path);
            writeln!(formatter, "  {ui_path}: {message}")?;
        }
    }

    Ok(())
}

/// Print a warning listing paths that were skipped because their names aren't
/// valid UTF-8.
fn print_invalid_utf8_paths(
    ui: &Ui,
    paths: &BTreeSet<(RepoPathBuf, OsString)>,
    path_converter: &RepoPathUiConverter,
) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    writeln!(
        ui.warning_default(),
        "Skipped some paths because they are not valid UTF-8:"
    )?;
    let mut formatter = ui.stderr_formatter();
    for (dir, name) in paths {
        writeln!(
            formatter,
            "  {}: {name:?}",
            path_converter.format_file_path(dir)
        )?;
    }
    Ok(())
}

pub fn print_snapshot_stats(
    ui: &Ui,
    stats: &SnapshotStats,
    path_converter: &RepoPathUiConverter,
) -> io::Result<()> {
    print_untracked_files(ui, &stats.untracked_paths, path_converter)?;
    print_invalid_utf8_paths(ui, &stats.invalid_utf8_paths, path_converter)?;

    let large_files_sizes = stats
        .untracked_paths
        .values()
        .filter_map(|reason| match reason {
            UntrackedReason::FileTooLarge { size, .. } => Some(size),
            UntrackedReason::FileNotAutoTracked => None,
        });
    if let Some(size) = large_files_sizes.max() {
        print_large_file_hint(ui, *size, None)?;
    }
    Ok(())
}

/// Prints a hint about how to handle large files that were refused during
/// snapshot.
///
/// If `large_files` is provided, the hint will include file-track-specific
/// options like `--include-ignored`. Otherwise, it shows a simpler hint
/// suitable for general snapshot operations.
pub fn print_large_file_hint(
    ui: &Ui,
    max_size: u64,
    large_files: Option<&[String]>,
) -> io::Result<()> {
    let (command, extra) = large_files
        .map(|files| {
            let files_list = files.iter().map(|s| shell_quote(s)).join(" ");
            let command = format!("file track {files_list}");
            let extra = format!(
                r"
  * Run `kk file track --include-ignored {files_list}`
    This will track the file(s) regardless of size."
            );
            (command, extra)
        })
        .unwrap_or(("status".to_string(), String::new()));

    writedoc!(
        ui.hint_default(),
        r"
        This is to prevent large files from being added by accident. To fix this:
          * Add the file(s) to `.gitignore`
          * Run `kk config set --repo snapshot.max-new-file-size {max_size}`
            This will increase the maximum file size allowed for new files, in this repository only.
          * Run `kk --config snapshot.max-new-file-size={max_size} {command}`
            This will increase the maximum file size allowed for new files, for this command only.{extra}
        "
    )?;
    Ok(())
}

pub fn print_checkout_stats(
    ui: &Ui,
    stats: &CheckoutStats,
    new_commit: &Commit,
) -> Result<(), std::io::Error> {
    if stats.added_files > 0 || stats.updated_files > 0 || stats.removed_files > 0 {
        writeln!(
            ui.status(),
            "Added {} files, modified {} files, removed {} files",
            stats.added_files,
            stats.updated_files,
            stats.removed_files
        )?;
    }
    if stats.skipped_files != 0 {
        writeln!(
            ui.warning_default(),
            "{} of those updates were skipped because there were conflicting changes in the \
             working copy.",
            stats.skipped_files
        )?;
        writeln!(
            ui.hint_default(),
            "Inspect the changes compared to the intended target with `kk diff --from {}`.
Discard the conflicting changes with `kk restore --from {}`.",
            short_commit_hash(new_commit.id()),
            short_commit_hash(new_commit.id())
        )?;
    }
    Ok(())
}

/// Prints warning about explicit paths that don't match any of the tree
/// entries.
pub async fn print_unmatched_explicit_paths<'a>(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    expression: &FilesetExpression,
    trees: impl IntoIterator<Item = &'a MergedTree>,
) -> Result<(), CommandError> {
    let mut explicit_paths = expression.explicit_paths().collect_vec();
    for tree in trees {
        explicit_paths = stream::iter(explicit_paths)
            .filter_map(|path| async move {
                tree.path_value(path)
                    .await
                    .map(|value| value.is_absent().then_some(path))
                    .transpose()
            })
            .try_collect()
            .await?;
    }

    if !explicit_paths.is_empty() {
        let ui_paths = explicit_paths
            .iter()
            .map(|&path| workspace_command.format_file_path(path))
            .join(", ");
        writeln!(
            ui.warning_default(),
            "No matching entries for paths: {ui_paths}"
        )?;
    }

    Ok(())
}

/// Rebases descendants of rewritten commits, or reparents them if `reparent`
/// is set so that their content is preserved. Reports the number of rebased
/// commits.
pub async fn rebase_or_reparent_descendants(
    ui: &Ui,
    mut_repo: &mut MutableRepo,
    reparent: bool,
) -> Result<(), CommandError> {
    let (num_rebased, extra_msg) = if reparent {
        (
            mut_repo.reparent_descendants().await?,
            " (while preserving their content)",
        )
    } else {
        (mut_repo.rebase_descendants().await?, "")
    };
    if let Some(mut formatter) = ui.status_formatter()
        && num_rebased > 0
    {
        writeln!(
            formatter,
            "Rebased {num_rebased} descendant commits{extra_msg}."
        )?;
    }
    Ok(())
}

pub async fn update_working_copy(
    repo: &Arc<ReadonlyRepo>,
    workspace: &mut Workspace,
    old_commit: Option<&Commit>,
    new_commit: &Commit,
) -> Result<CheckoutStats, RunnerError> {
    let old_tree = old_commit.map(|commit| commit.tree());
    // TODO: CheckoutError::ConcurrentCheckout should probably just result in a
    // warning for most commands (but be an error for the checkout command)
    let stats = workspace
        .check_out(repo.op_id().clone(), old_tree.as_ref(), new_commit)
        .await
        .map_err(|source| RunnerError::CheckOut {
            commit_id: new_commit.id().clone(),
            source,
        })?;
    Ok(stats)
}

/// Whether or not the `bookmark` has any tracked remotes (i.e. is a tracking
/// local bookmark.)
pub fn has_tracked_remote_bookmarks(repo: &dyn Repo, bookmark: &RefName) -> bool {
    let remote_matcher = StringMatcher::all();
    repo.view()
        .remote_bookmarks_matching(&StringMatcher::exact(bookmark), &remote_matcher)
        .any(|(_, remote_ref)| remote_ref.is_tracked())
}

/// Whether or not the `tag` has any tracked remotes (i.e. is a tracking local
/// tag.)
pub fn has_tracked_remote_tags(repo: &dyn Repo, tag: &RefName) -> bool {
    let remote_matcher = StringMatcher::all();
    repo.view()
        .remote_tags_matching(&StringMatcher::exact(tag), &remote_matcher)
        .any(|(_, remote_ref)| remote_ref.is_tracked())
}

pub fn load_fileset_aliases(
    ui: &Ui,
    config: &StackedConfig,
) -> Result<FilesetAliasesMap, CommandError> {
    let table_name = ConfigNamePathBuf::from_iter(["fileset-aliases"]);
    load_aliases_map(ui, config, &table_name)
}

pub fn load_revset_aliases(
    ui: &Ui,
    config: &StackedConfig,
) -> Result<RevsetAliasesMap, CommandError> {
    let table_name = ConfigNamePathBuf::from_iter(["revset-aliases"]);
    let aliases_map = load_aliases_map(ui, config, &table_name)?;
    revset_util::warn_user_redefined_builtin(ui, config, &table_name)?;
    Ok(aliases_map)
}

pub fn load_template_aliases(
    ui: &Ui,
    config: &StackedConfig,
) -> Result<TemplateAliasesMap, CommandError> {
    let table_name = ConfigNamePathBuf::from_iter(["template-aliases"]);
    load_aliases_map(ui, config, &table_name)
}

/// Helper to reformat content of log-like commands.
#[derive(Clone, Debug)]
pub struct LogContentFormat {
    width: usize,
    word_wrap: bool,
}

impl LogContentFormat {
    /// Creates new formatting helper for the terminal.
    pub fn new(ui: &Ui, settings: &UserSettings) -> Result<Self, ConfigGetError> {
        Ok(Self {
            width: ui.term_width(),
            word_wrap: settings.get_bool("ui.log-word-wrap")?,
        })
    }

    /// Subtracts the given `width` and returns new formatting helper.
    #[must_use]
    pub fn sub_width(&self, width: usize) -> Self {
        Self {
            width: self.width.saturating_sub(width),
            word_wrap: self.word_wrap,
        }
    }

    /// Current width available to content.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Whether word wrapping is enabled.
    pub fn word_wrap(&self) -> bool {
        self.word_wrap
    }

    /// Writes content which will optionally be wrapped at the current width.
    pub async fn write<E: From<io::Error>>(
        &self,
        formatter: &mut dyn Formatter,
        content_fn: impl AsyncFnOnce(&mut dyn Formatter) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.word_wrap {
            let mut recorder = FormatRecorder::new(formatter.maybe_color());
            content_fn(&mut recorder).await?;
            text_util::write_wrapped(formatter, &recorder, self.width, false)?;
        } else {
            content_fn(formatter).await?;
        }
        Ok(())
    }
}

pub fn short_commit_hash(commit_id: &CommitId) -> String {
    format!("{commit_id:.12}")
}

pub fn short_change_hash(change_id: &ChangeId) -> String {
    format!("{change_id:.12}")
}

/// Parses the response to a prompt asking to choose one of the `candidates`.
///
/// A candidate can be chosen by its 1-based index, or by any other text that
/// `matches` exactly one candidate (e.g. an ID prefix). Indices take
/// precedence over `matches`.
pub fn parse_index_or_match_choice<T>(
    input: &str,
    candidates: &[T],
    mut matches: impl FnMut(&T, &str) -> bool,
) -> Result<usize, &'static str> {
    if let Ok(index) = input.parse::<usize>()
        && input == index.to_string() // reject "01", "+1", etc.
        && (1..=candidates.len()).contains(&index)
    {
        return Ok(index - 1);
    }
    let mut matched = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| matches(candidate, input))
        .map(|(index, _)| index);
    match (matched.next(), matched.next()) {
        (Some(index), None) => Ok(index),
        (Some(_), Some(_)) => Err("ambiguous response: matches more than one choice"),
        (None, _) => Err("unrecognized response"),
    }
}

/// Parses the response to a prompt asking to choose one of the `candidates`
/// by its 1-based index or by a prefix of its change ID.
///
/// See [`parse_index_or_match_choice()`] for details.
pub fn parse_index_or_change_id_choice<T>(
    input: &str,
    candidates: &[T],
    mut change_id: impl FnMut(&T) -> &ChangeId,
) -> Result<usize, &'static str> {
    let prefix = HexPrefix::try_from_reverse_hex(input);
    parse_index_or_match_choice(input, candidates, |candidate, _| {
        prefix
            .as_ref()
            .is_some_and(|prefix| prefix.matches(change_id(candidate)))
    })
}

pub fn short_operation_hash(operation_id: &OperationId) -> String {
    format!("{operation_id:.12}")
}

/// Wrapper around a `DiffEditor` to conditionally start interactive session.
#[derive(Clone, Debug)]
pub enum DiffSelector {
    NonInteractive,
    Interactive(DiffEditor),
}

impl DiffSelector {
    pub fn is_interactive(&self) -> bool {
        matches!(self, Self::Interactive(_))
    }

    /// Restores diffs from the `right_tree` to the `left_tree` by using an
    /// interactive editor if enabled.
    ///
    /// Only files matching the `matcher` will be copied to the new tree.
    pub async fn select(
        &self,
        ui: &Ui,
        trees: Diff<&MergedTree>,
        tree_labels: Diff<String>,
        matcher: &dyn Matcher,
        format_instructions: impl FnOnce() -> String,
    ) -> Result<MergedTree, CommandError> {
        let selected_tree = restore_tree(
            trees.after,
            trees.before,
            tree_labels.after,
            tree_labels.before,
            matcher,
        )
        .await?;
        match self {
            Self::NonInteractive => Ok(selected_tree),
            Self::Interactive(editor) => {
                if selected_tree.tree_ids() == trees.before.tree_ids() {
                    writeln!(ui.warning_default(), "Empty diff - won't run diff editor.")?;
                    Ok(selected_tree)
                } else {
                    // edit_diff_external() is designed to edit the right tree,
                    // whereas we want to update the left tree. Unmatched paths
                    // shouldn't be based off the right tree.
                    Ok(editor
                        .edit(
                            Diff::new(trees.before, &selected_tree),
                            matcher,
                            format_instructions,
                        )
                        .await?)
                }
            }
        }
    }
}

/// Computes the location (new parents and new children) to place commits.
///
/// The `destination` argument is mutually exclusive to the `insert_after` and
/// `insert_before` arguments.
pub async fn compute_commit_location(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    destination: Option<&[RevisionArg]>,
    insert_after: Option<&[RevisionArg]>,
    insert_before: Option<&[RevisionArg]>,
    commit_type: &str,
) -> Result<(Vec<CommitId>, Vec<CommitId>), CommandError> {
    let resolve_revisions =
        async |revisions: Option<&[RevisionArg]>| -> Result<Option<Vec<CommitId>>, CommandError> {
            if let Some(revisions) = revisions {
                Ok(Some(
                    workspace_command
                        .resolve_revsets_ordered(ui, revisions)
                        .await?
                        .into_iter()
                        .collect_vec(),
                ))
            } else {
                Ok(None)
            }
        };
    let destination_commit_ids = resolve_revisions(destination).await?;
    let after_commit_ids = resolve_revisions(insert_after).await?;
    let before_commit_ids = resolve_revisions(insert_before).await?;

    let (new_parent_ids, new_child_ids) =
        match (destination_commit_ids, after_commit_ids, before_commit_ids) {
            (Some(destination_commit_ids), None, None) => (destination_commit_ids, vec![]),
            (None, Some(after_commit_ids), Some(before_commit_ids)) => {
                (after_commit_ids, before_commit_ids)
            }
            (None, Some(after_commit_ids), None) => {
                let new_child_ids = RevsetExpression::commits(after_commit_ids.clone())
                    .children()
                    .evaluate(workspace_command.repo().as_ref())?
                    .stream()
                    .try_collect()
                    .await?;

                (after_commit_ids, new_child_ids)
            }
            (None, None, Some(before_commit_ids)) => {
                let before_commits = try_join_all(
                    before_commit_ids
                        .iter()
                        .map(|id| workspace_command.repo().store().get_commit_async(id)),
                )
                .await?;
                // Not using `RevsetExpression::parents` here to persist the order of parents
                // specified in `before_commits`.
                let new_parent_ids = before_commits
                    .iter()
                    .flat_map(|commit| commit.parent_ids())
                    .unique()
                    .cloned()
                    .collect_vec();

                (new_parent_ids, before_commit_ids)
            }
            (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
                panic!("destination cannot be used with insert_after/insert_before")
            }
            (None, None, None) => {
                panic!("expected at least one of destination or insert_after/insert_before")
            }
        };

    if !new_child_ids.is_empty() {
        workspace_command
            .check_rewritable(new_child_ids.iter())
            .await?;
        ensure_no_commit_loop(
            workspace_command.repo().as_ref(),
            &RevsetExpression::commits(new_child_ids.clone()),
            &RevsetExpression::commits(new_parent_ids.clone()),
            commit_type,
        )
        .await?;
    }

    if new_parent_ids.is_empty() {
        return Err(user_error("No revisions found to use as parent"));
    }

    Ok((new_parent_ids, new_child_ids))
}

/// Ensure that there is no possible cycle between the potential children and
/// parents of the given commits.
async fn ensure_no_commit_loop(
    repo: &ReadonlyRepo,
    children_expression: &Arc<ResolvedRevsetExpression>,
    parents_expression: &Arc<ResolvedRevsetExpression>,
    commit_type: &str,
) -> Result<(), CommandError> {
    if let Some(commit_id) = children_expression
        .dag_range_to(parents_expression)
        .evaluate(repo)?
        .stream()
        .try_next()
        .await?
    {
        return Err(user_error(format!(
            "Refusing to create a loop: commit {} would be both an ancestor and a descendant of \
             the {commit_type}",
            short_commit_hash(&commit_id),
        )));
    }
    Ok(())
}

/// Wrapper around revset expression argument.
///
/// An empty string is rejected early by the CLI value parser, but it's still
/// allowed to construct an empty `RevisionArg` from a config value for
/// example. An empty expression will be rejected by the revset parser.
#[derive(Clone, Debug)]
pub struct RevisionArg(Cow<'static, str>);

impl RevisionArg {
    /// The working-copy symbol, which is the default of the most commands.
    pub const AT: Self = Self(Cow::Borrowed("@"));
}

impl From<String> for RevisionArg {
    fn from(s: String) -> Self {
        Self(s.into())
    }
}

impl AsRef<str> for RevisionArg {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RevisionArg {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl ValueParserFactory for RevisionArg {
    type Parser = MapValueParser<NonEmptyStringValueParser, fn(String) -> Self>;

    fn value_parser() -> Self::Parser {
        NonEmptyStringValueParser::new().map(Self::from)
    }
}

fn handle_shell_completion(
    ui: &Ui,
    app: &Command,
    config: &StackedConfig,
    cwd: &Path,
) -> Result<(), CommandError> {
    let mut orig_args = env::args_os();

    let mut args = vec![];
    // Take the first two arguments as is, they must be passed to clap_complete
    // without any changes. They are usually "kk --".
    args.extend(orig_args.by_ref().take(2));

    // Make sure aliases are expanded before passing them to clap_complete. We
    // skip the first two args ("kk" and "--") for alias resolution, then we
    // stitch the args back together, like clap_complete expects them.
    if orig_args.len() > 0 {
        let complete_index: Option<usize> = env::var("_CLAP_COMPLETE_INDEX")
            .ok()
            .and_then(|s| s.parse().ok());
        let resolved_aliases = if let Some(index) = complete_index {
            // The zsh completion script doesn't pad an empty argument at the
            // completion position. Keep it separate from alias expansion.
            let pad_len = usize::saturating_sub(index + 1, orig_args.len());
            let padded_args = orig_args
                .by_ref()
                .chain(std::iter::repeat_n(OsString::new(), pad_len));

            // Expand aliases left of the completion index.
            let mut expanded_args =
                expand_args_for_completion(ui, app, padded_args.take(index + 1), config)?;

            // Adjust env var to compensate for shift of the completion point in the
            // expanded command line.
            // SAFETY: Program is running single-threaded at this point.
            unsafe {
                env::set_var(
                    "_CLAP_COMPLETE_INDEX",
                    (expanded_args.len() - 1).to_string(),
                );
            }

            // Remove extra padding again to align with clap_complete's expectations for
            // zsh.
            let split_off_padding = expanded_args.split_off(expanded_args.len() - pad_len);
            assert!(
                split_off_padding.iter().all(|s| s.is_empty()),
                "split-off padding should only consist of empty strings but was \
                 {split_off_padding:?}",
            );

            // Append the remaining arguments to the right of the completion point.
            expanded_args.extend(to_string_args(orig_args)?);
            expanded_args
        } else {
            expand_args_for_completion(ui, app, orig_args, config)?
        };
        args.extend(resolved_aliases.into_iter().map(OsString::from));
    }
    let ran_completion = clap_complete::CompleteEnv::with_factory(|| {
        let mut app = app.clone();
        // Dynamic completer can produce completion for hidden aliases, so we
        // can remove short subcommand names from the completion candidates.
        hide_short_subcommand_aliases(&mut app);
        // for completing aliases
        app.allow_external_subcommands(true)
    })
    .try_complete(args.iter(), Some(cwd))?;
    assert!(
        ran_completion,
        "This function should not be called without the COMPLETE variable set."
    );
    Ok(())
}

/// Removes prefix command names (e.g. "c" for "create") from visible aliases,
/// and adds them to (hidden) aliases.
fn hide_short_subcommand_aliases(cmd: &mut Command) {
    for cmd in cmd.get_subcommands_mut() {
        hide_short_subcommand_aliases(cmd);
    }
    let (short_aliases, new_visible_aliases) = cmd
        .get_visible_aliases()
        .map(|name| name.to_owned())
        .partition::<Vec<_>, _>(|name| cmd.get_name().starts_with(name));
    if short_aliases.is_empty() {
        return;
    }
    *cmd = mem::take(cmd)
        // clear existing visible aliases and add new
        .visible_alias(None)
        .visible_aliases(new_visible_aliases)
        // add to hidden aliases
        .aliases(short_aliases);
}

/// Separate TUI-only options before forwarding global options to child commands.
fn tui_global_args(app: &Command, string_args: &[String]) -> Vec<OsString> {
    let mut result = Vec::new();
    let mut arguments = string_args.iter().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "-r" {
            arguments.next();
        } else if !argument.starts_with("-r") {
            result.push(OsString::from(argument));
            let option = if let Some(long) = argument.strip_prefix("--") {
                app.get_arguments().find(|arg| {
                    arg.get_long() == Some(long)
                        || arg
                            .get_all_aliases()
                            .is_some_and(|aliases| aliases.contains(&long))
                })
            } else {
                app.get_arguments().find(|arg| {
                    arg.get_short()
                        .is_some_and(|short| argument == &format!("-{short}"))
                })
            };
            if option.is_some_and(|arg| arg.get_action().takes_values()) {
                result.extend(arguments.next().map(OsString::from));
            }
        }
    }
    result
}

pub fn format_template<C: Clone>(ui: &Ui, arg: &C, template: &TemplateRenderer<C>) -> String {
    let mut output = vec![];
    template
        .format(arg, ui.new_formatter(&mut output).as_mut())
        .expect("write() to vec backed formatter should never fail");
    // Template output is usually UTF-8, but it can contain file content.
    output.into_string_lossy()
}

// Like `BoxFuture<_>`, but doesn't require `Send`.
type BoxedCliDispatchFuture<'a> = Pin<Box<dyn Future<Output = Result<(), CommandError>> + 'a>>;
pub type BoxedAsyncCliDispatch<'a> = Box<dyn AsyncCliDispatch + 'a>;
type BoxedAsyncCliDispatchHook<'a> = Box<dyn AsyncCliDispatchHook + 'a>;

/// Object-safe trait for async command dispatch function.
pub trait AsyncCliDispatch {
    fn call<'a>(
        self: Box<Self>,
        ui: &'a mut Ui,
        command_helper: &'a CommandHelper,
    ) -> BoxedCliDispatchFuture<'a>
    where
        Self: 'a;
}

/// Object-safe trait for async command dispatch hook function.
trait AsyncCliDispatchHook {
    fn call<'a>(
        self: Box<Self>,
        ui: &'a mut Ui,
        command_helper: &'a CommandHelper,
        old_dispatch: BoxedAsyncCliDispatch<'a>,
    ) -> BoxedCliDispatchFuture<'a>
    where
        Self: 'a;
}

/// Object-safe wrapper for async command dispatch function.
struct AsyncCliDispatchFn<F>(F);

impl<F> AsyncCliDispatch for AsyncCliDispatchFn<F>
where
    F: AsyncFnOnce(&mut Ui, &CommandHelper) -> Result<(), CommandError>,
{
    fn call<'a>(
        self: Box<Self>,
        ui: &'a mut Ui,
        command_helper: &'a CommandHelper,
    ) -> BoxedCliDispatchFuture<'a>
    where
        Self: 'a,
    {
        Box::pin((self.0)(ui, command_helper))
    }
}

/// Object-safe wrapper for async command dispatch hook function.
struct AsyncCliDispatchHookFn<F>(F);

impl<F> AsyncCliDispatchHook for AsyncCliDispatchHookFn<F>
where
    F: AsyncFnOnce(&mut Ui, &CommandHelper, BoxedAsyncCliDispatch<'_>) -> Result<(), CommandError>,
{
    fn call<'a>(
        self: Box<Self>,
        ui: &'a mut Ui,
        command_helper: &'a CommandHelper,
        old_dispatch: BoxedAsyncCliDispatch<'a>,
    ) -> BoxedCliDispatchFuture<'a>
    where
        Self: 'a,
    {
        Box::pin((self.0)(ui, command_helper, old_dispatch))
    }
}

/// CLI command builder and runner.
#[must_use]
pub struct CliRunner<'a> {
    tracing_subscription: TracingSubscription,
    app: Command,
    config_layers: Vec<ConfigLayer>,
    config_migrations: Vec<ConfigMigrationRule>,
    store_factories: StoreFactories,
    working_copy_factories: WorkingCopyFactories,
    workspace_loader_factory: Box<dyn WorkspaceLoaderFactory>,
    revset_extensions: RevsetExtensions,
    commit_template_extensions: Vec<Arc<dyn CommitTemplateLanguageExtension>>,
    operation_template_extensions: Vec<Arc<dyn OperationTemplateLanguageExtension>>,
    dispatch: BoxedAsyncCliDispatch<'a>,
    dispatch_hooks: Vec<BoxedAsyncCliDispatchHook<'a>>,
    process_global_args_fns: Vec<ProcessGlobalArgsFn<'a>>,
}

type ProcessGlobalArgsFn<'a> =
    Box<dyn FnOnce(&mut Ui, &ArgMatches) -> Result<(), CommandError> + 'a>;

impl<'a> CliRunner<'a> {
    /// Initializes CLI environment and returns a builder. This should be called
    /// as early as possible.
    pub fn init() -> Self {
        let tracing_subscription = TracingSubscription::init();
        crate::cleanup_guard::init();
        Self {
            tracing_subscription,
            app: crate::commands::default_app(),
            config_layers: crate::config::default_config_layers(),
            config_migrations: crate::config::default_config_migrations(),
            store_factories: default_backend_factories(),
            working_copy_factories: default_working_copy_factories(),
            workspace_loader_factory: default_workspace_loader_factory(),
            revset_extensions: Default::default(),
            commit_template_extensions: vec![],
            operation_template_extensions: vec![],
            dispatch: Box::new(AsyncCliDispatchFn(crate::commands::run_command)),
            dispatch_hooks: vec![],
            process_global_args_fns: vec![],
        }
    }

    /// Set the name of the CLI application to be displayed in help messages.
    pub fn name(mut self, name: &str) -> Self {
        self.app = self.app.name(name.to_string());
        self
    }

    /// Set the about message to be displayed in help messages.
    pub fn about(mut self, about: &str) -> Self {
        self.app = self.app.about(about.to_string());
        self
    }

    /// Set the version to be displayed by `kk version`.
    pub fn version(mut self, version: &str) -> Self {
        self.app = self.app.version(version.to_string());
        self
    }

    /// Adds default configs in addition to the normal defaults.
    ///
    /// The `layer.source` must be `Default`. Other sources such as `User` would
    /// be replaced by loaded configuration.
    pub fn add_extra_config(mut self, layer: ConfigLayer) -> Self {
        assert_eq!(layer.source, ConfigSource::Default);
        self.config_layers.push(layer);
        self
    }

    /// Adds config migration rule in addition to the default rules.
    pub fn add_extra_config_migration(mut self, rule: ConfigMigrationRule) -> Self {
        self.config_migrations.push(rule);
        self
    }

    /// Adds `StoreFactories` to be used.
    pub fn add_store_factories(mut self, store_factories: StoreFactories) -> Self {
        self.store_factories.merge(store_factories);
        self
    }

    /// Adds working copy factories to be used.
    pub fn add_working_copy_factories(
        mut self,
        working_copy_factories: WorkingCopyFactories,
    ) -> Self {
        merge_factories_map(&mut self.working_copy_factories, working_copy_factories);
        self
    }

    pub fn set_workspace_loader_factory(
        mut self,
        workspace_loader_factory: Box<dyn WorkspaceLoaderFactory>,
    ) -> Self {
        self.workspace_loader_factory = workspace_loader_factory;
        self
    }

    pub fn add_symbol_resolver_extension(
        mut self,
        symbol_resolver: Box<dyn SymbolResolverExtension>,
    ) -> Self {
        self.revset_extensions.add_symbol_resolver(symbol_resolver);
        self
    }

    pub fn add_revset_function_extension(
        mut self,
        name: &'static str,
        func: RevsetFunction,
    ) -> Self {
        self.revset_extensions.add_custom_function(name, func);
        self
    }

    pub fn add_commit_template_extension(
        mut self,
        commit_template_extension: Box<dyn CommitTemplateLanguageExtension>,
    ) -> Self {
        self.commit_template_extensions
            .push(commit_template_extension.into());
        self
    }

    pub fn add_operation_template_extension(
        mut self,
        operation_template_extension: Box<dyn OperationTemplateLanguageExtension>,
    ) -> Self {
        self.operation_template_extensions
            .push(operation_template_extension.into());
        self
    }

    /// Add a hook that gets called when it's time to run the command. It is
    /// the hook's responsibility to call the given inner dispatch function to
    /// run the command.
    pub fn add_dispatch_hook<F>(mut self, dispatch_hook_fn: F) -> Self
    where
        F: AsyncFnOnce(&mut Ui, &CommandHelper, BoxedAsyncCliDispatch) -> Result<(), CommandError>
            + 'a,
    {
        self.dispatch_hooks
            .push(Box::new(AsyncCliDispatchHookFn(dispatch_hook_fn)));
        self
    }

    /// Registers new subcommands in addition to the default ones.
    pub fn add_subcommand<C, F>(mut self, custom_dispatch_fn: F) -> Self
    where
        C: clap::Subcommand,
        F: AsyncFnOnce(&mut Ui, &CommandHelper, C) -> Result<(), CommandError> + 'a,
    {
        let old_dispatch = self.dispatch;
        let new_dispatch_fn =
            async move |ui: &mut Ui, command_helper: &CommandHelper| match C::from_arg_matches(
                command_helper.matches(),
            ) {
                Ok(command) => custom_dispatch_fn(ui, command_helper, command).await,
                Err(_) => old_dispatch.call(ui, command_helper).await,
            };
        self.app = C::augment_subcommands(self.app);
        self.dispatch = Box::new(AsyncCliDispatchFn(new_dispatch_fn));
        self
    }

    /// Registers new global arguments in addition to the default ones.
    pub fn add_global_args<A, F>(mut self, process_before: F) -> Self
    where
        A: clap::Args,
        F: FnOnce(&mut Ui, A) -> Result<(), CommandError> + 'a,
    {
        let process_global_args_fn = move |ui: &mut Ui, matches: &ArgMatches| {
            let custom_args = A::from_arg_matches(matches).unwrap();
            process_before(ui, custom_args)
        };
        self.app = A::augment_args(self.app);
        self.process_global_args_fns
            .push(Box::new(process_global_args_fn));
        self
    }

    #[instrument(skip_all)]
    async fn run_internal(
        self,
        ui: &mut Ui,
        mut raw_config: RawConfig,
        builtin_tui_worker: bool,
    ) -> Result<(), CommandError> {
        // `cwd` is canonicalized for consistency with `Workspace::workspace_root()` and
        // to easily compute relative paths between them.
        let cwd = env::current_dir()
            .and_then(dunce::canonicalize)
            .map_err(|_| {
                user_error("Could not determine current directory").hinted(
                    "Did you update to a commit where the directory doesn't exist or can't be \
                     accessed?",
                )
            })?;
        let mut config_env = ConfigEnv::from_environment();
        let mut last_config_migration_descriptions = Vec::new();
        let mut migrate_config = |config: &mut StackedConfig| -> Result<(), CommandError> {
            last_config_migration_descriptions =
                jj_lib::config::migrate(config, &self.config_migrations)?;
            Ok(())
        };

        // Initial load: user, repo, and workspace-level configs for
        // alias resolution
        // Use cwd-relative workspace configs to resolve aliases.
        // WorkspaceLoader::init() won't do any heavy lifting other
        // than the path resolution.
        let maybe_cwd_workspace_loader = invoking_workspace_loader(
            self.workspace_loader_factory.as_ref(),
            find_workspace_dir(&cwd),
        )
        .map_err(|err| map_workspace_load_error(err, Some(".")));
        config_env.reload_system_config(&mut raw_config)?;
        config_env.reload_user_config(&mut raw_config)?;
        if let Ok(loader) = &maybe_cwd_workspace_loader {
            config_env.reset_repo_path(loader.repo_path());
            config_env.reload_repo_config(ui, &mut raw_config)?;
            config_env.reset_workspace_path(loader.workspace_root())?;
            config_env.reload_workspace_config(ui, &mut raw_config)?;
        }
        let mut config = config_env.resolve_config(&raw_config)?;
        migrate_config(&mut config)?;
        ui.reset(&config)?;

        if env::var_os("COMPLETE").is_some_and(|v| !v.is_empty() && v != "0") {
            return handle_shell_completion(&Ui::null(), &self.app, &config, &cwd);
        }

        let string_args = expand_args(ui, &self.app, env::args_os(), &config)?;
        let (args, config_layers) = parse_early_args(&self.app, &string_args)?;
        if !config_layers.is_empty() {
            raw_config.as_mut().extend_layers(config_layers);
            config = config_env.resolve_config(&raw_config)?;
            migrate_config(&mut config)?;
            ui.reset(&config)?;
        }

        if args.has_config_args() {
            warn_if_args_mismatch(ui, &self.app, &config, &string_args)?;
        }

        let (matches, args) = parse_args(&self.app, &string_args)
            .map_err(|err| map_clap_cli_error(err, ui, &config))?;
        if args.global_args.debug {
            // TODO: set up debug logging as early as possible
            self.tracing_subscription.enable_debug_logging()?;
        }
        for process_global_args_fn in self.process_global_args_fns {
            process_global_args_fn(ui, &matches)?;
        }
        if matches.subcommand_name().is_some() {
            config_env.set_command_name(command_name(&matches));
        }
        let maybe_workspace_loader = if matches.subcommand_name() == Some("migrate") {
            // Only migration can inspect foreign .jj metadata or interrupted
            // directory moves. Do not load it through the ordinary kk loader.
            maybe_cwd_workspace_loader
        } else if let Some(path) = &args.global_args.repository {
            // TODO: maybe path should be canonicalized by WorkspaceLoader?
            let abs_path = cwd.join(path);
            let abs_path = dunce::canonicalize(&abs_path).unwrap_or(abs_path);
            let loader =
                invoking_workspace_loader(self.workspace_loader_factory.as_ref(), &abs_path)
                    .map_err(|err| map_workspace_load_error(err, Some(path)));
            let sync_from = matches
                .subcommand_matches("bundle")
                .is_some_and(|matches| matches.subcommand_name() == Some("sync-from"));
            match loader {
                Ok(loader) => {
                    config_env.reset_repo_path(loader.repo_path());
                    config_env.reload_repo_config(ui, &mut raw_config)?;
                    config_env.reset_workspace_path(loader.workspace_root())?;
                    config_env.reload_workspace_config(ui, &mut raw_config)?;
                    Ok(loader)
                }
                // sync-from validates and initializes empty destinations after
                // receiving the source's object format.
                Err(err) if sync_from => Err(err),
                Err(err) => return Err(err),
            }
        } else {
            maybe_cwd_workspace_loader
        };

        let tui_options = if matches.subcommand_name().is_none() {
            config_env.set_tui_command("config list");
            let mut config = config_env.resolve_config(&raw_config)?;
            migrate_config(&mut config)?;
            config_env.set_tui_command("log");
            Some((
                cwd.clone(),
                tui_global_args(&self.app, &string_args),
                config,
            ))
        } else {
            None
        };

        // Apply workspace configs, --config arguments, and --when.commands.
        config = config_env.resolve_config(&raw_config)?;
        migrate_config(&mut config)?;
        ui.reset(&config)?;

        // Print only the last migration messages to omit duplicates.
        for (source, desc) in &last_config_migration_descriptions {
            let source_str = match source {
                ConfigSource::Default => "default-provided",
                ConfigSource::System => "system-level",
                ConfigSource::EnvBase | ConfigSource::EnvOverrides => "environment-provided",
                ConfigSource::User => "user-level",
                ConfigSource::Repo => "repo-level",
                ConfigSource::Workspace => "workspace-level",
                ConfigSource::CommandArg => "CLI-provided",
            };
            writeln!(
                ui.warning_default(),
                "Deprecated {source_str} config: {desc}"
            )?;
        }

        if args.global_args.repository.is_some() {
            warn_if_args_mismatch(ui, &self.app, &config, &string_args)?;
        }

        // Only the initiator owns the display. A sync endpoint speaks the
        // framed protocol, and the TUI manages its own terminal.
        let endpoint = matches!(
            matches.subcommand(),
            Some(("bundle", args)) if args.subcommand_name() == Some("sync-receive")
        );
        if tui_options.is_none() && !endpoint {
            ui.start_progress();
        }
        let settings = UserSettings::from_config_and_home_dir(
            config,
            config_env.home_dir().map(ToOwned::to_owned),
        )?
        .with_progress(ui.progress().clone());
        // Built-in TUI commands operate from the selected workspace root, just
        // like the command runner. Preserve the invocation directory for the UI.
        let cwd = if tui_options.is_some() {
            maybe_workspace_loader
                .as_ref()
                .map_or(cwd, |loader| loader.workspace_root().to_owned())
        } else {
            cwd
        };
        let command_helper_data = CommandHelperData {
            snapshot_cancel: Default::default(),
            repository_locks: Default::default(),
            released_repository_paths: Default::default(),
            owner_workspace_lock: Default::default(),
            app: self.app,
            cwd,
            string_args,
            matches,
            global_args: args.global_args,
            config_env,
            config_migrations: self.config_migrations,
            raw_config,
            settings,
            revset_extensions: self.revset_extensions.into(),
            commit_template_extensions: self.commit_template_extensions,
            operation_template_extensions: self.operation_template_extensions,
            maybe_workspace_loader,
            store_factories: self.store_factories,
            working_copy_factories: self.working_copy_factories,
            workspace_loader_factory: self.workspace_loader_factory,
        };
        let command_helper = CommandHelper {
            data: Rc::new(command_helper_data),
        };
        if let Some((directory, arguments, config)) = tui_options {
            return crate::tui::run(
                &command_helper,
                builtin_tui_worker,
                directory,
                arguments,
                args.tui_revset.as_ref().map(AsRef::as_ref),
                config,
            );
        }
        let dispatch =
            self.dispatch_hooks
                .into_iter()
                .fold(self.dispatch, |old_dispatch, dispatch_hook| {
                    let f = async move |ui: &mut Ui, command_helper: &CommandHelper| {
                        dispatch_hook.call(ui, command_helper, old_dispatch).await
                    };
                    Box::new(AsyncCliDispatchFn(f))
                });
        let result = dispatch.call(ui, &command_helper).await;
        command_helper
            .data
            .store_factories
            .finish_owner_metadata(result.is_ok())
            .map_err(|err| user_error_with_message("Failed to publish owner metadata", err))?;
        result
    }

    #[must_use]
    #[instrument(skip(self))]
    pub fn run(self) -> u8 {
        self.run_impl(false)
    }

    /// Runs the standalone binary with independent built-in storage factories for TUI writes.
    /// Embedded runners retain their configured factories and dispatch hooks via `run()`.
    pub fn run_with_builtin_tui_worker(self) -> u8 {
        self.run_impl(true)
    }

    fn run_impl(mut self, builtin_tui_worker: bool) -> u8 {
        match crate::tui::askpass_subprocess() {
            Ok(true) => return 0,
            Ok(false) => {}
            Err(error) => {
                eprintln!("Error: {error}");
                return 1;
            }
        }
        #[cfg(feature = "git")]
        if let Some(code) = crate::empty_cache::run_worker_if_requested() {
            return code;
        }
        #[cfg(feature = "git")]
        crate::empty_cache::begin_command();
        // Tell crossterm to ignore NO_COLOR (we check it ourselves)
        crossterm::style::force_color_output(true);
        let config = config_from_environment(self.config_layers.drain(..));
        // Set up ui assuming the default config has no conditional variables.
        // If it had, the configuration will be fixed by the next ui.reset().
        let mut ui = Ui::with_config(config.as_ref())
            .expect("default config should be valid, env vars are stringly typed");
        let result = self
            .run_internal(&mut ui, config, builtin_tui_worker)
            .block_on();
        #[cfg(feature = "git")]
        crate::empty_cache::finish_pending(&mut ui);
        let exit_code = handle_command_result(&mut ui, result);
        ui.finalize_pager();
        exit_code
    }
}

fn map_clap_cli_error(err: clap::Error, ui: &Ui, config: &StackedConfig) -> CommandError {
    if let Some(ContextValue::String(cmd)) = err.get(ContextKind::InvalidSubcommand) {
        let remove_useless_error_context = |mut err: clap::Error| {
            // Clap suggests unhelpful subcommands, e.g. `config` for `clone`.
            // We don't want suggestions when we know this isn't a misspelling.
            err.remove(ContextKind::SuggestedSubcommand);
            err.remove(ContextKind::Suggested); // Remove an empty line
            err.remove(ContextKind::Usage); // Also unhelpful for these errors.
            err
        };
        if cmd == "amend" {
            return CommandError::from(remove_useless_error_context(err))
                .hinted(
                    r#"You probably want `kk squash`. You can configure `aliases.amend = ["squash"]` if you want `kk amend` to work."#);
        }
    }
    if let (Some(ContextValue::String(arg)), Some(ContextValue::String(value))) = (
        err.get(ContextKind::InvalidArg),
        err.get(ContextKind::InvalidValue),
    ) && arg.as_str() == "--template <TEMPLATE>"
        && value.is_empty()
    {
        // Suppress the error, it's less important than the original error.
        if let Ok(template_aliases) = load_template_aliases(ui, config) {
            return CommandError::from(err).hinted(format_template_aliases_hint(&template_aliases));
        }
    }
    CommandError::from(err)
}

fn format_template_aliases_hint(template_aliases: &TemplateAliasesMap) -> String {
    let mut hint = String::from("The following template aliases are defined:\n");
    hint.push_str(
        &template_aliases
            .symbol_names()
            .sorted_unstable()
            .map(|name| format!("- {name}"))
            .join("\n"),
    );
    hint
}

pub fn shell_quote(s: &str) -> Cow<'_, str> {
    // shlex::try_quote fails if `s` has a nul byte, which
    // shouldn't usually happen. Fall back to unquoted on error.
    shlex::try_quote(s).unwrap_or(s.into())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::*;

    #[test]
    fn tui_options_are_not_forwarded_to_backend_commands() {
        for revset in [vec!["-r", "@-"], vec!["-r@-"], vec!["-r=@-"]] {
            let mut arguments = vec![
                "kk",
                "--config",
                "-r=literal",
                "--at-op",
                "-rvalue",
                "-R",
                "-repo",
                "--config-file=-relative",
            ];
            let expected: Vec<OsString> = arguments[1..].iter().map(OsString::from).collect();
            arguments.extend(revset);
            let arguments: Vec<String> = arguments.into_iter().map(String::from).collect();
            assert_eq!(
                tui_global_args(&crate::cli_args::Args::command(), &arguments),
                expected
            );
        }
    }

    #[test]
    fn test_parse_index_or_match_choice() {
        let candidates = ["qpvuntsm", "kkmpptxz", "kmkuslsw"];
        let parse = |input: &str| {
            parse_index_or_match_choice(input, &candidates, |candidate, input| {
                candidate.starts_with(&input.to_ascii_lowercase())
            })
        };

        // Indices are 1-based
        assert_eq!(parse("1"), Ok(0));
        assert_eq!(parse("3"), Ok(2));

        // Anything else is passed to the matcher
        assert_eq!(parse("qp"), Ok(0));
        assert_eq!(parse("QP"), Ok(0));
        assert_eq!(parse("kk"), Ok(1));
        // "q" isn't special, and is matched like any other prefix
        assert_eq!(parse("q"), Ok(0));
        assert_eq!(parse("Q"), Ok(0));
        assert_eq!(
            parse("k"),
            Err("ambiguous response: matches more than one choice")
        );
        assert_eq!(parse("z"), Err("unrecognized response"));
        assert_eq!(parse("0"), Err("unrecognized response"));
        assert_eq!(parse("4"), Err("unrecognized response"));
        assert_eq!(parse("01"), Err("unrecognized response"));
        assert_eq!(parse("+1"), Err("unrecognized response"));
    }

    #[test]
    fn test_parse_index_or_match_choice_number_as_match() {
        // Helper contract only (the matcher is supplied by the caller);
        // next/prev and converge never match digits, since change IDs have no
        // digits.
        // Numbers that aren't exact indices can still match a candidate
        let candidates = ["2245ef74", "0133fd16", "9439bf06"];
        let parse = |input: &str| {
            parse_index_or_match_choice(input, &candidates, |candidate, input| {
                candidate.starts_with(input)
            })
        };
        // Indices take precedence over matches
        assert_eq!(parse("2"), Ok(1));
        assert_eq!(parse("22"), Ok(0));
        assert_eq!(parse("01"), Ok(1));
        assert_eq!(parse("9"), Ok(2));
    }

    #[test]
    fn test_parse_index_or_change_id_choice() {
        let change_id = |hex: &str| ChangeId::try_from_reverse_hex(hex).unwrap();
        let parse = |input: &str, candidates: &[ChangeId]| {
            parse_index_or_change_id_choice(input, candidates, |id| id)
        };

        let candidates = [
            change_id("qpvuntsm"),
            change_id("kkmpptxz"),
            change_id("kmkuslsw"),
        ];
        // Indices are 1-based
        assert_eq!(parse("1", &candidates), Ok(0));
        assert_eq!(parse("3", &candidates), Ok(2));
        // Anything else is matched as a change ID prefix, case-insensitively
        assert_eq!(parse("qp", &candidates), Ok(0));
        assert_eq!(parse("QP", &candidates), Ok(0));
        assert_eq!(parse("kk", &candidates), Ok(1));
        assert_eq!(
            parse("k", &candidates),
            Err("ambiguous response: matches more than one choice")
        );
        assert_eq!(parse("z", &candidates), Err("unrecognized response"));
        // With 3 candidates, these are not valid indices and are rejected
        // (change ID prefixes contain no digits)
        assert_eq!(parse("0", &candidates), Err("unrecognized response"));
        assert_eq!(parse("4", &candidates), Err("unrecognized response"));
        assert_eq!(parse("22", &candidates), Err("unrecognized response"));
        assert_eq!(parse("01", &candidates), Err("unrecognized response"));
        assert_eq!(parse("+1", &candidates), Err("unrecognized response"));
        // "a" is outside the change ID alphabet.
        assert_eq!(parse("a", &candidates), Err("unrecognized response"));

        // Whether "22" is rejected depends on the number of candidates: with at
        // least 22 candidates, it's a valid index
        let many_candidates = (0..22)
            .map(|i| ChangeId::new(vec![i; 4]))
            .collect::<Vec<_>>();
        assert_eq!(parse("22", &many_candidates), Ok(21));
        assert_eq!(parse("23", &many_candidates), Err("unrecognized response"));

        // Candidates may share a change ID (e.g. divergent commits); indices
        // still disambiguate.
        let candidates = [
            change_id("qpvuntsm"),
            change_id("qpvuntsm"),
            change_id("zsuskuln"),
        ];
        assert_eq!(
            parse("qpvuntsm", &candidates),
            Err("ambiguous response: matches more than one choice")
        );
        assert_eq!(
            parse("qp", &candidates),
            Err("ambiguous response: matches more than one choice")
        );
        assert_eq!(parse("1", &candidates), Ok(0));
        assert_eq!(parse("2", &candidates), Ok(1));
    }
}
