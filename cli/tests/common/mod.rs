// Copyright 2020 The Jujutsu Authors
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

mod command_output;
mod config_schema_defaults;
pub mod owner_metadata;
mod test_environment;

pub use self::command_output::CommandOutput;
pub use self::config_schema_defaults::default_config_from_schema;
pub use self::test_environment::TestEnvironment;
pub use self::test_environment::TestWorkDir;

// Cross-built runners can select collected binaries at runtime. Ordinary Cargo
// tests retain the compile-time artifact path as their fallback.
macro_rules! test_binary {
    ($name:literal) => {
        std::env::var_os(concat!("CARGO_BIN_EXE_", $name))
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| assert_cmd::cargo::cargo_bin!($name).to_path_buf())
    };
}
pub(crate) use test_binary;

pub fn fake_bisector_path() -> String {
    let path = crate::common::test_binary!("fake-bisector");
    assert!(path.is_file());
    path.as_os_str().to_str().unwrap().to_owned()
}

pub fn fake_editor_path() -> String {
    let path = crate::common::test_binary!("fake-editor");
    assert!(path.is_file());
    path.as_os_str().to_str().unwrap().to_owned()
}

pub fn fake_diff_editor_path() -> String {
    let path = crate::common::test_binary!("fake-diff-editor");
    assert!(path.is_file());
    path.as_os_str().to_str().unwrap().to_owned()
}

/// Forcibly enable interactive prompt.
pub fn force_interactive(cmd: &mut assert_cmd::Command) -> &mut assert_cmd::Command {
    cmd.env("KK_INTERACTIVE", "1")
}

/// Coerces the value type to serialize it as TOML.
pub fn to_toml_value(value: impl Into<toml_edit::Value>) -> toml_edit::Value {
    value.into()
}

pub fn create_commit(work_dir: &TestWorkDir, name: &str, parents: &[&str]) {
    create_commit_with_files(work_dir, name, parents, &[(name, &format!("{name}\n"))]);
}

pub fn create_commit_with_files(
    work_dir: &TestWorkDir,
    name: &str,
    parents: &[&str],
    files: &[(&str, &str)],
) {
    let parents = match parents {
        [] => &["root()"],
        parents => parents,
    };
    work_dir
        .run_jj_with(|cmd| cmd.args(["new", "-m", name]).args(parents))
        .success();
    for (name, content) in files {
        work_dir.write_file(name, content);
    }
    work_dir
        .run_jj(["bookmark", "create", "-r@", name])
        .success();
}

/// Read stderr while the test still holds a resource the child needs to finish.
pub struct LiveCommand {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
    reader: std::thread::JoinHandle<()>,
    stderr: String,
}

impl LiveCommand {
    pub fn new(mut child: std::process::Child) -> Self {
        use std::io::BufRead as _;

        let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let (send, lines) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                if stderr.read_line(&mut line).unwrap() == 0 || send.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            reader,
            stderr: String::new(),
        }
    }

    // Return on timeout so the caller can always release its locks before asserting.
    pub fn wait_for(&mut self, expected: &str) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            let Ok(line) = self.lines.recv_timeout(left) else {
                break;
            };
            self.stderr.push_str(&line);
            if line.contains(expected) {
                return self.child.try_wait().unwrap().is_none();
            }
        }
        false
    }

    pub fn finish(mut self) -> String {
        let output = self.child.wait_with_output().unwrap();
        self.reader.join().unwrap();
        self.stderr.extend(self.lines);
        assert!(output.status.success(), "{}", self.stderr);
        self.stderr
    }
}
