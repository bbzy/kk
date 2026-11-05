// Copyright 2020-2023 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::io::Write as _;

use jj_lib::file_util;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::workspace::Workspace;
use jj_lib::workspace::has_git_repository;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::cli_error;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::git_util::ObjectHash;
use crate::ui::Ui;

/// Create a new repository with internal bare Git storage
#[derive(clap::Args, Clone, Debug)]
pub struct InitArgs {
    /// The destination directory where the kk repository will be created.
    /// If the directory does not exist, it will be created.
    /// If no directory is given, the current directory is used.
    ///
    /// Git data is stored in `$destination/.kk/repo/store/git`.
    /// The destination must not contain a `.git` file or a `.git` directory with `HEAD`.
    #[arg(default_value = ".", value_hint = clap::ValueHint::DirPath)]
    destination: String,

    /// Object hash algorithm for the newly created Git repository.
    ///
    /// Corresponds to `git init`'s `--object-format` option. If not given, the
    /// `git.object-hash` configuration determines the default value.
    #[arg(long, value_enum)]
    object_hash: Option<ObjectHash>,
}

pub async fn cmd_init(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &InitArgs,
) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation {
        return Err(cli_error("--no-integrate-operation is not respected"));
    }

    if command.global_args().ignore_working_copy {
        return Err(cli_error("--ignore-working-copy is not respected"));
    }

    if command.global_args().at_operation.is_some() {
        return Err(cli_error("--at-op is not respected"));
    }

    let cwd = command.cwd();
    let wc_path = cwd.join(&args.destination);
    if has_git_repository(&wc_path) {
        return Err(
            user_error("Cannot initialize kk in a directory containing .git.").hinted(
                "Run `kk migrate` to convert the Git repository in place, or use `kk clone` for a \
                 separate directory.",
            ),
        );
    }

    let object_hash = args.object_hash.map_or_else(
        || command.settings().get::<ObjectHash>("git.object-hash"),
        Result::Ok,
    )?;
    let wc_path = file_util::create_or_reuse_dir(&wc_path)
        .and_then(|_| dunce::canonicalize(wc_path))
        .map_err(|e| user_error_with_message("Failed to create workspace", e))?;
    let (settings, _) = command.settings_for_new_workspace(ui, &wc_path)?;
    Workspace::init_internal_git(
        &settings,
        &wc_path,
        WorkspaceName::DEFAULT,
        object_hash.into(),
    )
    .await?;

    let relative_wc_path = file_util::relative_path(cwd, &wc_path);
    writeln!(
        ui.status(),
        r#"Initialized repo in "{}""#,
        relative_wc_path.display()
    )?;
    Ok(())
}
