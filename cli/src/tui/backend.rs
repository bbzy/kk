use std::collections::BTreeMap;

use super::command::Request;

pub const CHANGE_IDS: &str =
    r#"change_id.shortest() ++ if(divergent, "/" ++ change_offset) ++ "\n""#;
pub const SUMMARY: &str = r#"separate(";", diff.files().map(|x| x.target().conflict())) ++ " $\n""#;

pub fn file_pattern(path: &str) -> String {
    format!(
        "file:\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

pub fn exact_pattern(name: &str) -> String {
    format!(
        "exact:{}",
        serde_json::to_string(name).expect("strings serialize as JSON")
    )
}

pub fn log(revset: &str, limit: usize, template: &str) -> Request {
    let prefix = r#"stringify('_PREFIX:' ++ separate('_PREFIX:', change_id.shortest() ++ if(divergent, "/" ++ change_offset), commit_id.shortest() ++ ':' ++ change_id ++ if(divergent, "/" ++ change_offset) ++ ':' ++ commit_id))"#;
    let mut request = Request::new(
        "log",
        ["--color", "always", "--quiet", "--ignore-working-copy"],
    );
    request.history = Some(super::history::Query {
        revset: revset.into(),
        template: template.into(),
        limit,
        operation: None,
    });
    if !revset.is_empty() {
        request = request.args(["-r", revset]);
    }
    if limit > 0 {
        request = request.arg("--limit").arg(limit.to_string());
    }
    request
        .arg("-T")
        .arg(format!("{prefix} ++ ' ' ++ {template}"))
}

pub fn query(revset: &str, template: &str) -> Request {
    Request::new(
        "log",
        [
            "-r",
            revset,
            "--color",
            "never",
            "--no-graph",
            "--quiet",
            "--ignore-working-copy",
            "--template",
            template,
        ],
    )
}

pub fn status(revision: &str) -> Request {
    query(revision, SUMMARY).arg("--summary")
}

pub fn snapshot() -> Request {
    Request::new("util", ["snapshot"])
}

pub fn operation_id() -> Request {
    Request::new(
        "op",
        [
            "log",
            "--color",
            "never",
            "--quiet",
            "--no-graph",
            "--limit",
            "1",
            "--template",
            "id",
            "--ignore-working-copy",
        ],
    )
}

pub fn evolog(revision: &str) -> Request {
    let template = "stringify('_PREFIX:' ++ separate('_PREFIX:', commit.change_id().shortest(), \
                    commit.commit_id().shortest())) ++ ' ' ++ builtin_evolog_compact";
    Request::new(
        "evolog",
        [
            "-r",
            revision,
            "--color",
            "always",
            "--quiet",
            "--ignore-working-copy",
            "--template",
            template,
        ],
    )
}

pub fn oplog(limit: usize) -> Request {
    let mut request = Request::new(
        "op",
        [
            "log",
            "--color",
            "always",
            "--quiet",
            "--ignore-working-copy",
        ],
    );
    if limit > 0 {
        request = request.arg("--limit").arg(limit.to_string());
    }
    request
}

pub fn op_show(operation: &str) -> Request {
    Request::new(
        "op",
        [
            "show",
            operation,
            "--color",
            "always",
            "--ignore-working-copy",
        ],
    )
}

pub fn diff(revision: &str, files: &[String]) -> Request {
    Request::new(
        "diff",
        ["-r", revision, "--color", "always", "--ignore-working-copy"],
    )
    .args(files.iter().map(|file| file_pattern(file)))
}

pub fn diff_range(from: &str, to: Option<&str>) -> Request {
    let mut request = Request::new("diff", ["--from", from]);
    if let Some(to) = to {
        request = request.args(["--to", to]);
    }
    request.args(["--color", "always", "--ignore-working-copy"])
}

pub fn file_show(revision: &str, file: &str) -> Request {
    Request::new(
        "file",
        [
            "show",
            "-r",
            revision,
            "--color",
            "never",
            "--no-pager",
            "--quiet",
            "--ignore-working-copy",
            "--template",
            "",
        ],
    )
    .arg(file_pattern(file))
}

pub fn files(revision: &str) -> Request {
    Request::new(
        "file",
        [
            "list",
            "-r",
            revision,
            "--color",
            "never",
            "--no-pager",
            "--quiet",
            "--ignore-working-copy",
            "--template",
            "self.path() ++ \"\n\"",
        ],
    )
}

pub fn set_description(revision: &str, original: &str, description: &str, force: bool) -> Request {
    let mut request = Request::new("describe", ["-r", revision, "--stdin"])
        .flag("--ignore-immutable", force)
        .stdin(description.as_bytes());
    request.description_base = Some((revision.to_owned(), original.to_owned()));
    request
}

pub fn selected(command: &str, prefix: &str, revisions: &[String]) -> Request {
    let mut request = Request::new(command, std::iter::empty::<&str>());
    for revision in revisions {
        request = request.args([prefix, revision]);
    }
    request
}

pub fn split(revision: &str, files: &[String], parallel: bool, interactive: bool) -> Request {
    Request::new("split", ["-r", revision])
        .flag("--parallel", parallel)
        .flag("--interactive", interactive)
        .args(files.iter().map(|file| file_pattern(file)))
}

pub fn restore(revision: &str, files: &[String], interactive: bool) -> Request {
    Request::new("restore", ["-c", revision])
        .flag("--interactive", interactive)
        .args(files.iter().map(|file| file_pattern(file)))
}

pub fn absorb(revision: &str, targets: &[String], files: &[String]) -> Request {
    let mut request = Request::new("absorb", ["--from", revision, "--color", "never"]);
    for target in targets {
        request = request.args(["--into", target]);
    }
    request.args(files.iter().map(|file| file_pattern(file)))
}

pub fn parent(revisions: &[String]) -> Request {
    let joined = revisions.join("|");
    query(
        &format!("heads(::fork_point({joined}) & ~present({joined}))"),
        "commit_id.shortest()",
    )
    .args(["-n", "1"])
}

pub fn preview(
    arguments: &[String],
    replacements: &BTreeMap<&str, String>,
) -> Result<Request, String> {
    let mut expanded = Vec::new();
    for argument in arguments {
        let mut argument = argument.clone();
        for (name, value) in replacements {
            let value = if *name == "$file" {
                file_pattern(value)
            } else {
                value.clone()
            };
            argument = argument.replace(name, &value);
        }
        expanded.push(argument);
    }
    let mut request = Request::from_arguments(expanded)?;
    request.preview = super::preview::Preview::from_template(arguments, replacements);
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_bookmarks_with_pattern_syntax_remain_literal() {
        assert_eq!(
            file_pattern("glob:a\"b\\c.rs"),
            "file:\"glob:a\\\"b\\\\c.rs\""
        );
        assert_eq!(exact_pattern("glob:feature*"), "exact:\"glob:feature*\"");
        let request = preview(
            &[
                "diff".into(),
                "-r".into(),
                "$change_id".into(),
                "$file".into(),
            ],
            &BTreeMap::from([
                ("$change_id", "abc/0".into()),
                ("$file", "some dir/a b.rs".into()),
            ]),
        )
        .unwrap();
        assert_eq!(
            request.arguments,
            ["-r", "abc/0", "file:\"some dir/a b.rs\""]
        );
        assert!(preview(&[], &BTreeMap::new()).is_err());
    }

    #[test]
    fn multiline_descriptions_are_sent_on_stdin_without_shell_parsing() {
        let content = "title\n\n$HOME `literal` \"quoted\"\n";
        let request = set_description("abc", "before", content, true);
        assert_eq!(
            request.arguments,
            ["-r", "abc", "--stdin", "--ignore-immutable"]
        );
        assert_eq!(request.input.unwrap(), content.as_bytes());
    }

    #[test]
    fn recorded_queries_do_not_snapshot_or_depend_on_the_default_subcommand() {
        for request in [
            log("all()", 50, "builtin_log_compact"),
            query("@", "description"),
            evolog("@"),
            oplog(20),
            op_show("@"),
            files("@"),
            operation_id(),
        ] {
            assert!(!request.command.is_empty());
            assert!(
                request
                    .arguments
                    .iter()
                    .any(|arg| arg == "--ignore-working-copy")
            );
        }
        let log = log("all()", 50, "builtin_log_compact");
        assert!(
            log.arguments
                .last()
                .unwrap()
                .to_string_lossy()
                .contains("if(divergent")
        );
    }
}
