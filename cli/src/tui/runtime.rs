use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use super::app::App;
use super::app::Effect;
use super::app::Read;
use super::app::Reply;
use super::backend;
use super::command::Cancellation;
use super::command::Request;
use super::command::Runner;
use super::config::ConfigPaths;
use super::config::Configuration;
use super::terminal::Screen;

enum Message {
    Config(Result<toml::Table, String>),
    HistoryBatch {
        ticket: super::history::Ticket,
        batch: super::history::stream::Batch,
        fill_page: bool,
    },
    HistoryReload(super::history::Ticket),
    HistoryDone {
        ticket: super::history::Ticket,
        result: Result<String, String>,
    },
    HistoryWarning {
        ticket: super::history::Ticket,
        text: String,
    },
    App(Reply),
    #[cfg(test)]
    Recorded(Result<Vec<u8>, String>),
    Command {
        message: Box<Message>,
        feedback: Result<String, String>,
    },
}

struct Completed {
    id: u64,
    message: Message,
}

async fn run_recorded(
    prepared: super::command::Prepared,
    reply: impl FnOnce(Result<Vec<u8>, String>) -> Message,
) -> Message {
    let (result, feedback) = match prepared.execute().await {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stderr).into_owned();
            let result = output.success();
            let feedback = result.as_ref().map(|_| text).map_err(Clone::clone);
            (result, feedback)
        }
        Err(error) => {
            let error = error.to_string();
            (Err(error.clone()), Err(error))
        }
    };
    Message::Command {
        message: Box::new(reply(result)),
        feedback,
    }
}

enum Mutation {
    Action(Effect),
}

pub struct Session {
    pub(super) writer: Option<super::writer::Client>,
    pub(super) repository: Option<super::repository::Client>,
    input: super::terminal::input::Reader,
    askpass: Option<(
        super::askpass::Server,
        mpsc::Receiver<super::askpass::Event>,
    )>,
    runtime: Arc<Runtime>,
    backend: Runner,
    sender: mpsc::Sender<Completed>,
    receiver: mpsc::Receiver<Completed>,
    jobs: BTreeMap<u64, JoinHandle<()>>,
    next_job: u64,
    snapshot_cancel: Cancellation,
    snapshots: std::collections::BTreeSet<u64>,
    history_cancel: Cancellation,
    history_control: Option<(super::history::Ticket, tokio::sync::mpsc::Sender<()>)>,
    preview_cancel: Cancellation,
    completion_cancel: Cancellation,
    mutation: Option<u64>,
    pending_mutations: std::collections::VecDeque<(u64, Mutation)>,
    pending_snapshot: Option<super::history::Ticket>,
    read_jobs: std::collections::BTreeSet<u64>,
    stale_reads: std::collections::BTreeSet<u64>,
    interaction_locked: bool,
    quitting: bool,
}

impl Session {
    pub fn initialize(
        executable: PathBuf,
        working_directory: PathBuf,
        workspace: PathBuf,
        global_args: Vec<OsString>,
        revset: Option<&str>,
    ) -> Result<(Self, App), String> {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?,
        );
        let mut runner = Runner {
            executable,
            workspace,
            global_args: backend_arguments(global_args, &working_directory),
            environment: Vec::new(),
            cancellation: Cancellation::default(),
            askpass: None,
        };
        let environment: HashMap<OsString, OsString> = std::env::vars_os().collect();
        let config = Configuration::load(
            ConfigPaths::from_environment(&environment),
            &runner.workspace,
        )?;
        let input = super::terminal::input::Reader::default();
        let mut app =
            App::initialize_with_dark_mode(runner.workspace.clone(), config, true, revset)?;
        app.working_directory = working_directory;
        let askpass = if app
            .config
            .get(&["askpass", "enabled"])
            .and_then(toml::Value::as_bool)
            != Some(false)
        {
            let executable = std::env::current_exe().map_err(|error| error.to_string())?;
            let (server, receiver) = super::askpass::Server::initialize(&runtime, executable)
                .map_err(|error| error.to_string())?;
            runner.askpass = Some(server.client());
            Some((server, receiver))
        } else {
            None
        };
        let (sender, receiver) = mpsc::channel();
        Ok((
            Self {
                repository: None,
                writer: None,
                input,
                askpass,
                runtime,
                backend: runner,
                sender,
                receiver,
                jobs: BTreeMap::new(),
                next_job: 0,
                snapshot_cancel: Cancellation::default(),
                snapshots: std::collections::BTreeSet::new(),
                history_cancel: Cancellation::default(),
                history_control: None,
                preview_cancel: Cancellation::default(),
                completion_cancel: Cancellation::default(),
                mutation: None,
                pending_mutations: std::collections::VecDeque::new(),
                pending_snapshot: None,
                read_jobs: Default::default(),
                stale_reads: Default::default(),
                interaction_locked: false,
                quitting: false,
            },
            app,
        ))
    }

    pub fn load_config(&mut self, config: jj_lib::config::StackedConfig) {
        self.spawn(async move {
            let document = config.get(jj_lib::config::ConfigNamePathBuf::root());
            Message::Config(document.map_err(|error| error.to_string()))
        });
    }

    pub fn run(&mut self, app: &mut App, screen: &mut Screen) -> Result<(), String> {
        let interval = app
            .config
            .get(&["ui", "auto_refresh_interval"])
            .and_then(toml::Value::as_integer)
            .unwrap_or(0)
            .max(0) as u64;
        let mut next_refresh = Instant::now();
        let mut dirty = true;
        let mut last_frame = Instant::now() - Duration::from_secs(1);
        let mut next_color_query = Instant::now();
        let mut screen_generation = 0;
        let mut preview_visible = app.preview_visible;
        while !self.quitting {
            if screen_generation != screen.resume_count {
                screen_generation = screen.resume_count;
                self.input.mode_supported = false;
                screen
                    .query_appearance(app.theme.background_blend > 0.0)
                    .map_err(|error| error.to_string())?;
                next_color_query = Instant::now() + Duration::from_secs(1);
            } else if !self.input.mode_supported && Instant::now() >= next_color_query {
                screen
                    .query_appearance(false)
                    .map_err(|error| error.to_string())?;
                next_color_query = Instant::now() + Duration::from_secs(1);
            }
            if let Some((_, receiver)) = &self.askpass {
                for event in receiver.try_iter() {
                    app.askpass(event);
                    dirty = true;
                }
            }
            dirty |= app.tick(Instant::now());
            let messages: Vec<_> = self.receiver.try_iter().collect();
            for completed in messages {
                self.complete(app, completed);
                dirty = true;
            }
            if !self.interaction_locked
                && !app.opening_details()
                && interval > 0
                && Instant::now() >= next_refresh
            {
                app.refresh(true);
                next_refresh = Instant::now() + Duration::from_secs(interval);
            }
            if preview_visible && !app.preview_visible {
                self.preview_cancel.cancel_current();
            }
            preview_visible = app.preview_visible;
            self.process_effects(app, screen)?;
            dirty |= self.drive_mutations(app, screen)?;
            self.process_effects(app, screen)?;
            let unlocked = self.finish_interaction(app);
            if unlocked {
                next_refresh = Instant::now() + Duration::from_secs(interval);
            }
            self.update_activity(app);
            if self.quitting {
                break;
            }
            if draw_before_input(app, unlocked, dirty, last_frame.elapsed(), |app| {
                screen.draw(app).map_err(|error| error.to_string())
            })? {
                last_frame = Instant::now();
                dirty = false;
            }
            let events = self
                .input
                .read(Duration::from_millis(8))
                .map_err(|error| error.to_string())?;
            for event in events {
                use super::terminal::input::Appearance;
                use super::terminal::input::Input;
                match event {
                    Input::Event(crossterm::event::Event::FocusGained) => {
                        if !self.interaction_locked && !app.opening_details() {
                            app.refresh(true);
                        }
                    }
                    Input::Event(event)
                        if self.interaction_locked
                            && !app.password_active()
                            && !matches!(event, crossterm::event::Event::Resize(..)) => {}
                    Input::Event(event) => app.event(event),
                    Input::Appearance(Appearance::Mode(supported)) => {
                        self.input.mode_supported = supported
                    }
                    Input::Appearance(appearance) => {
                        let previous = app.theme.terminal.clone();
                        app.terminal_appearance(appearance);
                        let current = &app.theme.terminal;
                        if previous.dark != current.dark
                            || (previous.background.is_some()
                                && previous.background != current.background
                                && app.theme.background_blend > 0.0)
                        {
                            screen
                                .query_appearance(app.theme.background_blend > 0.0)
                                .map_err(|error| error.to_string())?;
                        }
                    }
                }
                dirty = true;
                self.process_effects(app, screen)?;
            }
            if self.interaction_locked && !app.password_active() {
                self.input.discard_partial_event();
            }
        }
        self.close();
        app.histories.flush().map_err(|error| error.to_string())
    }

    fn spawn(
        &mut self,
        future: impl std::future::Future<Output = Message> + Send + 'static,
    ) -> u64 {
        self.next_job = self.next_job.wrapping_add(1);
        let id = self.next_job;
        self.spawn_reserved(id, future)
    }

    fn spawn_reserved(
        &mut self,
        id: u64,
        future: impl std::future::Future<Output = Message> + Send + 'static,
    ) -> u64 {
        let sender = self.sender.clone();
        self.jobs.insert(
            id,
            self.runtime.spawn(async move {
                let message = future.await;
                drop(sender.send(Completed { id, message }));
            }),
        );
        id
    }

    fn runner(&self, workspace: PathBuf, cancellation: Option<Cancellation>) -> Runner {
        let mut runner = self.backend.clone();
        runner.workspace = workspace;
        if let Some(cancellation) = cancellation {
            runner.cancellation = cancellation;
        }
        runner
    }

    fn process_effects(&mut self, app: &mut App, screen: &mut Screen) -> Result<Vec<u64>, String> {
        let mut jobs = Vec::new();
        let effects = app.drain_effects();
        for effect in effects {
            if self.quitting {
                break;
            }
            if let Some(id) = self.process_effect(app, screen, effect)? {
                jobs.push(id);
            }
        }
        Ok(jobs)
    }

    fn process_effect(
        &mut self,
        app: &mut App,
        screen: &mut Screen,
        effect: Effect,
    ) -> Result<Option<u64>, String> {
        self.process_reserved_effect(app, screen, effect, None)
    }

    fn invalidate_reads(&mut self, app: &mut App) {
        app.cancel_pending_absorb_targets();
        self.stale_reads.append(&mut self.read_jobs);
        self.history_cancel.cancel_current();
        self.history_control.take();
        self.preview_cancel.cancel_current();
        self.completion_cancel.cancel_current();
    }

    fn update_activity(&self, app: &mut App) {
        app.write_busy = self.interaction_locked;
        app.executing = self.mutation.is_some();
    }

    fn finish_interaction(&mut self, app: &mut App) -> bool {
        if !self.interaction_locked
            || self.mutation.is_some()
            || !self.pending_mutations.is_empty()
            || app.has_pending_effects()
            || app.revisions.loading
            || app.opening_details()
        {
            return false;
        }

        self.interaction_locked = false;
        self.update_activity(app);
        app.flash.publish_deferred();
        true
    }

    fn begin_write(&mut self, app: &mut App) {
        if !self.interaction_locked {
            app.refresh_failed = false;
        }
        self.invalidate_reads(app);
        self.interaction_locked = true;
        app.write_busy = true;
    }

    fn process_reserved_effect(
        &mut self,
        app: &mut App,
        screen: &mut Screen,
        effect: Effect,
        reserved: Option<u64>,
    ) -> Result<Option<u64>, String> {
        if matches!(
            &effect,
            Effect::Execute { .. }
                | Effect::Menu { .. }
                | Effect::Shell { .. }
                | Effect::PromptCommand(_)
        ) {
            self.begin_write(app);
        }

        match effect {
            Effect::HistoryMore(ticket) => {
                if let Some((current, control)) = &self.history_control {
                    if current == &ticket {
                        let _ = control.try_send(());
                    }
                }
                Ok(None)
            }
            Effect::Read {
                kind,
                request,
                workspace,
            } => {
                if let Some(client) = self
                    .repository
                    .clone()
                    .filter(|_| workspace == self.backend.workspace)
                {
                    if let (Read::History(ticket), Some(query)) = (&kind, request.history.clone()) {
                        self.history_cancel.cancel_current();
                        app.revisions.start_stream(ticket);
                        let (control, receiver) = tokio::sync::mpsc::channel(1);
                        self.history_control = Some((ticket.clone(), control));
                        let (output, mut batches) = tokio::sync::mpsc::channel(1);
                        let pages = super::history::native::Pages {
                            viewport: usize::from(app.history_height.max(1)),
                            size: app.log_batch_size().unwrap_or(usize::MAX),
                            control: receiver,
                            output,
                        };
                        let ticket = ticket.clone();
                        let sender = self.sender.clone();
                        self.next_job = self.next_job.wrapping_add(1);
                        let id = self.next_job;
                        self.spawn_reserved(id, async move {
                            let (result, reload) = tokio::join!(
                                client.read(super::repository::Query::History(query, pages)),
                                async {
                                    while let Some(event) = batches.recv().await {
                                        use super::history::native::Event;
                                        let ticket = ticket.clone();
                                        let message = match event {
                                            Event::Batch(batch, fill_page) => {
                                                Message::HistoryBatch {
                                                    ticket,
                                                    batch,
                                                    fill_page,
                                                }
                                            }
                                            Event::Reload => return true,
                                            Event::Warning(text) => {
                                                Message::HistoryWarning { ticket, text }
                                            }
                                        };
                                        drop(sender.send(Completed { id, message }));
                                    }
                                    false
                                }
                            );
                            if reload {
                                return Message::HistoryReload(ticket);
                            }

                            Message::HistoryDone {
                                ticket,
                                result: result
                                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
                            }
                        });
                        self.read_jobs.insert(id);
                        return Ok(Some(id));
                    }
                    let query = match &kind {
                        Read::StartupOperation => Some(super::repository::Query::Operation),
                        Read::Description(_, revision) => {
                            Some(super::repository::Query::Description(revision.clone()))
                        }
                        _ => None,
                    };
                    if let Some(query) = query {
                        let id = self.spawn(async move {
                            let result = client.read(query).await;
                            Message::App(Reply::Read {
                                kind,
                                workspace,
                                result,
                            })
                        });
                        self.read_jobs.insert(id);
                        return Ok(Some(id));
                    }
                }
                let cancellation = match kind {
                    Read::CommandCompletion { .. } => {
                        self.completion_cancel.cancel_current();
                        Some(self.completion_cancel.clone())
                    }
                    Read::History(_) => {
                        self.history_control.take();
                        self.history_cancel.cancel_current();
                        Some(self.history_cancel.clone())
                    }
                    Read::Preview(_) => {
                        self.preview_cancel.cancel_current();
                        Some(self.preview_cancel.clone())
                    }
                    _ => None,
                };
                let native_preview = self
                    .repository
                    .clone()
                    .filter(|_| workspace == self.backend.workspace)
                    .zip(request.preview.clone())
                    .filter(|_| matches!(kind, Read::Preview(_)));
                let native_preview = native_preview
                    .map(|(client, preview)| (client, preview, self.preview_cancel.token()));
                let runner = self.runner(workspace.clone(), cancellation);
                let prepared = if matches!(kind, Read::CommandCompletion { .. }) {
                    runner.prepare_completion(request)
                } else {
                    runner.prepare(request)
                };
                if matches!(kind, Read::Details { .. }) {
                    let result = self
                        .runtime
                        .block_on(prepared.execute())
                        .map_err(|error| error.to_string())
                        .and_then(|output| output.success());
                    app.reply(Reply::Read {
                        kind,
                        workspace,
                        result,
                    });
                    return Ok(None);
                }
                if let Read::History(ticket) = &kind {
                    if let Some(batch_size) = app.log_batch_size() {
                        let ticket = ticket.clone();
                        app.revisions.start_stream(&ticket);
                        let (control, receiver) = tokio::sync::mpsc::channel(1);
                        control.try_send(()).unwrap();
                        self.history_control = Some((ticket.clone(), control));
                        self.next_job = self.next_job.wrapping_add(1);
                        let id = self.next_job;
                        let sender = self.sender.clone();
                        let result = self.spawn_reserved(id, async move {
                            let result = super::history::stream::run(
                                prepared,
                                receiver,
                                batch_size,
                                |batch| {
                                    drop(sender.send(Completed {
                                        id,
                                        message: Message::HistoryBatch {
                                            fill_page: false,
                                            ticket: ticket.clone(),
                                            batch,
                                        },
                                    }));
                                },
                                |text| {
                                    drop(sender.send(Completed {
                                        id,
                                        message: Message::HistoryWarning {
                                            ticket: ticket.clone(),
                                            text,
                                        },
                                    }));
                                },
                            )
                            .await;
                            Message::HistoryDone { ticket, result }
                        });
                        self.read_jobs.insert(result);
                        return Ok(Some(result));
                    }
                }
                let delay = matches!(kind, Read::Preview(_) | Read::CommandCompletion { .. });
                let id = self.spawn(async move {
                    if delay && native_preview.is_none() {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    let external = async move {
                        prepared
                            .execute()
                            .await
                            .map_err(|error| error.to_string())
                            .and_then(|output| output.success())
                    };
                    let result = if let Some((client, preview, token)) = native_preview {
                        tokio::select! {
                            biased;
                            () = token.clone().cancelled() => Err("Preview cancelled".to_owned()),
                            result = async {
                                if let Some(bytes) = client.cached_preview(preview.clone()).await? {
                                    return Ok(Some(bytes));
                                }
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                client.preview(preview, token).await
                            } => match result {
                                Ok(Some(bytes)) => Ok(bytes),
                                Ok(None) => external.await,
                                Err(error) => Err(error),
                            },
                        }
                    } else {
                        external.await
                    };
                    Message::App(Reply::Read {
                        kind,
                        workspace,
                        result,
                    })
                });
                self.read_jobs.insert(id);
                Ok(Some(id))
            }
            Effect::Snapshot(ticket) => {
                if self.mutation.is_some() || !self.pending_mutations.is_empty() {
                    self.pending_snapshot = Some(ticket);
                    return Ok(None);
                }
                let runner =
                    self.runner(ticket.workspace.clone(), Some(self.snapshot_cancel.clone()));
                let snapshot = runner.prepare(backend::snapshot());
                // Capture both requests before scheduling so cancellation cannot
                // turn an old synchronization into a new-generation read.
                let client = self
                    .repository
                    .clone()
                    .filter(|_| ticket.workspace == self.backend.workspace);
                let operation = runner.prepare(backend::operation_id());
                let token = self.snapshot_cancel.token();
                let writer = self
                    .writer
                    .clone()
                    .filter(|_| ticket.workspace == self.backend.workspace);
                let readonly = runner
                    .global_args
                    .iter()
                    .any(|arg| arg == "--ignore-working-copy");
                let id = self.spawn(async move {
                    if let Some(writer) = writer {
                        let result = if readonly && let Some(client) = client.as_ref() {
                            client
                                .read(super::repository::Query::Operation)
                                .await
                                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                        } else {
                            writer.snapshot(token.clone()).await
                        };
                        let cancelled = result.is_err() && token.is_cancelled();
                        return Message::App(Reply::Snapshot {
                            ticket,
                            result,
                            cancelled,
                        });
                    }
                    let result = snapshot
                        .execute()
                        .await
                        .and_then(|output| output.success().map_err(io::Error::other));
                    let result = match result {
                        Ok(_) if client.is_some() => client
                            .unwrap()
                            .read(super::repository::Query::Operation)
                            .await
                            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                            .map_err(io::Error::other),
                        Ok(_) => operation
                            .execute()
                            .await
                            .and_then(|output| output.success().map_err(io::Error::other))
                            .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned()),
                        Err(error) => Err(error),
                    };
                    let cancelled = result
                        .as_ref()
                        .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted);
                    Message::App(Reply::Snapshot {
                        ticket,
                        result: result.map_err(|error| error.to_string()),
                        cancelled,
                    })
                });
                self.snapshots.insert(id);
                Ok(Some(id))
            }
            effect @ (Effect::Execute { .. }
            | Effect::Menu { .. }
            | Effect::Shell { .. }
            | Effect::PromptCommand(_))
                if self.mutation.is_some()
                    || !self.snapshots.is_empty()
                    || (reserved.is_none() && !self.pending_mutations.is_empty()) =>
            {
                self.snapshot_cancel.cancel_current();
                let id = reserved.unwrap_or_else(|| {
                    self.next_job = self.next_job.wrapping_add(1);
                    self.next_job
                });
                self.pending_mutations
                    .push_back((id, Mutation::Action(effect)));
                Ok(Some(id))
            }
            Effect::Menu {
                id: menu,
                request,
                workspace,
            } => {
                self.snapshot_cancel.cancel_current();
                let command = request.display();
                let prepared = self
                    .runner(workspace.clone(), None)
                    .prepare_feedback(request.clone());
                let id = reserved.unwrap_or_else(|| {
                    self.next_job = self.next_job.wrapping_add(1);
                    self.next_job
                });
                app.flash.running(id, command);
                self.spawn_reserved(
                    id,
                    run_recorded(prepared, move |result| {
                        Message::App(Reply::Menu {
                            id: menu,
                            workspace,
                            request,
                            result,
                        })
                    }),
                );
                self.mutation = Some(id);
                Ok(Some(id))
            }
            Effect::Execute {
                abandon_checked,
                applied,
                workspace,
                operation_generation,
                selection_generation,
            } => {
                self.snapshot_cancel.cancel_current();
                let runner = self.runner(workspace.clone(), None);
                if applied.interactive {
                    let result = external(screen, &runner, &applied.request).map(|()| Vec::new());
                    app.reply(Reply::Executed {
                        abandon_checked,
                        workspace,
                        applied,
                        operation_generation,
                        selection_generation,
                        result,
                    });
                    return Ok(None);
                }
                let native = self
                    .writer
                    .clone()
                    .filter(|_| workspace == self.backend.workspace)
                    .zip(applied.request.description_base.clone())
                    .map(|(writer, (revision, original))| {
                        (writer, applied.request.clone(), revision, original)
                    });
                let command = applied.request.display();
                let prepared = runner.prepare_feedback(applied.request.clone());
                let id = reserved.unwrap_or_else(|| {
                    self.next_job = self.next_job.wrapping_add(1);
                    self.next_job
                });
                app.flash.running(id, command);
                let id = self.spawn_reserved(id, async move {
                    let reply = move |result| {
                        Message::App(Reply::Executed {
                            abandon_checked,
                            workspace,
                            applied,
                            operation_generation,
                            selection_generation,
                            result,
                        })
                    };
                    if let Some((writer, request, revision, original)) = native {
                        let feedback = writer.describe(request, revision, original).await;
                        Message::Command {
                            message: Box::new(reply(
                                feedback.as_ref().map(|_| Vec::new()).map_err(Clone::clone),
                            )),
                            feedback,
                        }
                    } else {
                        run_recorded(prepared, reply).await
                    }
                });
                self.mutation = Some(id);
                Ok(Some(id))
            }

            Effect::Shell { command, workspace } => {
                self.snapshot_cancel.cancel_current();
                if let Err(error) = external_shell(screen, &workspace, &command) {
                    app.command_error(error);
                }
                app.refresh(false);
                Ok(None)
            }
            Effect::PromptCommand(command) => {
                self.snapshot_cancel.cancel_current();
                if let Some(request) = command
                    .request
                    .as_ref()
                    .filter(|request| request.command == "push")
                {
                    let prepared = self
                        .runner(command.workspace.clone(), None)
                        .prepare_feedback(request.clone());
                    let id = reserved.unwrap_or_else(|| {
                        self.next_job = self.next_job.wrapping_add(1);
                        self.next_job
                    });
                    app.flash.running(id, request.display());
                    self.spawn_reserved(
                        id,
                        run_recorded(prepared, move |result| {
                            Message::App(Reply::PromptCommand {
                                command,
                                result: result.map(|_| ()),
                            })
                        }),
                    );
                    self.mutation = Some(id);
                    return Ok(Some(id));
                }
                let result = if let Some(request) = &command.request {
                    let runner = self.runner(command.workspace.clone(), None);
                    let mut process = external_process(&runner, request);
                    command_result(screen.command(&mut process), "kk")
                } else {
                    let mut process = shell_process(&command.workspace, &command.line);
                    process.envs(&command.environment);
                    command_result(screen.command(&mut process), "shell")
                };
                app.reply(Reply::PromptCommand { command, result });
                Ok(None)
            }
            Effect::Paste => {
                match read_clipboard() {
                    Ok(value) => app.event(crossterm::event::Event::Paste(value)),
                    Err(error) => app.flash.error(error.to_string()),
                }
                Ok(None)
            }
            Effect::Copy(value) => {
                if let Err(error) = write_clipboard(&value) {
                    app.flash.error(error.to_string());
                }
                Ok(None)
            }
            Effect::CopyAnnotation {
                id,
                version,
                count,
                text,
            } => {
                let result = write_clipboard(&text).map_err(|error| error.to_string());
                app.reply(Reply::AnnotationCopied {
                    id,
                    version,
                    count,
                    result,
                });
                Ok(None)
            }
            Effect::Quit => {
                app.overlay = None;
                self.quitting = true;
                Ok(None)
            }
            Effect::Suspend => {
                screen
                    .suspend_process()
                    .map_err(|error| error.to_string())?;
                Ok(None)
            }
        }
    }

    fn complete(&mut self, app: &mut App, completed: Completed) {
        if self.stale_reads.contains(&completed.id) {
            if !matches!(
                &completed.message,
                Message::HistoryBatch { .. } | Message::HistoryWarning { .. }
            ) {
                self.stale_reads.remove(&completed.id);
                self.jobs.remove(&completed.id);
            }
            return;
        }

        let completed = match completed {
            Completed {
                message:
                    Message::HistoryBatch {
                        ticket,
                        batch,
                        fill_page,
                    },
                ..
            } => {
                app.history_batch(&ticket, batch);
                if fill_page && app.revisions.accepts(&ticket) {
                    app.more_history();
                }
                return;
            }
            Completed {
                message: Message::HistoryWarning { ticket, text },
                ..
            } => {
                if app.revisions.accepts(&ticket) {
                    app.flash.error(text);
                }
                return;
            }
            completed => completed,
        };
        let mutated = self.mutation == Some(completed.id);
        let previous_refresh = app.revisions.refresh_ticket();
        if mutated {
            self.invalidate_reads(app);
        }
        self.jobs.remove(&completed.id);
        self.read_jobs.remove(&completed.id);
        self.snapshots.remove(&completed.id);
        if self.mutation == Some(completed.id) {
            self.mutation = None;
        }
        let (message, reported) = match completed.message {
            Message::Command { message, feedback } => {
                if let Message::App(Reply::Executed {
                    workspace, applied, ..
                }) = message.as_ref()
                {
                    if !applied.display_diff {
                        app.record_affected_changes(
                            workspace,
                            feedback.as_ref().ok().map(String::as_str),
                        );
                    }
                }
                if self.interaction_locked {
                    app.flash.defer_finished(completed.id, feedback);
                } else {
                    app.flash.finished(completed.id, feedback);
                }

                (*message, true)
            }
            message => (message, false),
        };
        match message {
            Message::HistoryBatch { .. } | Message::HistoryWarning { .. } => {
                unreachable!("stream events are handled before job completion")
            }
            Message::HistoryReload(ticket) => {
                if app.revisions.accepts(&ticket) {
                    app.reload_history_page();
                }
            }
            Message::HistoryDone { ticket, result } => {
                if app.revisions.accepts(&ticket) {
                    match result {
                        Ok(warning) if !warning.is_empty() => app.flash.error(warning),
                        Err(error) => {
                            app.history_failed(&ticket, error.clone());
                            app.flash.error(error);
                        }
                        _ => {}
                    }
                }
            }
            Message::Command { .. } => unreachable!("command results are not nested"),
            Message::Config(Ok(document)) => app.apply_config(document),
            Message::Config(Err(error)) => app
                .flash
                .error(format!("Cannot read kk configuration: {error}")),
            Message::App(reply) => app.complete_reply(reply, !reported),
            #[cfg(test)]
            Message::Recorded(_) => {}
        }
        if mutated && app.revisions.accepts(&previous_refresh) {
            app.refresh(false);
        }
    }

    fn drive_mutations(&mut self, app: &mut App, screen: &mut Screen) -> Result<bool, String> {
        if !self.pending_mutations.is_empty() {
            self.snapshot_cancel.cancel_current();
        }
        if self.mutation.is_none() && self.snapshots.is_empty() {
            if let Some((id, Mutation::Action(effect))) = self.pending_mutations.pop_front() {
                self.process_reserved_effect(app, screen, effect, Some(id))?;
                return Ok(true);
            }
            if let Some(ticket) = self.pending_snapshot.take() {
                self.process_effect(app, screen, Effect::Snapshot(ticket))?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn close(&mut self) {
        self.history_control.take();
        self.askpass.take();
        self.backend.askpass = None;
        self.backend.cancellation.close();
        self.snapshot_cancel.close();
        self.history_cancel.close();
        self.preview_cancel.close();
        self.completion_cancel.close();
        let jobs = std::mem::take(&mut self.jobs);
        self.runtime.block_on(async {
            for (_, job) in jobs {
                drop(job.await);
            }
        });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

fn backend_arguments(arguments: Vec<OsString>, invocation: &std::path::Path) -> Vec<OsString> {
    let mut result = Vec::new();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let text = argument.to_string_lossy();
        match text.as_ref() {
            // root has already resolved the repository. Keep later workspace
            // switches effective instead of pinning every child to the first one.
            "-R" | "--repository" => {
                drop(arguments.next());
            }
            value if value.starts_with("-R") || value.starts_with("--repository=") => {}
            "--config-file" => {
                result.push(argument);
                if let Some(path) = arguments.next() {
                    result.push(invocation.join(path).into_os_string());
                }
            }
            value if value.starts_with("--config-file=") => {
                result.push("--config-file".into());
                result.push(invocation.join(&value[14..]).into_os_string());
            }
            // These values can themselves look like options. Preserve them as
            // values, including configuration entries with leading hyphens.
            "--config" | "--color" | "--at-operation" | "--at-op" => {
                result.push(argument);
                result.extend(arguments.next());
            }
            "--" => {}
            _ => result.push(argument),
        }
    }
    result
}

fn external(screen: &mut Screen, runner: &Runner, request: &Request) -> Result<(), String> {
    let mut command = external_process(runner, request);
    command_result(
        screen.external(&mut command, request.input.as_deref()),
        "kk",
    )
}

fn external_process(runner: &Runner, request: &Request) -> Command {
    let mut command = Command::new(&runner.executable);
    command
        .args(&runner.global_args)
        .args(&request.global_args)
        .arg(&request.command)
        .args(&request.arguments)
        .current_dir(&runner.workspace)
        .env("KKUI", "1")
        .envs(runner.environment.iter().map(|(key, value)| (key, value)));
    command
}

fn draw_before_input(
    app: &mut App,
    unlocked: bool,
    dirty: bool,
    frame_age: Duration,
    draw: impl FnOnce(&mut App) -> Result<(), String>,
) -> Result<bool, String> {
    if unlocked || (dirty && frame_age >= Duration::from_millis(8)) {
        draw(app)?;
        return Ok(true);
    }

    Ok(false)
}

fn command_result(
    result: io::Result<std::process::ExitStatus>,
    program: &str,
) -> Result<(), String> {
    let status = result.map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

fn external_shell(
    screen: &mut Screen,
    directory: &std::path::Path,
    line: &str,
) -> Result<(), String> {
    let mut command = shell_process(directory, line);
    command_result(screen.external(&mut command, None), "shell")
}

fn shell_process(directory: &std::path::Path, line: &str) -> Command {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd");
        command.args(["/C", line]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new(
            std::env::var_os("SHELL")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "sh".into()),
        );
        command.args(["-c", line]);
        command
    };
    command.current_dir(directory);
    command
}

fn clipboard_commands(write: bool) -> Vec<Command> {
    #[cfg(target_os = "macos")]
    let commands: &[(&str, &[&str])] = if write {
        &[("pbcopy", &[])]
    } else {
        &[("pbpaste", &[])]
    };
    #[cfg(windows)]
    let commands: &[(&str, &[&str])] = if write {
        &[("clip.exe", &[])]
    } else {
        &[(
            "powershell",
            &["-NoProfile", "-Command", "Get-Clipboard -Raw"],
        )]
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let commands: &[(&str, &[&str])] = if write {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        &[
            ("wl-paste", &["--no-newline"]),
            ("xclip", &["-selection", "clipboard", "-o"]),
            ("xsel", &["--clipboard", "--output"]),
        ]
    };
    commands
        .iter()
        .map(|(program, args)| {
            let mut command = Command::new(program);
            command.args(*args);
            command
        })
        .collect()
}

fn write_clipboard(value: &str) -> io::Result<()> {
    for mut command in clipboard_commands(true) {
        match command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let result = child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("missing clipboard stdin"))?
                    .write_all(value.as_bytes());
                let status = child.wait()?;
                if status.success() {
                    return result;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("No clipboard provider is available"))
}

fn read_clipboard() -> io::Result<String> {
    for mut command in clipboard_commands(false) {
        match command.stdin(Stdio::null()).stderr(Stdio::null()).output() {
            Ok(output) if output.status.success() => {
                return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("No clipboard provider is available"))
}

#[cfg(test)]
mod tests {
    mod interaction;

    use super::*;

    fn session() -> (Session, App) {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
        );
        let backend = Runner {
            executable: "unused".into(),
            workspace: "/repository".into(),
            global_args: Vec::new(),
            environment: Vec::new(),
            cancellation: Cancellation::default(),
            askpass: None,
        };
        let config = Configuration::embedded(ConfigPaths {
            directory: None,
            overrides_repository: false,
            history: "unused-history".into(),
        })
        .unwrap();
        let mut app = App::initialize(backend.workspace.clone(), config).unwrap();
        app.reply(Reply::Read {
            kind: Read::StartupOperation,
            workspace: app.revisions.workspace.clone(),
            result: Ok(b"initial-operation".to_vec()),
        });
        let (sender, receiver) = mpsc::channel();
        (
            Session {
                repository: None,
                writer: None,
                input: Default::default(),
                askpass: None,
                runtime,
                backend,
                sender,
                receiver,
                jobs: BTreeMap::new(),
                next_job: 0,
                snapshot_cancel: Default::default(),
                snapshots: Default::default(),
                history_cancel: Default::default(),
                history_control: None,
                preview_cancel: Default::default(),
                completion_cancel: Default::default(),
                mutation: None,
                pending_mutations: Default::default(),
                pending_snapshot: None,
                read_jobs: Default::default(),
                stale_reads: Default::default(),
                interaction_locked: false,
                quitting: false,
            },
            app,
        )
    }

    #[test]
    fn background_snapshot_completion_does_not_cancel_reads_or_lock_input() {
        for result in [Ok("new-operation".into()), Err("snapshot failed".into())] {
            let (mut session, mut app) = session();
            let ticket = app
                .drain_effects()
                .into_iter()
                .find_map(|effect| match effect {
                    Effect::Snapshot(ticket) => Some(ticket),
                    _ => None,
                })
                .unwrap();
            app.apply_config(toml::from_str("[templates]\nlog = 'builtin_log_compact'\n").unwrap());
            app.drain_effects();
            session.snapshots.insert(1);
            session.read_jobs.insert(2);
            let succeeded = result.is_ok();
            session.complete(
                &mut app,
                Completed {
                    id: 1,
                    message: Message::App(Reply::Snapshot {
                        ticket,
                        result,
                        cancelled: false,
                    }),
                },
            );
            assert!(session.snapshots.is_empty());
            assert!(session.read_jobs.contains(&2));
            assert!(!session.stale_reads.contains(&2));
            let histories = app
                .drain_effects()
                .into_iter()
                .filter(|effect| {
                    matches!(
                        effect,
                        Effect::Read {
                            kind: Read::History(_),
                            ..
                        }
                    )
                })
                .count();
            assert_eq!(histories, usize::from(succeeded));
            assert!(!session.interaction_locked);
            assert!(!app.write_busy);
            app.event(crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('q'),
                    crossterm::event::KeyModifiers::empty(),
                ),
            ));
            assert!(
                app.drain_effects()
                    .iter()
                    .any(|effect| matches!(effect, Effect::Quit))
            );
        }
    }

    #[test]
    fn mutation_completion_keeps_input_locked_during_refresh() {
        let (mut session, mut app) = session();
        session.begin_write(&mut app);
        session.mutation = Some(1);
        session.update_activity(&mut app);
        assert!(app.executing);
        session.complete(
            &mut app,
            Completed {
                id: 1,
                message: Message::Recorded(Ok(Vec::new())),
            },
        );
        assert!(session.mutation.is_none());
        assert!(session.interaction_locked);
        session.update_activity(&mut app);
        assert!(!app.executing);
        assert!(app.write_busy);
    }

    #[test]
    fn backend_paths_follow_the_invocation_and_allow_workspace_switches() {
        for repository in [
            vec!["-R", "repo"],
            vec!["-Rrepo"],
            vec!["--repository=repo"],
        ] {
            let arguments = repository
                .into_iter()
                .chain([
                    "--config-file",
                    "settings.toml",
                    "--config-file=other/settings.toml",
                    "--config",
                    "--repository=literal",
                    "--at-op",
                    "@",
                    "--ignore-working-copy",
                    "--",
                ])
                .map(OsString::from)
                .collect();
            let invocation = std::path::Path::new("invocation");
            assert_eq!(
                backend_arguments(arguments, invocation),
                vec![
                    OsString::from("--config-file"),
                    invocation.join("settings.toml").into_os_string(),
                    OsString::from("--config-file"),
                    invocation.join("other/settings.toml").into_os_string(),
                    OsString::from("--config"),
                    OsString::from("--repository=literal"),
                    OsString::from("--at-op"),
                    OsString::from("@"),
                    OsString::from("--ignore-working-copy"),
                ]
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn recorded_commands_keep_stdout_for_callers_and_stderr_for_cards() {
        let directory = tempfile::tempdir().unwrap();
        let runner = Runner {
            executable: "/bin/sh".into(),
            workspace: directory.path().to_owned(),
            global_args: vec!["-c".into()],
            environment: Vec::new(),
            cancellation: Cancellation::default(),
            askpass: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (script, failed) in [
            ("printf stdout; printf diagnostic >&2", false),
            ("printf stdout; printf diagnostic >&2; exit 3", true),
        ] {
            let prepared = runner.prepare(Request::new(script, [] as [&str; 0]));
            let Message::Command { message, feedback } =
                runtime.block_on(run_recorded(prepared, Message::Recorded))
            else {
                panic!("recorded command")
            };
            let Message::Recorded(result) = *message else {
                panic!("script result")
            };
            if failed {
                assert_eq!(result, Err("diagnostic".into()));
                assert_eq!(feedback, Err("diagnostic".into()));
            } else {
                assert_eq!(result, Ok(b"stdout".to_vec()));
                assert_eq!(feedback, Ok("diagnostic".into()));
            }
        }
    }

    #[test]
    #[ignore = "requires a PTY and a disposable KK_TUI_TEST_REPOSITORY"]
    fn interactive_native_tui() {
        let executable = std::env::var_os("KK_TUI_TEST_BINARY").expect("KK_TUI_TEST_BINARY");
        let directory = std::env::var_os("KK_TUI_TEST_REPOSITORY").expect("KK_TUI_TEST_REPOSITORY");
        let (mut session, mut app) = Session::initialize(
            executable.into(),
            directory.clone().into(),
            directory.into(),
            Vec::new(),
            None,
        )
        .unwrap();
        #[cfg(unix)]
        let credentials = std::env::var_os("KK_TUI_TEST_CREDENTIALS").map(|_| {
            let grant = session.askpass.as_ref().unwrap().0.client().register();
            grant.started(std::process::id());
            session.runtime.spawn_blocking(move || {
                let environment = grant.environment().into_iter().collect::<HashMap<_, _>>();
                let address =
                    PathBuf::from(&environment[std::ffi::OsStr::new("KKUI_ASKPASS_ADDR")]);
                let key = environment[std::ffi::OsStr::new("KKUI_ASKPASS_KEY")].to_string_lossy();
                assert_eq!(
                    super::super::askpass::request_password(&address, &key, "Username: ").unwrap(),
                    b"native-user"
                );
                assert_eq!(
                    super::super::askpass::request_password(&address, &key, "Password: ").unwrap(),
                    "q密码".as_bytes()
                );
                assert!(
                    super::super::askpass::request_password(&address, &key, "Cancel password: ")
                        .is_err()
                );
            })
        });
        let mut screen = Screen::enter(true, None).unwrap();
        app.apply_config(toml::Table::new());
        session.run(&mut app, &mut screen).unwrap();

        if std::env::var_os("KK_TUI_TEST_APPEARANCE").is_some() {
            use crate::tui::theme::colors::Rgb;
            assert!(!app.theme.terminal.dark);
            assert_eq!(app.theme.terminal.background, Some(Rgb([255; 3])));
            assert_eq!(app.theme.terminal.palette[&8], Rgb([128; 3]));
        }
        #[cfg(unix)]
        if let Some(credentials) = credentials {
            session.runtime.block_on(credentials).unwrap();
        }
    }
}
