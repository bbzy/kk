use std::collections::BTreeMap;

use super::command::CancellationToken;
use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::commands::{diff, evolog, operation, show};
use crate::ui::Ui;
use jj_lib::settings::UserSettings;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Preview {
    Revision(String),
    File(String, String),
    Evolution(String),
    Operation(String),
}

impl Preview {
    pub fn from_template(arguments: &[String], values: &BTreeMap<&str, String>) -> Option<Self> {
        let args: Vec<_> = arguments.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["show", "--color", "always", "-r", "$change_id"] => {
                Some(Self::Revision(values.get("$change_id")?.clone()))
            }
            ["diff", "--color", "always", "-r", "$change_id", "$file"] => Some(Self::File(
                values.get("$change_id")?.clone(),
                super::backend::file_pattern(values.get("$file")?),
            )),
            [
                "evolog",
                "--color",
                "always",
                "-r",
                "$commit_id",
                "-p",
                "-n",
                "1",
            ] => Some(Self::Evolution(values.get("$commit_id")?.clone())),
            ["op", "show", "$operation_id", "--color", "always"] => {
                Some(Self::Operation(values.get("$operation_id")?.clone()))
            }
            _ => None,
        }
    }

    pub fn command(&self) -> &'static str {
        match self {
            Self::Revision(_) => "show",
            Self::File(..) => "diff",
            Self::Evolution(_) => "evolog",
            Self::Operation(_) => "operation show",
        }
    }

    pub async fn render(
        self,
        ui: &mut Ui,
        workspace: &WorkspaceCommandHelper,
    ) -> Result<(), CommandError> {
        match self {
            Self::Revision(id) => show::render(ui, workspace, &show::ShowArgs::preview(id)).await,
            Self::File(id, path) => {
                diff::render(ui, workspace, &diff::DiffArgs::preview(id, path)).await
            }
            Self::Evolution(id) => {
                evolog::render(ui, workspace, &evolog::EvologArgs::preview(id)).await
            }
            Self::Operation(id) => {
                operation::show::render(
                    ui,
                    workspace,
                    &operation::show::OperationShowArgs::preview(id),
                )
                .await
            }
        }
    }
}

#[derive(Default)]
pub(super) struct PreviewCache {
    commands: HashMap<&'static str, (UserSettings, Option<WorkspaceCommandHelper>)>,
}

impl PreviewCache {
    /// None delegates a configured external formatter to the cancellable process runner.
    pub async fn render(
        &mut self,
        command: &CommandHelper,
        preview: Preview,
        token: CancellationToken,
    ) -> Result<Option<Vec<u8>>, CommandError> {
        let name = preview.command();
        let (settings, cache) = match self.commands.entry(name) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert((command.tui_command_settings(name)?, None)),
        };
        if !matches!(preview, Preview::Operation(_))
            && !settings
                .get_string("ui.diff-formatter")
                .is_ok_and(|s| s.starts_with(':'))
        {
            return Ok(None);
        }
        let output = crate::ui::OutputBuffer::cancellable({
            let token = token.clone();
            move || token.is_cancelled()
        });
        let mut ui = Ui::for_tui(settings.config(), output.clone(), Default::default())?;
        let prepared = preview_workspace(command, &ui, settings, cache).await;
        let _guards = super::repository::finish(
            command,
            prepared.and_then(|()| Ok(command.retain_repository_locks()?)),
        )?;
        if !token.is_cancelled() {
            preview.render(&mut ui, cache.as_ref().unwrap()).await?;
        }
        Ok(Some(output.take()))
    }
}

async fn preview_workspace(
    command: &CommandHelper,
    ui: &Ui,
    settings: &jj_lib::settings::UserSettings,
    cache: &mut Option<WorkspaceCommandHelper>,
) -> Result<(), CommandError> {
    let loader = command.workspace_loader()?;
    command.lock_repository(loader.repo_path())?;
    let helper = match cache.take() {
        Some(helper)
            if command
                .resolve_operation(
                    ui,
                    helper.workspace().repo_loader(),
                    helper.workspace_name(),
                )?
                .id()
                == helper.repo().operation().id() =>
        {
            helper
        }
        _ => {
            let workspace = command.load_workspace_at(loader.workspace_root(), settings)?;
            let operation = command.resolve_operation(
                ui,
                workspace.repo_loader(),
                workspace.workspace_name(),
            )?;
            let repo = workspace.load_at(&operation).await?;
            let env = command.workspace_environment(ui, &workspace)?;
            command.prepare_loaded_workspace(ui, workspace, repo, env, false).await?
        }
    };
    let (helper, _, _) = command.snapshot_loaded_workspace(ui, helper).await?;
    *cache = Some(helper);
    Ok(())
}
