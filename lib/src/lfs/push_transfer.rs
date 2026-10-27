// Copyright 2026 The kk Authors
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

//! Conservative eligibility for feeding a pointer tree to stock git-lfs.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;

use crate::git_subprocess::GitSubprocessContext;

/// Returns the original upload ref only when a pointer tree preserves transfer
/// semantics. Probe failures use the original command; upload failures never do.
pub(super) fn upload_ref(
    context: &GitSubprocessContext,
    directory: &Path,
    remote: &str,
    target: &str,
) -> Option<String> {
    let mut config = read_config(context, directory, true)?;
    // git-lfs's safe-key handling for dotted remote names differs by release.
    if config.keys().any(|key| {
        key.starts_with("remote.") && (key.split('.').count() != 3 || !key.ends_with(".lfsurl"))
    }) {
        return None;
    }
    config.retain(|key, _| {
        matches!(key.as_str(), "lfs.url" | "lfs.pushurl" | "lfs.locksverify")
            || key.starts_with("remote.") && key.ends_with(".lfsurl")
    });
    config.extend(read_config(context, directory, false)?);
    if !locks_disabled(&config, remote) {
        return None;
    }
    let output = context
        .create_command()
        .args(["lfs", "version"])
        .current_dir(directory)
        .output()
        .ok()?;
    // This is an implementation-level contract (tree revsets, candidate decoder
    // and RefUpdate mapping), not just the presence of a command-line option.
    // Extend only alongside compatibility tests for another client release.
    if !output.status.success() || !output.stdout.starts_with(b"git-lfs/3.4.1 ") {
        return None;
    }
    Some(original_ref(&config, remote, target).to_owned())
}

fn read_config(
    context: &GitSubprocessContext,
    directory: &Path,
    project: bool,
) -> Option<BTreeMap<String, String>> {
    if project && std::fs::metadata(directory.join(".lfsconfig")).ok()?.len() == 0 {
        return Some(BTreeMap::new());
    }
    let mut command = context.create_command();
    command.arg("--work-tree").arg(directory).args([
        "-c",
        "core.bare=false",
        "config",
        "--null",
        "--list",
    ]);
    if project {
        command.arg("--file").arg(directory.join(".lfsconfig"));
    }
    let output = command
        .current_dir(directory)
        .stdout(Stdio::piped())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let mut config = BTreeMap::new();
    for record in text.split_terminator('\0') {
        // git-lfs's line-based config reader cannot preserve embedded newlines.
        let Some((key, value)) = record.split_once('\n') else {
            continue;
        };
        if value.contains('\n') {
            return None;
        }
        config.insert(key.to_owned(), value.to_owned());
    }
    Some(config)
}

fn original_ref<'a>(
    config: &'a BTreeMap<String, String>,
    remote: &str,
    target: &'a str,
) -> &'a str {
    let mode = config.get("push.default").map(String::as_str).unwrap_or("");
    let upstream = matches!(mode, "upstream" | "tracking")
        || matches!(mode, "" | "simple")
            && config
                .get(&format!("branch.{target}.remote"))
                .is_some_and(|value| value == remote);
    if upstream {
        config
            .get(&format!("branch.{target}.merge"))
            .map(String::as_str)
            .unwrap_or(target)
    } else {
        target
    }
}

fn locks_disabled(config: &BTreeMap<String, String>, remote: &str) -> bool {
    let overrides: Vec<_> = config
        .iter()
        .filter(|(key, _)| {
            key.starts_with("lfs.")
                && key.as_str() != "lfs.locksverify"
                && key.ends_with(".locksverify")
        })
        .collect();
    // All possible URL-specific overrides agree, so URL matching cannot turn
    // locks back on. Accept only Go's explicit false spellings.
    let all_false = overrides.iter().all(|(_, value)| explicit_false(value));
    if all_false
        && config
            .get("lfs.locksverify")
            .is_some_and(|value| explicit_false(value))
    {
        return true;
    }
    let agents: Vec<_> = config
        .iter()
        .filter(|(key, _)| {
            key.starts_with("lfs.")
                && key.as_str() != "lfs.standalonetransferagent"
                && key.ends_with(".standalonetransferagent")
        })
        .collect();
    if agents.is_empty()
        && config
            .get("lfs.standalonetransferagent")
            .is_some_and(|value| !value.is_empty())
    {
        return true;
    }
    let Some(endpoint) = simple_endpoint(config, remote) else {
        return false;
    };
    if agents.is_empty()
        && !config.contains_key("lfs.standalonetransferagent")
        && (endpoint.starts_with("file://") || endpoint.starts_with('/'))
    {
        return true;
    }
    all_false
        && config
            .get(&format!("lfs.{endpoint}.locksverify"))
            .is_some_and(|value| explicit_false(value))
}

fn explicit_false(value: &str) -> bool {
    matches!(value, "false" | "False" | "FALSE" | "f" | "F" | "0")
}

fn simple_endpoint(config: &BTreeMap<String, String>, remote: &str) -> Option<String> {
    // Leave aliases, SSH conversion and unusual URLs to the original path.
    if config.keys().any(|key| key.starts_with("url.")) {
        return None;
    }
    for key in ["lfs.pushurl", "lfs.url"] {
        if let Some(value) = config.get(key) {
            return simple_url(value).then(|| value.clone());
        }
    }
    for remote in [remote, "origin"] {
        for field in ["lfspushurl", "lfsurl", "pushurl", "url"] {
            if let Some(value) = config.get(&format!("remote.{remote}.{field}")) {
                if !simple_url(value) {
                    return None;
                }
                let mut endpoint = value.clone();
                if matches!(field, "pushurl" | "url") {
                    if endpoint.ends_with('/') {
                        endpoint.pop();
                    }
                    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
                        endpoint.push_str(if endpoint.ends_with(".git") {
                            "/info/lfs"
                        } else {
                            ".git/info/lfs"
                        });
                    }
                }
                return Some(endpoint);
            }
        }
    }
    None
}

fn simple_url(value: &str) -> bool {
    (value.starts_with('/')
        || value.starts_with("file://")
        || value.starts_with("http://")
        || value.starts_with("https://"))
        && value.is_ascii()
        && !value
            .bytes()
            .any(|c| c.is_ascii_whitespace() || b"?#@%\\".contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligibility_is_conservative_about_locks_and_endpoints() {
        let mut config = BTreeMap::from([(
            "remote.origin.url".into(),
            "https://example.com/repo".into(),
        )]);
        assert!(!locks_disabled(&config, "origin"));
        config.insert(
            "lfs.https://example.com/repo.git/info/lfs.locksverify".into(),
            "false".into(),
        );
        assert!(locks_disabled(&config, "origin"));
        config.insert(
            "lfs.https://other.example.com.locksverify".into(),
            "true".into(),
        );
        assert!(!locks_disabled(&config, "origin"));
        config.insert("lfs.locksverify".into(), "false".into());
        assert!(!locks_disabled(&config, "origin"));
        config.insert("remote.origin.pushurl".into(), "file:///tmp/remote".into());
        assert!(locks_disabled(&config, "origin"));
        config.insert("lfs.standalonetransferagent".into(), "".into());
        assert!(!locks_disabled(&config, "origin"));
        config.insert(
            "lfs.pushurl".into(),
            "https://upload.example.com/lfs".into(),
        );
        assert!(!locks_disabled(&config, "origin"));
    }

    #[test]
    fn ref_mapping_preserves_original_target_context() {
        let mut config = BTreeMap::from([("branch.abc.merge".into(), "refs/heads/main".into())]);
        assert_eq!(original_ref(&config, "origin", "abc"), "abc");
        config.insert("branch.abc.remote".into(), "origin".into());
        assert_eq!(original_ref(&config, "origin", "abc"), "refs/heads/main");
        assert_eq!(original_ref(&config, "other", "abc"), "abc");
        config.insert("push.default".into(), "upstream".into());
        assert_eq!(original_ref(&config, "other", "abc"), "refs/heads/main");
    }
}
