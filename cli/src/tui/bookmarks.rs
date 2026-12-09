use super::backend;
use super::command::Request;
use super::input::Input;
use super::operations::Revision;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub commit: String,
    pub targets: Vec<String>,
    pub present: bool,
    pub conflict: bool,
    pub tracked: bool,
}

impl Remote {
    pub fn points_to(&self, commit: &str) -> bool {
        self.present && self.targets.iter().any(|target| target == commit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bookmark {
    pub name: String,
    pub local: Option<Remote>,
    pub remotes: Vec<Remote>,
    pub conflict: bool,
    pub backwards: bool,
}

// JSON fields preserve legal names containing quotes, semicolons or tabs.
pub fn list(revision: Option<&str>, movable: bool) -> Request {
    list_with_target(revision, movable, None)
}

pub fn at_commit_or_local_conflicts(commit: &str) -> Request {
    list_with_target(None, false, Some(commit))
}

fn list_with_target(revision: Option<&str>, movable: bool, commit: Option<&str>) -> Request {
    let backwards = if movable {
        format!(
            "if(normal_target, normal_target.contained_in({}), false)",
            serde_json::to_string(&format!("{}::", revision.unwrap_or("@"))).unwrap()
        )
    } else {
        "false".into()
    };
    let mut template = format!(
        r#"json(name) ++ "\t" ++ json(if(remote, remote, ".")) ++ "\t" ++ present
            ++ "\t" ++ tracked ++ "\t" ++ conflict ++ "\t" ++ {backwards}
            ++ "\t" ++ if(normal_target, json(normal_target.commit_id().shortest(1)), json(""))
            ++ "\t" ++ json(added_targets.filter(|target| target).map(|target| stringify(target.commit_id())))
            ++ "\n""#
    );
    if movable {
        if let Some(revision) = revision {
            let related = serde_json::to_string(&format!("::{revision} | {revision}::")).unwrap();
            template = format!(
                "if(conflict || (normal_target && normal_target.contained_in({related})), \
                 {template})"
            );
        }
    }
    if let Some(commit) = commit {
        let commit = serde_json::to_string(commit).unwrap();
        template = format!(
            "if((!remote && conflict) || added_targets.any(|target| target && \
             stringify(target.commit_id()) == {commit}), {template})"
        );
    }

    let mut request = Request::new(
        "bookmark",
        [
            "list",
            "--template",
            &template,
            "--color",
            "never",
            "--ignore-working-copy",
        ],
    );
    if !movable {
        request = request.arg("-a");
        if let Some(revision) = revision {
            request = request.args(["-r", revision]);
        }
    }
    request
}

pub fn parse(text: &str) -> Vec<Bookmark> {
    let mut bookmarks: Vec<Bookmark> = Vec::new();
    for line in text.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        if !(7..=8).contains(&fields.len()) {
            continue;
        }
        let (Ok(name), Ok(remote), Ok(commit)) = (
            serde_json::from_str::<String>(fields[0]),
            serde_json::from_str::<String>(fields[1]),
            serde_json::from_str::<serde_json::Value>(fields[6]),
        ) else {
            continue;
        };
        let commit = match commit {
            serde_json::Value::String(commit) => commit,
            serde_json::Value::Object(fields) => match (fields.get("prefix"), fields.get("rest")) {
                (
                    Some(serde_json::Value::String(prefix)),
                    Some(serde_json::Value::String(rest)),
                ) => format!("{prefix}{rest}"),
                _ => continue,
            },
            _ => continue,
        };
        let targets = match fields.get(7) {
            Some(value) => match serde_json::from_str::<Vec<String>>(value) {
                Ok(targets) => targets,
                Err(_) => continue,
            },
            None if !commit.is_empty() => vec![commit.clone()],
            None => Vec::new(),
        };
        let index = bookmarks
            .iter()
            .position(|bookmark| bookmark.name == name)
            .unwrap_or_else(|| {
                bookmarks.push(Bookmark {
                    name,
                    local: None,
                    remotes: Vec::new(),
                    conflict: false,
                    backwards: false,
                });
                bookmarks.len() - 1
            });
        let bookmark = &mut bookmarks[index];
        bookmark.conflict |= fields[4] == "true";
        bookmark.backwards |= fields[5] == "true";
        let remote = Remote {
            name: remote,
            commit,
            targets,
            present: fields[2] == "true",
            conflict: fields[4] == "true",
            tracked: fields[3] == "true",
        };
        if remote.name == "." {
            bookmark.local = Some(remote);
        } else if remote.name == "origin" {
            bookmark.remotes.insert(0, remote);
        } else {
            bookmark.remotes.push(remote);
        }
    }
    bookmarks
}

pub fn move_to(revision: &str, name: &str, backwards: bool) -> Request {
    Request::new(
        "bookmark",
        ["move", &backend::exact_pattern(name), "--to", revision],
    )
    .flag("--allow-backwards", backwards)
}

#[derive(Clone, Debug)]
pub struct Set {
    pub revision: Revision,
    pub input: Input,
    pub suggestions: Vec<String>,
    suggestion_index: Option<usize>,
}

impl Set {
    pub fn new(revision: Revision, value: &str) -> Self {
        Self {
            revision,
            input: Input::new(value, false),
            suggestions: Vec::new(),
            suggestion_index: None,
        }
    }

    pub fn edited(&mut self) {
        let value: String = self
            .input
            .value()
            .replace(' ', "-")
            .chars()
            .take(120)
            .collect();
        if value != self.input.value() {
            let cursor = self.input.cursor.min(value.chars().count());
            self.input.set(&value);
            self.input.cursor = cursor;
        }
        self.suggestion_index = None;
    }

    pub fn complete(&mut self, reverse: bool) {
        let value = self.input.value();
        let candidates: Vec<_> = self
            .suggestions
            .iter()
            .filter(|name| name.starts_with(value.trim()))
            .collect();
        if candidates.is_empty() {
            return;
        }
        let index = match self.suggestion_index {
            None if reverse => candidates.len() - 1,
            None => 0,
            Some(index) if reverse => (index + candidates.len() - 1) % candidates.len(),
            Some(index) => (index + 1) % candidates.len(),
        };
        self.input.set(candidates[index]);
        self.suggestion_index = Some(index);
    }

    pub fn suggestion(&self) -> String {
        let value = self.input.value();
        self.suggestions
            .iter()
            .find_map(|name| name.strip_prefix(&value).map(str::to_owned))
            .unwrap_or_default()
    }

    pub fn apply(&self) -> Request {
        Request::new(
            "bookmark",
            ["set", "-r", &self.revision.change, &self.input.value()],
        )
    }
}

#[derive(Clone, Debug)]
pub struct Target {
    pub revision: Revision,
    pub name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_names_and_remote_state_survive_grouping() {
        let text = concat!(
            "\"semi;quote\\\"\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"abc\"\n",
            "\"semi;quote\\\"\"\t\"backup\"\ttrue\tfalse\ttrue\tfalse\t\"def\"\n",
            "\"semi;quote\\\"\"\t\"origin\"\ttrue\ttrue\tfalse\tfalse\t\"abc\"\n",
        );
        let result = parse(text);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "semi;quote\"");
        assert!(result[0].conflict);
        assert!(result[0].local.as_ref().unwrap().present);
        assert_eq!(result[0].remotes[0].name, "origin");
        assert!(result[0].remotes[0].tracked);
        assert!(!result[0].remotes[1].tracked);
        let structured = parse(
            "\"topic\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t{\"prefix\":\"a\",\"rest\":\"bc\"}\n",
        );
        assert_eq!(structured[0].local.as_ref().unwrap().commit, "abc");
    }
}
