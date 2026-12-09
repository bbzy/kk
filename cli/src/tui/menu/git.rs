use std::collections::BTreeMap;
use std::collections::HashSet;

use super::*;

#[derive(Clone, Debug)]
struct Deletion {
    name: String,
    remote: String,
    commit: String,
}

#[derive(Clone, Debug)]
pub(super) struct Git {
    selected: Vec<Revision>,
    pub bookmarks: BTreeMap<usize, Vec<Bookmark>>,
    deletions: Vec<Deletion>,
}

impl Git {
    pub fn new(selected: Vec<Revision>) -> Self {
        Self {
            selected,
            bookmarks: BTreeMap::new(),
            deletions: Vec::new(),
        }
    }

    pub fn requests(&self) -> Vec<(Read, Request)> {
        let mut requests = vec![
            (
                Read::Remotes,
                Request::new("remote", ["list", "--ignore-working-copy"]),
            ),
            (
                Read::Deletions,
                Request::new(
                    "bookmark",
                    [
                        "list",
                        "-a",
                        "--template",
                        r#"if(remote && present && tracked && !tracking_present && !conflict, json(name) ++ "\t" ++ json(remote) ++ "\t" ++ json(normal_target.commit_id()) ++ "\n")"#,
                        "--color",
                        "never",
                        "--ignore-working-copy",
                    ],
                ),
            ),
        ];
        requests.extend(self.selected.iter().enumerate().map(|(index, revision)| {
            (
                Read::Selected(index),
                bookmarks::list(Some(&revision.change), false),
            )
        }));
        requests
    }

    pub fn load_deletions(&mut self, text: &str) {
        self.deletions = text
            .lines()
            .filter_map(|line| {
                let values: Vec<String> = line
                    .split('\t')
                    .map(serde_json::from_str)
                    .collect::<Result<_, _>>()
                    .ok()?;
                let [name, remote, commit]: [String; 3] = values.try_into().ok()?;
                Some(Deletion {
                    name,
                    remote,
                    commit,
                })
            })
            .collect();
    }

    pub fn items(&self, remote: &str, current: &Revision) -> Vec<Item> {
        let mut items = Vec::new();
        let mut related_items = Vec::new();
        let mut add = |category, title: String, description: String, request, shortcut, related| {
            let item = Item {
                category,
                title,
                description,
                request: Some(request),
                shortcut,
            };
            if related {
                related_items.push(item);
            } else {
                items.push(item);
            }
        };
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        let mut related_fetches = HashSet::new();
        for bookmarks in self.bookmarks.values() {
            for bookmark in bookmarks {
                let name = &bookmark.name;
                let local_matches = bookmark
                    .local
                    .as_ref()
                    .is_some_and(|local| local.points_to(&current.commit));
                if local_matches
                    || bookmark
                        .remotes
                        .iter()
                        .any(|item| item.name == remote && item.points_to(&current.commit))
                {
                    related_fetches.insert(name);
                }

                if bookmark.conflict {
                    continue;
                }

                if bookmark.local.is_some()
                    && (bookmark.remotes.is_empty()
                        || bookmark
                            .remotes
                            .iter()
                            .any(|item| item.name == remote && item.tracked))
                    && seen.insert(name.clone())
                {
                    names.push(name.clone());
                }
                for item in &bookmark.remotes {
                    add(
                        Category::Push,
                        format!("push --bookmark {name} --remote {}", item.name),
                        format!("Git push bookmark {name} to {}", item.name),
                        push_bookmarks(std::slice::from_ref(name), &item.name),
                        "",
                        local_matches,
                    );
                }
            }
        }
        add(
            Category::Push,
            format!("push --remote {remote}"),
            "Push tracking bookmarks in the current revset".into(),
            Request::new("push", ["--remote", remote]),
            "p",
            false,
        );
        add(
            Category::Push,
            format!("push --all --deleted --remote {remote}"),
            "Push all bookmarks (including new and deleted bookmarks)".into(),
            Request::new("push", ["--all", "--deleted", "--remote", remote]),
            "a",
            false,
        );
        if self.selected.len() > 1 {
            let mut request = Request::new("push", ["--remote", remote]);
            for revision in &self.selected {
                request = request.args(["--change", &revision.change]);
            }
            let flags = self
                .selected
                .iter()
                .map(|revision| format!("--change {}", revision.change))
                .collect::<Vec<_>>()
                .join(" ");
            let ids = self
                .selected
                .iter()
                .map(|revision| revision.change.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            add(
                Category::Push,
                format!("push {flags}"),
                format!("Push selected changes ({ids})"),
                request,
                "c",
                false,
            );
        }
        if !names.is_empty() {
            let flags = names
                .iter()
                .map(|name| format!("--bookmark {name}"))
                .collect::<Vec<_>>()
                .join(" ");
            add(
                Category::Push,
                format!("push {flags} --remote {remote}"),
                format!(
                    "Push all bookmarks in selected changes ({})",
                    names.join(", ")
                ),
                push_bookmarks(&names, remote),
                "b",
                false,
            );
        }
        for revision in &self.selected {
            let change = &revision.change;
            add(
                Category::Push,
                format!("push --change {change} --remote {remote}"),
                format!("Push the current change ({change})"),
                Request::new("push", ["--change", change, "--remote", remote]),
                if self.selected.len() > 1 { "" } else { "c" },
                revision.change == current.change,
            );
        }
        let is_current = |deletion: &Deletion| deletion.commit == current.commit;
        let mut deletions: Vec<_> = self
            .deletions
            .iter()
            .filter(|deletion| deletion.remote == remote)
            .collect();
        deletions.sort_by(|a, b| is_current(b).cmp(&is_current(a)).then(a.name.cmp(&b.name)));
        for deletion in &deletions {
            let name = &deletion.name;
            add(
                Category::Delete,
                format!("push --bookmark {name} --remote {remote}"),
                format!(
                    "Delete remote bookmark {name} from {remote}{}",
                    if is_current(deletion) {
                        " (current change)"
                    } else {
                        ""
                    }
                ),
                push_bookmarks(std::slice::from_ref(name), remote),
                "",
                is_current(deletion),
            );
        }
        if !deletions.is_empty() {
            let names: Vec<_> = deletions
                .iter()
                .map(|deletion| deletion.name.clone())
                .collect();
            let flags = names
                .iter()
                .map(|name| format!("--bookmark {name}"))
                .collect::<Vec<_>>()
                .join(" ");
            add(
                Category::Delete,
                format!("push {flags} --remote {remote}"),
                "Push all deleted bookmarks".into(),
                push_bookmarks(&names, remote),
                "a",
                false,
            );
        }
        add(
            Category::Push,
            format!("push --tracked --remote {remote}"),
            "Push all tracked bookmarks".into(),
            Request::new("push", ["--tracked", "--remote", remote]),
            "t",
            false,
        );
        let mut fetch_names = HashSet::new();
        for bookmarks in self.bookmarks.values() {
            for bookmark in bookmarks {
                let name = &bookmark.name;
                if !fetch_names.insert(name.clone()) {
                    continue;
                }
                add(
                    Category::Fetch,
                    format!("fetch --branch {name} --remote {remote}"),
                    format!("Fetch bookmark {name} from {remote}"),
                    Request::new(
                        "fetch",
                        [
                            "--branch",
                            &backend::exact_pattern(name),
                            "--remote",
                            remote,
                        ],
                    ),
                    "",
                    related_fetches.contains(name),
                );
            }
        }
        add(
            Category::Fetch,
            format!("fetch --remote {remote}"),
            "Fetch from remote".into(),
            Request::new("fetch", ["--remote", remote]),
            "f",
            false,
        );
        add(
            Category::Fetch,
            format!("fetch --tracked --remote {remote}"),
            "Fetch from remote".into(),
            Request::new("fetch", ["--tracked", "--remote", remote]),
            "t",
            false,
        );
        add(
            Category::Fetch,
            "fetch --all-remotes".into(),
            "Fetch from all remotes".into(),
            Request::new("fetch", ["--all-remotes"]),
            "a",
            false,
        );
        related_items.extend(items);
        related_items
    }
}

fn push_bookmarks(names: &[String], remote: &str) -> Request {
    let mut request = Request::new("push", [] as [&str; 0]);
    for name in names {
        request = request.args(["--bookmark", &backend::exact_pattern(name)]);
    }
    request.args(["--remote", remote])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_related_items_are_first_and_batch_shortcuts_still_use_checked_changes() {
        let current = Revision {
            change: "current".into(),
            commit: "current-commit".into(),
        };
        let other = Revision {
            change: "other".into(),
            commit: "other-commit".into(),
        };
        let mut menu = Menu::new_git(9, current.clone(), vec![other, current]);
        menu.loaded(Read::Remotes, "origin url\n");
        menu.loaded(
            Read::Selected(0),
            "\"other\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"other-commit\"\n",
        );
        menu.loaded(
            Read::Selected(1),
            "\"current\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"current-commit\"\n",
        );

        menu.action("git.fetch");
        assert_eq!(
            menu.items[menu.visible[0]].title,
            "fetch --branch current --remote origin"
        );
        assert_eq!(
            menu.items[menu.visible[1]].title,
            "fetch --branch other --remote origin"
        );
        assert_eq!(
            menu.action("git.fetch"),
            Outcome::ExecuteMenu {
                request: Request::new("fetch", ["--remote", "origin"]),
                id: 9,
                close: true,
            }
        );

        menu.running = false;
        menu.action("git.push");
        assert_eq!(
            menu.items[menu.visible[0]].title,
            "push --change current --remote origin"
        );
        assert_eq!(
            menu.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), 80)
                .1,
            Outcome::ExecuteMenu {
                request: Request::new(
                    "push",
                    [
                        "--remote", "origin", "--change", "other", "--change", "current"
                    ],
                ),
                id: 9,
                close: true,
            }
        );
    }

    #[test]
    fn fetch_suggestions_follow_selected_bookmarks_and_remote() {
        let revision = Revision {
            change: "change".into(),
            commit: "abc".into(),
        };
        let mut menu = Menu::new_git(9, revision.clone(), vec![revision]);
        menu.loaded(Read::Remotes, "origin url\nbackup url\n");
        let data = "\"topic*\"\t\"origin\"\ttrue\tfalse\ttrue\tfalse\t\"abc\"\n";
        menu.loaded(Read::Selected(0), data);
        menu.action("git.fetch");
        let index = menu
            .visible
            .iter()
            .position(|index| menu.items[*index].title.contains("--branch topic*"))
            .unwrap();
        menu.cursor = index;
        assert_eq!(
            menu.items[menu.visible[index]].request.as_ref().unwrap(),
            &Request::new(
                "fetch",
                ["--branch", "exact:\"topic*\"", "--remote", "origin"]
            )
        );
        let items = menu.git.as_ref().unwrap().items("backup", &menu.revision);
        assert!(items.iter().any(|item| item.request.as_ref().unwrap()
            == &Request::new(
                "fetch",
                ["--branch", "exact:\"topic*\"", "--remote", "backup"]
            )));
    }

    #[test]
    fn tracked_bookmarks_are_remote_specific_and_deletions_use_exact_patterns() {
        let current = Revision {
            change: "change/0".into(),
            commit: "abc".into(),
        };
        let mut git = Git::new(vec![current.clone()]);
        git.bookmarks.insert(
            0,
            bookmarks::parse(concat!(
                "\"glob:topic*\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t",
                "{\"prefix\":\"a\",\"rest\":\"bc\"}\n",
                "\"glob:topic*\"\t\"origin\"\ttrue\ttrue\tfalse\tfalse\t\"abc\"\n",
                "\"glob:topic*\"\t\"backup\"\ttrue\tfalse\tfalse\tfalse\t\"abc\"\n",
            )),
        );
        git.load_deletions(concat!(
            "\"old*\"\t\"origin\"\t\"abc\"\n",
            "\"other\"\t\"backup\"\t\"def\"\n",
        ));
        let origin = git.items("origin", &current);
        assert!(origin.iter().any(|item| item.shortcut == "b"));
        assert!(
            origin
                .iter()
                .filter(|item| item
                    .request
                    .as_ref()
                    .unwrap()
                    .arguments
                    .iter()
                    .any(|arg| arg == "--bookmark"))
                .all(|item| item
                    .request
                    .as_ref()
                    .unwrap()
                    .arguments
                    .iter()
                    .any(|arg| arg.to_string_lossy().starts_with("exact:")))
        );
        let deletions: Vec<_> = origin
            .iter()
            .filter(|item| item.category == Category::Delete)
            .collect();
        assert_eq!(deletions.len(), 2);
        assert!(deletions[0].description.ends_with("(current change)"));
        assert_eq!(
            deletions[0].request.as_ref().unwrap().arguments,
            ["--bookmark", "exact:\"old*\"", "--remote", "origin"]
        );
        let backup = git.items("backup", &current);
        assert!(!backup.iter().any(|item| item.shortcut == "b"));
        assert!(
            backup
                .iter()
                .filter(|item| item.category == Category::Delete)
                .all(|item| !item.title.contains("old*"))
        );
    }

    #[test]
    fn deletion_filter_requires_explicit_confirmation_and_fetch_repeats_default() {
        let revision = Revision {
            change: "change".into(),
            commit: "abc".into(),
        };
        let mut menu = Menu::new_git(7, revision.clone(), vec![revision]);
        menu.loaded(
            Read::Remotes,
            "origin https://example.invalid/repo\nbackup https://example.invalid/backup\n",
        );
        menu.loaded(Read::Deletions, "\"old\"\t\"origin\"\t\"abc\"\n");
        assert_eq!(menu.action("git.delete"), Outcome::Changed);
        assert_eq!(menu.action("git.delete"), Outcome::Changed);
        assert!(!menu.running);
        assert_eq!(menu.action("git.cancel"), Outcome::Changed);
        assert_eq!(menu.action("git.fetch"), Outcome::Changed);
        assert_eq!(
            menu.action("git.fetch"),
            Outcome::ExecuteMenu {
                request: Request::new("fetch", ["--remote", "origin"]),
                id: 7,
                close: true
            }
        );
    }
}
