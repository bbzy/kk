use std::rc::Rc;

use futures::future::LocalBoxFuture;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use pollster::FutureExt as _;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use super::command::CancellationToken;
use super::history;
use super::preview::Preview;
use super::preview::PreviewCache;
use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

pub(super) enum Query {
    Operation,
    Description(String),
    History(history::Query, history::native::Pages),
}

type Response = Result<Vec<u8>, String>;

pub(super) enum Request {
    CachedPreview(Preview, oneshot::Sender<Result<Option<Vec<u8>>, String>>),
    Read(Query, oneshot::Sender<Response>),
    Preview(
        Preview,
        CancellationToken,
        oneshot::Sender<Result<Option<Vec<u8>>, String>>,
    ),
}

#[derive(Clone)]
pub(super) struct Client(mpsc::UnboundedSender<Request>);

pub(super) fn channel() -> (Client, mpsc::UnboundedReceiver<Request>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (Client(sender), receiver)
}

impl Client {
    pub async fn read(&self, query: Query) -> Response {
        self.request(|reply| Request::Read(query, reply)).await
    }

    pub async fn cached_preview(&self, preview: Preview) -> Result<Option<Vec<u8>>, String> {
        self.request(|reply| Request::CachedPreview(preview, reply))
            .await
    }

    pub async fn preview(
        &self,
        preview: Preview,
        token: CancellationToken,
    ) -> Result<Option<Vec<u8>>, String> {
        self.request(|reply| Request::Preview(preview, token, reply))
            .await
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, String>>) -> Request,
    ) -> Result<T, String> {
        let (reply, receiver) = oneshot::channel();
        self.0
            .send(build(reply))
            .map_err(|_| "Repository session closed")?;
        receiver.await.map_err(|_| "Repository session closed")?
    }
}

pub(super) fn serve(command: &CommandHelper, mut requests: mpsc::UnboundedReceiver<Request>) {
    async {
        let mut cached = None;
        let mut previews = PreviewCache::default();
        let mut history: Option<LocalBoxFuture<'_, ()>> = None;
        loop {
            let request = tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => request,
                    None => break,
                },
                () = async { history.as_mut().unwrap().await }, if history.is_some() => {
                    history = None;
                    continue;
                }
            };
            let (query, reply) = match request {
                Request::CachedPreview(preview, reply) => {
                    if !reply.is_closed() {
                        drop(reply.send(Ok(previews.lookup(command, &preview))));
                    }
                    continue;
                }
                Request::Read(query, reply) => (query, reply),
                Request::Preview(preview, token, reply) => {
                    if !reply.is_closed() && !token.is_cancelled() {
                        let result = previews.render(command, preview, token).await;
                        drop(reply.send(result.map_err(|err| err.into_anyhow().to_string())));
                    }
                    continue;
                }
            };
            if reply.is_closed() {
                continue;
            }
            let ui = Ui::null();
            match query {
                Query::History(query, pages) => {
                    // Jobs may enter the channel in a different order from their
                    // UI effects. A superseded one must not replace a newer stream.
                    if pages.control.is_closed() {
                        continue;
                    }
                    let warnings = crate::ui::OutputBuffer::default();
                    let prepared = Ui::for_tui(
                        command.settings().config(),
                        Default::default(),
                        warnings.clone(),
                    )
                    .and_then(|ui| {
                        workspace(command, &ui, &mut cached, query.operation.as_deref())
                    });
                    let prepared = prepared
                        .and_then(|helper| Ok((helper, command.retain_repository_locks()?)));
                    let prepared = finish(command, prepared);
                    history = Some(Box::pin(async move {
                        let result = match prepared {
                            Ok((snapshot, guards)) => history::native::render(
                                command, &snapshot, guards, query, pages, warnings,
                            )
                            .await
                            .map(String::into_bytes),
                            Err(error) => Err(error),
                        };
                        respond(reply, result);
                    }));
                }
                Query::Operation => {
                    let result = command.load_workspace().and_then(|workspace| {
                        let op = command.resolve_operation(
                            &ui,
                            workspace.repo_loader(),
                            workspace.workspace_name(),
                        )?;
                        Ok(op.id().hex().into_bytes())
                    });
                    respond(reply, finish(command, result));
                }
                Query::Description(revision) => {
                    let result = workspace(command, &ui, &mut cached, None)
                        .and_then(|helper| description(&helper.workspace, &ui, &revision));
                    respond(reply, finish(command, result));
                }
            }
        }
    }
    .block_on()
}

pub(super) fn finish<T>(
    command: &CommandHelper,
    result: Result<T, CommandError>,
) -> Result<T, CommandError> {
    let finished = command.finish_session_request(result.is_ok());
    result.and_then(|value| finished.map(|()| value))
}

fn respond(reply: oneshot::Sender<Response>, result: Result<Vec<u8>, CommandError>) {
    drop(reply.send(result.map_err(|err| err.into_anyhow().to_string())));
}

/// Shared validation for cached previews and suspended history traversals.
/// A maintenance operation can replace the index or history without moving @.
pub(super) struct RepositorySnapshot {
    pub workspace: WorkspaceCommandHelper,
    index_link: Option<Vec<u8>>,
}

impl RepositorySnapshot {
    pub fn capture(workspace: WorkspaceCommandHelper) -> Result<Self, CommandError> {
        // Record the original history context while protected by maintenance.
        let _ = workspace.repo().store().empty_cache();
        Ok(Self {
            index_link: Self::index_link(&workspace)?,
            workspace,
        })
    }

    fn index_link(helper: &WorkspaceCommandHelper) -> std::io::Result<Option<Vec<u8>>> {
        let repo = helper.repo();
        if let Some(index) = repo.index_store().downcast_ref::<DefaultIndexStore>() {
            return index.operation_link(repo.op_id());
        }

        Ok(None)
    }

    fn is_reusable(&self) -> Result<bool, CommandError> {
        let repo = self.workspace.repo();
        if let Some(owner) = repo.loader().owner_metadata()
            && owner.pending_preparation().map_err(user_error)?.is_some()
        {
            return Ok(false);
        }

        let store = repo.store();
        Ok(self.index_link == Self::index_link(&self.workspace)?
            && store
                .empty_cache()
                .is_none_or(|cache| cache.history_is_current(store)))
    }

    pub fn is_current(&self, command: &CommandHelper) -> Result<bool, CommandError> {
        let repo = self.workspace.repo();
        let current = if command.is_at_head_operation() {
            let heads = repo.op_heads_store().get_op_heads().block_on()?;
            heads.as_slice() == std::slice::from_ref(repo.op_id())
        } else {
            command
                .resolve_operation(&Ui::null(), repo.loader(), self.workspace.workspace_name())?
                .id()
                == repo.op_id()
        };
        Ok(current && self.is_reusable()?)
    }

    /// Re-enter through the normal journal checks and refresh the owner read view.
    /// Never leave the session's own locks live across a yield to the request loop.
    pub fn resume(
        &self,
        command: &CommandHelper,
    ) -> Result<Option<Vec<std::fs::File>>, CommandError> {
        let result = (|| {
            command.lock_repository_impl(self.workspace.repo_path(), true)?;
            let repo = self.workspace.repo();
            if !self.is_current(command)? {
                return Ok(None);
            }

            repo.loader().load_operation(repo.op_id()).block_on()?;
            Ok(Some(command.retain_repository_locks()?))
        })();

        finish(command, result)
    }
}

fn workspace(
    command: &CommandHelper,
    ui: &Ui,
    cached: &mut Option<Rc<RepositorySnapshot>>,
    pinned: Option<&str>,
) -> Result<Rc<RepositorySnapshot>, CommandError> {
    command.lock_repository_impl(command.workspace_loader()?.repo_path(), pinned.is_some())?;
    let resolve = |workspace: &jj_lib::workspace::Workspace| {
        if let Some(id) = pinned {
            Ok(jj_lib::op_walk::resolve_op_for_load(workspace.repo_loader(), id).block_on()?)
        } else {
            command.resolve_operation(ui, workspace.repo_loader(), workspace.workspace_name())
        }
    };
    if let Some(helper) = cached.as_ref()
        && helper.is_reusable()?
        && resolve(helper.workspace.workspace())?.id() == helper.workspace.repo().op_id()
    {
        return Ok(helper.clone());
    }
    let workspace = if pinned.is_some() {
        command.load_workspace_readonly()?
    } else {
        command.load_workspace()?
    };
    let operation = resolve(&workspace)?;
    let repo = if pinned.is_some() {
        workspace
            .repo_loader()
            .load_at_readonly(&operation)
            .block_on()?
    } else {
        workspace.load_at(&operation).block_on()?
    };
    let env = command.workspace_environment(ui, &workspace)?;
    let workspace = command
        .prepare_loaded_workspace(ui, workspace, repo, env, false)
        .block_on()?;
    let helper = Rc::new(RepositorySnapshot::capture(workspace)?);
    *cached = Some(helper.clone());
    Ok(helper)
}

fn description(
    helper: &WorkspaceCommandHelper,
    ui: &Ui,
    revision: &str,
) -> Result<Vec<u8>, CommandError> {
    let commit = helper
        .resolve_single_rev(ui, &RevisionArg::from(revision.to_owned()))
        .block_on()?;
    Ok(commit.description().as_bytes().to_vec())
}
