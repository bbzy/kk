use ratatui::buffer::Buffer;
use ratatui::style::Color;
use ratatui::style::Modifier;

use super::*;

fn entry(name: &str, root: Option<&str>, current: bool, display: &str) -> Vec<u8> {
    entry_with_commit(name, root, current, "", &[], display)
}

fn entry_with_commit(
    name: &str,
    root: Option<&str>,
    current: bool,
    commit: &str,
    parents: &[&str],
    display: &str,
) -> Vec<u8> {
    format!(
        "{}\0{}\0{current}\0{}\0{}\0{display}\0",
        serde_json::to_string(name).unwrap(),
        serde_json::to_string(&root).unwrap(),
        serde_json::to_string(commit).unwrap(),
        serde_json::to_string(parents).unwrap(),
    )
    .into_bytes()
}

fn dialog() -> Dialog {
    let mut dialog = Dialog::new(1, None);
    let rows = [
        entry(
            "main",
            Some("/main"),
            true,
            "main (current): /main aaa 111 first\n",
        ),
        entry(
            "-other",
            Some("/tmp/other"),
            false,
            "-other: /tmp/other bbb 222 second\n",
        ),
        entry("third", None, false, "third: ccc 333 third\n"),
    ]
    .concat();
    dialog.received(Ok(rows));
    dialog
}

#[test]
fn parses_metadata_without_interpreting_the_cli_display() {
    let rows = parse(&entry(
        "quote\"\nname",
        Some("/a\tb"),
        false,
        "\x1b[32mcustom display\x1b[0m\n",
    ))
    .unwrap();
    assert_eq!(rows[0].name, "quote\"\nname");
    assert_eq!(rows[0].root.as_deref(), Some("/a\tb"));
    assert_eq!(rows[0].display.lines[0].to_string(), "custom display");
    assert_eq!(
        rows[0].display.lines[0].spans[0].style.fg,
        Some(ratatui::style::Color::Green)
    );
    assert!(parse(b"[bad]").is_err());
    assert!(parse(&[255]).is_err());
    assert!(parse(b"").unwrap().is_empty());
    assert_eq!(dialog().rows[2].root, None);
}

#[test]
fn protects_current_workspace_and_defaults_confirmation_to_cancel() {
    let mut dialog = dialog();
    for action in ["workspaces.remove", "workspaces.forget"] {
        dialog.action(action);
        assert!(dialog.confirmation.is_none());
        assert!(dialog.status.contains("current workspace"));
    }
    dialog.action("workspaces.next");
    dialog.action("workspaces.remove");
    assert!(!dialog.confirmation.as_ref().unwrap().confirm);
    assert_eq!(dialog.action("workspaces.apply"), Outcome::Changed);
    assert!(dialog.confirmation.is_none());
    assert!(!dialog.busy);
}

#[test]
fn commands_use_explicit_name_and_confirmation_keeps_the_selection() {
    let mut dialog = dialog();
    dialog.action("workspaces.next");
    for command in ["remove", "forget"] {
        dialog.action(&format!("workspaces.{command}"));
        assert_eq!(dialog.scope(), "workspaces.confirmation");
        dialog.action("workspaces.cancel");
        assert_eq!(dialog.cursor, 1);
        dialog.action(&format!("workspaces.{command}"));
        dialog.action("workspaces.prev");
        assert_eq!(
            dialog.action("workspaces.apply"),
            Outcome::ExecuteMenu {
                request: Request::new("workspace", [command, "--", "-other"]),
                id: 1,
                close: false,
            }
        );
        assert!(dialog.busy);
        assert_eq!(dialog.action("workspaces.prune"), Outcome::Changed);
        assert_eq!(dialog.action("workspaces.cancel"), Outcome::Changed);
        dialog.completed(Ok(vec![]));
    }
}

#[test]
fn prune_is_repository_wide_and_requires_confirmation() {
    let mut dialog = dialog();
    dialog.action("workspaces.prune");
    let confirmation = dialog.confirmation.as_ref().unwrap();
    assert_eq!(confirmation.request, Request::new("workspace", ["prune"]));
    assert!(!confirmation.confirm);
    assert!(
        confirmation
            .message
            .iter()
            .any(|(_, line)| line.contains("unmounted"))
    );
    dialog.action("workspaces.next");
    assert!(matches!(
        dialog.action("workspaces.apply"),
        Outcome::ExecuteMenu { .. }
    ));
}

#[test]
fn refresh_preserves_selection_and_clamps_after_removal_or_empty_results() {
    let mut dialog = dialog();
    dialog.action("workspaces.next");
    dialog.loading(2);
    assert_eq!(dialog.id, 2);
    dialog.action("workspaces.remove");
    assert!(dialog.confirmation.is_none());
    dialog.received(Ok(entry(
        "-other",
        Some("/tmp/other"),
        false,
        "-other: /tmp/other bbb 222 second\n",
    )));
    assert_eq!(dialog.cursor, 0);
    dialog.received(Ok(vec![]));
    assert_eq!(dialog.cursor, 0);
    assert!(dialog.rows.is_empty());
    dialog.action("workspaces.remove");
    assert!(dialog.confirmation.is_none());
}

#[test]
fn read_failure_retains_rows_but_disables_destructive_actions() {
    let mut dialog = dialog();
    dialog.cursor = 1;
    dialog.loading(2);
    dialog.received(Err("permission denied".into()));
    assert_eq!(dialog.rows.len(), 3);
    assert_eq!(dialog.status, "permission denied");
    dialog.action("workspaces.remove");
    assert!(dialog.confirmation.is_none());
    dialog.completed(Err("partial removal".into()));
    dialog.received(Ok(vec![]));
    assert_eq!(dialog.status, "partial removal");
}

fn render_buffer(dialog: &Dialog, width: u16, height: u16) -> Buffer {
    let area = Rect::new(0, 0, width, height);
    let mut display: Display<()> = Display::default();
    let theme = Theme::parse(include_str!("../assets/default.toml"), true).unwrap();
    dialog.render(&mut display, area, &theme);
    let mut buffer = Buffer::empty(area);
    display.render(&mut buffer).unwrap();
    buffer
}

fn screen(dialog: &Dialog, width: u16, height: u16) -> String {
    render_buffer(dialog, width, height)
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn rows_use_the_cli_line_without_extra_path_or_log_rows() {
    let dialog = dialog();
    let rendered = screen(&dialog, 120, 24);
    assert!(rendered.contains("main (current): /main aaa 111 first"));
    assert!(rendered.contains("-other: /tmp/other bbb 222 second"));
    assert!(!rendered.contains("j/k: select"));
    assert_eq!(rendered.matches("/tmp/other").count(), 1);
}

#[test]
fn selection_scrolls_into_view_in_a_small_terminal() {
    let mut dialog = dialog();
    for _ in 0..10 {
        dialog.action("workspaces.next");
    }
    let rendered = screen(&dialog, 80, 10);
    assert!(rendered.contains("> third:"));
    assert!(!rendered.contains("first"));
}

#[test]
fn remove_confirmation_shows_target_and_highlights_focused_button() {
    let mut dialog = dialog();
    dialog.action("workspaces.next");
    dialog.action("workspaces.remove");
    assert_eq!(dialog.confirmation.as_ref().unwrap().message.len(), 2);
    for (focused, unfocused) in [("[ Cancel ]", "Confirm"), ("[ Confirm ]", "Cancel")] {
        let buffer = render_buffer(&dialog, 80, 24);
        let cells = |text: &str| {
            buffer
                .content
                .chunks(80)
                .flat_map(|row| row.windows(text.len()))
                .find(|cells| {
                    cells
                        .iter()
                        .map(|cell| cell.symbol())
                        .eq(text.split("").filter(|part| !part.is_empty()))
                })
                .unwrap_or_else(|| panic!("Missing rendered text {text:?}"))
        };
        let question = cells(r#"remove workspace "-other"?"#);
        assert!(
            question
                .iter()
                .all(|cell| cell.fg == Color::Magenta && cell.modifier.contains(Modifier::BOLD))
        );
        assert_eq!(cells("/tmp/other")[0].fg, Color::Reset);
        assert!(cells(focused).iter().all(|cell| cell.bg == Color::Blue));
        assert!(cells(unfocused).iter().all(|cell| cell.bg == Color::Reset));

        let button_row = cells(if focused == "[ Cancel ]" {
            "Confirm    [ Cancel ]"
        } else {
            "[ Confirm ]    Cancel"
        });
        assert_eq!(
            button_row
                .iter()
                .filter(|cell| cell.bg == Color::Blue)
                .count(),
            focused.len()
        );
        dialog.action("workspaces.next");
    }
}

#[test]
fn confirmation_controls_remain_visible_with_long_paths_or_small_terminal() {
    let mut dialog = dialog();
    dialog.cursor = 1;
    dialog.rows[1].root = Some(format!("/{}", "long/path/".repeat(100)));
    dialog.action("workspaces.remove");
    for (width, height) in [(80, 24), (40, 14), (10, 6), (0, 0)] {
        let rendered = screen(&dialog, width, height);
        if width >= 40 {
            assert!(rendered.contains("[ Cancel ]"));
            assert!(rendered.contains("Enter: apply"));
        }
    }
}

#[test]
fn confirmation_scroll_reveals_end_of_long_path() {
    let mut dialog = dialog();
    dialog.cursor = 1;
    dialog.rows[1].root = Some(format!("/{}end-of-path", "long/path/".repeat(100)));
    dialog.action("workspaces.remove");
    assert!(!screen(&dialog, 80, 10).contains("end-of-path"));
    for _ in 0..100 {
        dialog.action("workspaces.page_down");
    }
    let rendered = screen(&dialog, 80, 10);
    assert!(rendered.contains("end-of-path"));
    assert!(rendered.contains("[ Cancel ]"));
}

#[test]
fn a_short_list_does_not_fill_the_terminal_with_an_empty_box() {
    let dialog = dialog();
    let area = Rect::new(0, 0, 120, 30);
    let mut display: Display<()> = Display::default();
    let theme = Theme::parse(include_str!("../assets/default.toml"), true).unwrap();
    dialog.render(&mut display, area, &theme);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    display.render(&mut buffer).unwrap();
    let occupied = buffer
        .content
        .chunks(120)
        .filter(|row| row.iter().any(|cell| cell.symbol() != " "))
        .count();
    assert!(
        occupied <= 8,
        "short workspace list occupied {occupied} rows"
    );
}

#[test]
fn cursor_commit_prioritizes_working_copy_then_direct_parent_and_keeps_selection() {
    let mut dialog = Dialog::new(1, Some("selected".into()));
    let unrelated = entry_with_commit("unrelated", None, false, "other", &[], "custom");
    let parent = entry_with_commit(
        "parent",
        None,
        false,
        "child",
        &["other", "selected"],
        "custom",
    );
    let exact = entry_with_commit("exact", None, false, "selected", &[], "custom");
    dialog.received(Ok([unrelated.clone(), parent.clone(), exact].concat()));
    assert_eq!(
        dialog
            .rows
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["exact", "parent", "unrelated"]
    );
    assert_eq!(dialog.cursor, 0);

    dialog.action("workspaces.next");
    let replacement = entry_with_commit("replacement", None, false, "selected", &[], "custom");
    let another = entry_with_commit("another", None, false, "selected", &[], "custom");
    dialog.loading(2);
    dialog.received(Ok([unrelated, replacement, parent, another].concat()));
    assert_eq!(dialog.cursor, 2);
    assert_eq!(dialog.rows[dialog.cursor].name, "parent");
}
