// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use clap_complete::ArgValueCompleter;
use futures::TryStreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::bundle;
use jj_lib::bundle::sync::Cancellation;
use jj_lib::bundle::sync::Inventory;
use jj_lib::bundle::sync::LfsObject;
use jj_lib::bundle::sync::Missing;
use jj_lib::bundle::sync::ModuleInventory;
use jj_lib::bundle::sync::ModuleMissing;
use jj_lib::bundle::sync::SyncPlan;
use jj_lib::git::GitSettings;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::revset::RevsetExpression;
use jj_lib::workspace::Workspace;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tempfile::TempDir;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::SnapshotCancellation;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::complete;
use crate::ui::Ui;

const PROTOCOL_VERSION: u32 = 6;
const MODULE_PROTOCOL_VERSION: u32 = 7;
const MAX_FRAME_SIZE: u64 = 64 * 1024 * 1024;
const MAX_INVENTORY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TRANSFER_SIZE: u64 = 64 * 1024 * 1024 * 1024;
const IDENTITIES_PER_FRAME: usize = 4096;

/// Synchronize commits and LFS contents to a kk workspace over SSH
///
/// Defaults to the current revision only. Select ancestors explicitly with
/// `-r '::@'` to deepen history. Missing objects are transferred in one bundle.
/// Missing or empty destination
/// directories are initialized automatically. Existing remote changes are saved
/// before switching to the selected revision. Bookmarks and remote configuration
/// are not transferred.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct SyncToArgs {
    /// SSH destination in [user@]host:path form
    destination: String,
    /// Exact revisions to synchronize; use '::@' to include ancestors [default: @]
    #[arg(short = 'r', value_name = "REVSET")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    revisions: Option<RevisionArg>,
    /// Leave the remote working-copy revision and files unchanged
    #[arg(long)]
    no_edit: bool,
}

/// Synchronize commits and LFS contents from a kk workspace over SSH
///
/// Snapshots the remote working copy and defaults to its current revision only.
/// Revisions are resolved remotely. Saves local changes before switching to the
/// selected revision. Outside a workspace, initializes an empty destination with
/// the source's hash algorithm. Bookmarks and configuration are not transferred.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct SyncFromArgs {
    /// SSH source in [user@]host:path form
    source: String,
    /// Exact remote revisions to synchronize; use '::@' to include ancestors [default: @]
    #[arg(short = 'r', value_name = "REVSET")]
    revisions: Option<String>,
    /// Leave the local working-copy revision and files unchanged
    #[arg(long)]
    no_edit: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum EndpointRequest {
    Push(Request),
    Pull(PullRequest),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PullRequest {
    version: u32,
    path: String,
    revisions: Option<String>,
    no_edit: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    path: String,
    object_format: String,
    edit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<String>,
}

#[derive(Clone, Copy)]
enum Checkout<'a> {
    Edit(Option<&'a str>),
    Current(&'a str),
}

impl<'a> Checkout<'a> {
    fn target(self) -> Option<&'a str> {
        match self {
            Self::Edit(edit) => edit,
            Self::Current(id) => Some(id),
        }
    }

    fn requires_child(self) -> bool {
        matches!(self, Self::Current(_))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    bytes: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum Reply {
    Hello {
        version: u32,
    },
    Offer {
        object_format: String,
        edit: Option<String>,
    },
    ModuleOffer {
        object_format: String,
        edit: Option<String>,
    },
    Finished,
    Need,
    Done {
        commits: usize,
        lfs: usize,
        objects: usize,
        edited: Option<String>,
    },
    Error {
        message: String,
    },
}

async fn bounded_io<T>(operation: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(Duration::from_secs(15 * 60), operation)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SSH synchronization timed out"))?
}

async fn copy_transfer(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    progress: jj_lib::progress::Task,
) -> io::Result<u64> {
    let mut total = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let size = bounded_io(reader.read(&mut buffer)).await?;
        if size == 0 {
            return Ok(total);
        }
        bounded_io(writer.write_all(&buffer[..size])).await?;
        total += size as u64;
        progress.set(total);
    }
}

async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> Result<(), CommandError> {
    let bytes = serde_json::to_vec(value).map_err(user_error)?;
    if bytes.len() as u64 > MAX_FRAME_SIZE {
        return Err(user_error("Sync metadata exceeds the supported size"));
    }
    bounded_io(writer.write_u64_le(bytes.len() as u64)).await?;
    bounded_io(writer.write_all(&bytes)).await?;
    bounded_io(writer.flush()).await?;
    Ok(())
}

async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<T, CommandError> {
    let size = bounded_io(reader.read_u64_le()).await.map_err(|err| {
        user_error_with_message(
            "SSH sync ended without a complete response; the remote may already have applied the \
             bundle",
            err,
        )
    })?;
    if size > MAX_FRAME_SIZE {
        return Err(user_error(
            "Invalid sync metadata length; check the remote kk version and SSH startup output",
        ));
    }
    let mut bytes = vec![0; size as usize];
    bounded_io(reader.read_exact(&mut bytes)).await?;
    serde_json::from_slice(&bytes)
        .map_err(|err| user_error_with_message("Invalid sync protocol response", err))
}

async fn write_list<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    values: &[T],
) -> Result<(), CommandError> {
    for chunk in values.chunks(IDENTITIES_PER_FRAME) {
        write_frame(writer, &chunk).await?;
    }
    write_frame(writer, &Vec::<T>::new()).await
}

async fn read_list<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Vec<T>, CommandError> {
    let mut values = Vec::new();
    loop {
        let chunk: Vec<T> = read_frame(reader).await?;
        if chunk.is_empty() {
            return Ok(values);
        }
        if chunk.len() > IDENTITIES_PER_FRAME {
            return Err(user_error("Sync identity chunk exceeds the supported size"));
        }
        values.extend(chunk);
    }
}

async fn read_reply(reader: &mut (impl AsyncRead + Unpin)) -> Result<Reply, CommandError> {
    match read_frame(reader).await? {
        Reply::Error { message } => Err(user_error(message)),
        reply => Ok(reply),
    }
}

async fn write_modules(
    writer: &mut (impl AsyncWrite + Unpin),
    modules: &[ModuleInventory],
) -> Result<(), CommandError> {
    let headers: Vec<_> = modules
        .iter()
        .map(|module| ModuleInventory {
            parent: module.parent,
            name: module.name.clone(),
            path: module.path.clone(),
            url: module.url.clone(),
            data_source: module.data_source,
            commits: Vec::new(),
            objects: Vec::new(),
            lfs: Vec::new(),
        })
        .collect();
    write_list(writer, &headers).await?;
    for module in modules {
        write_list(writer, &module.commits).await?;
        write_list(writer, &module.objects).await?;
        write_list(writer, &module.lfs).await?;
    }

    Ok(())
}

async fn read_modules(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Vec<ModuleInventory>, CommandError> {
    let mut modules: Vec<ModuleInventory> = read_list(reader).await?;
    if modules.is_empty() {
        return Err(user_error("Module protocol requires module bindings"));
    }

    for module in &mut modules {
        if !module.commits.is_empty() || !module.objects.is_empty() || !module.lfs.is_empty() {
            return Err(user_error("Module headers cannot embed data inventories"));
        }

        module.commits = read_list(reader).await?;
        module.objects = read_list(reader).await?;
        module.lfs = read_list(reader).await?;
    }

    Ok(modules)
}

async fn read_module_missing(
    reader: &mut (impl AsyncRead + Unpin),
    count: usize,
) -> Result<Vec<ModuleMissing>, CommandError> {
    let mut missing = Vec::new();
    for _ in 0..count {
        missing.push(ModuleMissing {
            commits: read_list(reader).await?,
            objects: read_list(reader).await?,
            lfs: read_list(reader).await?,
        });
    }

    Ok(missing)
}

fn temporary_directory() -> Result<TempDir, CommandError> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("kk-bundle-sync-");
    Ok(builder.tempdir()?)
}

pub(in crate::commands) fn parse_destination(
    destination: &str,
) -> Result<(String, &str), CommandError> {
    let separator = if let Some(start) = destination
        .split(':')
        .next()
        .and_then(|host| host.find('['))
    {
        if start != 0 && !destination[..start].ends_with('@') {
            return Err(user_error("Invalid bracketed SSH host"));
        }
        let end = destination[start..]
            .find(']')
            .map(|n| start + n)
            .ok_or_else(|| user_error("Invalid bracketed SSH host"))?;
        if destination.as_bytes().get(end + 1) != Some(&b':') {
            return Err(user_error("Expected [user@]host:path"));
        }
        end + 1
    } else {
        destination
            .find(':')
            .ok_or_else(|| user_error("Expected [user@]host:path"))?
    };
    let (host, path) = (&destination[..separator], &destination[separator + 1..]);
    if host.is_empty()
        || host.starts_with('-')
        || path.is_empty()
        || path.starts_with(':')
        || path.starts_with("//")
        || path.contains('\0')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@[]:%".contains(&b))
    {
        return Err(user_error(
            "Expected [user@]host:path; rsync daemon and URL targets are unsupported",
        ));
    }
    // The scp-style syntax brackets IPv6 addresses; ssh itself expects them bare.
    Ok((host.replace(['[', ']'], ""), path))
}

pub(super) async fn send(
    ui: &Ui,
    command: &CommandHelper,
    args: &SyncToArgs,
) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation {
        return Err(user_error(
            "bundle sync-to does not support --no-integrate-operation",
        ));
    }
    parse_destination(&args.destination)?;
    let workspace = command.workspace_helper(ui).await?;
    let (plan, edit) = prepare_selection(
        ui,
        &workspace,
        args.revisions.as_ref(),
        args.no_edit,
        Cancellation::default(),
    )
    .await?;
    let options = GitSettings::from_settings(workspace.settings())?.to_subprocess_options();
    send_plan(
        ui,
        workspace.repo().as_ref(),
        &plan,
        options,
        &args.destination,
        edit,
    )
    .await
}

async fn prepare_selection(
    ui: &Ui,
    workspace: &WorkspaceCommandHelper,
    revisions: Option<&RevisionArg>,
    no_edit: bool,
    cancel: Cancellation<'_>,
) -> Result<(SyncPlan, Option<String>), CommandError> {
    cancel.check()?;
    let check = |id| async move {
        cancel.check()?;
        Ok::<_, CommandError>(id)
    };
    let _progress = ui.progress().stage("Preparing sync inventory");
    let selection = workspace
        .parse_revset(ui, revisions.unwrap_or(&RevisionArg::AT))?
        .resolve().await?;
    let selected: BTreeSet<_> = selection
        .clone()
        .evaluate(workspace.repo().as_ref())?
        .stream()
        .map_err(CommandError::from)
        .and_then(check)
        .try_collect()
        .await?;
    if selected.is_empty()
        || selected
            .iter()
            .all(|id| id == workspace.repo().store().root_commit_id())
    {
        return Err(user_error("Sync requires at least one non-root commit"));
    }
    let heads: Vec<_> = selection
        .heads()
        .evaluate(workspace.repo().as_ref())?
        .stream()
        .map_err(CommandError::from)
        .and_then(check)
        .try_collect()
        .await?;
    let edit = if no_edit {
        None
    } else if let [head] = heads.as_slice() {
        Some(head.hex())
    } else if let Some(current) = workspace
        .get_wc_commit_id()
        .filter(|id| selected.contains(*id))
    {
        Some(current.hex())
    } else {
        return Err(user_error(
            "Multiple selected heads do not include @; use --no-edit",
        ));
    };
    let ids: Vec<_> = selection
        .minus(&RevsetExpression::root())
        .evaluate(workspace.repo().as_ref())?
        .stream()
        .map_err(CommandError::from)
        .and_then(check)
        .try_collect()
        .await?;
    let mut commits = Vec::new();
    for id in ids.iter().rev() {
        cancel.check()?;
        commits.push(workspace.repo().store().get_commit_async(id).await?);
    }
    let mut plan = SyncPlan::prepare_cancellable(
        workspace.repo().as_ref(),
        &commits,
        workspace.workspace_root(),
        cancel,
    )
    .await
    .map_err(user_error)?;
    plan.retain_available_lfs_cancellable(workspace.repo().as_ref(), cancel)
        .map_err(user_error)?;
    Ok((plan, edit))
}

/// Transfers an already captured source selection without accessing a working copy.
pub(crate) async fn send_plan(
    ui: &Ui,
    repo: &dyn jj_lib::repo::Repo,
    plan: &SyncPlan,
    options: jj_lib::git::GitSubprocessOptions,
    destination: &str,
    edit: Option<String>,
) -> Result<(), CommandError> {
    send_with_checkout(
        ui,
        repo,
        plan,
        options,
        destination,
        Checkout::Edit(edit.as_deref()),
    )
    .await?;
    Ok(())
}

pub(in crate::commands) async fn send_current(
    ui: &Ui,
    workspace: &WorkspaceCommandHelper,
    plan: &SyncPlan,
    destination: &str,
    id: &str,
) -> Result<String, CommandError> {
    let options = GitSettings::from_settings(workspace.settings())?.to_subprocess_options();
    send_with_checkout(
        ui,
        workspace.repo().as_ref(),
        plan,
        options,
        destination,
        Checkout::Current(id),
    )
    .await?
    .ok_or_else(|| user_error("Remote did not report a checked out child change"))
}

async fn send_with_checkout(
    ui: &Ui,
    repo: &dyn jj_lib::repo::Repo,
    plan: &SyncPlan,
    options: jj_lib::git::GitSubprocessOptions,
    destination: &str,
    checkout: Checkout<'_>,
) -> Result<Option<String>, CommandError> {
    let (host, path) = parse_destination(destination)?;
    let preparing = ui.progress().stage("Preparing sync request");
    let inventory = plan.inventory();
    let request = Request {
        version: if inventory.modules.is_empty() {
            PROTOCOL_VERSION
        } else {
            MODULE_PROTOCOL_VERSION
        },
        path: path.to_owned(),
        object_format: inventory.object_format.clone(),
        edit: match checkout {
            Checkout::Edit(edit) => edit.map(str::to_owned),
            Checkout::Current(_) => None,
        },
        current: match checkout {
            Checkout::Edit(_) => None,
            Checkout::Current(id) => Some(id.to_owned()),
        },
    };
    drop(inventory);
    drop(preparing);
    let prompt = ui.progress().suspend_terminal();
    let ssh = ui.progress().stage("Waiting for SSH peer");
    let (mut child, diagnostics) = start_ssh(ui, &host)?;
    let result: Result<_, CommandError> = async {
        let mut input = child.stdin.take().expect("piped SSH stdin");
        let mut output = child.stdout.take().expect("piped SSH stdout");
        expect_hello(&mut output).await?;
        diagnostics.authenticated.store(true, Ordering::Relaxed);
        drop(prompt);
        write_frame(&mut input, &request).await?;
        drop(ssh);
        let (commits, lfs, edited) = send_transfer(
            ui,
            repo,
            plan,
            options,
            checkout,
            &mut output,
            &mut input,
            Cancellation::default(),
        )
        .await?;
        input.shutdown().await?;
        Ok((commits, lfs, edited))
    }
    .await;
    if result.is_err() {
        drop(child.kill().await);
    }
    let closing = ui.progress().stage("Closing SSH connection");
    let status = finish_ssh(&mut child, diagnostics).await?;
    drop(closing);
    let (commits, lfs, edited) = result?;
    if !status.success() {
        return Err(user_error(format!(
            "SSH exited with {status}; verify the remote state before retrying"
        )));
    }
    writeln!(
        ui.status(),
        "Synchronized {commits} commits and {lfs} LFS objects to {destination}."
    )?;
    if let Some(id) = &edited {
        writeln!(ui.status(), "Remote working copy: {id}")?;
    }
    Ok(edited)
}

pub(super) async fn pull(
    ui: &Ui,
    command: &CommandHelper,
    args: &SyncFromArgs,
) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation
        || command.global_args().ignore_working_copy
        || command.global_args().at_operation.is_some()
    {
        return Err(user_error(
            "bundle sync-from does not accept operation or working-copy overrides; use --no-edit",
        ));
    }

    let (host, source) = parse_destination(&args.source)?;
    let path = match command.workspace_loader() {
        Ok(loader) => loader.workspace_root().to_owned(),
        Err(err) => {
            let path = command
                .cwd()
                .join(command.global_args().repository.as_deref().unwrap_or("."));
            // Only an absent or empty directory can bypass workspace discovery errors.
            if path.try_exists()? && fs::read_dir(&path)?.next().transpose()?.is_some() {
                return Err(err);
            }

            path
        }
    };
    let request = PullRequest {
        version: PROTOCOL_VERSION,
        path: source.to_owned(),
        revisions: args.revisions.clone(),
        no_edit: args.no_edit,
    };
    let prompt = ui.progress().suspend_terminal();
    let ssh = ui.progress().stage("Waiting for SSH peer");
    let (mut child, diagnostics) = start_ssh(ui, &host)?;
    let result: Result<_, CommandError> = async {
        let mut input = child.stdout.take().expect("piped SSH stdout");
        let mut output = child.stdin.take().expect("piped SSH stdin");
        expect_hello(&mut input).await?;
        diagnostics.authenticated.store(true, Ordering::Relaxed);
        drop(prompt);
        write_frame(&mut output, &request).await?;
        drop(ssh);
        let waiting = ui.progress().stage("Waiting for remote inventory");
        let (object_format, edit, modules) = match read_reply(&mut input)
            .await
            .map_err(|err| err.hinted("The remote kk must support bundle sync-from."))?
        {
            Reply::Offer {
                object_format,
                edit,
            } => (object_format, edit, false),
            Reply::ModuleOffer {
                object_format,
                edit,
            } => (object_format, edit, true),
            _ => {
                return Err(user_error(
                    "Expected remote sync offer; check the remote kk version",
                ));
            }
        };
        if args.no_edit != edit.is_none() {
            return Err(user_error(
                "Remote sync offer does not match the requested checkout",
            ));
        }

        let mut lists = (&mut input).take(MAX_INVENTORY_BYTES);
        let inventory = Inventory {
            object_format,
            commits: read_list(&mut lists).await?,
            objects: read_list(&mut lists).await?,
            lfs: read_list(&mut lists).await?,
            modules: if modules {
                read_modules(&mut lists).await?
            } else {
                Vec::new()
            },
        };
        drop(waiting);
        let done = receive_transfer(
            ui,
            command,
            &path,
            Checkout::Edit(edit.as_deref()),
            inventory,
            &mut input,
            &mut output,
            None,
        )
        .await?;
        let _waiting = ui.progress().stage("Waiting for remote confirmation");
        if !matches!(read_reply(&mut input).await?, Reply::Finished) {
            return Err(user_error("Expected remote sync completion"));
        }

        output.shutdown().await?;
        Ok(done)
    }
    .await;
    if result.is_err() {
        drop(child.kill().await);
    }

    let closing = ui.progress().stage("Closing SSH connection");
    let status = finish_ssh(&mut child, diagnostics).await?;
    drop(closing);
    let done = result.map_err(|err: CommandError| {
        err.hinted(
            "Local commits may already be published; retry sync-from to finish synchronization.",
        )
    })?;
    if !status.success() {
        return Err(user_error(format!(
            "SSH exited with {status}; local commits may already be published; retry sync-from"
        )));
    }

    if let Reply::Done {
        commits,
        lfs,
        edited,
        ..
    } = done
    {
        writeln!(
            ui.status(),
            "Synchronized {commits} commits and {lfs} LFS objects from {}.",
            args.source
        )?;
        if let Some(id) = edited {
            writeln!(ui.status(), "Local working copy: {id}")?;
        }
    }

    Ok(())
}

struct SshDiagnostics {
    authenticated: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    finished: oneshot::Receiver<()>,
}

async fn finish_ssh(
    child: &mut tokio::process::Child,
    diagnostics: SshDiagnostics,
) -> io::Result<std::process::ExitStatus> {
    let status = match bounded_io(child.wait()).await {
        Ok(status) => Ok(status),
        Err(err) => {
            drop(child.kill().await);
            Err(err)
        }
    };
    // Account only for time spent waiting for a descendant to close the
    // pipe. A slow downstream consumer must still receive queued SSH errors.
    diagnostics.exited.store(true, Ordering::Relaxed);
    drop(diagnostics.finished.await);
    status
}

fn start_ssh(ui: &Ui, host: &str) -> Result<(tokio::process::Child, SshDiagnostics), CommandError> {
    let mut process = std::process::Command::new("ssh");
    process
        .args(["-T", "--", host, "kk bundle sync-receive"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let (done, finished) = oneshot::channel();
    let authenticated = Arc::new(AtomicBool::new(false));
    let exited = Arc::new(AtomicBool::new(false));
    if ui.progress().is_enabled() {
        let (mut reader, writer) = io::pipe()?;
        process.stderr(writer);
        // Isolate both blocking operations from the protocol runtime. On
        // Windows even a cancelled Tokio process-pipe read can prevent
        // runtime shutdown. The reader holds no UI or runtime resources.
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("kk-ssh-stderr".into())
            .spawn(move || {
                let mut buf = [0; 8192];
                loop {
                    match io::Read::read(&mut reader, &mut buf) {
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) | Ok(0) => break,
                        Ok(n) => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            })?;
        let suspend = ui.progress_suspender();
        let ready = authenticated.clone();
        let stopped = exited.clone();
        std::thread::Builder::new()
            .name("kk-ssh-forward".into())
            .spawn(move || {
                let mut line = None;
                let mut remaining = Duration::from_secs(1);
                while !done.is_closed() && !remaining.is_zero() {
                    let draining = stopped.load(Ordering::Relaxed);
                    let start = std::time::Instant::now();
                    let next = rx.recv_timeout(remaining.min(crate::progress::INITIAL_DELAY));
                    if draining {
                        remaining = remaining.saturating_sub(start.elapsed());
                    }
                    match next {
                        Ok(bytes) => {
                            // Forward a prompt immediately, protecting it from
                            // both dynamic frames and redirected log lines.
                            line.get_or_insert_with(&suspend);
                            drop(io::stderr().write_all(&bytes));
                            if bytes.ends_with(b"\n") {
                                line = None;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if draining {
                                break;
                            }
                            // Hello and stderr may arrive in either order.
                            // A wrapper may read the answer from /dev/tty,
                            // leaving no newline in the diagnostic stream.
                            if ready.load(Ordering::Relaxed) && line.is_some() {
                                drop(writeln!(io::stderr()));
                                line = None;
                            }
                        }
                    }
                }
                if line.is_some() {
                    drop(writeln!(io::stderr()));
                }
                drop(line);
                let _ = done.send(());
            })?;
    }
    jj_lib::subprocess_util::suppress_console_window(&mut process);
    let child = tokio::process::Command::from(process)
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| user_error_with_message("Failed to start SSH", err))?;
    Ok((
        child,
        SshDiagnostics {
            authenticated,
            exited,
            finished,
        },
    ))
}

async fn expect_hello(input: &mut (impl AsyncRead + Unpin)) -> Result<(), CommandError> {
    match read_reply(input).await? {
        Reply::Hello {
            version: PROTOCOL_VERSION,
        } => Ok(()),
        _ => Err(user_error("Incompatible remote kk sync protocol")),
    }
}

async fn serve_pull(
    ui: &Ui,
    command: &CommandHelper,
    request: PullRequest,
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    peer: &Arc<SnapshotCancellation>,
) -> Result<(), CommandError> {
    if request.version != PROTOCOL_VERSION {
        return Err(user_error("Incompatible kk sync protocol"));
    }

    let cancel = Cancellation::new(peer.flag());
    cancel.check()?;
    let path = destination_path(command, &request.path)?;
    let root = dunce::canonicalize(path)?;
    if !root.join(".kk").is_dir() {
        return Err(user_error(
            "Sync source must be an existing kk workspace root",
        ));
    }

    let mut workspace = open_sync_workspace(ui, command, &root, None).await?;
    snapshot_for_sync(ui, command, &mut workspace, Some(peer)).await?;
    let revisions = request.revisions.map(RevisionArg::from);
    let (plan, edit) =
        prepare_selection(ui, &workspace, revisions.as_ref(), request.no_edit, cancel).await?;
    let options = GitSettings::from_settings(workspace.settings())?.to_subprocess_options();
    let inventory = plan.inventory();
    let offer = if inventory.modules.is_empty() {
        Reply::Offer {
            object_format: inventory.object_format,
            edit: edit.clone(),
        }
    } else {
        Reply::ModuleOffer {
            object_format: inventory.object_format,
            edit: edit.clone(),
        }
    };
    write_frame(output, &offer).await?;
    send_transfer(
        ui,
        workspace.repo().as_ref(),
        &plan,
        options,
        Checkout::Edit(edit.as_deref()),
        input,
        output,
        cancel,
    )
    .await?;
    write_frame(output, &Reply::Finished).await
}

#[expect(clippy::too_many_arguments)]
async fn send_transfer(
    ui: &Ui,
    repo: &dyn jj_lib::repo::Repo,
    plan: &SyncPlan,
    options: jj_lib::git::GitSubprocessOptions,
    checkout: Checkout<'_>,
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    cancel: Cancellation<'_>,
) -> Result<(usize, usize, Option<String>), CommandError> {
    cancel.check()?;
    let negotiation = ui.progress().stage("Comparing sync inventories");
    let inventory = plan.inventory();
    write_list(output, &inventory.commits).await?;
    write_list(output, &inventory.objects).await?;
    write_list(output, &inventory.lfs).await?;
    if !inventory.modules.is_empty() {
        write_modules(output, &inventory.modules).await?;
    }
    let Reply::Need = read_reply(input).await? else {
        return Err(user_error("Expected remote sync inventory"));
    };
    let mut lists = (&mut *input).take(MAX_INVENTORY_BYTES);
    let missing = Missing {
        commits: read_list(&mut lists).await?,
        objects: read_list(&mut lists).await?,
        lfs: read_list(&mut lists).await?,
        modules: read_module_missing(&mut lists, inventory.modules.len()).await?,
    };
    drop(negotiation);
    let (expected_commits, expected_objects, expected_lfs) = missing.counts();
    writeln!(
        ui.progress_status(),
        "Receiver needs {} commits, {} Git objects and {} LFS objects.",
        expected_commits,
        expected_objects,
        expected_lfs
    )?;
    let temporary = temporary_directory()?;
    let file = temporary.path().join("sync.kkbundle");
    let bytes = if missing.is_empty() {
        0
    } else {
        let _progress = ui.progress().stage("Packing sync bundle");
        plan.pack_cancellable(repo, &missing, &file, options, cancel)
            .map_err(user_error)?;
        fs::metadata(&file)?.len()
    };
    if bytes > MAX_TRANSFER_SIZE {
        return Err(user_error("Sync bundle exceeds the transfer budget"));
    }
    cancel.check()?;
    let announcing = ui.progress().stage("Sending transfer header");
    write_frame(output, &Transfer { bytes }).await?;
    drop(announcing);
    if bytes != 0 {
        writeln!(ui.progress_status(), "Sending one bundle ({bytes} bytes).")?;
        let progress = ui.progress().start("Sending bundle", "bytes", Some(bytes));
        copy_transfer(&mut tokio::fs::File::open(&file).await?, output, progress).await?;
        bounded_io(output.flush()).await?;
    }
    let _progress = ui.progress().stage("Waiting for remote bundle import");
    let Reply::Done {
        commits,
        lfs,
        objects,
        edited,
    } = read_reply(input).await?
    else {
        return Err(user_error("Expected remote sync completion"));
    };
    let checked_out_expected = match checkout {
        Checkout::Edit(edit) => edited.as_deref() == edit,
        Checkout::Current(id) => edited.as_ref().is_some_and(|child| {
            child != id && child.len() == id.len() && CommitId::try_from_hex(child).is_some()
        }),
    };
    if commits != expected_commits
        || objects != expected_objects
        || lfs != expected_lfs
        || !checked_out_expected
    {
        return Err(user_error(
            "Remote sync completion does not match the requested transfer",
        ));
    }
    Ok((commits, lfs, edited))
}

fn destination_path(command: &CommandHelper, path: &str) -> Result<PathBuf, CommandError> {
    if path.is_empty() || path.contains('\0') {
        return Err(user_error("Invalid sync destination path"));
    }
    let path = if path == "~" || path.starts_with("~/") {
        let home = command
            .config_env()
            .home_dir()
            .ok_or_else(|| user_error("Remote home directory is unavailable"))?;
        home.join(path.strip_prefix("~/").unwrap_or(""))
    } else {
        command.cwd().join(path)
    };
    Ok(path)
}

async fn open_destination(
    ui: &Ui,
    command: &CommandHelper,
    path: &Path,
    hash: &str,
) -> Result<WorkspaceCommandHelper, CommandError> {
    let kind = match hash {
        "sha1" => gix::hash::Kind::Sha1,
        "sha256" => gix::hash::Kind::Sha256,
        _ => return Err(user_error("Unsupported sync object hash algorithm")),
    };
    if !path.join(".kk").is_dir() {
        if path.try_exists()? && fs::read_dir(path)?.next().transpose()?.is_some() {
            return Err(user_error(
                "Sync destination is nonempty and is not a kk workspace",
            ));
        }
        fs::create_dir_all(path)?;
        let root = dunce::canonicalize(path)?;
        let (settings, _) = command.settings_for_new_workspace(ui, &root)?;
        // A later sync can supply module pins even when the initial offer has none.
        Workspace::init_owned_internal_git(
            &settings,
            &root,
            jj_lib::ref_name::WorkspaceName::DEFAULT,
            kind,
            &jj_lib::default_backend_factories::default_backend_factories(),
        )
        .await?;
        writeln!(
            ui.status(),
            "Initialized kk workspace at {}.",
            root.display()
        )?;
    }
    open_sync_workspace(ui, command, path, None).await
}

#[derive(PartialEq)]
struct DestinationIdentity {
    workspace: jj_lib::file_util::FileIdentity,
    repository: jj_lib::file_util::FileIdentity,
    name: jj_lib::ref_name::WorkspaceNameBuf,
}

impl DestinationIdentity {
    fn read(workspace: &Workspace) -> io::Result<Self> {
        use jj_lib::file_util::FileIdentity;
        Ok(Self {
            workspace: FileIdentity::from_symlink_path(
                workspace.workspace_root().join(".kk/working_copy"),
            )?,
            repository: FileIdentity::from_symlink_path(workspace.repo_path())?,
            name: workspace.workspace_name().to_owned(),
        })
    }
}

async fn open_sync_workspace(
    ui: &Ui,
    command: &CommandHelper,
    path: &Path,
    expected: Option<&DestinationIdentity>,
) -> Result<WorkspaceCommandHelper, CommandError> {
    let root = dunce::canonicalize(path)?;
    let (settings, _) = command.settings_for_new_workspace(ui, &root)?;
    let mut workspace = command.load_workspace_at(&root, &settings)?;
    if let Some(expected) = expected
        && *expected != DestinationIdentity::read(&workspace)?
    {
        return Err(user_error("Sync destination changed during transfer"));
    }
    if bundle::snapshot::recover_boundaries(workspace.repo_path(), workspace.repo_loader())
        .map_err(user_error)?
    {
        workspace = command.load_workspace_at(&root, &settings)?;
        let repo = workspace.repo_loader().load_at_head(None).await?;
        bundle::snapshot::publish(workspace.repo_path(), &repo)
            .await
            .map_err(user_error)?;
    }
    if workspace.workspace_root() != root {
        return Err(user_error("Sync requires a kk workspace root"));
    }
    let repo = workspace.repo_loader().load_at_head(None).await?;
    command.for_workable_repo(ui, workspace, repo)
}

fn monitor_input(
    mut source: impl io::Read + Send + 'static,
    peer: Arc<SnapshotCancellation>,
) -> io::Result<tokio::io::DuplexStream> {
    let (input, mut writer) = tokio::io::duplex(128 * 1024);
    let runtime = tokio::runtime::Handle::current();
    // Keep reading while the executor is in synchronous Git or repository code.
    // This thread belongs to the endpoint process and can outlive the final reply.
    std::thread::Builder::new()
        .name("kk-sync-input".to_owned())
        .spawn(move || {
            let mut buffer = [0; 64 * 1024];
            loop {
                match source.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        if runtime
                            .block_on(writer.write_all(&buffer[..count]))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            peer.cancel();
        })?;
    Ok(input)
}

async fn snapshot_for_sync(
    ui: &Ui,
    command: &CommandHelper,
    workspace: &mut WorkspaceCommandHelper,
    peer: Option<&Arc<SnapshotCancellation>>,
) -> Result<(), CommandError> {
    command.set_snapshot_cancel(peer.cloned());
    let result = workspace.maybe_snapshot(ui).await;
    command.set_snapshot_cancel(None);
    result?;
    command.publish_repository_metadata()
}

pub(super) async fn receive(ui: &Ui, command: &CommandHelper) -> Result<(), CommandError> {
    let peer = Arc::new(SnapshotCancellation::default());
    let mut input = monitor_input(io::stdin(), peer.clone())?;
    let mut output = tokio::io::stdout();
    write_frame(
        &mut output,
        &Reply::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .await?;
    let result = receive_inner(ui, command, &mut input, &mut output, &peer).await;
    if let Err(err) = &result
        && !peer.is_cancelled()
    {
        drop(
            write_frame(
                &mut output,
                &Reply::Error {
                    message: err.error.to_string(),
                },
            )
            .await,
        );
    }
    result
}

async fn receive_inner(
    ui: &Ui,
    command: &CommandHelper,
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    peer: &Arc<SnapshotCancellation>,
) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation
        || command.global_args().ignore_working_copy
        || command.global_args().at_operation.is_some()
    {
        return Err(user_error(
            "Sync receiver does not accept operation or working-copy overrides",
        ));
    }
    let request: Request = match read_frame(input).await? {
        EndpointRequest::Push(request) => request,
        EndpointRequest::Pull(request) => {
            return serve_pull(ui, command, request, input, output, peer).await;
        }
    };
    if request.version != PROTOCOL_VERSION && request.version != MODULE_PROTOCOL_VERSION {
        return Err(user_error("Incompatible kk sync protocol"));
    }
    let mut lists = (&mut *input).take(MAX_INVENTORY_BYTES);
    let inventory = Inventory {
        object_format: request.object_format,
        commits: read_list(&mut lists).await?,
        objects: read_list(&mut lists).await?,
        lfs: read_list::<LfsObject>(&mut lists).await?,
        modules: if request.version == MODULE_PROTOCOL_VERSION {
            read_modules(&mut lists).await?
        } else {
            Vec::new()
        },
    };
    let checkout = match (&request.current, &request.edit) {
        (Some(id), None) => Checkout::Current(id),
        (None, edit) => Checkout::Edit(edit.as_deref()),
        (Some(_), Some(_)) => return Err(user_error("Multiple sync checkout modes requested")),
    };
    let path = destination_path(command, &request.path)?;
    receive_transfer(
        ui,
        command,
        &path,
        checkout,
        inventory,
        input,
        output,
        Some(peer),
    )
    .await
    .map(|_| ())
}

#[expect(clippy::too_many_arguments)]
async fn receive_transfer(
    ui: &Ui,
    command: &CommandHelper,
    path: &Path,
    checkout: Checkout<'_>,
    inventory: Inventory,
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    peer: Option<&Arc<SnapshotCancellation>>,
) -> Result<Reply, CommandError> {
    let cancel = peer.map_or_else(Cancellation::default, |peer| Cancellation::new(peer.flag()));
    cancel.check()?;
    if inventory.commits.is_empty() {
        return Err(user_error("Sync requires at least one selected commit"));
    }
    let edit = checkout.target();
    if checkout.requires_child() && inventory.commits.len() != 1 {
        return Err(user_error(
            "sync-current requires exactly one source commit",
        ));
    }
    if edit.is_some_and(|id| !inventory.commits.iter().any(|commit| commit.id == id)) {
        return Err(user_error(
            "Sync edit target is outside the offered history",
        ));
    }
    let negotiation = ui.progress().stage("Negotiating missing sync objects");
    let workspace = open_destination(ui, command, path, &inventory.object_format).await?;
    let missing = bundle::sync::missing_in_workspace_cancellable(
        workspace.repo().as_ref(),
        &inventory,
        path,
        cancel,
    )
    .await
    .map_err(user_error)?;
    let (expected_commits, expected_objects, expected_lfs) = missing.counts();
    let expected_bundle = !missing.is_empty();
    let destination_identity = DestinationIdentity::read(workspace.workspace())?;
    let requested_commits: BTreeSet<_> = missing.commits.iter().cloned().collect();
    drop(workspace);
    command.finish_repository_phase()?;
    write_frame(output, &Reply::Need).await?;
    write_list(output, &missing.commits).await?;
    write_list(output, &missing.objects).await?;
    write_list(output, &missing.lfs).await?;
    for module in &missing.modules {
        write_list(output, &module.commits).await?;
        write_list(output, &module.objects).await?;
        write_list(output, &module.lfs).await?;
    }
    drop(negotiation);
    let waiting = ui.progress().stage("Waiting for remote bundle");
    let transfer: Transfer = read_frame(input).await?;
    drop(waiting);
    if (transfer.bytes != 0) != expected_bundle {
        return Err(user_error(
            "Sync bundle does not match the negotiated transfer",
        ));
    }
    let temporary = temporary_directory()?;
    let file = temporary.path().join("sync.kkbundle");
    if transfer.bytes != 0 {
        if transfer.bytes > MAX_TRANSFER_SIZE {
            return Err(user_error("Sync bundle exceeds the transfer budget"));
        }
        // Leave room for quarantine on the same temporary volume.
        #[cfg(any(unix, windows))]
        if transfer.bytes > jj_lib::file_util::available_space(temporary.path())? / 2 {
            return Err(user_error(
                "Insufficient temporary space to receive and validate the sync bundle",
            ));
        }
        let mut staged = tokio::fs::File::create(&file).await?;
        let progress = ui
            .progress()
            .start("Receiving bundle", "bytes", Some(transfer.bytes));
        if copy_transfer(&mut input.take(transfer.bytes), &mut staged, progress).await?
            != transfer.bytes
        {
            return Err(user_error("Truncated sync bundle; no commits were applied"));
        }
        let _saving = ui.progress().stage("Saving received bundle");
        staged.flush().await?;
        staged.sync_all().await?;
    }
    cancel.check()?;
    let _progress = ui.progress().stage("Verifying and importing sync bundle");
    // Reload after negotiation so concurrent receiver operations are not overwritten.
    let mut workspace = open_sync_workspace(ui, command, path, Some(&destination_identity)).await?;
    if edit.is_some() {
        snapshot_for_sync(ui, command, &mut workspace, peer).await?;
    }
    if transfer.bytes != 0 {
        bundle::snapshot::stage_in_workspace_cancellable(
            workspace.repo(),
            &file,
            (&inventory, &missing),
            path,
            cancel,
        )
        .await
        .map_err(user_error)?;
        // The durable import must finish before honoring a disconnect.
        drop(workspace);
        workspace = open_sync_workspace(ui, command, path, Some(&destination_identity)).await?;
        command.publish_repository_metadata()?;
    }
    let remaining = bundle::sync::missing_in_workspace_cancellable(
        workspace.repo().as_ref(),
        &inventory,
        path,
        cancel,
    )
    .await
    .map_err(user_error)?;
    if remaining.modules.iter().any(|module| !module.is_empty())
        || !remaining.lfs.is_empty()
        || !remaining.objects.is_empty()
        || remaining
            .commits
            .iter()
            .any(|id| requested_commits.contains(id))
    {
        return Err(user_error(
            "Bundle did not satisfy the negotiated commit and LFS inventory",
        ));
    }
    let current = if let Checkout::Current(id) = checkout {
        let id =
            CommitId::try_from_hex(id).ok_or_else(|| user_error("Invalid source commit ID"))?;
        let commit = workspace.repo().store().get_commit_async(&id).await?;
        Some(super::super::sync_current::prepare_checkout(&workspace, commit).await?)
    } else {
        None
    };
    let env = command.workspace_environment(ui, workspace.workspace())?;
    let name = workspace.workspace_name().to_owned();
    let mut tx = workspace.start_transaction();
    // Snapshotting receiver edits can hide an offered commit that was present at
    // negotiation time. Retain both that exact version and the saved receiver work.
    let mut retained = Vec::new();
    for hex in &remaining.commits {
        cancel.check()?;
        let id = CommitId::try_from_hex(hex).expect("validated inventory ID");
        retained.push(tx.repo().store().get_commit_async(&id).await?);
    }
    tx.repo_mut().add_heads(&retained).await?;
    cancel.check()?;
    let edited = if let Some(current) = current {
        let child = current.checkout_child(ui, tx, name).await?;
        current.materialize(ui, &mut workspace, &child).await?;
        Some(child.id().hex())
    } else if let Some(hex) = edit {
        let id =
            CommitId::try_from_hex(hex).ok_or_else(|| user_error("Invalid sync edit target"))?;
        let immutable =
            env.resolve_immutable_expression(tx.repo(), command.runner_options().ignore_immutable)?;
        if !immutable
            .intersection(&RevsetExpression::commit(id.clone()))
            .evaluate(tx.repo())?
            .is_empty()
            .await?
        {
            return Err(user_error("Sync target is immutable; use --no-edit"));
        }
        cancel.check()?;
        // Retain the old workspace commit, including empty receiver-only work.
        tx.repo_mut().set_wc_commit(name, id)?;
        tx.request_submodule_checkout();
        let stats = tx
            .finish_with_checkout_stats(ui, "sync bundle and edit")
            .await
            .map_err(|err| {
                err.hinted("Sync could not finish checkout; commits may already be published.")
            })?;
        if stats.skipped_files != 0 {
            return Err(user_error(
                "Commits were synchronized, but checkout was blocked by existing files",
            ));
        }
        Some(hex.to_owned())
    } else {
        let tx = tx.into_inner();
        if tx.repo().has_changes() {
            tx.commit("sync bundle").await?;
        }
        None
    };
    let done = Reply::Done {
        commits: expected_commits,
        lfs: expected_lfs,
        objects: expected_objects,
        edited,
    };
    drop(workspace);
    command.finish_repository_phase()?;
    write_frame(output, &done).await?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::sync::Arc;
    use std::time::Duration;
    use std::time::Instant;

    use tokio::io::AsyncReadExt as _;

    use super::monitor_input;
    use super::parse_destination;
    use crate::cli_util::SnapshotCancellation;

    #[tokio::test]
    async fn disconnect_is_observed_while_endpoint_is_busy() -> std::io::Result<()> {
        let (reader, mut sender) = std::io::pipe()?;
        let peer = Arc::new(SnapshotCancellation::default());
        let mut input = monitor_input(reader, peer.clone())?;
        let mut buffer = [0; 7];
        sender.write_all(b"request")?;
        input.read_exact(&mut buffer).await?;
        assert_eq!(&buffer, b"request");
        drop(sender);

        // Synchronous repository code can keep the executor from polling futures.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !peer.is_cancelled() {
            assert!(Instant::now() < deadline, "did not observe peer EOF");
            std::thread::sleep(Duration::from_millis(1));
        }

        assert_eq!(input.read(&mut buffer).await?, 0);
        Ok(())
    }

    #[test]
    fn ssh_destination_syntax() {
        assert_eq!(
            parse_destination("alias:~/repo with space").unwrap(),
            ("alias".to_owned(), "~/repo with space")
        );
        assert_eq!(
            parse_destination("u@[::1]:/repo").unwrap(),
            ("u@::1".to_owned(), "/repo")
        );
        assert_eq!(
            parse_destination("host:build[1]").unwrap(),
            ("host".to_owned(), "build[1]")
        );
        for target in [
            "repo",
            "-oProxyCommand=x:repo",
            "host::module",
            "ssh://host/repo",
            "host:",
            "host;cmd:repo",
            "[::1]/repo",
        ] {
            assert!(parse_destination(target).is_err(), "{target}");
        }
    }
}
