// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write;
use std::os::fd::AsRawFd as _;
use std::os::fd::FromRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use base64::Engine as _;

use crate::artifacts;
use crate::protocol;
use crate::protocol::RemoteJob;
use crate::protocol::RemotePhase;
use crate::protocol::Request;
use crate::protocol::Response;
use crate::protocol::Task;
use crate::source::RepositoryTarget;
use crate::source::SourceBackend;
use crate::util;

fn state_root() -> Result<PathBuf> {
    let base = if let Some(root) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(root).join("kk/remote-build")
    } else {
        PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?)
            .join(".local/state/kk/remote-build")
    };
    util::private_dir(&base)?;
    Ok(base.canonicalize()?)
}

fn job_dir(id: &str) -> Result<PathBuf> {
    util::validate_id(id)?;
    Ok(state_root()?.join("jobs").join(id))
}

fn artifact_directory(task: &Task) -> Result<PathBuf> {
    util::relative(&task.artifact_slot)?;
    ensure!(
        task.artifact_slot.components().count() == 2,
        "invalid artifact slot"
    );
    Ok(state_root()?.join("artifacts").join(&task.artifact_slot))
}

fn artifact_lock(task: &Task) -> Result<File> {
    let key = util::digest(artifact_directory(task)?.as_os_str().as_encoded_bytes());
    util::lock_file(
        &state_root()?
            .join("locks/artifacts")
            .join(format!("{key}.lock")),
    )
}

fn inspect(id: &str) -> Result<RemoteJob> {
    let directory = job_dir(id)?;
    let mut job: RemoteJob = util::read_json(&directory.join("job.json"))?;
    if !job.phase.terminal() && !util::lock_busy(&util::lock_file(&directory.join("lease"))?)? {
        job.phase = RemotePhase::Interrupted;
        job.error = Some(
            "task owner exited before recording completion; remote execution is not automatically \
             retried"
                .into(),
        );
    }
    Ok(job)
}

fn layout(task: &Task) -> Result<(PathBuf, PathBuf, bool)> {
    let base = task.remote_dir.clone().unwrap_or_else(|| {
        std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    });
    ensure!(base.is_absolute(), "remote-dir must be absolute");
    let roots: Vec<_> = task
        .repositories
        .iter()
        .filter(|repo| repo.parent.is_none())
        .collect();
    for repo in &roots {
        ensure!(
            !repo.name.is_empty()
                && repo.name != "."
                && repo.name != ".."
                && !repo.name.contains(['/', '\\', ':', '\0']),
            "invalid repository name"
        );
    }
    let work = task.remote_work_dir.clone().unwrap_or_else(|| {
        let root = base.join("kk-work");
        match roots
            .iter()
            .find(|repo| repo.path.as_os_str().is_empty() || repo.path == Path::new("."))
        {
            Some(repo) => root.join(&repo.name),
            None => root,
        }
    });
    let pool = task
        .remote_repo_dir
        .clone()
        .unwrap_or_else(|| base.join("kk-repo"));
    ensure!(work.is_absolute(), "remote-work-dir must be absolute");
    ensure!(pool.is_absolute(), "remote-repo-dir must be absolute");
    Ok((
        util::absolute(Path::new("/"), &work)?,
        pool,
        task.remote_repo_dir.is_some() && roots.len() == 1,
    ))
}

fn repository_targets(
    source: &impl SourceBackend,
    task: &Task,
    work: &Path,
    pool: &Path,
    exact: bool,
) -> Result<Vec<RepositoryTarget>> {
    task.repositories
        .iter()
        .filter(|repo| repo.parent.is_none())
        .map(|repo| {
            let root = util::absolute(work, &repo.path)?;
            if let Some(store) = source.repository_store(&root)? {
                return Ok(RepositoryTarget {
                    path: repo.path.clone(),
                    root,
                    store,
                });
            }
            ensure!(
                !root.exists() || fs::read_dir(&root)?.next().is_none(),
                "new build workspace is not empty: {}",
                root.display()
            );
            let repository = if exact {
                pool.to_path_buf()
            } else {
                pool.join(&repo.name)
            };
            let repository = util::absolute(Path::new("/"), &repository)?;
            ensure!(
                repository != root
                    && !repository.starts_with(&root)
                    && !root.starts_with(&repository),
                "new repository and workspace directories must not overlap"
            );
            let store = match source.repository_store(&repository)? {
                Some(store) => store,
                None => util::absolute(Path::new("/"), &repository.join(".kk/repo"))?,
            };
            Ok(RepositoryTarget {
                path: repo.path.clone(),
                root: repository,
                store,
            })
        })
        .collect()
}

fn resource_lock(directory: &Path, kind: &str, resource: &Path, id: &str) -> Result<File> {
    let key = util::digest(resource.as_os_str().as_encoded_bytes());
    let path = state_root()?
        .join("locks")
        .join(kind)
        .join(format!("{key}.lock"));
    let lock = util::lock_file(&path)?;
    util::lock_with_progress(
        &lock,
        &path,
        &format!("remote {kind} lock for job {id} ({})", resource.display()),
        |message| {
            eprintln!("{message}");
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join("build.log"))?;
            writeln!(log, "{message}")?;
            Ok(())
        },
    )?;
    Ok(lock)
}

fn build_files_journal(work: &Path) -> Result<PathBuf> {
    Ok(state_root()?.join("build-files").join(format!(
        "{}.json",
        util::digest(work.as_os_str().as_encoded_bytes())
    )))
}

pub fn serve(
    source: &impl SourceBackend,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<()> {
    protocol::send(
        writer,
        &Response::Hello {
            version: protocol::VERSION,
            platform: std::env::consts::OS.into(),
        },
    )?;
    let mut artifact_lease = None;
    while !reader.fill_buf()?.is_empty() {
        if let Err(error) = handle(source, reader, writer, &mut artifact_lease) {
            protocol::send(
                writer,
                &Response::Error {
                    message: format!("{error:#}"),
                },
            )?;
            break;
        }
    }

    Ok(())
}

fn handle(
    source: &impl SourceBackend,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    artifact_lease: &mut Option<(String, File)>,
) -> Result<()> {
    match protocol::receive(reader)? {
        Request::Resources => protocol::send(
            writer,
            &Response::Resources {
                resources: crate::resources::sample()?,
            },
        ),
        Request::Prepare { task } => prepare(source, *task, reader, writer),
        Request::Status { id } => {
            let job = inspect(&id)?;
            protocol::send(
                writer,
                &Response::Status {
                    phase: job.phase,
                    exit_code: job.exit_code,
                    error: job.error,
                },
            )
        }
        Request::Logs { id, offset } => {
            let directory = job_dir(&id)?;
            let job = inspect(&id)?;
            let mut bytes = Vec::new();
            if directory.join("build.log").exists() {
                let mut file = File::open(directory.join("build.log"))?;
                ensure!(
                    offset <= file.metadata()?.len(),
                    "log offset is beyond end of file"
                );
                file.seek(SeekFrom::Start(offset))?;
                file.take(65536).read_to_end(&mut bytes)?;
            }
            let next = offset + bytes.len() as u64;
            protocol::send(
                writer,
                &Response::Logs {
                    data: base64::engine::general_purpose::STANDARD.encode(bytes),
                    offset: next,
                    terminal: job.phase.terminal(),
                },
            )
        }
        Request::Artifacts { id } => {
            let job = inspect(&id)?;
            ensure!(
                job.phase == RemotePhase::Succeeded,
                "remote build has no successful artifacts ({:?})",
                job.phase
            );
            artifact_lease.take();
            let lock = artifact_lock(&job.task)?;
            lock.lock_shared()?;
            let directory = artifact_directory(&job.task)?;
            artifacts::verify_published(&directory, &job.manifest, &job.task.namespace, &id)?;
            *artifact_lease = Some((id, lock));
            protocol::send(
                writer,
                &Response::Artifacts {
                    directory,
                    manifest: job.manifest,
                },
            )
        }
        Request::Artifact { id, index } => {
            let job = inspect(&id)?;
            ensure!(
                job.phase == RemotePhase::Succeeded,
                "remote build has no successful artifacts"
            );
            let item = job.manifest.get(index).context("invalid artifact index")?;
            ensure!(
                artifact_lease
                    .as_ref()
                    .is_some_and(|(owner, _)| owner == &id),
                "request artifact manifest before files"
            );
            let root = artifact_directory(&job.task)?;
            let path = util::contained(&root, &item.path)?;
            ensure!(
                fs::symlink_metadata(&path)?.is_file(),
                "artifact is not a regular file"
            );
            let file = File::open(path)?;
            ensure!(file.metadata()?.len() == item.size, "artifact size changed");
            protocol::send(writer, &Response::Artifact { size: item.size })?;
            let copied = std::io::copy(&mut file.take(item.size), writer)?;
            ensure!(copied == item.size, "artifact truncated during transfer");
            writer.flush()?;
            Ok(())
        }
        Request::Start => bail!("Start requires an active synchronization reservation"),
    }
}

fn prepare(
    source: &impl SourceBackend,
    task: Task,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<()> {
    let directory = job_dir(&task.id)?;
    util::relative(&task.build_dir)?;
    for path in &task.repositories {
        util::relative(&path.path)?;
    }
    ensure!(!task.repositories.is_empty(), "empty repository set");
    artifact_directory(&task)?;
    artifacts::patterns(&task.artifacts)?;
    crate::build_files::validate_manifest(&task.build_files)?;
    util::private_dir(&directory)?;
    let lease = util::lock_file(&directory.join("lease"))?;
    match lease.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            let existing: RemoteJob = util::read_json(&directory.join("job.json"))?;
            ensure!(existing.task == task, "job ID reused with different inputs");
            return protocol::send(
                writer,
                &Response::Existing {
                    phase: existing.phase,
                },
            );
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    if directory.join("job.json").exists() {
        let mut existing: RemoteJob = util::read_json(&directory.join("job.json"))?;
        ensure!(existing.task == task, "job ID reused with different inputs");
        if !existing.phase.terminal() {
            existing.phase = RemotePhase::Interrupted;
        }
        return protocol::send(
            writer,
            &Response::Existing {
                phase: existing.phase,
            },
        );
    }
    let mut job = RemoteJob {
        task,
        work_dir: PathBuf::new(),
        pool_dir: PathBuf::new(),
        targets: Vec::new(),
        phase: RemotePhase::Queued,
        exit_code: None,
        error: None,
        manifest: Vec::new(),
    };
    util::write_json(&directory.join("job.json"), &job)?;
    // The reservation remains held while the client invokes kk sync-to. A worker inherits it.
    let (work, pool, exact) = layout(&job.task)?;
    let mut work_paths = std::collections::BTreeSet::from([work.clone()]);
    for repo in &job.task.repositories {
        if repo.parent.is_none() {
            work_paths.insert(util::absolute(&work, &repo.path)?);
        }
    }
    let mut work_locks = Vec::new();
    for path in work_paths {
        work_locks.push(resource_lock(&directory, "work", &path, &job.task.id)?);
    }
    let execution = (|| -> Result<()> {
        job.work_dir = work;
        job.pool_dir = pool;
        crate::build_files::cleanup(&job.work_dir, &build_files_journal(&job.work_dir)?)?;
        job.targets = repository_targets(source, &job.task, &job.work_dir, &job.pool_dir, exact)?;
        let stores: std::collections::BTreeSet<_> = job
            .targets
            .iter()
            .map(|target| target.store.clone())
            .collect();
        let mut pools = Vec::new();
        for store in stores {
            pools.push(resource_lock(&directory, "repo", &store, &job.task.id)?);
        }
        // Do not silently build against independent repositories left over from an older profile.
        let inventory = state_root()?.join("layouts").join(format!(
            "{}.json",
            util::digest(job.work_dir.as_os_str().as_encoded_bytes())
        ));
        let roots: Vec<_> = job
            .task
            .repositories
            .iter()
            .filter(|repo| repo.parent.is_none())
            .map(|repo| (repo.path.clone(), repo.name.clone()))
            .collect();
        if inventory.exists() {
            let previous: Vec<(PathBuf, String)> = util::read_json(&inventory)?;
            ensure!(
                previous.iter().all(|path| roots.contains(path)),
                "repository set shrank; select a fresh remote-dir or inspect the obsolete owned \
                 working directory first"
            );
        }
        fs::create_dir_all(&job.work_dir)?;
        let destinations = source.prepare(&job.task.repositories, &job.targets, &job.work_dir)?;
        util::write_json(&inventory, &roots)?;
        job.phase = RemotePhase::Syncing;
        util::write_json(&directory.join("job.json"), &job)?;
        let cache = state_root()?.join("build-file-cache");
        let staging = directory.join("build-files");
        let missing_build_files =
            crate::build_files::prepare_cached(&cache, &staging, &job.task.build_files)?;
        protocol::send(
            writer,
            &Response::Prepared {
                destinations,
                missing_build_files: missing_build_files.clone(),
            },
        )?;
        ensure!(
            matches!(protocol::receive::<Request>(reader)?, Request::Start),
            "expected Start after synchronization"
        );
        crate::build_files::receive_cached(
            &cache,
            &staging,
            &job.task.build_files,
            &missing_build_files,
            reader,
        )?;
        let warnings = source.checkout(&job.task.repositories, &job.targets, &job.work_dir)?;
        if !warnings.is_empty() {
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join("build.log"))?;
            for warning in warnings {
                eprintln!("Warning: {warning}");
                writeln!(log, "Warning: {warning}")?;
            }
        }
        job.phase = RemotePhase::Running;
        util::write_json(&directory.join("job.json"), &job)?;
        spawn_worker(&directory, &work_locks, &lease, &pools)?;
        protocol::send(writer, &Response::Started)
    })();
    if let Err(error) = execution {
        // After spawning, a lost reply must not change the worker's authoritative result.
        if job.phase != RemotePhase::Running {
            job.phase = RemotePhase::Interrupted;
            job.error = Some(format!("{error:#}"));
            util::write_json(&directory.join("job.json"), &job)?;
        }
        return Err(error);
    }
    Ok(())
}

fn spawn_worker(directory: &Path, work: &[File], lease: &File, pools: &[File]) -> Result<()> {
    let fds: Vec<_> = std::iter::once(lease)
        .chain(work)
        .chain(pools)
        .map(|file| file.as_raw_fd())
        .collect();
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("build.log"))?;
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("remote-build");
    command
        .env("KK_REMOTE_BUILD_INTERNAL", "remote-worker")
        .env("KK_REMOTE_BUILD_JOB", directory)
        .env("KK_REMOTE_BUILD_WORK_LOCKS", work.len().to_string())
        .env(
            "KK_REMOTE_BUILD_LOCKS",
            fds.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        )
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            for &fd in &fds {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    command.spawn().context("start detached remote worker")?;
    Ok(())
}

pub fn worker(source: &impl SourceBackend) -> Result<()> {
    let directory =
        PathBuf::from(std::env::var_os("KK_REMOTE_BUILD_JOB").context("missing worker job")?);
    let fds = std::env::var("KK_REMOTE_BUILD_LOCKS")?
        .split(',')
        .map(str::parse::<i32>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(
        fds.len() >= 2 && fds.iter().all(|fd| *fd > 2),
        "invalid worker leases"
    );
    let mut leases: Vec<File> = fds
        .into_iter()
        .map(|fd| unsafe { File::from_raw_fd(fd) })
        .collect();
    let mut job: RemoteJob = util::read_json(&directory.join("job.json"))?;
    let work_count = std::env::var("KK_REMOTE_BUILD_WORK_LOCKS")?.parse::<usize>()?;
    ensure!(
        work_count > 0 && work_count < leases.len(),
        "invalid work lease count"
    );
    let pools = leases.split_off(1 + work_count);
    let result = execute(source, &directory, &mut job, pools);
    if let Err(error) = result {
        job.phase = RemotePhase::Failed;
        job.error = Some(format!("{error:#}"));
        eprintln!("kk remote-build: {error:#}");
    }
    let result = util::write_json(&directory.join("job.json"), &job);
    // Closing our copies leaves inherited locks held by background descendants.
    // Explicit unlock marks a completed job; abrupt worker exit retains protection.
    for lease in &leases {
        lease.unlock()?;
    }
    result
}

fn execute(
    source: &impl SourceBackend,
    directory: &Path,
    job: &mut RemoteJob,
    pools: Vec<File>,
) -> Result<()> {
    let build = util::contained(&job.work_dir, &job.task.build_dir)?;
    ensure!(
        build.is_dir(),
        "build-dir does not exist: {}",
        build.display()
    );
    artifacts::clean(source, &build, &job.work_dir, &job.task.artifacts)?;
    for pool in &pools {
        pool.unlock()?;
    }
    drop(pools);
    let journal = build_files_journal(&job.work_dir)?;
    let result = (|| -> Result<()> {
        crate::build_files::install(
            &state_root()?.join("build-file-cache"),
            &job.work_dir,
            &job.task.build_files,
            &journal,
        )?;
        let code = util::run_shell(&job.task.command, &build, &job.task.env)?;
        job.exit_code = Some(code);
        ensure!(code == 0, "remote command exited with {code}");
        let staging = directory.join("artifacts");
        job.manifest = artifacts::archive(&build, &staging, &job.task.artifacts)?;
        Ok(())
    })();
    let cleanup = crate::build_files::cleanup(&job.work_dir, &journal);
    let staging = directory.join("artifacts");
    if cleanup.is_err() || result.is_err() {
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        cleanup?;
        result?;
    }
    let lock = artifact_lock(&job.task)?;
    lock.lock()?;
    let result = artifacts::publish(
        &staging,
        &artifact_directory(&job.task)?,
        &job.manifest,
        &job.task.namespace,
        &job.task.id,
    );
    fs::remove_dir_all(&staging)?;
    result?;
    job.phase = RemotePhase::Succeeded;
    Ok(())
}
