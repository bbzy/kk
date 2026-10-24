// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::io::Write as _;
use std::path::PathBuf;

use clap_complete::ArgValueCompleter;
use futures::TryStreamExt as _;
use jj_lib::bundle;
use jj_lib::git::GitSettings;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::complete;
use crate::ui::Ui;

pub(crate) mod sync;

/// Transfer commit graphs and LFS contents through files or SSH
#[derive(clap::Subcommand, Clone, Debug)]
pub(crate) enum BundleCommand {
    Pack(PackArgs),
    Apply(ApplyArgs),
    SyncTo(sync::SyncToArgs),
    #[command(hide = true)]
    SyncReceive,
}

/// Pack commits with one external parent, including replay baselines and LFS contents
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct PackArgs {
    /// Commits to include; branches and merges are allowed
    #[arg(value_name = "REVSET")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    revisions: RevisionArg,
    /// Output bundle file (must not already exist)
    file: PathBuf,
}

/// Restore a bundle at its original parent or replay it onto another commit
///
/// Leaves the current workspace and bookmarks in place. Existing and replayed
/// conflicts are preserved. No remote configuration or network access is needed.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct ApplyArgs {
    /// Bundle file to apply
    file: PathBuf,
    /// Replay onto this parent; the original parent need not exist locally
    #[arg(long, value_name = "REVISION")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    onto: Option<RevisionArg>,
}

pub(crate) async fn cmd_bundle(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &BundleCommand,
) -> Result<(), CommandError> {
    if matches!(args, BundleCommand::SyncTo(_) | BundleCommand::SyncReceive) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        return runtime.block_on(async {
            match args {
                BundleCommand::SyncTo(args) => sync::send(ui, command, args).await,
                BundleCommand::SyncReceive => sync::receive(ui, command).await,
                _ => unreachable!(),
            }
        });
    }
    let mut workspace = command.workspace_helper(ui).await?;
    let options = GitSettings::from_settings(workspace.settings())?.to_subprocess_options();
    match args {
        BundleCommand::Pack(args) => {
            let ids: Vec<_> = workspace
                .parse_revset(ui, &args.revisions)?
                .evaluate_to_commit_ids().await?
                .try_collect()
                .await?;
            let mut commits = Vec::new();
            for id in ids.iter().rev() {
                commits.push(workspace.repo().store().get_commit_async(id).await?);
            }
            bundle::pack(
                workspace.repo().as_ref(),
                &commits,
                workspace.workspace_root(),
                &args.file,
                options,
            )
            .await
            .map_err(user_error)?;
            writeln!(
                ui.status(),
                "Packed {} commits into {}.",
                commits.len(),
                args.file.display()
            )?;
        }
        BundleCommand::Apply(args) => {
            let onto = if let Some(revision) = &args.onto {
                Some(workspace.resolve_single_rev(ui, revision).await?)
            } else {
                None
            };
            let mut tx = workspace.start_transaction();
            let result = bundle::apply(tx.repo_mut(), &args.file, onto.as_ref(), options)
                .await
                .map_err(user_error)?;
            tx.finish(ui, "apply bundle").await?;
            writeln!(
                ui.status(),
                "Applied {} commits with {} heads.",
                result.commits,
                result.heads.len()
            )?;
            for head in result.heads {
                writeln!(
                    ui.status(),
                    "{} {}",
                    head.change_id().reverse_hex(),
                    head.id().hex()
                )?;
            }
            if !result.conflicts.is_empty() {
                writeln!(
                    ui.status(),
                    "{} imported commits contain conflicts.",
                    result.conflicts.len()
                )?;
            }
        }
        BundleCommand::SyncTo(_) | BundleCommand::SyncReceive => unreachable!(),
    }
    Ok(())
}
