use super::*;

fn footer(app: &mut App) -> String {
    let mut buffer = Buffer::empty(app.size);
    app.render(&mut buffer).unwrap();
    (0..app.size.width)
        .map(|x| buffer[(x, app.size.bottom() - 1)].symbol())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[test]
fn activity_moves_from_execution_through_refresh_and_sync_to_idle() {
    let mut app = loaded();
    app.drain_effects();
    let ticket = Ticket {
        workspace: app.revisions.workspace.clone(),
        generation: 1,
    };
    app.write_busy = true;
    app.executing = true;
    assert_eq!(footer(&mut app), "Executing…");
    app.executing = false;
    assert_eq!(footer(&mut app), "Refreshing…");
    app.write_busy = false;
    assert_eq!(footer(&mut app), "Syncing working copy…");
    app.reply(Reply::Snapshot {
        ticket,
        result: Ok("initial-operation".into()),
        cancelled: false,
    });
    assert!(footer(&mut app).starts_with(" revisions "));

    app.refresh(false);
    assert_eq!(footer(&mut app), "Refreshing…");
    finish_history(&mut app);
    assert!(footer(&mut app).starts_with(" revisions "));

    app.refresh_failed = true;
    assert_eq!(
        footer(&mut app),
        "Refresh failed: displayed data may be stale"
    );
}

#[test]
fn opening_details_shows_refreshing_until_files_are_ready() {
    let mut app = loaded();
    app.drain_effects();
    assert!(app.action("revisions.open_details", &toml::Table::new(), true));
    assert!(app.opening_details());
    assert_eq!(footer(&mut app), "Refreshing…");
    app.reply(Reply::Snapshot {
        ticket: Ticket {
            workspace: app.revisions.workspace.clone(),
            generation: 1,
        },
        result: Ok("initial-operation".into()),
        cancelled: false,
    });
    assert_eq!(footer(&mut app), "Refreshing…");
    finish_details(&mut app, "$\n");
    assert!(!app.opening_details());
    assert!(!footer(&mut app).contains("Refreshing…"));
}
