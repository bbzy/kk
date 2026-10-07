// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Git metadata reads that do not need an initialized object index.

use std::path::Path;
use std::path::PathBuf;

use gix::odb::store::init::Slots;

fn open(path: &Path, options: gix::open::Options) -> Result<gix::Repository, gix::Error> {
    // The slot count normally requires enumerating the pack directory.
    // Keep this handle private so no caller can use it for object lookups.
    Ok(gix::open_opts(
        path,
        options
            .open_path_as_is(true)
            .object_store_slots(Slots::Given(0)),
    )?)
}

/// Locates and canonicalizes the common Git directory for a directory or gitfile.
pub fn common_dir(path: &Path) -> Option<PathBuf> {
    let repo = open(path, gix::open::Options::default()).ok()?;
    jj_local_util::file_util::canonicalize(repo.common_dir()).ok()
}

/// Reads fresh Git configuration with the options of an existing repository.
///
/// The callback receives only the repository path and resolved configuration.
pub fn with_fresh_config<T>(
    mut repo: gix::Repository,
    read: impl FnOnce(&Path, &gix::config::File) -> T,
) -> Result<T, gix::Error> {
    if repo.git_dir().is_relative() {
        // Reload handles changed current directories for relative Git paths.
        repo.reload()?;
    } else {
        repo = open(repo.git_dir(), repo.open_options().clone())?;
    }
    Ok(read(repo.path(), &repo.config_snapshot()))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn common_dir_follows_gitfile_and_commondir() -> crate::tests::TestResult {
        let directory = crate::tests::new_temp_dir();
        let path = directory.path();
        let git = path.join("git");
        gix::init_bare(&git)?;
        let worktree = path.join("linked");
        let private = git.join("worktrees/linked");
        fs::create_dir_all(&private)?;
        fs::create_dir(&worktree)?;
        fs::write(worktree.join(".git"), "gitdir: ../git/worktrees/linked\n")?;
        fs::write(private.join("HEAD"), "ref: refs/heads/main\n")?;
        fs::write(private.join("commondir"), "../..\n")?;
        fs::write(
            private.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )?;

        let expected = Some(jj_local_util::file_util::canonicalize(git)?);
        assert_eq!(common_dir(&path.join("missing")), None);
        assert_eq!(common_dir(&path.join("git")), expected);
        assert_eq!(common_dir(&worktree.join(".git")), expected);
        Ok(())
    }

    #[test]
    fn fresh_config_preserves_includes_and_open_overrides() -> crate::tests::TestResult {
        let directory = crate::tests::new_temp_dir();
        let git = jj_local_util::file_util::canonicalize(directory.path())?.join("git");
        gix::init_bare(&git)?;
        let config = git.join("config");
        let mut text = fs::read_to_string(&config)?;
        text.push_str(&format!(
            "\n[include]\npath = included\n[includeIf \"gitdir:{}\"]\npath = conditional\n",
            git.display()
        ));
        fs::write(&config, text)?;
        fs::write(git.join("included"), "[test]\nordinary = old\n")?;
        fs::write(git.join("conditional"), "[test]\nconditional = found\n")?;
        let mut permissions = gix::open::Permissions::isolated();
        permissions.config.includes = true;
        let options = gix::open::Options::isolated()
            .permissions(permissions)
            .open_path_as_is(true)
            .config_overrides(["test.overridden=api"]);
        let mut repo = gix::open_opts(&git, options)?;
        fs::write(git.join("included"), "[test]\nordinary = new\n")?;

        let actual = with_fresh_config(repo.clone(), |_, config| {
            assert_eq!(
                config.string("test.ordinary").map(|value| value.to_vec()),
                Some(b"new".to_vec())
            );
            assert_eq!(
                config
                    .string("test.conditional")
                    .map(|value| value.to_vec()),
                Some(b"found".to_vec())
            );
            assert_eq!(
                config.string("test.overridden").map(|value| value.to_vec()),
                Some(b"api".to_vec())
            );
            config.to_bstring()
        })?;
        assert_eq!(actual, repo.reload()?.config_snapshot().to_bstring());
        Ok(())
    }
}
