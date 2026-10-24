// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;

use clap_complete::ArgValueCompleter;
use futures::TryStreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::bundle;
use jj_lib::bundle::sync::Inventory;
use jj_lib::bundle::sync::LfsObject;
use jj_lib::bundle::sync::Missing;
use jj_lib::bundle::sync::SyncPlan;
use jj_lib::git::GitSettings;
use jj_lib::local_working_copy::LockedLocalWorkingCopy;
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

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::complete;
use crate::ui::Ui;

const PROTOCOL_VERSION: u32 = 2;
const MAX_FRAME_SIZE: u64 = 64 * 1024 * 1024;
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    path: String,
    object_format: String,
    edit: Option<String>,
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

async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> Result<(), CommandError> {
    let bytes = serde_json::to_vec(value).map_err(user_error)?;
    if bytes.len() as u64 > MAX_FRAME_SIZE {
        return Err(user_error("Sync metadata exceeds the supported size"));
    }
    writer.write_u64_le(bytes.len() as u64).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<T, CommandError> {
    let size = reader.read_u64_le().await.map_err(|err| {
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
    reader.read_exact(&mut bytes).await?;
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

fn temporary_directory() -> Result<TempDir, CommandError> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("kk-bundle-sync-");
    Ok(if let Some(path) = std::env::var_os("TEMP_DIR") {
        builder.tempdir_in(path)?
    } else {
        builder.tempdir()?
    })
}

fn parse_destination(destination: &str) -> Result<(String, &str), CommandError> {
    let separator = if let Some(start) = destination.find('[') {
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
    let selection = workspace
        .parse_revset(ui, args.revisions.as_ref().unwrap_or(&RevisionArg::AT))?
        .resolve().await?;
    let selected: BTreeSet<_> = selection
        .clone()
        .evaluate(workspace.repo().as_ref())?
        .stream()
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
        .try_collect()
        .await?;
    let edit = if args.no_edit {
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
        .try_collect()
        .await?;
    let mut commits = Vec::new();
    for id in ids.iter().rev() {
        commits.push(workspace.repo().store().get_commit_async(id).await?);
    }
    let plan = SyncPlan::prepare(
        workspace.repo().as_ref(),
        &commits,
        workspace.workspace_root(),
    )
    .await
    .map_err(user_error)?;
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

/// Transfers an already captured source selection without accessing a working copy.
pub(crate) async fn send_plan(
    ui: &Ui,
    repo: &dyn jj_lib::repo::Repo,
    plan: &SyncPlan,
    options: jj_lib::git::GitSubprocessOptions,
    destination: &str,
    edit: Option<String>,
) -> Result<(), CommandError> {
    let (host, path) = parse_destination(destination)?;
    let inventory = plan.inventory();
    let request = Request {
        version: PROTOCOL_VERSION,
        path: path.to_owned(),
        object_format: inventory.object_format.clone(),
        edit,
    };
    let mut process = std::process::Command::new("ssh");
    process
        .args(["-T", "--", &host, "kk bundle sync-receive"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    jj_lib::subprocess_util::suppress_console_window(&mut process);
    let mut child = tokio::process::Command::from(process)
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| user_error_with_message("Failed to start SSH", err))?;
    let result = async {
        let mut input = child.stdin.take().expect("piped SSH stdin");
        let mut output = child.stdout.take().expect("piped SSH stdout");
        match read_reply(&mut output).await? {
            Reply::Hello {
                version: PROTOCOL_VERSION,
            } => {}
            _ => return Err(user_error("Incompatible remote kk sync protocol")),
        }
        write_frame(&mut input, &request).await?;
        write_list(&mut input, &inventory.commits).await?;
        write_list(&mut input, &inventory.objects).await?;
        write_list(&mut input, &inventory.lfs).await?;
        let Reply::Need = read_reply(&mut output).await? else {
            return Err(user_error("Expected remote sync inventory"));
        };
        let missing = Missing {
            commits: read_list(&mut output).await?,
            objects: read_list(&mut output).await?,
            lfs: read_list(&mut output).await?,
        };
        writeln!(
            ui.status(),
            "Remote needs {} commits, {} Git objects and {} LFS objects.",
            missing.commits.len(),
            missing.objects.len(),
            missing.lfs.len()
        )?;
        let temporary = temporary_directory()?;
        let file = temporary.path().join("sync.kkbundle");
        let bytes = if missing.is_empty() {
            0
        } else {
            plan.pack(repo, &missing, &file, options)
                .map_err(user_error)?;
            fs::metadata(&file)?.len()
        };
        write_frame(&mut input, &Transfer { bytes }).await?;
        if bytes != 0 {
            writeln!(ui.status(), "Sending one bundle ({bytes} bytes).")?;
            tokio::io::copy(&mut tokio::fs::File::open(&file).await?, &mut input).await?;
            input.flush().await?;
        }
        let Reply::Done {
            commits,
            lfs,
            objects,
            edited,
        } = read_reply(&mut output).await?
        else {
            return Err(user_error("Expected remote sync completion"));
        };
        if commits != missing.commits.len()
            || objects != missing.objects.len()
            || lfs != missing.lfs.len()
            || edited != request.edit
        {
            return Err(user_error(
                "Remote sync completion does not match the requested transfer",
            ));
        }
        input.shutdown().await?;
        Ok((commits, lfs, edited))
    }
    .await;
    if result.is_err() {
        drop(child.kill().await);
    }
    let status = child.wait().await?;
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
    if let Some(id) = edited {
        writeln!(ui.status(), "Remote working copy: {id}")?;
    }
    Ok(())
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
        Workspace::init_internal_git(&settings, &root, kind).await?;
        writeln!(
            ui.status(),
            "Initialized remote kk workspace at {}.",
            root.display()
        )?;
    }
    let root = dunce::canonicalize(path)?;
    let (settings, _) = command.settings_for_new_workspace(ui, &root)?;
    let mut workspace = command.load_workspace_at(&root, &settings)?;
    if bundle::snapshot::recover_boundaries(workspace.repo_path(), workspace.repo_loader())
        .map_err(user_error)?
    {
        workspace = command.load_workspace_at(&root, &settings)?;
        let repo = workspace.repo_loader().load_at_head().await?;
        bundle::snapshot::publish(workspace.repo_path(), &repo)
            .await
            .map_err(user_error)?;
    }
    if workspace.workspace_root() != root {
        return Err(user_error("Sync destination must be a kk workspace root"));
    }
    let repo = workspace.repo_loader().load_at_head().await?;
    command.for_workable_repo(ui, workspace, repo)
}

pub(super) async fn receive(ui: &Ui, command: &CommandHelper) -> Result<(), CommandError> {
    let mut input = tokio::io::stdin();
    let mut output = tokio::io::stdout();
    write_frame(
        &mut output,
        &Reply::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .await?;
    let result = receive_inner(ui, command, &mut input, &mut output).await;
    if let Err(err) = &result {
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
) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation
        || command.global_args().ignore_working_copy
        || command.global_args().at_operation.is_some()
    {
        return Err(user_error(
            "Sync receiver does not accept operation or working-copy overrides",
        ));
    }
    let request: Request = read_frame(input).await?;
    if request.version != PROTOCOL_VERSION {
        return Err(user_error("Incompatible kk sync protocol"));
    }
    let inventory = Inventory {
        object_format: request.object_format,
        commits: read_list(input).await?,
        objects: read_list(input).await?,
        lfs: read_list::<LfsObject>(input).await?,
    };
    if inventory.commits.is_empty() {
        return Err(user_error("Sync requires at least one selected commit"));
    }
    if request
        .edit
        .as_ref()
        .is_some_and(|id| !inventory.commits.contains(id))
    {
        return Err(user_error(
            "Sync edit target is outside the offered history",
        ));
    }
    let path = destination_path(command, &request.path)?;
    let workspace = open_destination(ui, command, &path, &inventory.object_format).await?;
    let missing = bundle::sync::missing(workspace.repo().as_ref(), &inventory)
        .await
        .map_err(user_error)?;
    let expected_commits = missing.commits.len();
    let expected_lfs = missing.lfs.len();
    let expected_objects = missing.objects.len();
    let expected_bundle = !missing.is_empty();
    let requested_commits: BTreeSet<_> = missing.commits.iter().cloned().collect();
    write_frame(output, &Reply::Need).await?;
    write_list(output, &missing.commits).await?;
    write_list(output, &missing.objects).await?;
    write_list(output, &missing.lfs).await?;
    drop(workspace);
    let transfer: Transfer = read_frame(input).await?;
    if (transfer.bytes != 0) != expected_bundle {
        return Err(user_error(
            "Sync bundle does not match the negotiated transfer",
        ));
    }
    let temporary = temporary_directory()?;
    let file = temporary.path().join("sync.kkbundle");
    if transfer.bytes != 0 {
        let mut staged = tokio::fs::File::create(&file).await?;
        if tokio::io::copy(&mut input.take(transfer.bytes), &mut staged).await? != transfer.bytes {
            return Err(user_error("Truncated sync bundle; no commits were applied"));
        }
        staged.flush().await?;
        staged.sync_all().await?;
    }
    // Reload after negotiation so concurrent remote operations are not overwritten.
    let mut workspace = open_destination(ui, command, &path, &inventory.object_format).await?;
    let options = GitSettings::from_settings(workspace.settings())?.to_subprocess_options();
    if request.edit.is_some() {
        workspace.maybe_snapshot(ui).await?;
    }
    if transfer.bytes != 0 {
        bundle::snapshot::stage(
            workspace.repo(),
            &file,
            options,
            Some((&inventory, &missing)),
        )
        .await
        .map_err(user_error)?;
        drop(workspace);
        workspace = open_destination(ui, command, &path, &inventory.object_format).await?;
    }
    let env = command.workspace_environment(ui, workspace.workspace())?;
    let name = workspace.workspace_name().to_owned();
    let mut tx = workspace.start_transaction();
    let remaining = bundle::sync::missing(tx.repo(), &inventory)
        .await
        .map_err(user_error)?;
    if !remaining.lfs.is_empty()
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
    // Snapshotting remote edits can hide an offered commit that was present at
    // negotiation time. Retain both that exact version and the saved remote work.
    let mut retained = Vec::new();
    for hex in &remaining.commits {
        let id = CommitId::try_from_hex(hex).expect("validated inventory ID");
        retained.push(tx.repo().store().get_commit_async(&id).await?);
    }
    tx.repo_mut().add_heads(&retained).await?;
    if let Some(hex) = &request.edit {
        let id =
            CommitId::try_from_hex(hex).ok_or_else(|| user_error("Invalid sync edit target"))?;
        let immutable = env.resolve_immutable_expression(tx.repo())?;
        if !immutable
            .intersection(&RevsetExpression::commit(id.clone()))
            .evaluate(tx.repo())?
            .is_empty()?
        {
            return Err(user_error("Remote sync target is immutable; use --no-edit"));
        }
        // Retain the old workspace commit, including empty remote-only work.
        tx.repo_mut().set_wc_commit(name, id)?;
        tx.request_submodule_checkout();
        let stats = tx
            .finish_with_checkout_stats(ui, "sync bundle and edit")
            .await
            .map_err(|err| {
                err.hinted(
                    "Remote sync could not finish checkout; commits may already be published.",
                )
            })?;
        if stats.skipped_files != 0 {
            return Err(user_error(
                "Commits were synchronized, but checkout was blocked by existing files",
            ));
        }
        // Importing missing LFS contents may require materializing pointers even
        // when the current commit and its recorded tree did not change.
        let result: Result<(), CommandError> = async {
            let op_id = workspace.repo().op_id().clone();
            let (mut locked, _) = workspace.start_working_copy_mutation().await?;
            let wc = locked
                .locked_wc()
                .downcast_mut::<LockedLocalWorkingCopy>()
                .ok_or_else(|| user_error("Sync checkout requires a local working copy"))?;
            wc.checkout_lfs().await.map_err(user_error)?;
            locked.finish(op_id).await?;
            Ok(())
        }
        .await;
        result.map_err(|err| {
            err.hinted("Commits were synchronized, but LFS checkout did not finish.")
        })?;
    } else {
        let tx = tx.into_inner();
        if tx.repo().has_changes() {
            tx.commit("sync bundle").await?;
        }
    }
    write_frame(
        output,
        &Reply::Done {
            commits: expected_commits,
            lfs: expected_lfs,
            objects: expected_objects,
            edited: request.edit,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::parse_destination;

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
