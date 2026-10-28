use super::*;
use crate::tui::backend;

impl Pane {
    fn selections(&self) -> Vec<(usize, Node)> {
        if self.checked.is_empty() {
            self.rows
                .get(self.cursor)
                .map(|row| vec![(row.bookmark, self.row_node(row))])
                .unwrap_or_default()
        } else {
            self.all_nodes()
                .into_iter()
                .filter(|(_, node)| self.checked.contains(&node.target()))
                .collect()
        }
    }

    pub fn batch_selection(&self) -> Vec<(Bookmark, Node)> {
        self.selections()
            .into_iter()
            .map(|(index, node)| (self.bookmarks[index].clone(), node))
            .collect()
    }

    pub fn batch_confirmation(
        &mut self,
        verb: &str,
        selections: Vec<(Bookmark, Node)>,
        default_remote: &str,
    ) {
        let count = selections
            .iter()
            .map(|(_, node)| &node.name)
            .collect::<HashSet<_>>()
            .len();
        let mut seen = HashSet::new();
        let mut requests = Vec::new();
        for (bookmark, node) in selections {
            let pattern = backend::exact_pattern(&node.name);
            let mut add = |verb: &str, remote: Option<&str>| {
                let key = (node.name.clone(), remote.map(str::to_owned));
                if !seen.insert(key) {
                    return;
                }
                let mut request = Request::new("bookmark", [verb, &pattern]);
                if let Some(remote) = remote {
                    request = request.args(["--remote", &backend::exact_pattern(remote)]);
                }
                requests.push(request);
            };
            match verb {
                "delete" if node.remote.is_none() && !node.deleted => add("delete", None),
                "forget" if !node.name.is_empty() => add("forget", None),
                "track" => {
                    if let Some(remote) = &node.remote {
                        if !node.tracked {
                            add("track", Some(remote));
                        }
                    } else if !node.deleted && !default_remote.is_empty() {
                        add("track", Some(default_remote));
                    }
                }
                "untrack" => {
                    for remote in &bookmark.remotes {
                        if remote.tracked
                            && node.remote.as_ref().is_none_or(|name| name == &remote.name)
                        {
                            add("untrack", Some(&remote.name));
                        }
                    }
                }
                _ => {}
            }
        }
        let target = if count > 1 {
            "the selected bookmarks"
        } else {
            "the selected bookmark"
        };
        self.confirm(
            format!("Are you sure you want to {verb} {target}?"),
            requests,
        );
    }

    pub fn command_confirmation(&mut self, verb: &str) {
        let Some(node) = self.selected() else { return };
        let target = node.target();
        let (message, request) = match verb {
            "edit" => (
                format!("Are you sure you want to edit {target}?"),
                Request::new("edit", [target.as_str()]),
            ),
            "new" if !node.commit.is_empty() => (
                format!("Are you sure you want to create a new change from {target}?"),
                Request::new("new", [node.commit.as_str()]),
            ),
            "push" | "fetch" => {
                let mut request = Request::new(
                    verb,
                    [
                        if verb == "push" {
                            "--bookmark"
                        } else {
                            "--branch"
                        },
                        &backend::exact_pattern(&node.name),
                    ],
                );
                if let Some(remote) = node.remote {
                    request = request.args(["--remote", &remote]);
                }
                (
                    format!("Are you sure you want to {verb} {target}?"),
                    request,
                )
            }
            _ => return,
        };
        self.confirm(message, vec![request]);
    }

    fn confirm(&mut self, message: String, requests: Vec<Request>) {
        if !requests.is_empty() {
            self.confirmation = Some(Confirmation {
                message,
                requests,
                selected: 0,
            });
        }
    }

    pub fn confirm_selection(&mut self, index: usize) -> Vec<Request> {
        self.confirmation
            .take()
            .filter(|_| index == 0)
            .map(|dialog| dialog.requests)
            .unwrap_or_default()
    }
}
