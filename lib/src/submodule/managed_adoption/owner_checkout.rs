// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! The root checkout that must complete before publishing an adoption.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::Arc;

use futures::{AsyncReadExt as _, StreamExt as _};
use jj_local_util::metadata::{Identity, MetadataSession, ROOT};
use prost::Message as _;
use serde::{Deserialize, Serialize};

use crate::backend::{CommitId, TreeValue};
use crate::commit::Commit;
use crate::local_working_copy::LocalWorkingCopy;
use crate::managed_workspace_store::ManagedWorkspaceStore;
use crate::object_id::ObjectId as _;
use crate::op_store::OperationId;
use crate::repo::RepoLoader;
use crate::repo_path::RepoPathBuf;
use crate::settings::UserSettings;
use crate::submodule::ModulesFile;
use crate::submodule::managed::ManagedModules;
use crate::submodule::managed_working_copy::ManagedModuleWorkingCopy;
use crate::working_copy::WorkingCopy as _;

/// Captured in the same journal as native moves, never published separately.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerCheckout {
    commit: Vec<u8>,
    operation: Vec<u8>,
    module: Identity,
    path: String,
    declarations_before: Option<Vec<u8>>,
    declarations_after: Vec<u8>,
}

impl OwnerCheckout {
    /// Validate the operation and desired gitlink against the imported, frozen
    /// primary pin. All metadata must use the destination's one staged session.
    pub async fn prepare(
        owner: &Arc<MetadataSession>,
        repository: &Path,
        root: &Path,
        workspace: Identity,
        module: Identity,
        path: &str,
        loader: &RepoLoader,
        commit: &Commit,
        operation: &OperationId,
    ) -> io::Result<Self> {
        super::alias::validate_owner_root(root, repository, workspace)?;
        let mut target = Self {
            commit: commit.id().to_bytes(),
            operation: operation.to_bytes(),
            module,
            path: path.to_owned(),
            declarations_before: read_declarations(root)?,
            declarations_after: Vec::new(),
        };
        let (commit, declarations) = target
            .validate(owner, repository, workspace, loader)
            .await?;
        let wc = LocalWorkingCopy::load_managed(
            loader.store().clone(),
            root.to_owned(),
            root.join(".kk/working_copy"),
            loader.settings(),
            owner.scope(ROOT, workspace),
        )
        .map_err(io::Error::other)?;
        let locked = wc.start_mutation().await.map_err(io::Error::other)?;
        target.validate_tree(locked.old_tree(), &commit).await?;
        target.declarations_after = declarations;
        Ok(target)
    }

    /// Recovery writes only the prepared root tree; imported module files keep
    /// their dirty contents and are not independently snapshotted or checked out.
    pub async fn recover(
        &self,
        owner: &Arc<MetadataSession>,
        repository: &Path,
        root: &Path,
        workspace: Identity,
        settings: &UserSettings,
        loader: &RepoLoader,
    ) -> io::Result<()> {
        super::alias::validate_owner_root(root, repository, workspace)?;
        let (commit, declarations) = self.validate(owner, repository, workspace, loader).await?;
        if declarations != self.declarations_after {
            return Err(invalid("Prepared declarations disagree with root commit"));
        }
        let names = ManagedWorkspaceStore::new(repository.to_owned(), owner.scope(ROOT, ROOT));
        let name = names.workspace_name(workspace).map_err(io::Error::other)?;
        let wc = LocalWorkingCopy::load_managed(
            loader.store().clone(),
            root.to_owned(),
            root.join(".kk/working_copy"),
            settings,
            owner.scope(ROOT, workspace),
        )
        .map_err(io::Error::other)?;
        let mut locked = wc.start_mutation().await.map_err(io::Error::other)?;
        self.validate_tree(locked.old_tree(), &commit).await?;
        self.materialize(root)?;
        locked.rename_workspace(name);
        locked.recover(&commit).await.map_err(io::Error::other)?;
        locked
            .finish(OperationId::new(self.operation.clone()))
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// The coordinator calls this immediately before its single owner commit.
    pub fn check_completed(
        &self,
        owner: &MetadataSession,
        root: &Path,
        workspace: Identity,
    ) -> io::Result<()> {
        let bytes = owner
            .scope(ROOT, workspace)
            .record("checkout", b"")
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("Owner checkout is missing"))?;
        let checkout = jj_local_working_copy::protos::local_working_copy::Checkout::decode(bytes.as_slice())
            .map_err(io::Error::other)?;
        if checkout.operation_id != self.operation
            || read_declarations(root)?.as_deref() != Some(self.declarations_after.as_slice())
        {
            return Err(invalid("Owner checkout has not completed adoption"));
        }
        Ok(())
    }

    async fn validate_tree(
        &self,
        old_tree: &crate::merged_tree::MergedTree,
        commit: &Commit,
    ) -> io::Result<()> {
        let new_tree = commit.tree();
        let mut differences = old_tree.diff(&new_tree, &crate::matchers::EverythingMatcher);
        while let Some(entry) = differences.next().await {
            entry.values.map_err(io::Error::other)?;
            if entry.path.as_internal_file_string() != ".gitmodules"
                && entry.path.as_internal_file_string() != self.path
            {
                return Err(invalid("Adoption root target changes an unrelated file"));
            }
        }
        Ok(())
    }

    fn materialize(&self, root: &Path) -> io::Result<()> {
        let current = read_declarations(root)?;
        if current.as_deref() != Some(self.declarations_after.as_slice()) {
            if current != self.declarations_before {
                return Err(invalid("Root declarations changed during adoption"));
            }
            let mut temporary = tempfile::NamedTempFile::new_in(root)?;
            temporary.write_all(&self.declarations_after)?;
            temporary.as_file().sync_all()?;
            let path = root.join(".gitmodules");
            if current.is_none() {
                temporary
                    .persist_noclobber(path)
                    .map_err(|error| error.error)?;
            } else {
                temporary.persist(path).map_err(|error| error.error)?;
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let path = root.join(".gitmodules");
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_file() {
                return Err(invalid("Root declarations must be a regular file"));
            }
            let mut permissions = metadata.permissions();
            if permissions.mode() & 0o111 != 0 {
                permissions.set_mode(permissions.mode() & !0o111);
                fs::set_permissions(&path, permissions)?;
                fs::File::open(path)?.sync_all()?;
            }
            fs::File::open(root)?.sync_all()?;
        }
        Ok(())
    }

    async fn validate(
        &self,
        owner: &Arc<MetadataSession>,
        repository: &Path,
        workspace: Identity,
        loader: &RepoLoader,
    ) -> io::Result<(Commit, Vec<u8>)> {
        if self.module == ROOT
            || workspace == ROOT
            || !loader
                .owner_metadata()
                .is_some_and(|actual| Arc::ptr_eq(actual, owner))
            || !loader
                .store()
                .backend_impl::<crate::git_backend::GitBackend>()
                .is_some_and(|backend| backend.is_managed_by(&owner.scope(ROOT, ROOT)))
        {
            return Err(invalid(
                "Adoption root target must use the destination owner session",
            ));
        }
        let path = crate::submodule::validate_path(&self.path).map_err(io::Error::other)?;
        let names = ManagedWorkspaceStore::new(repository.to_owned(), owner.scope(ROOT, ROOT));
        let name = names.workspace_name(workspace).map_err(io::Error::other)?;
        let operation = loader
            .op_store()
            .read_operation(&OperationId::new(self.operation.clone()))
            .await
            .map_err(io::Error::other)?;
        let view = loader
            .op_store()
            .read_view(&operation.view_id)
            .await
            .map_err(io::Error::other)?;
        let commit_id = CommitId::new(self.commit.clone());
        if view.wc_commit_ids.get(&name) != Some(&commit_id) {
            return Err(invalid(
                "Adoption operation does not select its root target",
            ));
        }
        let commit = loader
            .store()
            .get_commit_async(&commit_id)
            .await
            .map_err(io::Error::other)?;
        let registry = ManagedModules::new(repository.to_owned(), workspace, owner.clone());
        let descriptor = registry.get(self.module)?;
        if descriptor.parent != ROOT
            || registry
                .scope(ROOT)
                .record("module-paths", &self.module)
                .map_err(io::Error::other)?
                .as_deref()
                != Some(self.path.as_bytes())
        {
            return Err(invalid(
                "Adoption module placement disagrees with root target",
            ));
        }
        let pin = ManagedModuleWorkingCopy::saved_commit(&registry.scope(self.module))
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("Imported primary pin is missing"))?;
        let value = commit
            .tree()
            .path_value(&path)
            .await
            .map_err(io::Error::other)?;
        if value.as_resolved().and_then(Option::as_ref) != Some(&TreeValue::GitSubmodule(pin)) {
            return Err(invalid(
                "Adoption root gitlink disagrees with frozen primary pin",
            ));
        }
        let declarations =
            RepoPathBuf::from_internal_string(".gitmodules").map_err(io::Error::other)?;
        let value = commit
            .tree()
            .path_value(&declarations)
            .await
            .map_err(io::Error::other)?;
        let Some(TreeValue::File {
            id,
            executable: false,
            ..
        }) = value.as_resolved().and_then(Option::as_ref)
        else {
            return Err(invalid(
                "Adoption root requires non-executable resolved submodule declarations",
            ));
        };
        let mut bytes = Vec::new();
        loader
            .store()
            .read_file(&declarations, id)
            .await
            .map_err(io::Error::other)?
            .read_to_end(&mut bytes)
            .await?;
        if !ModulesFile::parse(&bytes)
            .map_err(io::Error::other)?
            .modules()
            .map_err(io::Error::other)?
            .iter()
            .any(|entry| entry.path == path && entry.name == descriptor.name)
        {
            return Err(invalid(
                "Adopted module declaration is missing from root target",
            ));
        }
        Ok((commit, bytes))
    }
}

fn read_declarations(root: &Path) -> io::Result<Option<Vec<u8>>> {
    let path = root.join(".gitmodules");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => fs::read(path).map(Some),
        Ok(_) => Err(invalid("Root declarations must be a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::CopyId;
    use crate::merged_tree_builder::MergedTreeBuilder;
    use crate::ref_name::WorkspaceName;
    use crate::repo::Repo as _;
    use crate::workspace::Workspace;
    use pollster::FutureExt as _;

    #[test]
    fn root_target_is_checked_and_recovered_without_overwriting_module_files()
    -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = directory.path().join("root");
        fs::create_dir(&root)?;
        let mut config = crate::config::StackedConfig::with_defaults();
        config.add_layer(crate::config::ConfigLayer::parse(
            crate::config::ConfigSource::User,
            "user.name='Test User'\nuser.email='test@example.invalid'\n",
        )?);
        let settings = UserSettings::from_config_and_home_dir(config, None)?;
        let (_, repo) = Workspace::init_owned_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
            &crate::default_backend_factories::default_backend_factories(),
        )
        .block_on()?;
        let repository = root.join(".kk/repo");
        let owner = repo.loader().owner_metadata().unwrap().clone();
        owner.begin()?;
        let names = ManagedWorkspaceStore::new(repository.clone(), owner.scope(ROOT, ROOT));
        let workspace = names.workspace_id(WorkspaceName::DEFAULT)?.unwrap();
        let registry = ManagedModules::new(repository.clone(), workspace, owner.clone());
        let path = crate::submodule::validate_path("child")?;
        let module = registry.register(ROOT, "child", "native-source")?;
        registry.place(ROOT, &path, module.id)?;
        let current = repo.store().get_commit(
            repo.view()
                .get_wc_commit_id(WorkspaceName::DEFAULT)
                .unwrap(),
        )?;
        let pin = current.id().clone();
        let checkout = serde_json::to_vec(
            &serde_json::json!({"commit":pin.to_bytes(),"owner_change":null,"loaded":true}),
        )?;
        registry
            .scope(module.id)
            .set_record("module-checkout", b"", Some(checkout.clone()))?;
        let modules_path = RepoPathBuf::from_internal_string(".gitmodules")?;
        let mut declarations = ModulesFile::parse(b"")?;
        declarations.add(&path, "native-source")?;
        let bytes = declarations.to_bytes();
        let id = repo
            .store()
            .write_file(&modules_path, &mut bytes.as_slice())
            .block_on()?;
        let mut tree = MergedTreeBuilder::new(current.tree());
        tree.set_or_remove(
            modules_path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::new(vec![]),
            }),
        );
        tree.set_or_remove(path.clone(), Some(TreeValue::GitSubmodule(pin)));
        let tree = tree.write_tree().block_on()?;
        let mut tx = repo.start_transaction();
        let target_commit = tx
            .repo_mut()
            .new_commit(vec![current.id().clone()], tree)
            .write()
            .block_on()?;
        tx.repo_mut().set_wc_commit(
            WorkspaceName::DEFAULT.to_owned(),
            target_commit.id().clone(),
        )?;
        let staged = tx.commit("adopt child").block_on()?;
        let target = OwnerCheckout::prepare(
            &owner,
            &repository,
            &root,
            workspace,
            module.id,
            "child",
            staged.loader(),
            &target_commit,
            staged.op_id(),
        )
        .block_on()?;
        assert!(target.check_completed(&owner, &root, workspace).is_err());
        assert!(
            OwnerCheckout::prepare(
                &owner,
                &repository,
                &root,
                workspace,
                module.id,
                "wrong",
                staged.loader(),
                &target_commit,
                staged.op_id()
            )
            .block_on()
            .is_err()
        );
        assert!(
            OwnerCheckout::prepare(
                &owner,
                &repository,
                &root,
                workspace,
                module.id,
                "child",
                staged.loader(),
                &target_commit,
                repo.op_id()
            )
            .block_on()
            .is_err()
        );
        registry
            .scope(module.id)
            .set_record("module-checkout", b"", None)?;
        assert!(
            target
                .validate(&owner, &repository, workspace, staged.loader())
                .block_on()
                .is_err()
        );
        registry
            .scope(module.id)
            .set_record("module-checkout", b"", Some(checkout))?;
        fs::create_dir(root.join("child"))?;
        fs::write(root.join("child/dirty"), b"module edits")?;
        let target: OwnerCheckout = serde_json::from_slice(&serde_json::to_vec(&target)?)?;
        fs::write(root.join(".gitmodules"), b"unexpected user edits")?;
        assert!(target.materialize(&root).is_err());
        assert_eq!(
            fs::read(root.join(".gitmodules"))?,
            b"unexpected user edits"
        );
        fs::remove_file(root.join(".gitmodules"))?;
        assert!(target.check_completed(&owner, &root, workspace).is_err());
        for _ in 0..2 {
            target
                .recover(
                    &owner,
                    &repository,
                    &root,
                    workspace,
                    &settings,
                    staged.loader(),
                )
                .block_on()?;
            target.check_completed(&owner, &root, workspace)?;
            assert_eq!(fs::read(root.join("child/dirty"))?, b"module edits");
            assert_eq!(fs::read(root.join(".gitmodules"))?, bytes);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let path = root.join(".gitmodules");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            target.materialize(&root)?;
            assert_eq!(fs::metadata(path)?.permissions().mode() & 0o111, 0);
        }
        let mut unrelated = MergedTreeBuilder::new(target_commit.tree());
        unrelated.set_or_remove(
            RepoPathBuf::from_internal_string("unexpected")?,
            Some(TreeValue::GitSubmodule(current.id().clone())),
        );
        let mut tx = staged.start_transaction();
        let bad_commit = tx
            .repo_mut()
            .new_commit(
                vec![target_commit.id().clone()],
                unrelated.write_tree().block_on()?,
            )
            .write()
            .block_on()?;
        tx.repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), bad_commit.id().clone())?;
        let bad_repo = tx.commit("invalid adoption target").block_on()?;
        assert!(
            OwnerCheckout::prepare(
                &owner,
                &repository,
                &root,
                workspace,
                module.id,
                "child",
                bad_repo.loader(),
                &bad_commit,
                bad_repo.op_id(),
            )
            .block_on()
            .is_err()
        );
        owner.abort();
        Ok(())
    }
}
