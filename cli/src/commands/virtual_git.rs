// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use jj_lib::lock::FileLock;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::Repo as _;

use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

mod progress;

struct ModuleView {
    root: PathBuf,
    metadata: PathBuf,
    store: Arc<jj_lib::store::Store>,
    head: jj_lib::backend::CommitId,
}

fn managed_views(
    workspace: &WorkspaceCommandHelper,
) -> Result<BTreeMap<PathBuf, ModuleView>, CommandError> {
    use jj_lib::metadata::ROOT;
    use jj_lib::submodule::managed::ManagedModules;
    use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

    let mut views = BTreeMap::new();
    let Some(scope) = super::submodule::owner_scope(workspace)? else {
        return Ok(views);
    };
    let registry = ManagedModules::new(
        workspace.repo_path().to_owned(),
        scope.workspace_id(),
        workspace
            .workspace()
            .repo_loader()
            .owner_metadata()
            .unwrap()
            .clone(),
    );
    let mut pending = vec![ROOT];
    let mut seen = BTreeSet::new();
    while let Some(parent) = pending.pop() {
        for (_, module) in registry.placements(parent)? {
            let Some(head) = ManagedModuleWorkingCopy::loaded_commit(&registry.scope(module))
                .map_err(user_error)?
            else {
                continue;
            };
            if !seen.insert(module) {
                return Err(user_error("Duplicate managed module placement"));
            }
            let root = registry.working_directory(workspace.workspace_root(), module)?;
            let metadata = workspace
                .workspace_root()
                .join(".kk/virtual-git-modules")
                .join(jj_lib::hex_util::encode_hex(&module));
            views.insert(
                root.clone(),
                ModuleView {
                    root,
                    metadata,
                    store: registry
                        .load_store(module, workspace.settings())
                        .map_err(user_error)?,
                    head,
                },
            );
            pending.push(module);
        }
    }
    Ok(views)
}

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
        /// Supplement missing objects from a kk remote; defaults to the fetch remotes.
        #[arg(long, num_args = 0..=1, value_name = "NAME")]
        from_remote: Option<Option<String>>,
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
        self.run_with_network(args, false, None, None)
    }

    fn run_with_network(
        &self,
        args: &[&OsStr],
        network: bool,
        feedback: Option<(&Ui, &str)>,
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>, CommandError> {
        let mut command = Command::new(&self.executable);
        command.current_dir(&self.root);
        // Inherited Git state must not redirect a write into the source repository.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        if !network {
            command
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
        }
        command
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
            .args(args);
        let output = if let Some((ui, phase)) = feedback {
            let started = Instant::now();
            let mut last_report: Option<Instant> = None;
            let mut last_line = String::new();
            let mut printed_line = String::new();
            writeln!(ui.status(), "  {phase}: starting...")?;
            let output = progress::run(&mut command, input, |line| {
                last_line = String::from_utf8_lossy(&line).trim().to_owned();
                if last_report.is_some_and(|time| time.elapsed() < Duration::from_secs(1)) {
                    return;
                }
                printed_line = last_line.clone();
                let mut status = ui.status();
                drop(writeln!(status, "  {phase}: {last_line}"));
                drop(status.flush());
                last_report = Some(Instant::now());
            })?;
            if !last_line.is_empty() && last_line != printed_line {
                writeln!(ui.status(), "  {phase}: {last_line}")?;
            }
            writeln!(
                ui.status(),
                "  {phase}: {} after {}s.",
                if output.status.success() {
                    "finished"
                } else {
                    "failed"
                },
                started.elapsed().as_secs()
            )?;
            output
        } else {
            command.output()?
        };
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

    fn strings_with_progress(
        &self,
        ui: &Ui,
        phase: &str,
        args: &[&str],
    ) -> Result<Vec<u8>, CommandError> {
        self.run_with_network(
            &args.iter().map(OsStr::new).collect::<Vec<_>>(),
            false,
            Some((ui, phase)),
            None,
        )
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
            from_remote: _,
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
    let from_remote = match args {
        VirtualGitCommand::Generate { from_remote, .. } => {
            from_remote.as_ref().map(|name| name.as_deref())
        }
        VirtualGitCommand::Clean => None,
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

    let mut total = 0;
    let mut failures = Vec::new();
    for path in roots {
        let result = if path == root {
            process_views(ui, &workspace, &parameters, from_remote, clean, recursive)
        } else {
            async {
                let (settings, _) = command.settings_for_new_workspace(ui, &path)?;
                let child = command.load_workspace_at(&path, &settings)?;
                let repo = child.repo_loader().load_at_head(None).await?;
                let mut helper = command.for_workable_repo(ui, child, repo)?;
                if !clean {
                    helper.maybe_snapshot(ui).await?;
                }
                process_views(ui, &helper, &parameters, from_remote, clean, recursive)
            }
            .await
        };
        match result {
            Ok((count, errors)) => {
                total += count;
                failures.extend(errors);
            }
            Err(error) => {
                total += 1;
                if !clean {
                    writeln!(ui.status(), "Failed: {}.", path.display())?;
                }
                failures.push(format!("{}: {}", path.display(), error.error));
            }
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

fn process_views(
    ui: &Ui,
    workspace: &WorkspaceCommandHelper,
    parameters: &Parameters,
    from_remote: Option<Option<&str>>,
    clean: bool,
    recursive: bool,
) -> Result<(usize, Vec<String>), CommandError> {
    let modules = if recursive {
        managed_views(workspace)?
    } else {
        BTreeMap::new()
    };
    let mut targets = vec![(workspace.workspace_root(), None)];
    targets.extend(
        modules
            .values()
            .map(|module| (module.root.as_path(), Some(module))),
    );
    let count = targets.len();
    let mut failures = Vec::new();
    for (path, module) in targets {
        if !clean {
            writeln!(
                ui.status(),
                "Generating virtual Git metadata for {}...",
                path.display()
            )?;
        }
        let result = if clean {
            let metadata =
                module.map_or_else(|| path.join(".kk"), |module| module.metadata.clone());
            clean_one(path, &metadata)
        } else {
            generate(ui, workspace, parameters, from_remote, module)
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
    Ok((count, failures))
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
        Self::load_at(root, &root.join(".kk"))
    }

    fn load_at(root: &Path, directory: &Path) -> Result<Self, CommandError> {
        let metadata = if root.join(".git").exists() {
            root.join(".git")
        } else {
            directory.join("virtual-git.old")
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
fn retain_objects(
    from: &Path,
    to: &Path,
    ui: &Ui,
    files: &mut usize,
    last_report: &mut Instant,
) -> Result<(), CommandError> {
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
                retain_objects(&entry.path(), &target, ui, files, last_report)?;
            }
        } else if kind.is_file() && !target.exists() {
            if fs::hard_link(entry.path(), &target).is_err() {
                fs::copy(entry.path(), target)?;
            }
        } else if kind.is_symlink() {
            return Err(user_error("Symlink in virtual Git objects"));
        }
        if kind.is_file() {
            *files += 1;
            if last_report.elapsed() >= Duration::from_secs(1) {
                writeln!(ui.status(), "  Retained {files} prior object files...")?;
                *last_report = Instant::now();
            }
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
fn recover(root: &Path, metadata: &Path) -> Result<(), CommandError> {
    let backup = metadata.join("virtual-git.old");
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

fn clean_one(root: &Path, metadata: &Path) -> Result<(), CommandError> {
    fs::create_dir_all(metadata)?;
    let _lock =
        FileLock::lock(metadata.join("virtual-git.lock")).map_err(|e| user_error(e.to_string()))?;
    recover(root, metadata)?;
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

// Download into independent storage; only selected objects reach the published view.
struct RemoteObjects {
    git: Git,
    urls: Vec<String>,
    filter: Option<&'static str>,
    fetched: std::cell::RefCell<HashSet<(String, Option<u32>)>>,
    batches: std::cell::Cell<usize>,
}

impl RemoteObjects {
    const BATCH_SIZE: usize = 4096;

    fn fetch(&self, ui: &Ui, id: &str, depth: Option<u32>) -> Result<(), CommandError> {
        self.fetch_many(ui, &[id.to_owned()], depth)
    }

    fn fetch_many(&self, ui: &Ui, ids: &[String], depth: Option<u32>) -> Result<(), CommandError> {
        let pending: Vec<_> = ids
            .iter()
            .filter(|id| !self.fetched.borrow().contains(&((*id).clone(), depth)))
            .cloned()
            .collect();
        for batch in pending.chunks(Self::BATCH_SIZE) {
            if let Err(error) = self.fetch_batch(ui, batch, depth) {
                if self.urls.len() == 1 || batch.len() == 1 {
                    return Err(error);
                }
                // Different remotes may each hold only part of the requested history.
                writeln!(
                    ui.status(),
                    "  No single remote served the batch; splitting across sources..."
                )?;
                let middle = batch.len() / 2;
                self.fetch_many(ui, &batch[..middle], depth)?;
                self.fetch_many(ui, &batch[middle..], depth)?;
            }
        }
        Ok(())
    }

    fn fetch_batch(&self, ui: &Ui, ids: &[String], depth: Option<u32>) -> Result<(), CommandError> {
        self.batches.set(self.batches.get() + 1);
        let phase = format!("Fetch #{}", self.batches.get());
        writeln!(
            ui.status(),
            "  {phase}: batching {} commit tips (depth {}).",
            ids.len(),
            depth.map_or("unshallow".to_owned(), |value| value.to_string())
        )?;
        // Git reads refspecs from stdin and records private negotiation tips itself.
        let input = ids
            .iter()
            .map(|id| format!("{id}:refs/kk-virtual-fetch/{id}\n"))
            .collect::<String>();
        let mut args = vec![
            "fetch".to_owned(),
            "--progress".to_owned(),
            "--stdin".to_owned(),
            "--no-tags".to_owned(),
            "--no-write-fetch-head".to_owned(),
            "--no-recurse-submodules".to_owned(),
        ];
        if let Some(depth) = depth {
            args.push(format!("--depth={depth}"));
        }
        if let Some(filter) = self.filter {
            args.push(format!("--filter={filter}"));
        }
        let mut failures = Vec::new();
        for url in &self.urls {
            // Partial fetches need a named promisor remote, including for local paths.
            let name = "kk-virtual-source";
            self.git
                .strings(&["config", &format!("remote.{name}.url"), url])?;
            if let Some(filter) = self.filter {
                self.git
                    .strings(&["config", &format!("remote.{name}.promisor"), "true"])?;
                self.git.strings(&[
                    "config",
                    &format!("remote.{name}.partialclonefilter"),
                    filter,
                ])?;
            }
            let mut request = args.clone();
            request.extend(["--".to_owned(), name.to_owned()]);
            match self.git.run_with_network(
                &request.iter().map(OsStr::new).collect::<Vec<_>>(),
                true,
                Some((ui, &phase)),
                Some(input.as_bytes()),
            ) {
                Ok(_) => {
                    self.fetched
                        .borrow_mut()
                        .extend(ids.iter().cloned().map(|id| (id, depth)));
                    let inventory = self.git.strings(&["count-objects", "-v"])?;
                    let inventory = String::from_utf8_lossy(&inventory);
                    let fields: BTreeMap<_, _> = inventory
                        .lines()
                        .filter_map(|line| line.split_once(": "))
                        .collect();
                    writeln!(
                        ui.status(),
                        "  Remote cache: {} loose objects, {} packed object entries (may include \
                         duplicates), {} packs, {} KiB; export total still unknown.",
                        fields.get("count").unwrap_or(&"unknown"),
                        fields.get("in-pack").unwrap_or(&"unknown"),
                        fields.get("packs").unwrap_or(&"unknown"),
                        fields.get("size-pack").unwrap_or(&"unknown")
                    )?;
                    return Ok(());
                }
                Err(error) => failures.push(error.error.to_string()),
            }
        }
        Err(user_error(failures.join("\n")))
    }
}

fn snapshot_available(
    source: &gix::Repository,
    destination: &gix::Repository,
    remote: Option<&gix::Repository>,
    tree: gix::ObjectId,
    blobs: bool,
    ui: &Ui,
    complete: &mut HashSet<gix::ObjectId>,
) -> bool {
    let mut last_report = Instant::now();
    let mut pending = vec![tree];
    let mut visited = HashSet::new();
    while let Some(id) = pending.pop() {
        if complete.contains(&id) || !visited.insert(id) {
            continue;
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            drop(writeln!(
                ui.status(),
                "  Checking snapshot: {} objects visited, {} queued checks; total unknown.",
                visited.len(),
                pending.len()
            ));
            last_report = Instant::now();
        }
        let object = source
            .find_object(id)
            .or_else(|_| destination.find_object(id))
            .or_else(|error| remote.map_or(Err(error), |repo| repo.find_object(id)));
        let Ok(object) = object else {
            return false;
        };
        if object.kind == gix::objs::Kind::Tree {
            let Ok(tree) = gix::objs::TreeRef::from_bytes(&object.data, source.object_hash())
            else {
                return false;
            };
            for entry in tree.entries {
                if !entry.mode.is_commit() && (entry.mode.is_tree() || blobs) {
                    pending.push(entry.oid.to_owned());
                }
            }
        }
    }
    complete.extend(visited);
    true
}

// Discover locally known missing frontiers before any network transfer. Unknown
// ancestors are supplied by Git; export still handles gaps discovered afterwards.
fn prefetch_missing(
    ui: &Ui,
    source: &gix::Repository,
    destination: &gix::Repository,
    downloaded: &gix::Repository,
    remote: &RemoteObjects,
    ids: &[String],
    depth: Option<u32>,
    trees: bool,
    blobs: bool,
    complete: &mut HashSet<gix::ObjectId>,
) -> Result<(), CommandError> {
    writeln!(
        ui.status(),
        "Planning remote objects from {} commit tips; total objects unknown...",
        ids.len()
    )?;
    let mut pending = ids
        .iter()
        .map(|id| {
            gix::ObjectId::from_hex(id.as_bytes())
                .map(|id| (id, 1u32))
                .map_err(|error| user_error(error.to_string()))
        })
        .collect::<Result<VecDeque<_>, _>>()?;
    let find_commit = |id| {
        source
            .find_commit(id)
            .or_else(|_| destination.find_commit(id))
            .or_else(|_| downloaded.find_commit(id))
    };
    let mut visited = HashSet::new();
    let mut requests: BTreeMap<Option<u32>, BTreeSet<String>> = BTreeMap::new();
    let mut last_report = Instant::now();
    while let Some((id, layer)) = pending.pop_front() {
        if !visited.insert(id) {
            continue;
        }
        let remaining = depth.map(|limit| limit.saturating_sub(layer).saturating_add(1));
        let commit = find_commit(id);
        let mut parents = Vec::new();
        let needs_fetch = if let Ok(commit) = commit {
            if !depth.is_some_and(|limit| layer >= limit) {
                parents.extend(commit.parent_ids().map(|parent| parent.detach()));
            }
            let missing_history = parents.iter().any(|id| find_commit(*id).is_err());
            missing_history
                || (trees
                    && !snapshot_available(
                        source,
                        destination,
                        Some(downloaded),
                        commit
                            .tree_id()
                            .map_err(|error| user_error(error.to_string()))?
                            .detach(),
                        blobs,
                        ui,
                        complete,
                    ))
        } else {
            true
        };
        if needs_fetch {
            requests
                .entry(remaining)
                .or_default()
                .insert(id.to_string());
        } else {
            pending.extend(
                parents
                    .into_iter()
                    .map(|parent| (parent, layer.saturating_add(1))),
            );
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            writeln!(
                ui.status(),
                "  Remote plan: {} local commits checked, {} queued checks, {} missing tips found.",
                visited.len(),
                pending.len(),
                requests.values().map(BTreeSet::len).sum::<usize>()
            )?;
            last_report = Instant::now();
        }
    }
    let tips: usize = requests.values().map(BTreeSet::len).sum();
    let batches: usize = requests
        .values()
        .map(|ids| ids.len().div_ceil(RemoteObjects::BATCH_SIZE))
        .sum();
    writeln!(
        ui.status(),
        "  Planned remote fetch: {tips} missing commit tips in {batches} batches (up to {} tips \
         per batch).",
        RemoteObjects::BATCH_SIZE
    )?;
    let mut completed = 0;
    let mut batch_number = 0;
    // Deeper requests first, so later batches can negotiate already supplied ancestors.
    for (depth, ids) in requests.into_iter().rev() {
        let ids: Vec<_> = ids.into_iter().collect();
        for batch in ids.chunks(RemoteObjects::BATCH_SIZE) {
            batch_number += 1;
            writeln!(
                ui.status(),
                "  Download plan: batch {}/{batches}, {} commit tips; {completed}/{tips} tips \
                 completed.",
                batch_number,
                batch.len()
            )?;
            remote.fetch_many(ui, batch, depth)?;
            completed += batch.len();
        }
    }
    writeln!(
        ui.status(),
        "  Remote prefetch complete: {completed}/{tips} planned tips."
    )?;
    Ok(())
}

// Copy the selected graph, stopping at source boundaries or the requested depth.
fn export_snapshots(
    ui: &Ui,
    source: &gix::Repository,
    destination: &gix::Repository,
    previous_objects: &Path,
    ids: &[String],
    depth: Option<u32>,
    trees: bool,
    blobs: bool,
    remote: Option<&RemoteObjects>,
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
    let remote_repo = remote
        .map(|remote| gix::open(&remote.git.metadata))
        .transpose()
        .map_err(|error| user_error(error.to_string()))?;
    let mut complete_snapshots = HashSet::new();
    if let (Some(remote), Some(remote_repo)) = (remote, remote_repo.as_ref()) {
        prefetch_missing(
            ui,
            source,
            destination,
            remote_repo,
            remote,
            ids,
            depth,
            trees,
            blobs,
            &mut complete_snapshots,
        )?;
    }
    let mut exported_boundaries = Vec::new();
    let mut visited = HashSet::new();
    let mut reused = 0;
    let mut processed = 0;
    writeln!(
        ui.status(),
        "  Starting export pass: {} commit tips; total objects unknown.",
        ids.len()
    )?;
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
        if kind == gix::objs::Kind::Commit {
            if let Some(remote) = remote {
                let commit = source
                    .find_commit(id)
                    .or_else(|_| destination.find_commit(id))
                    .or_else(|error| {
                        remote_repo
                            .as_ref()
                            .map_or(Err(error), |repo| repo.find_commit(id))
                    });
                let needs_snapshot = trees
                    && commit.as_ref().is_ok_and(|commit| {
                        commit.tree_id().is_ok_and(|tree| {
                            !snapshot_available(
                                source,
                                destination,
                                remote_repo.as_ref(),
                                tree.detach(),
                                blobs,
                                ui,
                                &mut complete_snapshots,
                            )
                        })
                    });
                let needs_history = boundaries.contains(&hex)
                    && !depth.is_some_and(|limit| layer >= limit)
                    && commit.as_ref().is_ok_and(|commit| {
                        commit.parent_ids().any(|parent| {
                            let parent = parent.detach();
                            source.find_commit(parent).is_err()
                                && destination.find_commit(parent).is_err()
                                && remote_repo
                                    .as_ref()
                                    .is_none_or(|repo| repo.find_commit(parent).is_err())
                        })
                    });
                if needs_history || commit.is_err() || needs_snapshot {
                    writeln!(
                        ui.status(),
                        "  Fetching missing history or snapshot for {hex}..."
                    )?;
                    writeln!(
                        ui.status(),
                        "  Export paused for fetch: {} objects processed ({} reused), {} queued \
                         checks; total unknown.",
                        processed,
                        reused,
                        pending.len()
                    )?;
                    remote.fetch(
                        ui,
                        &hex,
                        depth.map(|limit| limit.saturating_sub(layer).saturating_add(1)),
                    )?;
                }
            }
        }
        // Trees and commits must still be read to enumerate their snapshot closure.
        if kind != gix::objs::Kind::Blob || !reusable {
            let object = source
                .find_object(id)
                .or_else(|_| destination.find_object(id))
                .or_else(|error| {
                    remote_repo
                        .as_ref()
                        .map_or(Err(error), |repo| repo.find_object(id))
                })
                .map_err(|error| user_error(error.to_string()))?;
            if object.kind != kind {
                return Err(user_error(format!("Unexpected object type for {id}")));
            }
            match kind {
                gix::objs::Kind::Commit => {
                    let commit = source
                        .find_commit(id)
                        .or_else(|_| destination.find_commit(id))
                        .or_else(|error| {
                            remote_repo
                                .as_ref()
                                .map_or(Err(error), |repo| repo.find_commit(id))
                        })
                        .map_err(|error| user_error(error.to_string()))?;
                    let tree = commit
                        .tree_id()
                        .map_err(|error| user_error(error.to_string()))?;
                    if trees {
                        pending.push_back((tree.detach(), gix::objs::Kind::Tree, layer));
                    }
                    if depth.is_some_and(|limit| layer >= limit)
                        || (remote.is_none() && boundaries.contains(&hex))
                    {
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
        processed += 1;
        if last_report.elapsed() >= Duration::from_secs(1) {
            writeln!(
                ui.status(),
                "  Export: {} objects processed ({} reused), {} queued checks; total unknown.",
                processed,
                reused,
                pending.len()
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
        processed,
        reused
    )?;

    Ok(())
}

fn generate(
    ui: &Ui,
    workspace: &WorkspaceCommandHelper,
    request: &Parameters,
    from_remote: Option<Option<&str>>,
    module: Option<&ModuleView>,
) -> Result<(), CommandError> {
    let root = module.map_or(workspace.workspace_root(), |module| module.root.as_path());
    let metadata = module.map_or_else(|| root.join(".kk"), |module| module.metadata.clone());
    fs::create_dir_all(&metadata)?;
    writeln!(ui.status(), "Waiting for virtual Git generation lock...")?;
    let _lock = FileLock::lock(metadata.join("virtual-git.lock"))
        .map_err(|error| user_error(error.to_string()))?;
    recover(root, &metadata)?;
    validate_destination(root)?;
    let parameters = Parameters::load_at(root, &metadata)?.merge(request);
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
    let store = module.map_or(repo.store(), |module| &module.store);
    let commit = store.get_commit(match module {
        Some(module) => &module.head,
        None => workspace
            .get_wc_commit_id()
            .ok_or_else(|| user_error("No working commit"))?,
    })?;
    if (module.is_none() && commit.parent_ids().len() != 1) || commit.has_conflict() {
        return Err(user_error(
            "Virtual Git requires one parent and no conflicts",
        ));
    }
    let source = jj_lib::git::get_git_repo(store)?;
    let parent = if module.is_some() {
        commit.id()
    } else {
        &commit.parent_ids()[0]
    };
    let root_id = store.root_commit_id();
    let mut refs = BTreeMap::new();
    if module.is_none() {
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
    }

    let staging = tempfile::Builder::new()
        .prefix("virtual-git-")
        .tempdir_in(&metadata)?;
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

    let remote_storage = tempfile::Builder::new()
        .prefix("virtual-git-fetch-")
        .tempdir_in(&metadata)?;
    let remote = from_remote
        .map(|name| {
            let names = if let Some(name) = name {
                vec![name.to_owned()]
            } else {
                let expression = super::fetch::get_default_fetch_remotes_for_store(
                    ui,
                    workspace.settings(),
                    store,
                )?;
                let matcher = expression.to_matcher();
                jj_lib::git::get_all_remote_names(store)?
                    .into_iter()
                    .filter(|name| matcher.is_match(name.as_str()))
                    .map(|name| name.as_str().to_owned())
                    .collect()
            };
            if names.is_empty() {
                return Err(user_error("No git remotes to fetch from"));
            }
            let mut urls = Vec::new();
            for name in names {
                let remote = jj_lib::git::try_find_active_remote(&source, RemoteName::new(&name))?
                    .ok_or_else(|| user_error(format!("No such kk remote: {name}")))?;
                let url = remote
                    .url(gix::remote::Direction::Fetch)
                    .ok_or_else(|| user_error(format!("No fetch URL for kk remote: {name}")))?;
                urls.push(url.to_string());
            }
            let fetch_git = Git {
                executable: git.executable.clone(),
                metadata: remote_storage.path().to_owned(),
                root: root.to_owned(),
            };
            fetch_git.strings(&[
                "init",
                "--quiet",
                "--template=",
                &format!("--object-format={format}"),
            ])?;
            Ok::<_, CommandError>(RemoteObjects {
                git: fetch_git,
                urls,
                filter: if blobs {
                    None
                } else if trees {
                    Some("blob:none")
                } else {
                    Some("tree:0")
                },
                fetched: Default::default(),
                batches: Default::default(),
            })
        })
        .transpose()?;

    writeln!(
        ui.status(),
        "Retaining objects from the previous virtual Git view..."
    )?;
    let mut retained_files = 0;
    retain_objects(
        &root.join(".git/objects"),
        &staging.path().join("objects"),
        ui,
        &mut retained_files,
        &mut Instant::now(),
    )?;
    writeln!(
        ui.status(),
        "  Retained {retained_files} prior object files."
    )?;

    // Select the tips whose history or depth-one snapshots will be exported.
    let mut ids: Vec<_> = refs.values().cloned().collect();
    if parent != root_id {
        ids.push(parent.hex());
    }
    ids.sort();
    ids.dedup();
    writeln!(
        ui.status(),
        "Exporting history and snapshots from {} commit tips...",
        ids.len()
    )?;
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
            remote.as_ref(),
        )?;
    }
    let mut commits = ids.iter().cloned().collect::<HashSet<_>>();
    // Existing commit edges are never hidden merely because the requested window is smaller.
    let combined = gix::open(staging.path()).map_err(|error| user_error(error.to_string()))?;
    let mut shallow = Vec::new();
    let inventory = git.strings_with_progress(
        ui,
        "Scanning exported object inventory",
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype)",
        ],
    )?;
    let mut last_report = Instant::now();
    for (scanned, line) in String::from_utf8_lossy(&inventory).lines().enumerate() {
        if last_report.elapsed() >= Duration::from_secs(1) {
            writeln!(
                ui.status(),
                "  Inventory: {} object records scanned; {} commit IDs collected.",
                scanned,
                commits.len()
            )?;
            last_report = Instant::now();
        }
        if let Some(id) = line.strip_suffix(" commit") {
            commits.insert(id.to_owned());
        }
    }
    writeln!(
        ui.status(),
        "Validating history boundaries for {} commits...",
        commits.len()
    )?;
    let mut last_report = Instant::now();
    for (checked, id) in commits.iter().enumerate() {
        if last_report.elapsed() >= Duration::from_secs(1) {
            writeln!(
                ui.status(),
                "  History boundaries: {checked}/{} commits checked.",
                commits.len()
            )?;
            last_report = Instant::now();
        }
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
        writeln!(ui.status(), "Completing snapshots for retained history...")?;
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
            remote.as_ref(),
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
    let total_refs = refs.len();
    writeln!(ui.status(), "Writing {total_refs} references...")?;
    let mut last_report = Instant::now();
    for (written, (name, id)) in refs.into_iter().enumerate() {
        if last_report.elapsed() >= Duration::from_secs(1) {
            writeln!(ui.status(), "  References: {written}/{total_refs} written.")?;
            last_report = Instant::now();
        }
        git.strings(&["update-ref", &name, &id])?;
    }
    for name in jj_lib::git::get_all_remote_names(store)? {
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
            git.strings_with_progress(ui, "Building index", &["read-tree", "--empty"])?;
        }
    } else {
        fs::write(staging.path().join("HEAD"), format!("{}\n", parent.hex()))?;
        if blobs {
            git.strings_with_progress(ui, "Building index", &["read-tree", &parent.hex()])?;
        }
    }

    writeln!(ui.status(), "Publishing virtual Git metadata...")?;
    // Everything above is isolated. Preserve the old view until the replacement is ready.
    validate_destination(root)?;
    let backup = metadata.join("virtual-git.old");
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
    recover(root, &metadata)?;

    Ok(())
}
