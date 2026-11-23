use std::rc::Rc;

use futures::future::LocalBoxFuture;
use jj_lib::object_id::ObjectId as _;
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
                        drop(reply.send(Ok(previews.lookup(command, &preview).await)));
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
                            Ok((helper, _maintenance_guards)) => {
                                history::native::render(&helper, query, pages, warnings)
                                    .await
                                    .map(String::into_bytes)
                            }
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
                        .and_then(|helper| description(&helper, &ui, &revision));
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

fn workspace(
    command: &CommandHelper,
    ui: &Ui,
    cached: &mut Option<Rc<WorkspaceCommandHelper>>,
    pinned: Option<&str>,
) -> Result<Rc<WorkspaceCommandHelper>, CommandError> {
    command.lock_repository_impl(command.workspace_loader()?.repo_path(), pinned.is_some())?;
    let resolve = |workspace: &jj_lib::workspace::Workspace| {
        if let Some(id) = pinned {
            Ok(jj_lib::op_walk::resolve_op_for_load(workspace.repo_loader(), id).block_on()?)
        } else {
            command.resolve_operation(ui, workspace.repo_loader(), workspace.workspace_name())
        }
    };
    if let Some(helper) = cached.as_ref()
        && resolve(helper.workspace())?.id() == helper.repo().operation().id()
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
    let helper = Rc::new(command.prepare_loaded_workspace(ui, workspace, repo, env, false).block_on()?);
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
