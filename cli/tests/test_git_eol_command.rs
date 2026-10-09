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

use crate::common::TestEnvironment;
use std::fs;
use testutils::TestResult;

#[test]
fn test_git_eol_configuration_attributes_and_override() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work = env.work_dir("repo");
    let backing = work
        .run_jj(["git", "root"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let config = std::path::Path::new(&backing).join("config");
    let mut contents = fs::read_to_string(&config)?;
    contents.push_str("\n[core]\nautocrlf=true\neol=lf\n");
    fs::write(config, contents)?;
    work.write_file("file.txt", "a\r\n");
    assert_eq!(
        work.run_jj(["file", "show", "file.txt"])
            .success()
            .stdout
            .raw(),
        "a\n"
    );
    work.write_file(".gitattributes", "file.txt -text\n");
    assert_eq!(
        work.run_jj(["file", "show", "file.txt"])
            .success()
            .stdout
            .raw(),
        "a\r\n"
    );
    work.write_file(".gitattributes", "file.txt text eol=lf\n");
    assert_eq!(
        work.run_jj(["file", "show", "file.txt"])
            .success()
            .stdout
            .raw(),
        "a\n"
    );
    assert_eq!(fs::read(work.root().join("file.txt"))?, b"a\r\n");
    assert_eq!(
        work.run_jj([
            "--config",
            "working-copy.eol-conversion=\"none\"",
            "file",
            "show",
            "file.txt"
        ])
        .success()
        .stdout
        .raw(),
        "a\r\n"
    );
    Ok(())
}

#[test]
fn test_git_eol_relative_attributes_from_outside_workspace() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work = env.work_dir("repo");
    let backing = work
        .run_jj(["git", "root"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let config = std::path::Path::new(&backing).join("config");
    let mut contents = fs::read_to_string(&config)?;
    contents.push_str("\n[core]\nattributesFile=attributes.rules\n");
    fs::write(config, contents)?;
    work.write_file("attributes.rules", "file.txt text\n");
    work.write_file("file.txt", "a\r\n");
    assert_eq!(
        env.run_jj_in(".", ["-R", "repo", "file", "show", "root:file.txt"])
            .success()
            .stdout
            .raw(),
        "a\n"
    );
    Ok(())
}
