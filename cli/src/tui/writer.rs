use std::sync::Arc;

use jj_lib::object_id::ObjectId as _;
use pollster::FutureExt as _;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use super::command::CancellationToken;
use super::repository::finish;
use crate::cli_util::CommandHelper;
use crate::cli_util::SnapshotCancellation;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::WorkspaceCommandSeed;
use crate::command_error::CommandError;
use crate::ui::OutputBuffer;
use crate::ui::Ui;

type Response = Result<String, String>;

pub(super) enum Request {
    Snapshot(
        Arc<SnapshotCancellation>,
        tokio::runtime::Handle,
        oneshot::Sender<Response>,
    ),
    Describe(
        super::command::Request,
        String,
        String,
        oneshot::Sender<Response>,
    ),
}

#[derive(Clone)]
pub(super) struct Client(mpsc::UnboundedSender<Request>);

pub(super) fn channel() -> (Client, mpsc::UnboundedReceiver<Request>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (Client(sender), receiver)
}

impl Client {
    async fn request(&self, f: impl FnOnce(oneshot::Sender<Response>) -> Request) -> Response {
        let (sender, receiver) = oneshot::channel();
        self.0
            .send(f(sender))
            .map_err(|_| "Repository writer closed")?;
        receiver.await.map_err(|_| "Repository writer closed")?
    }

    pub async fn snapshot(&self, token: CancellationToken) -> Response {
        // A parallel directory scan polls this flag at file granularity. Only
        // the async coordinator needs to subscribe to generation changes.
        let cancelled = Arc::new(SnapshotCancellation::default());
        if token.is_cancelled() {
            cancelled.cancel();
        }
        let request = self.request(|reply| {
            Request::Snapshot(cancelled.clone(), tokio::runtime::Handle::current(), reply)
        });
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => result,
            () = token.cancelled() => {
                cancelled.cancel();
                request.await
            }
        }
    }

    pub async fn describe(
        &self,
        request: super::command::Request,
        revision: String,
        original: String,
    ) -> Response {
        self.request(|reply| Request::Describe(request, revision, original, reply))
            .await
    }
}

pub(super) fn serve(seed: WorkspaceCommandSeed, mut requests: mpsc::UnboundedReceiver<Request>) {
    let mut snapshot_command = None;
    let mut cached = None;
    while let Some(request) = requests.blocking_recv() {
        let (reply, result) = match request {
            Request::Snapshot(cancelled, runtime, reply) => {
                if reply.is_closed() {
                    continue;
                }
                let result = (|| {
                    if snapshot_command.is_none() {
                        snapshot_command = Some(
                            seed.command("util snapshot", &["util".into(), "snapshot".into()])?,
                        );
                    }
                    let command = snapshot_command.as_ref().unwrap();
                    command.set_snapshot_cancel(Some(cancelled));
                    let result = finish(command, runtime.block_on(snapshot(command, &mut cached)));
                    command.set_snapshot_cancel(None);
                    if result.is_err() {
                        cached = None;
                    }
                    result
                })();
                (reply, result)
            }
            Request::Describe(request, revision, original, reply) => {
                let result = (|| {
                    let args = std::iter::once(request.command)
                        .chain(
                            request
                                .arguments
                                .into_iter()
                                .map(|s| s.to_string_lossy().into_owned()),
                        )
                        .collect::<Vec<_>>();
                    let command = seed.command("describe", &args)?;
                    let feedback = OutputBuffer::default();
                    let mut ui = Ui::for_tui_write(
                        command.settings().config(),
                        command.global_args().early_args.color,
                        feedback.clone(),
                    )?;
                    let draft = String::from_utf8(request.input.unwrap_or_default())
                        .expect("inline editor supplies UTF-8");
                    let result = async {
                        let mut helper = command.workspace_helper(&ui).await?;
                        crate::commands::describe::save_inline(
                            &mut ui,
                            &mut helper,
                            &revision,
                            &original,
                            draft,
                        )
                        .await
                    }
                    .block_on();
                    let result = finish(&command, result);
                    if let Err(error) = result {
                        crate::command_error::handle_command_result(&mut ui, Err(error));
                        return Err(crate::command_error::user_error(
                            String::from_utf8_lossy(&feedback.take()).trim().to_owned(),
                        ));
                    }
                    Ok(String::from_utf8_lossy(&feedback.take()).into_owned())
                })();
                (reply, result)
            }
        };
        drop(reply.send(result.map_err(|err: CommandError| err.into_anyhow().to_string())));
    }
}

async fn snapshot(
    command: &CommandHelper,
    cached: &mut Option<WorkspaceCommandHelper>,
) -> Result<String, CommandError> {
    let ui = Ui::null();
    command.lock_repository(command.workspace_loader()?.repo_path())?;
    let (helper, _, _) = if let Some(helper) = cached.take()
        && command
            .resolve_operation(
                &ui,
                helper.workspace().repo_loader(),
                helper.workspace_name(),
            )?
            .id()
            == helper.repo().operation().id()
    {
        command.snapshot_loaded_workspace(&ui, helper).await?
    } else {
        command.workspace_helper_for_snapshot(&ui).await?
    };
    let operation = if command.global_args().no_integrate_operation {
        command
            .resolve_operation(
                &ui,
                helper.workspace().repo_loader(),
                helper.workspace_name(),
            )?
            .id()
            .hex()
    } else {
        helper.repo().operation().id().hex()
    };
    *cached = Some(helper);
    Ok(operation)
}
