// Copyright 2026 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#![expect(missing_docs)]
#![forbid(unsafe_code)]
#![deny(unused_must_use)]

pub mod eol;
pub mod repo_attributes;
#[cfg(feature = "git")]
pub mod lfs;
#[cfg(feature = "git")]
mod lfs_manifest;
pub mod fsmonitor;
pub mod local_working_copy;
pub mod protos;

#[cfg(all(test, feature = "git"))]
mod tests {
    use jj_git_backend::git_backend::{GitBackend, GitBackendSettings};

    pub(super) fn git_settings() -> GitBackendSettings {
        GitBackendSettings {
            git_executable: "git".into(),
            write_change_id_header: false,
            user_name: "Test".into(),
            user_email: "test@example.invalid".into(),
        }
    }

    pub(super) fn managed_store(
        directory: &std::path::Path,
        scope: jj_local_util::metadata::MetadataScope,
        settings: &jj_config::settings::UserSettings,
    ) -> testutils::TestResult<std::sync::Arc<jj_core::store::Store>> {
        let path = directory.join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_managed(&git_settings(), &path, gix::hash::Kind::Sha1, scope)?;
        Ok(jj_core::store::Store::new(Box::new(backend), jj_core::signing::Signer::new(None, vec![]), settings.merge_options()?))
    }
}
