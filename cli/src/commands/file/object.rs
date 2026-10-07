// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::io::Write as _;

use jj_lib::backend::FileId;
use jj_lib::file_object::FileObject;
use jj_lib::file_util::copy_async_to_sync;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::ui::Ui;

/// Query a file object, resolving LFS pointers to their actual contents and size
///
/// Takes a full file blob ID, not a path or an LFS payload SHA-256. Size uses
/// the pointer's declared payload size even if its contents are unavailable.
/// Content requires a locally cached, verified payload; missing contents and
/// unsupported LFS extensions are errors. Neither query downloads contents or
/// snapshots the working copy.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct FileObjectArgs {
    /// Full hexadecimal file blob ID
    id: String,
}

pub(crate) async fn cmd_file_object(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FileObjectArgs,
    size_only: bool,
) -> Result<(), CommandError> {
    let id = FileId::try_from_hex(&args.id)
        .ok_or_else(|| user_error(format!("Invalid hex file id: {:?}", args.id)))?;
    let workspace = command.load_workspace_readonly()?;
    let file = FileObject::load(workspace.repo_loader().store().clone(), id)
        .await
        .map_err(|err| user_error_with_message("Failed to load file object", err))?;
    if size_only {
        writeln!(ui.stdout(), "{}", file.size())?;
    } else {
        let reader = file
            .read()
            .await
            .map_err(|err| user_error_with_message("Failed to read file contents", err))?;
        copy_async_to_sync(reader, &mut ui.stdout()).await?;
    }

    Ok(())
}
