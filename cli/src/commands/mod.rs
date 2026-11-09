// Copyright 2020 The Jujutsu Authors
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

mod abandon;
mod absorb;
mod arrange;
#[cfg(feature = "bench")]
mod bench;
mod bisect;
mod bookmark;
#[cfg(feature = "git")]
mod bundle;
mod clean;
#[cfg(feature = "git")]
mod clone;
mod commit;
mod config;
mod converge;
mod debug;
mod describe;
mod diff;
mod diffedit;
mod duplicate;
mod edit;
mod evolog;
#[cfg(feature = "git")]
mod fetch;
mod file;
mod fix;
#[cfg(feature = "git")]
mod gerrit;
#[cfg(feature = "git")]
mod git_sync;
mod help;
#[cfg(feature = "git")]
mod init;
mod interdiff;
#[cfg(feature = "git")]
mod lfs;
mod log;
mod metaedit;
#[cfg(feature = "git")]
mod migrate;
mod new;
mod next;
mod operation;
mod parallelize;
mod prev;
#[cfg(feature = "git")]
mod push;
mod rebase;
mod redo;
#[cfg(feature = "git")]
mod remote;
#[cfg(all(feature = "git", any(target_os = "linux", target_os = "macos")))]
mod remote_build;
mod resolve;
mod restore;
mod revert;
mod root;
mod run;
#[cfg(feature = "git")]
mod shallow;
mod show;
mod sign;
mod simplify_parents;
mod sparse;
mod split;
mod squash;
mod squash_range;
mod status;
#[cfg(feature = "git")]
pub(crate) mod submodule;
mod tag;
mod undo;
mod unsign;
mod util;
mod version;
#[cfg(feature = "git")]
mod virtual_git;
mod workspace;

use std::fmt::Debug;

use clap::CommandFactory as _;
use clap::FromArgMatches as _;
use clap::Subcommand as _;
use clap::builder::Styles;
use clap::builder::styling::AnsiColor;
use clap_complete::engine::SubcommandCandidates;
use tracing::instrument;

use crate::cli_args::Args;
use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::complete;
use crate::ui::Ui;

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Yellow.on_default().bold())
    .usage(AnsiColor::Yellow.on_default().bold())
    .literal(AnsiColor::Green.on_default().bold())
    .placeholder(AnsiColor::Green.on_default());

#[derive(clap::Parser, Clone, Debug)]
#[command(styles = STYLES)]
#[command(disable_help_subcommand = true)]
#[command(after_long_help = help::show_keyword_hint_after_help())]
#[command(add = SubcommandCandidates::new(complete::aliases))]
// A repeated argument is accepted, and the last occurrence wins. This is a
// propagated setting, so it also applies to subcommands and to custom commands
// and global arguments registered by `CliRunner`. Arguments that can be
// specified multiple times, such as `--config`, keep all of their values.
#[command(args_override_self = true)]
enum Command {
    Abandon(abandon::AbandonArgs),
    Absorb(absorb::AbsorbArgs),
    Arrange(arrange::ArrangeArgs),
    #[cfg(feature = "bench")]
    #[command(subcommand)]
    Bench(bench::BenchCommand),
    #[command(subcommand)]
    Bisect(bisect::BisectCommand),
    #[command(subcommand)]
    Bookmark(bookmark::BookmarkCommand),
    #[cfg(feature = "git")]
    #[command(subcommand)]
    Bundle(bundle::BundleCommand),
    Clean(clean::CleanArgs),
    #[cfg(feature = "git")]
    Clone(clone::CloneArgs),
    Commit(commit::CommitArgs),
    #[command(subcommand)]
    Config(config::ConfigCommand),
    Converge(converge::ConvergeArgs),
    #[command(subcommand)]
    Debug(debug::DebugCommand),
    Describe(describe::DescribeArgs),
    Diff(diff::DiffArgs),
    Diffedit(diffedit::DiffeditArgs),
    Duplicate(duplicate::DuplicateArgs),
    Edit(edit::EditArgs),
    #[command(alias = "obslog", visible_alias = "evolution-log")]
    Evolog(evolog::EvologArgs),
    #[cfg(feature = "git")]
    Fetch(fetch::FetchArgs),
    #[command(subcommand)]
    File(file::FileCommand),
    Fix(fix::FixArgs),
    #[cfg(feature = "git")]
    #[command(subcommand)]
    Gerrit(gerrit::GerritCommand),
    Help(help::HelpArgs),
    #[cfg(feature = "git")]
    Init(init::InitArgs),
    Interdiff(interdiff::InterdiffArgs),
    #[cfg(feature = "git")]
    #[command(subcommand)]
    Lfs(lfs::LfsCommand),
    Log(log::LogArgs),
    Metaedit(metaedit::MetaeditArgs),
    #[cfg(feature = "git")]
    Migrate(migrate::MigrateArgs),
    New(new::NewArgs),
    Next(next::NextArgs),
    #[command(subcommand)]
    #[command(visible_alias = "op")]
    Operation(operation::OperationCommand),
    Parallelize(parallelize::ParallelizeArgs),
    Prev(prev::PrevArgs),
    #[cfg(feature = "git")]
    Push(push::PushArgs),
    Rebase(rebase::RebaseArgs),
    Redo(redo::RedoArgs),
    #[cfg(feature = "git")]
    #[command(subcommand)]
    Remote(remote::RemoteCommand),
    #[cfg(all(feature = "git", any(target_os = "linux", target_os = "macos")))]
    #[command(name = "rbuild")]
    RemoteBuild(kk_remote_build::RemoteBuildArgs),
    Resolve(resolve::ResolveArgs),
    Restore(restore::RestoreArgs),
    Revert(revert::RevertArgs),
    Root(root::RootArgs),
    Run(run::RunArgs),
    #[cfg(feature = "git")]
    Shallow(shallow::ShallowArgs),
    Show(show::ShowArgs),
    Sign(sign::SignArgs),
    SimplifyParents(simplify_parents::SimplifyParentsArgs),
    #[command(subcommand)]
    Sparse(sparse::SparseCommand),
    Split(split::SplitArgs),
    Squash(squash::SquashArgs),
    SquashRange(squash_range::SquashRangeArgs),
    Status(status::StatusArgs),
    #[cfg(feature = "git")]
    #[command(subcommand)]
    Submodule(submodule::SubmoduleCommand),
    #[cfg(feature = "git")]
    SyncFromGit(git_sync::FromArgs),
    #[cfg(feature = "git")]
    SyncToGit(git_sync::ToArgs),
    #[command(subcommand)]
    Tag(tag::TagCommand),
    Undo(undo::UndoArgs),
    Unsign(unsign::UnsignArgs),
    #[command(subcommand)]
    Util(util::UtilCommand),
    Version(version::VersionArgs),
    #[cfg(feature = "git")]
    #[command(subcommand)]
    VirtualGit(virtual_git::VirtualGitCommand),
    #[command(subcommand)]
    Workspace(workspace::WorkspaceCommand),
}

pub fn default_app() -> clap::Command {
    Command::augment_subcommands(Args::command())
}

#[instrument(skip_all)]
pub async fn run_command(ui: &mut Ui, command_helper: &CommandHelper) -> Result<(), CommandError> {
    let subcommand = Command::from_arg_matches(command_helper.matches()).unwrap();
    match &subcommand {
        Command::Abandon(args) => abandon::cmd_abandon(ui, command_helper, args).await,
        Command::Absorb(args) => absorb::cmd_absorb(ui, command_helper, args).await,
        #[cfg(feature = "bench")]
        Command::Bench(args) => bench::cmd_bench(ui, command_helper, args).await,
        Command::Bisect(args) => bisect::cmd_bisect(ui, command_helper, args).await,
        Command::Bookmark(args) => bookmark::cmd_bookmark(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Bundle(args) => bundle::cmd_bundle(ui, command_helper, args).await,
        Command::Clean(args) => clean::cmd_clean(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Clone(args) => clone::cmd_clone(ui, command_helper, args).await,
        Command::Commit(args) => commit::cmd_commit(ui, command_helper, args).await,
        Command::Config(args) => config::cmd_config(ui, command_helper, args).await,
        Command::Converge(args) => converge::cmd_converge(ui, command_helper, args).await,
        Command::Debug(args) => debug::cmd_debug(ui, command_helper, args).await,
        Command::Describe(args) => describe::cmd_describe(ui, command_helper, args).await,
        Command::Diff(args) => diff::cmd_diff(ui, command_helper, args).await,
        Command::Diffedit(args) => diffedit::cmd_diffedit(ui, command_helper, args).await,
        Command::Duplicate(args) => duplicate::cmd_duplicate(ui, command_helper, args).await,
        Command::Edit(args) => edit::cmd_edit(ui, command_helper, args).await,
        Command::Evolog(args) => evolog::cmd_evolog(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Fetch(args) => fetch::cmd_fetch(ui, command_helper, args).await,
        Command::File(args) => file::cmd_file(ui, command_helper, args).await,
        Command::Fix(args) => fix::cmd_fix(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Gerrit(sub_args) => gerrit::cmd_gerrit(ui, command_helper, sub_args).await,
        Command::Help(args) => help::cmd_help(ui, command_helper, args).await,
        Command::Arrange(args) => arrange::cmd_arrange(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Init(args) => init::cmd_init(ui, command_helper, args).await,
        Command::Interdiff(args) => interdiff::cmd_interdiff(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Lfs(args) => lfs::cmd_lfs(ui, command_helper, args).await,
        Command::Log(args) => log::cmd_log(ui, command_helper, args).await,
        Command::Metaedit(args) => metaedit::cmd_metaedit(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Migrate(args) => migrate::cmd_migrate(ui, command_helper, args).await,
        Command::New(args) => new::cmd_new(ui, command_helper, args).await,
        Command::Next(args) => next::cmd_next(ui, command_helper, args).await,
        Command::Operation(args) => operation::cmd_operation(ui, command_helper, args).await,
        Command::Parallelize(args) => parallelize::cmd_parallelize(ui, command_helper, args).await,
        Command::Prev(args) => prev::cmd_prev(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Push(args) => push::cmd_push(ui, command_helper, args).await,
        Command::Rebase(args) => rebase::cmd_rebase(ui, command_helper, args).await,
        Command::Redo(args) => redo::cmd_redo(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Remote(args) => remote::cmd_remote(ui, command_helper, args).await,
        #[cfg(all(feature = "git", any(target_os = "linux", target_os = "macos")))]
        Command::RemoteBuild(args) => remote_build::cmd_remote_build(ui, command_helper, args),
        Command::Resolve(args) => resolve::cmd_resolve(ui, command_helper, args).await,
        Command::Restore(args) => restore::cmd_restore(ui, command_helper, args).await,
        Command::Revert(args) => revert::cmd_revert(ui, command_helper, args).await,
        Command::Root(args) => root::cmd_root(ui, command_helper, args).await,
        Command::Run(args) => run::cmd_run(ui, command_helper, args).await,
        Command::SimplifyParents(args) => {
            simplify_parents::cmd_simplify_parents(ui, command_helper, args).await
        }
        #[cfg(feature = "git")]
        Command::Shallow(args) => shallow::cmd_shallow(ui, command_helper, args).await,
        Command::Show(args) => show::cmd_show(ui, command_helper, args).await,
        Command::Sign(args) => sign::cmd_sign(ui, command_helper, args).await,
        Command::Sparse(args) => sparse::cmd_sparse(ui, command_helper, args).await,
        Command::Split(args) => split::cmd_split(ui, command_helper, args).await,
        Command::Squash(args) => squash::cmd_squash(ui, command_helper, args).await,
        Command::SquashRange(args) => {
            squash_range::cmd_squash_range(ui, command_helper, args).await
        }
        Command::Status(args) => status::cmd_status(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::Submodule(args) => submodule::cmd_submodule(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::SyncFromGit(args) => git_sync::from_git(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::SyncToGit(args) => git_sync::to_git(ui, command_helper, args).await,
        #[cfg(feature = "git")]
        Command::VirtualGit(args) => virtual_git::run(ui, command_helper, args).await,
        Command::Tag(args) => tag::cmd_tag(ui, command_helper, args).await,
        Command::Undo(args) => undo::cmd_undo(ui, command_helper, args).await,
        Command::Unsign(args) => unsign::cmd_unsign(ui, command_helper, args).await,
        Command::Util(args) => util::cmd_util(ui, command_helper, args).await,
        Command::Version(args) => version::cmd_version(ui, command_helper, args).await,
        Command::Workspace(args) => workspace::cmd_workspace(ui, command_helper, args).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "git")]
    #[test]
    fn git_commands_are_top_level() {
        let app = default_app();
        for args in [
            vec!["kk", "clone", "source", "destination"],
            vec!["kk", "fetch", "--all-remotes"],
            vec!["kk", "init", "destination", "--object-hash", "sha256"],
            vec!["kk", "push", "--remote", "origin", "--bookmark", "main"],
            vec!["kk", "remote", "add", "origin", "source"],
        ] {
            assert!(app.clone().try_get_matches_from(&args).is_ok(), "{args:?}");
        }

        let remote = app.find_subcommand("remote").unwrap();
        assert_eq!(
            remote
                .get_subcommands()
                .map(|cmd| cmd.get_name())
                .collect::<Vec<_>>(),
            ["add", "list", "remove", "rename", "set-url"]
        );
        assert!(app.find_subcommand("root").is_some());
    }

    #[test]
    fn git_command_group_is_removed() {
        let app = default_app();
        assert!(app.find_subcommand("git").is_none());
        for command in [
            "clone", "fetch", "init", "push", "remote", "import", "export", "root",
        ] {
            let error = app
                .clone()
                .try_get_matches_from(["kk", "git", command])
                .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidSubcommand);
        }
    }

    #[test]
    fn verify_app() {
        default_app().debug_assert();
    }
}
