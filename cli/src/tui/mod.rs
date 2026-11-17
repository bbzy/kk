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
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod rbuild;
mod recall;
mod render;
mod revset;
mod runtime;
mod selection;
mod suggestions;
mod terminal;
mod theme;
mod workspaces;

pub(crate) use askpass::subprocess as askpass_subprocess;

pub(crate) fn run(
    directory: PathBuf,
    global_args: Vec<OsString>,
    revset: Option<&str>,
) -> Result<(), CommandError> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(user_error("The TUI requires an interactive terminal")
            .hinted("Specify a subcommand, for example: kk log"));
    }
    let executable = std::env::current_exe().map_err(user_error)?;
    let (mut session, mut app) =
        runtime::Session::initialize(executable, directory, global_args, revset)
            .map_err(user_error)?;
    let mouse = app
        .config
        .get(&["ui", "mouse_support"])
        .and_then(toml::Value::as_bool)
        != Some(false);
    let mut screen =
        terminal::Screen::enter(mouse, terminal::window_title(&app)).map_err(user_error)?;
    let result = session.run(&mut app, &mut screen).map_err(user_error);
    drop(session);
    result
}
