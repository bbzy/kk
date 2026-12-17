// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

use std::io::Write as _;

use futures::TryStreamExt as _;
use jj_lib::git_sync;
use jj_lib::git_sync::Policy;
use jj_lib::git_sync::Progress;
use jj_lib::git_sync::ProgressEvent;
use jj_lib::git_sync::References;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::Repo as _;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

#[derive(Default)]
struct SyncStats {
    commits: usize,
    copied: usize,
    reused: usize,
    created: usize,
    updated: usize,
    deleted: usize,
    retries: usize,
}

struct Feedback<'a> {
    ui: &'a Ui,
    direction: &'static str,
    branch_kind: &'static str,
    stats: SyncStats,
    last_phase: Option<&'static str>,
    task: jj_lib::progress::Task,
    waiting: Option<jj_lib::progress::Task>,
}

impl<'a> Feedback<'a> {
    fn new(ui: &'a Ui, direction: &'static str, branch_kind: &'static str) -> Self {
        Self {
            ui,
            direction,
            branch_kind,
            stats: SyncStats::default(),
            last_phase: None,
            task: Default::default(),
            waiting: None,
        }
    }

    fn line(&self, message: std::fmt::Arguments<'_>) -> Result<(), String> {
        let mut output = self.ui.progress_status();
        writeln!(output, "{message}")
            .and_then(|_| output.flush())
            .map_err(|err| err.to_string())
    }

    fn count(&mut self, phase: &'static str, done: usize, total: Option<usize>) {
        if self.last_phase != Some(phase) {
            self.last_phase = Some(phase);
            self.task = self.ui.progress().stage(phase);
        }
        self.task.set_counter("items", total.map(|n| n as u64));
        self.task.set(done as u64);
    }

    fn report(&mut self, event: ProgressEvent) -> Result<(), String> {
        match event {
            ProgressEvent::Stage(message) => {
                self.last_phase = Some(message);
                self.task = self.ui.progress().stage(message);
                self.line(format_args!("{message}..."))?;
            }
            ProgressEvent::Progress {
                phase,
                completed,
                total,
            } => {
                self.count(phase, completed, total);
            }
            ProgressEvent::Selected {
                commits,
                branches,
                tags,
            } => {
                self.stats.commits = commits;
                self.line(format_args!(
                    "Selected {commits} commits, {branches} {}, {tags} tags.",
                    self.branch_kind
                ))?;
            }
            ProgressEvent::Objects {
                processed,
                total,
                copied,
                reused,
            } => {
                if processed == total {
                    self.stats.copied += copied;
                    self.stats.reused += reused;
                    self.task = Default::default();
                    self.last_phase = None;
                    self.line(format_args!(
                        "Copied {copied} Git objects, reused {reused}."
                    ))?;
                } else if self.ui.progress().is_enabled() {
                    // The enclosing copy stage publishes all three counters
                    // together so a frame can't mix two different samples.
                    let percent = (processed as u128) * 100 / (total as u128);
                    self.task.detail(&format!(
                        "{percent:3}% {processed}/{total} objects, {copied} copied, {reused} \
                         reused"
                    ));
                }
            }
            ProgressEvent::References {
                created,
                updated,
                deleted,
            } => {
                self.task = Default::default();
                self.last_phase = None;
                self.stats.created += created;
                self.stats.updated += updated;
                self.stats.deleted += deleted;
                // Publication is durable even if a later HEAD or stdout write fails.
                writeln!(
                    self.ui.status(),
                    "References published: {created} created, {updated} updated, {deleted} \
                     deleted."
                )
                .map_err(|err| err.to_string())?;
            }
            ProgressEvent::Waiting(resource) => {
                if self.waiting.is_none() {
                    self.waiting =
                        Some(self.ui.progress().stage(format!("Waiting for {resource}")));
                    self.line(format_args!("Waiting for {resource}..."))?;
                }
            }
            ProgressEvent::Resumed => self.waiting = None,
            ProgressEvent::Retry(reason) => {
                self.stats.retries += 1;
                if self.last_phase != Some("retry") {
                    self.last_phase = Some("retry");
                    self.task = self.ui.progress().stage("Retrying synchronization");
                    self.line(format_args!(
                        "Retrying synchronization (attempt {}): {reason}.",
                        self.stats.retries + 1
                    ))?;
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<(), CommandError> {
        drop(self.task);
        let stats = &self.stats;
        writeln!(
            self.ui.status(),
            "Finished {}: {} commits selected; {} objects copied, {} reused; refs: {} created, {} \
             updated, {} deleted; {} retries.",
            self.direction,
            stats.commits,
            stats.copied,
            stats.reused,
            stats.created,
            stats.updated,
            stats.deleted,
            stats.retries
        )?;
        Ok(())
    }
}

fn selection(commits: usize, refs: &References) -> ProgressEvent {
    ProgressEvent::Selected {
        commits,
        branches: refs
            .keys()
            .filter(|name| name.starts_with("refs/heads/"))
            .count(),
        tags: refs
            .keys()
            .filter(|name| name.starts_with("refs/tags/"))
            .count(),
    }
}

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
///
/// If .git is absent, initialize an ordinary Git repository with kk's object
/// hash algorithm and detach HEAD at @-. Without a commit or reference selection,
/// export @-. Existing Git metadata, HEAD and index are not reinitialized.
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
        true,
    )?;
    let mut feedback = Feedback::new(ui, "kk -> Git", "bookmarks");
    feedback
        .report(ProgressEvent::Stage("Starting kk -> Git synchronization"))
        .map_err(user_error)?;
    export_git(ui, command, args, policy, &mut |event| {
        feedback.report(event)
    })
    .await?;
    feedback.finish()
}

async fn export_git(
    ui: &Ui,
    command: &CommandHelper,
    args: &ToArgs,
    policy: Policy,
    progress: &mut Progress<'_>,
) -> Result<(), CommandError> {
    progress(ProgressEvent::Stage("Loading kk repository")).map_err(user_error)?;
    let helper = command.workspace_helper_no_snapshot(ui).await?;
    let repo = helper.repo();
    let path = helper.workspace_root().join(".git");
    if jj_lib::workspace::has_virtual_git(helper.workspace_root()) {
        return Err(user_error(format!(
            "Legacy virtual Git view at {} is unsupported; use an older kk version supporting `kk \
             virtual-git clean` to remove it before Git synchronization",
            path.display()
        )));
    }
    let source = jj_lib::git::get_git_repo(repo.store())?;
    let initialize = match path.symlink_metadata() {
        Ok(_) => false,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => return Err(user_error(err.to_string())),
    };
    let initial_head = if initialize {
        let parents = helper
            .parse_revset(ui, &RevisionArg::from("@-".to_owned()))?
            .evaluate_to_commit_ids()
            .await?
            .try_collect::<Vec<_>>()
            .await?;
        if parents.len() != 1 || parents[0] == *repo.store().root_commit_id() {
            return Err(user_error(
                "Initializing Git requires one real parent commit at @-",
            ));
        }

        Some(parents[0].clone())
    } else {
        None
    };
    progress(ProgressEvent::Stage(
        "Resolving kk revisions and references",
    ))
    .map_err(user_error)?;
    let refs = kk_refs(repo.as_ref(), policy)?;
    let mut ids = std::collections::BTreeSet::new();
    let default_revision = RevisionArg::from("@-".to_owned());
    let revision = args
        .revision
        .as_ref()
        .or_else(|| (!args.bookmarks && !args.common.tags).then_some(&default_revision));
    if let Some(revision) = revision {
        ids.extend(
            helper
                .parse_revset(ui, revision)?
                .evaluate_to_commit_ids()
                .await?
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
    ids.extend(initial_head.iter().cloned());
    ids.remove(repo.store().root_commit_id());
    progress(selection(ids.len(), &refs)).map_err(user_error)?;
    progress(ProgressEvent::Stage("Validating kk commits")).map_err(user_error)?;
    for (index, id) in ids.iter().enumerate() {
        if repo.store().get_commit(id)?.has_conflict() {
            return Err(user_error(format!(
                "Cannot synchronize conflicted commit {}",
                id.hex()
            )));
        }
        progress(ProgressEvent::Progress {
            phase: "Validating kk commits",
            completed: index + 1,
            total: Some(ids.len()),
        })
        .map_err(user_error)?;
    }
    let (destination, initialized) =
        git_sync::open_or_init(helper.workspace_root(), source.object_hash(), progress)
            .map_err(user_error)?;
    let _index_lock =
        git_sync::GitLock::acquire(path.join("index.lock"), progress).map_err(user_error)?;
    git_sync::check_index(&path, progress).map_err(user_error)?;
    git_sync::copy_objects(
        &source,
        &destination,
        &ids.iter().map(|id| id.hex()).collect::<Vec<_>>(),
        progress,
    )
    .map_err(user_error)?;
    git_sync::update_boundaries(
        &path,
        &destination,
        &ids.iter().map(|id| id.hex()).collect::<Vec<_>>(),
        progress,
    )
    .map_err(user_error)?;
    git_sync::publish_references(&path, &refs, policy, progress).map_err(user_error)?;
    if initialized {
        let _setting_head = ui.progress().stage("Setting Git HEAD");
        let head = initial_head.ok_or_else(|| {
            user_error("Git metadata disappeared during synchronization; retry the command")
        })?;
        git_sync::git(
            &path,
            &["update-ref", "--no-deref", "HEAD", &head.hex()],
            b"",
            progress,
        )
        .map_err(user_error)?;
    }

    // A gap in the export can disconnect two selected commits that are
    // ancestors in kk. Print roots of reachability in the destination graph.
    let finding = ui.progress().stage("Finding exported heads");
    let mut heads = ids.clone();
    let boundaries = destination.shallow_commits().map_err(user_error)?;
    for id in &ids {
        let oid = gix::ObjectId::from_bytes_or_panic(id.as_bytes());
        if boundaries.as_ref().is_some_and(|cut| cut.contains(&oid)) {
            continue;
        }
        let commit = destination.find_commit(oid).map_err(user_error)?;
        for parent in commit.parent_ids() {
            heads.remove(&jj_lib::backend::CommitId::from_bytes(parent.as_bytes()));
        }
    }
    drop(finding);
    let _writing = ui.progress().stage("Writing exported heads");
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
    let mut feedback = Feedback::new(ui, "Git -> kk", "branches");
    feedback
        .report(ProgressEvent::Stage("Starting Git -> kk synchronization"))
        .map_err(user_error)?;
    loop {
        if import_git_attempt(ui, command, args, policy, &mut |event| {
            feedback.report(event)
        })
        .await?
        {
            return feedback.finish();
        }
        feedback
            .report(ProgressEvent::Retry(
                "References changed; re-reading source and destination",
            ))
            .map_err(user_error)?;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

async fn import_git_attempt(
    ui: &Ui,
    command: &CommandHelper,
    args: &FromArgs,
    policy: Policy,
    progress: &mut Progress<'_>,
) -> Result<bool, CommandError> {
    if command.global_args().at_operation.is_some() {
        return Err(user_error(
            "Git synchronization requires the current operation",
        ));
    }
    progress(ProgressEvent::Stage("Checking pending import recovery")).map_err(user_error)?;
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
    if jj_lib::workspace::has_virtual_git(helper.workspace_root()) {
        return Err(user_error(format!(
            "Legacy virtual Git view at {} is unsupported; use an older kk version supporting `kk \
             virtual-git clean` to remove it before Git synchronization",
            path.display()
        )));
    }
    let source = gix::open(&path).map_err(user_error)?;
    if source.object_hash() != jj_lib::git::get_git_repo(helper.repo().store())?.object_hash() {
        return Err(user_error(
            "Git and kk use different object hash algorithms",
        ));
    }
    let _index_lock =
        git_sync::GitLock::acquire(path.join("index.lock"), progress).map_err(user_error)?;
    git_sync::check_index(&path, progress).map_err(user_error)?;
    let refs =
        git_sync::references(&path, policy.branches, policy.tags, progress).map_err(user_error)?;
    let targets = kk_refs(helper.repo().as_ref(), policy)?;
    progress(ProgressEvent::Stage("Resolving Git revisions")).map_err(user_error)?;
    let mut ids = std::collections::BTreeSet::new();
    for expression in args.revision.iter().chain(refs.values()) {
        let output = git_sync::git(
            &path,
            &["rev-list", "--end-of-options", expression, "--"],
            b"",
            progress,
        )
        .map_err(user_error)?;
        ids.extend(String::from_utf8_lossy(&output).lines().map(str::to_owned));
    }
    let selected = ids.into_iter().collect::<Vec<_>>();
    progress(selection(selected.len(), &refs)).map_err(user_error)?;
    if !selected.is_empty() {
        jj_lib::bundle::snapshot::stage_local_git(helper.repo(), &source, &selected, progress)
            .await
            .map_err(user_error)?;
        progress(ProgressEvent::Stage("Rebuilding kk commit index")).map_err(user_error)?;
        jj_lib::bundle::snapshot::recover_boundaries(
            helper.workspace().repo_path(),
            helper.workspace().repo_loader(),
        )
        .map_err(user_error)?;
        let workspace = command.load_workspace()?;
        let repo = workspace.repo_loader().load_at_head(None).await?;
        progress(ProgressEvent::Stage("Publishing imported commits")).map_err(user_error)?;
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
    progress(ProgressEvent::Stage("Checking reference ancestry")).map_err(user_error)?;
    for (index, (name, new)) in refs.iter().enumerate() {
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
        progress(ProgressEvent::Progress {
            phase: "Checking reference ancestry",
            completed: index + 1,
            total: Some(refs.len()),
        })
        .map_err(user_error)?;
    }
    let updates = git_sync::updates(
        &refs,
        &current,
        policy,
        |old, new, _progress| {
            Ok(*ancestors
                .get(&(old.to_owned(), new.to_owned()))
                .unwrap_or(&false))
        },
        progress,
    )
    .map_err(user_error)?;
    git_sync::check_index(&path, progress).map_err(user_error)?;
    if refs
        != git_sync::references(&path, policy.branches, policy.tags, progress)
            .map_err(user_error)?
    {
        return Ok(false);
    }
    let changes = git_sync::reference_progress(&updates, &current);
    progress(ProgressEvent::Stage("Publishing kk bookmarks and tags")).map_err(user_error)?;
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
    progress(changes).map_err(user_error)?;
    Ok(true)
}
