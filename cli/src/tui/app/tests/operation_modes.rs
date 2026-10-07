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
fn rebase_picker_groups_matching_remotes_and_selects_the_requested_name() {
    let bookmarks = [
        r#""main"	"."	true	false	false	false	"a82c"	["a82c01"]"#,
        r#""main"	"origin"	true	true	false	false	"a82c"	["a82c01"]"#,
        r#""main"	"upstream"	true	true	false	false	"a82c"	["a82c01"]"#,
        r#""main"	"backup"	true	true	false	false	"f17d"	["f17d02"]"#,
        r#""main"	"upstream2"	true	false	false	false	"f17d"	["f17d02"]"#,
        r#""other"	"."	true	false	false	false	"a82c"	["a82c01"]"#,
        r#""other"	"origin"	true	true	false	false	"a82c"	["a82c01"]"#,
        r#""solo"	"origin"	true	false	false	false	"a82c"	["a82c01"]"#,
        r#""conflicted"	"."	true	false	true	false	""	["a82c01","f17d02"]"#,
        r#""conflicted"	"origin"	true	true	false	false	"a82c"	["a82c01"]"#,
    ]
    .join("\n");
    for (query, expected) in [
        ("", "main"),
        ("main@upstream", "main@upstream"),
        ("main@backup", "main@backup"),
    ] {
        let mut app = loaded();
        press(&mut app, 'r');
        press(&mut app, 't');
        let kind = app
            .drain_effects()
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Read {
                    kind:
                        kind @ Read::Picker {
                            source: crate::tui::picker::Source::Bookmarks,
                            ..
                        },
                    ..
                } => Some(kind),
                _ => None,
            })
            .unwrap();
        app.reply(Reply::Read {
            kind,
            workspace: app.revisions.workspace.clone(),
            result: Ok(bookmarks.as_bytes().to_vec()),
        });
        let screen = frame(&mut app, 120);
        for row in [
            "main(@origin,@upstream)   a82c",
            "main@backup   f17d",
            "solo@origin   a82c",
            "other(@origin)   a82c",
            "conflicted@origin   a82c",
        ] {
            assert!(screen.contains(row), "{row}");
        }
        assert_eq!(screen.matches("bookmark ").count(), 7);
        if !query.is_empty() {
            app.event(Event::Paste(query.into()));
            key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        }
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.drain_effects().iter().any(|effect| matches!(effect,
            Effect::Execute { applied, .. } if applied.request.command == "rebase"
                && applied.request.arguments.iter().any(|arg| arg == expected))));
    }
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

fn absorb_read(app: &mut App) -> (Read, Request) {
    app.drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ (Read::AbsorbDefaults(_) | Read::AbsorbTargets(_)),
                request,
                ..
            } => Some((kind, request)),
            Effect::Execute { .. } => panic!("unexpected write"),
            _ => None,
        })
        .unwrap()
}

fn absorb_reply(app: &mut App, kind: Read, result: Result<&str, &str>) {
    app.reply(Reply::Read {
        kind,
        workspace: app.revisions.workspace.clone(),
        result: result
            .map(|output| output.as_bytes().to_vec())
            .map_err(str::to_owned),
    });
}

#[test]
fn absorb_selects_relative_to_the_source_and_displays_its_direction() {
    let mut app = loaded();
    app.select(1);
    let source = app.current().unwrap().change;
    key(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
    let (kind, _) = absorb_read(&mut app);
    absorb_reply(&mut app, kind, Ok("ancestor-default\n"));
    assert!(frame(&mut app, 48).contains("absorb ↑"));

    app.select(0);
    let child = app.current().unwrap().change;
    assert_ne!(child, source);
    press(&mut app, ' ');
    let (kind, request) = absorb_read(&mut app);
    assert!(
        request.arguments[1]
            .to_str()
            .unwrap()
            .ends_with(&format!("& ({child})"))
    );
    absorb_reply(&mut app, kind, Ok(&format!("descendant {child}\n")));
    let screen = frame(&mut app, 48);
    assert!(screen.contains("absorb ↓"));
    assert!(screen.contains("select target"));

    press(&mut app, 's');
    let (kind, request) = absorb_read(&mut app);
    assert!(
        !request.arguments[1]
            .to_str()
            .unwrap()
            .ends_with(&format!("& ({child})"))
    );
    absorb_reply(
        &mut app,
        kind,
        Ok(&format!("descendant {child}\ndescendant middle\n")),
    );
    assert!(matches!(
        &app.operation,
        Some(Operation::Absorb(operation)) if operation.targets.len() == 2
    ));

    // Re-selecting an ancestor replaces the entire descendant selection.
    press(&mut app, ' ');
    let (kind, _) = absorb_read(&mut app);
    absorb_reply(&mut app, kind, Ok("ancestor another\n"));
    assert!(frame(&mut app, 48).contains("absorb ↑"));
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.drain_effects().into_iter().any(|effect| {
        matches!(effect, Effect::Execute { applied, .. }
            if applied.request.command == "absorb"
                && applied.request.arguments == ["--from", &source, "--color", "never", "--into", "another"])
    }));
}

#[test]
fn absorb_queues_input_and_drops_replies_after_exit() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
    let (defaults, _) = absorb_read(&mut app);
    press(&mut app, ' ');
    press(&mut app, ' ');
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. }))
    );
    assert_eq!(app.scopes()[0].name, "revisions.absorb");

    absorb_reply(&mut app, defaults, Ok(""));
    let (first, _) = absorb_read(&mut app);
    absorb_reply(&mut app, first, Err("Cannot load targets"));
    let (second, _) = absorb_read(&mut app);
    absorb_reply(&mut app, second, Ok(""));
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. }))
    );
    assert_eq!(app.scopes()[0].name, "revisions.absorb");

    press(&mut app, ' ');
    let (stale, _) = absorb_read(&mut app);
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    key(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
    let (new_defaults, _) = absorb_read(&mut app);
    absorb_reply(&mut app, stale, Ok("descendant stale\n"));
    absorb_reply(&mut app, new_defaults, Ok("new-default\n"));
    assert!(matches!(
        &app.operation,
        Some(Operation::Absorb(operation)) if operation.targets.contains("new-default")
            && !operation.targets.contains("stale")
    ));

    press(&mut app, ' ');
    let (invalidated, _) = absorb_read(&mut app);
    app.cancel_pending_absorb_targets();
    absorb_reply(&mut app, invalidated, Ok("descendant invalidated\n"));
    assert!(matches!(
        &app.operation,
        Some(Operation::Absorb(operation)) if operation.targets.contains("new-default")
            && !operation.pending_selection()
    ));
}

#[test]
fn absorb_write_failure_keeps_targets_available_for_retry() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('A'), KeyModifiers::SHIFT);
    let (defaults, _) = absorb_read(&mut app);
    absorb_reply(&mut app, defaults, Ok(""));
    press(&mut app, 's');
    let (targets, _) = absorb_read(&mut app);
    absorb_reply(
        &mut app,
        targets,
        Ok("descendant first\ndescendant second\n"),
    );
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);

    let reply = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Execute {
                applied,
                abandon_checked,
                workspace,
                operation_generation,
                selection_generation,
            } => {
                assert_eq!(
                    applied.request.arguments[4..],
                    ["--into", "first", "--into", "second"]
                );
                Some(Reply::Executed {
                    applied,
                    abandon_checked,
                    workspace,
                    operation_generation,
                    selection_generation,
                    result: Err(
                        "Forward absorb destinations must lie on one linear path".to_owned()
                    ),
                })
            }
            _ => None,
        })
        .unwrap();
    app.reply(reply);
    assert!(matches!(
        &app.operation,
        Some(Operation::Absorb(operation)) if operation.targets.len() == 2
            && operation.label() == "absorb ↓"
    ));
}
