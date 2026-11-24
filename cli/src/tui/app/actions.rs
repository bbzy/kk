use super::*;
use crate::tui::operations::RewriteKind;
use crate::tui::operations::Source;
use crate::tui::operations::Target;

impl App {
    pub fn action(&mut self, name: &str, args: &toml::Table, builtin: bool) -> bool {
        if let Err(error) = super::super::config::validate_arguments(name, args) {
            self.flash.error(error);
            return true;
        }
        if matches!(
            name,
            "ui.quit"
                | "bookmarks.quit"
                | "git.quit"
                | "oplog.quit"
                | "revisions.details.quit"
                | "revisions.evolog.quit"
        ) {
            self.effects.push(Effect::Quit);
            return true;
        }
        if matches!(name, "password.apply" | "password.cancel") {
            if let Some(password) = self.password.take() {
                password.submit(name == "password.apply");
                self.dispatcher.reset();
            }
            return true;
        }
        if name == "ui.open_workspaces" {
            self.open_workspaces();
            return true;
        }
        if name == "ui.change_theme" {
            if let Err(error) = self.set_theme(args["name"].as_str().unwrap()) {
                self.flash.error(error);
            }
            return true;
        }
        if name == "ui.open_command_history" {
            if !self.flash.action("command_history.close") {
                self.finish_overlay(None);
                self.flash.open_history();
            } else {
                self.close_count = self.close_count.wrapping_add(1);
                self.last_closed_applied = false;
            }
            self.dispatcher.reset();
            return true;
        }
        if self.flash.action(name) {
            if !self.flash.history_open() {
                self.close_count = self.close_count.wrapping_add(1);
                self.last_closed_applied = false;
            }
            self.dispatcher.reset();
            return true;
        }
        if self.picker_action(name, args) {
            return true;
        }
        if self.revset_action(name, args) {
            return true;
        }
        if name == "ui.cancel" {
            if let Some(overlay) = &mut self.overlay {
                let outcome = overlay.action(name);
                if self.overlay_outcome(outcome) {
                    return true;
                }
            }
        }
        if self.annotation_action(name) {
            return true;
        }
        if self.diff_action(name) {
            return true;
        }
        if self.file_action(name) {
            return true;
        }
        if name.ends_with(".ace_jump") {
            let rows = self
                .history_list
                .visible
                .iter()
                .filter_map(|item| self.revisions.rows.get(item.index))
                .cloned();
            self.ace_jump = Some(super::super::ace_jump::Jump::new(rows));
            self.dispatcher.reset();
            return true;
        }
        if name == "revisions.ace_jump.cancel"
            || name == "revisions.ace_jump.apply"
            || (name == "ui.cancel" && self.ace_jump.is_some())
        {
            let revision = if name.ends_with(".apply") {
                self.ace_jump
                    .as_ref()
                    .and_then(super::super::ace_jump::Jump::first)
            } else {
                None
            };
            self.finish_ace_jump(revision);
            return true;
        }
        if name == "ui.open_undo" || name == "ui.open_redo" {
            self.finish_overlay(None);
            self.next_dialog = self.next_dialog.wrapping_add(1);
            self.overlay = Some(Overlay::Confirmation(overlay::Confirmation {
                id: self.next_dialog,
                command: if name == "ui.open_undo" {
                    "undo"
                } else {
                    "redo"
                },
                content: Text::default(),
                selected: 0,
                loaded: false,
            }));
            self.read(Read::Confirmation(self.next_dialog), backend::oplog(1));
            return true;
        }
        if name == "ui.open_help" {
            self.status_expanded = false;
            self.finish_overlay(None);
            self.overlay = Some(Overlay::Help(overlay::Help {
                groups: super::super::help::all_groups(&self.config.bindings),
                filtering: false,
                input: Input::new("", false),
                scroll: 0,
            }));
            return true;
        }
        if let Some(overlay) = &mut self.overlay {
            let outcome = overlay.action(name);
            if self.overlay_outcome(outcome) {
                return true;
            }
        }
        if self.details_action(name, args) {
            return true;
        }
        if self.graph_action(name, args) {
            return true;
        }
        if self.bookmark_action(name, args) {
            return true;
        }
        if self.pane_action(name) {
            return true;
        }
        let force = args
            .get("force")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
            || name.ends_with(".force_apply")
            || name.ends_with(".force_accept");
        match name {
            "ui.expand_status" => {
                if self.prompt.is_none() && (self.status_truncated || self.status_expanded) {
                    self.status_expanded = !self.status_expanded;
                }
            }
            "ui.suspend" => self.effects.push(Effect::Suspend),
            "ui.cancel" => {
                if !self.flash.is_empty() {
                    self.flash.dismiss_oldest();
                } else if self.status_expanded {
                    self.status_expanded = false;
                } else if self.prompt.take().is_some() {
                    self.set_prompt(None);
                    self.dispatcher.reset();
                } else if self.diff.is_some() {
                    self.close_diff();
                } else if self.oplog.is_some() {
                    self.close_oplog();
                } else if self.operation.is_some() {
                    self.cancel_operation();
                }
            }
            "ui.focus_next_pane" => {
                if self.bookmark_pane.visible {
                    self.split.focused = !self.split.focused;
                    if !self.split.focused {
                        self.bookmark_pane.filtering = false;
                    }
                }
            }
            "ui.preview_toggle" => {
                self.preview_visible = !self.preview_visible;
                self.bookmark_pane.hide();
                self.focus_primary();
                self.preview_generation = self.preview_generation.wrapping_add(1);
                self.request_preview();
            }
            "ui.preview_toggle_bottom" => {
                self.show_preview();
                self.split.toggle_position();
                self.request_preview();
            }
            "ui.preview_expand" | "ui.preview_shrink" => {
                let increment = self
                    .config
                    .number(&["preview", "width_increment_percentage"])
                    .unwrap_or(5.0);
                self.split.resize(if name == "ui.preview_expand" {
                    increment
                } else {
                    -increment
                });
            }
            "ui.preview_scroll_up" => self.preview.scroll(-1),
            "ui.preview_scroll_down" => self.preview.scroll(1),
            "ui.preview_half_page_up" => self
                .preview
                .scroll(-isize::try_from(self.preview.area.height / 2).unwrap_or(0)),
            "ui.preview_half_page_down" => self
                .preview
                .scroll(isize::try_from(self.preview.area.height / 2).unwrap_or(0)),
            "ui.preview.show" => {
                self.show_preview();
                if let Some(content) = args.get("content").and_then(toml::Value::as_str) {
                    self.preview_generation = self.preview_generation.wrapping_add(1);
                    if let Err(error) = self.preview.set(content.as_bytes()) {
                        self.flash.error(error);
                    }
                }
            }
            "revset.edit" | "ui.open_revset" => {
                let clear = args
                    .get("clear")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                self.open_revset(clear);
            }
            "revset.set" | "revset.reset" => {
                let value = if name == "revset.reset" {
                    self.default_revset.as_str()
                } else {
                    args.get("value")
                        .and_then(toml::Value::as_str)
                        .unwrap_or("")
                };
                self.set_revset(value.to_owned());
            }
            "ui.quick_search" => {
                self.pending_search = None;
                if self.operation.is_none() || self.oplog.is_some() {
                    let mut prompt = Prompt::new(PromptKind::Search, "");
                    prompt.prefix = Some(super::super::prefix_suggestions::PrefixSuggestions::new(
                        self.histories.entries("search", true),
                    ));
                    self.set_prompt(Some(prompt));
                }
            }
            "ui.exec_jj" => self.open_command_prompt(PromptKind::Kk, ""),
            "ui.exec_shell" => self.open_command_prompt(PromptKind::Shell, ""),
            "status.input.autocomplete"
            | "status.input.move_up"
            | "status.input.move_down"
            | "status.input.page_up"
            | "status.input.page_down" => {
                if let Some(prompt) = &mut self.prompt {
                    if let Some(suggestions) = &mut prompt.suggestions {
                        if name.ends_with(".autocomplete") {
                            suggestions.cycle();
                            if prompt.kind == PromptKind::Kk
                                && let Some(selected) = suggestions.selected()
                            {
                                prompt.input.set(selected);
                            }
                        } else {
                            suggestions.navigate(
                                if name.ends_with("up") { 1 } else { -1 },
                                &mut prompt.input,
                            );
                            if prompt.kind == PromptKind::Kk
                                && let Some(selected) = suggestions.selected()
                            {
                                prompt.input.set(selected);
                            }
                        }
                    }
                }
            }
            "revset.apply" | "status.input.apply" | "revisions.quick_search.input.apply" => {
                self.apply_prompt()
            }
            "revset.cancel" | "status.input.cancel" | "revisions.quick_search.input.cancel" => {
                if name == "revset.cancel" && self.prompt.is_none() {
                    return self.action("ui.cancel", args, true);
                }
                self.set_prompt(None);
                self.dispatcher.reset();
            }
            "revisions.quick_search.clear" => {
                self.pending_search = None;
                self.search.clear();
            }
            "revisions.quick_search.next" | "revisions.quick_search.prev" => {
                self.find_next(name.ends_with("prev"))
            }
            "revisions.move_up" => self.move_revisions(-1, false, true, true),
            "revisions.move_down" => self.move_revisions(1, false, true, true),
            "revisions.page_up" | "revisions.page_down" => {
                self.move_revisions(if name.ends_with("up") { -1 } else { 1 }, true, true, true);
            }
            "revisions.go_to_top" => self.select(0),
            "revisions.go_to_bottom" => {
                self.select(self.revisions.rows.len().saturating_sub(1));
                self.more_history();
            }
            "revisions.refresh" => self.refresh_revisions(false, ""),
            "revisions.evolog.split" => {
                if let Some(Operation::Evolution(evolution)) = &self.operation
                    && !evolution.restoring
                {
                    let Some(historical) = evolution.current() else {
                        self.flash.error("no evolog commit selected");
                        return true;
                    };
                    if historical.commit_id == evolution.revision.commit {
                        self.flash
                            .error("select a hidden evolog commit to split at");
                        return true;
                    }
                    let change = evolution.revision.change.clone();
                    let restore = Applied {
                        request: Request::new(
                            "restore",
                            [
                                "--from",
                                &historical.commit_id,
                                "--into",
                                &change,
                                "--restore-descendants",
                            ],
                        ),
                        interactive: false,
                        select: Some(change.clone()),
                        display_diff: false,
                        keep_operation: false,
                        on_success: None,
                    };
                    self.execute(Applied {
                        request: Request::new(
                            "duplicate",
                            ["-r", &change, "--insert-after", &change],
                        ),
                        interactive: false,
                        select: None,
                        display_diff: false,
                        keep_operation: true,
                        on_success: Some(Box::new(restore)),
                    });
                }
            }
            "revisions.toggle_select" => {
                self.toggle_selected();
                if !builtin {
                    self.action("revisions.jump_to_parent", args, true);
                }
            }
            "revisions.cancel" => {
                if self.operation.is_some() {
                    self.cancel_operation();
                } else if !self.revisions.checked.is_empty() {
                    self.revisions.checked.clear();
                } else {
                    return self.action("ui.cancel", args, true);
                }
            }
            "revisions.jump_to_parent" => {
                let revisions = self.selected();
                if !revisions.is_empty() {
                    self.read(
                        Read::Navigate {
                            query: 0,
                            selection: 0,
                            ensure_view: true,
                        },
                        backend::parent(&revisions),
                    );
                }
            }
            "revisions.jump_to_children" => {
                if let Some(current) = self.current() {
                    self.read(
                        Read::Navigate {
                            query: 0,
                            selection: 0,
                            ensure_view: true,
                        },
                        backend::query(&format!("{}+", current.commit), "commit_id.shortest()")
                            .args(["-n", "1"]),
                    );
                }
            }
            "revisions.jump_to_working_copy"
            | "revisions.abandon.jump_to_working_copy"
            | "revisions.absorb.jump_to_working_copy"
            | "revisions.duplicate.jump_to_working_copy"
            | "revisions.rebase.jump_to_working_copy"
            | "revisions.squash.jump_to_working_copy"
            | "revisions.set_parents.jump_to_working_copy" => {
                if let Some(index) = self
                    .revisions
                    .rows
                    .iter()
                    .position(|revision| revision.working_copy)
                {
                    self.select(index);
                }
            }
            "revisions.new" => {
                let selected = self.selected();
                if !selected.is_empty() {
                    self.run_simple(
                        backend::selected("new", "-r", &selected),
                        false,
                        Some("@".into()),
                    );
                }
            }
            "revisions.edit" | "revisions.force_edit" => {
                if let Some(current) = self.current() {
                    self.run_simple(
                        Request::new("edit", ["-r", &current.change])
                            .flag("--ignore-immutable", name == "revisions.force_edit"),
                        false,
                        Some(current.change),
                    );
                }
            }
            "revisions.describe" => {
                let selected = self.selected();
                if !selected.is_empty() {
                    self.run_simple(
                        Request::new("describe", ["--editor"])
                            .args(selected.iter().flat_map(|revision| ["-r", revision])),
                        true,
                        selected.last().cloned(),
                    );
                }
            }
            "revisions.commit" => self.run_simple(
                Request::new("commit", std::iter::empty::<&str>()),
                true,
                Some("@".into()),
            ),
            "revisions.diff_edit" | "revisions.resolve" => {
                if let Some(current) = self.current() {
                    self.run_simple(
                        Request::new(
                            if name == "revisions.resolve" {
                                "resolve"
                            } else {
                                "diffedit"
                            },
                            ["-r", &current.change],
                        ),
                        true,
                        Some(current.change),
                    );
                }
            }
            "revisions.split" | "revisions.split_parallel" => {
                if let Some(current) = self.current() {
                    self.run_simple(
                        backend::split(
                            &current.change,
                            &[],
                            name == "revisions.split_parallel",
                            false,
                        ),
                        true,
                        Some(current.change),
                    );
                }
            }
            "revisions.diff" => {
                if let Some(current) = self.current() {
                    self.read(Read::Diff, backend::diff(&current.change, &[]));
                }
            }
            "diff.cancel" => self.close_diff(),
            "diff.show" => {
                if let Some(content) = args.get("content").and_then(toml::Value::as_str) {
                    self.show_diff(content.as_bytes());
                }
            }
            "diff.scroll_up"
            | "diff.scroll_down"
            | "diff.page_up"
            | "diff.page_down"
            | "diff.half_page_up"
            | "diff.half_page_down"
            | "diff.move_top"
            | "diff.move_bottom" => {
                if let Some(diff) = &mut self.diff {
                    let diff = &mut diff.view;
                    let page = isize::try_from(diff.area.height).unwrap_or(0);
                    let amount = if name.contains("half_page") {
                        page / 2
                    } else if name.contains("page") {
                        page
                    } else {
                        1
                    };
                    match name {
                        "diff.move_top" => diff.offset = 0,
                        "diff.move_bottom" => {
                            diff.offset = diff.lines().len().saturating_sub(diff.area.height.into())
                        }
                        name if name.ends_with("up") => diff.scroll(-amount),
                        _ => diff.scroll(amount),
                    }
                }
            }
            "revisions.open_rebase" | "revisions.open_revert" | "revisions.open_duplicate" => {
                if let Some(current) = self.current() {
                    let kind = match name {
                        "revisions.open_rebase" => RewriteKind::Rebase,
                        "revisions.open_revert" => RewriteKind::Revert,
                        _ => RewriteKind::Duplicate,
                    };
                    self.start_operation(Operation::Rewrite(operations::Rewrite::new(
                        kind,
                        self.selected(),
                        current,
                        Source::Revision,
                        Target::Onto,
                    )));
                }
            }
            "revisions.open_squash" => {
                if let Some(current) = self.current() {
                    let selected = self.selected();
                    self.start_operation(Operation::Squash(operations::Squash::new(
                        selected.clone(),
                        current,
                        Vec::new(),
                    )));
                    self.read(
                        Read::Navigate {
                            query: 0,
                            selection: 0,
                            ensure_view: true,
                        },
                        backend::parent(&selected),
                    );
                }
            }
            "revisions.open_new_between" => {
                if let Some(current) = self.current() {
                    self.start_operation(Operation::NewBetween(operations::NewBetween::new(
                        self.selected_revisions(),
                        current,
                    )));
                }
            }
            "revisions.open_diff_range" => {
                if let Some(current) = self.current() {
                    self.start_operation(Operation::DiffRange(operations::DiffRange::new(
                        current.clone(),
                        current,
                    )));
                }
            }
            "revisions.open_set_parents" => {
                if let Some(current) = self.current() {
                    let request = backend::query(
                        &current.change,
                        "parents.map(|x| x.commit_id().shortest())",
                    );
                    self.start_operation(Operation::SetParents(operations::SetParents::new(
                        current,
                    )));
                    self.read(Read::Parents(self.operation_generation), request);
                }
            }
            "revisions.open_absorb" => {
                if let Some(current) = self.current() {
                    let operation = operations::Absorb::new(current.change);
                    let query = operation.default_query();
                    self.start_operation(Operation::Absorb(operation));
                    self.read(Read::AbsorbDefaults(self.operation_query_generation), query);
                }
            }
            "revisions.open_abandon" => {
                if self.current().is_some() {
                    self.start_operation(Operation::Abandon(operations::Abandon::new(
                        self.selected(),
                    )));
                }
            }
            "revisions.open_inline_describe" => {
                if let Some(mut current) = self.current() {
                    if let Some(row) = self.revisions.selected() {
                        current.change = row.full_change_id().to_owned();
                    }
                    let revision = current.change.clone();
                    let request = backend::query(&revision, "description");
                    self.start_operation(Operation::Describe(Describe {
                        revision: current,
                        input: Input::new("", true),
                        original: String::new(),
                        loaded: false,
                        discard_confirmation: false,
                        discard_selected: true,
                    }));
                    self.read(
                        Read::Description(self.operation_generation, revision),
                        request,
                    );
                }
            }
            "revisions.rebase.set_target"
            | "revisions.revert.set_target"
            | "revisions.duplicate.set_target" => {
                if let Some(Operation::Rewrite(operation)) = &mut self.operation {
                    if let Some(target) = args
                        .get("target")
                        .and_then(toml::Value::as_str)
                        .and_then(Target::parse)
                    {
                        operation.set_target(target);
                    }
                }
            }
            "revisions.duplicate.select_descendants" => {
                if let Some(Operation::Rewrite(operation)) = &mut self.operation
                    && operation.kind == RewriteKind::Duplicate
                    && operation.source != Source::Descendants
                {
                    operation.source = Source::Descendants;
                    if let Some(query) = operation.highlight_query() {
                        self.read(Read::Highlights(self.operation_generation), query);
                    }
                }
            }
            "revisions.rebase.set_source" => {
                if let Some(Operation::Rewrite(operation)) = &mut self.operation
                    && operation.kind == RewriteKind::Rebase
                    && let Some(source) = args
                        .get("source")
                        .and_then(toml::Value::as_str)
                        .and_then(Source::parse)
                {
                    operation.source = source;
                    if let Some(query) = operation.highlight_query() {
                        self.read(Read::Highlights(self.operation_generation), query);
                    } else {
                        operation.highlighted = operation.from.iter().cloned().collect();
                        self.operation_query_generation =
                            self.operation_query_generation.wrapping_add(1);
                    }
                }
            }
            "revisions.rebase.skip_emptied" => {
                if let Some(Operation::Rewrite(operation)) = &mut self.operation {
                    operation.skip_emptied = !operation.skip_emptied;
                }
            }
            "revisions.squash.keep_emptied"
            | "revisions.squash.use_destination_msg"
            | "revisions.squash.interactive" => {
                if let Some(Operation::Squash(operation)) = &mut self.operation {
                    let option = match name {
                        "revisions.squash.keep_emptied" => &mut operation.keep_emptied,
                        "revisions.squash.interactive" => &mut operation.interactive,
                        _ => &mut operation.use_destination_message,
                    };
                    *option = !*option;
                }
            }
            "revisions.new_between.set_target" => {
                if let Some(Operation::NewBetween(operation)) = &mut self.operation {
                    if let Some(target) = args
                        .get("target")
                        .and_then(toml::Value::as_str)
                        .and_then(Target::parse)
                    {
                        operation.target = target;
                    }
                }
            }
            "revisions.new_between.toggle_insert_before" => {
                if let Some(Operation::NewBetween(operation)) = &mut self.operation {
                    operation.toggle();
                }
            }
            "revisions.set_parents.toggle_select" => {
                if let Some(current) = self.current() {
                    if let Some(Operation::SetParents(operation)) = &mut self.operation {
                        operation.toggle(&current);
                    }
                }
            }
            "revisions.abandon.toggle_select" | "revisions.abandon.select_descendants" => {
                if let Some(current) = self.current() {
                    if let Some(Operation::Abandon(operation)) = &mut self.operation {
                        operation.toggle(&current.change, name.ends_with("select_descendants"));
                        let query = operation.query();
                        self.read(Read::AbandonTargets(self.operation_generation), query);
                    }
                }
            }
            "revisions.absorb.toggle_select" | "revisions.absorb.select_descendants" => {
                if let Some(current) = self.current()
                    && let Some(Operation::Absorb(operation)) = &mut self.operation
                    && let Some(query) = operation.queue_selection(
                        current.change,
                        name == "revisions.absorb.select_descendants",
                    )
                {
                    self.read(Read::AbsorbTargets(self.operation_query_generation), query);
                }
            }
            "revisions.diff_range.swap" => {
                if let Some(Operation::DiffRange(operation)) = &mut self.operation {
                    operation.swap();
                }
            }
            "revisions.inline_describe.editor" => {
                if let Some(Operation::Describe(operation)) = &self.operation {
                    if operation.loaded {
                        let revision = operation.revision.change.clone();
                        self.execute(Applied {
                            request: backend::set_description(
                                &revision,
                                &operation.original,
                                &operation.input.value(),
                                false,
                            ),
                            interactive: false,
                            select: Some(revision.clone()),
                            display_diff: false,
                            keep_operation: false,
                            on_success: Some(Box::new(Applied {
                                request: Request::new("describe", ["--editor", "-r", &revision]),
                                interactive: true,
                                select: Some(revision),
                                display_diff: false,
                                keep_operation: false,
                                on_success: None,
                            })),
                        });
                    }
                }
            }
            "revisions.inline_describe.new_line" | "revisions.inline_describe.clear" => {
                if let Some(Operation::Describe(operation)) = &mut self.operation {
                    if operation.loaded {
                        if name.ends_with("clear") {
                            operation.input.clear();
                        } else {
                            operation.input.insert("\n");
                        }
                        self.revisions.description_draft =
                            Some((operation.revision.change.clone(), operation.input.value()));
                    }
                }
            }
            "revisions.inline_describe.confirmation.discard" => {
                if let Some(Operation::Describe(operation)) = &self.operation
                    && operation.discard_confirmation
                {
                    self.close_operation();
                }
            }
            "revisions.inline_describe.confirmation.cancel" => {
                if let Some(Operation::Describe(operation)) = &mut self.operation {
                    operation.discard_confirmation = false;
                }
            }
            "revisions.inline_describe.confirmation.next"
            | "revisions.inline_describe.confirmation.prev" => {
                if let Some(Operation::Describe(operation)) = &mut self.operation {
                    operation.discard_selected = name.ends_with("prev");
                }
            }
            "revisions.inline_describe.confirmation.apply" => {
                if let Some(Operation::Describe(operation)) = &mut self.operation {
                    if operation.discard_selected {
                        self.close_operation();
                    } else {
                        operation.discard_confirmation = false;
                    }
                }
            }
            "revisions.apply"
            | "revisions.force_apply"
            | "revisions.rebase.apply"
            | "revisions.rebase.force_apply"
            | "revisions.revert.apply"
            | "revisions.revert.force_apply"
            | "revisions.duplicate.apply"
            | "revisions.duplicate.force_apply"
            | "revisions.squash.apply"
            | "revisions.squash.force_apply"
            | "revisions.new_between.apply"
            | "revisions.diff_range.apply"
            | "revisions.set_parents.apply"
            | "revisions.abandon.apply"
            | "revisions.abandon.force_apply"
            | "revisions.absorb.apply"
            | "revisions.inline_describe.accept"
            | "revisions.inline_describe.force_accept" => self.apply_operation(force),
            "revisions.rebase.cancel"
            | "revisions.revert.cancel"
            | "revisions.duplicate.cancel"
            | "revisions.squash.cancel"
            | "revisions.new_between.cancel"
            | "revisions.diff_range.cancel"
            | "revisions.set_parents.cancel"
            | "revisions.abandon.cancel"
            | "revisions.absorb.cancel"
            | "revisions.inline_describe.cancel" => self.cancel_operation(),
            _ => return false,
        }
        true
    }

    pub(super) fn run_simple(
        &mut self,
        request: Request,
        interactive: bool,
        select: Option<String>,
    ) {
        self.execute(Applied {
            request,
            interactive,
            select,
            display_diff: false,
            keep_operation: false,
            on_success: None,
        });
    }

    pub(super) fn cancel_operation(&mut self) {
        if self.status_expanded && self.overlay.is_none() {
            self.status_expanded = false;
            return;
        }
        if let Some(Operation::Describe(operation)) = &mut self.operation {
            if operation.discard_confirmation {
                operation.discard_confirmation = false;
                return;
            }
            if operation.input.value() != operation.original {
                operation.discard_confirmation = true;
                operation.discard_selected = true;
                return;
            }
        }
        if matches!(self.operation, Some(Operation::BookmarkTarget(_)))
            && self.bookmark_pane.visible
        {
            self.split.focused = true;
        }
        self.close_operation();
    }

    pub(super) fn finish_ace_jump(&mut self, revision: Option<operations::Revision>) {
        if self.ace_jump.take().is_some() {
            self.close_count = self.close_count.wrapping_add(1);
            self.last_closed_applied = false;
        }
        self.dispatcher.reset();
        if let Some(revision) = revision {
            if let Some(index) = self.revisions.rows.iter().position(|row| {
                row.commit_id == revision.commit || row.change_id == revision.change
            }) {
                self.select(index);
            }
        }
    }

    fn apply_operation(&mut self, force: bool) {
        if self
            .operation
            .as_ref()
            .is_some_and(Operation::selects_revisions)
            && self.current().is_none()
        {
            return;
        }

        if let Some(Operation::Absorb(operation)) = &self.operation {
            if operation.pending_selection() {
                self.flash.error("Still loading absorb targets");
                return;
            }
            if operation.targets.is_empty() {
                self.flash
                    .error("Select an absorb target with Space or a range with s");
                return;
            }
        }

        let applied = match &self.operation {
            Some(Operation::Rewrite(operation)) => Some(operation.apply(force)),
            Some(Operation::Squash(operation)) => Some(operation.apply(force)),
            Some(Operation::NewBetween(operation)) => Some(operation.apply()),
            Some(Operation::SetParents(operation)) => operation.apply(),
            Some(Operation::Abandon(operation)) => operation.apply(force),
            Some(Operation::Absorb(operation)) => operation.apply(),
            Some(Operation::DiffRange(operation)) => Some(operation.apply()),
            Some(Operation::Describe(operation)) if operation.loaded => Some(Applied {
                request: backend::set_description(
                    &operation.revision.change,
                    &operation.original,
                    &operation.input.value(),
                    force,
                ),
                interactive: false,
                select: Some(operation.revision.change.clone()),
                display_diff: false,
                keep_operation: false,
                on_success: None,
            }),
            _ => return,
        };
        if let Some(applied) = applied {
            self.execute(applied);
        } else {
            self.close_operation();
        }
    }

    pub(super) fn set_prompt(&mut self, prompt: Option<Prompt>) {
        if let Some(previous) = self
            .prompt
            .as_ref()
            .filter(|prompt| prompt.kind == PromptKind::Revset)
        {
            self.revset_draft = Some(previous.input.value());
        }
        self.prompt_generation = self.prompt_generation.wrapping_add(1);
        self.prompt = prompt;
    }

    pub(super) fn open_command_prompt(&mut self, kind: PromptKind, value: &str) {
        let mode = self
            .config
            .get(&["suggest", "exec", "mode"])
            .and_then(toml::Value::as_str)
            .unwrap_or("off");
        let mode = match suggestions::Mode::parse(mode) {
            Ok(mode) => mode,
            Err(error) => {
                self.flash.error(error);
                return;
            }
        };
        let entries = self.histories.entries(
            if kind == PromptKind::Kk {
                "exec kk"
            } else {
                "exec sh"
            },
            true,
        );
        let mut prompt = Prompt::new(kind, value);
        prompt.suggestions = Some(suggestions::Suggestions::new(entries, mode));
        prompt.edited();
        self.set_prompt(Some(prompt));
    }

    fn command_replacements(&self) -> std::collections::BTreeMap<&'static str, String> {
        use crate::tui::selection::State;
        let mut state = State::default();
        self.sync_selection_state(&mut state);
        let mut replacements = std::collections::BTreeMap::from([("$revset", state.revset)]);
        if let Some(selected) = state.highlighted {
            for (name, value) in [
                ("$change_id", selected.change_id),
                ("$commit_id", selected.commit_id),
                ("$file", selected.file),
                ("$operation_id", selected.operation_id),
            ] {
                if let Some(value) = value {
                    replacements.insert(name, value);
                }
            }
        }
        let files: Vec<_> = state
            .checked
            .iter()
            .filter_map(|item| item.file.clone())
            .collect();
        if !files.is_empty() {
            replacements.insert("$checked_files", files.join("\t"));
        }
        let commits: Vec<_> = state
            .checked
            .iter()
            .filter(|item| item.kind == crate::tui::selection::SelectionKind::Revision)
            .filter_map(|item| item.commit_id.clone())
            .collect();
        replacements.insert(
            "$checked_commit_ids",
            if commits.is_empty() {
                "none()".into()
            } else {
                commits.join("|")
            },
        );
        replacements
    }

    fn apply_prompt(&mut self) {
        if self
            .prompt
            .as_ref()
            .is_some_and(|prompt| prompt.kind == PromptKind::Revset)
        {
            self.validate_revset();
            return;
        }
        let Some(mut prompt) = self.prompt.take() else {
            return;
        };
        if prompt.kind != PromptKind::Kk
            && let Some(selected) = prompt
                .suggestions
                .as_ref()
                .and_then(suggestions::Suggestions::selected)
        {
            prompt.input.set(selected);
        }
        let value = prompt.input.value();
        match prompt.kind {
            PromptKind::Files => {
                self.prompt = Some(prompt);
                self.file_action("file_search.apply");
            }
            PromptKind::Revset => {
                unreachable!();
            }
            PromptKind::Search => {
                self.histories.append("search", true, value.clone());
                if let Some(oplog) = &mut self.oplog {
                    oplog.search = value.to_lowercase();
                    oplog.find(0, false);
                    self.request_preview();
                } else {
                    self.search = value.to_lowercase();
                    self.find_from(0, false);
                }
            }
            PromptKind::Kk => {
                match shlex::split(&value).filter(|arguments| !arguments.is_empty()) {
                    Some(arguments) => {
                        match backend::preview(&arguments, &self.command_replacements()) {
                            Ok(request) => {
                                self.histories.append("exec kk", true, value.clone());
                                self.effects.push(Effect::PromptCommand(PromptCommand {
                                    kind: prompt.kind,
                                    line: value,
                                    request: Some(request),
                                    environment: std::collections::BTreeMap::new(),
                                    workspace: self.revisions.workspace.clone(),
                                    generation: self.prompt_generation,
                                }));
                            }
                            Err(error) => {
                                self.flash.error(error);
                                self.prompt = Some(prompt);
                            }
                        }
                    }
                    None => {
                        self.flash.error("Invalid or empty command");
                        self.prompt = Some(prompt);
                    }
                }
            }
            PromptKind::Shell => {
                self.histories.append("exec sh", true, value.clone());
                self.effects.push(Effect::PromptCommand(PromptCommand {
                    kind: prompt.kind,
                    line: value,
                    request: None,
                    environment: self
                        .command_replacements()
                        .into_iter()
                        .map(|(name, value)| (name.trim_start_matches('$').to_owned(), value))
                        .collect(),
                    workspace: self.revisions.workspace.clone(),
                    generation: self.prompt_generation,
                }));
            }
        }
    }

    fn find_next(&mut self, backwards: bool) {
        let start = if backwards {
            self.revisions.cursor
        } else {
            self.revisions.cursor + 1
        };
        self.find_from(start, backwards);
    }

    fn find_from(&mut self, start: usize, backwards: bool) {
        self.pending_search = (!self.search.is_empty()).then_some(PendingSearch {
            start,
            next: start,
            backwards,
        });
        self.continue_search();
    }

    pub(super) fn continue_search(&mut self) {
        let Some(mut search) = self.pending_search.take() else {
            return;
        };
        if self.revisions.error.is_some() || self.search.is_empty() {
            return;
        }
        if self.revisions.loading {
            self.pending_search = Some(search);
            return;
        }

        let count = self.revisions.rows.len();
        let matches = |index: &usize| {
            self.revisions.rows[*index]
                .lines
                .iter()
                .any(|line| line.to_string().to_lowercase().contains(&self.search))
        };
        let found = if search.backwards {
            (0..search.next.min(count)).rev().find(matches)
        } else {
            (search.next..count).find(matches)
        };
        if let Some(index) = found {
            self.select(index);
            return;
        }
        if self.revisions.has_more() {
            search.next = if search.backwards { 0 } else { count };
            self.pending_search = Some(search);
            self.more_history();
            return;
        }

        let found = if search.backwards {
            (search.start.min(count)..count).rev().find(matches)
        } else {
            (0..search.start.min(count)).find(matches)
        };
        if let Some(index) = found {
            self.select(index);
        }
    }
}
