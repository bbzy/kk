// Copyright 2020 The Jujutsu Authors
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

use std::io::BufWriter;
use std::io::Write as _;

use clap_complete::ArgValueCandidates;
use clap_complete::ArgValueCompleter;
use futures::StreamExt as _;
use jj_lib::config::ConfigNamePathBuf;
use jj_lib::eol::EolInspector;
use jj_lib::eol::EolSettings;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::print_unmatched_explicit_paths;
use crate::command_error::CommandError;
use crate::command_error::user_error_with_message;
use crate::commit_templater::TreeEntry;
use crate::complete;
use crate::config::resolved_config_values;
use crate::formatter::Formatter;
use crate::templater::TemplateRenderer;
use crate::ui::Ui;

/// List files in a revision
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct FileListArgs {
    /// The revision to list files in
    #[arg(long, short, default_value = "@", value_name = "REVSET")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    revision: RevisionArg,

    /// Render each file entry using the given template
    ///
    /// All 0-argument methods of the [`TreeEntry` type][TreeEntry] are
    /// available as keywords in the template expression. See
    /// [`kk help -k templates`][templates] for more information.
    ///
    /// The default template can be set by the `templates.file_list`
    /// setting.
    ///
    /// [TreeEntry]: https://docs.jj-vcs.dev/latest/templates/#treeentry-type
    ///
    /// [templates]: https://docs.jj-vcs.dev/latest/templates/
    #[arg(long, short = 'T')]
    #[arg(add = ArgValueCandidates::new(complete::template_aliases))]
    template: Option<String>,

    /// Show recorded and working-copy line endings, conversion policies, and
    /// rule sources without snapshotting or modifying the repository.
    #[arg(long, conflicts_with = "template")]
    eol: bool,

    /// Only list files matching these prefixes (instead of all files)
    #[arg(value_name = "FILESETS", value_hint = clap::ValueHint::AnyPath)]
    #[arg(add = ArgValueCompleter::new(complete::all_revision_files))]
    paths: Vec<String>,
}

#[instrument(skip_all)]
pub(crate) async fn cmd_file_list(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FileListArgs,
) -> Result<(), CommandError> {
    let workspace_command = if args.eol {
        command.workspace_helper_readonly(ui).await?
    } else {
        command.workspace_helper(ui).await?
    };
    let commit = workspace_command
        .resolve_single_rev(ui, &args.revision)
        .await?;
    let tree = commit.tree();
    let fileset_expression = workspace_command.parse_file_patterns(ui, &args.paths)?;
    let matcher = fileset_expression.to_matcher();
    if args.eol {
        let inspector = EolInspector::load(
            workspace_command.workspace_root(),
            &tree,
            workspace_command.working_copy().tree()?,
            EolSettings::from_settings(workspace_command.settings())?,
        )
        .await
        .map_err(|err| user_error_with_message("Failed to load EOL rules", err))?;
        ui.request_pager();
        write_list(ui, async |formatter| {
            for key in ["eol-conversion", "checkout-eol"] {
                let name = ConfigNamePathBuf::from_iter(["working-copy", key]);
                for value in resolved_config_values(workspace_command.settings().config(), &name)
                    .into_iter()
                    .filter(|value| !value.is_overridden)
                {
                    let source = value.path.as_ref().map_or_else(
                        || value.source.to_string(),
                        |path| path.display().to_string(),
                    );
                    writeln!(
                        formatter,
                        "config {}={} source={source}",
                        value.name,
                        value.value.decorated("", "")
                    )?;
                }
            }
            let mut batches = tree.entries_matching(matcher.as_ref()).ready_chunks(64);
            while let Some(batch) = batches.next().await {
                let mut paths = Vec::with_capacity(batch.len());
                let mut entries = batch.into_iter().peekable();
                while let Some((path, _)) = entries.next_if(|(_, value)| value.is_ok()) {
                    paths.push(path);
                }
                let mut inspected = std::pin::pin!(inspector.inspect_paths(&paths));
                while let Some((path, result)) = inspected.next().await {
                    let inspection = result.map_err(|err| {
                        user_error_with_message(
                            format!(
                                "Failed to inspect EOL for {}",
                                workspace_command.format_file_path(path)
                            ),
                            err,
                        )
                    })?;
                    writeln!(
                        formatter,
                        "recorded/{} working/{} snapshot/{} checkout/{}\t{}",
                        inspection.recorded,
                        inspection.working,
                        inspection.snapshot,
                        inspection.checkout,
                        workspace_command.format_file_path(path)
                    )?;
                    if inspection.snapshot_sources == inspection.checkout_sources {
                        if !inspection.snapshot_sources.is_empty() {
                            writeln!(
                                formatter,
                                "  attributes: {}",
                                inspection.snapshot_sources.join("; ")
                            )?;
                        }
                    } else {
                        writeln!(
                            formatter,
                            "  snapshot attributes: {}",
                            inspection.snapshot_sources.join("; ")
                        )?;
                        writeln!(
                            formatter,
                            "  checkout attributes: {}",
                            inspection.checkout_sources.join("; ")
                        )?;
                    }
                }
                if let Some((_, value)) = entries.next() {
                    value?;
                }
            }
            Ok(())
        })
        .await?;
        print_unmatched_explicit_paths(ui, &workspace_command, &fileset_expression, [&tree])
            .await?;
        return Ok(());
    }
    let template: TemplateRenderer<TreeEntry> = {
        let language = workspace_command.commit_template_language();
        let text = match &args.template {
            Some(value) => value.to_owned(),
            None => workspace_command.settings().get("templates.file_list")?,
        };
        workspace_command
            .parse_template(ui, &language, &text)?
            .labeled(["file_list"])
    };

    ui.request_pager();
    write_list(ui, async |formatter| {
        let mut entries = tree.entries_matching(matcher.as_ref());
        while let Some((path, value)) = entries.next().await {
            let entry = TreeEntry {
                path,
                value: value?,
            };
            template.format(&entry, formatter)?;
        }
        Ok(())
    })
    .await?;
    print_unmatched_explicit_paths(ui, &workspace_command, &fileset_expression, [&tree]).await?;
    Ok(())
}

async fn write_list(
    ui: &Ui,
    render: impl AsyncFnOnce(&mut dyn Formatter) -> Result<(), CommandError>,
) -> Result<(), CommandError> {
    let stdout = ui.stdout();
    if stdout.is_regular_file() {
        let mut output = BufWriter::with_capacity(64 * 1024, stdout);
        let result = render(ui.new_formatter(&mut output).as_mut()).await;
        // Preserve preceding entries if reading a later tree fails.
        output.flush()?;
        result?;
    } else {
        render(ui.new_formatter(stdout).as_mut()).await?;
    }
    Ok(())
}
