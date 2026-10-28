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

use clap_complete::ArgValueCompleter;
use futures::TryStreamExt as _;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::revset::RevsetExpression;
use jj_lib::squash_range::LineSelection;
use jj_lib::squash_range::RangeSquashPlan;
use jj_lib::squash_range::SelectionSide;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::complete;
use crate::ui::Ui;

/// Move a file or selected lines from a linear range into an existing commit
///
/// Select from the aggregate diff between the oldest source's parent and the
/// newest source. The destination must be outside the range on the same linear
/// ancestry of the working copy. Source and destination descriptions and change
/// IDs are preserved, including emptied commits. The working-copy content and
/// outside descendant snapshots do not change.
///
/// Line numbers start at 1 and include both endpoints. The default side is the
/// newest source (modified); use --side original to select deleted lines in the
/// oldest source's parent. Omit --begin and --end to move the complete file,
/// including its existence and executable bit. Detected renames use the
/// destination path; detected renames and copies require whole-file selection.
/// Binary and LFS files also require whole-file selection. Unresolved conflicts,
/// merge commits, immutable history, and ambiguous projections are rejected.
/// Moving across a rename or copy preceding the source range is unsupported.
///
/// The rewrite is published as one operation. Concurrent repository changes
/// before publication cause an error rather than reinterpreting the selection.
/// Normal working-copy snapshotting happens before this transaction; object
/// writes and working-copy metadata updates are not rolled back on failure.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct SquashRangeArgs {
    /// Nonempty, continuous linear source range, for example 'BASE..HEAD'
    #[arg(long, value_name = "REVSET")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_mutable))]
    from: RevisionArg,

    /// Existing destination before or after the source range
    #[arg(long, value_name = "REV")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_mutable))]
    into: RevisionArg,

    /// Exact file path; omit line numbers to select the whole file
    #[arg(value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    file: String,

    /// First selected line (1-based, inclusive)
    #[arg(long, requires = "end", value_name = "N")]
    begin: Option<usize>,

    /// Last selected line (1-based, inclusive)
    #[arg(long, requires = "begin", value_name = "M")]
    end: Option<usize>,

    /// Side of the aggregate diff whose line numbers are selected
    #[arg(long, value_enum, default_value = "modified")]
    side: Side,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum Side {
    Original,
    Modified,
}

pub(crate) async fn cmd_squash_range(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &SquashRangeArgs,
) -> Result<(), CommandError> {
    let selection = match (args.begin, args.end) {
        (Some(begin), Some(end)) if begin > 0 && begin <= end => Some(LineSelection {
            side: match args.side {
                Side::Original => SelectionSide::Original,
                Side::Modified => SelectionSide::Modified,
            },
            lines: begin - 1..end,
        }),
        (None, None) => None,
        _ => return Err(user_error("Line numbers must satisfy 1 <= begin <= end")),
    };
    let mut workspace = command.workspace_helper(ui).await?;
    let path = workspace.parse_file_path(&args.file)?;
    if path.is_root()
        || path
            .as_internal_file_string()
            .split('/')
            .any(|component| matches!(component, ".kk" | ".jj" | ".git"))
    {
        return Err(user_error(
            "Select one file inside the repository, excluding repository metadata",
        ));
    }

    let mut sources: Vec<Commit> = workspace
        .parse_revset(ui, &args.from)?
        .evaluate_to_commits().await?
        .try_collect()
        .await?;
    sources.reverse();
    let destination = workspace.resolve_single_rev(ui, &args.into).await?;
    let working = workspace
        .get_wc_commit()
        .await?
        .ok_or_else(|| user_error("No working-copy commit"))?;
    let Some(head) = sources.last() else {
        return Err(user_error("The source range is empty"));
    };
    for commit in [head, &destination] {
        if !workspace
            .repo()
            .index()
            .is_ancestor(commit.id(), working.id())
            .await?
        {
            return Err(user_error(
                "The source range and destination must be ancestors of the working copy",
            ));
        }
    }

    let plan = RangeSquashPlan::prepare(
        workspace.repo().as_ref(),
        &sources,
        &destination,
        &path,
        selection.as_ref(),
    )
    .await
    .map_err(|error| user_error(format!("{}: {error}", args.file)))?;
    if plan.is_empty() {
        writeln!(ui.status(), "Nothing changed.")?;
        return Ok(());
    }

    workspace
        .check_rewritable_expr(&RevsetExpression::commit(plan.root().clone()).descendants())
        .await?;
    let mut tx = workspace.start_transaction();
    let result = plan.apply(tx.repo_mut()).await?;
    let current_wc = tx
        .repo()
        .view()
        .get_wc_commit_id(tx.base_workspace_helper().workspace_name())
        .ok_or_else(|| user_error("Range squash lost the working-copy commit"))?;
    let current_wc = tx.repo().store().get_commit_async(current_wc).await?;
    if current_wc.tree_ids() != working.tree_ids() {
        return Err(user_error("Range squash would change working-copy content"));
    }

    let count = result.rewritten.len();
    let destination_id = result.destination.id().hex();
    tx.finish_if_current(ui, format!("squash range into {}", destination.id().hex()))
        .await?;
    writeln!(
        ui.status(),
        "Moved selected changes into {destination_id}; rewrote {count} commits."
    )?;
    Ok(())
}
