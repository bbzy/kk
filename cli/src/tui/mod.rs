// Native port of kkui. See assets/KKUI-LICENSE for the upstream license.

use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::path::PathBuf;

use crate::command_error::CommandError;
use crate::command_error::user_error;

mod ace_jump;
mod annotation;
mod app;
mod askpass;
mod backend;
mod bindings;
mod bookmark_pane;
mod bookmarks;
mod command;
mod command_completion;
mod config;
mod confirmation;
mod details;
mod diff;
mod file_search;
mod flash;
mod fuzzy;
mod help;
mod history;
mod input;
mod layout;
mod menu;
mod operations;
mod oplog;
mod overlay;
mod password;
mod picker;
mod posix_regex;
mod prefix_suggestions;
mod preview;
mod recall;
mod render;
mod repository;
mod revset;
mod runtime;
mod selection;
mod suggestions;
mod terminal;
mod theme;
mod workspaces;
mod writer;

pub(crate) use askpass::subprocess as askpass_subprocess;

pub(crate) fn run(
    command: &crate::cli_util::CommandHelper,
    builtin_worker: bool,
    directory: PathBuf,
    global_args: Vec<OsString>,
    revset: Option<&str>,
    config: jj_lib::config::StackedConfig,
) -> Result<(), CommandError> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(user_error("The TUI requires an interactive terminal")
            .hinted("Specify a subcommand, for example: kk log"));
    }
    let workspace = command.workspace_loader()?.workspace_root().to_owned();
    let (client, requests) = repository::channel();
    let (writer, write_requests) = builtin_worker.then(writer::channel).unzip();
    // CLI extensions and revset evaluators are thread-local. Keep them on the
    // invoking thread while the terminal continues polling input independently.
    std::thread::scope(|scope| {
        let terminal = scope.spawn(|| {
            run_terminal(
                directory,
                workspace.clone(),
                global_args.clone(),
                revset,
                config,
                client,
                writer,
            )
        });
        let monitor = jj_lib::fsmonitor::FsmonitorSession::default();
        if let Some(requests) = write_requests {
            let monitor = monitor.clone();
            let seed = command.tui_write_seed(workspace.clone(), &global_args);
            scope.spawn(move || monitor.run(|| writer::serve(seed, requests)));
        }
        monitor.run(|| repository::serve(command, requests));
        terminal.join().expect("TUI terminal thread panicked")
    })
}

fn run_terminal(
    directory: PathBuf,
    workspace: PathBuf,
    global_args: Vec<OsString>,
    revset: Option<&str>,
    config: jj_lib::config::StackedConfig,
    client: repository::Client,
    writer: Option<writer::Client>,
) -> Result<(), CommandError> {
    let executable = std::env::current_exe().map_err(user_error)?;
    let (mut session, mut app) =
        runtime::Session::initialize(executable, directory, workspace, global_args, revset)
            .map_err(user_error)?;
    let mouse = app
        .config
        .get(&["ui", "mouse_support"])
        .and_then(toml::Value::as_bool)
        != Some(false);
    let mut screen =
        terminal::Screen::enter(mouse, terminal::window_title(&app)).map_err(user_error)?;
    session.repository = Some(client);
    session.writer = writer;
    session.load_config(config);
    let result = session.run(&mut app, &mut screen).map_err(user_error);
    drop(session);
    result
}
