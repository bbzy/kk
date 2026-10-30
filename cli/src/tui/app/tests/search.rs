use super::*;

fn rows(labels: &[&str]) -> Vec<history::Revision> {
    labels
        .iter()
        .map(|label| {
            let mut row = history::parse_log(LOG.as_bytes()).unwrap().remove(0);
            row.commit_id = (*label).into();
            row.change_id = (*label).into();
            row.lines = vec![ratatui::text::Line::from((*label).to_owned())];
            row
        })
        .collect()
}

fn streaming(labels: &[&str]) -> (App, Ticket) {
    let mut app = loaded();
    let ticket = app.revisions.request_recorded_with_minimum(0);
    app.revisions.start_stream(&ticket);
    batch(&mut app, &ticket, labels, true);
    app.drain_effects();
    (app, ticket)
}

fn batch(app: &mut App, ticket: &Ticket, labels: &[&str], has_more: bool) {
    assert!(app.history_batch(
        ticket,
        history::stream::Batch {
            rows: rows(labels),
            has_more,
        },
    ));
}

fn requested_more(app: &mut App) -> bool {
    app.drain_effects()
        .iter()
        .any(|effect| matches!(effect, Effect::HistoryMore(_)))
}

fn search(app: &mut App, query: &str) {
    key(app, KeyCode::Char('/'), KeyModifiers::empty());
    app.event(Event::Paste(query.into()));
    key(app, KeyCode::Enter, KeyModifiers::empty());
}

#[test]
fn search_loads_until_a_match_then_stops() {
    let (mut app, ticket) = streaming(&["first", "second"]);
    search(&mut app, "NEEDLE");
    assert!(requested_more(&mut app));
    batch(&mut app, &ticket, &["third"], true);
    assert!(requested_more(&mut app));
    batch(&mut app, &ticket, &["needle", "later"], true);
    assert_eq!(app.revisions.cursor, 3);
    assert!(app.pending_search.is_none());
    assert!(!requested_more(&mut app));
}

#[test]
fn next_search_checks_unloaded_history_before_wrapping() {
    let (mut app, ticket) = streaming(&["needle first", "second"]);
    search(&mut app, "needle");
    assert!(!requested_more(&mut app));
    key(&mut app, KeyCode::Char('\''), KeyModifiers::empty());
    assert!(requested_more(&mut app));
    batch(&mut app, &ticket, &["needle last"], false);
    assert_eq!(app.revisions.cursor, 2);
    key(&mut app, KeyCode::Char('\''), KeyModifiers::empty());
    assert_eq!(app.revisions.cursor, 0);
}

#[test]
fn previous_search_wraps_to_the_last_match_after_loading_all_batches() {
    let (mut app, ticket) = streaming(&["needle first", "second"]);
    search(&mut app, "needle");
    app.action("revisions.quick_search.prev", &toml::Table::new(), true);
    assert!(requested_more(&mut app));
    batch(&mut app, &ticket, &["needle middle"], true);
    assert_eq!(app.revisions.cursor, 0);
    assert!(requested_more(&mut app));
    batch(&mut app, &ticket, &["needle last"], false);
    assert_eq!(app.revisions.cursor, 3);
    app.action("revisions.quick_search.prev", &toml::Table::new(), true);
    assert_eq!(app.revisions.cursor, 2);
}

#[test]
fn missing_search_exhausts_history_without_moving_selection() {
    let (mut app, ticket) = streaming(&["first", "second"]);
    app.select(1);
    search(&mut app, "missing");
    assert!(requested_more(&mut app));
    batch(&mut app, &ticket, &[], false);
    assert_eq!(app.revisions.cursor, 1);
    assert!(app.pending_search.is_none());
    assert!(!requested_more(&mut app));
}

#[test]
fn cancelled_search_does_not_resume_when_a_batch_arrives() {
    for cancel in [
        "revisions.quick_search.clear",
        "revisions.move_down",
        "ui.quick_search",
    ] {
        let (mut app, ticket) = streaming(&["first", "second"]);
        search(&mut app, "needle");
        assert!(requested_more(&mut app));
        app.action(cancel, &toml::Table::new(), true);
        let selected = app.revisions.cursor;
        batch(&mut app, &ticket, &["needle"], true);
        assert_eq!(app.revisions.cursor, selected, "{cancel}");
        assert!(app.pending_search.is_none(), "{cancel}");
        assert!(!requested_more(&mut app), "{cancel}");
    }
}

#[test]
fn refresh_and_failure_cancel_pending_search() {
    let (mut app, ticket) = streaming(&["first"]);
    search(&mut app, "needle");
    app.history_failed(&ticket, "failed".into());
    assert!(app.pending_search.is_none());

    let (mut app, ticket) = streaming(&["first"]);
    search(&mut app, "needle");
    app.refresh(false);
    assert!(app.pending_search.is_none());
    assert!(!app.history_batch(
        &ticket,
        history::stream::Batch {
            rows: rows(&["needle"]),
            has_more: false
        },
    ));
    assert_eq!(app.revisions.cursor, 0);
}

#[test]
fn search_during_initial_loading_waits_for_history() {
    let mut app = loaded();
    let ticket = app.revisions.request_recorded_with_minimum(0);
    search(&mut app, "needle");
    assert!(app.pending_search.is_some());
    app.revisions.start_stream(&ticket);
    batch(&mut app, &ticket, &["first"], true);
    assert!(requested_more(&mut app));
    batch(&mut app, &ticket, &["needle"], false);
    assert_eq!(app.revisions.cursor, 1);
}
