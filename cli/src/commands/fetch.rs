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
use std::collections::HashSet;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use clap_complete::ArgValueCandidates;
use itertools::Itertools as _;
use jj_lib::bundle::snapshot;
use jj_lib::config::ConfigGetResultExt as _;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::git;
use jj_lib::git::GitFetch;
use jj_lib::git::GitFetchDepth;
use jj_lib::git::GitFetchRefExpression;
use jj_lib::git::GitSettings;
use jj_lib::git::IgnoredRefspec;
use jj_lib::git::IgnoredRefspecs;
use jj_lib::git::get_git_backend;
use jj_lib::git::load_default_fetch_bookmarks;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RemoteName;
use jj_lib::ref_name::RemoteNameBuf;
use jj_lib::repo::Repo as _;
use jj_lib::shallow;
use jj_lib::shallow::RestoreBaseline;
use jj_lib::str_util::StringExpression;

use crate::cleanup_guard::CleanupGuard;
use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::WorkspaceCommandTransaction;
use crate::command_error::CommandError;
use crate::command_error::cli_error;
use crate::command_error::user_error;
use crate::complete;
use crate::git_util::GitSubprocessUi;
use crate::git_util::get_single_remote;
use crate::git_util::load_git_import_options;
use crate::git_util::print_git_import_stats;
use crate::revset_util::parse_remote_fetch_bookmarks;
use crate::revset_util::parse_remote_fetch_tags;
use crate::revset_util::parse_union_name_patterns;
use crate::time_util::parse_date_argument;
use crate::ui::Ui;

/// Fetch from a Git remote
///
/// If no remotes are specified, fetches the remotes specified by the
/// `git.fetch` setting. If that is not configured and there are multiple
/// remotes, the remote named "origin" will be used.
///
/// In a shallow repository, ordinary fetch defaults to `--tracked`. Use
/// `-b` or `-t` to select other refs. Fetch keeps paths to existing history
/// and takes only the tip snapshot of a disconnected ref.
///
/// Otherwise, without branch or tag arguments, fetch uses the
/// `remotes.<name>.fetch-bookmarks` and `fetch-tags` settings. Without
/// `fetch-bookmarks`, it reads the default refspecs from Git configuration.
///
/// Commits that are no longer reachable from any branch on the remote will be
/// considered abandoned by the remote, and will be abandoned in the local repo
/// to match the remote. Set `git.abandon-unreachable-commits` to `false` to
/// disable this behavior.
///
/// If a working-copy commit gets abandoned, it will be given a new, empty
/// commit. This is true in general; it is not specific to this command.
#[derive(clap::Args, Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
#[command(group(clap::ArgGroup::new("specific").multiple(true)))]
pub struct FetchArgs {
    /// Name of the branch to fetch (can be repeated)
    ///
    /// By default, the specified pattern matches branch names with glob syntax,
    /// but only `*` is expanded. Other wildcard characters such as `?` are
    /// *not* supported. Patterns can be repeated or combined with [logical
    /// operators] to specify multiple branches, but only union and negative
    /// intersection are supported.
    ///
    /// Examples: `push-*`, `(push-* | foo/*) ~ foo/unwanted`
    ///
    /// [logical operators]:
    ///     https://docs.jj-vcs.dev/latest/revsets/#string-patterns
    #[arg(
        long = "branch",
        short,
        alias = "bookmark",
        group = "specific",
        value_name = "BRANCH"
    )]
    #[arg(add = ArgValueCandidates::new(complete::bookmarks))]
    branches: Option<Vec<String>>,

    /// Fetch only some of the tags (can be repeated)
    ///
    /// By default, the specified pattern matches tag names with glob syntax,
    /// but only `*` is expanded. Other wildcard characters such as `?` are
    /// *not* supported. Patterns can be repeated or combined with [logical
    /// operators] to specify multiple tags, but only union and negative
    /// intersection are supported.
    ///
    /// [logical operators]:
    ///     https://docs.jj-vcs.dev/latest/revsets/#string-patterns
    #[arg(long = "tag", short, group = "specific", value_name = "TAG")]
    #[arg(add = ArgValueCandidates::new(complete::tags))]
    tags: Option<Vec<String>>,

    /// Fetch only tracked bookmarks and tags
    ///
    /// This fetches only bookmarks and tags that are already tracked from the
    /// specified remote(s).
    #[arg(long, conflicts_with = "specific")]
    tracked: bool,

    /// The remote to fetch from (only named remotes are supported, can be
    /// repeated)
    ///
    /// By default, the specified pattern matches remote names with glob syntax,
    /// e.g. `--remote '*'`. You can also use other [string pattern syntax].
    ///
    /// [string pattern syntax]:
    ///     https://docs.jj-vcs.dev/latest/revsets/#string-patterns
    #[arg(long = "remote", value_name = "REMOTE")]
    #[arg(add = ArgValueCandidates::new(complete::git_remotes))]
    remotes: Option<Vec<String>>,

    /// Fetch from all remotes
    #[arg(long, conflicts_with = "remotes")]
    all_remotes: bool,

    /// Restore the history available on the remote
    ///
    /// Restores history removed by `kk shallow`. A shallow remote may leave
    /// some history unavailable. A successful restore without `--since`
    /// exits shallow mode when no boundaries remain.
    #[arg(long)]
    unshallow: bool,

    /// Restore history since this date (for example, "7 days ago")
    ///
    /// Requires --unshallow. Uses committer timestamps and the local time zone.
    /// Preserves existing older history. Without this option, --unshallow
    /// restores all history available on the selected remotes.
    #[arg(long, requires = "unshallow", value_name = "DATE")]
    #[serde(default)]
    since: Option<String>,

    /// Fetch only the selected target's complete snapshot
    #[arg(long, conflicts_with_all = ["depth", "unshallow", "since", "tracked", "tags", "all_remotes"])]
    #[serde(default)]
    snapshot: bool,

    /// Fetch an exact Git commit ID (can be repeated)
    #[arg(long = "commit", value_name = "FULL_ID", conflicts_with_all = ["branches", "tags", "tracked", "unshallow", "since", "all_remotes"])]
    #[serde(default)]
    commits: Vec<String>,

    /// Fetch this many ancestor layers, including the target itself
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..), conflicts_with_all = ["unshallow", "since", "tracked", "tags", "all_remotes"])]
    #[serde(default)]
    depth: Option<u32>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct UnshallowJournal {
    args: FetchArgs,
    since: Option<i64>,
    baseline: Option<RestoreBaseline>,
}

impl UnshallowJournal {
    fn save(&self, path: &Path) -> Result<(), CommandError> {
        shallow::atomic_write(path, &serde_json::to_vec(self).map_err(user_error)?)?;
        Ok(())
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct FilteredJournal {
    args: FetchArgs,
    update: git::FilteredFetch,
}

async fn resume_filtered_fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FetchArgs,
    path: &Path,
) -> Result<(), CommandError> {
    command.lock_fetch_maintenance(command.workspace_loader()?.repo_path())?;
    let journal: FilteredJournal = serde_json::from_slice(&fs::read(path)?).map_err(user_error)?;
    if &journal.args != args {
        return Err(user_error(
            "Interrupted shallow fetch. Retry with the original arguments.",
        ));
    }
    let workspace = command.load_workspace()?;
    let settings = GitSettings::from_settings(workspace.settings())?;
    let backend = get_git_backend(workspace.repo_loader().store())?;
    if journal
        .update
        .apply(backend, settings.to_subprocess_options())?
    {
        reindex_unshallow(command)?;
    }
    let mut helper = command.workspace_helper_no_snapshot(ui).await?;
    let mut tx = helper.start_transaction();
    let options = load_git_import_options(ui, &settings, &tx.settings().remote_settings()?)?;
    let stats = git::import_some_refs(tx.repo_mut(), &options, |kind, symbol| {
        journal.update.matches(kind, symbol)
    })
    .await?;
    print_git_import_stats(ui, &tx, &stats)?;
    tx.finish(ui, "resume shallow fetch").await?;
    command.publish_repository_metadata()?;
    fs::remove_file(path)?;
    Ok(())
}

// The signal handler exits without unwinding. Give it ownership of the
// temporary directory before copying Git configuration or starting Git.
fn download_directory(parent: Option<&Path>) -> io::Result<(PathBuf, CleanupGuard)> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("fetch-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let directory = match parent {
        Some(parent) => builder.tempdir_in(parent)?,
        None => builder.tempdir()?,
    };
    let path = directory.path().to_owned();
    Ok((path, CleanupGuard::new(move || drop(directory))))
}

#[tracing::instrument(skip_all)]
pub async fn cmd_fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FetchArgs,
) -> Result<(), CommandError> {
    if (args.unshallow || args.snapshot || args.depth.is_some() || !args.commits.is_empty())
        && command.global_args().no_integrate_operation
    {
        // TODO: Remove this restriction by fetching remote refs in memory or
        // into a temporary namespace.
        return Err(cli_error("--no-integrate-operation is not respected"));
    }
    if args.snapshot || args.depth.is_some() || !args.commits.is_empty() {
        return fetch_partial(ui, command, args).await;
    }
    let checkpoint = command
        .workspace_loader()?
        .repo_path()
        .join("shallow-fetch-journal");
    if checkpoint.try_exists()? {
        return resume_filtered_fetch(ui, command, args, &checkpoint).await;
    }
    let mut restoration = if args.unshallow {
        Some(prepare_unshallow(command, args)?)
    } else {
        None
    };
    let mut workspace_command = command.workspace_helper(ui).await?;
    let remote_expr = if args.all_remotes {
        StringExpression::all()
    } else if let Some(remotes) = &args.remotes {
        parse_union_name_patterns(ui, remotes)?
    } else {
        get_default_fetch_remotes(ui, &workspace_command)?
    };
    let remote_matcher = remote_expr.to_matcher();

    let all_remotes = git::get_all_remote_names(workspace_command.repo().store())?;
    let matching_remotes: Vec<&RemoteName> = all_remotes
        .iter()
        .filter(|r| remote_matcher.is_match(r.as_str()))
        .map(AsRef::as_ref)
        .collect();
    let mut unmatched_remotes = remote_expr
        .exact_strings()
        .map(RemoteName::new)
        // do linear search. all_remotes should be small.
        .filter(|&name| all_remotes.iter().all(|r| r != name))
        .peekable();
    if unmatched_remotes.peek().is_some() {
        writeln!(
            ui.warning_default(),
            "No matching remotes for names: {}",
            unmatched_remotes.map(|name| name.as_symbol()).join(", ")
        )?;
    }
    if matching_remotes.is_empty() {
        return Err(user_error("No git remotes to fetch from"));
    }

    let shallow_mode = get_git_backend(workspace_command.repo().store())?.shallow_mode()?;
    let mut tx = workspace_command.start_transaction();
    let remote_settings = tx.settings().remote_settings()?;

    let is_specific = args.branches.is_some() || args.tags.is_some();
    let common_bookmark_expr = match &args.branches {
        Some(texts) => Some(parse_union_name_patterns(ui, texts)?),
        None => is_specific.then(StringExpression::none),
    };
    let common_tag_expr = match &args.tags {
        Some(texts) => Some(parse_union_name_patterns(ui, texts)?),
        None => is_specific.then(StringExpression::none),
    };
    let mut remote_ref_exprs = Vec::with_capacity(matching_remotes.len());
    let tracked_only = args.tracked || (shallow_mode && !is_specific && !args.unshallow);
    let tracked_refs = |view: &jj_lib::view::View, remote: &RemoteName| {
        let bookmarks = view
            .local_remote_bookmarks(remote)
            .filter(|(_, targets)| targets.remote_ref.is_tracked())
            .map(|(name, _)| name.to_owned())
            .collect_vec();
        let tags = view
            .local_remote_tags(remote)
            .filter(|(_, targets)| targets.remote_ref.is_tracked())
            .map(|(name, _)| name.to_owned())
            .collect_vec();
        (bookmarks, tags)
    };
    let mut tracked = Vec::new();
    if tracked_only {
        for &remote in &matching_remotes {
            let (bookmarks, tags) = tracked_refs(tx.repo().view(), remote);
            if shallow_mode && !args.unshallow && bookmarks.is_empty() && tags.is_empty() {
                continue;
            }
            let bookmark = StringExpression::union_all(
                bookmarks
                    .iter()
                    .map(|name| StringExpression::exact(name.as_str()))
                    .collect(),
            );
            let tag = StringExpression::union_all(
                tags.iter()
                    .map(|name| StringExpression::exact(name.as_str()))
                    .collect(),
            );
            tracked.push((remote, (bookmarks, tags)));
            let ref_expr = GitFetchRefExpression { bookmark, tag };
            remote_ref_exprs.push((remote, ref_expr));
        }
    } else {
        let git_repo = get_git_backend(tx.repo_mut().store())?.git_repo();
        for &remote in &matching_remotes {
            let bookmark = if let Some(expr) = &common_bookmark_expr {
                expr.clone()
            } else if let Some(expr) = parse_remote_fetch_bookmarks(ui, &remote_settings, remote)? {
                expr
            } else {
                let (ignored, expr) = load_default_fetch_bookmarks(remote, &git_repo)?;
                warn_ignored_refspecs(ui, remote, ignored)?;
                expr
            };
            let tag = if let Some(expr) = &common_tag_expr {
                expr.clone()
            } else if let Some(expr) = parse_remote_fetch_tags(ui, &remote_settings, remote)? {
                expr
            } else {
                StringExpression::all()
            };
            let ref_expr = GitFetchRefExpression { bookmark, tag };
            remote_ref_exprs.push((remote, ref_expr));
        }
    }

    if remote_ref_exprs.is_empty() {
        return Ok(());
    }
    let git_settings = GitSettings::from_settings(tx.settings())?;
    let import_options = load_git_import_options(ui, &git_settings, &remote_settings)?;
    let shallow_path = get_git_backend(tx.repo().store())?
        .git_repo_path()
        .join("shallow");
    let resuming = restoration.as_ref().is_some_and(|(path, _)| path.exists());
    let old_boundaries = if let Some((path, journal)) = &mut restoration {
        let boundaries = read_boundaries(&shallow_path)?;
        if journal.since.is_some() && journal.baseline.is_none() {
            journal.baseline = Some(RestoreBaseline::capture(tx.base_repo())?);
        }
        journal.save(path)?;
        Some(boundaries)
    } else {
        None
    };
    let store = tx.repo().store().clone();
    let backend = get_git_backend(&store)?;
    let generation = backend.history_graph()?.map(|graph| graph.generation);
    let mut git_fetch = GitFetch::new(
        tx.repo_mut(),
        git_settings.to_subprocess_options(),
        &import_options,
    )?;

    // A normal transfer only reads existing objects. Keep shared maintenance
    // against GC, but publish the snapshot and release the owner command lock.
    let staging = if args.unshallow {
        None
    } else {
        let (path, cleanup) = download_directory(Some(backend.git_repo_path()))?;
        let staging = git_fetch.stage(path)?;
        command.finish_workspace_read_preparation()?;
        Some((staging, cleanup))
    };

    let remote_names = matching_remotes
        .iter()
        .map(|name| name.as_symbol())
        .join(", ");
    writeln!(
        ui.progress_status(),
        "Fetching from Git remotes: {remote_names}"
    )?;

    for (remote, ref_expr) in &remote_ref_exprs {
        let mut callback = GitSubprocessUi::new(ui);
        let depth = restoration
            .as_ref()
            .map(|(_, journal)| match journal.since {
                Some(since) => GitFetchDepth::UnshallowSince(
                    since.div_euclid(1000) + i64::from(since.rem_euclid(1000) != 0),
                ),
                None => GitFetchDepth::Unshallow,
            });
        // Some servers omit newly requested tips from the pack when negotiating
        // full history. Fetch the same refs at the current depth before deepening.
        let fetch_tips =
            matches!(depth, Some(GitFetchDepth::Unshallow)) && shallow_path.try_exists()?;
        let _fetch = ui.progress().stage("Fetching Git objects");
        let result = if fetch_tips {
            git_fetch.fetch(remote, ref_expr, &mut callback, None)
        } else {
            Ok(())
        }
        .and_then(|()| git_fetch.fetch(remote, ref_expr, &mut callback, depth));
        if let Some((path, journal)) = &mut restoration
            && let Some(baseline) = &mut journal.baseline
        {
            baseline.preserve(backend)?;
            if result.is_ok() {
                baseline.advance(backend)?;
                journal.save(path)?;
            }
        }
        if let Err(err) = result {
            // Even with identical boundaries, an earlier stage or remote may have
            // published native refs that the kk transaction still needs to import.
            if let (Some((path, _)), Some(before)) = (&restoration, &old_boundaries)
                && !resuming
                && *before == read_boundaries(&shallow_path)?
                && !remote_ref_exprs.iter().any(|(remote, expr)| {
                    git_fetch.has_unimported_refs(remote, expr).unwrap_or(true)
                })
            {
                fs::remove_file(path)?;
            }
            return Err(err.into());
        }
    }

    let advertised_bookmarks = git_fetch.advertised_bookmarks().clone();
    let mut pending_import = git_fetch.into_import();
    drop(tx);
    // Serialize only the local part of concurrent fetches, across workspaces.
    // Always reload the operation and owner view after releasing the workspace:
    // e.g. a rebase may have changed both the head and the checkout meanwhile.
    let _publication = if let Some((staging, _cleanup)) = staging {
        let repository = command.workspace_loader()?.repo_path();
        // For complete histories, keep GC excluded continuously across reopen.
        let retained = if shallow_mode {
            None
        } else {
            Some(command.retain_repository_locks()?)
        };
        command.finish_repository_phase()?;
        let waiting = ui.progress().stage("Waiting for fetch publication lock");
        let guard = jj_lib::lock::FileLock::lock(repository.join("fetch-publication.lock"))
            .map_err(user_error)?;
        if shallow_mode {
            command.lock_fetch_maintenance(repository)?;
        } else {
            command.lock_repository(repository)?;
        }
        drop(waiting);
        let _publish = ui.progress().stage("Publishing fetched references");
        drop(retained);
        workspace_command = command.workspace_helper_no_snapshot(ui).await?;
        let fresh = get_git_backend(workspace_command.repo().store())?;
        if shallow_mode != fresh.shallow_mode()?
            || generation != fresh.history_graph()?.map(|graph| graph.generation)
        {
            return Err(user_error("History changed during fetch. Retry the fetch."));
        }
        if checkpoint.try_exists()? {
            return Err(user_error(
                "Interrupted shallow fetch. Retry the original fetch.",
            ));
        }
        if shallow_mode {
            if tracked.iter().any(|(remote, names)| {
                tracked_refs(workspace_command.repo().view(), remote) != *names
            }) {
                return Err(user_error(
                    "Tracked refs changed during fetch. Retry the fetch.",
                ));
            }
            let update = staging
                .filter(workspace_command.repo(), &pending_import)
                .await
                .map_err(user_error)?;
            let journal = FilteredJournal {
                args: args.clone(),
                update,
            };
            shallow::atomic_write(
                &checkpoint,
                &serde_json::to_vec(&journal).map_err(user_error)?,
            )?;
            if journal
                .update
                .apply(fresh, git_settings.to_subprocess_options())?
            {
                reindex_unshallow(command)?;
                workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            }
        } else {
            staging.publish(&fresh.git_repo(), &pending_import)?;
        }
        Some(guard)
    } else {
        None
    };
    if let Some((_, journal)) = &restoration {
        let _restore = ui
            .progress()
            .stage("Restoring history and rebuilding indexes");
        if args.unshallow && args.since.is_none() {
            shallow::reconnect_complete_boundaries(backend)?;
        }
        let after = read_boundaries(&shallow_path)?;
        if old_boundaries
            .as_ref()
            .is_some_and(|before| *before != after)
        {
            reindex_unshallow(command)?;
        }
        // Reopen even when no boundary changed: a previous interrupted attempt
        // may already have restored the objects and updated the shallow file.
        workspace_command = command.workspace_helper_no_snapshot(ui).await?;
        let backend = get_git_backend(workspace_command.repo().store())?;
        let mut state = backend.history_state()?.clone();
        let heads = journal.baseline.as_ref().map(RestoreBaseline::heads);
        if state.reconcile_with_heads(backend, heads)? {
            // Invalidate the old projection before publishing newly traversable edges.
            reindex_unshallow(command)?;
            state.write_git_boundaries(backend.git_repo_path())?;
            backend.save_history_state(&state)?;
            workspace_command = command.workspace_helper_no_snapshot(ui).await?;
        }
        if !after.is_empty() && args.since.is_some() {
            writeln!(
                ui.status(),
                "Some history remains shallow after date-limited restoration."
            )?;
        } else if args.unshallow && !after.is_empty() {
            writeln!(
                ui.warning_default(),
                "Some history remains shallow; the selected remotes did not provide all ancestors."
            )?;
        }
    }
    let current = get_git_backend(workspace_command.repo().store())?;
    if args.unshallow && args.since.is_none() {
        let incomplete = !current.shallow_boundary_ids()?.is_empty()
            || current
                .history_graph()?
                .is_some_and(|graph| !graph.missing.is_empty());
        current.set_shallow_mode(incomplete)?;
    } else if args.unshallow && (shallow_mode || current.shallow_mode()?) {
        current.set_shallow_mode(true)?;
    }
    tx = workspace_command.start_transaction();
    let _import = ui.progress().stage("Importing Git references");
    let import_stats = pending_import
        .import_refs(tx.repo_mut(), &import_options)
        .await?;
    print_git_import_stats(ui, &tx, &import_stats)?;

    if let Some(bookmark_expr) = &common_bookmark_expr {
        warn_if_branches_not_found(
            ui,
            &tx,
            bookmark_expr,
            &matching_remotes,
            &advertised_bookmarks,
        )?;
    }
    // TODO: warn_if_tags_not_found()
    tx.finish(ui, format!("fetch from git remote(s) {remote_names}"))
        .await?;
    command.publish_repository_metadata()?;
    if shallow_mode && !args.unshallow {
        fs::remove_file(checkpoint)?;
    }
    if let Some((path, _)) = restoration {
        // Only remove the recovery marker after publishing the reconciled graph.
        fs::remove_file(path)?;
    }
    Ok(())
}

async fn fetch_partial(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FetchArgs,
) -> Result<(), CommandError> {
    if command.global_args().at_operation.is_some() || command.global_args().ignore_working_copy {
        return Err(user_error(
            "Partial fetch requires the current repository operation",
        ));
    }
    let request = serde_json::to_value(args).map_err(user_error)?;
    let repository = command.workspace_loader()?.repo_path();
    command.lock_repository(repository)?;
    if snapshot::verify_import_request(repository, Some(&request)).map_err(user_error)? {
        command.finish_repository_phase()?;
        command.lock_fetch_maintenance(repository)?;
        if snapshot::verify_import_request(repository, Some(&request)).map_err(user_error)? {
            let _progress = ui.progress().stage("Resuming snapshot publication");
            let workspace = command.load_workspace_for_fetch_recovery()?;
            if snapshot::recover_boundaries(repository, workspace.repo_loader())
                .map_err(user_error)?
            {
                let workspace = command.load_workspace_for_fetch_recovery()?;
                let repo = workspace.repo_loader().load_at_head(None).await?;
                snapshot::publish(repository, &repo)
                    .await
                    .map_err(user_error)?;
            }
            writeln!(ui.status(), "Resumed partial history publication.")?;
            return Ok(());
        }
    }
    let helper = command.workspace_helper_no_snapshot(ui).await?;
    let expr = if let Some(remotes) = &args.remotes {
        parse_union_name_patterns(ui, remotes)?
    } else {
        get_default_fetch_remotes(ui, &helper)?
    };
    let matcher = expr.to_matcher();
    let remotes: Vec<_> = git::get_all_remote_names(helper.repo().store())?
        .into_iter()
        .filter(|remote| matcher.is_match(remote.as_str()))
        .collect();
    let [remote] = remotes.as_slice() else {
        return Err(user_error("Partial fetch requires exactly one remote"));
    };
    let branch = match args.branches.as_deref() {
        Some([branch]) => {
            let expr = parse_union_name_patterns(ui, [branch])?;
            let StringExpression::Pattern(pattern) = expr else {
                return Err(user_error("Partial fetch requires one exact branch name"));
            };
            let Some(exact) = pattern.as_exact() else {
                return Err(user_error("Partial fetch requires one exact branch name"));
            };
            Some(exact.to_owned())
        }
        None if !args.commits.is_empty() => None,
        _ => {
            return Err(user_error(
                "Partial fetch requires one exact branch or --commit",
            ));
        }
    };
    let options = GitSettings::from_settings(helper.settings())?.to_subprocess_options();
    let (path, _cleanup) = download_directory(None)?;
    let prepared = snapshot::prepare_fetch(helper.repo(), remote, branch.as_deref(), options, path)
        .map_err(user_error)?;
    drop(helper);
    command.finish_repository_phase()?;
    let download = snapshot::download_fetch(prepared, &args.commits, args.depth.unwrap_or(1))
        .map_err(user_error)?;

    command.lock_fetch_maintenance(repository)?;
    if snapshot::verify_import_request(repository, Some(&request)).map_err(user_error)? {
        return Err(user_error(
            "Interrupted history import. Retry the fetch to resume.",
        ));
    }
    let helper = command.workspace_helper_no_snapshot(ui).await?;
    let staging = ui.progress().stage("Staging snapshots");
    snapshot::stage_fetch(helper.repo(), download, request)
        .await
        .map_err(user_error)?;
    snapshot::recover_boundaries(repository, helper.repo().loader()).map_err(user_error)?;
    drop(helper);
    let workspace = command.load_workspace_for_fetch_recovery()?;
    let repo = workspace.repo_loader().load_at_head(None).await?;
    drop(staging);
    let _publish = ui.progress().stage("Publishing snapshots");
    let result = snapshot::publish(repository, &repo)
        .await
        .map_err(user_error)?;
    writeln!(ui.status(), "Fetched {} snapshots.", result.commits)?;
    Ok(())
}

fn read_boundaries(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn prepare_unshallow(
    command: &CommandHelper,
    args: &FetchArgs,
) -> Result<(PathBuf, UnshallowJournal), CommandError> {
    let workspace = command.load_workspace()?;
    // Check support before fetching or publishing a recovery record.
    workspace
        .repo_loader()
        .index_store()
        .downcast_ref::<DefaultIndexStore>()
        .ok_or_else(|| user_error("Unshallow requires the default index store"))?;
    let path = workspace.repo_path().join("unshallow-journal");
    let journal = match fs::read(&path) {
        Ok(bytes) => {
            let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(user_error)?;
            let interrupted: UnshallowJournal = if value.get("args").is_some() {
                serde_json::from_value(value).map_err(user_error)?
            } else {
                // Older versions recorded only the arguments for full restoration.
                UnshallowJournal {
                    args: serde_json::from_value(value).map_err(user_error)?,
                    since: None,
                    baseline: None,
                }
            };
            if interrupted.args != *args {
                return Err(user_error(
                    "Interrupted history restoration; repeat the original fetch selection",
                )
                .hinted(
                    "Use the same remote, branch, tag, --tracked, and --since options with \
                     --unshallow.",
                ));
            }
            if interrupted.args.since.is_some() != interrupted.since.is_some()
                || interrupted.since.is_some() != interrupted.baseline.is_some()
            {
                return Err(user_error("Invalid interrupted history restoration record"));
            }
            if let Some(baseline) = &interrupted.baseline {
                baseline.preserve(get_git_backend(workspace.repo_loader().store())?)?;
            }
            // A killed subprocess can leave new boundaries with old indices.
            // Invalidate them before loading any operation or snapshotting files.
            reindex_unshallow(command)?;
            interrupted
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => UnshallowJournal {
            args: args.clone(),
            since: args
                .since
                .as_deref()
                .map(|value| parse_date_argument(value, command.settings()))
                .transpose()?,
            baseline: None,
        },
        Err(err) => return Err(err.into()),
    };
    Ok((path, journal))
}

fn reindex_unshallow(command: &CommandHelper) -> Result<(), CommandError> {
    let workspace = command.load_workspace()?;
    workspace
        .repo_loader()
        .index_store()
        .downcast_ref::<DefaultIndexStore>()
        .ok_or_else(|| user_error("Unshallow requires the default index store"))?
        .reinit()
        .map_err(user_error)?;
    Ok(())
}

const DEFAULT_REMOTE: &RemoteName = RemoteName::new("origin");

pub(super) fn get_default_fetch_remotes(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
) -> Result<StringExpression, CommandError> {
    get_default_fetch_remotes_for_store(
        ui,
        workspace_command.settings(),
        workspace_command.repo().store(),
    )
}

pub(super) fn get_default_fetch_remotes_for_store(
    ui: &Ui,
    settings: &jj_lib::settings::UserSettings,
    store: &jj_lib::store::Store,
) -> Result<StringExpression, CommandError> {
    const KEY: &str = "git.fetch";
    if let Ok(remotes) = settings.get::<Vec<String>>(KEY) {
        parse_union_name_patterns(ui, &remotes)
    } else if let Some(remote) = settings.get_string(KEY).optional()? {
        parse_union_name_patterns(ui, [&remote])
    } else if let Some(remote) = get_single_remote(store)? {
        // if nothing was explicitly configured, try to guess
        if remote != DEFAULT_REMOTE {
            writeln!(
                ui.hint_default(),
                "Fetching from the only existing remote: {remote}",
                remote = remote.as_symbol()
            )?;
        }
        Ok(StringExpression::exact(remote))
    } else {
        Ok(StringExpression::exact(DEFAULT_REMOTE))
    }
}

fn warn_if_branches_not_found(
    ui: &mut Ui,
    tx: &WorkspaceCommandTransaction,
    bookmark_expr: &StringExpression,
    remotes: &[&RemoteName],
    advertised_bookmarks: &HashSet<(RemoteNameBuf, String)>,
) -> io::Result<()> {
    let bookmark_matcher = bookmark_expr.to_matcher();
    let mut missing_branches = bookmark_expr
        .exact_strings()
        .filter(|name| bookmark_matcher.is_match(name)) // exclude negative patterns
        .map(RefName::new)
        .filter(|name| {
            remotes.iter().all(|&remote| {
                let symbol = name.to_remote_symbol(remote);
                let view = tx.repo().view();
                let base_view = tx.base_repo().view();
                !advertised_bookmarks.contains(&(remote.to_owned(), name.as_str().to_owned()))
                    && view.get_remote_bookmark(symbol).is_absent()
                    && base_view.get_remote_bookmark(symbol).is_absent()
            })
        })
        .peekable();
    if missing_branches.peek().is_none() {
        return Ok(());
    }
    writeln!(
        ui.warning_default(),
        "No matching branches found on any specified/configured remote: {}",
        missing_branches.map(|name| name.as_symbol()).join(", ")
    )
}

fn warn_ignored_refspecs(
    ui: &Ui,
    remote_name: &RemoteName,
    IgnoredRefspecs(ignored_refspecs): IgnoredRefspecs,
) -> Result<(), CommandError> {
    let remote_name = remote_name.as_symbol();
    for IgnoredRefspec { refspec, reason } in ignored_refspecs {
        writeln!(
            ui.warning_default(),
            "Ignored refspec `{refspec}` from `{remote_name}`: {reason}",
        )?;
    }

    Ok(())
}
