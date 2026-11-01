// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufReader;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::fd::FromRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdin;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use base64::Engine as _;
use serde::Deserialize;
use serde::Serialize;

use crate::artifacts;
use crate::config::Config;
use crate::protocol;
use crate::protocol::RemotePhase;
use crate::protocol::Request;
use crate::protocol::Response;
use crate::protocol::Task;
use crate::source::SourceBackend;
use crate::util;

struct Connection {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Connection {
    fn open(host: &str) -> Result<Self> {
        util::check_host(host)?;
        let mut child = Command::new("ssh")
            .args([
                "-T",
                "-o",
                "BatchMode=yes",
                "--",
                host,
                "kk remote-build --internal-rpc",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("start SSH")?;
        let input = child.stdin.take().context("missing SSH stdin")?;
        let output = BufReader::new(child.stdout.take().context("missing SSH stdout")?);
        let mut connection = Self {
            child,
            input: Some(input),
            output,
        };
        ensure!(
            matches!(
                protocol::receive(&mut connection.output)?,
                Response::Hello {
                    version: protocol::VERSION,
                    ..
                }
            ),
            "incompatible remote kk remote-build protocol"
        );
        Ok(connection)
    }

    fn request(&mut self, request: &Request) -> Result<Response> {
        protocol::send(self.input.as_mut().context("connection closed")?, request)?;
        match protocol::receive(&mut self.output)? {
            Response::Error { message } => bail!("remote: {message}"),
            response => Ok(response),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.input.take();
        // Closing an unfinished reservation prevents a partial sync from starting a build.
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

fn rpc(host: &str, request: &Request) -> Result<Response> {
    Connection::open(host)?.request(request)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LocalPhase {
    WaitingRemote,
    Downloading,
    PostProcessing,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LocalJob {
    pub id: String,
    pub config: Config,
    pub phase: LocalPhase,
    pub post_completed: bool,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

pub fn load(config_dir: &Path, id: &str) -> Result<(PathBuf, LocalJob)> {
    util::validate_id(id)?;
    let directory = config_dir.join("jobs").join(id);
    let job = util::read_json(&directory.join("job.json"))?;
    Ok((directory, job))
}

pub fn run(config: Config, source: &impl SourceBackend, executable: &Path) -> Result<i32> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let directory = config.state_dir.join("jobs").join(&id);
    let build_file_cache = config.state_dir.join("build-file-cache");
    let build_files =
        crate::build_files::snapshot(&config.config_dir, &config.build_files, &build_file_cache)?;
    let sources = source.snapshot(&config.local_dir, &config.state_dir)?;
    let repositories = sources
        .iter()
        .map(|source| source.repository.clone())
        .collect::<Vec<_>>();
    let job = LocalJob {
        id: id.clone(),
        config,
        phase: LocalPhase::WaitingRemote,
        post_completed: false,
        exit_code: None,
        error: None,
    };
    util::private_dir(&directory)?;
    util::write_json(&directory.join("job.json"), &job)?;
    println!("Job: {id}");
    std::io::stdout().flush()?;
    eprintln!("Remote host: {}", job.config.host);
    let task = Task {
        id: id.clone(),
        namespace: job.config.namespace.clone(),
        artifact_slot: job.config.artifact_slot.clone(),
        remote_dir: job.config.remote_dir.clone(),
        remote_repo_dir: job.config.remote_repo_dir.clone(),
        remote_work_dir: job.config.remote_work_dir.clone(),
        build_dir: job.config.build_dir.clone(),
        command: job.config.command.clone(),
        artifacts: job.config.artifacts.clone(),
        build_files: build_files.clone(),
        env: job.config.env.clone(),
        repositories: repositories.clone(),
    };
    let mut connection = Connection::open(&job.config.host)?;
    match connection.request(&Request::Prepare {
        task: Box::new(task),
    })? {
        Response::Prepared {
            destinations,
            missing_build_files,
        } => {
            ensure!(
                destinations.len() == sources.len(),
                "remote synchronization target count mismatch"
            );
            for (input, destination) in sources.iter().zip(&destinations) {
                eprintln!("Synchronizing {}", input.root.display());
                source
                    .sync_to(input, &job.config.host, destination)
                    .with_context(|| {
                        format!("source synchronization failed for job {id}; build was not started")
                    })?;
            }
            let input = connection.input.as_mut().context("connection closed")?;
            let mut seen = std::collections::BTreeSet::new();
            let uploads = missing_build_files
                .iter()
                .map(|&index| {
                    ensure!(seen.insert(index), "duplicate missing build-file index");
                    build_files
                        .get(index)
                        .cloned()
                        .context("invalid missing build-file index")
                })
                .collect::<Result<Vec<_>>>()?;
            eprintln!(
                "Uploading {} of {} build files",
                uploads.len(),
                build_files.len()
            );
            protocol::send(input, &Request::Start)?;
            crate::build_files::send(&build_file_cache, &uploads, input)?;
            match protocol::receive(&mut connection.output)? {
                Response::Started => {}
                Response::Error { message } => bail!("remote: {message}"),
                other => bail!("unexpected start response: {other:?}"),
            }
        }
        Response::Existing { phase } => {
            ensure!(
                phase != RemotePhase::Interrupted,
                "previous reservation was interrupted"
            );
        }
        other => bail!("unexpected prepare response: {other:?}"),
    }

    let code = follow_remote_connected(&job, &mut connection)?;
    if code != 0 {
        return Ok(code);
    }

    fetch_connected(&directory, executable, &job, connection)
}

pub fn status(job: &LocalJob, directory: &Path) -> Result<serde_json::Value> {
    let response = rpc(&job.config.host, &Request::Status { id: job.id.clone() })?;
    let Response::Status {
        phase,
        exit_code,
        error,
    } = response
    else {
        bail!("unexpected status response");
    };
    let local_active = util::lock_busy(&util::lock_file(&directory.join("lease"))?)?;
    let local = if matches!(
        job.phase,
        LocalPhase::Downloading | LocalPhase::PostProcessing
    ) && !local_active
    {
        "interrupted".to_owned()
    } else {
        serde_json::to_value(job.phase)?
            .as_str()
            .context("invalid local phase")?
            .to_owned()
    };
    Ok(
        serde_json::json!({ "job_id": job.id, "remote": { "phase": phase, "exit_code": exit_code, "error": error },
        "local": { "phase": local, "exit_code": job.exit_code, "error": job.error, "post_completed": job.post_completed } }),
    )
}

pub fn follow_remote(job: &LocalJob) -> Result<i32> {
    let mut connection = Connection::open(&job.config.host)?;
    follow_remote_connected(job, &mut connection)
}

fn follow_remote_connected(job: &LocalJob, connection: &mut Connection) -> Result<i32> {
    let mut offset = 0;
    loop {
        let response = connection.request(&Request::Logs {
            id: job.id.clone(),
            offset,
        })?;
        let Response::Logs {
            data,
            offset: next,
            terminal,
        } = response
        else {
            bail!("unexpected log response");
        };
        let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
        ensure!(
            next == offset + bytes.len() as u64,
            "invalid remote log offset"
        );
        std::io::stdout().write_all(&bytes)?;
        std::io::stdout().flush()?;
        offset = next;
        if bytes.is_empty() && terminal {
            break;
        }
        if bytes.is_empty() {
            std::thread::sleep(Duration::from_millis(400));
        }
    }
    match connection.request(&Request::Status { id: job.id.clone() })? {
        Response::Status {
            phase: RemotePhase::Succeeded,
            ..
        } => Ok(0),
        Response::Status {
            exit_code, error, ..
        } => {
            eprintln!(
                "Remote job {} failed: {}",
                job.id,
                error.unwrap_or_else(|| "interrupted".into())
            );
            Ok(exit_code.filter(|code| *code != 0).unwrap_or(1))
        }
        _ => bail!("unexpected status response"),
    }
}

pub fn logs(job: &LocalJob, directory: &Path) -> Result<i32> {
    let remote = follow_remote(job)?;
    let local = follow_local(directory, false, 0)?;
    Ok(if remote != 0 { remote } else { local })
}

pub fn fetch(directory: &Path, executable: &Path) -> Result<i32> {
    let job: LocalJob = util::read_json(&directory.join("job.json"))?;
    let connection = Connection::open(&job.config.host)?;
    fetch_connected(directory, executable, &job, connection)
}

fn fetch_connected(
    directory: &Path,
    executable: &Path,
    job: &LocalJob,
    mut connection: Connection,
) -> Result<i32> {
    ensure!(
        matches!(
            connection.request(&Request::Status { id: job.id.clone() })?,
            Response::Status {
                phase: RemotePhase::Succeeded,
                ..
            }
        ),
        "remote build has not succeeded"
    );
    let lease = util::lock_file(&directory.join("lease"))?;
    let log_offset = fs::metadata(directory.join("local.log"))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    match lease.try_lock() {
        Ok(()) => {
            // A concurrent fetch may have completed while the remote status was queried.
            let job: LocalJob = util::read_json(&directory.join("job.json"))?;
            if job.phase == LocalPhase::Succeeded
                && artifacts::published(&job.config.output_dir, &job.config.namespace, &job.id)
            {
                return Ok(0);
            }
            ensure!(
                !job.post_completed,
                "post-command already completed, but output-dir no longer belongs to this job; \
                 completed postprocessing will not be repeated"
            );
            let log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join("local.log"))?;
            let fd = lease.as_raw_fd();
            let mut command = Command::new(executable);
            command.arg("remote-build");
            command
                .env("KK_REMOTE_BUILD_INTERNAL", "local-worker")
                .env("KK_REMOTE_BUILD_JOB", directory)
                .env("KK_REMOTE_BUILD_LOCKS", fd.to_string())
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log);
            unsafe {
                command.pre_exec(move || {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            command.spawn().context("start local artifact worker")?;
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            eprintln!(
                "Waiting for local worker for job {} (lease: {})",
                job.id,
                directory.join("lease").display()
            );
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    drop(lease);
    drop(connection);
    follow_local(directory, true, log_offset)
}

fn follow_local(directory: &Path, wait: bool, mut offset: u64) -> Result<i32> {
    loop {
        // Once the lease is free, the worker's final log writes precede this read.
        let busy = util::lock_busy(&util::lock_file(&directory.join("lease"))?)?;
        if directory.join("local.log").exists() {
            let mut file = File::open(directory.join("local.log"))?;
            file.seek(SeekFrom::Start(offset))?;
            let mut data = Vec::new();
            file.take(65536).read_to_end(&mut data)?;
            offset += data.len() as u64;
            std::io::stdout().write_all(&data)?;
            std::io::stdout().flush()?;
            if data.len() == 65536 {
                continue;
            }
        }
        if !busy {
            let job: LocalJob = util::read_json(&directory.join("job.json"))?;
            return Ok(match job.phase {
                LocalPhase::Succeeded => 0,
                LocalPhase::WaitingRemote if !wait => 0,
                _ => {
                    eprintln!(
                        "Local phase for {}: {}",
                        job.id,
                        job.error
                            .unwrap_or_else(|| "interrupted; use fetch to explicitly retry".into())
                    );
                    job.exit_code.filter(|code| *code != 0).unwrap_or(1)
                }
            });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub fn local_worker() -> Result<()> {
    let directory =
        PathBuf::from(std::env::var_os("KK_REMOTE_BUILD_JOB").context("missing local worker job")?);
    let fd: i32 = std::env::var("KK_REMOTE_BUILD_LOCKS")?.parse()?;
    ensure!(fd > 2, "invalid local lease");
    let lease = unsafe { File::from_raw_fd(fd) };
    let result = finish_local(&directory);
    lease.unlock()?;
    result
}

fn finish_local(directory: &Path) -> Result<()> {
    let mut job: LocalJob = util::read_json(&directory.join("job.json"))?;
    let mut output_lock = None;
    let result = (|| -> Result<()> {
        let parent = job
            .config
            .output_dir
            .parent()
            .context("output-dir has no parent")?;
        let key = util::digest(job.config.output_dir.as_os_str().as_encoded_bytes());
        let output_path = parent.join(format!(".kk-remote-build-output-{key}.lock"));
        let output_lock = output_lock.insert(util::lock_file(&output_path)?);
        util::lock_with_progress(
            output_lock,
            &output_path,
            &format!("local output lock for job {}", job.id),
            |message| {
                eprintln!("{message}");
                Ok(())
            },
        )?;
        // Descendants retain the lease if the worker is interrupted during a local command.
        util::inheritable(output_lock)?;
        job.phase = LocalPhase::Downloading;
        job.error = None;
        job.exit_code = None;
        util::write_json(&directory.join("job.json"), &job)?;
        let mut connection = Connection::open(&job.config.host)?;
        let Response::Artifacts {
            directory: _,
            manifest,
        } = connection.request(&Request::Artifacts { id: job.id.clone() })?
        else {
            bail!("unexpected artifact response");
        };
        let received = directory.join("received");
        if !received.exists() || artifacts::verify(&received, &manifest).is_err() {
            let staging = directory.join(format!("download-{}", uuid::Uuid::new_v4().simple()));
            util::private_dir(&staging)?;
            for (index, item) in manifest.iter().enumerate() {
                let Response::Artifact { size } = connection.request(&Request::Artifact {
                    id: job.id.clone(),
                    index,
                })?
                else {
                    bail!("unexpected artifact response");
                };
                ensure!(size == item.size, "artifact transfer size mismatch");
                artifacts::receive_file(&staging, item, &mut connection.output)?;
            }
            artifacts::verify(&staging, &manifest)?;
            if received.exists() {
                fs::remove_dir_all(&received)?;
            }
            fs::rename(staging, &received)?;
        }

        drop(connection);
        artifacts::publish(
            &received,
            &job.config.output_dir,
            &manifest,
            &job.config.namespace,
            &job.id,
        )?;
        fs::remove_dir_all(&received)?;
        if let Some(command) = &job.config.post_command
            && !job.post_completed
        {
            job.phase = LocalPhase::PostProcessing;
            util::write_json(&directory.join("job.json"), &job)?;
            let code = util::run_shell(command, &job.config.post_dir, &Default::default())?;
            job.exit_code = Some(code);
            ensure!(code == 0, "post-command exited with {code}");
            job.post_completed = true;
        }
        job.phase = LocalPhase::Succeeded;
        job.exit_code = Some(0);
        println!("Artifacts: {}", job.config.output_dir.display());
        Ok(())
    })();
    if let Err(error) = result {
        job.phase = LocalPhase::Failed;
        job.error = Some(format!("{error:#}"));
        eprintln!("kk remote-build: {error:#}");
    }
    if let Some(output_lock) = output_lock {
        output_lock.unlock()?;
    }
    util::write_json(&directory.join("job.json"), &job)
}
