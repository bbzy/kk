use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

use jj_lib::repo::ReadonlyRepo;
use jj_lib::settings::UserSettings;

use super::command::CancellationToken;
use super::repository::RepositorySnapshot;
use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::commands::diff;
use crate::commands::evolog;
use crate::commands::operation;
use crate::commands::show;
use crate::ui::Ui;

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

// Command settings and the repository are fixed for this worker's lifetime.
struct RenderedPreview {
    repo: Weak<ReadonlyRepo>,
    preview: Preview,
    rendered_at: Instant,
    bytes: Vec<u8>,
}

#[derive(Default)]
pub(super) struct PreviewCache {
    rendered: VecDeque<RenderedPreview>,
    commands: HashMap<&'static str, (UserSettings, Option<RepositorySnapshot>)>,
}

impl PreviewCache {
    const MAX_BYTES: usize = 2 * 1024 * 1024;
    const MAX_ENTRIES: usize = 16;
    // Bound staleness of relative dates in user templates.
    const MAX_AGE: Duration = Duration::from_secs(60);

    pub fn lookup(&self, command: &CommandHelper, preview: &Preview) -> Option<Vec<u8>> {
        let entry = self.rendered.iter().rev().find(|entry| {
            entry.preview == *preview && entry.rendered_at.elapsed() < Self::MAX_AGE
        })?;
        let (_, helper) = self.commands.get(preview.command())?;
        let snapshot = helper.as_ref()?;
        if !entry
            .repo
            .ptr_eq(&Arc::downgrade(snapshot.workspace.repo()))
        {
            return None;
        }
        let current = command
            .lock_repository_impl(command.workspace_loader().ok()?.repo_path(), true)
            .and_then(|()| snapshot.is_current(command));
        let current = super::repository::finish(command, current).ok()?;
        current.then(|| entry.bytes.clone())
    }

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
            let workspace = &cache.as_ref().unwrap().workspace;
            preview.clone().render(&mut ui, workspace).await?;
            let bytes = output.take();
            if !command.is_working_copy_writable()
                && !token.is_cancelled()
                && bytes.len() <= Self::MAX_BYTES
                && settings
                    .get_string("ui.diff-formatter")
                    .is_ok_and(|s| s.starts_with(':'))
            {
                while self.rendered.len() >= Self::MAX_ENTRIES
                    || self
                        .rendered
                        .iter()
                        .map(|entry| entry.bytes.len())
                        .sum::<usize>()
                        + bytes.len()
                        > Self::MAX_BYTES
                {
                    self.rendered.pop_front();
                }
                self.rendered.push_back(RenderedPreview {
                    repo: Arc::downgrade(workspace.repo()),
                    preview,
                    rendered_at: Instant::now(),
                    bytes: bytes.clone(),
                });
            }
            return Ok(Some(bytes));
        }
        Ok(Some(output.take()))
    }
}

async fn preview_workspace(
    command: &CommandHelper,
    ui: &Ui,
    settings: &jj_lib::settings::UserSettings,
    cache: &mut Option<RepositorySnapshot>,
) -> Result<(), CommandError> {
    let loader = command.workspace_loader()?;
    command.lock_repository(loader.repo_path())?;
    let helper = match cache.take() {
        Some(snapshot) if snapshot.is_current(command)? => snapshot.workspace,
        _ => {
            let workspace = command.load_workspace_at(loader.workspace_root(), settings)?;
            let operation = command.resolve_operation(
                ui,
                workspace.repo_loader(),
                workspace.workspace_name(),
            )?;
            let repo = workspace.load_at(&operation).await?;
            let env = command.workspace_environment(ui, &workspace)?;
            command
                .prepare_loaded_workspace(ui, workspace, repo, env, false)
                .await?
        }
    };
    let (helper, _, _) = command.snapshot_loaded_workspace(ui, helper).await?;
    *cache = Some(RepositorySnapshot::capture(helper)?);
    Ok(())
}
