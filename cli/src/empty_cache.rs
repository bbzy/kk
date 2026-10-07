// Copyright 2026 The Jujutsu Authors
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

//! Detached calculation of merge-empty presentation hints.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use jj_lib::backend::BackendError;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::content_hash::blake2b_hash;
use jj_lib::default_backend_factories::default_backend_factories;
use jj_lib::files::FileMergeHunkLevel;
use jj_lib::hex_util;
use jj_lib::merge::SameChange;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::repo::Repo;
use jj_lib::repo::RepoLoader;
use jj_lib::settings::UserSettings;
use pollster::FutureExt as _;
use serde::Deserialize;
use serde::Serialize;

use crate::ui::Ui;

const WORKER_ENV: &str = "KK_INTERNAL_EMPTY_WORKER";

#[derive(Clone, Deserialize, Serialize)]
struct Request {
    repo: PathBuf,
    operation: String,
    context: String,
    hunk_level: String,
    same_change: String,
    commits: BTreeSet<String>,
}

type Requests = BTreeMap<(PathBuf, String, String), Request>;

struct Dispatcher {
    seen: BTreeSet<(PathBuf, String, String, String)>,
    sender: mpsc::Sender<Request>,
    writer: thread::JoinHandle<Vec<String>>,
}

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static DISPATCHER: RefCell<Option<Dispatcher>> = const { RefCell::new(None) };
}

pub(crate) fn begin_command() {
    drop(finish_dispatcher());
    ENABLED.set(true);
}

pub(crate) fn request(repo: &dyn Repo, commit: &Commit) {
    if commit
        .missing_parent_ids()
        .map_or(true, |ids| !ids.is_empty())
    {
        return;
    }
    let Some(cache) = repo.store().empty_cache() else {
        return;
    };
    if !ENABLED.get() {
        return;
    }
    DISPATCHER.with_borrow_mut(|dispatcher| {
        let dispatcher = dispatcher.get_or_insert_with(|| {
            let (sender, receiver) = mpsc::channel();
            Dispatcher {
                seen: BTreeSet::new(),
                sender,
                writer: thread::spawn(move || dispatch_requests(receiver)),
            }
        });
        let key = (
            cache.repo_path().to_owned(),
            repo.base_repo().op_id().hex(),
            cache.context().to_owned(),
            commit.id().hex(),
        );
        if !dispatcher.seen.insert(key) {
            return;
        }
        let request = Request {
            repo: cache.repo_path().to_owned(),
            operation: repo.base_repo().op_id().hex(),
            context: cache.context().to_owned(),
            hunk_level: match repo.store().merge_options().hunk_level {
                FileMergeHunkLevel::Line => "line",
                FileMergeHunkLevel::Word => "word",
            }
            .to_owned(),
            same_change: match repo.store().merge_options().same_change {
                SameChange::Accept => "accept",
                SameChange::Keep => "keep",
            }
            .to_owned(),
            commits: BTreeSet::from([commit.id().hex()]),
        };
        drop(dispatcher.sender.send(request));
    });
}

/// Flushes the final request batch; never waits for tree merging.
pub(crate) fn finish_pending(ui: &mut Ui) {
    ENABLED.set(false);
    for error in finish_dispatcher() {
        drop(writeln!(
            ui.warning_default(),
            "Could not start merge-empty calculation: {error}"
        ));
    }
}

fn finish_dispatcher() -> Vec<String> {
    let Some(dispatcher) = DISPATCHER.with_borrow_mut(Option::take) else {
        return Vec::new();
    };
    drop(dispatcher.sender);
    dispatcher
        .writer
        .join()
        .unwrap_or_else(|_| vec!["request dispatcher failed".to_owned()])
}

fn dispatch_requests(receiver: mpsc::Receiver<Request>) -> Vec<String> {
    let mut errors = BTreeSet::new();
    while let Ok(first) = receiver.recv() {
        let mut batch = vec![first];
        while batch.len() < 64 {
            match receiver.recv_timeout(Duration::from_millis(10)) {
                Ok(request) => batch.push(request),
                Err(_) => break,
            }
        }
        let mut requests = Requests::new();
        for request in batch {
            let key = (
                request.repo.clone(),
                request.operation.clone(),
                request.context.clone(),
            );
            if let Some(existing) = requests.get_mut(&key) {
                existing.commits.extend(request.commits);
            } else {
                requests.insert(key, request);
            }
        }
        let mut repositories: BTreeMap<PathBuf, Vec<Request>> = BTreeMap::new();
        for (_, request) in requests {
            repositories
                .entry(request.repo.clone())
                .or_default()
                .push(request);
        }
        for (repo, requests) in repositories {
            if let Err(error) = enqueue(&repo, &requests) {
                errors.insert(error.to_string());
            }
        }
    }
    errors.into_iter().collect()
}

fn open_lock(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn enqueue(repo: &Path, requests: &[Request]) -> io::Result<()> {
    let root = repo.join("empty-cache");
    let pending = root.join("pending");
    for directory in [&root, &pending] {
        match fs::create_dir(directory) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let queue_lock = open_lock(&root.join("queue.lock"))?;
    queue_lock.lock()?;
    let active = read_request(&root.join("active.json"));
    for request in requests {
        let mut request = request.clone();
        if let Some(active) = &active
            && same_request(active, &request)
        {
            request.commits.retain(|id| !active.commits.contains(id));
        }
        if request.commits.is_empty() {
            continue;
        }
        let key = blake2b_hash(&vec![request.context.clone(), request.operation.clone()]);
        let destination = pending.join(format!("{}.json", hex_util::encode_hex(&key)));
        if let Some(queued) = read_request(&destination)
            && same_request(&queued, &request)
        {
            request.commits.extend(queued.commits);
        }
        let mut file = tempfile::NamedTempFile::new_in(&pending)?;
        serde_json::to_writer(file.as_file_mut(), &request)?;
        file.persist(destination).map_err(|err| err.error)?;
    }

    let worker = open_lock(&root.join("worker.lock"))?;
    if worker.try_lock().is_err() {
        return Ok(());
    }
    drop(worker);

    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("worker.log"))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .env(WORKER_ENV, &root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: setsid is async-signal-safe; the child touches no Rust state.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x00000008 | 0x00000200);
    }
    let mut child = command.spawn()?;
    std::thread::spawn(move || {
        drop(child.wait());
    });
    Ok(())
}

fn read_request(path: &Path) -> Option<Request> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn same_request(left: &Request, right: &Request) -> bool {
    left.repo == right.repo && left.operation == right.operation && left.context == right.context
}

pub(crate) fn run_worker_if_requested() -> Option<u8> {
    let root = PathBuf::from(std::env::var_os(WORKER_ENV)?);
    Some(match run_worker(&root) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Merge-empty calculation failed: {err}");
            1
        }
    })
}

fn run_worker(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let worker = open_lock(&root.join("worker.lock"))?;
    if worker.try_lock().is_err() {
        return Ok(());
    }
    let queue_lock = open_lock(&root.join("queue.lock"))?;
    let active = root.join("active.json");
    loop {
        queue_lock.lock()?;
        let next = fs::read_dir(root.join("pending"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            });
        if !active.exists() && next.is_none() {
            // Serialize the final empty check and worker-lock release with new
            // producers. A producer can then always start a replacement worker.
            drop(worker);
            return Ok(());
        }
        // A surviving active request belongs to a crashed worker and is replayed.
        if !active.exists()
            && let Some(path) = next
        {
            fs::rename(path, &active)?;
        }
        queue_lock.unlock()?;
        if let Err(err) = process_request(&active).block_on() {
            eprintln!("Merge-empty request failed: {err}");
        }
        queue_lock.lock()?;
        fs::remove_file(&active)?;
        queue_lock.unlock()?;
    }
}

async fn process_request(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let request: Request = serde_json::from_slice(&fs::read(path)?)?;
    // Capture a consistent Store/Index. Release the maintenance lock between
    // commits, so this batch does not monopolize it for its entire duration.
    let maintenance = fs::OpenOptions::new()
        .read(true)
        .open(request.repo.join("maintenance.lock"))?;
    if maintenance.try_lock_shared().is_err() {
        return Ok(());
    }
    for journal in [
        "shallow-journal",
        "unshallow-journal",
        "shallow-fetch-journal",
        "bundle-import-journal",
    ] {
        if request.repo.join(journal).exists() {
            return Ok(());
        }
    }
    let mut config = StackedConfig::with_defaults();
    let mut layer = ConfigLayer::empty(ConfigSource::User);
    layer.set_value("merge.hunk-level", request.hunk_level)?;
    layer.set_value("merge.same-change", request.same_change)?;
    config.add_layer(layer);
    let settings = UserSettings::from_config_and_home_dir(config, None)?;
    let loader =
        default_backend_factories().load_repo(&settings, &request.repo)?;
    let operation_id =
        OperationId::try_from_hex(&request.operation).ok_or("invalid operation ID")?;
    let data = loader.op_store().read_operation(&operation_id).await?;
    let operation = Operation::new(loader.op_store().clone(), operation_id, data);
    // Never rebuild or publish an index on behalf of presentation work.
    let repo = loader.load_at_readonly(&operation).await?;
    let Some(cache) = repo.store().empty_cache() else {
        return Ok(());
    };
    if cache.context() != request.context {
        return Ok(());
    }
    maintenance.unlock()?;
    for id in request.commits {
        if maintenance.try_lock_shared().is_err() || !cache.history_is_current(repo.store()) {
            return Ok(());
        }
        // Operation GC may have removed the snapshot between two calculations.
        loader.op_store().read_operation(repo.op_id()).await?;
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let id = CommitId::try_from_hex(&id).ok_or("invalid commit ID")?;
            let commit = repo.store().get_commit_async(&id).await?;
            match commit.is_empty(repo.index()).await {
                Ok(_) | Err(BackendError::MissingParentHistory { .. }) => Ok(()),
                Err(err) => Err(err.into()),
            }
        }
        .await;
        if let Err(err) = result {
            eprintln!("Could not calculate empty for {id}: {err}");
        }
        maintenance.unlock()?;
    }
    Ok(())
}
