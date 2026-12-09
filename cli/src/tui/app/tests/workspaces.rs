use super::*;

fn list_read(app: &mut App) -> (u64, PathBuf) {
    app.drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: Read::Workspaces(id),
                workspace,
                request,
            } => {
                assert_eq!(
                    request,
                    crate::tui::workspaces::list(&app.workspace_template)
                );
                Some((id, workspace))
            }
            _ => None,
        })
        .expect("workspace list read")
}

fn finish_list(app: &mut App, id: u64, workspace: PathBuf, rows: &[u8]) {
    app.reply(Reply::Read {
        kind: Read::Workspaces(id),
        workspace,
        result: Ok(rows.to_vec()),
    });
}

const ROWS: &[u8] = b"\"main\"\0\"/main\"\0true\0\"aaa\"\0[]\0main (current): /main aaa 111 main\n\0\"other\"\0\"/other\"\0false\0\"bbb\"\0[]\0other: /other bbb 222 other\n\0";

#[test]
fn shortcut_opens_list_cancel_returns_to_list_and_q_only_closes_dialog() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('w'), KeyModifiers::NONE);
    let (id, workspace) = list_read(&mut app);
    finish_list(&mut app, id, workspace, ROWS);
    key(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    key(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
    assert_eq!(
        app.overlay.as_ref().unwrap().scopes()[0].name,
        "workspaces.confirmation"
    );
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.overlay.as_ref().unwrap().scopes()[0].name, "workspaces");
    key(&mut app, KeyCode::Char('q'), KeyModifiers::NONE);
    assert!(app.overlay.is_none());
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Quit))
    );
}

#[test]
fn stale_reads_after_refresh_or_reopening_cannot_replace_list() {
    let mut app = loaded();
    app.open_workspaces();
    let (old, workspace) = list_read(&mut app);
    key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    let (fresh, _) = list_read(&mut app);
    finish_list(&mut app, fresh, workspace.clone(), ROWS);
    finish_list(&mut app, old, workspace.clone(), b"invalid stale response");
    key(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    key(&mut app, KeyCode::Char('f'), KeyModifiers::NONE);
    key(&mut app, KeyCode::Left, KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.drain_effects().iter().any(|effect| matches!(effect, Effect::Menu { request, .. } if *request == Request::new("workspace", ["forget", "--", "other"]))));

    app.open_workspaces();
    let (new, _) = list_read(&mut app);
    finish_list(&mut app, fresh, workspace.clone(), ROWS);
    key(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
    assert_eq!(app.overlay.as_ref().unwrap().scopes()[0].name, "workspaces");
    finish_list(&mut app, new, workspace, ROWS);
    key(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
    assert_eq!(
        app.overlay.as_ref().unwrap().scopes()[0].name,
        "workspaces.confirmation"
    );
}

#[test]
fn confirmed_commands_close_before_reply_and_refresh_history() {
    for (keycode, command) in [('d', "remove"), ('f', "forget"), ('p', "prune")] {
        let mut app = loaded();
        app.open_workspaces();
        let (id, workspace) = list_read(&mut app);
        finish_list(&mut app, id, workspace.clone(), ROWS);
        key(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        key(&mut app, KeyCode::Char(keycode), KeyModifiers::NONE);
        key(&mut app, KeyCode::Left, KeyModifiers::NONE);
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
        let request = app
            .drain_effects()
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Menu { request, .. } => Some(request),
                _ => None,
            })
            .unwrap();
        assert_eq!(request.arguments[0], command);
        let success = command == "prune";
        if !success {
            app.open_workspaces();
            list_read(&mut app);
        }
        let new_id = app.next_dialog;
        app.reply(Reply::Menu {
            id,
            workspace,
            request,
            result: if success {
                Ok(Vec::new())
            } else {
                Err("workspace command failed".into())
            },
        });
        if success {
            assert!(app.overlay.is_none());
        } else {
            assert!(
                matches!(&app.overlay, Some(Overlay::Workspaces(dialog)) if dialog.id == new_id)
            );
            assert_eq!(app.flash.last_text(), Some("workspace command failed"));
        }
        let effects = app.drain_effects();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Read {
                kind: Read::History(_),
                ..
            }
        )));
        assert!(!effects.iter().any(|effect| matches!(
            effect,
            Effect::Read {
                kind: Read::Workspaces(_),
                ..
            }
        )));
    }
}

fn enter_workspace(app: &mut App, commit: &str, parents: &[&str]) {
    app.open_workspaces();
    let (id, workspace) = list_read(app);
    let rows = format!(
        "\"other\"\0null\0false\0\"{commit}\"\0{}\0other\0",
        serde_json::to_string(parents).unwrap()
    );
    finish_list(app, id, workspace, rows.as_bytes());
    key(app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.overlay.is_none());
}

#[test]
fn enter_selects_exact_commit_then_first_visible_parent() {
    for (commit, parents) in [("bbb", vec!["aaa"]), ("ccc", vec!["bbb", "aaa"])] {
        let mut app = loaded();
        enter_workspace(&mut app, commit, &parents);
        assert_eq!(app.revisions.selected().unwrap().commit_id, "bbb");
        assert!(!app.drain_effects().iter().any(|effect| matches!(
            effect,
            Effect::Read {
                kind: Read::WorkspaceAncestors { .. },
                ..
            }
        )));
    }
}

fn ancestor_read(app: &mut App) -> (Read, PathBuf) {
    app.drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::WorkspaceAncestors { .. },
                workspace,
                ..
            } => Some((kind, workspace)),
            _ => None,
        })
        .unwrap()
}

#[test]
fn hidden_workspace_uses_distance_then_parent_order_across_merges() {
    for (graph, expected) in [
        ("ccc ddd eee\nddd fff\nfff aaa\neee bbb\n", "bbb"),
        ("ccc ddd eee\nddd bbb\neee aaa\n", "bbb"),
        ("ccc ddd eee\nddd fff\neee fff\nfff \n", "aaa"),
    ] {
        let mut app = loaded();
        enter_workspace(&mut app, "ccc", &["ddd", "eee"]);
        let (kind, workspace) = ancestor_read(&mut app);
        app.reply(Reply::Read {
            kind,
            workspace,
            result: Ok(graph.as_bytes().to_vec()),
        });
        assert_eq!(app.revisions.selected().unwrap().commit_id, expected);
        if expected == "aaa" {
            assert_eq!(
                app.flash.last_text(),
                Some("No workspace ancestor in the current revision graph")
            );
        }
    }
}

#[test]
fn stale_workspace_failure_cannot_mark_a_new_refresh_failed() {
    let mut app = loaded();
    app.open_workspaces();
    let (id, workspace) = list_read(&mut app);
    app.open_workspaces();
    list_read(&mut app);
    app.write_busy = true;
    app.refresh_failed = false;
    app.reply(Reply::Read {
        kind: Read::Workspaces(id),
        workspace,
        result: Err("stale failure".into()),
    });
    assert!(!app.refresh_failed);
}

#[test]
fn configured_workspace_list_template_is_reused() {
    let mut app = loaded();
    app.apply_config(
        toml::from_str(
            "[templates]\nworkspace_list = 'name ++ \" custom\\n\"'\nlog = 'builtin_log_compact'\n",
        )
        .unwrap(),
    );
    app.open_workspaces();
    let request = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: Read::Workspaces(_),
                request,
                ..
            } => Some(request),
            _ => None,
        })
        .unwrap();
    assert!(
        request
            .arguments
            .iter()
            .any(|argument| argument.to_string_lossy().contains(" custom"))
    );
}

#[test]
fn enter_finds_workspace_commit_on_a_later_history_page() {
    let mut app = loaded();
    let ticket = app.revisions.request_recorded_with_minimum(0);
    app.revisions.start_stream(&ticket);
    let mut rows = history::parse_log(LOG.as_bytes()).unwrap();
    let later = rows.pop().unwrap();
    assert!(app.history_batch(
        &ticket,
        history::stream::Batch {
            rows,
            has_more: true
        }
    ));
    enter_workspace(&mut app, "bbb", &[]);
    assert!(
        app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::HistoryMore(_)))
    );
    assert!(app.history_batch(
        &ticket,
        history::stream::Batch {
            rows: vec![later],
            has_more: false
        }
    ));
    assert_eq!(app.revisions.selected().unwrap().commit_id, "bbb");
}

#[test]
fn deeper_ancestry_query_respects_newer_cursor_movement() {
    for move_cursor in [false, true] {
        let mut app = loaded();
        enter_workspace(&mut app, "ccc", &["ddd"]);
        let (kind, workspace) = ancestor_read(&mut app);
        assert!(matches!(
            kind,
            Read::WorkspaceAncestors { bounded: true, .. }
        ));
        app.reply(Reply::Read {
            kind,
            workspace,
            result: Ok(b"ccc ddd\nddd eee\n".to_vec()),
        });
        let (kind, workspace) = ancestor_read(&mut app);
        assert!(matches!(
            kind,
            Read::WorkspaceAncestors { bounded: false, .. }
        ));
        if move_cursor {
            key(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        }
        app.reply(Reply::Read {
            kind,
            workspace,
            result: Ok(b"ccc ddd\nddd eee\neee aaa\n".to_vec()),
        });
        let expected = if move_cursor { "bbb" } else { "aaa" };
        assert_eq!(app.revisions.selected().unwrap().commit_id, expected);
    }
}
