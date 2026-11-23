use super::*;

impl App {
    pub(super) fn request_oplog(&mut self) {
        self.oplog_generation = self.oplog_generation.wrapping_add(1);
        let limit = self
            .config
            .get(&["oplog", "limit"])
            .and_then(toml::Value::as_integer)
            .unwrap_or(200)
            .max(0) as usize;
        self.read(Read::Oplog(self.oplog_generation), backend::oplog(limit));
    }

    pub(super) fn close_oplog(&mut self) {
        self.oplog = None;
        self.oplog_generation = self.oplog_generation.wrapping_add(1);
        self.close_count = self.close_count.wrapping_add(1);
        self.last_closed_applied = false;
        self.refresh(false);
        self.request_preview();
    }

    pub(super) fn graph_action(&mut self, name: &str, args: &toml::Table) -> bool {
        if name == "revisions.open_evolog" {
            if let Some(current) = self.current() {
                let request = backend::evolog(&current.change);
                self.start_operation(Operation::Evolution(history::Evolution::new(current)));
                self.read(Read::Evolution(self.operation_generation), request);
            }
            return true;
        }
        if name == "ui.open_oplog" {
            self.oplog = Some(OperationLog::default());
            self.request_oplog();
            return true;
        }
        if let Some(action) = name.strip_prefix("revisions.evolog.") {
            let Some(Operation::Evolution(evolution)) = &mut self.operation else {
                return true;
            };
            match action {
                "cancel" => {
                    if self.status_expanded && self.overlay.is_none() {
                        self.status_expanded = false;
                    } else {
                        self.close_operation();
                    }
                }
                "move_up" | "move_down" | "page_up" | "page_down" => {
                    let delta: isize = if action.ends_with("up") { -1 } else { 1 };
                    if evolution.restoring {
                        self.select(self.revisions.cursor.saturating_add_signed(delta));
                    } else {
                        let delta = if action.starts_with("page_") {
                            let span = evolution
                                .list
                                .visible
                                .last()
                                .zip(evolution.list.visible.first())
                                .map_or(1, |(last, first)| {
                                    last.index.saturating_sub(first.index + 1).max(1)
                                });
                            delta * span as isize
                        } else {
                            delta
                        };
                        evolution.cursor = evolution
                            .cursor
                            .saturating_add_signed(delta)
                            .min(evolution.rows.len().saturating_sub(1));
                        evolution.ensure_visible = true;
                    }
                }
                "restore" => {
                    if evolution.current().is_some() {
                        evolution.restoring = true;
                    }
                }
                "apply" if evolution.restoring && !self.revisions.rows.is_empty() => {
                    if let Some(current) = evolution.current() {
                        let request = Request::new(
                            "restore",
                            [
                                "--from",
                                &current.commit_id,
                                "--into",
                                &evolution.target.change,
                                "--restore-descendants",
                            ],
                        );
                        let select = Some(evolution.target.change.clone());
                        self.execute(Applied {
                            request,
                            interactive: false,
                            select,
                            display_diff: false,
                            keep_operation: false,
                            on_success: None,
                        });
                    }
                }
                "apply" => {}
                "diff" => {
                    if !evolution.restoring {
                        if let Some(current) = evolution.current() {
                            let request = backend::diff(&current.commit_id, &[]);
                            self.read(Read::Diff, request);
                        }
                    }
                }
                _ => return false,
            }
            self.ensure_visible = true;
            self.request_preview();
            return true;
        }
        let Some(action) = name.strip_prefix("oplog.") else {
            return false;
        };
        let explicit = args
            .get("operation_id")
            .and_then(toml::Value::as_str)
            .filter(|id| !id.is_empty());
        let id = explicit.map(str::to_owned).or_else(|| {
            self.oplog
                .as_ref()
                .and_then(OperationLog::current)
                .map(|row| row.id.clone())
        });
        match action {
            "close" => {
                if self.status_expanded && self.overlay.is_none() {
                    self.status_expanded = false;
                } else {
                    self.close_oplog();
                }
            }
            "diff" => {
                if let Some(id) = id {
                    self.read(Read::Diff, backend::op_show(&id));
                }
            }
            "restore" | "revert" => {
                if let Some(id) = id {
                    self.close_oplog();
                    self.execute(Applied {
                        request: Request::new("op", [action, &id]),
                        interactive: false,
                        select: None,
                        display_diff: false,
                        keep_operation: false,
                        on_success: None,
                    });
                }
            }
            "move_up" | "move_down" | "page_up" | "page_down" => {
                if let Some(oplog) = &mut self.oplog {
                    oplog.navigate(
                        if action.ends_with("up") { -1 } else { 1 },
                        action.starts_with("page_"),
                    );
                }
            }
            "quick_search.clear" => {
                if let Some(oplog) = &mut self.oplog {
                    oplog.search.clear();
                }
            }
            "quick_search.next" | "quick_search.prev" => {
                if let Some(oplog) = &mut self.oplog {
                    let backwards = action.ends_with("prev");
                    let start = if backwards {
                        oplog
                            .cursor
                            .checked_sub(1)
                            .unwrap_or(oplog.rows.len().saturating_sub(1))
                    } else {
                        oplog.cursor + 1
                    };
                    oplog.find(start, backwards);
                }
            }
            _ => return false,
        }
        self.request_preview();
        true
    }
}
