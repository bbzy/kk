use std::collections::BTreeSet;

use serde::Deserialize;

use super::*;
use crate::tui::menu;

// Activate each action's declared reference scope before dispatch. A known
// binding must reach a handler even if that handler has no eligible selection.
// Behavioral tests separately inspect requests, draft preservation and renders.
#[test]
fn every_reference_action_reaches_its_active_scope() {
    #[derive(Deserialize)]
    struct Case {
        name: String,
        args: toml::Table,
        valid: bool,
        scopes: Vec<String>,
    }
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../../assets/action-arguments.json")).unwrap();
    let mut seen = BTreeSet::new();
    let mut missing = Vec::new();
    for case in cases {
        if !case.valid || !seen.insert(case.name.clone()) {
            continue;
        }
        let mut app = loaded();
        activate(&mut app, &case.scopes[0]);
        app.drain_effects();
        if !app.action(&case.name, &case.args, true) {
            missing.push(case.name);
        }
    }
    assert_eq!(seen.len(), 361);
    assert!(
        missing.is_empty(),
        "unhandled reference actions: {missing:?}"
    );
}

fn activate(app: &mut App, scope: &str) {
    let revision = app.current().unwrap();
    let open = match scope {
        "ui" | "revisions" | "password" => return,
        "ui.preview" => {
            app.show_preview();
            return;
        }
        "annotation" | "annotation.confirmation" | "annotation.editor" => {
            let mut review = annotation::Review::new(1, revision.change);
            if scope.ends_with("confirmation") {
                review.confirmation = Some(false);
            } else if scope.ends_with("editor") {
                review.editor = Some(Input::new("draft", true));
            }
            app.annotation = Some(review);
            return;
        }
        "bookmark_pane" | "bookmark_pane.confirmation" | "bookmark_pane.filter" => {
            app.bookmark_pane.show();
            app.split.focused = true;
            if scope.ends_with("confirmation") {
                app.bookmark_pane.confirmation = Some(bookmark_pane::Confirmation {
                    message: "Confirm".into(),
                    requests: vec![],
                    selected: 0,
                });
            } else if scope.ends_with("filter") {
                app.bookmark_pane.filtering = true;
            }
            return;
        }
        "bookmarks" | "git" => {
            app.overlay = Some(Overlay::Menu(if scope == "bookmarks" {
                menu::Menu::new(1, revision, &[])
            } else {
                menu::Menu::new_git(1, revision, Vec::new())
            }));
            return;
        }
        "choose" | "input" => {
            app.overlay = Some(if scope == "input" {
                Overlay::Input(crate::tui::overlay::InputDialog {
                    id: 1,
                    title: "Title".into(),
                    prompt: "> ".into(),
                    input: crate::tui::input::Input::new("draft", false),
                })
            } else {
                Overlay::Choose(crate::tui::overlay::Choice::fixture())
            });
            return;
        }
        "command_history" => "ui.open_command_history",
        "diff" => {
            app.show_diff(b"diff output\n");
            return;
        }
        "file_search" => "ui.file_search_toggle",
        "help" => "ui.open_help",
        "oplog" | "oplog.quick_search" => "ui.open_oplog",
        "redo" => "ui.open_redo",
        "undo" => "ui.open_undo",
        "status.input" => "ui.exec_jj",
        "revset" => "ui.open_revset",
        "revisions.quick_search" | "revisions.quick_search.input" => "ui.quick_search",
        "revisions.bookmark_target" => {
            app.start_operation(Operation::BookmarkTarget(bookmarks::Target {
                revision,
                name: Some("topic".into()),
            }));
            return;
        }
        "revisions.ace_jump" => "revisions.rebase.ace_jump",
        "revisions.target_picker" => {
            app.overlay = Some(Overlay::Picker(crate::tui::picker::Picker::new(
                1,
                crate::tui::picker::Purpose::Operation {
                    generation: app.operation_generation,
                    from: false,
                },
            )));
            return;
        }
        "revisions.details.confirmation" => "revisions.open_details",
        "revisions.inline_describe.confirmation" => "revisions.open_inline_describe",
        name if name.starts_with("revisions.") => {
            let operation = name.strip_prefix("revisions.").unwrap();
            let action = format!("revisions.open_{operation}");
            assert!(
                app.action(&action, &toml::Table::new(), true),
                "scope {scope}"
            );
            if let Some(Operation::Describe(operation)) = &mut app.operation {
                operation.loaded = true;
                operation.input.set("draft");
            }
            return;
        }
        _ => panic!("reference scope needs a fixture: {scope}"),
    };
    assert!(app.action(open, &toml::Table::new(), true));
    if scope == "revisions.details.confirmation" {
        finish_details(app, "false $\nM source.rs\n");
        assert!(app.action("revisions.details.restore", &toml::Table::new(), true));
    } else if scope == "revisions.inline_describe.confirmation" {
        let Some(Operation::Describe(operation)) = &mut app.operation else {
            unreachable!()
        };
        operation.loaded = true;
        operation.input.set("draft");
        operation.discard_confirmation = true;
    }
}
