use super::*;

fn settled() -> App {
    let mut app = loaded();
    app.reply(Reply::Snapshot {
        ticket: Ticket {
            workspace: app.revisions.workspace.clone(),
            generation: 1,
        },
        result: Ok("baseline".into()),
        cancelled: false,
    });
    finish_history(&mut app);
    app.drain_effects();
    app
}

fn open(app: &mut App) -> Ticket {
    key(app, KeyCode::Right, KeyModifiers::empty());
    let effects = app.drain_effects();
    assert!(!effects.iter().any(|effect| matches!(
        effect,
        Effect::Read {
            kind: Read::Details { .. },
            ..
        }
    )));
    effects
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Snapshot(ticket) => Some(ticket),
            _ => None,
        })
        .unwrap()
}

fn snapshot(app: &mut App, ticket: Ticket, result: Result<&str, &str>) {
    app.reply(Reply::Snapshot {
        ticket,
        result: result.map(String::from).map_err(String::from),
        cancelled: false,
    });
}

#[test]
fn unchanged_snapshot_reads_files_once_and_only_publishes_completed_results() {
    for summary in ["$\n", "false $\nM example.rs\n"] {
        let mut app = settled();
        let ticket = open(&mut app);
        assert!(app.opening_details());
        key(&mut app, KeyCode::Char('q'), KeyModifiers::empty());
        assert!(app.drain_effects().is_empty());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 110, 24));
        app.render(&mut buffer).unwrap();
        let frame: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(!frame.contains("No changes"));
        assert!(!frame.contains("Loading files"));
        snapshot(&mut app, ticket, Ok("baseline"));
        let effects = app.effects.clone();
        assert_eq!(
            effects
                .iter()
                .filter(|effect| matches!(
                    effect,
                    Effect::Read {
                        kind: Read::Details { .. },
                        ..
                    }
                ))
                .count(),
            1
        );
        assert!(!effects.iter().any(|effect| matches!(
            effect,
            Effect::Read {
                kind: Read::History(_),
                ..
            }
        )));
        finish_details(&mut app, summary);
        assert!(!app.opening_details());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 110, 24));
        app.render(&mut buffer).unwrap();
        let frame: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(frame.contains(if summary == "$\n" {
            "No changes"
        } else {
            "example.rs"
        }));
    }
}

#[test]
fn changed_snapshot_refreshes_history_before_reading_updated_commit_once() {
    let mut app = settled();
    let ticket = open(&mut app);
    snapshot(&mut app, ticket, Ok("new-operation"));
    assert!(app.effects.iter().all(|effect| !matches!(
        effect,
        Effect::Read {
            kind: Read::Details { .. },
            ..
        }
    )));
    let effects = app.drain_effects();
    assert_eq!(
        effects
            .iter()
            .filter(|effect| matches!(
                effect,
                Effect::Read {
                    kind: Read::History(_),
                    ..
                }
            ))
            .count(),
        1
    );
    let ticket = effects
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: Read::History(ticket),
                ..
            } => Some(ticket),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind: Read::History(ticket),
        workspace: app.revisions.workspace.clone(),
        result: Ok(LOG.replace("aaa", "updated").as_bytes().to_vec()),
    });
    assert!(app.effects.iter().any(|effect| matches!(effect,
        Effect::Read { kind: Read::Details { .. }, request, .. } if request.arguments.iter().any(|arg| arg == "updated"))));
    finish_details(&mut app, "false $\nM new-from-disk.rs\n");
    app.drain_effects();
    app.history_updated();
    assert!(!app.effects.iter().any(|effect| matches!(
        effect,
        Effect::Read {
            kind: Read::Details { .. },
            ..
        }
    )));
}

#[test]
fn opening_reuses_running_snapshot_and_ignores_stale_snapshot_failure() {
    let mut app = settled();
    app.snapshot();
    let ticket = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Snapshot(ticket) => Some(ticket),
            _ => None,
        })
        .unwrap();
    key(&mut app, KeyCode::Right, KeyModifiers::empty());
    assert!(app.drain_effects().is_empty());
    let mut stale = ticket.clone();
    stale.generation -= 1;
    snapshot(&mut app, stale, Err("stale"));
    assert!(app.opening_details());
    snapshot(&mut app, ticket, Ok("baseline"));
    finish_details(&mut app, "$\n");
    assert!(!app.opening_details());
}

#[test]
fn opening_failures_close_the_operation_and_release_interaction() {
    for stage in ["snapshot", "history", "files", "parse"] {
        let mut app = settled();
        let ticket = open(&mut app);
        if stage == "snapshot" {
            snapshot(&mut app, ticket, Err("snapshot failed"));
        } else {
            snapshot(
                &mut app,
                ticket,
                Ok(if stage == "history" {
                    "changed"
                } else {
                    "baseline"
                }),
            );
            let kind = app
                .drain_effects()
                .into_iter()
                .find_map(|effect| match effect {
                    Effect::Read {
                        kind: kind @ (Read::History(_) | Read::Details { .. }),
                        ..
                    } => Some(kind),
                    _ => None,
                })
                .unwrap();
            app.reply(Reply::Read {
                kind,
                workspace: app.revisions.workspace.clone(),
                result: if stage == "parse" {
                    Ok(b"invalid summary".to_vec())
                } else {
                    Err("read failed".into())
                },
            });
        }
        assert!(app.operation.is_none(), "{stage}");
        assert!(!app.opening_details());
        key(&mut app, KeyCode::Char('q'), KeyModifiers::empty());
        assert!(
            app.drain_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Quit))
        );
    }
}

#[test]
fn queued_snapshots_finish_before_a_single_history_refresh() {
    let mut app = settled();
    let ticket = open(&mut app);
    app.snapshot();
    snapshot(&mut app, ticket, Ok("changed"));
    let effects = app.drain_effects();
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, Effect::Read { .. }))
    );
    let next = effects
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Snapshot(ticket) => Some(ticket),
            _ => None,
        })
        .unwrap();
    snapshot(&mut app, next, Ok("changed"));
    assert_eq!(
        app.effects
            .iter()
            .filter(|effect| matches!(
                effect,
                Effect::Read {
                    kind: Read::History(_),
                    ..
                }
            ))
            .count(),
        1
    );
    finish_history(&mut app);
    finish_details(&mut app, "$\n");
    assert!(!app.opening_details());
}

#[test]
fn streamed_history_waits_for_the_target_and_does_not_reload_files_after_publication() {
    let mut app = settled();
    let ticket = open(&mut app);
    snapshot(&mut app, ticket, Ok("changed"));
    let ticket = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: Read::History(ticket),
                ..
            } => Some(ticket),
            _ => None,
        })
        .unwrap();
    app.revisions.start_stream(&ticket);
    let rows = history::parse_log(LOG.as_bytes()).unwrap();
    // Meet the initial minimum without including the selected change.
    assert!(app.history_batch(
        &ticket,
        history::stream::Batch {
            rows: vec![rows[1].clone(), rows[1].clone()],
            has_more: true,
        }
    ));
    assert!(app.opening_details());
    assert!(!app.effects.iter().any(|effect| matches!(
        effect,
        Effect::Read {
            kind: Read::Details { .. },
            ..
        }
    )));
    assert!(app.history_batch(
        &ticket,
        history::stream::Batch {
            rows: vec![rows[0].clone()],
            has_more: true
        }
    ));
    assert_eq!(app.current().unwrap().change, "one");
    finish_details(&mut app, "false $\nM disk-change.rs\n");
    assert!(!app.opening_details());
    app.drain_effects();
    app.history_batch(
        &ticket,
        history::stream::Batch {
            rows: Vec::new(),
            has_more: false,
        },
    );
    assert!(!app.effects.iter().any(|effect| matches!(
        effect,
        Effect::Read {
            kind: Read::Details { .. },
            ..
        }
    )));
}
