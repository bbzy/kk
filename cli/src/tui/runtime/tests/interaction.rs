use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use itertools::Itertools as _;

use super::*;
use crate::tui::app::Operation;
use crate::tui::history::Ticket;
use crate::tui::history::stream::Batch;

const LOG: &str = "@  _PREFIX:one_PREFIX:aaa first\n○  _PREFIX:two_PREFIX:bbb second\n";
const UPDATED: &str = "@  _PREFIX:one_PREFIX:new-aaa first\n○  _PREFIX:two_PREFIX:new-bbb second\n";

fn ready() -> (Session, App) {
    let (session, mut app) = session();
    let snapshot = app.drain_effects().into_iter().find_map(|effect| {
        if let Effect::Snapshot(ticket) = effect {
            Some(ticket)
        } else {
            None
        }
    });
    if let Some(ticket) = snapshot {
        app.reply(Reply::Snapshot {
            ticket,
            result: Ok("initial-operation".into()),
            cancelled: false,
        });
    }

    app.reply(Reply::Read {
        kind: Read::Config,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"[templates]\nlog = 'builtin_log_compact'\n".to_vec()),
    });
    let ticket = take_history(&mut app);
    app.reply(Reply::Read {
        kind: Read::History(ticket),
        workspace: app.revisions.workspace.clone(),
        result: Ok(LOG.as_bytes().to_vec()),
    });
    app.drain_effects();
    (session, app)
}

fn take_history(app: &mut App) -> Ticket {
    let tickets = app
        .drain_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Read {
                kind: Read::History(ticket),
                ..
            } => Some(ticket),
            _ => None,
        })
        .collect_vec();
    assert_eq!(tickets.len(), 1, "exactly one post-command refresh");
    tickets.into_iter().next().unwrap()
}

fn command_reply(app: &mut App, action: &str, result: Result<Vec<u8>, String>) -> Reply {
    app.action(action, &toml::Table::new(), true);
    let effect = app
        .drain_effects()
        .into_iter()
        .find(|effect| matches!(effect, Effect::Execute { .. }))
        .unwrap();
    let Effect::Execute {
        abandon_checked,
        applied,
        workspace,
        operation_generation,
        selection_generation,
    } = effect
    else {
        unreachable!()
    };
    Reply::Executed {
        abandon_checked,
        applied,
        workspace,
        operation_generation,
        selection_generation,
        result,
    }
}

fn complete_command(
    session: &mut Session,
    app: &mut App,
    result: Result<String, String>,
) -> Ticket {
    let reply = command_reply(
        app,
        "revisions.edit",
        result.as_ref().map(|_| Vec::new()).map_err(Clone::clone),
    );
    complete_recorded_command(session, app, reply, "kk edit", result)
}

fn complete_recorded_command(
    session: &mut Session,
    app: &mut App,
    reply: Reply,
    command: &str,
    result: Result<String, String>,
) -> Ticket {
    session.begin_write(app);
    session.mutation = Some(1);
    app.flash.running(1, command.into());
    session.complete(
        app,
        Completed {
            id: 1,
            message: Message::Command {
                message: Box::new(Message::App(reply)),
                feedback: result,
            },
        },
    );
    take_history(app)
}

fn publish(session: &mut Session, app: &mut App, ticket: Ticket, result: Result<Vec<u8>, String>) {
    session.complete(
        app,
        Completed {
            id: 2,
            message: Message::App(Reply::Read {
                kind: Read::History(ticket),
                workspace: app.revisions.workspace.clone(),
                result,
            }),
        },
    );
    app.drain_effects();
}

fn assert_can_open_details(app: &mut App, commit: &str) {
    app.event(Event::Key(KeyEvent::new(
        KeyCode::Right,
        KeyModifiers::empty(),
    )));
    let Some(Operation::Details(details)) = &app.operation else {
        panic!("right arrow must open revision details")
    };
    assert_eq!(details.revision.commit, commit);
}

#[test]
fn list_publication_unlocks_with_success_feedback_while_auxiliary_reads_continue() {
    let (mut session, mut app) = ready();
    app.revisions.cursor = 1;
    let ticket = complete_command(&mut session, &mut app, Ok("edited".into()));
    assert!(!session.finish_interaction(&mut app));
    app.flash.tick(Instant::now() + Duration::from_secs(60));
    assert_eq!(app.flash.last_text(), None);
    app.event(Event::Key(KeyEvent::new(
        KeyCode::Right,
        KeyModifiers::empty(),
    )));
    assert!(app.operation.is_none());

    session.read_jobs.extend([2, 3, 4]);
    session.snapshots.insert(5);
    publish(
        &mut session,
        &mut app,
        ticket,
        Ok(UPDATED.as_bytes().to_vec()),
    );
    assert!(session.finish_interaction(&mut app));
    assert!(!app.write_busy);
    assert_eq!(app.flash.last_text(), Some("edited"));
    assert_eq!(app.revisions.cursor, 1);
    assert_eq!(session.read_jobs.len(), 2);
    assert_can_open_details(&mut app, "new-bbb");
}

#[test]
fn streaming_publication_unlocks_before_the_history_process_exits() {
    let (mut session, mut app) = ready();
    let ticket = complete_command(&mut session, &mut app, Ok("edited".into()));
    app.revisions.start_stream(&ticket);
    session.read_jobs.insert(2);
    let rows = crate::tui::history::parse_log(UPDATED.as_bytes()).unwrap();
    for (index, row) in rows.into_iter().enumerate() {
        session.complete(
            &mut app,
            Completed {
                id: 2,
                message: Message::HistoryBatch {
                    ticket: ticket.clone(),
                    batch: Batch {
                        rows: vec![row],
                        has_more: true,
                    },
                },
            },
        );
        app.drain_effects();
        assert_eq!(session.finish_interaction(&mut app), index == 1);
    }

    assert!(session.read_jobs.contains(&2));
    assert_eq!(app.flash.last_text(), Some("edited"));
    assert_can_open_details(&mut app, "new-aaa");
}

#[test]
fn stale_history_does_not_unlock_or_publish_success() {
    let (mut session, mut app) = ready();
    let old = complete_command(&mut session, &mut app, Ok("edited".into()));
    app.refresh(false);
    let current = take_history(&mut app);
    publish(&mut session, &mut app, old, Ok(UPDATED.as_bytes().to_vec()));
    assert!(!session.finish_interaction(&mut app));
    assert_eq!(app.flash.last_text(), None);
    publish(
        &mut session,
        &mut app,
        current,
        Ok(UPDATED.as_bytes().to_vec()),
    );
    assert!(session.finish_interaction(&mut app));
}

#[test]
fn empty_lists_and_removed_selection_finish_without_auxiliary_reads() {
    for log in ["", "@  _PREFIX:one_PREFIX:new-aaa first\n"] {
        let (mut session, mut app) = ready();
        app.revisions.cursor = 1;
        let ticket = complete_command(&mut session, &mut app, Ok("edited".into()));
        publish(&mut session, &mut app, ticket, Ok(log.as_bytes().to_vec()));
        assert!(session.finish_interaction(&mut app));
        assert_eq!(app.revisions.cursor, 0);
        if !log.is_empty() {
            assert_can_open_details(&mut app, "new-aaa");
        }
    }
}

#[test]
fn refresh_failure_retains_rows_and_releases_successful_command() {
    let (mut session, mut app) = ready();
    let ticket = complete_command(&mut session, &mut app, Ok("edited".into()));
    publish(&mut session, &mut app, ticket, Err("history failed".into()));
    assert!(session.finish_interaction(&mut app));
    assert!(app.refresh_failed);
    assert_eq!(app.revisions.rows.len(), 2);
    assert_eq!(app.revisions.error.as_deref(), Some("history failed"));
    assert_eq!(app.flash.last_text(), Some("edited"));
    assert_can_open_details(&mut app, "aaa");
}

#[test]
fn rebase_feedback_and_escape_follow_the_published_history() {
    for result in [Ok("rebased".into()), Err("rebase failed".into())] {
        let (mut session, mut app) = ready();
        app.action("revisions.open_rebase", &toml::Table::new(), true);
        app.event(Event::Key(KeyCode::Down.into()));
        let reply = command_reply(
            &mut app,
            "revisions.rebase.apply",
            result.as_ref().map(|_| Vec::new()).map_err(Clone::clone),
        );
        let ticket =
            complete_recorded_command(&mut session, &mut app, reply, "kk rebase", result.clone());
        assert!(app.write_busy);
        assert!(app.flash.is_empty());
        app.event(Event::Key(KeyCode::Esc.into()));
        assert_eq!(app.operation.is_some(), result.is_err());
        assert!(!app.has_pending_effects());

        publish(
            &mut session,
            &mut app,
            ticket,
            Ok(UPDATED.as_bytes().to_vec()),
        );
        assert!(session.finish_interaction(&mut app));
        assert_eq!(
            app.flash.last_text(),
            Some(result.as_ref().unwrap_or_else(|error| error).as_str())
        );
        if result.is_ok() {
            assert_eq!(app.revisions.cursor, 0);
        } else {
            app.event(Event::Key(KeyCode::Esc.into()));
            assert!(app.operation.is_none());
            assert!(!app.flash.is_empty());
        }
        app.event(Event::Key(KeyCode::Esc.into()));
        assert!(app.flash.is_empty());
        assert!(!app.has_pending_effects());
        assert!(session.pending_mutations.is_empty());
    }
}

#[test]
fn push_failure_dialog_is_displayed_once_after_unlock_and_can_retry() {
    let (mut session, mut app) = ready();
    let request = Request::new("push", ["--bookmark", "topic"]);
    let error = "Error: Won't push commit abc since it has no description";
    let reply = Reply::Menu {
        id: 9,
        workspace: app.revisions.workspace.clone(),
        request,
        result: Err(error.into()),
    };
    let ticket = complete_recorded_command(
        &mut session,
        &mut app,
        reply,
        "kk push --bookmark topic",
        Err(error.into()),
    );
    let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    assert!(
        !buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .contains("Push failed")
    );
    assert!(app.flash.is_empty());

    publish(
        &mut session,
        &mut app,
        ticket,
        Ok(UPDATED.as_bytes().to_vec()),
    );
    let unlocked = session.finish_interaction(&mut app);
    assert!(unlocked);
    assert!(
        draw_before_input(&mut app, unlocked, true, Duration::ZERO, |app| {
            app.render(&mut buffer)
        })
        .unwrap()
    );
    assert!(
        buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .contains("Push failed")
    );
    assert!(app.flash.is_empty());

    app.event(Event::Key(KeyCode::Down.into()));
    app.event(Event::Key(KeyCode::Enter.into()));
    let effects = app.drain_effects();
    assert!(matches!(
        effects.as_slice(),
        [Effect::Execute { applied, .. }]
            if applied.request.command == "push"
                && applied.request.arguments == ["--bookmark", "topic", "--allow-empty-description"]
    ));
}

#[test]
fn foreground_command_error_waits_for_refresh_before_escape_can_dismiss_it() {
    let (mut session, mut app) = ready();
    app.action("ui.exec_jj", &toml::Table::new(), true);
    app.event(Event::Paste("fetch".into()));
    app.event(Event::Key(KeyCode::Enter.into()));
    let command = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::PromptCommand(command) => Some(command),
            _ => None,
        })
        .unwrap();
    assert_eq!(command.request.as_ref().unwrap().command, "fetch");

    session.begin_write(&mut app);
    app.reply(Reply::PromptCommand {
        command,
        result: Err("kk exited with exit status: 1".into()),
    });
    let ticket = take_history(&mut app);
    assert!(app.flash.is_empty());
    assert!(!session.finish_interaction(&mut app));
    app.event(Event::Key(KeyCode::Esc.into()));
    assert!(app.flash.is_empty());

    publish(
        &mut session,
        &mut app,
        ticket,
        Ok(UPDATED.as_bytes().to_vec()),
    );
    assert!(session.finish_interaction(&mut app));
    assert_eq!(app.flash.last_text(), Some("kk exited with exit status: 1"));
    app.event(Event::Key(KeyCode::Esc.into()));
    app.event(Event::Key(KeyCode::Esc.into()));
    assert!(app.flash.is_empty());
    assert!(!app.has_pending_effects());
}

#[test]
fn queued_mutations_keep_success_feedback_pending_until_the_final_refresh() {
    let (mut session, mut app) = ready();
    let ticket = complete_command(&mut session, &mut app, Ok("edited".into()));
    publish(
        &mut session,
        &mut app,
        ticket,
        Ok(UPDATED.as_bytes().to_vec()),
    );
    app.action("revisions.edit", &toml::Table::new(), true);
    let effect = app
        .drain_effects()
        .into_iter()
        .find(|effect| matches!(effect, Effect::Execute { .. }))
        .unwrap();
    session
        .pending_mutations
        .push_back((3, Mutation::Action(effect)));
    assert!(!session.finish_interaction(&mut app));
    session.pending_mutations.clear();
    session.mutation = Some(3);
    assert!(!session.finish_interaction(&mut app));
    session.mutation = None;
    app.refresh(false);
    let ticket = take_history(&mut app);
    assert!(!session.finish_interaction(&mut app));
    publish(
        &mut session,
        &mut app,
        ticket,
        Ok(UPDATED.as_bytes().to_vec()),
    );
    assert!(session.finish_interaction(&mut app));
    assert_eq!(app.flash.last_text(), Some("edited"));
}

#[test]
fn interactive_commands_wait_for_the_list_but_not_auxiliary_reads() {
    let (mut session, mut app) = ready();
    let reply = command_reply(&mut app, "revisions.describe", Ok(Vec::new()));
    assert!(matches!(&reply, Reply::Executed { applied, .. } if applied.interactive));
    session.begin_write(&mut app);
    app.reply(reply);
    let ticket = take_history(&mut app);
    assert!(!session.finish_interaction(&mut app));
    session.read_jobs.insert(3);
    publish(
        &mut session,
        &mut app,
        ticket,
        Ok(UPDATED.as_bytes().to_vec()),
    );
    assert!(session.finish_interaction(&mut app));
    assert_can_open_details(&mut app, "new-aaa");
}

#[test]
fn streaming_failure_releases_interaction_and_keeps_the_displayed_list() {
    let (mut session, mut app) = ready();
    let ticket = complete_command(&mut session, &mut app, Ok("edited".into()));
    app.revisions.start_stream(&ticket);
    session.complete(
        &mut app,
        Completed {
            id: 2,
            message: Message::HistoryDone {
                ticket,
                result: Err("stream failed".into()),
            },
        },
    );
    app.drain_effects();
    assert!(session.finish_interaction(&mut app));
    assert!(app.refresh_failed);
    assert_eq!(app.revisions.rows.len(), 2);
    assert_can_open_details(&mut app, "aaa");
}
