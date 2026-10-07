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

use std::path::PathBuf;

use clap_complete::ArgValueCompleter;
use futures::TryStreamExt as _;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::revset::RevsetExpression;
use jj_lib::squash_range::FileSelection;
use jj_lib::squash_range::LineSelection;
use jj_lib::squash_range::RangeSquashPlan;
use jj_lib::squash_range::SelectionSide;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::complete;
use crate::ui::Ui;

/// Move files or selected lines from a linear range into an existing commit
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
/// destination path. Line selections follow unambiguous renames, using the
/// original path for original-side line numbers, and leave the rename in place.
/// Copies, binary and LFS files require whole-file selection. Unresolved
/// conflicts, merge commits, immutable history, and ambiguous projections are
/// rejected. Whole-file moves across earlier renames or copies are unsupported.
///
/// Use --json-file to read a complete operation, for example:
///
/// {"from":"BASE..HEAD","into":"TARGET","files":[{"path":"src/main.rs",
/// "ranges":[{"begin":10,"end":20},{"begin":35,"end":40,"side":"original"}]},
/// {"path":"assets/icon.png"}]}
///
/// Both the JSON file and selected paths are relative to the invocation directory,
/// using the same path rules as FILE. Omit ranges for a whole file; empty ranges
/// are rejected. Each range defaults to side modified. All selections use the
/// same pre-operation diff; overlapping and adjacent ranges on a side are united.
/// Files must be unique. JSON input cannot be combined with selection arguments.
///
/// The rewrite is published as one operation. Concurrent repository changes
/// before publication cause an error rather than reinterpreting the selection.
/// Normal working-copy snapshotting happens before this transaction; object
/// writes and working-copy metadata updates are not rolled back on failure.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct SquashRangeArgs {
    /// Nonempty, continuous linear source range, for example 'BASE..HEAD'
    #[arg(long, value_name = "REVSET", required_unless_present = "json_file")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_mutable))]
    from: Option<RevisionArg>,

    /// Existing destination before or after the source range
    #[arg(long, value_name = "REV", required_unless_present = "json_file")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_mutable))]
    into: Option<RevisionArg>,

    /// Exact file path; omit line numbers to select the whole file
    #[arg(value_name = "FILE", value_hint = clap::ValueHint::FilePath, required_unless_present = "json_file")]
    file: Option<String>,

    /// Read a complete operation from a JSON file
    #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    #[arg(conflicts_with_all = ["from", "into", "file", "begin", "end", "side"])]
    json_file: Option<PathBuf>,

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

#[derive(clap::ValueEnum, serde::Deserialize, Clone, Copy, Debug, Default)]
#[serde(rename_all = "lowercase")]
enum Side {
    Original,
    #[default]
    Modified,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonOperation {
    from: String,
    into: String,
    files: Vec<JsonFile>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonFile {
    path: String,
    #[serde(default, deserialize_with = "deserialize_ranges")]
    ranges: Option<Vec<JsonRange>>,
}

fn deserialize_ranges<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<JsonRange>>, D::Error> {
    <Vec<JsonRange> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonRange {
    begin: usize,
    end: usize,
    #[serde(default)]
    side: Side,
}

impl SquashRangeArgs {
    fn operation(&self) -> Result<JsonOperation, CommandError> {
        if let Some(path) = &self.json_file {
            let bytes = std::fs::read(path)
                .map_err(|error| user_error(format!("{}: {error}", path.display())))?;
            return serde_json::from_slice(&bytes)
                .map_err(|error| user_error(format!("{}: {error}", path.display())));
        }

        let ranges = match (self.begin, self.end) {
            (Some(begin), Some(end)) => Some(vec![JsonRange {
                begin,
                end,
                side: self.side,
            }]),
            (None, None) => None,
            _ => return Err(user_error("Line numbers must satisfy 1 <= begin <= end")),
        };
        Ok(JsonOperation {
            from: self.from.as_ref().expect("required by clap").to_string(),
            into: self.into.as_ref().expect("required by clap").to_string(),
            files: vec![JsonFile {
                path: self.file.clone().expect("required by clap"),
                ranges,
            }],
        })
    }
}

pub(crate) async fn cmd_squash_range(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &SquashRangeArgs,
) -> Result<(), CommandError> {
    let operation = args.operation()?;
    let input_context = args
        .json_file
        .as_ref()
        .map(|path| format!("{}: ", path.display()))
        .unwrap_or_default();
    let selections = operation
        .files
        .iter()
        .map(|file| {
            file.ranges
                .as_ref()
                .map(|ranges| {
                    ranges
                        .iter()
                        .enumerate()
                        .map(|(index, range)| {
                            if range.begin == 0 || range.begin > range.end {
                                return Err(user_error(format!(
                                    "{input_context}{} range {}: Line numbers must satisfy 1 <= \
                                     begin <= end",
                                    file.path,
                                    index + 1
                                )));
                            }

                            Ok(LineSelection {
                                side: match range.side {
                                    Side::Original => SelectionSide::Original,
                                    Side::Modified => SelectionSide::Modified,
                                },
                                lines: range.begin - 1..range.end,
                            })
                        })
                        .collect::<Result<Vec<_>, CommandError>>()
                })
                .transpose()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut workspace = command.workspace_helper(ui).await?;
    let mut files = Vec::new();
    for (file, ranges) in operation.files.iter().zip(selections) {
        let path = workspace.parse_file_path(&file.path)?;
        if path.is_root()
            || path
                .as_internal_file_string()
                .split('/')
                .any(|component| matches!(component, ".kk" | ".jj" | ".git"))
        {
            return Err(user_error(format!(
                "{input_context}{}: Select one file inside the repository, excluding repository \
                 metadata",
                file.path
            )));
        }

        files.push(FileSelection { path, ranges });
    }

    let mut sources: Vec<Commit> = workspace
        .parse_revset(ui, &RevisionArg::from(operation.from))?
        .evaluate_to_commits().await?
        .try_collect()
        .await?;
    sources.reverse();
    let destination = workspace
        .resolve_single_rev(ui, &RevisionArg::from(operation.into))
        .await?;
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

    let plan =
        RangeSquashPlan::prepare_many(workspace.repo().as_ref(), &sources, &destination, &files)
            .await
            .map_err(|error| user_error(format!("{input_context}{error}")))?;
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
