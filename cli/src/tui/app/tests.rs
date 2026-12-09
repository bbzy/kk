mod details_opening;
mod operation_modes;
mod search;
mod startup;
mod workspaces;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::style::Color;

use super::*;
use crate::tui::config::ConfigPaths;

mod action_catalog;
mod activity;

const LOG: &str = "@  _PREFIX:one_PREFIX:aaa \x1b[35mone\x1b[0m author aaa\n│  first \
                   description\n○  _PREFIX:two_PREFIX:bbb \x1b[35mtwo\x1b[0m author bbb\n│  \
                   second description\n~\n";

fn app() -> App {
    let config = Configuration::embedded(ConfigPaths {
        directory: None,
        overrides_repository: false,
        history: "unused-history".into(),
    })
    .unwrap();
    App::initialize("/repository".into(), config).unwrap()
}

fn finish_config(app: &mut App) {
    if matches!(app.startup, Startup::ReadingOperation) {
        app.reply(Reply::Read {
            kind: Read::StartupOperation,
            workspace: app.revisions.workspace.clone(),
            result: Ok(b"initial-operation".to_vec()),
        });
    }
    app.apply_config(
        toml::from_str("[templates]\nlog = 'builtin_log_compact'\n[revsets]\nlog = 'all()'\n")
            .unwrap(),
    );
}

#[test]
fn initial_revset_overrides_configuration_and_survives_refresh_and_reset() {
    let mut config = app().config;
    config.document.insert(
        "revisions".into(),
        toml::Value::Table(
            [("revset".into(), toml::Value::String("root()".into()))]
                .into_iter()
                .collect(),
        ),
    );
    let mut app =
        App::initialize_with_dark_mode("/repository".into(), config, true, Some("@-")).unwrap();
    finish_config(&mut app);
    assert_eq!(app.revisions.revset, "@-");
    app.refresh(false);
    assert_eq!(app.revisions.revset, "@-");
    app.set_revset("none()".into());
    assert_eq!(app.revisions.revset, "none()");
    app.set_revset(String::new());
    assert_eq!(app.revisions.revset, "@-");
    assert_eq!(app.default_revset, "@-");
    let requests: Vec<_> = app
        .drain_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Read {
                kind: Read::History(_),
                request,
                ..
            } => Some(request.arguments),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 4);
    for (arguments, expected) in requests.iter().zip(["@-", "@-", "none()", "@-"]) {
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair[0] == "-r" && pair[1] == expected)
        );
    }
}

fn finish_history(app: &mut App) {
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
    app.reply(Reply::Read {
        kind: Read::History(ticket),
        workspace: app.revisions.workspace.clone(),
        result: Ok(LOG.as_bytes().to_vec()),
    });
}

fn loaded() -> App {
    let mut app = app();
    app.drain_effects();
    finish_config(&mut app);
    finish_history(&mut app);
    app.event(Event::Resize(100, 30));
    app
}

#[test]
fn scoped_quit_actions_exit_from_their_active_views() {
    for (open, quit) in [
        ("ui.open_oplog", "oplog.quit"),
        ("revisions.open_evolog", "revisions.evolog.quit"),
        ("revisions.open_details", "revisions.details.quit"),
    ] {
        let mut app = loaded();
        assert!(app.action(open, &toml::Table::new(), true));
        app.drain_effects();
        assert!(app.action(quit, &toml::Table::new(), true));
        assert!(
            app.drain_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Quit)),
            "{quit}"
        );
    }
}

#[test]
fn details_scroll_paging_filter_and_resize_use_the_embedded_viewport() {
    use std::path::Path;

    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;
    let mut app = loaded();
    app.action("revisions.open_details", &toml::Table::new(), true);
    let Some(Operation::Details(details)) = &mut app.operation else {
        panic!("missing details")
    };
    let summary = format!(
        "{}$\n{}",
        "false ".repeat(40),
        "M file.txt\nD source.rs\n".repeat(20)
    );
    details
        .load(
            summary.as_bytes(),
            Path::new("/repository"),
            Path::new("/repository"),
        )
        .unwrap();
    let area = Rect::new(0, 0, 60, 10);
    app.render(&mut Buffer::empty(area)).unwrap();
    let root_start = app.history_list.start_line;
    let (x, y) = (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .find(|&(x, y)| {
            matches!(
                app.display.mouse(x, y, MouseKind::Scroll),
                MouseResult::Message(MouseAction::DetailsScroll)
            )
        })
        .expect("embedded scroll target");
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: x,
        row: y,
        modifiers: KeyModifiers::empty(),
    }));
    app.render(&mut Buffer::empty(area)).unwrap();
    let Some(Operation::Details(details)) = &app.operation else {
        panic!("missing details")
    };
    assert_eq!(details.cursor, 0);
    assert_eq!(details.list.start_line, 3);
    assert_eq!(app.history_list.start_line, root_start);
    let span = details
        .list
        .visible
        .last()
        .unwrap()
        .index
        .saturating_sub(details.list.visible.first().unwrap().index + 1)
        .max(1);
    app.action("revisions.details.page_down", &toml::Table::new(), true);
    let Some(Operation::Details(details)) = &app.operation else {
        panic!("missing details")
    };
    assert_eq!(details.cursor, span);
    app.render(&mut Buffer::empty(area)).unwrap();
    app.render(&mut Buffer::empty(Rect::new(0, 0, 60, 6)))
        .unwrap();
    let Some(Operation::Details(details)) = &app.operation else {
        panic!("missing details")
    };
    assert!(
        details
            .list
            .visible
            .iter()
            .any(|item| item.index == details.cursor)
    );
    app.action("revisions.details.filter", &toml::Table::new(), true);
    app.event(Event::Paste("txt".into()));
    app.render(&mut Buffer::empty(area)).unwrap();
    let Some(Operation::Details(details)) = &app.operation else {
        panic!("missing details")
    };
    assert_eq!(details.list.start_line, 0);
    assert_eq!(details.visible.len(), 20);
    assert!(details.ensure_visible);
}

#[test]
fn evolution_scroll_and_paging_use_the_embedded_viewport() {
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;
    let mut app = loaded();
    app.action("revisions.open_evolog", &toml::Table::new(), true);
    app.complete_read(
        Read::Evolution(app.operation_generation),
        Ok(LOG.repeat(5).into_bytes()),
    );
    let area = Rect::new(0, 0, 60, 10);
    app.render(&mut Buffer::empty(area)).unwrap();
    let root_start = app.history_list.start_line;
    let (x, y) = (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .find(|&(x, y)| {
            matches!(
                app.display
                    .mouse(x, y, crate::tui::render::MouseKind::Scroll),
                crate::tui::render::MouseResult::Message(MouseAction::EvolutionScroll)
            )
        })
        .expect("embedded scroll target");
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: x,
        row: y,
        modifiers: KeyModifiers::empty(),
    }));
    app.render(&mut Buffer::empty(area)).unwrap();
    let Some(Operation::Evolution(evolution)) = &app.operation else {
        panic!("missing evolution")
    };
    assert_eq!(evolution.cursor, 0);
    assert_eq!(evolution.list.start_line, 3);
    assert_eq!(app.history_list.start_line, root_start);
    let span = evolution
        .list
        .visible
        .last()
        .unwrap()
        .index
        .saturating_sub(evolution.list.visible.first().unwrap().index + 1)
        .max(1);
    app.action("revisions.evolog.page_down", &toml::Table::new(), true);
    let Some(Operation::Evolution(evolution)) = &app.operation else {
        panic!("missing evolution")
    };
    assert_eq!(evolution.cursor, span);
    assert!(evolution.ensure_visible);
    app.render(&mut Buffer::empty(area)).unwrap();
    app.render(&mut Buffer::empty(Rect::new(0, 0, 60, 6)))
        .unwrap();
    let Some(Operation::Evolution(evolution)) = &app.operation else {
        panic!("missing evolution")
    };
    assert!(
        evolution
            .list
            .visible
            .iter()
            .any(|item| item.index == evolution.cursor)
    );
}

#[test]
fn help_pages_scroll_ten_rows_and_explicit_close_also_closes_the_filter() {
    let mut app = loaded();
    assert!(app.action("ui.open_help", &toml::Table::new(), true));
    assert!(app.action("help.page_down", &toml::Table::new(), true));
    assert!(matches!(&app.overlay, Some(Overlay::Help(help)) if help.scroll == 10));
    assert!(app.action("help.scroll_down", &toml::Table::new(), true));
    assert!(app.action("help.page_up", &toml::Table::new(), true));
    assert!(matches!(&app.overlay, Some(Overlay::Help(help)) if help.scroll == 1));
    assert!(app.action("help.filter", &toml::Table::new(), true));
    app.event(Event::Paste("rebase".into()));
    assert!(app.action("help.close", &toml::Table::new(), true));
    assert!(app.overlay.is_none());
}

#[test]
fn generic_force_apply_and_operation_working_copy_aliases_retain_the_operation() {
    for name in [
        "revisions.abandon.jump_to_working_copy",
        "revisions.absorb.jump_to_working_copy",
        "revisions.duplicate.jump_to_working_copy",
    ] {
        let mut app = loaded();
        key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
        app.select(1);
        assert!(app.action(name, &toml::Table::new(), true));
        assert_eq!(app.current().unwrap().change, "one");
        assert!(matches!(app.operation, Some(Operation::Rewrite(_))));
    }
    let mut app = loaded();
    key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    app.select(1);
    app.drain_effects();
    assert!(app.action("revisions.force_apply", &toml::Table::new(), true));
    assert!(app.drain_effects().iter().any(|effect| matches!(effect,
        Effect::Execute { applied, .. } if applied.request.arguments == ["--revisions", "one", "--onto", "two", "--ignore-immutable"])));
}

#[test]
fn inline_description_word_selection_accepts_terminal_key_encodings() {
    use crate::tui::terminal::input::Decoder;
    use crate::tui::terminal::input::Input as TerminalInput;

    for (forward, backward) in [
        ("\x1bF", "\x1bB"),
        ("\x1b[102;4u", "\x1b[98;4u"),
        ("\x1b[102:70;4u", "\x1b[98:66;4u"),
        ("\x1b[1;4C", "\x1b[1;4D"),
        ("\x1b[1;6C", "\x1b[1;6D"),
    ] {
        let mut app = loaded();
        let revision = app.current().unwrap();
        app.start_operation(Operation::Describe(Describe {
            revision,
            input: Input::new("你好 world", true),
            original: "你好 world".into(),
            loaded: true,
            discard_confirmation: false,
            discard_selected: false,
        }));
        app.drain_effects();
        for (bytes, cursor, selection) in [
            (backward, 3, Some(3..8)),
            ("\x1bf", 8, None),
            ("\x1bb", 3, None),
            (forward, 8, Some(3..8)),
        ] {
            let mut decoder = Decoder::default();
            decoder.feed(bytes.as_bytes());
            assert_eq!(decoder.events.len(), 1);
            let TerminalInput::Event(event) = decoder.events.pop_front().unwrap() else {
                panic!("expected keyboard event");
            };
            app.event(event);
            let Some(Operation::Describe(operation)) = &app.operation else {
                panic!("expected inline description");
            };
            assert_eq!(operation.input.cursor, cursor, "{bytes:?}");
            assert_eq!(operation.input.selection(), selection, "{bytes:?}");
            assert_eq!(operation.input.value(), "你好 world");
        }

        key(&mut app, KeyCode::Char('Z'), KeyModifiers::SHIFT);
        let Some(Operation::Describe(operation)) = &app.operation else {
            panic!("expected inline description");
        };
        assert_eq!(operation.input.value(), "你好 Z");
        assert_eq!(operation.input.selection(), None);
        assert!(app.drain_effects().is_empty());
    }
}

#[test]
fn inline_description_editor_saves_the_captured_draft_before_handoff() {
    for outcome in ["success", "failure", "closed", "replaced", "workspace"] {
        let mut app = loaded();
        let revision = app.current().unwrap();
        app.start_operation(Operation::Describe(Describe {
            revision,
            input: Input::new("draft\n中文", true),
            original: "original".into(),
            loaded: true,
            discard_confirmation: false,
            discard_selected: false,
        }));
        app.drain_effects();
        assert!(app.action(
            "revisions.inline_describe.editor",
            &toml::Table::new(),
            true
        ));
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
        assert!(!applied.interactive);
        assert_eq!(
            applied.request,
            backend::set_description("one", "original", "draft\n中文", false)
        );
        match outcome {
            "closed" => app.close_operation(),
            "replaced" => {
                app.close_operation();
                app.action("revisions.open_details", &toml::Table::new(), true);
            }
            "workspace" => app.change_workspace("/another-repository".into()),
            _ => {}
        }
        app.drain_effects();
        app.reply(Reply::Executed {
            abandon_checked,
            applied,
            workspace,
            operation_generation,
            selection_generation,
            result: if outcome == "failure" {
                Err("immutable".into())
            } else {
                Ok(Vec::new())
            },
        });
        let editor = app
            .drain_effects()
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Execute { applied, .. } => Some(applied),
                _ => None,
            });
        if outcome == "success" {
            let editor = editor.unwrap();
            assert!(editor.interactive);
            assert_eq!(
                editor.request,
                Request::new("describe", ["--editor", "-r", "one"])
            );
            assert!(app.operation.is_none());
            assert!(app.last_closed_applied);
        } else {
            assert!(editor.is_none(), "{outcome}");
            if outcome == "failure" {
                let Some(Operation::Describe(operation)) = app.operation else {
                    panic!("lost failed draft")
                };
                assert_eq!(operation.input.value(), "draft\n中文");
            } else if outcome == "replaced" {
                assert!(matches!(app.operation, Some(Operation::Details(_))));
            }
        }
    }
}

#[test]
fn details_force_confirmation_uses_the_same_option_as_normal_apply() {
    let mut app = loaded();
    key(&mut app, KeyCode::Right, KeyModifiers::empty());
    finish_details(&mut app, "false $\nM source.rs\n");
    assert!(app.action("revisions.details.restore", &toml::Table::new(), true));
    app.drain_effects();
    assert!(app.action(
        "revisions.details.confirmation.force_apply",
        &toml::Table::new(),
        true
    ));
    assert!(app.action(
        "revisions.details.confirmation.apply",
        &toml::Table::from_iter([("force".into(), true.into())]),
        true
    ));
    let requests: Vec<_> = app
        .drain_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Execute { applied, .. } => Some(applied.request),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    assert!(matches!(&app.operation, Some(Operation::Details(details))
            if details.confirmation.is_some()));
    assert!(app.action(
        "revisions.details.confirmation.apply",
        &toml::Table::new(),
        true
    ));
    assert!(app.drain_effects().iter().any(
        |effect| matches!(effect, Effect::Execute { applied, .. } if applied.request == requests[0])
    ));
}

#[test]
fn password_owns_input_masks_wide_characters_and_retains_underlying_drafts() {
    use crate::tui::askpass;
    let mut app = loaded();
    key(&mut app, KeyCode::Char('/'), KeyModifiers::empty());
    app.event(Event::Paste("draft".into()));
    let (response, mut receiver) = tokio::sync::oneshot::channel();
    app.askpass(askpass::Event::Open(askpass::Prompt {
        id: 8,
        text: "Password: ".into(),
        secret: true,
        response,
    }));
    assert_eq!(app.scopes().len(), 1);
    assert_eq!(app.scopes()[0].name, "password");
    app.write_busy = true;
    app.executing = true;
    key(&mut app, KeyCode::Char('q'), KeyModifiers::empty());
    app.event(Event::Paste("密码".into()));
    let mut buffer = Buffer::empty(app.size);
    app.render(&mut buffer).unwrap();
    let rendered = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Password: *****"));
    assert!(!rendered.contains("Executing…"));
    assert!(!rendered.contains("密码"));
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "draft");
    assert!(
        app.drain_effects()
            .iter()
            .all(|effect| !matches!(effect, Effect::Quit))
    );
    app.askpass(askpass::Event::Close(7));
    assert!(app.password.is_some());
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert_eq!(receiver.try_recv().unwrap(), Some("q密码".into()));
    assert!(app.password.is_none());
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "draft");
}

#[test]
fn password_cancel_and_replacement_do_not_submit_or_close_newer_prompts() {
    use crate::tui::askpass;
    let mut app = loaded();
    let (response, mut old) = tokio::sync::oneshot::channel();
    app.askpass(askpass::Event::Open(askpass::Prompt {
        id: 1,
        text: "Password: ".into(),
        secret: true,
        response,
    }));
    let (response, mut new) = tokio::sync::oneshot::channel();
    app.askpass(askpass::Event::Open(askpass::Prompt {
        id: 2,
        text: "Username: ".into(),
        secret: false,
        response,
    }));
    assert_eq!(
        old.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    app.askpass(askpass::Event::Close(1));
    app.event(Event::Paste("test-user".into()));
    let mut buffer = Buffer::empty(app.size);
    app.render(&mut buffer).unwrap();
    assert!(
        buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .contains("Username: test-user")
    );
    key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(new.try_recv().unwrap(), None);
    assert!(app.password.is_none());
}

#[test]
fn quick_search_completes_history_and_starts_at_the_first_matching_row() {
    let mut app = loaded();
    app.histories.append("search", true, "description".into());
    app.histories
        .append("search", true, "describe something".into());
    key(&mut app, KeyCode::Char('/'), KeyModifiers::empty());
    app.event(Event::Paste("desc".into()));
    key(&mut app, KeyCode::Down, KeyModifiers::empty());
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "desc");
    key(&mut app, KeyCode::Up, KeyModifiers::empty());
    key(&mut app, KeyCode::Tab, KeyModifiers::empty());
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "description");
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert_eq!(app.revisions.cursor, 0);
    key(&mut app, KeyCode::Char('\''), KeyModifiers::empty());
    assert_eq!(app.revisions.cursor, 1);
}

#[test]
fn theme_changes_preserve_backend_colors_and_terminal_state_and_fail_atomically() {
    let mut app = loaded();
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("themes")).unwrap();
    std::fs::write(
        directory.path().join("themes/test.toml"),
        "[colors]\n'flash error' = 'blue'\n",
    )
    .unwrap();
    app.config.paths.directory = Some(directory.path().to_owned());
    let background = super::super::theme::colors::Rgb([240, 241, 242]);
    app.theme.terminal.dark = false;
    app.theme.terminal.background = Some(background);
    app.theme
        .terminal
        .palette
        .insert(1, super::super::theme::colors::Rgb([180, 0, 0]));
    app.apply_config(toml::from_str("[colors]\nbookmark = '#123456'\n").unwrap());
    app.action(
        "ui.change_theme",
        &toml::Table::from_iter([("name".into(), " test ".into())]),
        true,
    );
    assert!(app.flash.is_empty());
    assert_eq!(
        app.theme.style("", "", "bookmark", false).fg,
        Some(Color::Rgb(0x12, 0x34, 0x56))
    );
    assert!(!app.theme.terminal.dark);
    assert_eq!(app.theme.terminal.background, Some(background));
    assert_eq!(app.theme.terminal.palette.len(), 1);
    assert!(app.set_theme("unavailable-theme-fixture").is_err());
    assert!(app.set_theme(" ").is_err());
    assert_eq!(
        app.config
            .get(&["ui", "theme", "light"])
            .and_then(toml::Value::as_str),
        Some("test")
    );
    assert_eq!(
        app.config
            .get(&["ui", "theme", "dark"])
            .and_then(toml::Value::as_str),
        Some("")
    );
    assert_eq!(
        app.theme.style("", "", "bookmark", false).fg,
        Some(Color::Rgb(0x12, 0x34, 0x56))
    );
}

#[test]
fn terminal_appearance_switches_variants_and_keeps_the_queried_palette() {
    use crate::tui::terminal::input::Appearance;
    use crate::tui::theme::colors::Rgb;

    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("themes")).unwrap();
    std::fs::write(
        directory.path().join("themes/light.toml"),
        "[colors]\n'revset title'='#112233'\n",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("themes/dark.toml"),
        "[colors]\n'revset title'='#aabbcc'\n",
    )
    .unwrap();
    let mut config = app().config;
    config.paths.directory = Some(directory.path().to_owned());
    config
        .overlay(
            "[ui]\ntheme={light='light',dark='dark'}\nbackground_blend={light=0.2,dark=0.4}",
            std::path::Path::new(""),
        )
        .unwrap();
    let mut app =
        App::initialize_with_dark_mode("/repository".into(), config, false, None).unwrap();
    assert_eq!(
        app.theme.style("revset", "", "title", false).fg,
        Some(Color::Rgb(0x11, 0x22, 0x33))
    );
    app.terminal_appearance(Appearance::Palette(8, Rgb([128; 3])));
    app.terminal_appearance(Appearance::Background(Rgb([0; 3])));
    assert_eq!(
        app.theme.style("revset", "", "title", false).fg,
        Some(Color::Rgb(0xaa, 0xbb, 0xcc))
    );
    assert_eq!(app.theme.background_blend, 0.4);
    app.terminal_appearance(Appearance::Background(Rgb([255; 3])));
    assert_eq!(
        app.theme.style("revset", "", "title", false).fg,
        Some(Color::Rgb(0x11, 0x22, 0x33))
    );
    assert_eq!(app.theme.background_blend, 0.2);
    assert_eq!(app.theme.terminal.palette[&8], Rgb([128; 3]));
    let mut state = crate::tui::selection::State::default();
    app.sync_selection_state(&mut state);
    assert!(!app.theme.terminal.dark);
}

#[test]
fn invalid_builtin_action_arguments_report_errors_before_changing_state() {
    let mut app = loaded();
    app.drain_effects();
    let original = app.revisions.revset.clone();
    assert!(app.action("revset.set", &toml::Table::new(), true));
    assert_eq!(app.revisions.revset, original);
    assert!(app.drain_effects().is_empty());
    assert!(app.flash.last_text().unwrap().contains("requires argument"));
    assert!(app.action(
        "revisions.rebase.set_target",
        &toml::Table::from_iter([("target".into(), "invalid".into())]),
        true
    ));
    assert!(app.flash.last_text().unwrap().contains("enum:"));
}

#[test]
fn configured_log_limit_and_integer_preview_width_survive_initialization() {
    let mut config = app().config;
    config
        .overlay(
            "limit = 2\n[preview]\nwidth_percentage=65\n[revisions]\nlog_batch_size=0",
            std::path::Path::new(""),
        )
        .unwrap();
    let mut app = App::initialize("/repository".into(), config).unwrap();
    assert_eq!(app.maximum_log_count, 2);
    assert_eq!(app.log_batch_size(), Some(50));
    assert_eq!(
        app.config.number(&["preview", "width_percentage"]),
        Some(65.0)
    );
    finish_config(&mut app);
    finish_history(&mut app);
    app.drain_effects();
    app.select(1);
    assert!(!app.drain_effects().iter().any(|effect| matches!(
        effect,
        Effect::Read {
            kind: Read::History(_),
            ..
        }
    )));
}

#[test]
fn streaming_refresh_preserves_selection_drafts_and_rejects_stale_batches() {
    let mut app = loaded();
    app.select(1);
    app.revisions.description_draft = Some(("two".into(), "unsaved".into()));
    let ticket = app.revisions.request_recorded();
    app.revisions.start_stream(&ticket);
    let mut rows = history::parse_log(LOG.as_bytes()).unwrap();
    let first = rows.remove(0);
    assert!(!app.history_batch(
        &ticket,
        history::stream::Batch {
            rows: vec![first],
            has_more: true
        }
    ));
    assert_eq!(app.revisions.rows.len(), 2);
    assert_eq!(app.current().unwrap().change, "two");
    assert!(
        app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::HistoryMore(current) if current == &ticket))
    );
    assert!(app.history_batch(
        &ticket,
        history::stream::Batch {
            rows,
            has_more: true
        }
    ));
    assert_eq!(app.current().unwrap().change, "two");
    app.select(2);
    assert!(
        app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::HistoryMore(current) if current == &ticket))
    );
    app.select(2);
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::HistoryMore(_)))
    );
    assert_eq!(
        app.revisions.description_draft,
        Some(("two".into(), "unsaved".into()))
    );
    let newer = app.revisions.request_recorded();
    app.revisions.start_stream(&newer);
    assert!(!app.history_batch(
        &ticket,
        history::stream::Batch {
            rows: Vec::new(),
            has_more: false
        }
    ));
    assert_eq!(app.revisions.rows.len(), 2);
    assert!(app.revisions.loading);
}

#[test]
fn command_history_routes_keys_and_clicks_without_editing_the_underlying_draft() {
    let mut app = loaded();
    app.flash.running(1, "kk describe -r one".into());
    app.flash.finished(1, Ok("first output".into()));
    app.flash.running(2, "kk rebase -r two".into());
    app.flash.finished(2, Err("second failure".into()));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let Some(Operation::Describe(description)) = &mut app.operation else {
        panic!("description editor")
    };
    description.input.set("preserved draft");
    app.action("ui.open_command_history", &toml::Table::new(), true);
    assert_eq!(app.scopes()[0].name, "command_history");
    app.event(Event::Paste("must not edit".into()));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    let screen: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(screen.contains("second failure"));
    assert!(!screen.contains("first output"));
    // The oldest card is at the bottom. Clicking it expands its output.
    app.event(Event::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 90,
        row: 27,
        modifiers: KeyModifiers::empty(),
    }));
    buffer.reset();
    app.render(&mut buffer).unwrap();
    let screen: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(screen.contains("first output"));
    assert!(!screen.contains("second failure"));
    key(&mut app, KeyCode::Char('d'), KeyModifiers::empty());
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(!app.flash.history_open());
    let Some(Operation::Describe(description)) = &app.operation else {
        panic!("description editor")
    };
    assert_eq!(description.input.value(), "preserved draft");
}

fn key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    app.event(Event::Key(KeyEvent::new(code, modifiers)));
}

#[test]
fn revset_completion_and_validation_preserve_errors_and_ignore_old_drafts() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('L'), KeyModifiers::SHIFT);
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "all()");
    key(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
    key(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
    app.event(Event::Paste("a".into()));
    key(&mut app, KeyCode::Tab, KeyModifiers::empty());
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "all()");
    key(&mut app, KeyCode::Tab, KeyModifiers::empty());
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "ancestors(");
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    assert!(
        buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .contains("function")
    );
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let first = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::RevsetValidation { .. },
                workspace,
                ..
            } => Some((kind, workspace)),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind: first.0.clone(),
        workspace: first.1.clone(),
        result: Err("invalid revset".into()),
    });
    assert_eq!(app.revisions.revset, "all()");
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "ancestors(");
    app.event(Event::Paste("@)".into()));
    app.reply(Reply::Read {
        kind: first.0,
        workspace: first.1,
        result: Ok(Vec::new()),
    });
    assert!(app.prompt.is_some());
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let (kind, workspace) = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::RevsetValidation { .. },
                workspace,
                ..
            } => Some((kind, workspace)),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind,
        workspace,
        result: Ok(Vec::new()),
    });
    assert!(app.prompt.is_none());
    assert_eq!(app.revisions.revset, "ancestors(@)");
    assert_eq!(app.revset_history, ["ancestors(@)"]);
}

#[test]
fn revset_remote_completion_loads_lazily_once_and_cancel_keeps_the_draft() {
    let mut app = loaded();
    app.open_revset(false);
    app.drain_effects();
    let prompt = app.prompt.as_mut().unwrap();
    prompt.input.set("remote_bookmarks(re");
    prompt.edited();
    key(&mut app, KeyCode::Tab, KeyModifiers::empty());
    let (kind, workspace) = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind:
                    kind @ Read::RevsetSource {
                        source: revset::Source::Remotes,
                        ..
                    },
                workspace,
                ..
            } => Some((kind, workspace)),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind,
        workspace,
        result: Ok(b"origin\nupstream\n".to_vec()),
    });
    key(&mut app, KeyCode::Tab, KeyModifiers::empty());
    assert_eq!(
        app.prompt.as_ref().unwrap().input.value(),
        "remote_bookmarks(remote=origin"
    );
    assert!(app.drain_effects().is_empty());
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    app.open_revset(false);
    assert_eq!(
        app.prompt.as_ref().unwrap().input.value(),
        "remote_bookmarks(remote=origin"
    );
    app.open_revset(true);
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "all()");
}

#[test]
fn annotation_keyboard_routes_editor_picker_and_copy_confirmation() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('C'), KeyModifiers::SHIFT);
    let (kind, workspace) = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind:
                    kind @ Read::Annotation {
                        kind: annotation::Read::Patch { .. },
                        ..
                    },
                workspace,
                ..
            } => Some((kind, workspace)),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind,
        workspace,
        result: Ok(concat!(
            "diff --git a/file.txt b/file.txt\n--- a/file.txt\n+++ b/file.txt\n",
            "@@ -1 +1 @@\n-old\n+new\n"
        )
        .as_bytes()
        .to_vec()),
    });
    key(&mut app, KeyCode::Char('J'), KeyModifiers::SHIFT);
    key(&mut app, KeyCode::Char('c'), KeyModifiers::empty());
    assert_eq!(app.scopes()[0].name, "annotation.editor");
    app.event(Event::Paste("Review note 中文".into()));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    app.event(Event::Paste("second line".into()));
    key(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(
        app.annotation.as_ref().unwrap().store.items[0].comment,
        "Review note 中文\nsecond line"
    );
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    let screen: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(screen.contains("comment: Review note"));
    key(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.overlay.is_none());
    assert!(app.annotation.is_some());
    key(&mut app, KeyCode::Char('y'), KeyModifiers::empty());
    let (id, version, count, text) = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::CopyAnnotation {
                id,
                version,
                count,
                text,
            } => Some((id, version, count, text)),
            _ => None,
        })
        .unwrap();
    assert!(text.contains("old 1, new 1"));
    app.reply(Reply::AnnotationCopied {
        id,
        version,
        count,
        result: Err("clipboard unavailable".into()),
    });
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert_eq!(app.annotation.as_ref().unwrap().confirmation, Some(false));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(app.annotation.as_ref().unwrap().confirmation.is_none());
    app.reply(Reply::AnnotationCopied {
        id,
        version,
        count,
        result: Ok(()),
    });
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.annotation.is_none());
}

#[test]
fn closed_annotation_ignores_late_reads_and_copies_from_an_older_view() {
    let mut app = loaded();
    app.action("revisions.open_annotation", &toml::Table::new(), true);
    let id = app.annotation.as_ref().unwrap().id;
    let reads = app.drain_effects();
    app.action("ui.cancel", &toml::Table::new(), true);
    app.action("revisions.open_annotation", &toml::Table::new(), true);
    for effect in reads {
        if let Effect::Read {
            kind: kind @ Read::Annotation { .. },
            workspace,
            ..
        } = effect
        {
            app.reply(Reply::Read {
                kind,
                workspace,
                result: Ok(b"stale".to_vec()),
            });
        }
    }
    assert!(app.annotation.as_ref().unwrap().document.initial_loading);
    while !app.flash.is_empty() {
        app.flash.dismiss_oldest();
    }
    app.reply(Reply::AnnotationCopied {
        id,
        version: 1,
        count: 1,
        result: Ok(()),
    });
    assert!(app.flash.is_empty());
    app.change_workspace("/another-repo".into());
    assert!(app.annotation.is_none());
}

#[test]
fn command_history_selects_matches_and_restores_failed_input_without_overwriting_newer_prompts() {
    let mut app = loaded();
    app.histories.append("exec kk", true, "log -r @".into());
    app.histories.append("exec kk", true, "show -r @".into());
    app.config
        .overlay("[suggest.exec]\nmode = 'fuzzy'", std::path::Path::new(""))
        .unwrap();
    key(&mut app, KeyCode::Char(':'), KeyModifiers::empty());
    app.event(Event::Paste("sh @".into()));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    let screen: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(screen.contains("History (↑/↓ to recall): show -r @"));
    key(&mut app, KeyCode::Down, KeyModifiers::empty());
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "show -r @");
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let command = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::PromptCommand(command) => Some(command),
            _ => None,
        })
        .unwrap();
    assert_eq!(command.line, "show -r @");
    assert_eq!(command.request, Some(Request::new("show", ["-r", "@"])));
    app.reply(Reply::PromptCommand {
        command: command.clone(),
        result: Err("command failed".into()),
    });
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "show -r @");
    app.action("status.input.cancel", &toml::Table::new(), true);
    app.action("ui.exec_shell", &toml::Table::new(), true);
    app.event(Event::Paste("new draft".into()));
    app.reply(Reply::PromptCommand {
        command,
        result: Err("older command failed".into()),
    });
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "new draft");
    assert_eq!(app.prompt.as_ref().unwrap().kind, PromptKind::Shell);
}

#[test]
fn command_inputs_capture_selection_before_the_command_is_queued() {
    let mut app = loaded();
    app.open_command_prompt(PromptKind::Kk, "show -r $change_id");
    app.action("status.input.apply", &toml::Table::new(), true);
    let command = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::PromptCommand(command) => Some(command),
            _ => None,
        })
        .unwrap();
    assert_eq!(command.request, Some(Request::new("show", ["-r", "one"])));
    app.action("revisions.move_down", &toml::Table::new(), true);
    app.open_command_prompt(PromptKind::Shell, "printf %s $change_id");
    app.action("status.input.apply", &toml::Table::new(), true);
    let command = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::PromptCommand(command) => Some(command),
            _ => None,
        })
        .unwrap();
    assert_eq!(command.environment["change_id"], "two");
    assert_eq!(command.environment["checked_commit_ids"], "none()");
    assert_eq!(command.line, "printf %s $change_id");
}

#[test]
fn diff_file_picker_uses_summary_paths_and_ignores_superseded_loads() {
    let mut app = loaded();
    app.drain_effects();
    let original = backend::diff("one", &[]);
    app.show_diff_from(b"all files\n", Some(original.clone()));
    let generation = app.diff.as_ref().unwrap().generation;
    assert!(app.drain_effects().iter().any(|effect| matches!(effect,
        Effect::Read { kind: Read::DiffSummary(_), request, .. }
        if request == &original.clone().arg("--summary"))));
    app.reply(Reply::Read {
        kind: Read::DiffSummary(generation),
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"M sample.txt\nA space name.txt\nA space name.txt\n".to_vec()),
    });
    assert_eq!(
        app.diff
            .as_ref()
            .unwrap()
            .files
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .len(),
        2
    );
    app.action("diff.target_picker", &toml::Table::new(), true);
    app.event(Event::Paste("space".into()));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let older = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::DiffFile { .. },
                request,
                ..
            } => {
                assert_eq!(
                    request,
                    original
                        .clone()
                        .arg(backend::file_pattern("space name.txt"))
                );
                Some(kind)
            }
            _ => None,
        })
        .unwrap();
    app.load_diff_file(Some("sample.txt".into()));
    let newer = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::DiffFile { .. },
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    for (kind, content) in [
        (newer.clone(), b"selected file".to_vec()),
        (older, b"late file".to_vec()),
    ] {
        app.reply(Reply::Read {
            kind,
            workspace: app.revisions.workspace.clone(),
            result: Ok(content),
        });
    }
    let diff = app.diff.as_ref().unwrap();
    assert_eq!(diff.selected_file.as_deref(), Some("sample.txt"));
    assert_eq!(diff.view.text.to_string(), "selected file");
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.diff.is_none());
    app.reply(Reply::Read {
        kind: newer,
        workspace: app.revisions.workspace.clone(),
        result: Err("obsolete error".into()),
    });
    assert!(app.diff.is_none() && app.flash.is_empty());
}

#[test]
fn operation_picker_retains_the_operation_on_cancel_and_applies_named_target() {
    let mut app = loaded();
    app.action("revisions.open_rebase", &toml::Table::new(), true);
    app.action("revisions.rebase.target_picker", &toml::Table::new(), true);
    let pending = app
        .drain_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Picker { .. },
                ..
            } => Some(kind),
            _ => None,
        })
        .collect::<Vec<_>>();
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(matches!(app.operation, Some(Operation::Rewrite(_))));
    assert!(app.overlay.is_none());
    app.action("revisions.rebase.target_picker", &toml::Table::new(), true);
    app.event(Event::Paste("ancestors(@)".into()));
    for kind in pending {
        app.reply(Reply::Read {
            kind,
            workspace: app.revisions.workspace.clone(),
            result: Ok(b"obsolete".to_vec()),
        });
    }
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(app.overlay.is_none());
    assert!(app.drain_effects().iter().any(|effect| matches!(effect,
        Effect::Execute {applied, ..} if applied.request.command == "rebase"
        && applied.request.arguments.contains(&"ancestors(@)".into()))));
    assert!(app.dialog_results.is_empty());
}

#[test]
fn diff_text_wrap_cache_resizes_and_preserves_styles_and_tab_stops() {
    let mut view = TextView::default();
    view.set_diff("\x1b[31m界\tA\x1b[0m\r\nsecond".as_bytes())
        .unwrap();
    assert_eq!(view.text.to_string(), "界  A\nsecond");
    view.area = Rect::new(0, 0, 4, 2);
    view.wrap = true;
    assert_eq!(
        view.lines()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["界  ", "A", "seco", "nd"]
    );
    assert_eq!(view.lines()[1].spans[0].style.fg, Some(Color::Red));
    view.scroll(20);
    assert_eq!(view.offset, 2);
    view.area.width = 6;
    assert_eq!(view.lines().len(), 2);
    view.scroll(0);
    assert_eq!(view.offset, 0);
    let line = ratatui::text::Line::from("界éabc");
    assert_eq!(super::view::clip_text_line(&line, 1).to_string(), " éabc");
    view.set_diff(b"").unwrap();
    assert_eq!(
        view.lines()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["(empty", ")"]
    );
}

#[test]
fn bookmark_pane_focus_filter_rename_and_move_keep_revision_operations_separate() {
    let mut app = loaded();
    app.action("ui.toggle_bookmark_pane", &toml::Table::new(), true);
    let pending = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::BookmarkPane(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind: pending.clone(),
        workspace: app.revisions.workspace.clone(),
        result: Ok(concat!(
            "\"topic\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"bbb\"\n",
            "\"other\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"aaa\"\n",
        )
        .as_bytes()
        .to_vec()),
    });
    assert!(app.split.focused);
    assert_eq!(app.scopes()[0].name, "bookmark_pane");
    key(&mut app, KeyCode::Char('/'), KeyModifiers::empty());
    app.event(Event::Paste("topic".into()));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert_eq!(app.bookmark_pane.selected().unwrap().name, "topic");
    key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    let Some(Overlay::Input(dialog)) = &mut app.overlay else {
        panic!("rename input")
    };
    dialog.input.set("renamed-topic");
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(app.drain_effects().iter().any(|effect| matches!(effect, Effect::Menu {request, ..} if request.arguments == ["rename", "topic", "renamed-topic"])));
    assert!(app.dialog_results.is_empty());
    assert!(app.operation.is_none());
    key(&mut app, KeyCode::Char('m'), KeyModifiers::empty());
    assert!(!app.split.focused);
    assert!(
        matches!(&app.operation, Some(Operation::BookmarkTarget(target)) if target.name.as_deref() == Some("topic"))
    );
    key(&mut app, KeyCode::Down, KeyModifiers::empty());
    assert_eq!(app.current().unwrap().change, "two");
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.operation.is_none() && app.split.focused);
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.bookmark_pane.visible && app.bookmark_pane.input.value().is_empty());
    key(&mut app, KeyCode::Char('d'), KeyModifiers::empty());
    assert!(app.bookmark_pane.confirmation.is_some());
    key(&mut app, KeyCode::Char('n'), KeyModifiers::empty());
    assert!(app.bookmark_pane.confirmation.is_none());
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. } | Effect::Menu { .. }))
    );
    key(&mut app, KeyCode::Char('d'), KeyModifiers::empty());
    key(&mut app, KeyCode::Char('y'), KeyModifiers::empty());
    assert!(app.drain_effects().iter().any(|effect| matches!(effect, Effect::Menu {request, ..} if request.command == "bookmark" && request.arguments[0] == "delete")));
    app.action("ui.preview_toggle", &toml::Table::new(), true);
    assert!(app.preview_visible && !app.bookmark_pane.visible && !app.split.focused);
    app.reply(Reply::Read {
        kind: pending,
        workspace: app.revisions.workspace.clone(),
        result: Err("old pane".into()),
    });
    assert!(app.flash.is_empty());
}

#[test]
fn file_search_loads_asynchronously_debounces_live_preview_and_restores_on_escape() {
    let mut app = loaded();
    let original = app.revisions.revset.clone();
    key(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
    let pending = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Files(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    app.event(Event::Paste("space".into()));
    app.reply(Reply::Read {
        kind: pending.clone(),
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"src/main.rs\nname with space.txt\n".to_vec()),
    });
    assert_eq!(
        app.files.as_ref().unwrap().selected(),
        Some("name with space.txt")
    );
    key(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(app.preview_visible);
    assert_eq!(app.revisions.revset, "files(file:\"name with space.txt\")");
    app.prompt.as_mut().unwrap().input.set("main");
    app.update_file_query();
    assert!(!app.tick(std::time::Instant::now()));
    assert!(app.tick(std::time::Instant::now() + std::time::Duration::from_secs(1)));
    assert_eq!(app.revisions.revset, "files(file:\"src/main.rs\")");
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert_eq!(app.revisions.revset, original);
    assert!(app.files.is_none() && app.prompt.is_none());
    app.reply(Reply::Read {
        kind: pending,
        workspace: app.revisions.workspace.clone(),
        result: Err("stale paths".into()),
    });
    assert!(app.flash.is_empty());
}

#[test]
fn ace_jump_selects_visible_targets_without_losing_rebase_operation() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    app.render(&mut Buffer::empty(Rect::new(0, 0, 100, 30)))
        .unwrap();
    key(&mut app, KeyCode::Char('f'), KeyModifiers::empty());
    assert_eq!(app.scopes()[0].name, "revisions.ace_jump");
    key(&mut app, KeyCode::Char('q'), KeyModifiers::empty());
    assert!(app.ace_jump.is_some());
    key(&mut app, KeyCode::Char('t'), KeyModifiers::empty());
    assert!(app.ace_jump.is_none());
    assert!(
        matches!(&app.operation, Some(Operation::Rewrite(operation)) if operation.current.change == "two")
    );
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Quit))
    );
    key(&mut app, KeyCode::Char('f'), KeyModifiers::empty());
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.ace_jump.is_none());
    assert!(matches!(&app.operation, Some(Operation::Rewrite(_))));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(app.drain_effects().iter().any(|effect| matches!(effect, Effect::Execute { applied, .. } if applied.request.arguments == ["--revisions", "one", "--onto", "two"])));
}

#[test]
fn bookmark_input_keeps_text_keys_local_and_preserves_draft_on_async_suggestions() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('B'), KeyModifiers::SHIFT);
    let pending = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::BookmarkSuggestions(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    app.event(Event::Paste("topic work".into()));
    key(&mut app, KeyCode::Char('q'), KeyModifiers::empty());
    app.reply(Reply::Read { kind: pending.clone(), workspace: app.revisions.workspace.clone(),
        result: Ok(b"\"topic-workqueue\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"bbb\"\n\"backwards\"\t\".\"\ttrue\tfalse\tfalse\ttrue\t\"ccc\"\n".to_vec()) });
    let Some(Operation::SetBookmark(operation)) = &app.operation else {
        panic!("missing bookmark input")
    };
    assert_eq!(operation.input.value(), "topic-workq");
    assert_eq!(operation.suggestions, ["topic-workqueue"]);
    key(&mut app, KeyCode::Tab, KeyModifiers::empty());
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    let first_line: String = (0..100).map(|x| buffer[(x, 1)].symbol()).collect();
    assert!(
        first_line.contains("author aaa topic-workqueue"),
        "{first_line}"
    );
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let effects = app.drain_effects();
    assert!(!effects.iter().any(|effect| matches!(effect, Effect::Quit)));
    assert!(effects.iter().any(|effect| matches!(effect, Effect::Execute { applied, .. } if applied.request.arguments == ["set", "-r", "one", "topic-workqueue"])));
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    app.action(
        "revisions.open_set_bookmark",
        &toml::Table::from_iter([("value".into(), "fresh".into())]),
        true,
    );
    app.reply(Reply::Read {
        kind: pending,
        workspace: app.revisions.workspace.clone(),
        result: Err("stale bookmark failure".into()),
    });
    assert!(app.flash.is_empty());
    assert!(
        matches!(&app.operation, Some(Operation::SetBookmark(operation)) if operation.input.value() == "fresh")
    );
}

#[test]
fn bookmark_target_tracks_navigation_and_force_is_explicit() {
    let mut app = loaded();
    app.start_operation(Operation::BookmarkTarget(bookmarks::Target {
        revision: app.current().unwrap(),
        name: Some("glob:a*".into()),
    }));
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    key(&mut app, KeyCode::Enter, KeyModifiers::ALT);
    assert!(app.drain_effects().iter().any(|effect| matches!(effect, Effect::Execute { applied, .. } if applied.request.arguments == ["move", "exact:\"glob:a*\"", "--to", "two", "--allow-backwards"])));
    app.start_operation(Operation::BookmarkTarget(bookmarks::Target {
        revision: app.current().unwrap(),
        name: None,
    }));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(
        matches!(&app.operation, Some(Operation::SetBookmark(operation)) if operation.revision.change == "two")
    );
}

#[test]
fn delayed_navigation_cannot_override_newer_queries_or_user_selection() {
    let mut app = loaded();
    let query = |app: &mut App| {
        app.action("revisions.jump_to_parent", &toml::Table::new(), true);
        app.drain_effects()
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Read {
                    kind: kind @ Read::Navigate { .. },
                    ..
                } => Some(kind),
                _ => None,
            })
            .unwrap()
    };
    let first = query(&mut app);
    let second = query(&mut app);
    app.reply(Reply::Read {
        kind: first,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"bbb".to_vec()),
    });
    assert_eq!(app.current().unwrap().change, "one");
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    app.reply(Reply::Read {
        kind: second,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"aaa".to_vec()),
    });
    assert_eq!(app.current().unwrap().change, "two");
}

#[test]
fn explicit_refresh_controls_checks_and_target_without_overwriting_newer_navigation() {
    let mut app = loaded();
    app.toggle_selected();
    app.refresh_revisions(true, "TWO");
    finish_history(&mut app);
    assert_eq!(app.revisions.cursor, 1);
    assert_eq!(app.revisions.checked.len(), 1);
    app.refresh_revisions(false, "one");
    assert!(app.revisions.checked.is_empty());
    app.select(1);
    finish_history(&mut app);
    assert_eq!(app.revisions.cursor, 1);
    let before = app.refresh_count;
    let ticket = app.revisions.request_recorded();
    app.reply(Reply::Read {
        kind: Read::History(ticket),
        workspace: app.revisions.workspace.clone(),
        result: Err("failed refresh".into()),
    });
    assert_eq!(app.refresh_count, before + 1);
    assert_eq!(app.revisions.cursor, 1);
    let before = app.refresh_count;
    let old = app.revisions.request_recorded();
    let current = app.revisions.request_recorded();
    app.revisions.start_stream(&current);
    app.history_failed(&old, "stale error".into());
    assert_eq!(app.refresh_count, before);
    app.history_failed(&current, "stream error".into());
    assert_eq!(app.refresh_count, before + 1);
}

#[test]
fn bookmark_menu_filters_and_captures_request_without_closing_newer_overlay() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('b'), KeyModifiers::empty());
    let pending = app.drain_effects();
    let data = "\"topic\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"aaa\"\n";
    for effect in pending {
        if let Effect::Read {
            kind: kind @ Read::Menu { kind: read, .. },
            workspace,
            ..
        } = effect
        {
            let text = if matches!(read, super::super::menu::Read::Remotes) {
                "origin https://example.invalid/repo\n"
            } else {
                data
            };
            app.reply(Reply::Read {
                kind,
                workspace,
                result: Ok(text.as_bytes().to_vec()),
            });
        }
    }
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
    assert!(text.contains("Bookmark Operations"));
    assert!(text.contains("delete 'topic'"));
    key(&mut app, KeyCode::Char('/'), KeyModifiers::empty());
    app.event(Event::Paste("topic".into()));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(app.drain_effects().is_empty());
    key(&mut app, KeyCode::Char('d'), KeyModifiers::empty());
    assert!(app.drain_effects().is_empty());
    key(&mut app, KeyCode::Char('d'), KeyModifiers::empty());
    let Effect::Menu {
        id,
        workspace,
        request,
    } = app.drain_effects().pop().unwrap()
    else {
        panic!("missing menu command")
    };
    assert_eq!(request.arguments, ["delete", "exact:\"topic\""]);
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(
        app.drain_effects().is_empty(),
        "running menu must not submit duplicates"
    );
    app.action("ui.open_help", &toml::Table::new(), true);
    app.reply(Reply::Menu {
        id,
        workspace,
        request,
        result: Ok(Vec::new()),
    });
    assert!(matches!(app.overlay, Some(Overlay::Help(_))));
}

#[test]
fn startup_displays_recorded_history_and_quit_works_while_snapshot_is_pending() {
    let mut app = loaded();
    assert!(app.revisions.syncing());
    assert_eq!(app.current().unwrap().change, "one");
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    assert_eq!(app.current().unwrap().change, "two");
    key(&mut app, KeyCode::Char('q'), KeyModifiers::empty());
    assert!(
        app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Quit))
    );
}

#[test]
fn rebase_keyboard_flow_captures_source_and_submits_current_target() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let applied = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Execute { applied, .. } => Some(applied),
            _ => None,
        })
        .unwrap();
    assert_eq!(applied.request.command, "rebase");
    assert_eq!(
        applied.request.arguments,
        ["--revisions", "one", "--onto", "two"]
    );
    app.reply(Reply::Executed {
        abandon_checked: Vec::new(),
        workspace: app.revisions.workspace.clone(),
        applied,
        operation_generation: app.operation_generation,
        selection_generation: app.selection_generation,
        result: Ok(Vec::new()),
    });
    assert!(app.operation.is_none());
    assert!(app.revisions.loading);
}

#[test]
fn rebase_revision_source_ignores_late_highlights_from_another_source() {
    for (source, modifiers) in [('B', KeyModifiers::SHIFT), ('s', KeyModifiers::empty())] {
        let mut app = loaded();
        key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
        key(&mut app, KeyCode::Char(source), modifiers);
        let kind = app
            .drain_effects()
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Read {
                    kind: kind @ Read::Highlights(_),
                    ..
                } => Some(kind),
                _ => None,
            })
            .unwrap();
        key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
        app.reply(Reply::Read {
            kind,
            workspace: app.revisions.workspace.clone(),
            result: Ok(b"one\ntwo\n".to_vec()),
        });
        let Some(Operation::Rewrite(operation)) = &app.operation else {
            panic!("must still be in Rebase");
        };
        assert_eq!(operation.highlighted, ["one".to_owned()].into());
        key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
        key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert!(app.drain_effects().iter().any(|effect| {
            matches!(effect, Effect::Execute { applied, .. }
                if applied.request.command == "rebase"
                    && applied.request.arguments == ["--revisions", "one", "--onto", "two"])
        }));
    }
}

fn finish_details(app: &mut App, summary: &str) -> Read {
    if app.opening_details() && app.revisions.syncing() {
        app.reply(Reply::Snapshot {
            ticket: Ticket {
                workspace: app.revisions.workspace.clone(),
                generation: 1,
            },
            result: Ok("operation".into()),
            cancelled: false,
        });
        finish_history(app);
    }
    let kind = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Details { .. },
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind: kind.clone(),
        workspace: app.revisions.workspace.clone(),
        result: Ok(summary.as_bytes().to_vec()),
    });
    kind
}

#[test]
fn details_keyboard_filter_and_restore_keep_selection_and_use_literal_files() {
    let mut app = loaded();
    key(&mut app, KeyCode::Right, KeyModifiers::empty());
    finish_details(&mut app, "false;true $\nA one file.txt\nM src/[a]*.rs\n");
    key(&mut app, KeyCode::Char(' '), KeyModifiers::empty());
    key(&mut app, KeyCode::Char('/'), KeyModifiers::empty());
    app.event(Event::Paste("[a]".into()));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    let mut buffer = Buffer::empty(Rect::new(0, 0, 110, 24));
    app.render(&mut buffer).unwrap();
    let frame = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(frame.contains("restore the selected files"));
    assert!(frame.contains("conflict"));
    key(&mut app, KeyCode::Char('y'), KeyModifiers::empty());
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
    assert_eq!(applied.request.command, "restore");
    assert_eq!(
        applied.request.arguments,
        ["-c", "one", "file:\"one file.txt\""]
    );
    assert!(!applied.interactive);
    app.reply(Reply::Executed {
        abandon_checked,
        applied,
        workspace,
        operation_generation,
        selection_generation,
        result: Ok(Vec::new()),
    });
    let Some(Operation::Details(details)) = &app.operation else {
        panic!("missing details")
    };
    assert!(details.confirmation.is_none());
}

#[test]
fn details_ignore_old_replies_and_export_file_selection() {
    let mut app = loaded();
    key(&mut app, KeyCode::Right, KeyModifiers::empty());
    let old = finish_details(&mut app, "false $\nM a.txt\n");
    app.request_details();
    finish_details(&mut app, "false $\nM b.txt\n");
    app.reply(Reply::Read {
        kind: old,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"false $\nM stale.txt\n".to_vec()),
    });
    key(&mut app, KeyCode::Char(' '), KeyModifiers::empty());
    let mut state = crate::tui::selection::State::default();
    app.sync_selection_state(&mut state);
    assert_eq!(
        state.highlighted.as_ref().unwrap().file.as_deref(),
        Some("b.txt")
    );
    assert_eq!(state.checked[0].file.as_deref(), Some("b.txt"));
    key(&mut app, KeyCode::Char('p'), KeyModifiers::empty());
    let preview = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: Read::Preview(_),
                request,
                ..
            } => Some(request),
            _ => None,
        })
        .unwrap();
    assert!(preview.arguments.contains(&"file:\"b.txt\"".into()));
}

#[test]
fn details_scroll_keeps_current_file_visible_and_scopes_block_revision_keys() {
    let mut app = loaded();
    key(&mut app, KeyCode::Right, KeyModifiers::empty());
    let summary = format!(
        " $\n{}",
        (0..100)
            .map(|i| format!("M file-{i:03}.txt\n"))
            .collect::<String>()
    );
    finish_details(&mut app, &summary);
    for _ in 0..50 {
        key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    }
    assert_eq!(app.current().unwrap().change, "one");
    let mut buffer = Buffer::empty(Rect::new(0, 0, 80, 10));
    app.render(&mut buffer).unwrap();
    let frame = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(frame.contains("file-050.txt"));
    key(&mut app, KeyCode::Char('h'), KeyModifiers::empty());
    assert!(app.operation.is_none());
}

#[test]
fn help_filters_all_bindings_and_overlay_blocks_background_mouse() {
    let mut app = loaded();
    key(&mut app, KeyCode::F(1), KeyModifiers::empty());
    assert!(matches!(app.overlay, Some(Overlay::Help(_))));
    key(&mut app, KeyCode::Char('/'), KeyModifiers::empty());
    app.event(Event::Paste("split parallel".into()));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 24));
    app.render(&mut buffer).unwrap();
    let frame = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(frame.contains("Keybindings"));
    assert!(frame.contains("split parallel"));
    assert!(matches!(
        app.display.mouse(0, 0, MouseKind::Click),
        MouseResult::Blocked
    ));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.overlay.is_none());
    assert_eq!(app.current().unwrap().change, "one");
}

#[test]
fn evolog_restore_freezes_historical_source_and_tracks_destination() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('v'), KeyModifiers::empty());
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
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    let mut state = crate::tui::selection::State::default();
    app.sync_selection_state(&mut state);
    assert_eq!(
        state.highlighted.as_ref().unwrap().commit_id.as_deref(),
        Some("bbb")
    );
    assert_eq!(state.highlighted.as_ref().unwrap().change_id, None);
    key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 24));
    app.render(&mut buffer).unwrap();
    let frame = buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(frame.contains("restore from bbb into two"));
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let applied = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Execute { applied, .. } => Some(applied),
            _ => None,
        })
        .unwrap();
    assert_eq!(applied.request.command, "restore");
    assert_eq!(
        applied.request.arguments,
        ["--from", "bbb", "--into", "two", "--restore-descendants"]
    );
}

#[test]
fn oplog_selection_and_diff_use_operation_ids_and_closed_reads_are_ignored() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('o'), KeyModifiers::empty());
    let kind = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Oplog(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    let old = kind.clone();
    app.reply(Reply::Read { kind, workspace: app.revisions.workspace.clone(), result: Ok(b"@  abcdef012345 author\n|  newest\nO invalid\n\xe2\x97\x8b  012345abcdef author\n|  older\n".to_vec()) });
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    let mut state = crate::tui::selection::State::default();
    app.sync_selection_state(&mut state);
    assert_eq!(
        state.highlighted.unwrap().operation_id.as_deref(),
        Some("012345abcdef")
    );
    key(&mut app, KeyCode::Char('d'), KeyModifiers::empty());
    let request = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: Read::DiffLoaded { .. },
                request,
                ..
            } => Some(request),
            _ => None,
        })
        .unwrap();
    assert_eq!(request.arguments[1], "012345abcdef");
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    while !app.flash.is_empty() {
        app.flash.dismiss_oldest();
    }
    app.reply(Reply::Read {
        kind: old,
        workspace: app.revisions.workspace.clone(),
        result: Err("late failure".into()),
    });
    assert!(app.oplog.is_none());
    assert!(app.flash.is_empty());
}

#[test]
fn undo_confirmation_requires_loaded_context_and_cancel_never_executes() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('u'), KeyModifiers::empty());
    key(&mut app, KeyCode::Char('y'), KeyModifiers::empty());
    let effects = app.drain_effects();
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. }))
    );
    let kind = effects
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Confirmation(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"@  abcdef012345\n|  describe\n".to_vec()),
    });
    key(&mut app, KeyCode::Char('n'), KeyModifiers::empty());
    assert!(app.overlay.is_none());
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. }))
    );
    app.action("ui.open_redo", &toml::Table::new(), true);
    let kind = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Confirmation(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"@  abcdef012345\n|  undo\n".to_vec()),
    });
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(app.drain_effects().iter().any(|effect| matches!(effect, Effect::Execute { applied, .. } if applied.request.command == "redo")));
}

#[test]
fn escape_clears_selection_then_messages_then_expanded_status() {
    for cancel in ["revisions.cancel", "ui.cancel"] {
        let mut app = loaded();
        if cancel == "ui.cancel" {
            app.dispatcher = Dispatcher::new(vec![super::super::bindings::Binding {
                action: cancel.into(),
                scope: "ui".into(),
                key: super::super::bindings::Keys::One("esc".into()),
                ..Default::default()
            }])
            .unwrap();
        } else {
            app.toggle_selected();
            assert!(!app.revisions.checked.is_empty());
        }
        app.flash.message("first notification", true);
        app.flash.error("second notification");
        app.status_expanded = true;
        app.drain_effects();
        if cancel == "revisions.cancel" {
            key(&mut app, KeyCode::Esc, KeyModifiers::empty());
            assert!(app.revisions.checked.is_empty());
            assert!(!app.flash.is_empty());
            assert!(app.status_expanded);
        }

        key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert_eq!(app.flash.last_text(), Some("second notification"));
        assert!(app.status_expanded);
        key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert!(app.flash.is_empty(), "{cancel}");
        assert!(app.status_expanded);
        key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert!(!app.status_expanded, "{cancel}");
        key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert!(app.drain_effects().is_empty());
    }
}

#[test]
fn escape_closes_modal_before_background_notifications_and_help() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('u'), KeyModifiers::empty());
    assert!(matches!(app.overlay, Some(Overlay::Confirmation(_))));
    app.flash.message("notification behind modal", true);
    app.status_expanded = true;
    app.drain_effects();
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.overlay.is_none());
    assert!(!app.flash.is_empty());
    assert!(app.status_expanded);
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.flash.is_empty());
    assert!(app.status_expanded);
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(!app.status_expanded);
    assert!(app.drain_effects().is_empty());
}

#[test]
fn escape_closes_expanded_status_before_diff_and_annotation() {
    for annotation in [false, true] {
        let mut app = loaded();
        if annotation {
            app.annotation = Some(annotation::Review::new(1, "one".into()));
        } else {
            app.show_diff(b"diff output\n");
        }
        app.flash.message("notification behind view", true);
        app.status_expanded = true;
        app.drain_effects();
        key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert!(!app.status_expanded);
        assert!(app.diff.is_some() || app.annotation.is_some());
        assert!(!app.flash.is_empty());
        key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert!(app.diff.is_none() && app.annotation.is_none());
        assert!(!app.flash.is_empty());
        key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert!(app.flash.is_empty());
        assert!(app.drain_effects().is_empty());
    }
}

#[test]
fn expanded_status_is_bounded_and_closes_without_leaving_the_operation() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    let mut buffer = Buffer::empty(Rect::new(0, 0, 80, 12));
    app.render(&mut buffer).unwrap();
    key(&mut app, KeyCode::Char('?'), KeyModifiers::empty());
    app.render(&mut buffer).unwrap();
    assert!(app.status_expanded);
    assert!(
        buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .contains("full help")
    );
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(!app.status_expanded);
    assert!(app.operation.is_some());
    app.action("ui.open_oplog", &toml::Table::new(), true);
    app.render(&mut buffer).unwrap();
    key(&mut app, KeyCode::Char('?'), KeyModifiers::empty());
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(!app.status_expanded);
    assert!(app.oplog.is_some());
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert!(app.oplog.is_none());
}

#[test]
fn older_operation_queries_cannot_replace_current_target_highlights() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    app.read(
        Read::Highlights(0),
        backend::query("one", backend::CHANGE_IDS),
    );
    let first = app
        .drain_effects()
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Highlights(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .last()
        .unwrap();
    app.read(
        Read::Highlights(0),
        backend::query("two", backend::CHANGE_IDS),
    );
    let second = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Highlights(_),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    for (kind, text) in [(second, "two\n"), (first, "one\n")] {
        app.reply(Reply::Read {
            kind,
            workspace: app.revisions.workspace.clone(),
            result: Ok(text.as_bytes().to_vec()),
        });
    }
    assert!(
        matches!(&app.operation, Some(Operation::Rewrite(operation)) if operation.highlighted.contains("two") && !operation.highlighted.contains("one"))
    );
}

#[test]
fn inline_description_survives_background_refresh_and_failed_save() {
    let mut app = loaded();
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let kind = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::Description(..),
                ..
            } => Some(kind),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind,
        workspace: app.revisions.workspace.clone(),
        result: Ok(b"original\n".to_vec()),
    });
    app.event(Event::Paste("未保存草稿".into()));
    app.refresh(false);
    finish_history(&mut app);
    let Some(Operation::Describe(operation)) = &app.operation else {
        panic!("editor disappeared")
    };
    assert_eq!(operation.input.value(), "original\n未保存草稿");
    key(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    let applied = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Execute { applied, .. } => Some(applied),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        applied.request.input.as_deref(),
        Some("original\n未保存草稿".as_bytes())
    );
    app.reply(Reply::Executed {
        abandon_checked: Vec::new(),
        workspace: app.revisions.workspace.clone(),
        applied,
        operation_generation: app.operation_generation,
        selection_generation: app.selection_generation,
        result: Err("immutable".into()),
    });
    assert!(matches!(app.operation, Some(Operation::Describe(_))));
    assert_eq!(app.flash.last_text(), Some("immutable"));
}

#[test]
fn dirty_description_requires_its_existing_discard_confirmation() {
    let mut app = loaded();
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let generation = app.operation_generation;
    app.complete_read(
        Read::Description(generation, "one".into()),
        Ok(b"original".to_vec()),
    );
    app.event(Event::Paste(" draft".into()));
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    let Some(Operation::Describe(operation)) = &app.operation else {
        panic!("missing description")
    };
    assert!(operation.discard_confirmation);
    key(&mut app, KeyCode::Char('n'), KeyModifiers::empty());
    let Some(Operation::Describe(operation)) = &app.operation else {
        panic!("missing description")
    };
    assert!(!operation.discard_confirmation);
    key(&mut app, KeyCode::Esc, KeyModifiers::empty());
    key(&mut app, KeyCode::Char('y'), KeyModifiers::empty());
    assert!(app.operation.is_none());
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. }))
    );
}

#[test]
fn describe_confirmation_clamps_navigation_and_mouse_options_do_not_save() {
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;
    for discard in [false, true] {
        let mut app = loaded();
        key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        app.complete_read(
            Read::Description(app.operation_generation, "one".into()),
            Ok(b"original".to_vec()),
        );
        app.event(Event::Paste(" draft".into()));
        key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        for name in ["next", "next", "prev", "prev"] {
            app.action(
                &format!("revisions.inline_describe.confirmation.{name}"),
                &toml::Table::new(),
                true,
            );
            assert!(
                matches!(&app.operation, Some(Operation::Describe(operation))
                if operation.discard_selected == (name == "prev"))
            );
        }
        let area = Rect::new(0, 0, 100, 30);
        let mut buffer = Buffer::empty(area);
        app.render(&mut buffer).unwrap();
        let option = usize::from(!discard);
        let (x, y) = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .find(|&(x, y)| {
                let hit = app.display.mouse(x, y, MouseKind::Click);
                matches!(hit,
                    MouseResult::Message(MouseAction::DescribeConfirmation(index))
                        if index == option)
            })
            .expect("visible confirmation option");
        app.drain_effects();
        app.event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::empty(),
        }));
        if discard {
            assert!(app.operation.is_none());
        } else {
            assert!(
                matches!(&app.operation, Some(Operation::Describe(operation))
                if !operation.discard_confirmation && operation.input.value() == "original draft")
            );
        }
        assert!(
            !app.drain_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Execute { .. }))
        );
    }
}

#[test]
fn preview_discards_late_results_after_selection_changes_or_pane_closes() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('p'), KeyModifiers::empty());
    let first = app.preview_generation;
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    let second = app.preview_generation;
    assert!(second > first);
    app.complete_read(Read::Preview(second), Ok(b"second".to_vec()));
    app.complete_read(Read::Preview(first), Ok(b"stale".to_vec()));
    assert_eq!(app.preview.text.to_string(), "second");
    key(&mut app, KeyCode::Char('p'), KeyModifiers::empty());
    app.complete_read(Read::Preview(second), Err("late error".into()));
    assert!(app.flash.is_empty());
}

#[test]
fn frame_preserves_graph_colors_selection_elisions_and_reference_layout() {
    let mut app = loaded();
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    let line = |buffer: &Buffer, y| {
        (0..100)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    };
    assert_eq!(line(&buffer, 0), "revset: all()");
    assert_eq!(line(&buffer, 1), "@  one author aaa");
    assert_eq!(line(&buffer, 2), "│  first description");
    assert_eq!(buffer[(3, 1)].fg, Color::Magenta);
    assert_eq!(line(&buffer, 29), "Syncing working copy…");
    let selected_background = buffer[(30, 1)].bg;
    assert_ne!(selected_background, buffer[(30, 3)].bg);
    key(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    app.render(&mut buffer).unwrap();
    assert_eq!(buffer[(30, 3)].bg, selected_background);
    assert_ne!(buffer[(30, 5)].bg, selected_background);
    key(&mut app, KeyCode::Char('p'), KeyModifiers::empty());
    app.render(&mut buffer).unwrap();
    assert_eq!(buffer[(49, 1)].symbol(), "│");
    assert_eq!(app.preview.area, Rect::new(50, 1, 50, 28));
}

#[test]
fn revset_editing_consumes_revision_shortcuts_and_refreshes_only_on_apply() {
    let mut app = loaded();
    key(&mut app, KeyCode::Char('L'), KeyModifiers::SHIFT);
    key(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
    key(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
    app.event(Event::Paste("description(\"r j ".into()));
    key(&mut app, KeyCode::Char('q'), KeyModifiers::empty());
    app.event(Event::Paste("\")".into()));
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Quit))
    );
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(app.prompt.is_some());
    let (kind, workspace) = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read {
                kind: kind @ Read::RevsetValidation { .. },
                workspace,
                ..
            } => Some((kind, workspace)),
            _ => None,
        })
        .unwrap();
    app.reply(Reply::Read {
        kind,
        workspace,
        result: Ok(Vec::new()),
    });
    assert!(app.prompt.is_none());
    assert_eq!(app.revisions.revset, "description(\"r j q\")");
    assert!(app.revisions.loading);
}

#[test]
fn command_completion_keys_fill_input_and_enter_executes_it() {
    let mut app = app();
    app.open_command_prompt(PromptKind::Kk, "lo");
    app.event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
    assert_eq!(app.prompt.as_ref().unwrap().input.value(), "log");
    app.event(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(app.prompt.is_none());
    assert!(app.drain_effects().iter().any(|effect| matches!(effect,
        Effect::PromptCommand(command) if command.request.as_ref().is_some_and(|request| request.command == "log"))));
    app.open_command_prompt(PromptKind::Kk, "remote ");
    app.event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.prompt.is_none());
}

#[test]
fn command_completion_discards_stale_replies_and_completes_bookmarks() {
    let mut app = app();
    app.open_command_prompt(PromptKind::Kk, "log -r ma");
    let take_query = |app: &mut App| {
        app.drain_effects()
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Read {
                    kind: kind @ Read::CommandCompletion { .. },
                    request,
                    ..
                } => Some((kind, request)),
                _ => None,
            })
            .unwrap()
    };
    let (old, request) = take_query(&mut app);
    assert_eq!(request.arguments, ["log", "-r", "ma"]);
    app.prompt.as_mut().unwrap().input.set("bookmark delete fe");
    let (current, _) = take_query(&mut app);
    app.complete_read(old, Ok(b"main\n".to_vec()));
    app.complete_read(current.clone(), Ok(b"feature\tFeature work\n".to_vec()));
    app.event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
    assert_eq!(
        app.prompt.as_ref().unwrap().input.value(),
        "bookmark delete feature"
    );
    app.event(Event::Key(KeyEvent::new(
        KeyCode::BackTab,
        KeyModifiers::SHIFT,
    )));
    assert_eq!(
        app.prompt.as_ref().unwrap().input.value(),
        "bookmark delete feature"
    );

    app.open_command_prompt(PromptKind::Kk, "bookmark delete fe");
    app.complete_read(current, Ok(b"feature\n".to_vec()));
    app.event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
    assert_eq!(
        app.prompt.as_ref().unwrap().input.value(),
        "bookmark delete fe"
    );
}

#[test]
fn command_hints_render_and_survive_small_terminals() {
    let mut app = app();
    app.open_command_prompt(PromptKind::Kk, "remote ");
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(text.contains("Tab / Shift+Tab"));
    assert!(text.contains("add"));
    for (width, height) in [(20, 6), (1, 1)] {
        app.render(&mut Buffer::empty(Rect::new(0, 0, width, height)))
            .unwrap();
    }
}

#[test]
fn affected_changes_follow_command_output_and_workspace() {
    let mut app = app();
    let workspace = app.revisions.workspace.clone();
    app.record_affected_changes(
        &workspace,
        Some(
            "Absorbed changes into 2 revisions:\n  qpvuntsm abc123 first\n  rlvkpnrz def456 \
             second\nRebased 3 descendant commits.\n",
        ),
    );
    assert_eq!(app.affected_changes, ["qpvuntsm", "rlvkpnrz"]);
    app.record_affected_changes(std::path::Path::new("/stale"), Some(""));
    assert_eq!(app.affected_changes.len(), 2);
    app.record_affected_changes(&workspace, Some("Nothing changed."));
    assert!(app.affected_changes.is_empty());
    app.record_affected_changes(&workspace, Some("  qpvuntsm abc123 first"));
    app.record_affected_changes(&workspace, None);
    assert!(app.affected_changes.is_empty());
    app.record_affected_changes(&workspace, Some("  qpvuntsm abc123 first"));
    app.change_workspace("/another-repository".into());
    assert!(app.affected_changes.is_empty());
}

#[test]
fn navigation_after_abandon_stays_near_removed_revision() {
    for (code, expected) in [
        (KeyCode::Char('k'), 1),
        (KeyCode::Up, 1),
        (KeyCode::Down, 3),
    ] {
        let mut app = loaded();
        app.revisions.rows = (0..5)
            .map(|index| history::Revision {
                change_id: format!("change{index}"),
                commit_id: format!("commit{index}"),
                identity: Some((format!("fullchange{index}"), format!("fullcommit{index}"))),
                working_copy: index == 0,
                ..Default::default()
            })
            .collect();
        app.select(2);
        app.drain_effects();
        let applied = operations::Abandon::new(app.selected())
            .apply(false)
            .unwrap();
        app.execute(applied);
        let effect = app
            .drain_effects()
            .into_iter()
            .find(|effect| matches!(effect, Effect::Execute { .. }))
            .unwrap();
        let Effect::Execute {
            applied,
            abandon_checked,
            workspace,
            operation_generation,
            selection_generation,
        } = effect
        else {
            unreachable!()
        };
        app.reply(Reply::Executed {
            applied,
            abandon_checked,
            workspace,
            operation_generation,
            selection_generation,
            result: Ok(Vec::new()),
        });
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
        let mut rows = app.revisions.rows.clone();
        rows.remove(2);
        // Abandon can make another revision reuse the removed row's shortest IDs.
        rows[0].change_id = "change2".into();
        rows[0].commit_id = "commit2".into();
        app.revisions.start_stream(&ticket);
        assert!(app.history_batch(
            &ticket,
            history::stream::Batch {
                rows,
                has_more: false
            }
        ));
        assert_eq!(app.revisions.cursor, 2);
        key(&mut app, code, KeyModifiers::NONE);
        assert_eq!(app.revisions.cursor, expected);
    }
}

#[test]
fn abandon_completion_clears_only_captured_checks_on_success() {
    for outcome in ["success", "failure", "workspace"] {
        let mut app = loaded();
        app.revisions.checked.insert("old1".into(), "one".into());
        app.revisions.checked.insert("old2".into(), "two".into());
        let applied = operations::Abandon::new(app.selected())
            .apply(false)
            .unwrap();
        app.execute(applied);
        let effect = app
            .drain_effects()
            .into_iter()
            .find(|effect| matches!(effect, Effect::Execute { .. }))
            .unwrap();
        let Effect::Execute {
            applied,
            abandon_checked,
            workspace,
            operation_generation,
            selection_generation,
        } = effect
        else {
            unreachable!()
        };
        assert_eq!(abandon_checked.len(), 2);
        app.revisions.checked.insert("new".into(), "three".into());
        if outcome == "workspace" {
            app.change_workspace("/another-repository".into());
            app.revisions.checked.insert("old1".into(), "one".into());
        }
        app.reply(Reply::Executed {
            applied,
            abandon_checked,
            workspace,
            operation_generation,
            selection_generation,
            result: if outcome == "failure" {
                Err("failed".into())
            } else {
                Ok(Vec::new())
            },
        });
        if outcome == "success" {
            assert_eq!(app.revisions.checked.len(), 1);
            assert_eq!(
                app.revisions.checked.get("new").map(String::as_str),
                Some("three")
            );
            // A future graph may reuse old short IDs; no old check can follow it.
            assert!(!app.revisions.checked.contains_key("old1"));
            assert!(!app.revisions.checked.contains_key("old2"));
        } else {
            assert!(app.revisions.checked.contains_key("old1"));
        }
    }
}

#[test]
fn cancelling_abandon_preserves_checks() {
    let mut app = loaded();
    app.revisions.checked.insert("old".into(), "one".into());
    app.start_operation(Operation::Abandon(operations::Abandon::new(app.selected())));
    app.close_operation();
    assert_eq!(
        app.revisions.checked.get("old").map(String::as_str),
        Some("one")
    );
}

#[test]
fn bookmark_failure_confirmation_preserves_request_and_input() {
    let error = "\x1b[31mError: \x1b[0mRefusing to move bookmark backwards or sideways: \
                 topic\nHint: Use --allow-backwards to allow it.";
    for subcommand in ["set", "move"] {
        for cancel in [KeyCode::Enter, KeyCode::Esc] {
            let mut app = loaded();
            app.drain_effects();
            let mut input = bookmarks::Set::new(app.current().unwrap(), "topic");
            input.input.set("topic");
            app.start_operation(Operation::SetBookmark(input));
            let request =
                Request::new("bookmark", [subcommand, "-r", "one", "--", "topic;quote\""]);
            assert!(app.command_failed(&request, error));
            key(&mut app, cancel, KeyModifiers::empty());
            assert!(app.overlay.is_none());
            assert!(app.drain_effects().is_empty());
            let Some(Operation::SetBookmark(input)) = &app.operation else {
                panic!("bookmark input was lost");
            };
            assert_eq!(input.input.value(), "topic");
            app.command_failed(&request, error);
            let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
            app.render(&mut buffer).unwrap();
            let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert!(text.contains("Bookmark move failed"));
            assert!(text.contains("Add --allow-backwards and retry?"));
            key(&mut app, KeyCode::Down, KeyModifiers::empty());
            key(&mut app, KeyCode::Enter, KeyModifiers::empty());
            let effects = app.drain_effects();
            let requests: Vec<_> = effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::Execute { applied, .. } => Some(&applied.request),
                    _ => None,
                })
                .collect();
            let expected = Request::new(
                "bookmark",
                [
                    subcommand,
                    "-r",
                    "one",
                    "--allow-backwards",
                    "--",
                    "topic;quote\"",
                ],
            );
            assert_eq!(requests, [&expected]);
            assert!(app.overlay.is_none());
        }
    }
}

#[test]
fn bookmark_failure_limits_overrides_and_rejects_stale_workspace() {
    let mut app = loaded();
    app.drain_effects();
    let error = "Error: Refusing to move bookmark backwards or sideways: topic";
    for flag in ["--allow-backwards", "-B"] {
        let request = Request::new("bookmark", ["set", flag, "topic"]);
        assert!(app.command_failed(&request, error));
        let Some(Overlay::Choose(dialog)) = &app.overlay else {
            panic!("missing error dialog");
        };
        assert_eq!(dialog.options, ["Close"]);
        assert!(dialog.command_failure.as_ref().unwrap().retry.is_none());
        app.finish_overlay(None);
    }
    for (request, message) in [
        (
            Request::new("bookmark", ["set", "topic"]),
            "Error: revision does not exist",
        ),
        (Request::new("bookmark", ["delete", "topic"]), error),
        (Request::new("new", ["topic"]), error),
    ] {
        assert!(!app.command_failed(&request, message));
        assert!(app.overlay.is_none());
    }
    app.command_failed(&Request::new("bookmark", ["set", "topic"]), error);
    app.revisions.workspace = "/another-repository".into();
    app.finish_overlay(Some("Allow backwards or sideways move and retry".into()));
    assert!(app.drain_effects().is_empty());
}

#[test]
fn push_failure_requires_confirmation_and_preserves_request() {
    let mut app = loaded();
    app.drain_effects();
    let request = Request::new(
        "push",
        ["--remote", "backup", "--bookmark", "exact:\"topic\""],
    );
    let error = "\x1b[31mError: \x1b[0mWon't push commit abc123 since it has no \
                 description\nHint: Rejected commit: abc123";
    app.command_failed(&request, error);
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(app.overlay.is_none());
    assert!(app.drain_effects().is_empty());
    app.command_failed(&request, error);
    key(&mut app, KeyCode::Down, KeyModifiers::empty());
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    let effects = app.drain_effects();
    let requests: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Execute { applied, .. } => Some(&applied.request),
            _ => None,
        })
        .collect();
    assert_eq!(
        requests,
        vec![&request.clone().arg("--allow-empty-description")]
    );
    key(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. }))
    );
}

#[test]
fn push_failure_does_not_offer_unrelated_or_repeated_overrides() {
    let mut app = loaded();
    for (request, error) in [
        (
            Request::new("push", ["--remote", "origin"]),
            "Error: authentication failed",
        ),
        (
            Request::new("push", ["--remote", "origin"]),
            "Error: Won't push commit abc since it has no description and has conflicts",
        ),
        (
            Request::new("push", ["--allow-empty-description"]),
            "Error: Won't push commit abc since it has no description",
        ),
    ] {
        app.command_failed(&request, error);
        let Some(Overlay::Choose(dialog)) = &app.overlay else {
            panic!("missing failure dialog")
        };
        assert_eq!(dialog.options, ["Close"]);
        assert!(dialog.command_failure.as_ref().unwrap().retry.is_none());
    }
    app.drain_effects();
    app.command_failed(
        &Request::new("push", ["--remote", "origin"]),
        "Error: Won't push commit abc since it has no description",
    );
    app.revisions.workspace = "/another-repository".into();
    app.finish_overlay(Some("Allow empty descriptions and retry".into()));
    assert!(app.drain_effects().is_empty());
}

#[test]
fn command_failure_routes_all_entries_and_renders_mouse_retry() {
    for (request, error, title, label, flag) in [
        (
            Request::new("push", ["--bookmark", "topic"]),
            "Error: Won't push commit abc since it has no description",
            "Push failed",
            "Allow empty descriptions and retry",
            "--allow-empty-description",
        ),
        (
            Request::new("bookmark", ["set", "-r", "one", "topic"]),
            "Error: Refusing to move bookmark backwards or sideways: topic",
            "Bookmark move failed",
            "Allow backwards or sideways move and retry",
            "--allow-backwards",
        ),
        (
            Request::new("bookmark", ["move", "--to", "one", "topic"]),
            "Error: Refusing to move bookmark backwards or sideways: topic",
            "Bookmark move failed",
            "Allow backwards or sideways move and retry",
            "--allow-backwards",
        ),
    ] {
        for entry in 0..3 {
            let mut app = loaded();
            app.drain_effects();
            let request = request.clone();
            let workspace = app.revisions.workspace.clone();
            let error = error.to_owned();
            let reply = match entry {
                0 => Reply::Menu {
                    id: 9,
                    workspace,
                    request,
                    result: Err(error),
                },
                1 => Reply::PromptCommand {
                    command: PromptCommand {
                        kind: PromptKind::Kk,
                        line: request.display(),
                        request: Some(request),
                        environment: Default::default(),
                        workspace,
                        generation: app.prompt_generation,
                    },
                    result: Err(error),
                },
                _ => Reply::Executed {
                    workspace,
                    applied: Applied {
                        request,
                        interactive: false,
                        select: None,
                        display_diff: false,
                        keep_operation: false,
                        on_success: None,
                    },
                    abandon_checked: Vec::new(),
                    operation_generation: app.operation_generation,
                    selection_generation: app.selection_generation,
                    result: Err(error),
                },
            };
            app.flash.error(error_for_push_test());
            app.complete_reply(reply, false);
            let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
            app.render(&mut buffer).unwrap();
            let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert!(text.contains(title));
            assert!(text.contains(label));
            assert!(app.prompt.is_none());
            app.drain_effects();
            let outcome = app
                .overlay
                .as_mut()
                .unwrap()
                .mouse(overlay::Hit::Choice(1), 0);
            app.overlay_outcome(outcome);
            assert!(app.drain_effects().iter().any(|effect| {
                matches!(effect, Effect::Execute { applied, .. }
                    if applied.request.arguments.iter().any(|arg| arg == flag))
            }));
        }
    }
}

fn error_for_push_test() -> String {
    "Error: Won't push commit abc since it has no description\nHint: rejected commit".into()
}

#[test]
fn write_busy_discards_input_but_accepts_resize() {
    let mut app = loaded();
    app.drain_effects();
    app.write_busy = true;
    let cursor = app.revisions.cursor;
    app.event(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    app.event(Event::Key(KeyEvent::new(
        KeyCode::Char('q'),
        KeyModifiers::NONE,
    )));
    app.event(Event::Paste("queued input".into()));
    assert_eq!(app.revisions.cursor, cursor);
    assert!(app.drain_effects().is_empty());
    app.event(Event::Resize(101, 37));
    assert_eq!(app.size.width, 101);
    assert_eq!(app.size.height, 37);
}

#[test]
fn write_refresh_failure_marks_retained_data_and_allows_recovery() {
    let mut app = loaded();
    app.drain_effects();
    app.write_busy = true;
    let original = app.revisions.rows.clone();
    let ticket = app.revisions.request_recorded_with_minimum(0);
    app.reply(Reply::Read {
        kind: Read::History(ticket),
        workspace: app.revisions.workspace.clone(),
        result: Err("refresh unavailable".into()),
    });
    assert!(app.refresh_failed);
    assert_eq!(app.revisions.rows, original);
    assert!(app.revisions.error.is_some());
    app.write_busy = false;
    app.event(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(app.revisions.cursor, 1);
}

#[test]
fn evolog_split_is_native_and_stops_after_duplicate_failure() {
    let mut app = loaded();
    let mut evolution = history::Evolution::new(app.current().unwrap());
    evolution.rows = history::parse_log(LOG.as_bytes()).unwrap();
    evolution.cursor = 1;
    app.operation = Some(Operation::Evolution(evolution));
    app.drain_effects();
    assert!(app.action("revisions.evolog.split", &toml::Table::new(), false));
    let effect = app
        .drain_effects()
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Execute {
                applied,
                workspace,
                operation_generation,
                selection_generation,
                ..
            } => Some((
                applied,
                workspace,
                operation_generation,
                selection_generation,
            )),
            _ => None,
        })
        .unwrap();
    assert_eq!(effect.0.request.command, "duplicate");
    let restore = effect.0.on_success.as_ref().unwrap();
    assert_eq!(restore.request.command, "restore");
    assert!(restore.request.arguments.iter().any(|arg| arg == "bbb"));
    app.reply(Reply::Executed {
        applied: effect.0,
        workspace: effect.1,
        operation_generation: effect.2,
        selection_generation: effect.3,
        abandon_checked: Vec::new(),
        result: Err("duplicate failed".into()),
    });
    assert!(
        !app.drain_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Execute { .. }))
    );
}

#[test]
fn evolog_split_rejects_current_commit_without_writes() {
    let mut app = loaded();
    let mut evolution = history::Evolution::new(app.current().unwrap());
    evolution.rows = history::parse_log(LOG.as_bytes()).unwrap();
    evolution.revision.commit = evolution.rows[0].commit_id.clone();
    app.operation = Some(Operation::Evolution(evolution));
    app.drain_effects();
    app.action("revisions.evolog.split", &toml::Table::new(), false);
    assert!(app.drain_effects().is_empty());
    assert!(
        app.flash
            .last_text()
            .unwrap()
            .contains("hidden evolog commit")
    );
}

#[test]
fn default_selection_toggles_then_requests_parent() {
    let mut app = loaded();
    let current = app.current().unwrap();
    app.drain_effects();
    app.action("revisions.toggle_select", &toml::Table::new(), false);
    assert!(app.revisions.checked.contains_key(&current.commit));
    assert!(app.drain_effects().iter().any(|effect| matches!(
        effect,
        Effect::Read {
            kind: Read::Navigate { .. },
            ..
        }
    )));
}

#[test]
fn bookmark_track_offers_only_remote_targets_at_the_cursor() {
    let mut app = loaded();
    app.revisions.rows[0].identity = Some(("full-change".into(), "full-commit".into()));
    key(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);

    for effect in app.drain_effects() {
        let Effect::Read {
            kind: kind @ Read::Menu { kind: read, .. },
            workspace,
            request,
        } = effect
        else {
            continue;
        };

        let data = match read {
            crate::tui::menu::Read::Bookmarks => {
                assert_eq!(
                    request,
                    bookmarks::at_commit_or_local_conflicts("full-commit")
                );
                concat!(
                    "\"feature*\"\t\"origin\"\ttrue\tfalse\tfalse\tfalse\t\"aaa\"\t",
                    "[\"full-commit\"]\n",
                    "\"feature*\"\t\"backup\"\ttrue\tfalse\tfalse\tfalse\t\"aaa\"\t",
                    "[\"aaa-other\"]\n",
                    "\"elsewhere\"\t\"origin\"\ttrue\tfalse\tfalse\tfalse\t\"bbb\"\t",
                    "[\"other\"]\n",
                )
            }
            crate::tui::menu::Read::LocalBookmarks => {
                assert_eq!(
                    request,
                    bookmarks::list(Some(r#"commit_id("full-commit")"#), false)
                );
                ""
            }
            crate::tui::menu::Read::Remotes => "origin https://example.invalid/repo\n",
            _ => panic!("unexpected bookmark menu read"),
        };
        app.reply(Reply::Read {
            kind,
            workspace,
            result: Ok(data.as_bytes().to_vec()),
        });
    }

    key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
    assert!(matches!(app.overlay, Some(Overlay::Menu(_))));
    assert!(app.operation.is_none());
    key(&mut app, KeyCode::Char('t'), KeyModifiers::NONE);
    assert!(app.drain_effects().is_empty());
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 30));
    app.render(&mut buffer).unwrap();
    let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
    assert!(text.contains("track 'feature*@origin'"));
    assert!(!text.contains("feature*@backup"));
    assert!(!text.contains("elsewhere@origin"));
    assert!(!text.contains("Remotes:"));

    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.drain_effects().iter().any(|effect| matches!(
        effect,
        Effect::Menu { request, .. }
            if request.arguments == ["track", "exact:\"feature*\"", "--remote", "exact:\"origin\""]
    )));
}

#[test]
fn bookmark_menu_resolves_conflicts_at_the_opening_commit() {
    let mut app = loaded();
    app.revisions.rows[0].identity = Some(("full-change".into(), "full-commit".into()));
    key(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);

    let Some(Overlay::Menu(menu)) = &mut app.overlay else {
        panic!("expected bookmark menu");
    };
    menu.loaded(
        crate::tui::menu::Read::Bookmarks,
        concat!(
            "\"regular\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"full\"\t[\"full-commit\"]\n",
            "\"other\"\t\".\"\ttrue\tfalse\ttrue\tfalse\t\"\"\t[\"side\",\"older\"]\n",
            "\"trunk\"\t\".\"\ttrue\tfalse\ttrue\tfalse\t\"\"\t[\"full-commit\",\"older\"]\n",
            "\"trunk\"\t\"origin\"\ttrue\ttrue\tfalse\tfalse\t\"full\"\t[\"full-commit\"]\n",
            "\"backup\"\t\".\"\ttrue\tfalse\ttrue\tfalse\t\"\"\t[\"side\",\"older\"]\n",
            "\"backup\"\t\"origin\"\ttrue\tfalse\tfalse\tfalse\t\"full\"\t[\"full-commit\"]\n",
        ),
    );
    app.drain_effects();

    key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
    assert!(app.drain_effects().is_empty());
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.drain_effects().is_empty());
    key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.operation.is_none());
    assert!(app.drain_effects().iter().any(|effect| matches!(
        effect,
        Effect::Menu { request, .. }
            if request == &bookmarks::move_to("full-commit", "trunk", false)
    )));
}

#[test]
fn bookmark_menu_moves_the_highlighted_local_bookmark_after_target_selection() {
    for confirm in [false, true] {
        let mut app = loaded();
        key(&mut app, KeyCode::Char('b'), KeyModifiers::NONE);
        let Some(Overlay::Menu(menu)) = &mut app.overlay else {
            panic!("expected bookmark menu");
        };
        menu.loaded(
            crate::tui::menu::Read::Bookmarks,
            concat!(
                "\"first\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"aaa\"\n",
                "\"topic*\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"aaa\"\n",
                "\"elsewhere\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"bbb\"\n",
            ),
        );
        key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
        key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, Some(Overlay::Menu(_))));
        assert!(app.operation.is_none());
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
        assert!(
            matches!(&app.operation, Some(Operation::BookmarkTarget(target))
            if target.name.as_deref() == Some("topic*") && target.revision.change == "one")
        );
        key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert!(
            !app.drain_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Execute { .. } | Effect::Menu { .. }))
        );
        key(
            &mut app,
            if confirm {
                KeyCode::Enter
            } else {
                KeyCode::Esc
            },
            KeyModifiers::NONE,
        );
        let writes: Vec<_> = app
            .drain_effects()
            .into_iter()
            .filter_map(|effect| match effect {
                Effect::Execute { applied, .. } => Some(applied.request),
                Effect::Menu { request, .. } => Some(request),
                _ => None,
            })
            .collect();
        if confirm {
            assert_eq!(writes, [bookmarks::move_to("two", "topic*", false)]);
        } else {
            assert!(writes.is_empty());
            assert!(app.operation.is_none());
        }
    }
}
