use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;

use clap::Args as _;
use futures::future::Either;
use futures::future::select;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Generation {
    number: u64,
    closed: bool,
}

enum PipeOutput {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Input(io::Result<()>),
}

#[derive(Clone, Debug)]
pub struct Cancellation {
    sender: watch::Sender<Generation>,
}

impl Default for Cancellation {
    fn default() -> Self {
        let (sender, _) = watch::channel(Generation {
            number: 0,
            closed: false,
        });
        Self { sender }
    }
}

impl Cancellation {
    pub fn token(&self) -> CancellationToken {
        let receiver = self.sender.subscribe();
        let generation = *receiver.borrow();
        CancellationToken {
            receiver,
            generation,
        }
    }

    pub fn cancel_current(&self) {
        self.sender
            .send_modify(|state| state.number = state.number.wrapping_add(1));
    }

    pub fn close(&self) {
        self.sender.send_modify(|state| state.closed = true);
    }
}

#[derive(Clone)]
pub(super) struct CancellationToken {
    receiver: watch::Receiver<Generation>,
    generation: Generation,
}

impl CancellationToken {
    pub fn is_cancelled(&self) -> bool {
        self.generation.closed || *self.receiver.borrow() != self.generation
    }

    pub async fn cancelled(mut self) {
        if !self.is_cancelled() {
            let _ = self.receiver.changed().await;
        }
    }
}

#[derive(Clone, Debug)]
pub struct Runner {
    pub executable: PathBuf,
    pub workspace: PathBuf,
    pub global_args: Vec<OsString>,
    pub environment: Vec<(OsString, OsString)>,
    pub cancellation: Cancellation,
    pub askpass: Option<super::askpass::Client>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub description_base: Option<(String, String)>,
    pub preview: Option<super::preview::Preview>,
    pub history: Option<super::history::Query>,
    pub global_args: Vec<OsString>,
    pub command: String,
    pub arguments: Vec<OsString>,
    pub input: Option<Vec<u8>>,
}

impl Request {
    pub fn display(&self) -> String {
        std::iter::once("kk".to_owned())
            .chain(
                self.global_args
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned()),
            )
            .chain(std::iter::once(self.command.clone()))
            .chain(
                self.arguments
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned()),
            )
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn new(
        command: impl Into<String>,
        arguments: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            description_base: None,
            preview: None,
            history: None,
            global_args: Vec::new(),
            command: command.into(),
            arguments: arguments.into_iter().map(Into::into).collect(),
            input: None,
        }
    }

    pub fn from_arguments(arguments: Vec<String>) -> Result<Self, String> {
        let parser = crate::cli_args::GlobalArgs::augment_args(clap::Command::new("kk"))
            .allow_external_subcommands(true)
            .disable_help_flag(true);
        let matches = parser
            .try_get_matches_from(std::iter::once("kk").chain(arguments.iter().map(String::as_str)))
            .map_err(|error| error.to_string())?;
        let (command, tail) = matches
            .subcommand()
            .ok_or("An explicit kk subcommand is required")?;
        if command.is_empty() || command.starts_with('-') {
            return Err("An explicit kk subcommand is required".into());
        }
        let trailing: Vec<OsString> = tail
            .get_many::<OsString>("")
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let prefix_len = arguments.len() - trailing.len() - 1;
        let mut request = Self::new(command, trailing);
        request.global_args = arguments[..prefix_len].iter().map(OsString::from).collect();
        Ok(request)
    }

    pub fn arg(mut self, argument: impl Into<OsString>) -> Self {
        self.arguments.push(argument.into());
        self
    }

    pub fn args(mut self, arguments: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.arguments.extend(arguments.into_iter().map(Into::into));
        self
    }

    pub fn flag(self, flag: &str, enabled: bool) -> Self {
        if enabled { self.arg(flag) } else { self }
    }

    pub fn stdin(mut self, content: impl Into<Vec<u8>>) -> Self {
        self.input = Some(content.into());
        self
    }
}

#[derive(Debug)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: ExitStatus,
}

impl Output {
    pub fn success(self) -> Result<Vec<u8>, String> {
        if self.status.success() {
            return Ok(self.stdout);
        }
        let message = String::from_utf8_lossy(&self.stderr).trim().to_owned();
        if message.is_empty() {
            Err(format!("kk exited with {}", self.status))
        } else {
            Err(message)
        }
    }
}

#[derive(Debug)]
pub struct Prepared {
    runner: Runner,
    request: Request,
    receiver: watch::Receiver<Generation>,
    generation: Generation,
    askpass: bool,
    completion: bool,
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "TUI command cancelled")
}

impl Runner {
    pub fn prepare_completion(&self, mut request: Request) -> Prepared {
        let mut runner = self.clone();
        let mut arguments = vec!["kk".into()];
        arguments.append(&mut runner.global_args);
        arguments.append(&mut request.arguments);
        request.arguments = arguments;
        Prepared {
            completion: true,
            ..runner.prepare(request)
        }
    }

    pub fn prepare_feedback(&self, mut request: Request) -> Prepared {
        if !self
            .global_args
            .iter()
            .chain(&request.global_args)
            .chain(&request.arguments)
            .any(|arg| arg == "--color" || arg.to_string_lossy().starts_with("--color="))
        {
            request
                .global_args
                .splice(0..0, ["--color".into(), "always".into()]);
        }
        Prepared {
            askpass: true,
            ..self.prepare(request)
        }
    }

    pub fn prepare(&self, request: Request) -> Prepared {
        let receiver = self.cancellation.sender.subscribe();
        let generation = *receiver.borrow();
        Prepared {
            runner: self.clone(),
            request,
            receiver,
            generation,
            askpass: false,
            completion: false,
        }
    }
}

impl Prepared {
    pub async fn execute(self) -> io::Result<Output> {
        self.execute_output(None, None).await
    }

    pub async fn stream(
        self,
        output: tokio::sync::mpsc::Sender<Vec<u8>>,
        warning: tokio::sync::oneshot::Sender<Vec<u8>>,
    ) -> io::Result<Output> {
        self.execute_output(Some(output), Some(warning)).await
    }

    async fn execute_output(
        mut self,
        output: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
        mut warning: Option<tokio::sync::oneshot::Sender<Vec<u8>>>,
    ) -> io::Result<Output> {
        if self.generation.closed || *self.receiver.borrow() != self.generation {
            return Err(cancelled());
        }
        if !self.completion
            && (self.request.command.is_empty() || self.request.command.starts_with('-'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TUI backend requires an explicit kk subcommand",
            ));
        }
        let mut command = Command::new(&self.runner.executable);
        command
            .args(&self.runner.global_args)
            .args(&self.request.global_args)
            .arg(&self.request.command)
            .args(&self.request.arguments)
            .current_dir(&self.runner.workspace)
            .env("KKUI", "1")
            .envs(self.runner.environment)
            .stdin(if self.request.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if self.completion {
            command.env("COMPLETE", "fish");
        }
        #[cfg(unix)]
        command.process_group(0);

        let grant = self
            .askpass
            .then(|| self.runner.askpass.as_ref().map(|client| client.register()))
            .flatten();
        if let Some(grant) = &grant {
            command.envs(grant.environment());
        }

        let mut child = command.spawn()?;
        let child_id = child.id();
        if let (Some(grant), Some(pid)) = (&grant, child_id) {
            grant.started(pid);
        }
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("missing stderr pipe"))?;
        let mut pipes = tokio::task::JoinSet::new();
        let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let initial_diagnostics = diagnostics.clone();
        pipes.spawn(async move {
            if let Some(output) = output {
                let mut stdout = stdout;
                let mut buffer = [0; 8192];
                loop {
                    let count = stdout.read(&mut buffer).await?;
                    if count == 0 {
                        break;
                    }
                    // Match kkui's first-stdout snapshot. Diagnostics must be
                    // visible even while graph pagination keeps the child alive.
                    if let Some(warning) = warning.take() {
                        drop(warning.send(initial_diagnostics.lock().unwrap().clone()));
                    }
                    output
                        .send(buffer[..count].to_vec())
                        .await
                        .map_err(|_| cancelled())?;
                }
                Ok(PipeOutput::Stdout(Vec::new()))
            } else {
                read_all(stdout).await.map(PipeOutput::Stdout)
            }
        });
        pipes.spawn(async move {
            let mut stderr = stderr;
            let mut buffer = [0; 1024];
            loop {
                let count = stderr.read(&mut buffer).await?;
                if count == 0 {
                    break;
                }
                diagnostics
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buffer[..count]);
            }
            Ok(PipeOutput::Stderr(diagnostics.lock().unwrap().clone()))
        });
        if let (Some(bytes), Some(mut stdin)) = (self.request.input.take(), child.stdin.take()) {
            pipes.spawn(async move {
                let result = async {
                    stdin.write_all(&bytes).await?;
                    stdin.shutdown().await
                }
                .await;
                Ok(PipeOutput::Input(result))
            });
        }
        let cancellation = async {
            loop {
                if *self.receiver.borrow() != self.generation || self.generation.closed {
                    break;
                }
                if self.receiver.changed().await.is_err() {
                    break;
                }
            }
        };
        let result = {
            let completion = async {
                let status = child.wait().await?;
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                while let Some(result) = pipes.join_next().await {
                    match result.map_err(io::Error::other)?? {
                        PipeOutput::Stdout(bytes) => stdout = bytes,
                        PipeOutput::Stderr(bytes) => stderr = bytes,
                        PipeOutput::Input(result) if status.success() => result?,
                        PipeOutput::Input(_) => {}
                    }
                }
                Ok(Output {
                    stdout,
                    stderr,
                    status,
                })
            };
            match select(Box::pin(completion), Box::pin(cancellation)).await {
                Either::Left((output, _)) => Some(output),
                Either::Right(((), waiting)) => {
                    drop(waiting);
                    None
                }
            }
        };
        let Some(result) = result else {
            #[cfg(unix)]
            if let Some(id) = child_id {
                use nix::sys::signal::Signal;
                use nix::sys::signal::killpg;
                use nix::unistd::Pid;
                let _ = killpg(Pid::from_raw(id as i32), Signal::SIGKILL);
            }
            drop(child.kill().await);
            pipes.shutdown().await;
            return Err(cancelled());
        };
        result
    }
}

async fn read_all(mut reader: impl tokio::io::AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    reader.read_to_end(&mut output).await?;
    Ok(output)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::time::Duration;

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn explicit_commands_preserve_global_options_and_alias_arguments() {
        for arguments in [
            vec!["--ignore-working-copy", "log", "-r", "@"],
            vec![
                "-R",
                "log",
                "my-alias",
                "--config",
                "x.y=1",
                "--",
                "--literal",
            ],
            vec![
                "--at-op=@-",
                "--config",
                "x.y=1",
                "log",
                "--color",
                "always",
            ],
            vec!["root"],
        ] {
            let request =
                Request::from_arguments(arguments.iter().map(|arg| (*arg).into()).collect())
                    .unwrap();
            let reconstructed: Vec<_> = request
                .global_args
                .iter()
                .cloned()
                .chain(std::iter::once(OsString::from(&request.command)))
                .chain(request.arguments.iter().cloned())
                .collect();
            assert_eq!(
                reconstructed,
                arguments.iter().map(OsString::from).collect::<Vec<_>>()
            );
            assert!(!request.command.starts_with('-'));
        }
        for arguments in [
            vec![],
            vec!["--ignore-working-copy"],
            vec!["-R", "log"],
            vec!["--unknown", "log"],
        ] {
            assert!(
                Request::from_arguments(arguments.iter().map(|arg| (*arg).into()).collect())
                    .is_err()
            );
        }
    }

    fn runner(path: &std::path::Path) -> Runner {
        Runner {
            executable: PathBuf::from("/bin/sh"),
            workspace: path.to_owned(),
            global_args: vec!["-c".into()],
            environment: Vec::new(),
            cancellation: Cancellation::default(),
            askpass: None,
        }
    }

    #[test]
    #[ignore = "requires KK_TEST_BINARY pointing to a built kk executable"]
    fn command_completion_uses_cli_bookmark_and_revset_candidates() {
        let binary = std::env::var_os("KK_TEST_BINARY").unwrap();
        let directory = tempfile::tempdir().unwrap();
        let global_args: Vec<OsString> = [
            "--config",
            "user.name=Test",
            "--config",
            "user.email=test@example.com",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        for args in [vec!["init", "."], vec!["bookmark", "create", "main"]] {
            let output = std::process::Command::new(&binary)
                .current_dir(directory.path())
                .env("JJ_CONFIG", "")
                .args(&global_args)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let runner = Runner {
            executable: binary.into(),
            global_args,
            environment: vec![("JJ_CONFIG".into(), "".into())],
            ..runner(directory.path())
        };
        for (args, expected) in [
            (vec!["log", "-r", "ma"], "main"),
            (vec!["log", "--revision=ma"], "--revision=main"),
            (vec!["new", "ma"], "main"),
            (vec!["bookmark", "delete", "ma"], "main"),
            (vec!["bookmark", "set", "ma"], "main"),
        ] {
            let output = runtime()
                .block_on(
                    runner
                        .prepare_completion(Request::new("--", args.clone()))
                        .execute(),
                )
                .unwrap()
                .success()
                .unwrap();
            let output = String::from_utf8(output).unwrap();
            assert!(
                output
                    .lines()
                    .any(|line| line.split('\t').next() == Some(expected)),
                "{args:?}: {output}"
            );
        }
    }

    #[test]
    fn captures_workspace_before_execution_and_keeps_stderr_separate() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut runner = runner(first.path());
        let prepared = runner.prepare(Request::new("pwd; printf diagnostic >&2", [] as [&str; 0]));
        runner.workspace = second.path().to_owned();
        let output = runtime().block_on(prepared.execute()).unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            first.path().to_str().unwrap()
        );
        assert_eq!(output.stderr, b"diagnostic");
    }

    #[test]
    fn concurrently_drains_both_pipes_and_writes_large_input() {
        let directory = tempfile::tempdir().unwrap();
        let runner = runner(directory.path());
        let bytes = vec![b'x'; 256 * 1024];
        let mut request = Request::new("cat; head -c 262144 /dev/zero >&2", [] as [&str; 0]);
        request.input = Some(bytes.clone());
        let output = runtime()
            .block_on(runner.prepare(request).execute())
            .unwrap();
        assert_eq!(output.stdout, bytes);
        assert_eq!(output.stderr.len(), 262144);
        assert!(output.status.success());
    }

    #[test]
    fn preserves_command_failure_diagnostics() {
        let directory = tempfile::tempdir().unwrap();
        let runner = runner(directory.path());
        let output = runtime()
            .block_on(
                runner
                    .prepare(Request::new(
                        "printf 'snapshot denied' >&2; exit 7",
                        [] as [&str; 0],
                    ))
                    .execute(),
            )
            .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.success().unwrap_err(), "snapshot denied");
    }

    #[test]
    fn cancellation_remains_effective_after_parent_exits_with_inherited_pipes_open() {
        let directory = tempfile::tempdir().unwrap();
        let runner = runner(directory.path());
        let cancellation = runner.cancellation.clone();
        let prepared = runner.prepare(Request::new(
            "sleep 30 & echo ready; exit 0",
            [] as [&str; 0],
        ));
        runtime().block_on(async {
            let job = tokio::spawn(prepared.execute());
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancellation.close();
            let error = tokio::time::timeout(Duration::from_secs(2), job)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        });
    }

    #[test]
    fn rejected_stdin_does_not_mask_the_backends_error() {
        let directory = tempfile::tempdir().unwrap();
        let request = Request::new("printf 'invalid revision' >&2; exit 2", [] as [&str; 0])
            .stdin(vec![b'x'; 256 * 1024]);
        let output = runtime()
            .block_on(runner(directory.path()).prepare(request).execute())
            .unwrap();
        assert_eq!(output.success().unwrap_err(), "invalid revision");
    }

    #[test]
    fn cancelled_and_closed_requests_never_start() {
        let directory = tempfile::tempdir().unwrap();
        let runner = runner(directory.path());
        let prepared = runner.prepare(Request::new("touch started", [] as [&str; 0]));
        runner.cancellation.cancel_current();
        assert_eq!(
            runtime().block_on(prepared.execute()).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        runner.cancellation.close();
        let prepared = runner.prepare(Request::new("touch started", [] as [&str; 0]));
        assert_eq!(
            runtime().block_on(prepared.execute()).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!directory.path().join("started").exists());
    }

    #[test]
    fn cancellation_kills_and_reaps_running_children() {
        let directory = tempfile::tempdir().unwrap();
        let runner = runner(directory.path());
        let runtime = runtime();
        runtime.block_on(async {
            let prepared = runner.prepare(Request::new(
                "echo $$ > pid; touch ready; sleep 60",
                [] as [&str; 0],
            ));
            let task = tokio::spawn(prepared.execute());
            tokio::time::timeout(Duration::from_secs(5), async {
                while !directory.path().join("ready").exists() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            let pid: i32 = fs::read_to_string(directory.path().join("pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            runner.cancellation.close();
            let error = tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                Err(nix::errno::Errno::ESRCH)
            );
        });
    }
}
