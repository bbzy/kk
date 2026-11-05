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
use super::scripting::Progress;
use super::scripting::State;
use super::terminal::Screen;

mod scripts;

enum Message {
    HistoryBatch {
        ticket: super::history::Ticket,
        batch: super::history::stream::Batch,
    },
    HistoryDone {
        ticket: super::history::Ticket,
        result: Result<String, String>,
    },
    HistoryWarning {
        ticket: super::history::Ticket,
        text: String,
    },
    App(Reply),
    Script(Result<Vec<u8>, String>),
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

enum Waiting {
    Ready,
    Running(WaitBoundary),
    Jobs(Vec<u64>),
    Command { id: u64, output: bool },
    Close(u64),
    Refresh(u64),
    Dialog(u64),
}

#[derive(Clone, Copy)]
struct WaitBoundary {
    close: u64,
    refresh: u64,
}

struct ActiveScript {
    id: u64,
    source: Option<String>,
    waiting: Waiting,
    values: Vec<serde_json::Value>,
    result: Option<Result<Progress, String>>,
}

enum Mutation {
    Action(Effect),
    Script {
        runner: Runner,
        request: Request,
        interactive: bool,
        feedback: bool,
    },
}

pub struct Session {
    input: super::terminal::input::Reader,
    askpass: Option<(
        super::askpass::Server,
        mpsc::Receiver<super::askpass::Event>,
    )>,
    runtime: Arc<Runtime>,
    backend: Runner,
    lua: scripts::Worker,
    scripts: Vec<ActiveScript>,
    next_script: u64,
    sender: mpsc::Sender<Completed>,
    receiver: mpsc::Receiver<Completed>,
    jobs: BTreeMap<u64, JoinHandle<()>>,
    next_job: u64,
    snapshot_cancel: Cancellation,
    snapshots: std::collections::BTreeSet<u64>,
    history_cancel: Cancellation,
    history_control: Option<(super::history::Ticket, tokio::sync::mpsc::Sender<()>)>,
    ready_streams: std::collections::BTreeSet<u64>,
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
        directory: PathBuf,
        global_args: Vec<OsString>,
        revset: Option<&str>,
    ) -> Result<(Self, App), String> {
        let working_directory = directory.clone();
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?,
        );
        let mut runner = Runner {
            executable,
            workspace: directory,
            global_args,
            environment: Vec::new(),
            cancellation: Cancellation::default(),
            askpass: None,
        };
        let output = runtime
            .block_on(
                runner
                    .prepare(Request::new("root", ["--ignore-working-copy"]))
                    .execute(),
            )
            .map_err(|error| error.to_string())?
            .success()?;
        runner.workspace = PathBuf::from(String::from_utf8_lossy(&output).trim());
        runner.global_args = backend_arguments(runner.global_args, &working_directory);
        let environment: HashMap<OsString, OsString> = std::env::vars_os().collect();
        let config = Configuration::load(
            ConfigPaths::from_environment(&environment),
            &runner.workspace,
        )?;
        let mut input = super::terminal::input::Reader::default();
        let dark = input
            .detect_background()
            .map_err(|error| error.to_string())?;
        let state = State {
            workspace: runner.workspace.to_string_lossy().into_owned(),
            dark,
            ..State::default()
        };
        let (lua, config, mut runner) =
            scripts::Worker::initialize(runtime.clone(), runner, state, config)?;
        let mut app =
            App::initialize_with_dark_mode(runner.workspace.clone(), config, dark, revset)?;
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
                input,
                askpass,
                runtime,
                backend: runner,
                lua,
                scripts: Vec::new(),
                next_script: 0,
                sender,
                receiver,
                jobs: BTreeMap::new(),
                next_job: 0,
                snapshot_cancel: Cancellation::default(),
                snapshots: std::collections::BTreeSet::new(),
                history_cancel: Cancellation::default(),
                history_control: None,
                ready_streams: std::collections::BTreeSet::new(),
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
            self.process_effects(app, screen)?;
            dirty |= self.drive_scripts(app, screen)?;
            self.process_effects(app, screen)?;
            if self.interaction_locked
                && self.mutation.is_none()
                && self.pending_mutations.is_empty()
                && self.snapshots.is_empty()
                && !app.has_pending_effects()
                && self
                    .read_jobs
                    .iter()
                    .all(|id| self.ready_streams.contains(id))
            {
                self.interaction_locked = false;
                next_refresh = Instant::now() + Duration::from_secs(interval);
                dirty = true;
            }
            app.write_busy = self.interaction_locked;
            if self.quitting {
                break;
            }
            if dirty && last_frame.elapsed() >= Duration::from_millis(8) {
                screen.draw(app).map_err(|error| error.to_string())?;
                last_frame = Instant::now();
                dirty = false;
            }
            for event in self
                .input
                .read(Duration::from_millis(8))
                .map_err(|error| error.to_string())?
            {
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

    fn invalidate_reads(&mut self) {
        self.stale_reads.append(&mut self.read_jobs);
        self.history_cancel.cancel_current();
        self.history_control.take();
        self.preview_cancel.cancel_current();
        self.completion_cancel.cancel_current();
    }

    fn begin_write(&mut self, app: &mut App) {
        if !self.interaction_locked {
            app.refresh_failed = false;
        }
        self.invalidate_reads();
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if matches!(&effect, Effect::RemoteBuild { .. }) {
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
                let repository_read = !matches!(kind, Read::Config);
                let delay = matches!(kind, Read::Preview(_) | Read::CommandCompletion { .. });
                let id = self.spawn(async move {
                    if delay {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    let result = prepared
                        .execute()
                        .await
                        .map_err(|error| error.to_string())
                        .and_then(|output| output.success());
                    Message::App(Reply::Read {
                        kind,
                        workspace,
                        result,
                    })
                });
                if repository_read {
                    self.read_jobs.insert(id);
                }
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
                let operation = runner.prepare(backend::operation_id());
                let id = self.spawn(async move {
                    let result = snapshot
                        .execute()
                        .await
                        .and_then(|output| output.success().map_err(io::Error::other));
                    let result = match result {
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            effect @ Effect::RemoteBuild { .. }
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Effect::HostResources {
                id,
                host,
                cancelled,
            } => {
                let job = self.spawn(async move {
                    let query_host = host.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        kk_remote_build::probe_host(&query_host, &cancelled)
                            .map_err(|error| format!("{error:#}"))
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::App(Reply::HostResources { id, host, result })
                });
                Ok(Some(job))
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Effect::RemoteBuild { request, workspace } => {
                self.snapshot_cancel.cancel_current();
                let runner = self.runner(workspace, None);
                let mut command = external_process(&runner, &request);
                if let Err(error) = command_result(screen.build_command(&mut command), "kk rbuild")
                {
                    app.flash.error(error);
                }
                app.refresh(false);
                Ok(None)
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
                let command = applied.request.display();
                let prepared = runner.prepare_feedback(applied.request.clone());
                let id = reserved.unwrap_or_else(|| {
                    self.next_job = self.next_job.wrapping_add(1);
                    self.next_job
                });
                app.flash.running(id, command);
                let id = self.spawn_reserved(
                    id,
                    run_recorded(prepared, move |result| {
                        Message::App(Reply::Executed {
                            abandon_checked,
                            workspace,
                            applied,
                            operation_generation,
                            selection_generation,
                            result,
                        })
                    }),
                );
                self.mutation = Some(id);
                Ok(Some(id))
            }
            Effect::Lua(source) => {
                self.next_script = self.next_script.wrapping_add(1);
                self.scripts.push(ActiveScript {
                    id: self.next_script,
                    source: Some(source),
                    waiting: Waiting::Ready,
                    values: Vec::new(),
                    result: None,
                });
                Ok(None)
            }
            Effect::Shell { command, workspace } => {
                self.snapshot_cancel.cancel_current();
                if let Err(error) = external_shell(screen, &workspace, &command) {
                    app.flash.error(error);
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
                let result = write_clipboard(&value);
                if let Some(super::overlay::Overlay::Choose(dialog)) = &mut app.overlay
                    && let Some(failure) = &mut dialog.command_failure
                {
                    failure.feedback = match result {
                        Ok(()) => "Copied".into(),
                        Err(error) => format!("Copy failed: {error}"),
                    };
                } else if let Err(error) = result {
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
                self.ready_streams.remove(&completed.id);
            }
            return;
        }

        let completed = match completed {
            Completed {
                id,
                message: Message::HistoryBatch { ticket, batch },
            } => {
                if app.history_batch(&ticket, batch) {
                    self.ready_streams.insert(id);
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
        if mutated {
            self.invalidate_reads();
        }
        self.jobs.remove(&completed.id);
        self.read_jobs.remove(&completed.id);
        self.ready_streams.remove(&completed.id);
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
                app.flash.finished(completed.id, feedback);
                (*message, true)
            }
            message => (message, false),
        };
        match message {
            Message::HistoryBatch { .. } | Message::HistoryWarning { .. } => {
                unreachable!("stream events are handled before job completion")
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
            Message::App(reply) => app.complete_reply(reply, !reported),
            Message::Script(result) => {
                app.refresh(false);
                for script in &mut self.scripts {
                    if let Waiting::Command { id, output } = script.waiting {
                        if id == completed.id {
                            script.values = if output {
                                match &result {
                                    Ok(bytes) => vec![
                                        String::from_utf8_lossy(bytes).into_owned().into(),
                                        serde_json::Value::Null,
                                    ],
                                    Err(error) => {
                                        vec![serde_json::Value::Null, error.clone().into()]
                                    }
                                }
                            } else {
                                if let Err(error) = &result
                                    && !reported
                                {
                                    app.flash.error(error.clone());
                                }
                                Vec::new()
                            };
                            script.waiting = Waiting::Ready;
                        }
                    }
                }
            }
        }
        if mutated {
            app.refresh(false);
        }
    }

    fn drive_scripts(&mut self, app: &mut App, screen: &mut Screen) -> Result<bool, String> {
        let mut changed = false;
        for reply in self.lua.replies() {
            if let Some(active) = self.scripts.iter_mut().find(|active| active.id == reply.id) {
                active.result = Some(reply.result);
                if let Some(workspace) = reply.workspace {
                    self.backend.workspace = workspace.clone();
                    if workspace != app.revisions.workspace {
                        self.snapshot_cancel.cancel_current();
                        self.history_cancel.cancel_current();
                        self.history_control.take();
                        self.preview_cancel.cancel_current();
                        app.change_workspace(workspace);
                    }
                }
                changed = true;
            }
        }
        if !self.pending_mutations.is_empty() {
            self.snapshot_cancel.cancel_current();
        }
        if self.mutation.is_none() && self.snapshots.is_empty() {
            if let Some((id, mutation)) = self.pending_mutations.pop_front() {
                match mutation {
                    Mutation::Action(effect) => {
                        self.process_reserved_effect(app, screen, effect, Some(id))?;
                    }
                    Mutation::Script {
                        runner,
                        request,
                        interactive,
                        feedback,
                    } => {
                        self.snapshot_cancel.cancel_current();
                        if interactive {
                            let result = external(screen, &runner, &request).map(|()| Vec::new());
                            self.complete(
                                app,
                                Completed {
                                    id,
                                    message: Message::Script(result),
                                },
                            );
                            app.refresh(false);
                        } else if feedback {
                            app.flash.running(id, request.display());
                            let prepared = runner.prepare_feedback(request);
                            self.spawn_reserved(id, run_recorded(prepared, Message::Script));
                            self.mutation = Some(id);
                        } else {
                            let prepared = runner.prepare(request);
                            self.spawn_reserved(id, async move {
                                Message::Script(
                                    prepared
                                        .execute()
                                        .await
                                        .map_err(|error| error.to_string())
                                        .and_then(|output| output.success()),
                                )
                            });
                            self.mutation = Some(id);
                        }
                    }
                }
                changed = true;
            } else if let Some(ticket) = self.pending_snapshot.take() {
                self.process_effect(app, screen, Effect::Snapshot(ticket))?;
                changed = true;
            }
        }
        // Bound dispatcher work per frame. Command waits always return to the
        // terminal loop, including the synchronous-looking Lua jj() helper.
        for _ in 0..64 {
            let Some(active) = self.scripts.last_mut() else {
                return Ok(changed);
            };
            if let Some(result) = active.result.take() {
                match result {
                    Ok(Progress::Complete) => {
                        self.scripts.pop();
                    }
                    Err(error) => {
                        self.scripts.pop();
                        app.flash.error(error);
                    }
                    Ok(Progress::Yield(step)) => {
                        let Waiting::Running(boundary) = active.waiting else {
                            unreachable!("only a running script can yield")
                        };
                        let index = self.scripts.len() - 1;
                        match self.script_step(app, screen, &step, boundary) {
                            Ok(waiting) => self.scripts[index].waiting = waiting,
                            Err(error) => {
                                let active = self.scripts.remove(index);
                                self.lua.discard(active.id);
                                app.flash.error(error);
                            }
                        }
                    }
                }
                continue;
            }
            let ready = match &active.waiting {
                Waiting::Ready => true,
                Waiting::Running(_) => false,
                Waiting::Jobs(jobs) => jobs.iter().all(|id| {
                    (!self.jobs.contains_key(id) || self.ready_streams.contains(id))
                        && !self
                            .pending_mutations
                            .iter()
                            .any(|(pending, _)| pending == id)
                }),
                Waiting::Command { .. } => false,
                Waiting::Close(before) => {
                    if app.close_count != *before {
                        active.values = vec![app.last_closed_applied.into()];
                        true
                    } else {
                        false
                    }
                }
                Waiting::Refresh(before) => app.refresh_count != *before,
                Waiting::Dialog(id) => {
                    if let Some(value) = app.dialog_results.remove(id) {
                        active.values =
                            vec![value.map_or(serde_json::Value::Null, serde_json::Value::String)];
                        true
                    } else {
                        false
                    }
                }
            };
            if !ready {
                return Ok(changed);
            }
            changed = true;
            let mut state = State::default();
            app.sync_script_state(&mut state);
            let result = self.lua.resume(scripts::Step {
                id: active.id,
                source: active.source.take(),
                state,
                runner: self.backend.clone(),
                values: std::mem::take(&mut active.values),
            });
            if let Err(error) = result {
                self.scripts.pop();
                app.flash.error(error);
            } else {
                active.waiting = Waiting::Running(WaitBoundary {
                    close: app.close_count,
                    refresh: app.refresh_count,
                });
                return Ok(changed);
            }
        }
        Ok(changed)
    }

    fn script_step(
        &mut self,
        app: &mut App,
        screen: &mut Screen,
        step: &serde_json::Value,
        boundary: WaitBoundary,
    ) -> Result<Waiting, String> {
        let kind = step
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .ok_or("Lua yielded an invalid operation")?;
        let payload = &step["payload"];
        match kind {
            "input" | "choose" => Ok(Waiting::Dialog(app.open_lua_dialog(kind, payload)?)),
            "action" => {
                let name = step
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .ok_or("Lua action requires a name")?;
                let args: toml::Table = if step["args"]
                    .as_object()
                    .is_some_and(|args| !args.is_empty())
                {
                    serde_json::from_value(step["args"].clone())
                        .map_err(|error| error.to_string())?
                } else {
                    toml::Table::new()
                };
                let builtin = step
                    .get("builtin")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if !app.action(name, &args, builtin) {
                    return Err(format!("Action has no active handler: {name}"));
                }
                Ok(Waiting::Jobs(self.process_effects(app, screen)?))
            }
            "jj" | "jj_async" | "jj_interactive" => {
                let arguments: Vec<String> =
                    serde_json::from_value(payload.clone()).map_err(|error| error.to_string())?;
                let request = request_from_arguments(arguments)?;
                let runner = self.backend.clone();
                // Even a Lua query may snapshot. Queue arbitrary commands with
                // native mutations, capturing the workspace before yielding.
                self.next_job = self.next_job.wrapping_add(1);
                let id = self.next_job;
                self.begin_write(app);
                self.pending_mutations.push_back((
                    id,
                    Mutation::Script {
                        runner,
                        request,
                        interactive: kind == "jj_interactive",
                        feedback: kind == "jj_async",
                    },
                ));
                Ok(Waiting::Command {
                    id,
                    output: kind == "jj",
                })
            }
            "flash" => {
                let text = payload
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if payload
                    .get("error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    app.flash.error(text);
                } else {
                    app.flash.message(
                        text,
                        payload
                            .get("sticky")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false),
                    );
                }
                Ok(Waiting::Ready)
            }
            // An event may arrive after Lua resumes but before its yielded
            // request reaches the UI thread. Preserve that event for the wait.
            "wait_close" => Ok(Waiting::Close(boundary.close)),
            "wait_refresh" => Ok(Waiting::Refresh(boundary.refresh)),
            "refresh" => {
                let before = app.refresh_count;
                app.refresh_revisions(
                    payload
                        .get("keep_selections")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    payload
                        .get("selected_revision")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(""),
                );
                self.process_effects(app, screen)?;
                Ok(Waiting::Refresh(before))
            }
            "navigate" => {
                app.navigate_script(payload);
                Ok(Waiting::Jobs(self.process_effects(app, screen)?))
            }
            "shell" => {
                let workspace = self.backend.workspace.clone();
                let command = payload
                    .as_str()
                    .ok_or("shell command must be a string")?
                    .to_owned();
                let job = self.process_effect(app, screen, Effect::Shell { command, workspace })?;
                Ok(Waiting::Jobs(job.into_iter().collect()))
            }
            "theme" => {
                let name = payload.as_str().ok_or("theme name must be a string")?;
                if let Err(error) = app.set_theme(name) {
                    app.flash.error(error);
                }
                Ok(Waiting::Ready)
            }
            _ => Err(format!("Lua operation has no active handler: {kind}")),
        }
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
        self.lua.close();
        let jobs = std::mem::take(&mut self.jobs);
        self.runtime.block_on(async {
            for (_, job) in jobs {
                drop(job.await);
            }
        });
        self.scripts.clear();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

fn request_from_arguments(arguments: Vec<String>) -> Result<Request, String> {
    Request::from_arguments(arguments)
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
        let (lua, config, backend) =
            scripts::Worker::initialize(runtime.clone(), backend, State::default(), config)
                .unwrap();
        let app = App::initialize(backend.workspace.clone(), config).unwrap();
        let (sender, receiver) = mpsc::channel();
        (
            Session {
                input: Default::default(),
                askpass: None,
                runtime,
                backend,
                lua,
                scripts: Vec::new(),
                next_script: 0,
                sender,
                receiver,
                jobs: BTreeMap::new(),
                next_job: 0,
                snapshot_cancel: Default::default(),
                snapshots: Default::default(),
                history_cancel: Default::default(),
                history_control: None,
                ready_streams: Default::default(),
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
            app.reply(Reply::Read {
                kind: Read::Config,
                workspace: app.revisions.workspace.clone(),
                result: Ok(b"[templates]\nlog = 'builtin_log_compact'\n".to_vec()),
            });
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
        session.complete(
            &mut app,
            Completed {
                id: 1,
                message: Message::Script(Ok(Vec::new())),
            },
        );
        assert!(session.mutation.is_none());
        assert!(session.interaction_locked);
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
                runtime.block_on(run_recorded(prepared, Message::Script))
            else {
                panic!("recorded command")
            };
            let Message::Script(result) = *message else {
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
        let (mut session, mut app) =
            Session::initialize(executable.into(), directory.into(), Vec::new(), None).unwrap();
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
        session.run(&mut app, &mut screen).unwrap();
        if std::env::var_os("KK_TUI_TEST_LUA_WAIT").is_some() {
            let marker = app
                .revisions
                .workspace
                .parent()
                .unwrap()
                .join("lua-wait-passed");
            assert_eq!(std::fs::read_to_string(marker).unwrap(), "passed");
        }
        if std::env::var_os("KK_TUI_TEST_LUA_BUSY").is_some() {
            let marker = app
                .revisions
                .workspace
                .parent()
                .unwrap()
                .join("lua-running");
            assert_eq!(std::fs::read_to_string(marker).unwrap(), "running");
            assert_eq!(
                app.revisions.cursor, 1,
                "navigation must work while Lua computes"
            );
        }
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
