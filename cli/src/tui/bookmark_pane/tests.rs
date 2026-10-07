use super::*;

fn row(name: &str, remote: &str, present: bool, tracked: bool, commit: &str) -> String {
    format!(
        "{}\t{}\t{present}\t{tracked}\tfalse\tfalse\t{}\n",
        serde_json::to_string(name).unwrap(),
        serde_json::to_string(remote).unwrap(),
        serde_json::to_string(commit).unwrap()
    )
}

fn fixture() -> String {
    [
        row("topic*", ".", true, false, "b"),
        row("topic*", "origin", true, true, "b"),
        row("topic*", "backup", true, true, "a"),
        row("alpha", ".", true, false, "c"),
        row("deleted", ".", false, false, ""),
        row("remote-only", "origin", true, false, "a"),
    ]
    .concat()
}

#[test]
fn proximity_sort_and_refresh_preserve_target_filter_expansion_and_checked_rows() {
    let mut pane = Pane::new();
    pane.show();
    pane.sync_context("b", vec!["a".into(), "b".into(), "c".into()]);
    pane.load(&fixture());
    assert_eq!(pane.selected().unwrap().name, "topic*");
    pane.toggle_expand();
    pane.select_target("topic*@origin");
    pane.toggle(pane.cursor);
    pane.sync_context("c", vec!["a".into(), "b".into(), "c".into()]);
    assert_eq!(pane.bookmarks[0].name, "alpha");
    assert_eq!(pane.selected().unwrap().target(), "topic*@origin");
    pane.input.set("backup");
    pane.filter_changed();
    assert_eq!(pane.rows.len(), 2);
    assert_eq!(pane.row_node(&pane.rows[1]).target(), "topic*@backup");
    pane.load(&fixture());
    assert_eq!(pane.input.value(), "backup");
    assert!(pane.checked.contains("topic*@origin"));
    pane.batch_confirmation("untrack", pane.batch_selection(), "");
    let commands = &pane.confirmation.as_ref().unwrap().requests;
    assert_eq!(commands.len(), 1);
    assert_eq!(
        commands[0].arguments,
        [
            "untrack",
            "exact:\"topic*\"",
            "--remote",
            "exact:\"origin\""
        ]
    );
    pane.cancel();
    pane.load(&row("alpha", ".", true, false, "c"));
    assert!(pane.checked.is_empty());
}

#[test]
fn batch_untrack_deduplicates_local_and_remote_selection_and_delete_skips_remote_rows() {
    let mut pane = Pane::new();
    pane.load(&fixture());
    pane.select_target("topic*");
    pane.toggle_expand();
    pane.toggle(pane.cursor);
    pane.select_target("topic*@origin");
    pane.toggle(pane.cursor);
    pane.select_target("remote-only@origin");
    pane.toggle(pane.cursor);
    pane.batch_confirmation("untrack", pane.batch_selection(), "");
    let commands = pane.confirm_selection(0);
    assert_eq!(commands.len(), 2);
    assert!(
        commands
            .iter()
            .all(|command| command.arguments[1] == "exact:\"topic*\"")
    );
    pane.batch_confirmation("delete", pane.batch_selection(), "");
    let commands = pane.confirm_selection(0);
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].arguments, ["delete", "exact:\"topic*\""]);
    pane.checked.clear();
    pane.batch_confirmation("track", pane.batch_selection(), "backup");
    assert_eq!(
        pane.confirm_selection(0)[0].arguments,
        [
            "track",
            "exact:\"remote-only\"",
            "--remote",
            "exact:\"origin\""
        ]
    );
}

#[test]
fn remote_filter_and_escape_unwind_filter_selection_then_pane() {
    let mut pane = Pane::new();
    pane.show();
    pane.load(&fixture());
    pane.cycle_remote(1);
    assert_eq!(pane.rows.len(), 3);
    assert!(pane.rows.iter().all(|row| row.remote.is_none()));
    pane.cycle_remote(1);
    assert!(
        pane.rows
            .iter()
            .all(|row| pane.row_node(row).remote.as_deref() == Some("origin"))
    );
    pane.toggle(pane.cursor);
    pane.input.set("topic");
    pane.filtering = true;
    pane.filter_changed();
    pane.cancel();
    assert!(pane.visible && !pane.filtering && pane.input.value().is_empty());
    pane.cancel();
    assert!(pane.visible && pane.checked.is_empty());
    pane.cancel();
    assert!(!pane.visible);
}

#[test]
fn remote_push_and_fetch_are_scoped_and_cancel_does_not_execute() {
    let mut pane = Pane::new();
    pane.load(&fixture());
    pane.select_target("topic*");
    pane.toggle_expand();
    pane.select_target("topic*@backup");
    pane.command_confirmation("push");
    assert_eq!(
        pane.confirm_selection(0)[0].arguments,
        ["--bookmark", "exact:\"topic*\"", "--remote", "backup"]
    );
    pane.command_confirmation("fetch");
    assert_eq!(
        pane.confirmation.as_ref().unwrap().requests[0].arguments,
        ["--branch", "exact:\"topic*\"", "--remote", "backup"]
    );
    assert!(pane.confirm_selection(1).is_empty());
}

#[test]
fn bookmark_colors_survive_selection_in_light_and_dark_themes() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Color;

    use crate::tui::render::Display;
    use crate::tui::theme::Theme;

    for dark in [false, true] {
        for focused in [false, true] {
            let theme = Theme::parse(include_str!("../assets/default.toml"), dark).unwrap();
            let mut pane = Pane::new();
            pane.load(&fixture());
            pane.select_target("topic*");
            let area = Rect::new(0, 0, 100, 15);
            let mut display = Display::default();
            pane.render(&mut display, area, &theme, focused, |hit| hit);
            let mut buffer = Buffer::empty(area);
            display.render(&mut buffer).unwrap();
            let y = (0..area.height)
                .find(|y| {
                    (0..area.width)
                        .map(|x| buffer[(x, *y)].symbol())
                        .collect::<String>()
                        .contains("topic*")
                })
                .unwrap();
            let line: String = (0..area.width).map(|x| buffer[(x, y)].symbol()).collect();
            for (label, color) in [
                ("local", Color::Green),
                ("topic*", Color::Cyan),
                ("origin", Color::Magenta),
            ] {
                let x = unicode_width::UnicodeWidthStr::width(&line[..line.find(label).unwrap()])
                    as u16;
                assert_eq!(buffer[(x, y)].fg, color);
                if focused {
                    assert_eq!(
                        buffer[(x, y)].bg,
                        if dark { Color::DarkGray } else { Color::Gray }
                    );
                }
            }
        }
    }
}

#[test]
fn prioritizes_remote_matches_and_uses_the_active_remote_target() {
    let mut pane = Pane::new();
    pane.show();
    pane.sync_context("a", vec!["a".into(), "b".into(), "c".into()]);
    pane.load(&fixture());

    assert_eq!(pane.selected().unwrap().target(), "topic*");
    assert_eq!(pane.row_node(&pane.rows[1]).target(), "remote-only@origin");
    let origin = pane
        .remotes
        .iter()
        .position(|name| name == "origin")
        .unwrap();
    pane.set_remote(origin);
    assert_eq!(pane.selected().unwrap().target(), "remote-only@origin");
    assert_eq!(pane.row_node(&pane.rows[1]).target(), "topic*@origin");
}
