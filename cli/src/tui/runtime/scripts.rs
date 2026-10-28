use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tokio::runtime::Runtime;

use crate::tui::command::Request;
use crate::tui::command::Runner;
use crate::tui::config::Configuration;
use crate::tui::scripting;
use crate::tui::scripting::Progress;
use crate::tui::scripting::Script;
use crate::tui::scripting::State;
use crate::tui::scripting::Vm;

struct Host {
    runtime: Arc<Runtime>,
    runner: RefCell<Runner>,
}

impl scripting::Host for Host {
    fn kk(&self, arguments: Vec<String>) -> Result<String, String> {
        let request = super::request_from_arguments(arguments)?;
        let prepared = self.runner.borrow().prepare(request);
        self.runtime
            .block_on(prepared.execute())
            .map_err(|error| error.to_string())?
            .success()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    fn copy_to_clipboard(&self, text: String) -> Result<(), String> {
        super::write_clipboard(&text).map_err(|error| error.to_string())
    }

    fn change_workspace(&self, path: String) -> Result<String, String> {
        let mut runner = self.runner.borrow().clone();
        runner.workspace = runner.workspace.join(path);
        let prepared = runner.prepare(Request::new("root", ["--ignore-working-copy"]));
        let output = self
            .runtime
            .block_on(prepared.execute())
            .map_err(|error| error.to_string())?
            .success()?;
        let root = String::from_utf8_lossy(&output).trim().to_owned();
        runner.workspace = PathBuf::from(&root);
        *self.runner.borrow_mut() = runner;
        Ok(root)
    }
}

pub(super) struct Step {
    pub id: u64,
    pub source: Option<String>,
    pub state: State,
    pub runner: Runner,
    pub values: Vec<serde_json::Value>,
}

pub(super) struct Reply {
    pub id: u64,
    pub result: Result<Progress, String>,
    pub workspace: Option<PathBuf>,
}

enum Message {
    Resume(Step),
    Discard(u64),
}

pub(super) struct Worker {
    sender: Option<mpsc::Sender<Message>>,
    receiver: mpsc::Receiver<Reply>,
    cancelled: Arc<AtomicBool>,
    stopped: mpsc::Receiver<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Worker {
    pub fn initialize(
        runtime: Arc<Runtime>,
        runner: Runner,
        initial: State,
        mut config: Configuration,
    ) -> Result<(Self, Configuration, Runner), String> {
        let (sender, steps) = mpsc::channel::<Message>();
        let (replies, receiver) = mpsc::channel();
        let (ready, initialized) = mpsc::sync_channel(1);
        let (stop, stopped) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = cancelled.clone();
        let thread = thread::Builder::new()
            .name("kk-tui-lua".into())
            .spawn(move || {
                let run = || -> Result<(), String> {
                    let state = Rc::new(RefCell::new(initial));
                    let host = Rc::new(Host {
                        runtime,
                        runner: RefCell::new(runner),
                    });
                    let vm = Vm::new(
                        state.clone(),
                        host.clone(),
                        config.paths.directory.as_deref(),
                    )
                    .map_err(|error| error.to_string())?;
                    vm.set_cancellation(cancel.clone())
                        .map_err(|error| error.to_string())?;
                    for (path, source) in config.lua_sources.clone() {
                        vm.setup(&mut config, &source, &path.to_string_lossy())
                            .map_err(|error| error.to_string())?;
                    }
                    if ready
                        .send(Ok((config, host.runner.borrow().clone())))
                        .is_err()
                    {
                        return Ok(());
                    }
                    let mut scripts: BTreeMap<u64, Script> = BTreeMap::new();
                    for message in steps {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let step = match message {
                            Message::Resume(step) => step,
                            Message::Discard(id) => {
                                scripts.remove(&id);
                                continue;
                            }
                        };
                        let previous_workspace = step.runner.workspace.clone();
                        *state.borrow_mut() = step.state;
                        *host.runner.borrow_mut() = step.runner;
                        let result = (|| {
                            if let Some(source) = step.source {
                                scripts.insert(step.id, vm.start(&source)?);
                            }
                            let script = scripts.get(&step.id).ok_or_else(|| {
                                mlua::Error::RuntimeError("Lua action is no longer active".into())
                            })?;
                            vm.resume_values(script, &step.values)
                        })()
                        .map_err(|error| error.to_string());
                        if !matches!(result, Ok(Progress::Yield(_))) {
                            scripts.remove(&step.id);
                        }
                        let workspace = host.runner.borrow().workspace.clone();
                        if replies
                            .send(Reply {
                                id: step.id,
                                result,
                                workspace: (workspace != previous_workspace).then_some(workspace),
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(())
                };
                if let Err(error) = run() {
                    drop(ready.send(Err(error)));
                }
                let _ = stop.send(());
            })
            .map_err(|error| error.to_string())?;
        let worker = Self {
            sender: Some(sender),
            receiver,
            cancelled,
            stopped,
            thread: Some(thread),
        };
        let (config, runner) = initialized.recv().map_err(|error| error.to_string())??;
        Ok((worker, config, runner))
    }

    pub fn resume(&self, step: Step) -> Result<(), String> {
        self.sender
            .as_ref()
            .ok_or("Lua worker has stopped")?
            .send(Message::Resume(step))
            .map_err(|_| "Lua worker has stopped".into())
    }

    pub fn discard(&self, id: u64) {
        if let Some(sender) = &self.sender {
            drop(sender.send(Message::Discard(id)));
        }
    }

    pub fn replies(&self) -> impl Iterator<Item = Reply> + '_ {
        self.receiver.try_iter()
    }

    pub fn close(&mut self) -> bool {
        self.cancelled.store(true, Ordering::Relaxed);
        self.sender.take();
        let Some(thread) = self.thread.take() else {
            return true;
        };
        // Lua bytecode is interrupted by the instruction hook. A user-installed
        // C extension may not return to Lua, so terminal restoration cannot join
        // such a call indefinitely.
        if self
            .stopped
            .recv_timeout(Duration::from_millis(250))
            .is_ok()
            || thread.is_finished()
        {
            drop(thread.join());
            true
        } else {
            false
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Instant;

    use super::*;
    use crate::tui::command::Cancellation;
    use crate::tui::config::ConfigPaths;
    use crate::tui::scripting::Selected;
    use crate::tui::scripting::SelectionKind;

    fn worker(source: &str) -> (Worker, Runner, Configuration) {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
        );
        let runner = Runner {
            executable: "/unused/kk".into(),
            workspace: "/repository".into(),
            global_args: Vec::new(),
            environment: Vec::new(),
            cancellation: Cancellation::default(),
            askpass: None,
        };
        let mut config = Configuration::embedded(ConfigPaths {
            directory: None,
            overrides_repository: false,
            history: "unused-history".into(),
        })
        .unwrap();
        config
            .lua_sources
            .push(("config.lua".into(), source.into()));
        let (worker, config, runner) = Worker::initialize(
            runtime,
            runner,
            State {
                workspace: "/repository".into(),
                dark: true,
                ..State::default()
            },
            config,
        )
        .unwrap();
        (worker, runner, config)
    }

    fn resume(
        worker: &Worker,
        runner: &Runner,
        id: u64,
        source: Option<&str>,
        change: &str,
        values: Vec<serde_json::Value>,
    ) -> Progress {
        worker
            .resume(Step {
                id,
                source: source.map(str::to_owned),
                state: State {
                    highlighted: Some(Selected {
                        kind: SelectionKind::Revision,
                        change_id: Some(change.into()),
                        commit_id: None,
                        file: None,
                        operation_id: None,
                    }),
                    ..State::default()
                },
                runner: runner.clone(),
                values,
            })
            .unwrap();
        let reply = worker
            .receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(reply.id, id);
        assert!(reply.workspace.is_none());
        reply.result.unwrap()
    }

    #[test]
    fn setup_closures_and_lua_state_survive_worker_round_trips() {
        let (mut worker, runner, config) = worker(
            r#"
            local count = 0
            function setup(config)
                assert(config.repo == '/repository' and config.terminal.dark_mode)
                config.action('test.counter', function()
                    count = count + 1
                    local value = input({value=context.change_id()})
                    flash(count .. ':' .. value .. ':' .. context.change_id())
                end)
            end
        "#,
        );
        let action = &config
            .actions
            .iter()
            .find(|action| action.name == "test.counter")
            .unwrap()
            .lua;
        for (id, response) in [(1, "accepted"), (2, "again")] {
            let Progress::Yield(input) =
                resume(&worker, &runner, id, Some(action), "first", Vec::new())
            else {
                panic!("input did not yield");
            };
            assert_eq!(input["kind"], "input");
            assert_eq!(input["payload"][0]["value"], "first");
            let Progress::Yield(flash) =
                resume(&worker, &runner, id, None, "second", vec![response.into()])
            else {
                panic!("flash did not yield");
            };
            assert_eq!(flash["payload"]["text"], format!("{id}:{response}:second"));
            assert_eq!(
                resume(&worker, &runner, id, None, "second", Vec::new()),
                Progress::Complete
            );
        }
        assert!(worker.close());
    }

    #[test]
    fn bytecode_including_nested_coroutines_is_interruptible_without_ui_work() {
        for nested in [false, true] {
            let (mut worker, runner, _) = worker("");
            let directory = tempfile::tempdir().unwrap();
            let started = directory.path().join("started");
            let body = format!(
                "local file = assert(io.open({}, 'w')); file:write('running'); file:close(); \
                 while true do end",
                serde_json::to_string(&started.to_string_lossy()).unwrap(),
            );
            let source = if nested {
                format!("assert(coroutine.resume(coroutine.create(function() {body} end)))")
            } else {
                body
            };
            worker
                .resume(Step {
                    id: 1,
                    source: Some(source),
                    state: State::default(),
                    runner,
                    values: Vec::new(),
                })
                .unwrap();
            let start = Instant::now();
            while fs::read_to_string(&started).unwrap_or_default() != "running" {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "Lua did not start"
                );
                thread::sleep(Duration::from_millis(2));
            }
            assert!(worker.replies().next().is_none());
            let start = Instant::now();
            assert!(worker.close(), "Lua worker was detached instead of stopped");
            assert!(start.elapsed() < Duration::from_secs(1));
        }
    }

    #[test]
    fn invalid_and_discarded_scripts_do_not_break_following_actions() {
        let (mut worker, runner, _) = worker("");
        worker
            .resume(Step {
                id: 1,
                source: Some("this is not Lua".into()),
                state: State::default(),
                runner: runner.clone(),
                values: Vec::new(),
            })
            .unwrap();
        assert!(
            worker
                .receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .result
                .is_err()
        );
        assert!(matches!(
            resume(
                &worker,
                &runner,
                2,
                Some("input('discarded')"),
                "",
                Vec::new()
            ),
            Progress::Yield(_)
        ));
        worker.discard(2);
        assert_eq!(
            resume(
                &worker,
                &runner,
                3,
                Some("assert(_VERSION == 'Lua 5.1')"),
                "",
                Vec::new()
            ),
            Progress::Complete
        );
        assert!(worker.close());
    }
}
