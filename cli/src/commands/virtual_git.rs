// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;

use jj_lib::lock::FileLock;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;

use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

/// Export a one-way Git view for build tools.
#[derive(clap::Subcommand, Clone, Debug)]
pub enum VirtualGitCommand {
    /// Generate or incrementally refresh Git metadata from kk.
    ///
    /// HEAD represents @-. Use --trees for directory structure, or --blobs for file contents and an index.
    /// Saved parameters in .git/kk-virtual.toml are reused and only expanded.
    /// Git writes are never imported into kk.
    Generate {
        /// Include local nested workspaces and loaded submodules.
        #[arg(long)]
        recursive: bool,
        /// Export all locally available ancestor history.
        #[arg(long, conflicts_with = "depth")]
        unshallow: bool,
        /// Export this many commit layers (default: 1).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        depth: Option<u32>,
        /// Include directory trees without file contents.
        #[arg(long)]
        trees: bool,
        /// Include file contents and an index; implies --trees.
        #[arg(long)]
        blobs: bool,
    },
    /// Recursively remove only KK-generated Git metadata.
    Clean,
}

struct Git {
    executable: PathBuf,
    metadata: PathBuf,
    root: PathBuf,
}

impl Git {
    fn run(&self, args: &[&OsStr]) -> Result<Vec<u8>, CommandError> {
        let mut command = Command::new(&self.executable);
        // Inherited Git state must not redirect a write into the source repository.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        let output = command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .arg("--git-dir")
            .arg(&self.metadata)
            .arg("--work-tree")
            .arg(&self.root)
            .args([
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(user_error(format!(
                "Virtual Git: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }

        Ok(output.stdout)
    }

    fn strings(&self, args: &[&str]) -> Result<Vec<u8>, CommandError> {
        self.run(&args.iter().map(OsStr::new).collect::<Vec<_>>())
    }
}

pub async fn run(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &VirtualGitCommand,
) -> Result<(), CommandError> {
    let clean = matches!(args, VirtualGitCommand::Clean);
    if !clean {
        writeln!(ui.status(), "Preparing virtual Git generation...")?;
    }

    let workspace = command.workspace_helper(ui).await?;
    let root = workspace.workspace_root();
    let request = match args {
        VirtualGitCommand::Generate {
            depth,
            unshallow,
            trees,
            blobs,
            recursive,
        } => Parameters {
            depth: if *unshallow {
                None
            } else {
                Some(depth.unwrap_or(1))
            },
            unshallow: *unshallow,
            trees: *trees || *blobs,
            blobs: *blobs,
            recursive: *recursive,
        },
        VirtualGitCommand::Clean => Parameters::default(),
    };
    let parameters = if clean {
        request.clone()
    } else {
        Parameters::load(root)?.merge(&request)
    };
    let recursive = clean || parameters.recursive;
    let mut roots = vec![root.to_path_buf()];
    if recursive {
        if !clean {
            writeln!(ui.status(), "Scanning nested kk workspaces...")?;
        }
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir()
                    || matches!(entry.file_name().to_str(), Some(".kk" | ".git" | ".jj"))
                {
                    continue;
                }
                let path = entry.path();
                if jj_lib::workspace::has_workspace_metadata(&path) {
                    roots.push(path.clone());
                }
                pending.push(path);
            }
        }
    }

    let total = roots.len();
    let mut failures = Vec::new();
    for path in roots {
        if !clean {
            writeln!(
                ui.status(),
                "Generating virtual Git metadata for {}...",
                path.display()
            )?;
        }
        let result = if clean {
            clean_one(&path)
        } else if path == root {
            generate(ui, &workspace, &parameters)
        } else {
            async {
                let (settings, _) = command.settings_for_new_workspace(ui, &path)?;
                let child = command.load_workspace_at(&path, &settings)?;
                let repo = child.repo_loader().load_at_head(None).await?;
                let mut helper = command.for_workable_repo(ui, child, repo)?;
                helper.maybe_snapshot(ui).await?;
                generate(ui, &helper, &parameters)
            }
            .await
        };
        if let Err(error) = result {
            if !clean {
                writeln!(ui.status(), "Failed: {}.", path.display())?;
            }
            failures.push(format!("{}: {}", path.display(), error.error));
        } else if !clean {
            writeln!(ui.status(), "Generated: {}.", path.display())?;
        }
    }
    if !clean {
        writeln!(
            ui.status(),
            "Virtual Git generation finished: {} succeeded, {} failed.",
            total - failures.len(),
            failures.len()
        )?;
    }
    if !failures.is_empty() {
        return Err(user_error(failures.join("\n")));
    }

    Ok(())
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Parameters {
    #[serde(skip_serializing_if = "Option::is_none")]
    depth: Option<u32>,
    unshallow: bool,
    trees: bool,
    blobs: bool,
    recursive: bool,
}

impl Default for Parameters {
    fn default() -> Self {
        Self {
            depth: Some(1),
            unshallow: false,
            trees: false,
            blobs: false,
            recursive: false,
        }
    }
}
impl Parameters {
    fn load(root: &Path) -> Result<Self, CommandError> {
        let metadata = if root.join(".git").exists() {
            root.join(".git")
        } else {
            root.join(".kk/virtual-git.old")
        };
        let path = metadata.join("kk-virtual.toml");
        if path
            .symlink_metadata()
            .is_ok_and(|metadata| !metadata.is_file())
        {
            return Err(user_error(format!(
                "Not a regular virtual Git parameter file: {}",
                path.display()
            )));
        }
        if !path.exists() {
            return Ok(Self::default());
        }
        let value: Self = toml::from_str(&fs::read_to_string(&path)?)
            .map_err(|error| user_error(format!("{}: {error}", path.display())))?;
        if value.unshallow != value.depth.is_none()
            || value.depth == Some(0)
            || (value.blobs && !value.trees)
        {
            return Err(user_error(format!(
                "Invalid virtual Git parameters: {}",
                path.display()
            )));
        }
        Ok(value)
    }
    fn merge(&self, other: &Self) -> Self {
        let depth = match (self.depth, other.depth) {
            (Some(a), Some(b)) => Some(a.max(b)),
            _ => None,
        };
        Self {
            depth,
            unshallow: depth.is_none(),
            trees: self.trees || other.trees || other.blobs,
            blobs: self.blobs || other.blobs,
            recursive: self.recursive || other.recursive,
        }
    }
}
fn retain_objects(from: &Path, to: &Path) -> Result<(), CommandError> {
    if !from.exists() {
        return Ok(());
    }
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if entry.file_name() != "info" {
                retain_objects(&entry.path(), &target)?;
            }
        } else if kind.is_file() && !target.exists() {
            if fs::hard_link(entry.path(), &target).is_err() {
                fs::copy(entry.path(), target)?;
            }
        } else if kind.is_symlink() {
            return Err(user_error("Symlink in virtual Git objects"));
        }
    }
    Ok(())
}

fn marked(metadata: &Path) -> bool {
    jj_lib::workspace::is_virtual_git_metadata(metadata)
}

fn validate_destination(root: &Path) -> Result<(), CommandError> {
    let path = root.join(".git");
    if path.symlink_metadata().is_ok() && !marked(&path) {
        return Err(user_error(
            "Refusing to overwrite or remove foreign Git metadata",
        ));
    }

    Ok(())
}

/// Recover the rename window, or discard a backup after successful publication.
fn recover(root: &Path) -> Result<(), CommandError> {
    let backup = root.join(".kk/virtual-git.old");
    if backup.symlink_metadata().is_err() {
        return Ok(());
    }
    if !marked(&backup) {
        return Err(user_error("Invalid virtual Git recovery metadata"));
    }
    validate_destination(root)?;
    if root.join(".git").exists() {
        fs::remove_dir_all(backup)?;
    } else {
        fs::rename(backup, root.join(".git"))?;
    }

    Ok(())
}

fn clean_one(root: &Path) -> Result<(), CommandError> {
    let _lock =
        FileLock::lock(root.join(".kk/virtual-git.lock")).map_err(|e| user_error(e.to_string()))?;
    recover(root)?;
    validate_destination(root)?;
    if root.join(".git").exists() {
        fs::remove_dir_all(root.join(".git"))?;
    }

    Ok(())
}

fn insert_ref(
    refs: &mut BTreeMap<String, String>,
    name: String,
    target: &jj_lib::op_store::RefTarget,
    root_id: &jj_lib::backend::CommitId,
) -> Result<(), CommandError> {
    if target.is_absent() {
        return Ok(());
    }
    let id = target
        .as_normal()
        .ok_or_else(|| user_error(format!("Conflicted Git ref: {name}")))?;
    if id == root_id {
        return Err(user_error(format!(
            "Cannot export a reference to the kk root: {name}"
        )));
    }
    let value = id.hex();
    if refs
        .insert(name.clone(), value.clone())
        .is_some_and(|old| old != value)
    {
        return Err(user_error(format!("Ambiguous Git ref: {name}")));
    }

    Ok(())
}

// Copy the selected graph, stopping at source boundaries or at each tip in shallow mode.
// Old packed history is never carried into the replacement view.
fn export_snapshots(
    ui: &Ui,
    source: &gix::Repository,
    destination: &gix::Repository,
    previous_objects: &Path,
    ids: &[String],
    depth: Option<u32>,
    trees: bool,
    blobs: bool,
) -> Result<(), CommandError> {
    use gix::objs::Write as _;

    let mut pending = ids
        .iter()
        .map(|id| {
            gix::ObjectId::from_hex(id.as_bytes())
                .map(|id| (id, gix::objs::Kind::Commit, 1u32))
                .map_err(|error| user_error(error.to_string()))
        })
        .collect::<Result<VecDeque<_>, _>>()?;
    let boundaries = match fs::read_to_string(source.path().join("shallow")) {
        Ok(value) => value.lines().map(str::to_owned).collect::<HashSet<_>>(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
        Err(error) => return Err(error.into()),
    };
    let mut exported_boundaries = Vec::new();
    let mut visited = HashSet::new();
    let mut reused = 0;
    let mut last_report = Instant::now();
    while let Some((id, kind, layer)) = pending.pop_front() {
        if !visited.insert(id) {
            continue;
        }
        let hex = id.to_string();
        let relative = Path::new(&hex[..2]).join(&hex[2..]);
        let previous = previous_objects.join(&relative);
        let target = destination.path().join("objects").join(relative);
        let reusable = previous
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file());
        // Trees and commits must still be read to enumerate their snapshot closure.
        if kind != gix::objs::Kind::Blob || !reusable {
            let object = source
                .find_object(id)
                .or_else(|_| destination.find_object(id))
                .map_err(|error| user_error(error.to_string()))?;
            if object.kind != kind {
                return Err(user_error(format!("Unexpected object type for {id}")));
            }
            match kind {
                gix::objs::Kind::Commit => {
                    let commit = source
                        .find_commit(id)
                        .or_else(|_| destination.find_commit(id))
                        .map_err(|error| user_error(error.to_string()))?;
                    let tree = commit
                        .tree_id()
                        .map_err(|error| user_error(error.to_string()))?;
                    if trees {
                        pending.push_back((tree.detach(), gix::objs::Kind::Tree, layer));
                    }
                    if depth.is_some_and(|limit| layer >= limit) || boundaries.contains(&hex) {
                        exported_boundaries.push(hex.clone());
                    } else {
                        pending.extend(commit.parent_ids().map(|parent| {
                            (
                                parent.detach(),
                                gix::objs::Kind::Commit,
                                layer.saturating_add(1),
                            )
                        }));
                    }
                }
                gix::objs::Kind::Tree => {
                    let tree = gix::objs::TreeRef::from_bytes(&object.data, source.object_hash())
                        .map_err(|error| user_error(error.to_string()))?;
                    for entry in tree.entries {
                        if entry.mode.is_commit() {
                            continue;
                        }
                        let kind = if entry.mode.is_tree() {
                            gix::objs::Kind::Tree
                        } else {
                            gix::objs::Kind::Blob
                        };
                        if kind == gix::objs::Kind::Blob && !blobs {
                            continue;
                        }
                        pending.push_back((entry.oid.to_owned(), kind, layer));
                    }
                }
                _ => {}
            }
            if !reusable {
                destination
                    .objects
                    .write_buf(object.kind, &object.data)
                    .map_err(|error| user_error(error.to_string()))?;
            }
        }
        if reusable {
            fs::create_dir_all(target.parent().expect("object has a directory"))?;
            if !target.exists() && fs::hard_link(&previous, &target).is_err() {
                fs::copy(previous, target)?;
            }
            reused += 1;
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            writeln!(
                ui.status(),
                "  Exported {} objects ({} reused)...",
                visited.len(),
                reused
            )?;
            last_report = Instant::now();
        }
    }
    if !exported_boundaries.is_empty() {
        exported_boundaries.sort();
        fs::write(
            destination.path().join("shallow"),
            exported_boundaries.join("\n") + "\n",
        )?;
    }
    writeln!(
        ui.status(),
        "  Export complete: {} objects ({} reused).",
        visited.len(),
        reused
    )?;

    Ok(())
}

fn generate(
    ui: &Ui,
    workspace: &WorkspaceCommandHelper,
    request: &Parameters,
) -> Result<(), CommandError> {
    let root = workspace.workspace_root();
    let _lock = FileLock::lock(root.join(".kk/virtual-git.lock"))
        .map_err(|error| user_error(error.to_string()))?;
    recover(root)?;
    validate_destination(root)?;
    let parameters = Parameters::load(root)?.merge(request);
    let depth = parameters.depth;
    let trees = parameters.trees;
    let blobs = parameters.blobs;
    writeln!(
        ui.status(),
        "  Parameters: depth={}, trees={}, blobs={}, recursive={}.",
        depth.map_or("unshallow".to_owned(), |value| value.to_string()),
        trees,
        blobs,
        parameters.recursive
    )?;
    let repo = workspace.repo();
    let commit = repo.store().get_commit(
        workspace
            .get_wc_commit_id()
            .ok_or_else(|| user_error("No working commit"))?,
    )?;
    if commit.parent_ids().len() != 1 || commit.has_conflict() {
        return Err(user_error(
            "Virtual Git requires one parent and no conflicts",
        ));
    }
    let source = jj_lib::git::get_git_repo(repo.store())?;
    let parent = &commit.parent_ids()[0];
    let root_id = repo.store().root_commit_id();
    let mut refs = BTreeMap::new();
    for (name, targets) in repo.view().bookmarks() {
        let name = name.as_str();
        insert_ref(
            &mut refs,
            format!("refs/heads/{name}"),
            targets.local_target,
            root_id,
        )?;
        for (remote, target) in targets.remote_refs {
            let remote = remote.as_str();
            insert_ref(
                &mut refs,
                format!("refs/remotes/{remote}/{name}"),
                &target.target,
                root_id,
            )?;
        }
    }
    for (name, targets) in repo.view().tags() {
        let name = name.as_str();
        let mut tag = targets.local_target.clone();
        for (_, remote) in targets.remote_refs {
            if tag.is_absent() {
                tag = remote.target.clone();
            } else if remote.target.is_present() && remote.target != tag {
                return Err(user_error(format!("Ambiguous Git tag: {name}")));
            }
        }
        insert_ref(&mut refs, format!("refs/tags/{name}"), &tag, root_id)?;
    }

    let staging = tempfile::Builder::new()
        .prefix("virtual-git-")
        .tempdir_in(root.join(".kk"))?;
    let git = Git {
        executable: workspace.settings().get("git.executable-path")?,
        metadata: staging.path().to_owned(),
        root: root.to_owned(),
    };
    let format = if parent.as_bytes().len() == 32 {
        "sha256"
    } else {
        "sha1"
    };
    git.strings(&[
        "init",
        "--quiet",
        "--template=",
        &format!("--object-format={format}"),
    ])?;
    fs::write(
        staging.path().join("kk-virtual.toml"),
        toml::to_string(&parameters).map_err(|error| user_error(error.to_string()))?,
    )?;
    git.strings(&["config", "user.name", workspace.settings().user_name()])?;
    git.strings(&["config", "user.email", workspace.settings().user_email()])?;
    git.strings(&["config", "core.worktree", ".."])?;
    git.strings(&["config", "core.logAllRefUpdates", "false"])?;
    git.strings(&["config", "core.excludesFile", "/dev/null"])?;
    fs::create_dir_all(staging.path().join("info"))?;
    fs::write(staging.path().join("info/exclude"), "/.kk/\n/.jj/\n")?;

    // Select the tips whose history or depth-one snapshots will be exported.
    let mut ids: Vec<_> = refs.values().cloned().collect();
    if parent != root_id {
        ids.push(parent.hex());
    }
    ids.sort();
    ids.dedup();
    if !ids.is_empty() {
        let destination =
            gix::open(staging.path()).map_err(|error| user_error(error.to_string()))?;
        export_snapshots(
            ui,
            &source,
            &destination,
            &root.join(".git/objects"),
            &ids,
            depth,
            trees,
            blobs,
        )?;
    }
    retain_objects(&root.join(".git/objects"), &staging.path().join("objects"))?;
    let mut commits = ids.iter().cloned().collect::<HashSet<_>>();
    // Existing commit edges are never hidden merely because the requested window is smaller.
    let combined = gix::open(staging.path()).map_err(|error| user_error(error.to_string()))?;
    let mut shallow = Vec::new();
    let inventory = git.strings(&[
        "cat-file",
        "--batch-all-objects",
        "--batch-check=%(objectname) %(objecttype)",
    ])?;
    for line in String::from_utf8_lossy(&inventory).lines() {
        if let Some(id) = line.strip_suffix(" commit") {
            commits.insert(id.to_owned());
        }
    }
    for id in &commits {
        let oid = gix::ObjectId::from_hex(id.as_bytes())
            .map_err(|error| user_error(error.to_string()))?;
        let commit = combined
            .find_commit(oid)
            .map_err(|error| user_error(error.to_string()))?;
        if commit
            .parent_ids()
            .any(|parent| !commits.contains(&parent.to_string()))
        {
            shallow.push(id.clone());
        }
    }
    shallow.sort();
    let shallow_path = staging.path().join("shallow");
    if shallow.is_empty() {
        if shallow_path.exists() {
            fs::remove_file(shallow_path)?;
        }
    } else {
        fs::write(shallow_path, shallow.join("\n") + "\n")?;
    }
    if trees {
        let destination =
            gix::open(staging.path()).map_err(|error| user_error(error.to_string()))?;
        let tips = commits.into_iter().collect::<Vec<_>>();
        // Only commit snapshots are needed here; all historical edges are already available.
        export_snapshots(
            ui,
            &source,
            &destination,
            &root.join(".git/objects"),
            &tips,
            Some(1),
            trees,
            blobs,
        )?;
        // Snapshot completion must not replace the boundary set computed above.
        if shallow.is_empty() {
            if staging.path().join("shallow").exists() {
                fs::remove_file(staging.path().join("shallow"))?;
            }
        } else {
            fs::write(staging.path().join("shallow"), shallow.join("\n") + "\n")?;
        }
    }
    let mut unborn = "refs/heads/kk-unborn".to_owned();
    while refs.contains_key(&unborn) {
        unborn.push('-');
    }
    for (name, id) in refs {
        git.strings(&["update-ref", &name, &id])?;
    }
    for name in jj_lib::git::get_all_remote_names(repo.store())? {
        if let Some(remote) = jj_lib::git::try_find_active_remote(&source, &name)? {
            for (direction, key) in [
                (gix::remote::Direction::Fetch, "url"),
                (gix::remote::Direction::Push, "pushurl"),
            ] {
                if let Some(url) = remote.url(direction) {
                    git.strings(&[
                        "config",
                        &format!("remote.{}.{key}", name.as_str()),
                        &url.to_string(),
                    ])?;
                }
            }
        }
    }
    if parent == root_id {
        git.strings(&["symbolic-ref", "HEAD", &unborn])?;
        if blobs {
            git.strings(&["read-tree", "--empty"])?;
        }
    } else {
        fs::write(staging.path().join("HEAD"), format!("{}\n", parent.hex()))?;
        if blobs {
            git.strings(&["read-tree", &parent.hex()])?;
        }
    }

    // Everything above is isolated. Preserve the old view until the replacement is ready.
    validate_destination(root)?;
    let backup = root.join(".kk/virtual-git.old");
    let destination = root.join(".git");
    if destination.exists() {
        fs::rename(&destination, &backup)?;
    }
    if let Err(error) = fs::rename(staging.path(), &destination) {
        if backup.exists() {
            fs::rename(&backup, &destination)?;
        }
        return Err(error.into());
    }
    recover(root)?;

    Ok(())
}
