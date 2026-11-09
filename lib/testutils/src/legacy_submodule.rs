// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Legacy on-disk fixtures, independent of the CLI's current default format.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use jj_lib::submodule::{SubmoduleState, SubmoduleStates};
use jj_lib::workspace::Workspace;
use jj_lib::workspace_store::WorkspaceStore as _;
use serde::Serialize;

#[derive(Serialize)]
struct Source {
    name: String,
    url: String,
}

#[derive(Serialize)]
struct Binding {
    key: String,
    workspace: String,
    initialized: bool,
    checkout: String,
}

/// Creates a root, child and nested child with native legacy operation stores.
/// Each child has an additional unrecorded file. A cached fixture moves only the
/// outer child directory, retaining the nested child's loaded state inside it.
pub async fn init(root: &Path, cached: bool) -> crate::TestResult {
    let settings = crate::user_settings();
    fs::create_dir_all(root)?;
    let root = fs::canonicalize(root)?;
    let roots = [root.clone(), root.join("child"), root.join("child/nested")];
    let mut nodes = Vec::new();
    for path in &roots {
        fs::create_dir_all(path)?;
        nodes.push(
            Workspace::init_internal_git(
                &settings,
                path,
                WorkspaceName::DEFAULT,
                gix::hash::Kind::Sha1,
            )
            .await?,
        );
    }
    let names = ["child", "nested"];
    let urls = [
        root.parent().unwrap().join("child-source.git"),
        root.parent().unwrap().join("nested-source.git"),
    ];
    for path in &urls {
        crate::git::init_bare(path);
    }
    let mut commits: Vec<Option<jj_lib::backend::CommitId>> = vec![None, None, None];
    for index in (0..nodes.len()).rev() {
        let (workspace, repo) = &mut nodes[index];
        let mut tree = crate::TestTreeBuilder::new(repo.store().clone());
        tree.file(
            RepoPath::from_internal_string("file")?,
            "recorded contents\n",
        );
        if index < 2 {
            tree.file(
                RepoPath::from_internal_string(".gitmodules")?,
                format!(
                    "[submodule \"{}\"]\npath = {}\nurl = {}\n",
                    names[index],
                    names[index],
                    urls[index].display()
                ),
            );
            tree.submodule(
                RepoPath::from_internal_string(names[index])?,
                commits[index + 1].as_ref().unwrap().clone(),
            );
        }
        let mut transaction = repo.start_transaction();
        let commit = transaction
            .repo_mut()
            .new_commit(
                vec![repo.store().root_commit_id().clone()],
                tree.write_merged_tree(),
            )
            .write()
            .await?;
        transaction
            .repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())?;
        *repo = transaction.commit("prepare legacy module fixture").await?;
        workspace
            .check_out(repo.op_id().clone(), None, &commit)
            .await?;
        commits[index] = Some(commit.id().clone());
    }
    drop(nodes);
    let mut repositories = vec![root.join(".kk/repo")];
    let mut keys = Vec::new();
    for index in 0..2 {
        let source = Source {
            name: names[index].to_owned(),
            url: urls[index].to_string_lossy().into_owned(),
        };
        let identity = toml_edit::ser::to_string(&source)?;
        let key = jj_lib::hex_util::encode_hex(&jj_lib::content_hash::blake2b_hash(&identity));
        let storage = repositories[index].join("submodules");
        let container = storage.join("repositories").join(&key);
        fs::create_dir_all(&container)?;
        fs::write(storage.join("format"), "shared-v1\n")?;
        fs::write(container.join("identity.toml"), identity)?;
        let repository = container.join("repo");
        fs::rename(roots[index + 1].join(".kk/repo"), &repository)?;
        fs::write(
            roots[index + 1].join(".kk/repo"),
            repository.to_string_lossy().as_bytes(),
        )?;
        repositories.push(repository);
        keys.push(key);
    }
    for index in 0..3 {
        let namespace = jj_lib::hex_util::encode_hex(&[index as u8 + 1; 16]);
        let directory = repositories[index].join("workspace_store/submodule_namespaces");
        fs::create_dir_all(&directory)?;
        fs::write(
            directory.join(jj_lib::hex_util::encode_hex(
                &jj_lib::content_hash::blake2b_hash("default"),
            )),
            &namespace,
        )?;
        let mut states = SubmoduleStates {
            storage_id: Some(namespace.clone()),
            ..SubmoduleStates::default()
        };
        if index < 2 {
            let pin = commits[index + 1].as_ref().unwrap().hex();
            states.modules.insert(
                names[index].to_owned(),
                SubmoduleState {
                    url: urls[index].to_string_lossy().into_owned(),
                    checkout: Some(pin.clone()),
                    recorded: Some(pin.clone()),
                    observed_change: None,
                },
            );
            let binding = Binding {
                key: keys[index].clone(),
                workspace: "default".to_owned(),
                initialized: true,
                checkout: pin,
            };
            let storage = repositories[index]
                .join("submodules/workspaces")
                .join(&namespace);
            fs::create_dir_all(storage.join(&keys[index]))?;
            fs::write(
                storage.join(&keys[index]).join("state.toml"),
                toml_edit::ser::to_string(&binding)?,
            )?;
            fs::write(
                storage.join("bindings.toml"),
                toml_edit::ser::to_string(&BTreeMap::from([(names[index], binding)]))?,
            )?;
        }
        states.save(&roots[index])?;
        SimpleWorkspaceStore::load(&repositories[index].join("workspace_store"))?
            .add(WorkspaceName::DEFAULT, &roots[index])?;
    }
    fs::write(roots[1].join("dirty"), "child work\n")?;
    fs::write(roots[2].join("dirty"), "nested work\n")?;
    if cached {
        let cache = repositories[0]
            .join("submodules/workspaces")
            .join(jj_lib::hex_util::encode_hex(&[1; 16]))
            .join(&keys[0])
            .join("working_copy");
        fs::rename(&roots[1], &cache)?;
        SimpleWorkspaceStore::load(&repositories[1].join("workspace_store"))?
            .add(WorkspaceName::DEFAULT, &cache)?;
        SimpleWorkspaceStore::load(&repositories[2].join("workspace_store"))?
            .add(WorkspaceName::DEFAULT, &cache.join("nested"))?;
    }
    Ok(())
}
