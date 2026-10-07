// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

struct ListNode {
    id: jj_lib::metadata::Identity,
    commit: jj_lib::commit::Commit,
    modules: Vec<jj_lib::submodule::Submodule>,
    directory: PathBuf,
    prefix: String,
    loaded: bool,
}

struct Listing<'a> {
    ui: &'a Ui,
    parent: &'a WorkspaceCommandHelper,
    registry: &'a ManagedModules,
    recursive: bool,
}

pub(in crate::commands::submodule) async fn list(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    args: &super::super::PathsArgs,
) -> Result<(), CommandError> {
    let registry = registry(parent)?;
    let commit = parent
        .repo()
        .store()
        .get_commit_async(
            parent
                .get_wc_commit_id()
                .ok_or_else(|| user_error("No owner working-copy revision"))?,
        )
        .await?;
    let listing = Listing {
        ui,
        parent,
        registry: &registry,
        recursive: args.recursive,
    };
    listing
        .print(ListNode {
            id: ROOT,
            commit,
            modules: super::super::select(parent, &args.paths)?,
            directory: parent.workspace_root().to_owned(),
            prefix: String::new(),
            loaded: true,
        })
        .await
}

impl Listing<'_> {
    fn print(
        &self,
        node: ListNode,
    ) -> futures::future::LocalBoxFuture<'_, Result<(), CommandError>> {
        Box::pin(async move {
            let states =
                jj_lib::submodule::SubmoduleStates::load_managed(&self.registry.scope(node.id))?;
            let placements = self
                .registry
                .placements(node.id)?
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>();
            for module in node.modules {
                let display = format!("{}{}", node.prefix, module.path.as_internal_file_string());
                let value = node.commit.tree().path_value(&module.path).await?;
                let expected = match value.as_normal() {
                    Some(jj_lib::backend::TreeValue::GitSubmodule(pin)) => Some(pin.clone()),
                    _ => None,
                };
                let state = states.modules.get(module.path.as_internal_file_string());
                let mut store = None;
                let mut actual = None;
                let mut source_matches = true;
                let id = placements.get(&module.path).copied();
                let checkout = read_checkout(self.registry, id)?;
                if node.loaded && expected.is_some() {
                    let path =
                        jj_lib::repo_path::RepoPathBuf::from_internal_string(display.clone())
                            .map_err(user_error)?;
                    diagnostics::warn_unmanaged(
                        self.ui,
                        self.parent.workspace_root(),
                        &path,
                        &checkout,
                    )?;
                }
                let unloaded_in_place = matches!(checkout, CheckoutState::UnloadedInPlace(_));
                let saved = checkout.pin().cloned();
                if let Some(id) = id {
                    let descriptor = self.registry.get(id)?;
                    source_matches = descriptor.name == module.name
                        && descriptor.url
                            == jj_lib::submodule::resolve_url_for_store(
                                &node.directory,
                                node.commit.store(),
                                &module.url,
                            )?;
                    store = Some(
                        self.registry
                            .load_store(id, self.parent.settings())
                            .map_err(|err| {
                                user_error_with_message("Failed to open managed module", err)
                            })?,
                    );
                    if node.loaded
                        && checkout.loaded()
                        && node
                            .directory
                            .join(module.path.as_internal_file_string())
                            .is_dir()
                    {
                        actual = saved.clone();
                    }
                }
                let expected_commit = if let (Some(store), Some(pin)) = (&store, &expected) {
                    store.get_commit_async(pin).await.ok()
                } else {
                    None
                };
                let actual_commit = if let (Some(store), Some(pin)) = (&store, &actual) {
                    Some(store.get_commit_async(pin).await?)
                } else {
                    None
                };
                let cached = id.is_some_and(|id| {
                    !node.loaded
                        || self
                            .parent
                            .workspace_root()
                            .join(ManagedModules::unloaded_path(id))
                            .is_dir()
                });
                let expected_hex = expected
                    .as_ref()
                    .map(|pin| pin.hex())
                    .unwrap_or_else(|| "-".into());
                let label = if value.as_resolved().is_none()
                    || actual_commit
                        .as_ref()
                        .is_some_and(|commit| commit.has_conflict())
                {
                    "conflicted"
                } else if actual.is_none() && (cached || unloaded_in_place) {
                    "unloaded"
                } else if state.is_none() {
                    "uninitialized"
                } else if actual.is_none() {
                    "not-checked-out"
                } else if !source_matches
                    || state.and_then(|state| state.recorded.as_ref()) != Some(&expected_hex)
                {
                    "different"
                } else if expected != actual
                    || state.and_then(|state| state.checkout.as_ref())
                        != actual.as_ref().map(|pin| pin.hex()).as_ref()
                {
                    "local-work"
                } else {
                    "synced"
                };
                {
                    let store = store.clone();
                    let prefixes =
                        jj_lib::id_prefix::IdPrefixContext::from_commit_change_ids_loader(
                            move || {
                                let Some(store) = &store else {
                                    return Ok(Vec::new());
                                };
                                let backend =
                                    jj_lib::git::get_git_backend(store).map_err(|error| {
                                        jj_lib::backend::BackendError::Other(error.into())
                                    })?;
                                pollster::block_on(backend.managed_commit_change_ids())
                            },
                        );
                    let language = self
                        .parent
                        .env()
                        .commit_template_language(self.parent.repo().as_ref(), &prefixes);
                    let template = if expected_commit.is_some() || actual_commit.is_some() {
                        Some(self.parent.parse_template(
                        self.ui,
                        &language,
                        "format_short_change_id(change_id) ++ \" \" ++ format_short_commit_id(commit_id)",
                        )?)
                    } else {
                        None
                    };
                    let mut output = self.ui.stdout_formatter().into_labeled("submodule");
                    write!(output.labeled("status").labeled(label), "{label}")?;
                    write!(output, " ")?;
                    write!(output.labeled("path"), "{display}")?;
                    write!(output, " ")?;
                    if let Some(commit) = &expected_commit {
                        template.as_ref().unwrap().format(commit, &mut **output)?;
                    } else {
                        write!(output, "- {expected_hex}")?;
                    }
                    write!(output, " ")?;
                    if let Some(commit) = &actual_commit {
                        template
                            .as_ref()
                            .unwrap()
                            .format(commit, *output.labeled("working_copy"))?;
                    } else {
                        write!(output, "- -")?;
                    }
                    writeln!(output)?;
                }
                if self.recursive
                    && let (Some(id), Some(store)) = (id, store)
                {
                    let current = if let Some(commit) = actual_commit.or(expected_commit) {
                        Some(commit)
                    } else if let Some(pin) = saved {
                        store.get_commit_async(&pin).await.ok()
                    } else {
                        None
                    };
                    if let Some(commit) = current {
                        let modules = modules_in_commit(&commit).await?;
                        self.print(ListNode {
                            id,
                            commit,
                            modules,
                            directory: node.directory.join(module.path.as_internal_file_string()),
                            prefix: format!("{display}/"),
                            loaded: node.loaded && actual.is_some(),
                        })
                        .await?;
                    }
                }
            }
            Ok(())
        })
    }
}
