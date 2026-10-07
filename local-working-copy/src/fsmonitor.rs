// Copyright 2023 The Jujutsu Authors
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

//! Filesystem monitor tool interface.
//!
//! Interfaces with a filesystem monitor tool to efficiently query for
//! filesystem updates, without having to crawl the entire working copy. This is
//! particularly useful for large working copies, or for working copies for
//! which it's expensive to materialize files, such those backed by a network or
//! virtualized filesystem.

#![warn(missing_docs)]

use std::path::PathBuf;

use jj_config::config::ConfigGetError;
use jj_config::settings::UserSettings;

/// Config for Watchman filesystem monitor (<https://facebook.github.io/watchman/>).
#[derive(Eq, PartialEq, Clone, Debug)]
pub struct WatchmanConfig {
    /// Whether to use triggers to monitor for changes in the background.
    pub register_trigger: bool,
}

/// The recognized kinds of filesystem monitors.
#[derive(Eq, PartialEq, Clone, Debug)]
pub enum FsmonitorSettings {
    /// The Watchman filesystem monitor (<https://facebook.github.io/watchman/>).
    Watchman(WatchmanConfig),

    /// Only used in tests.
    Test {
        /// The set of changed files to pretend that the filesystem monitor is
        /// reporting.
        changed_files: Vec<PathBuf>,
    },

    /// No filesystem monitor. This is the default if nothing is configured, but
    /// also makes it possible to turn off the monitor on a case-by-case basis
    /// when the user gives an option like `--config=fsmonitor.backend=none`;
    /// useful when e.g. doing analysis of snapshot performance.
    None,
}

impl FsmonitorSettings {
    /// Creates an `FsmonitorSettings` from a `config`.
    pub fn from_settings(settings: &UserSettings) -> Result<Self, ConfigGetError> {
        let name = "fsmonitor.backend";
        match settings.get_string(name)?.as_ref() {
            "watchman" => Ok(Self::Watchman(WatchmanConfig {
                register_trigger: settings
                    .get_bool("fsmonitor.watchman.register-snapshot-trigger")?,
            })),
            "test" => Err(ConfigGetError::Type {
                name: name.to_owned(),
                error: "Cannot use test fsmonitor in real repository".into(),
                source_path: None,
            }),
            "none" => Ok(Self::None),
            other => Err(ConfigGetError::Type {
                name: name.to_owned(),
                error: format!("Unknown fsmonitor kind: {other}").into(),
                source_path: None,
            }),
        }
    }
}

/// Shares monitor endpoint discovery across the threads of a long-lived client.
#[derive(Clone, Default)]
pub struct FsmonitorSession {
    #[cfg(feature = "watchman")]
    socket: std::sync::Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
}

impl FsmonitorSession {
    /// Reuses discovered endpoints for queries made on this thread.
    pub fn run<T>(&self, run: impl FnOnce() -> T) -> T {
        #[cfg(feature = "watchman")]
        {
            watchman::SESSION_SOCKET.sync_scope(self.socket.clone(), run)
        }
        #[cfg(not(feature = "watchman"))]
        run()
    }
}

/// Filesystem monitor integration using Watchman
/// (<https://facebook.github.io/watchman/>). Requires `watchman` to already be
/// installed on the system.
#[cfg(feature = "watchman")]
pub mod watchman {
    use std::collections::HashMap;
    use std::fs;
    use std::io;
    use std::io::Write as _;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;

    use itertools::Itertools as _;
    use thiserror::Error;
    use tracing::info;
    use tracing::instrument;
    use watchman_client::expr;
    use watchman_client::prelude::Clock as InnerClock;
    use watchman_client::prelude::ClockSpec;
    use watchman_client::prelude::NameOnly;
    use watchman_client::prelude::QueryRequestCommon;
    use watchman_client::prelude::QueryResult;
    use watchman_client::prelude::TriggerRequest;

    tokio::task_local! {
        pub(super) static SESSION_SOCKET: Arc<std::sync::Mutex<Option<PathBuf>>>;
    }

    fn socket_cache_path() -> Option<PathBuf> {
        let directory = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let cache = if cfg!(target_os = "macos") {
            directory("HOME")?.join("Library/Caches")
        } else if cfg!(unix) {
            directory("XDG_CACHE_HOME").or_else(|| directory("HOME").map(|p| p.join(".cache")))?
        } else {
            return None;
        };

        Some(cache.join("kk/watchman-socket"))
    }

    fn read_socket(cache: &Path) -> Option<PathBuf> {
        // Ignore special files and oversized entries before reading a corrupt cache.
        let metadata = cache.symlink_metadata().ok()?;
        if !metadata.is_file() || metadata.len() > 4096 {
            return None;
        }

        let path = PathBuf::from(fs::read_to_string(cache).ok()?);
        path.is_absolute().then_some(path)
    }

    fn write_socket(cache: &Path, socket: &Path) -> io::Result<()> {
        let directory = cache.parent().unwrap();
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(socket.as_os_str().as_encoded_bytes())?;
        file.persist(cache)?;
        Ok(())
    }

    async fn connect_to(path: &Path) -> Result<watchman_client::Client, watchman_client::Error> {
        watchman_client::Connector::new()
            .unix_domain_socket(path)
            .connect()
            .await
    }

    async fn connect() -> Result<watchman_client::Client, watchman_client::Error> {
        if std::env::var_os("WATCHMAN_SOCK").is_some() {
            return watchman_client::Connector::new().connect().await;
        }

        let session = SESSION_SOCKET.try_with(Arc::clone).ok();
        let previous = session.as_ref().and_then(|s| s.lock().unwrap().clone());
        if let (Some(socket), Some(path)) = (&session, &previous) {
            if let Ok(client) = connect_to(path).await {
                return Ok(client);
            }

            let mut cached = socket.lock().unwrap();
            if *cached == previous {
                *cached = None;
            }
        }

        let cache = socket_cache_path();
        if let Some(path) = cache.as_deref().and_then(read_socket)
            && previous.as_ref() != Some(&path)
            && let Ok(client) = connect_to(&path).await
        {
            if let Some(socket) = session {
                *socket.lock().unwrap() = Some(path);
            }

            return Ok(client);
        }

        let client = watchman_client::Connector::new().connect().await?;
        // The connected daemon can report the endpoint originally discovered
        // by the CLI. Cache only the path: each query still gets a live client
        // on its own Tokio runtime, with its original clock and sync semantics.
        if (session.is_some() || cache.is_some())
            && let Ok(response) = client
                .generic_request::<_, watchman_client::pdu::GetSockNameResponse>(["get-sockname"])
                .await
            && response.error.is_none()
            && let Some(path) = response.sockname
            && path.is_absolute()
        {
            if let Some(cache) = cache
                && let Err(err) = write_socket(&cache, &path)
            {
                tracing::debug!(?err, "Could not cache Watchman socket");
            }

            if let Some(socket) = session {
                *socket.lock().unwrap() = Some(path);
            }
        }

        Ok(client)
    }

    #[cfg(unix)]
    #[test]
    fn socket_cache_replaces_only_complete_paths() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = temp.path().join("kk/watchman-socket");
        assert_eq!(read_socket(&cache), None);
        let first = Path::new("/a socket");
        let second = Path::new("/another/socket");
        write_socket(&cache, first)?;
        assert_eq!(read_socket(&cache).as_deref(), Some(first));

        std::thread::scope(|scope| {
            for path in [first, second] {
                let cache = &cache;
                scope.spawn(move || {
                    for _ in 0..16 {
                        write_socket(cache, path).unwrap();
                        let current = read_socket(cache).unwrap();
                        assert!(current == first || current == second);
                    }
                });
            }
        });

        fs::write(&cache, "relative")?;
        assert_eq!(read_socket(&cache), None);
        fs::write(&cache, [0xff])?;
        assert_eq!(read_socket(&cache), None);
        Ok(())
    }

    /// Represents an instance in time from the perspective of the filesystem
    /// monitor.
    ///
    /// This can be used to perform incremental queries. When making a query,
    /// the result will include an associated "clock" representing the time
    /// that the query was made. By passing the same clock into a future
    /// query, we inform the filesystem monitor that we only wish to get
    /// changed files since the previous point in time.
    #[derive(Clone, Debug)]
    pub struct Clock(InnerClock);

    impl From<crate::protos::local_working_copy::WatchmanClock> for Clock {
        fn from(clock: crate::protos::local_working_copy::WatchmanClock) -> Self {
            use crate::protos::local_working_copy::watchman_clock::WatchmanClock;
            let watchman_clock = clock.watchman_clock.unwrap();
            let clock = match watchman_clock {
                WatchmanClock::StringClock(string_clock) => {
                    InnerClock::Spec(ClockSpec::StringClock(string_clock))
                }
                WatchmanClock::UnixTimestamp(unix_timestamp) => {
                    InnerClock::Spec(ClockSpec::UnixTimestamp(unix_timestamp))
                }
            };
            Self(clock)
        }
    }

    impl From<Clock> for crate::protos::local_working_copy::WatchmanClock {
        fn from(clock: Clock) -> Self {
            use crate::protos::local_working_copy::watchman_clock;
            let Clock(clock) = clock;
            let watchman_clock = match clock {
                InnerClock::Spec(ClockSpec::StringClock(string_clock)) => {
                    watchman_clock::WatchmanClock::StringClock(string_clock)
                }
                InnerClock::Spec(ClockSpec::UnixTimestamp(unix_timestamp)) => {
                    watchman_clock::WatchmanClock::UnixTimestamp(unix_timestamp)
                }
                InnerClock::ScmAware(_) => {
                    unimplemented!("SCM-aware Watchman clocks not supported")
                }
            };
            Self {
                watchman_clock: Some(watchman_clock),
            }
        }
    }

    /// Error from the Watchman filesystem monitor.
    #[derive(Debug, Error)]
    pub enum Error {
        /// Failed to connect to the Watchman server.
        #[error("Could not connect to Watchman")]
        WatchmanConnectError(#[source] watchman_client::Error),

        /// Failed to canonicalize the working copy root path.
        #[error("Could not canonicalize working copy root path")]
        CanonicalizeRootError(#[source] std::io::Error),

        /// Watchman failed to resolve the working copy root path.
        #[error("Watchman failed to resolve the working copy root path")]
        ResolveRootError(#[source] watchman_client::Error),

        /// A Watchman query failed.
        #[error("Failed to query Watchman")]
        WatchmanQueryError(#[source] watchman_client::Error),

        /// Failed to register a Watchman trigger.
        #[error("Failed to register Watchman trigger")]
        WatchmanTriggerError(#[source] watchman_client::Error),
    }

    /// Handle to the underlying Watchman instance.
    pub struct Fsmonitor {
        client: Arc<watchman_client::Client>,
        resolved_root: watchman_client::ResolvedRoot,
    }

    /// One independently clocked request in a shared-connection batch.
    pub struct ChangesRequest {
        /// Workspace whose relative paths are returned.
        pub root: PathBuf,
        /// Trigger policy for this workspace.
        pub config: super::WatchmanConfig,
        /// Last successfully snapshotted clock.
        pub since: Option<Clock>,
    }

    /// A successful incremental result, or a reason to use a full snapshot.
    pub type ChangesResult =
        Result<(Clock, Option<Vec<PathBuf>>), Box<dyn std::error::Error + Send + Sync>>;

    /// Shares connection/runtime setup without combining independent clocks.
    pub async fn query_changed_files_many(requests: Vec<ChangesRequest>) -> Vec<ChangesResult> {
        let count = requests.len();
        if count == 0 {
            return Vec::new();
        }
        let query = async {
            info!(queries = count, "Using shared Watchman connection");
            let client = Arc::new(connect().await?);
            let mut policies = HashMap::new();
            let mut results = Vec::with_capacity(count);
            for request in requests {
                let result: ChangesResult = async {
                    let monitor = Fsmonitor::resolve(client.clone(), &request.root).await?;
                    let root = monitor.resolved_root.project_root().to_owned();
                    if request.config.register_trigger || policies.get(&root) != Some(&false) {
                        monitor.configure(&request.config).await?;
                        policies.insert(root, request.config.register_trigger);
                    }
                    Ok(monitor.query_changed_files(request.since).await?)
                }
                .await;
                results.push(result);
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(results)
        };
        let results = match tokio::runtime::Handle::try_current() {
            Ok(_) => query.await,
            Err(_) => match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(query),
                Err(err) => Err(Box::new(err) as Box<dyn std::error::Error + Send + Sync>),
            },
        };
        match results {
            Ok(results) => results,
            Err(err) => (0..count)
                .map(|_| Err(Box::new(std::io::Error::other(err.to_string())) as _))
                .collect(),
        }
    }

    /// Queries changes from either a Tokio or a synchronous command executor.
    pub async fn query_changed_files(
        root: &Path,
        config: &super::WatchmanConfig,
        previous_clock: Option<Clock>,
    ) -> Result<(Clock, Option<Vec<PathBuf>>), Box<dyn std::error::Error + Send + Sync>> {
        let query = async || {
            let monitor = Fsmonitor::init(root, config).await?;
            Ok(monitor.query_changed_files(previous_clock).await?)
        };
        match tokio::runtime::Handle::try_current() {
            Ok(_) => query().await,
            Err(_) => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(query())
            }
        }
    }

    impl Fsmonitor {
        /// Initialize the Watchman filesystem monitor. If it's not already
        /// running, this will start it and have it crawl the working
        /// copy to build up its in-memory representation of the
        /// filesystem, which may take some time.
        #[instrument]
        pub async fn init(
            working_copy_path: &Path,
            config: &super::WatchmanConfig,
        ) -> Result<Self, Error> {
            info!("Initializing Watchman filesystem monitor...");
            let client = connect().await.map_err(Error::WatchmanConnectError)?;
            let monitor = Self::resolve(Arc::new(client), working_copy_path).await?;
            monitor.configure(config).await?;
            Ok(monitor)
        }

        async fn resolve(
            client: Arc<watchman_client::Client>,
            working_copy_path: &Path,
        ) -> Result<Self, Error> {
            let working_copy_root = watchman_client::CanonicalPath::canonicalize(working_copy_path)
                .map_err(Error::CanonicalizeRootError)?;
            let resolved_root = client
                .resolve_root(working_copy_root)
                .await
                .map_err(Error::ResolveRootError)?;

            Ok(Self {
                client,
                resolved_root,
            })
        }

        async fn configure(&self, config: &super::WatchmanConfig) -> Result<(), Error> {
            // Registering the trigger causes an unconditional evaluation of the query, so
            // test if it is already registered first.
            if !config.register_trigger {
                self.unregister_trigger().await?;
            } else if !self.is_trigger_registered().await? {
                self.register_trigger().await?;
            }
            Ok(())
        }

        /// Query for changed files since the previous point in time.
        ///
        /// The returned list of paths is relative to the `working_copy_path`.
        /// If it is `None`, then the caller must crawl the entire working copy
        /// themselves.
        #[instrument(skip(self))]
        pub async fn query_changed_files(
            &self,
            previous_clock: Option<Clock>,
        ) -> Result<(Clock, Option<Vec<PathBuf>>), Error> {
            // TODO: might be better to specify query options by caller, but we
            // shouldn't expose the underlying watchman API too much.
            info!("Querying Watchman for changed files...");
            let QueryResult {
                version: _,
                is_fresh_instance,
                files,
                clock,
                state_enter: _,
                state_leave: _,
                state_metadata: _,
                saved_state_info: _,
                debug: _,
            }: QueryResult<NameOnly> = self
                .client
                .query(
                    &self.resolved_root,
                    QueryRequestCommon {
                        since: previous_clock.map(|Clock(clock)| clock),
                        // A fresh instance always triggers a full working-copy scan.
                        empty_on_fresh_instance: true,
                        expression: Some(self.build_exclude_expr()),
                        ..Default::default()
                    },
                )
                .await
                .map_err(Error::WatchmanQueryError)?;

            let clock = Clock(clock);
            if is_fresh_instance {
                // The Watchman documentation states that if it was a fresh
                // instance, we need to delete any tree entries that didn't appear
                // in the returned list of changed files. For now, the caller will
                // handle this by manually crawling the working copy again.
                Ok((clock, None))
            } else {
                let paths = files
                    .unwrap_or_default()
                    .into_iter()
                    .map(|NameOnly { name }| name.into_inner())
                    .collect_vec();
                Ok((clock, Some(paths)))
            }
        }

        /// Return whether or not a trigger has been registered already.
        #[instrument(skip(self))]
        pub async fn is_trigger_registered(&self) -> Result<bool, Error> {
            info!("Checking for an existing Watchman trigger...");
            Ok(self
                .client
                .list_triggers(&self.resolved_root)
                .await
                .map_err(Error::WatchmanTriggerError)?
                .triggers
                .iter()
                .any(|t| t.name == "jj-background-monitor"))
        }

        /// Register trigger for changed files.
        #[instrument(skip(self))]
        async fn register_trigger(&self) -> Result<(), Error> {
            info!("Registering Watchman trigger...");
            let null = if cfg!(windows) { ">NUL" } else { ">/dev/null" };
            self.client
                .register_trigger(
                    &self.resolved_root,
                    TriggerRequest {
                        name: "jj-background-monitor".to_string(),
                        command: vec![
                            "jj".to_string(),
                            "--quiet".to_string(),
                            "util".to_string(),
                            "snapshot".to_string(),
                        ],
                        expression: Some(self.build_exclude_expr()),
                        stderr: Some(null.into()),
                        stdout: Some(null.into()),
                        ..Default::default()
                    },
                )
                .await
                .map_err(Error::WatchmanTriggerError)?;
            Ok(())
        }

        /// Register trigger for changed files.
        #[instrument(skip(self))]
        async fn unregister_trigger(&self) -> Result<(), Error> {
            info!("Unregistering Watchman trigger...");
            self.client
                .remove_trigger(&self.resolved_root, "jj-background-monitor")
                .await
                .map_err(Error::WatchmanTriggerError)?;
            Ok(())
        }

        /// Build an exclude expr for `working_copy_path`.
        fn build_exclude_expr(&self) -> expr::Expr {
            // TODO: consider parsing `.gitignore`.
            let exclude_dirs = [Path::new(".git"), Path::new(".kk"), Path::new(".jj")];
            let excludes = itertools::chain(
                // the directories themselves
                [expr::Expr::Name(expr::NameTerm {
                    paths: exclude_dirs.iter().map(|&name| name.to_owned()).collect(),
                    wholename: true,
                })],
                // and all files under the directories
                exclude_dirs.iter().map(|&name| {
                    expr::Expr::DirName(expr::DirNameTerm {
                        path: name.to_owned(),
                        depth: None,
                    })
                }),
            )
            .collect();
            expr::Expr::Not(Box::new(expr::Expr::Any(excludes)))
        }
    }
}
