use super::*;

fn dialog() -> Dialog {
    let mut dialog = Dialog::new(1);
    dialog.received(Ok(br#"["main","/main",true,"aaa","111","first"]
["-other","/tmp/other",false,"bbb","222","second"]
["third",null,false,"ccc","333","third"]
"#
    .to_vec()));
    dialog
}

#[test]
fn parses_json_fields_and_rejects_partial_or_invalid_results() {
    let rows = parse(br#"["quote\"\nname","/a\tb",false,"id","hash","hello\nworld"]"#).unwrap();
    assert_eq!(rows[0].name, "quote\"\nname");
    assert_eq!(rows[0].root.as_deref(), Some("/a\tb"));
    assert_eq!(rows[0].description, "hello\nworld");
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
            .any(|line| line.contains("unmounted"))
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
    dialog.received(Ok(
        br#"["-other","/tmp/other",false,"bbb","222","second"]"#.to_vec()
    ));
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

fn screen(dialog: &Dialog, width: u16, height: u16) -> String {
    let area = Rect::new(0, 0, width, height);
    let mut display: Display<()> = Display::default();
    let theme = Theme::parse(include_str!("../assets/default.toml"), true).unwrap();
    dialog.render(&mut display, area, &theme);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    display.render(&mut buffer).unwrap();
    buffer.content.iter().map(|cell| cell.symbol()).collect()
}

#[test]
fn selection_scrolls_into_view_and_unknown_paths_are_visible() {
    let mut dialog = dialog();
    for _ in 0..10 {
        dialog.action("workspaces.next");
    }
    let rendered = screen(&dialog, 80, 18);
    assert!(rendered.contains("> third"));
    assert!(rendered.contains("(unknown path)"));
    assert!(!rendered.contains("first"));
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
fn confirmation_scroll_reveals_warnings_after_long_path() {
    let mut dialog = dialog();
    dialog.cursor = 1;
    dialog.rows[1].root = Some(format!("/{}", "long/path/".repeat(100)));
    dialog.action("workspaces.remove");
    for _ in 0..100 {
        dialog.action("workspaces.page_down");
    }
    let rendered = screen(&dialog, 80, 24);
    assert!(rendered.contains("Ignored files are lost"));
    assert!(rendered.contains("[ Cancel ]"));
}
