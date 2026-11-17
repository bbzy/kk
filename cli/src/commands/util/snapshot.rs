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

use crate::cli_util::CommandHelper;
use crate::cli_util::print_snapshot_stats;
use crate::command_error::CommandError;
use crate::ui::Ui;

/// Snapshot the working copy if needed
///
/// Snapshots the working copy and updates the working-copy commit if the
/// working copy has changed since the last snapshot. Since almost every command
/// snapshots the working copy, there is very little reason to run this command
/// as a human; it is mostly meant for scripts.
///
/// If you want to see the ID of the current operation after this command, run
/// `kk operation log --limit 1`. However, since that command also snapshots the
/// working copy, there would be no need to run `kk util snapshot` first.
///
/// ### Example of programmatic snapshotting
///
/// Consider the following:
///
/// ```bash
/// $ echo content > new-file.txt
/// # At this point, `kk` does not know about `new-file.txt`.
/// $ ./my-script-that-runs-kk-commands
/// # Since the script ran `kk` commands, the changes to `new-file.txt` have
/// # been snapshotted in an operation, which you can see with:
/// $ kk operation log --patch
/// ```
///
/// If `my-script-that-runs-kk-commands` has a "sandwich" of `kk util snapshot`
/// at the beginning and end of the script, then the operation that captures
/// `new-file.txt` will be distinct from the operations created by the `kk`
/// commands in that script. In addition, the `kk operation log --patch` that
/// you ran on the command-line after the script would also have its own
/// operation if needed. However, without `kk util snapshot`, these operations
/// will be mixed together in the operation log. If this is important to you,
/// then `kk util snapshot` is useful here to explicitly trigger a snapshot.
///
/// ### Checking if the operation ID changed
///
/// If you want to compare "before and after" operation IDs, it may be better to
/// use `kk operation log --no-graph --limit 1 -T id` to query for operation
/// information, which you can store in a variable in a script. You can then
/// compare these values as needed to figure out if anything changed during a
/// `kk` command, such as:
///
/// ```bash
/// start_op_id="$(kk op log -G -n 1 -T id)"
/// kk fetch || exit
/// fetch_op_id="$(kk op log -G -n 1 -T id)"
/// if [[ "${start_op_id}" == "${fetch_op_id}" ]]; then
///   # Nothing was fetched.
///   exit 0
/// fi
/// kk rebase -r 'mutable()' -o 'trunk()'
/// rebase_op_id="$(kk op log -G -n 1 -T id)"
/// if [[ "${fetch_op_id}" == "${rebase_op_id}" ]]; then
///   # Nothing was rebased.
///   exit 0
/// fi
/// echo "Fetched and rebased!"
/// ```
///
/// Note that `kk util snapshot` does not output an operation ID, so it is not
/// suitable for checks such as these.
#[derive(clap::Args, Clone, Debug)]
#[command(verbatim_doc_comment)]
pub struct UtilSnapshotArgs {}

pub async fn cmd_util_snapshot(
    ui: &mut Ui,
    command: &CommandHelper,
    _args: &UtilSnapshotArgs,
) -> Result<(), CommandError> {
    let (workspace_command, stats, was_snapshot_taken) =
        command.workspace_helper_for_snapshot(ui).await?;
    print_snapshot_stats(ui, &stats, workspace_command.env().path_converter())?;
    if was_snapshot_taken {
        writeln!(ui.status(), "Snapshot complete.")?;
    } else {
        writeln!(ui.status(), "No snapshot needed.")?;
    }

    Ok(())
}
