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
fn command_failure_keeps_dialog_and_refreshes_list_and_history() {
    let mut app = loaded();
    app.open_workspaces();
    let (id, workspace) = list_read(&mut app);
    finish_list(&mut app, id, workspace.clone(), ROWS);
    app.write_busy = true;
    key(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
    key(&mut app, KeyCode::Char('q'), KeyModifiers::NONE);
    assert!(app.overlay.is_some());
    assert!(app.drain_effects().is_empty());
    app.write_busy = false;
    app.reply(Reply::Menu {
        id,
        workspace,
        request: Request::new("workspace", ["remove", "--", "other"]),
        result: Err("Cannot remove workspace".into()),
    });
    assert!(matches!(app.overlay, Some(Overlay::Workspaces(_))));
    let effects = app.drain_effects();
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Read {
            kind: Read::Workspaces(_),
            ..
        }
    )));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Read {
            kind: Read::History(_),
            ..
        }
    )));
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
    app.reply(Reply::Read {
        kind: Read::Config,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"[templates]\nworkspace_list = 'name ++ \" custom\\n\"'\nlog = 'builtin_log_compact'\n".to_vec()),
    });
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
