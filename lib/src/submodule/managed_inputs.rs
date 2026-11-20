// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Conservative inputs for reusing a leaf without opening its native Git store.

use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::store::Store;

/// Fresh global Git and process inputs shared by one observation pass.
pub struct Context {
    global: Vec<Vec<u8>>,
    digest: String,
}

/// Native local inputs captured before opening the repository.
pub struct Prepared {
    store: PathBuf,
    before: Vec<Vec<u8>>,
    ignore: Option<PathBuf>,
    local_config: String,
    ignores: String,
}

/// Disposable serialized proof; mismatches require the complete snapshot path.
#[derive(Deserialize, Serialize)]
pub struct Inputs {
    context: String,
    stamp: String,
    ignore: Option<PathBuf>,
    local_config: String,
    ignores: String,
}

const MAX_INPUT_BYTES: u64 = 64 * 1024;

fn is_missing(path: &Path) -> Option<bool> {
    match path.symlink_metadata() {
        Ok(_) => Some(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => None,
    }
}

fn read_file(path: &Path) -> Option<Option<(std::fs::Metadata, Vec<u8>)>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_INPUT_BYTES {
        return None;
    }
    // Reserve the observed length and an extra byte without trusting that the
    // file stayed that size: the bounded reader still checks for growth and EOF.
    let mut bytes = Vec::with_capacity(metadata.len() as usize + 1);
    file.take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_INPUT_BYTES).then_some(Some((metadata, bytes)))
}

fn read_input(path: &Path) -> Option<Option<Vec<u8>>> {
    // Most optional inputs are absent, so avoid an unsuccessful open for them.
    if is_missing(path)? {
        return Some(None);
    }

    Some(read_file(path)?.map(|(_, bytes)| bytes))
}

fn local_sections(config: &gix::config::File) -> Vec<Vec<u8>> {
    config
        .sections()
        .filter(|section| section.meta().source == gix::config::Source::Local)
        .map(|section| section.to_bstring().to_vec())
        .collect()
}

fn local_config_digest(bytes: &[u8]) -> Option<String> {
    let config = gix::config::File::from_bytes_no_includes(
        bytes,
        gix::config::file::Metadata::default(),
        Default::default(),
    )
    .ok()?;
    let sections: Vec<_> = config
        .sections()
        .map(|section| section.to_bstring().to_vec())
        .collect();
    Some(digest(&sections))
}

fn ignores_digest(input: Option<(&Path, &[u8])>) -> Option<String> {
    let mut ignores = crate::gitignore::GitIgnoreFile::empty();
    if let Some((path, bytes)) = input {
        ignores = ignores
            .chain(crate::repo_path::RepoPath::root(), path, bytes)
            .ok()?;
    }
    Some(digest(&format!("{ignores:?}")))
}

#[cfg(test)]
fn current_local_config(store: &Path) -> Option<String> {
    local_config_digest(&read_input(&store.join("git/config"))??)
}

#[cfg(test)]
fn current_ignores(path: Option<&Path>) -> Option<String> {
    match path {
        Some(path) => {
            let bytes = read_input(path)?;
            ignores_digest(bytes.as_deref().map(|bytes| (path, bytes)))
        }
        None => ignores_digest(None),
    }
}

fn digest(value: &impl crate::content_hash::ContentHash) -> String {
    crate::hex_util::encode_hex(&crate::content_hash::blake2b_hash(value))
}

fn global_sections(config: &gix::config::File) -> Option<Vec<Vec<u8>>> {
    let mut result = Vec::new();
    for section in config.sections() {
        if matches!(
            section.meta().source,
            gix::config::Source::Local | gix::config::Source::Worktree
        ) {
            continue;
        }
        let header = section.header();
        let name = header.name();
        if section.meta().level != 0
            || name.eq_ignore_ascii_case(b"include")
            || name.eq_ignore_ascii_case(b"includeif")
        {
            return None;
        }
        result.push(section.to_bstring().to_vec());
    }
    Some(result)
}

impl Context {
    /// Loads current global inputs; unsupported configurations disable reuse.
    pub fn new(store: &Store, home: Option<&Path>) -> Option<Self> {
        let backend = crate::git::get_git_backend(store).ok()?;
        Self::from_repo(backend.git_repo(), home)
    }

    fn from_repo(repo: gix::Repository, home: Option<&Path>) -> Option<Self> {
        if !cfg!(unix) {
            return None;
        }
        let global = jj_git_backend::metadata::with_fresh_config(repo, |path, config| {
            if !gix::sec::identity::is_path_owned_by_current_user(path).ok()? {
                return None;
            }
            global_sections(config)
        })
        .ok()??;
        let mut environment: Vec<_> = std::env::vars_os()
            .filter(|(key, _)| {
                let key = key.to_string_lossy();
                key.starts_with("GIT_")
                    || key.starts_with("GIX_")
                    || matches!(
                        key.as_ref(),
                        "HOME"
                            | "XDG_CONFIG_HOME"
                            | "PATH"
                            | "USER"
                            | "LOGNAME"
                            | "SUDO_UID"
                            | "SUDO_GID"
                            | "SUDO_USER"
                            | "LANG"
                            | "LC_ALL"
                            | "LC_CTYPE"
                    )
            })
            .map(|(key, value)| {
                (
                    key.as_encoded_bytes().to_vec(),
                    value.as_encoded_bytes().to_vec(),
                )
            })
            .collect();
        environment.sort_unstable();
        let cwd = std::env::current_dir().ok()?;
        let process = (
            global.clone(),
            environment,
            cwd.as_os_str().as_encoded_bytes().to_vec(),
            home.map(|path| path.as_os_str().as_encoded_bytes().to_vec()),
        );
        let digest = digest(&("managed-native-inputs-v2".to_owned(), process));
        Some(Self { global, digest })
    }
}

fn metadata_stamp(metadata: &std::fs::Metadata) -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let values = [
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
            u64::from(metadata.mode()),
            u64::from(metadata.uid()),
            u64::from(metadata.gid()),
        ];
        let mut result = Vec::with_capacity(std::mem::size_of_val(&values));
        for value in values {
            result.extend(value.to_le_bytes());
        }
        Some(result)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn directory_stamp(path: &Path) -> Option<Vec<u8>> {
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_dir() || !gix::sec::identity::is_path_owned_by_current_user(path).ok()? {
        return None;
    }
    metadata_stamp(&metadata)
}

fn file_input(path: &Path) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    if is_missing(path)? {
        return Some((Vec::new(), None));
    }

    existing_file_input(path)
}

fn existing_file_input(path: &Path) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    match read_file(path)? {
        Some((metadata, bytes)) => {
            let mut stamp = metadata_stamp(&metadata)?;
            stamp.extend(crate::content_hash::blake2b_hash(&bytes));
            Some((stamp, Some(bytes)))
        }
        None => Some((Vec::new(), None)),
    }
}

fn replacement_guard(git: &Path) -> Option<Vec<u8>> {
    let replacements = git.join("refs/replace");
    if !is_missing(&replacements)? {
        match std::fs::read_dir(&replacements) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return None;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    let packed = read_input(&git.join("packed-refs"))?;
    if packed.as_ref().is_some_and(|bytes| {
        bytes
            .windows(b" refs/replace/".len())
            .any(|bytes| bytes == b" refs/replace/")
    }) {
        return None;
    }
    Some(crate::content_hash::blake2b_hash(&packed).to_vec())
}

fn local_stamps(store: &Path) -> Option<(Vec<Vec<u8>>, String)> {
    let git = store.join("git");
    let (config, config_bytes) = existing_file_input(&git.join("config"))?;
    let (target, target_bytes) = existing_file_input(&store.join("git_target"))?;
    if target_bytes.is_none() {
        return None;
    }
    let local_config = local_config_digest(config_bytes.as_deref()?)?;
    Some((
        vec![
            store.as_os_str().as_encoded_bytes().to_vec(),
            directory_stamp(&git)?,
            config,
            target,
            file_input(&git.join("commondir"))?.0,
            file_input(&git.join("config.worktree"))?.0,
            replacement_guard(&git)?,
        ],
        local_config,
    ))
}

impl Prepared {
    /// Captures bounded local input data before Git configuration is loaded.
    pub fn new(store: PathBuf) -> Option<Self> {
        let (before, local_config) = local_stamps(&store)?;
        Some(Self {
            store,
            before,
            ignore: None,
            local_config,
            ignores: ignores_digest(None)?,
        })
    }

    /// Captures the exact ignore path used by the normal snapshot path.
    pub fn with_ignore(mut self, path: Option<PathBuf>) -> Option<Self> {
        if path.as_ref().is_some_and(|path| path.to_str().is_none()) {
            return None;
        }
        self.before.push(
            path.as_ref()
                .map(|path| path.as_os_str().as_encoded_bytes().to_vec())
                .unwrap_or_default(),
        );
        let (stamp, bytes) = match &path {
            Some(path) => file_input(path)?,
            None => (Vec::new(), None),
        };
        self.ignores = ignores_digest(path.as_deref().zip(bytes.as_deref()))?;
        self.before.push(stamp);
        self.ignore = path;
        Some(self)
    }

    /// Attests the actual Git configuration and rules used by the snapshot.
    pub fn finish(
        self,
        context: &Context,
        store: &Store,
        ignores: &crate::gitignore::GitIgnoreFile,
    ) -> Option<Inputs> {
        // Absence before/after does not exclude a transient file in between.
        // Never attest missing input when the loaded rules contain data.
        if self.ignore.is_some()
            && self.before.last()?.is_empty()
            && format!("{ignores:?}") != format!("{:?}", crate::gitignore::GitIgnoreFile::empty())
        {
            return None;
        }
        let backend = crate::git::get_git_backend(store).ok()?;
        let repo = backend.git_repo();
        let config = repo.config_snapshot();
        if repo.path() != repo.common_dir()
            || repo.objects.store_ref().replacements().next().is_some()
            || config.string("gitoxide.objects.replaceRefBase").is_some()
            || config.string("extensions.worktreeConfig").is_some()
            || global_sections(&config)? != context.global
        {
            return None;
        }
        let expected = self.store.join("git/config");
        for section in config.sections() {
            let header = section.header();
            let name = header.name();
            if section.meta().level != 0
                || name.eq_ignore_ascii_case(b"include")
                || name.eq_ignore_ascii_case(b"includeif")
                || section.meta().source == gix::config::Source::Worktree
                || (section.meta().source == gix::config::Source::Local
                    && section.meta().path.as_deref() != Some(expected.as_path()))
            {
                return None;
            }
        }
        let after = Self::new(self.store)?.with_ignore(self.ignore.clone())?;
        if self.before != after.before {
            return None;
        }
        let local_config = digest(&local_sections(&config));
        let ignores = digest(&format!("{ignores:?}"));
        // Bind cached semantics to current data, not just filesystem timestamps.
        if after.local_config != local_config || after.ignores != ignores {
            return None;
        }
        Some(Inputs {
            context: context.digest.clone(),
            stamp: digest(&self.before),
            ignore: self.ignore,
            local_config,
            ignores,
        })
    }
}

impl Inputs {
    /// Rechecks bounded content and context before taking the early leaf path.
    pub fn matches(&self, context: &Context, store: PathBuf) -> bool {
        self.context == context.digest
            && Prepared::new(store)
                .and_then(|before| before.with_ignore(self.ignore.clone()))
                .is_some_and(|current| {
                    current.local_config == self.local_config
                        && current.ignores == self.ignores
                        && digest(&current.before) == self.stamp
                })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> crate::tests::TestResult<(tempfile::TempDir, PathBuf)> {
        let directory = tempfile::tempdir()?;
        let store = directory.path().join("store");
        std::fs::create_dir_all(store.join("git"))?;
        std::fs::write(store.join("git_target"), "git")?;
        std::fs::write(store.join("git/config"), "[core]\nbare = true\n")?;
        Ok((directory, store))
    }

    #[test]
    fn reused_repository_refreshes_global_configuration() -> crate::tests::TestResult {
        if !cfg!(unix) {
            return Ok(());
        }
        let directory = tempfile::tempdir()?;
        let repo = gix::init_bare(directory.path().join("git"))?;
        let global = directory.path().join("system-config");
        std::fs::write(&global, "[test]\nvalue = first\n")?;
        let mut options = gix::open::Options::default();
        options.permissions.env = gix::open::permissions::Environment::isolated();
        options.permissions.config = gix::open::permissions::Config::all();
        options.permissions.config.git = false;
        options.permissions.config.user = false;
        options.permissions.config.env = false;
        let cached =
            gix::ThreadSafeRepository::open_opts(repo.path(), options.system_config_path(&global))?
                .to_thread_local();
        let before = Context::from_repo(cached.clone(), None).unwrap();
        std::fs::write(&global, "[test]\nvalue = other\n")?;
        assert_eq!(
            cached
                .config_snapshot()
                .string("test.value")
                .map(|value| value.to_vec()),
            Some(b"first".to_vec())
        );
        let after = Context::from_repo(cached, None).unwrap();
        assert_ne!(before.digest, after.digest);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_ignore_paths_are_ineligible() -> crate::tests::TestResult {
        use std::os::unix::ffi::OsStringExt as _;

        let (directory, store) = store()?;
        let path = directory
            .path()
            .join(std::ffi::OsString::from_vec(b"non-utf8-\xff".to_vec()))
            .join("ignore");
        assert!(
            Prepared::new(store)
                .unwrap()
                .with_ignore(Some(path))
                .is_none()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn current_inputs_must_match_the_loaded_semantics() -> crate::tests::TestResult {
        let (directory, store) = store()?;
        let path = directory.path().join("ignore");
        std::fs::write(&path, "first\n")?;
        let context = Context {
            global: Vec::new(),
            digest: "test".to_owned(),
        };
        let before = Prepared::new(store.clone())
            .unwrap()
            .with_ignore(Some(path.clone()))
            .unwrap();
        let mut proof = Inputs {
            context: context.digest.clone(),
            stamp: digest(&before.before),
            ignore: Some(path.clone()),
            local_config: current_local_config(&store).unwrap(),
            ignores: current_ignores(Some(&path)).unwrap(),
        };
        assert!(proof.matches(&context, store.clone()));

        // Even if filesystem observations match, they must not attest rules
        // different from those actually used by the saved snapshot.
        std::fs::write(&path, "other\n")?;
        let current = Prepared::new(store.clone())
            .unwrap()
            .with_ignore(Some(path.clone()))
            .unwrap();
        proof.stamp = digest(&current.before);
        assert!(!proof.matches(&context, store.clone()));
        proof.ignores = current_ignores(Some(&path)).unwrap();
        assert!(proof.matches(&context, store.clone()));
        std::fs::remove_file(&path)?;
        let current = Prepared::new(store.clone())
            .unwrap()
            .with_ignore(Some(path))
            .unwrap();
        proof.stamp = digest(&current.before);
        assert!(!proof.matches(&context, store.clone()));
        proof.ignores = current_ignores(None).unwrap();
        assert!(proof.matches(&context, store.clone()));

        std::fs::write(
            store.join("git/config"),
            "[core]\nbare = true\nfileMode = false\n",
        )?;
        let current = Prepared::new(store.clone())
            .unwrap()
            .with_ignore(proof.ignore.clone())
            .unwrap();
        proof.stamp = digest(&current.before);
        assert!(!proof.matches(&context, store));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replacement_refs_disable_reuse() -> crate::tests::TestResult {
        let (_directory, store) = store()?;
        assert!(Prepared::new(store.clone()).is_some());
        let replacements = store.join("git/refs/replace");
        std::fs::create_dir_all(&replacements)?;
        let reference = replacements.join("0000000000000000000000000000000000000001");
        std::fs::write(&reference, "0000000000000000000000000000000000000002\n")?;
        assert!(Prepared::new(store.clone()).is_none());
        std::fs::remove_file(reference)?;
        std::fs::write(
            store.join("git/packed-refs"),
            "0000000000000000000000000000000000000002 \
             refs/replace/0000000000000000000000000000000000000001\n",
        )?;
        assert!(Prepared::new(store).is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn input_probes_follow_symlinks_and_observe_replacements() -> crate::tests::TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("ignore");
        let target = directory.path().join("target");
        assert_eq!(read_input(&path), Some(None));
        std::os::unix::fs::symlink(&target, &path)?;
        assert_eq!(read_input(&path), Some(None));

        std::fs::write(&target, "first\n")?;
        assert_eq!(read_input(&path), Some(Some(b"first\n".to_vec())));
        std::fs::write(&target, "other\n")?;
        assert_eq!(read_input(&path), Some(Some(b"other\n".to_vec())));

        std::fs::remove_file(&target)?;
        assert_eq!(read_input(&path), Some(None));
        std::fs::create_dir(&target)?;
        assert_eq!(read_input(&path), None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ignore_replaced_by_fifo_does_not_block() -> crate::tests::TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("ignore");
        std::fs::write(&path, "ignored\n")?;
        assert_eq!(read_input(&path), Some(Some(b"ignored\n".to_vec())));
        std::fs::remove_file(&path)?;
        nix::unistd::mkfifo(
            &path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || sender.send(read_input(&reader_path)).unwrap());
        let result = receiver.recv_timeout(std::time::Duration::from_secs(1));
        if matches!(result, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            // Release an incorrectly blocking reader before failing the test.
            drop(std::fs::OpenOptions::new().write(true).open(&path)?);
        }
        reader.join().unwrap();
        assert_eq!(result?, None);
        Ok(())
    }

    #[test]
    fn oversized_inputs_do_not_enter_the_proof() -> crate::tests::TestResult {
        let (directory, store) = store()?;
        let path = directory.path().join("large-ignore");
        for size in [0, 1, 31, 32, 257, MAX_INPUT_BYTES] {
            let bytes = vec![b'x'; size as usize];
            std::fs::write(&path, &bytes)?;
            assert_eq!(read_input(&path), Some(Some(bytes)));
        }
        std::fs::File::create(&path)?.set_len(MAX_INPUT_BYTES + 1)?;
        assert!(read_input(&path).is_none());
        if cfg!(unix) {
            assert!(
                Prepared::new(store)
                    .unwrap()
                    .with_ignore(Some(path))
                    .is_none()
            );
        }
        Ok(())
    }
}
