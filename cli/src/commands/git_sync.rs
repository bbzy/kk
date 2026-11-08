// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

use std::io::Write as _;

use futures::TryStreamExt as _;
use jj_lib::git_sync::Policy;
use jj_lib::git_sync::References;
use jj_lib::git_sync::{self};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::Repo as _;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

#[derive(clap::Args, Clone, Debug)]
pub struct Common {
    /// Synchronize local tags.
    #[arg(long)]
    tags: bool,
    /// Allow overwriting selected references.
    #[arg(long)]
    force: bool,
    /// Allow overwriting selected tags.
    #[arg(long, requires = "tags")]
    force_tags: bool,
    /// Delete destination-only references of selected types.
    #[arg(long)]
    delete: bool,
    /// Delete destination-only tags.
    #[arg(long, requires = "tags")]
    delete_tags: bool,
}

/// Export local commits and explicitly selected references to Git, without checkout.
#[derive(clap::Args, Clone, Debug)]
pub struct ToArgs {
    /// Exact kk commit selection.
    #[arg(value_name = "REVSET")]
    revision: Option<RevisionArg>,
    /// Synchronize local bookmarks as Git branches.
    #[arg(long)]
    bookmarks: bool,
    /// Allow overwriting selected bookmarks.
    #[arg(long, requires = "bookmarks")]
    force_bookmarks: bool,
    /// Delete Git branches absent from kk.
    #[arg(long, requires = "bookmarks")]
    delete_bookmarks: bool,
    #[command(flatten)]
    common: Common,
}

/// Import local Git commits and explicitly selected references, without checkout.
#[derive(clap::Args, Clone, Debug)]
pub struct FromArgs {
    /// Git revision or revision range.
    #[arg(value_name = "REVISIONS")]
    revision: Option<String>,
    /// Synchronize local Git branches as bookmarks.
    #[arg(long)]
    branches: bool,
    /// Allow overwriting selected branches.
    #[arg(long, requires = "branches")]
    force_branches: bool,
    /// Delete kk bookmarks absent from Git.
    #[arg(long, requires = "branches")]
    delete_branches: bool,
    #[command(flatten)]
    common: Common,
}

fn policy(
    common: &Common,
    branches: bool,
    force: bool,
    delete: bool,
    revision: bool,
) -> Result<Policy, CommandError> {
    if !revision && !branches && !common.tags {
        return Err(user_error(
            "Select commits or reference types to synchronize",
        ));
    }
    if (common.force || common.delete) && !branches && !common.tags {
        return Err(user_error(
            "--force and --delete require a reference selection",
        ));
    }
    Ok(Policy {
        branches,
        tags: common.tags,
        force_branches: force || common.force,
        force_tags: common.force_tags || common.force,
        delete_branches: branches && (delete || common.delete),
        delete_tags: common.tags && (common.delete_tags || common.delete),
    })
}

fn kk_refs(repo: &dyn jj_lib::repo::Repo, policy: Policy) -> Result<References, CommandError> {
    let mut refs = References::new();
    for (prefix, entries) in [
        (
            "refs/heads/",
            if policy.branches {
                repo.view().local_bookmarks().collect::<Vec<_>>()
            } else {
                vec![]
            },
        ),
        (
            "refs/tags/",
            if policy.tags {
                repo.view().local_tags().collect::<Vec<_>>()
            } else {
                vec![]
            },
        ),
    ] {
        for (name, target) in entries {
            if target.is_absent() {
                continue;
            }
            let id = target
                .as_normal()
                .ok_or_else(|| user_error(format!("Conflicted reference: {}", name.as_str())))?;
            if id == repo.store().root_commit_id() {
                return Err(user_error("Cannot synchronize a reference to the kk root"));
            }
            refs.insert(format!("{prefix}{}", name.as_str()), id.hex());
        }
    }
    Ok(refs)
}

pub async fn to_git(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ToArgs,
) -> Result<(), CommandError> {
    let policy = policy(
        &args.common,
        args.bookmarks,
        args.force_bookmarks,
        args.delete_bookmarks,
        args.revision.is_some(),
    )?;
    let helper = command.workspace_helper_no_snapshot(ui).await?;
    let repo = helper.repo();
    let path = helper.workspace_root().join(".git");
    let destination = gix::open(&path).map_err(user_error)?;
    let _index_lock = git_sync::GitLock::acquire(path.join("index.lock")).map_err(user_error)?;
    git_sync::check_index(&path).map_err(user_error)?;
    let refs = kk_refs(repo.as_ref(), policy)?;
    let mut ids = std::collections::BTreeSet::new();
    if let Some(revision) = &args.revision {
        ids.extend(
            helper
                .parse_revset(ui, revision)?
                .evaluate_to_commit_ids().await?
                .try_collect::<Vec<_>>()
                .await?,
        );
    }
    if !refs.is_empty() {
        let tips = refs
            .values()
            .map(|id| git_sync::commit_id(id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(user_error)?;
        ids.extend(
            jj_lib::revset::RevsetExpression::commits(tips)
                .ancestors()
                .evaluate(repo.as_ref())?
                .stream()
                .try_collect::<Vec<_>>()
                .await?,
        );
    }
    ids.remove(repo.store().root_commit_id());
    for id in &ids {
        if repo.store().get_commit(id)?.has_conflict() {
            return Err(user_error(format!(
                "Cannot synchronize conflicted commit {}",
                id.hex()
            )));
        }
    }
    let source = jj_lib::git::get_git_repo(repo.store())?;
    git_sync::copy_objects(
        &source,
        &destination,
        &ids.iter().map(|id| id.hex()).collect::<Vec<_>>(),
    )
    .map_err(user_error)?;
    git_sync::update_boundaries(
        &path,
        &destination,
        &ids.iter().map(|id| id.hex()).collect::<Vec<_>>(),
    )
    .map_err(user_error)?;
    git_sync::publish_references(&path, &refs, policy).map_err(user_error)?;
    let heads = jj_lib::revset::RevsetExpression::commits(ids.into_iter().collect())
        .heads()
        .evaluate(repo.as_ref())?
        .stream()
        .try_collect::<Vec<_>>()
        .await?;
    for id in heads {
        writeln!(ui.stdout(), "{}", id.hex())?;
    }
    Ok(())
}

pub async fn from_git(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FromArgs,
) -> Result<(), CommandError> {
    let policy = policy(
        &args.common,
        args.branches,
        args.force_branches,
        args.delete_branches,
        args.revision.is_some(),
    )?;
    loop {
        if import_git_attempt(ui, command, args, policy).await? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

async fn import_git_attempt(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FromArgs,
    policy: Policy,
) -> Result<bool, CommandError> {
    if command.global_args().at_operation.is_some() {
        return Err(user_error(
            "Git synchronization requires the current operation",
        ));
    }
    let workspace = command.load_workspace()?;
    if jj_lib::bundle::snapshot::recover_boundaries(workspace.repo_path(), workspace.repo_loader())
        .map_err(user_error)?
    {
        let workspace = command.load_workspace()?;
        let repo = workspace.repo_loader().load_at_head(None).await?;
        jj_lib::bundle::snapshot::publish(workspace.repo_path(), &repo)
            .await
            .map_err(user_error)?;
    }
    let helper = command.workspace_helper_no_snapshot(ui).await?;
    let path = helper.workspace_root().join(".git");
    let source = gix::open(&path).map_err(user_error)?;
    if source.object_hash() != jj_lib::git::get_git_repo(helper.repo().store())?.object_hash() {
        return Err(user_error(
            "Git and kk use different object hash algorithms",
        ));
    }
    let _index_lock = git_sync::GitLock::acquire(path.join("index.lock")).map_err(user_error)?;
    git_sync::check_index(&path).map_err(user_error)?;
    let refs = git_sync::references(&path, policy.branches, policy.tags).map_err(user_error)?;
    let targets = kk_refs(helper.repo().as_ref(), policy)?;
    let mut ids = std::collections::BTreeSet::new();
    for expression in args.revision.iter().chain(refs.values()) {
        let output = git_sync::git(
            &path,
            &["rev-list", "--end-of-options", expression, "--"],
            b"",
        )
        .map_err(user_error)?;
        ids.extend(String::from_utf8_lossy(&output).lines().map(str::to_owned));
    }
    let selected = ids.into_iter().collect::<Vec<_>>();
    if !selected.is_empty() {
        jj_lib::bundle::snapshot::stage_local_git(helper.repo(), &source, &selected)
            .await
            .map_err(user_error)?;
        jj_lib::bundle::snapshot::recover_boundaries(
            helper.workspace().repo_path(),
            helper.workspace().repo_loader(),
        )
        .map_err(user_error)?;
        let workspace = command.load_workspace()?;
        let repo = workspace.repo_loader().load_at_head(None).await?;
        jj_lib::bundle::snapshot::publish(workspace.repo_path(), &repo)
            .await
            .map_err(user_error)?;
    }
    drop(helper);
    let helper = command.workspace_helper_no_snapshot(ui).await?;
    let current = kk_refs(helper.repo().as_ref(), policy)?;
    if targets != current {
        return Ok(false);
    }
    let mut ancestors = std::collections::BTreeMap::new();
    for (name, new) in &refs {
        if let Some(old) = current.get(name) {
            let result = helper
                .repo()
                .index()
                .is_ancestor(
                    &git_sync::commit_id(old).map_err(user_error)?,
                    &git_sync::commit_id(new).map_err(user_error)?,
                )
                .await?;
            ancestors.insert((old.clone(), new.clone()), result);
        }
    }
    let updates = git_sync::updates(&refs, &current, policy, |old, new| {
        Ok(*ancestors
            .get(&(old.to_owned(), new.to_owned()))
            .unwrap_or(&false))
    })
    .map_err(user_error)?;
    git_sync::check_index(&path).map_err(user_error)?;
    if refs != git_sync::references(&path, policy.branches, policy.tags).map_err(user_error)? {
        return Ok(false);
    }
    let mut tx = helper.repo().start_transaction();
    for (name, value) in updates {
        let target = match value {
            Some(id) => RefTarget::normal(git_sync::commit_id(&id).map_err(user_error)?),
            None => RefTarget::absent(),
        };
        if let Some(name) = name.strip_prefix("refs/heads/") {
            tx.repo_mut()
                .set_local_bookmark_target(RefName::new(name), target);
        } else if let Some(name) = name.strip_prefix("refs/tags/") {
            tx.repo_mut()
                .set_local_tag_target(RefName::new(name), target);
        }
    }
    if tx.repo().has_changes() {
        tx.commit("synchronize local Git references").await?;
    }
    Ok(true)
}
