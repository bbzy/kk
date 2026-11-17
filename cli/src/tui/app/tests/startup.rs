use super::*;

fn operation(app: &mut App, result: Result<&str, &str>) {
    app.reply(Reply::Read {
        kind: Read::StartupOperation,
        workspace: app.revisions.workspace.clone(),
        result: result
            .map(|id| id.as_bytes().to_vec())
            .map_err(String::from),
    });
}

fn configuration(app: &mut App) {
    app.reply(Reply::Read {
        kind: Read::Config,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"[templates]\nlog = 'builtin_log_compact'\n".to_vec()),
    });
}

fn histories(app: &App) -> Vec<&Request> {
    app.effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Read {
                kind: Read::History(_),
                request,
                ..
            } => Some(request),
            _ => None,
        })
        .collect()
}

fn snapshot_ticket(app: &App) -> Ticket {
    app.effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Snapshot(ticket) => Some(ticket.clone()),
            _ => None,
        })
        .unwrap()
}

fn complete_snapshot(app: &mut App, ticket: Ticket, result: Result<&str, &str>) {
    app.reply(Reply::Snapshot {
        ticket,
        result: result.map(String::from).map_err(String::from),
        cancelled: false,
    });
}

#[test]
fn unchanged_startup_only_reads_history_once_in_either_completion_order() {
    for config_first in [false, true] {
        let mut app = app();
        if config_first {
            configuration(&mut app);
            assert!(histories(&app).is_empty());
        }
        operation(&mut app, Ok("baseline"));
        let ticket = snapshot_ticket(&app);
        if !config_first {
            configuration(&mut app);
        }
        assert_eq!(histories(&app).len(), 1);
        assert_eq!(
            histories(&app)[0].global_args,
            ["--at-operation", "baseline"]
        );
        complete_snapshot(&mut app, ticket, Ok("baseline"));
        assert_eq!(histories(&app).len(), 1);
    }
}

#[test]
fn snapshot_before_configuration_selects_latest_operation_without_obsolete_log() {
    for changed in [false, true] {
        let mut app = app();
        operation(&mut app, Ok("baseline"));
        let ticket = snapshot_ticket(&app);
        let latest = if changed { "latest" } else { "baseline" };
        complete_snapshot(&mut app, ticket, Ok(latest));
        assert!(histories(&app).is_empty());
        configuration(&mut app);
        assert_eq!(histories(&app).len(), 1);
        assert_eq!(histories(&app)[0].global_args, ["--at-operation", latest]);
    }
}

#[test]
fn changed_snapshot_replaces_old_history_and_rejects_late_batches() {
    let mut app = app();
    configuration(&mut app);
    operation(&mut app, Ok("baseline"));
    let snapshot = snapshot_ticket(&app);
    let old = app
        .effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: Read::History(ticket),
                ..
            } => Some(ticket.clone()),
            _ => None,
        })
        .unwrap();
    complete_snapshot(&mut app, snapshot, Ok("latest"));
    assert_eq!(histories(&app).len(), 2);
    app.reply(Reply::Read {
        kind: Read::History(old),
        workspace: app.revisions.workspace.clone(),
        result: Ok(LOG.as_bytes().to_vec()),
    });
    assert!(app.revisions.rows.is_empty());
    assert!(app.revisions.loading);
}

#[test]
fn baseline_failure_can_be_retried_and_quit_remains_available() {
    for result in [Err("read failed"), Ok(""), Ok(" \n")] {
        let mut app = app();
        configuration(&mut app);
        operation(&mut app, result);
        assert!(matches!(app.startup, Startup::Failed));
        assert!(histories(&app).is_empty());
        assert!(
            !app.effects
                .iter()
                .any(|effect| matches!(effect, Effect::Snapshot(_)))
        );
        app.drain_effects();
        app.refresh(true);
        assert_eq!(
            app.effects
                .iter()
                .filter(|effect| matches!(
                    effect,
                    Effect::Read {
                        kind: Read::StartupOperation,
                        ..
                    }
                ))
                .count(),
            1
        );
        operation(&mut app, Ok("baseline"));
        assert_eq!(histories(&app).len(), 1);
        key(&mut app, KeyCode::Char('q'), KeyModifiers::empty());
        assert!(
            app.effects
                .iter()
                .any(|effect| matches!(effect, Effect::Quit))
        );
    }
}

#[test]
fn snapshot_failure_keeps_initial_history_and_late_baseline_is_ignored() {
    let mut app = app();
    configuration(&mut app);
    operation(&mut app, Ok("baseline"));
    let ticket = snapshot_ticket(&app);
    finish_history(&mut app);
    complete_snapshot(&mut app, ticket, Err("snapshot failed"));
    operation(&mut app, Ok("obsolete"));
    assert_eq!(app.current().unwrap().change, "one");
    assert!(histories(&app).is_empty());
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    assert_eq!(app.current().unwrap().change, "two");
}
