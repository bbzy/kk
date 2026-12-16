// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Fetch into private tracking refs. Git may prune, retry and update several
//! remotes before the workspace is reopened for publication.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::Seek as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use bstr::ByteSlice as _;

use super::GitFetch;
use super::GitFetchError;
use super::GitFetchImport;
use super::GitRefName;
use super::GitSubprocessContext;
use super::GitSubprocessError;
use super::parse_git_ref;
use super::parse_remote_tag_ref;
use crate::git_subprocess::output;

type Refs = BTreeMap<String, gix::ObjectId>;

/// Private Git directory and the live state against which fetch negotiated.
pub struct FetchStaging {
    directory: PathBuf,
    source: GitSubprocessContext,
    before: Refs,
    shallow: Vec<u8>,
}

fn failure(err: impl std::fmt::Display) -> GitSubprocessError {
    GitSubprocessError::External(err.to_string())
}

fn tracking_refs(repo: &gix::Repository) -> Result<Refs, GitSubprocessError> {
    let mut refs = Refs::new();
    let platform = repo.references().map_err(failure)?;
    for prefix in [
        super::REMOTE_BOOKMARK_REF_NAMESPACE,
        super::REMOTE_TAG_REF_NAMESPACE,
    ] {
        for reference in platform.prefixed(prefix).map_err(failure)? {
            let reference = reference.map_err(failure)?;
            // Leave symbolic HEAD and non-UTF-8 names alone. The usual
            // import path reports unrepresentable refs after publication.
            if let Some(id) = reference.try_id()
                && let Ok(name) = reference.name().as_bstr().to_str()
            {
                refs.insert(name.to_owned(), id.detach());
            }
        }
    }
    Ok(refs)
}

fn boundaries(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path.join("shallow")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

impl GitFetch<'_> {
    /// Redirect both the Git subprocess and explicit missing-ref pruning.
    /// The caller holds shared maintenance while Git reads the live alternates.
    /// The caller owns the empty temporary directory through publication.
    pub fn stage(&mut self, directory: PathBuf) -> Result<FetchStaging, GitFetchError> {
        let git = &self.git_repo;
        if directory.parent() != Some(git.git_dir()) {
            return Err(failure(
                "Fetch staging requires a directory under the source Git directory",
            )
            .into());
        }
        let path = directory.as_path();
        crate::bundle::initialize_pack_repository(path, git.object_hash()).map_err(failure)?;
        let ctx = self.git_ctx.quarantine(path)?;
        // The relative alternate is resolved from the staged objects directory.
        fs::create_dir_all(path.join("objects/info")).map_err(failure)?;
        fs::write(path.join("objects/info/alternates"), b"../../objects\n").map_err(failure)?;
        let shallow = boundaries(git.git_dir()).map_err(failure)?;
        if !shallow.is_empty() {
            fs::write(path.join("shallow"), &shallow).map_err(failure)?;
        }
        let before = tracking_refs(git)?;
        let mut packed = Vec::new();
        for (name, id) in &before {
            writeln!(packed, "{id} {name}").unwrap();
        }
        fs::write(path.join("packed-refs"), packed).map_err(failure)?;
        *self.git_repo = gix::open_opts(path, gix::open::Options::isolated()).map_err(failure)?;
        Ok(FetchStaging {
            directory,
            source: std::mem::replace(&mut self.git_ctx, ctx),
            before,
            shallow,
        })
    }
}

impl FetchStaging {
    /// Check the selected namespace before installing any objects or refs.
    /// Unrelated refs and local operations may have changed during the download.
    pub fn publish(
        self,
        live: &gix::Repository,
        import: &GitFetchImport,
    ) -> Result<(), GitFetchError> {
        let path = self.directory.as_path();
        self.source.check_config(path)?;
        if boundaries(live.git_dir()).map_err(failure)? != self.shallow
            || boundaries(path).map_err(failure)? != self.shallow
        {
            return Err(
                failure("Shallow boundaries changed during fetch. Retry the fetch.").into(),
            );
        }
        let selected = |name: &String, _: &mut gix::ObjectId| {
            let name = GitRefName::new(name);
            parse_git_ref(name)
                .or_else(|| parse_remote_tag_ref(name))
                .is_some_and(|(kind, symbol)| import.matches(kind, symbol))
        };
        let mut before = self.before;
        before.retain(selected);
        let mut current = tracking_refs(live)?;
        current.retain(selected);
        if current != before {
            return Err(failure("Remote refs changed during fetch. Retry the fetch.").into());
        }
        let staged = gix::open_opts(path, gix::open::Options::isolated()).map_err(failure)?;
        let mut after = tracking_refs(&staged)?;
        after.retain(selected);
        install_packs(path, live.git_dir()).map_err(failure)?;
        update_refs(&self.source, &before, &after)?;
        Ok(())
    }
}

fn install_packs(staging: &Path, git: &Path) -> io::Result<()> {
    let objects = staging.join("objects");
    let mut files = Vec::new();
    for entry in fs::read_dir(&objects)? {
        let entry = entry?;
        if entry.file_name() != "pack" && entry.file_name() != "info" {
            return Err(io::Error::other("Unexpected loose objects in packed fetch"));
        }
    }
    for entry in fs::read_dir(objects.join("pack"))? {
        let file = entry?;
        if !file.file_type()?.is_file()
            || !matches!(
                file.path().extension().and_then(|v| v.to_str()),
                Some("pack" | "idx" | "rev" | "promisor")
            )
        {
            return Err(io::Error::other(
                "Unexpected file in fetched pack directory",
            ));
        }
        files.push(file.path());
    }
    // Readers discover packs through the index. Publish it last.
    files.sort_by_key(|p| p.extension().is_some_and(|v| v == "idx"));
    if files.is_empty() {
        return Ok(());
    }

    let destination = git.join("objects/pack");
    fs::create_dir_all(&destination)?;
    for file in files {
        let target = destination.join(file.file_name().unwrap());
        // The private directory lives on the same filesystem. Avoid copying
        // the pack or depending on hard-link support.
        if !target.try_exists()? {
            #[cfg(unix)]
            fs::File::open(&file)?.sync_all()?;
            fs::rename(&file, &target)?;
        }
    }
    #[cfg(unix)]
    fs::File::open(destination)?.sync_all()?;
    Ok(())
}

fn update_refs(
    ctx: &GitSubprocessContext,
    before: &Refs,
    after: &Refs,
) -> Result<(), GitSubprocessError> {
    // Use expected old values even after validation: a native Git writer
    // doesn't participate in kk's publication lock. Git cannot delete "a" and
    // create "a/b" in one files-backend transaction, so prune blockers first.
    let mut blockers = Vec::new();
    let mut undo_prune = Vec::new();
    let mut updates = Vec::new();
    for (name, old) in before {
        if !after.contains_key(name) {
            let prefix = format!("{name}/");
            let conflict = after
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(key, _)| key.starts_with(&prefix))
                || name
                    .match_indices('/')
                    .any(|(i, _)| after.contains_key(&name[..i]));
            if conflict {
                writeln!(blockers, "delete {name} {old}").unwrap();
                writeln!(undo_prune, "create {name} {old}").unwrap();
            } else {
                writeln!(updates, "delete {name} {old}").unwrap();
            }
        }
    }
    for (name, new) in after {
        match before.get(name) {
            Some(old) if old == new => {}
            Some(old) => writeln!(updates, "update {name} {new} {old}").unwrap(),
            None => writeln!(updates, "create {name} {new}").unwrap(),
        }
    }
    let apply = |batch: &[u8]| -> Result<(), GitSubprocessError> {
        if batch.is_empty() {
            return Ok(());
        }

        let mut input = tempfile::tempfile().map_err(failure)?;
        input.write_all(batch).map_err(failure)?;
        input.rewind().map_err(failure)?;
        let mut command = ctx.create_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .stdin(input);
        output(command)?;
        Ok(())
    };

    apply(&blockers)?;
    if let Err(err) = apply(&updates) {
        // Restore only now-absent refs. Never overwrite a concurrent writer.
        apply(&undo_prune)
            .map_err(|undo| failure(format!("{err}. Cannot restore pruned refs: {undo}")))?;
        return Err(err);
    }
    Ok(())
}
