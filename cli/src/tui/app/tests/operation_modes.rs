use super::*;

fn press(app: &mut App, character: char) {
    key(app, KeyCode::Char(character), KeyModifiers::NONE);
}

fn frame(app: &mut App, width: u16) -> String {
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, 30));
    app.event(Event::Resize(width, 30));
    app.render(&mut buffer).unwrap();
    buffer.content.iter().map(|cell| cell.symbol()).collect()
}

#[test]
fn duplicate_keeps_its_source_and_blocks_revision_shortcuts() {
    let mut app = loaded();
    app.revisions.checked.insert("aaa".into(), "one".into());
    app.revisions.checked.insert("bbb".into(), "two".into());
    press(&mut app, 'y');
    let screen = frame(&mut app, 160);
    assert!(
        screen.contains("s source: descendants"),
        "status: {}",
        screen
            .chars()
            .rev()
            .take(160)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>()
    );
    assert!(!screen.contains("s split"));

    press(&mut app, 'c');
    press(&mut app, 'r');
    press(&mut app, 'j');
    press(&mut app, 's');
    let (kind, request) = app
        .drain_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Highlights(_),
                request,
                ..
            } => Some((kind, request)),
            Effect::Execute { .. } => panic!("unexpected write"),
            _ => None,
        })
        .next()
        .unwrap();
    assert_eq!(request.arguments[1], "(one|two)::");
    app.reply(Reply::Read {
        kind,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"one\ntwo\n".to_vec()),
    });
    let screen = frame(&mut app, 160);
    assert!(screen.contains("source and descendants"));
    press(&mut app, 'a');
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.drain_effects().iter().any(|effect| {
        matches!(effect, Effect::Execute { applied, .. }
            if applied.request.command == "duplicate"
                && applied.request.arguments == ["-r", "(one|two)::", "--insert-after", "two"])
    }));
}

#[test]
fn cancelling_duplicate_restores_split_and_ignores_stale_diff() {
    let mut app = loaded();
    press(&mut app, 'd');
    let kind = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::DiffLoaded { .. },
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    press(&mut app, 'y');
    app.reply(Reply::Read {
        kind,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"previous diff\n".to_vec()),
    });
    assert!(app.diff.is_none());
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.operation.is_none());
    press(&mut app, 's');
    assert!(app.drain_effects().iter().any(|effect| {
        matches!(effect, Effect::Execute { applied, .. } if applied.request.command == "split")
    }));
}

#[test]
fn detail_confirmation_cannot_consume_revset_input() {
    let mut app = loaded();
    key(&mut app, KeyCode::Right, KeyModifiers::NONE);
    finish_details(&mut app, "false $\nM a.txt\n");
    press(&mut app, 'r');
    let Some(Operation::Details(details)) = &app.operation else {
        panic!("expected Details");
    };
    assert!(details.confirmation.is_some());
    frame(&mut app, 100);
    app.event(Event::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 3,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.prompt.is_none());
    // A prompt brought up by another entry point still owns its text.
    app.open_revset(false);
    press(&mut app, 'y');
    assert!(app.prompt.as_ref().unwrap().input.value().contains('y'));
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. }))
    );
}

#[test]
fn narrow_target_picker_does_not_advertise_unavailable_more_key() {
    let mut app = loaded();
    press(&mut app, 'y');
    press(&mut app, 't');
    assert!(!frame(&mut app, 32).contains("? more"));
    press(&mut app, '?');
    assert!(
        matches!(&app.overlay, Some(Overlay::Picker(picker)) if picker.input.value().contains('?'))
    );
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.scopes()[0].name, "revisions.duplicate");
}

#[test]
fn revision_operations_keep_their_keymaps_until_cancelled() {
    for (character, modifiers, scope) in [
        ('r', KeyModifiers::NONE, "revisions.rebase"),
        ('R', KeyModifiers::SHIFT, "revisions.revert"),
        ('S', KeyModifiers::SHIFT, "revisions.squash"),
        ('a', KeyModifiers::NONE, "revisions.abandon"),
        ('A', KeyModifiers::SHIFT, "revisions.absorb"),
        ('M', KeyModifiers::SHIFT, "revisions.set_parents"),
        ('d', KeyModifiers::ALT, "revisions.diff_range"),
        ('n', KeyModifiers::ALT, "revisions.new_between"),
    ] {
        let mut app = loaded();
        key(&mut app, KeyCode::Char(character), modifiers);
        assert_eq!(app.scopes()[0].name, scope);
        press(&mut app, 'c');
        assert_eq!(app.scopes()[0].name, scope);
        assert!(
            !app.drain_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Execute { .. }))
        );
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.scopes()[0].name, "revisions");
    }
}

#[test]
fn evolog_restore_does_not_dispatch_browse_actions() {
    let mut app = loaded();
    press(&mut app, 'v');
    let kind = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Evolution(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind,
        workspace: app.revisions.workspace.clone(),
        result: Ok(LOG.as_bytes().to_vec()),
    });
    press(&mut app, 'j');
    press(&mut app, 'r');
    assert_eq!(app.scopes()[0].name, "revisions.evolog.restore");
    let screen = frame(&mut app, 160);
    assert!(!screen.contains("split here"));
    press(&mut app, 's');
    press(&mut app, 'd');
    assert!(!app.drain_effects().iter().any(|effect| matches!(
        effect,
        Effect::Execute { .. }
            | Effect::Read {
                kind: Read::DiffLoaded { .. },
                ..
            }
    )));
}

#[test]
fn duplicate_without_descendant_selection_copies_only_the_source() {
    let mut app = loaded();
    press(&mut app, 'y');
    press(&mut app, 'j');
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.drain_effects().iter().any(|effect| {
        matches!(effect, Effect::Execute { applied, .. }
            if applied.request.command == "duplicate"
                && applied.request.arguments == ["-r", "one", "--onto", "two"])
    }));
}
