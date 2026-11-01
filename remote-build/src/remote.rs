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
use crate::source::SourceBackend;
use crate::util;

fn state_root() -> Result<PathBuf> {
    let base = if let Some(root) = std::env::var_os("WORKSPACE_DIR") {
        PathBuf::from(root).join("kk-remote-build-state")
    } else if let Some(root) = std::env::var_os("XDG_STATE_HOME") {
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

fn storage_root(task: &Task) -> Result<PathBuf> {
    ensure!(
        task.namespace.len() == 64 && task.namespace.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid namespace"
    );
    let base = task.remote_dir.clone().unwrap_or_else(|| {
        std::env::var_os("TEMP_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    });
    ensure!(base.is_absolute(), "remote storage root must be absolute");
    fs::create_dir_all(&base)?;
    let base = base.canonicalize()?.join("kk-remote-build");
    fs::create_dir_all(&base)?;
    ensure!(
        !fs::symlink_metadata(&base)?.file_type().is_symlink(),
        "remote build root cannot be a symlink"
    );
    Ok(base)
}

fn allocate(task: &Task, base: &Path) -> Result<PathBuf> {
    let builds = base.join("work");
    fs::create_dir_all(&builds)?;
    ensure!(
        !fs::symlink_metadata(&builds)?.file_type().is_symlink(),
        "remote work root cannot be a symlink"
    );
    let directory = builds.join(&task.namespace);
    match fs::create_dir(&directory) {
        Ok(()) => util::write_json(&directory.join("owner.json"), &task.namespace)?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                !fs::symlink_metadata(&directory)?.file_type().is_symlink(),
                "remote namespace cannot be a symlink"
            );
            let owner: String = util::read_json(&directory.join("owner.json"))
                .context("remote directory is not owned by kk remote-build")?;
            ensure!(
                owner == task.namespace,
                "remote namespace ownership mismatch"
            );
        }
        Err(error) => return Err(error.into()),
    }
    let work = directory.join("source");
    util::private_dir(&directory)?;
    fs::create_dir_all(&work)?;
    ensure!(
        !fs::symlink_metadata(&work)?.file_type().is_symlink(),
        "remote work directory cannot be a symlink"
    );
    Ok(work)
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
    let result = handle(source, reader, writer);
    if let Err(error) = result {
        protocol::send(
            writer,
            &Response::Error {
                message: format!("{error:#}"),
            },
        )?;
    }
    Ok(())
}

fn handle(
    source: &impl SourceBackend,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<()> {
    match protocol::receive(reader)? {
        Request::Prepare { task } => prepare(source, task, reader, writer),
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
            let directory = job_dir(&id)?.join("artifacts");
            artifacts::verify(&directory, &job.manifest)?;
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
            let root = job_dir(&id)?.join("artifacts");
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
    artifacts::patterns(&task.artifacts)?;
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
        phase: RemotePhase::Queued,
        exit_code: None,
        error: None,
        manifest: Vec::new(),
    };
    util::write_json(&directory.join("job.json"), &job)?;
    // The reservation remains held while the client invokes kk sync-to. A worker inherits it.
    let root = storage_root(&job.task)?;
    let serial_path = root
        .join("locks/work")
        .join(format!("{}.lock", job.task.namespace));
    let serial = util::lock_file(&serial_path)?;
    util::lock_with_progress(
        &serial,
        &serial_path,
        &format!("remote workspace lock for job {}", job.task.id),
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
    let execution = (|| -> Result<()> {
        let mut pools = Vec::new();
        let keys: std::collections::BTreeSet<_> = job
            .task
            .repositories
            .iter()
            .filter(|repo| repo.parent.is_none())
            .map(|repo| &repo.key)
            .collect();
        for key in keys {
            ensure!(
                key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid repository key"
            );
            let path = root.join("locks/repo").join(format!("{key}.lock"));
            let lock = util::lock_file(&path)?;
            util::lock_with_progress(
                &lock,
                &path,
                &format!("remote repository pool lock for job {}", job.task.id),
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
            pools.push(lock);
        }
        job.work_dir = allocate(&job.task, &root)?;
        job.pool_dir = job
            .work_dir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .context("invalid owned work layout")?
            .join("repo");
        util::private_dir(&job.pool_dir)?;
        // Do not silently build against independent repositories left over from an older profile.
        let inventory = job
            .work_dir
            .parent()
            .context("work has no parent")?
            .join("repositories.json");
        let roots: Vec<_> = job
            .task
            .repositories
            .iter()
            .filter(|repo| repo.parent.is_none())
            .map(|repo| (repo.path.clone(), repo.key.clone()))
            .collect();
        if inventory.exists() {
            let previous: Vec<(PathBuf, String)> = util::read_json(&inventory)?;
            ensure!(
                previous.iter().all(|path| roots.contains(path)),
                "repository set shrank; select a fresh remote-dir or inspect the obsolete owned \
                 working directory first"
            );
        }
        let destinations = source.prepare(&job.task.repositories, &job.pool_dir, &job.work_dir)?;
        util::write_json(&inventory, &roots)?;
        job.phase = RemotePhase::Syncing;
        util::write_json(&directory.join("job.json"), &job)?;
        protocol::send(writer, &Response::Prepared { destinations })?;
        ensure!(
            matches!(protocol::receive::<Request>(reader)?, Request::Start),
            "expected Start after synchronization"
        );
        let warnings = source.checkout(&job.task.repositories, &job.pool_dir, &job.work_dir)?;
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
        spawn_worker(&directory, &serial, &lease, &pools)?;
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

fn spawn_worker(directory: &Path, serial: &File, lease: &File, pools: &[File]) -> Result<()> {
    let fds: Vec<_> = [serial, lease]
        .into_iter()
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
    let pools = leases.split_off(2);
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
    let code = util::run_shell(&job.task.command, &build, &job.task.env)?;
    job.exit_code = Some(code);
    ensure!(code == 0, "remote command exited with {code}");
    job.manifest = artifacts::archive(&build, &directory.join("artifacts"), &job.task.artifacts)?;
    job.phase = RemotePhase::Succeeded;
    Ok(())
}
