use super::*;

#[test]
fn bookmark_menu_keeps_text_and_description_colors_with_cli_colors() {
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;

    use crate::tui::config::ConfigPaths;
    use crate::tui::config::Configuration;

    let config = Configuration::embedded(ConfigPaths {
        directory: None,
        overrides_repository: false,
        history: Default::default(),
    })
    .unwrap();
    let cli: toml::Table = toml::from_str(include_str!("../../config/colors.toml")).unwrap();
    for dark in [false, true] {
        let theme = Theme::resolve(&config, dark, cli["colors"].as_table().unwrap()).unwrap();
        let mut menu = Menu::new(
            1,
            Revision {
                change: "current".into(),
                commit: "abc123".into(),
            },
        );
        menu.items = ["first", "second"]
            .into_iter()
            .map(|name| Item {
                title: format!("delete {name}"),
                category: Category::Delete,
                request: Some(Request::new("bookmark", ["delete", name])),
                shortcut: "d",
                description: format!("description {name}"),
            })
            .collect();
        menu.visible = vec![0, 1];
        let area = Rect::new(0, 0, 100, 30);
        let mut display = Display::default();
        menu.render(&mut display, area, &theme, |hit| hit);
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        for (text, expected) in [
            ("delete first", Color::Cyan),
            ("delete second", Color::Reset),
            (
                "description first",
                if dark { Color::Gray } else { Color::DarkGray },
            ),
            ("description second", Color::DarkGray),
        ] {
            let (x, y) = (0..area.height)
                .find_map(|y| {
                    let line: String = (0..area.width).map(|x| buffer[(x, y)].symbol()).collect();
                    line.find(text).map(|x| (x as u16, y))
                })
                .unwrap();
            assert_eq!(buffer[(x, y)].fg, expected, "{text}, dark={dark}");
            if expected != Color::Reset {
                assert_ne!(buffer[(x, y)].fg, buffer[(x, y)].bg, "{text}, dark={dark}");
            }
        }
    }
}

#[test]
#[ignore = "requires KK_TEST_BINARY pointing to a built kk executable"]
fn conflicted_bookmark_is_visible_and_movable_across_branches() {
    for target in ["A", "C"] {
        resolve_conflicted_bookmark_at(target);
    }
}

fn resolve_conflicted_bookmark_at(target: &str) {
    let binary = std::env::var_os("KK_TEST_BINARY").unwrap();
    let temporary_root = std::env::var_os("TEMP_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let directory = tempfile::tempdir_in(&temporary_root).unwrap();
    let run = |command: &str, args: &[std::ffi::OsString]| {
        let output = std::process::Command::new(&binary)
            .current_dir(directory.path())
            .args([
                "--config",
                "user.name=Test",
                "--config",
                "user.email=test@example.com",
            ])
            .arg(command)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let command = |command: &str, args: &[&str]| {
        run(
            command,
            &args
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>(),
        )
    };
    command("init", &["."]);
    command("new", &["root()", "-mA"]);
    command("new", &["root()", "-mB"]);
    command("new", &["root()", "-mC"]);
    command("bookmark", &["create", "unrelated", "-r", "subject(A)"]);
    let origin = tempfile::tempdir_in(&temporary_root).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(origin.path())
            .status()
            .unwrap()
            .success()
    );
    command(
        "remote",
        &["add", "origin", origin.path().to_str().unwrap()],
    );
    let base_op = command("op", &["log", "--no-graph", "-n1", "-T", "id"]);
    command("bookmark", &["create", "topic", "-r", "subject(A)"]);
    command("push", &["--remote", "origin", "--bookmark", "topic"]);
    command(
        "bookmark",
        &[
            "create",
            "topic",
            "-r",
            "subject(B)",
            &format!("--at-op={base_op}"),
        ],
    );
    command("log", &["--no-graph", "-r", "@"]);
    assert_eq!(
        command("bookmark", &["list", "-r", "::@ | @::", "-T", "name"]),
        ""
    );
    let target_revset = if target == "A" {
        "topic@origin".to_owned()
    } else {
        format!("subject({target})")
    };
    let mut menu = Menu::new(
        1,
        Revision {
            change: target_revset.clone(),
            commit: command(
                "log",
                &["--no-graph", "-r", &target_revset, "-T", "commit_id"],
            ),
        },
    );
    let mut pane = crate::tui::bookmark_pane::Pane::new();
    let (_, request) = pane.request();
    pane.load(&run(&request.command, &request.arguments));
    pane.select_target("topic");
    assert_eq!(pane.selected().unwrap().name, "topic");
    assert!(pane.selected().unwrap().conflict);
    for (kind, request) in menu.requests() {
        let output = run(&request.command, &request.arguments);
        menu.loaded(kind, &output);
    }
    assert_eq!(menu.action("bookmarks.bookmark_move"), Outcome::Changed);
    assert_eq!(menu.action("ui.cancel"), Outcome::Changed);
    assert_eq!(
        command(
            "bookmark",
            &["list", "topic", "-T", "if(!remote, conflict)"]
        ),
        "true"
    );

    assert_eq!(menu.action("bookmarks.bookmark_move"), Outcome::Changed);
    assert_eq!(
        menu.items[menu.visible[menu.cursor]].display_title(),
        "move conflicted 'topic' here"
    );
    let Outcome::ExecuteMenu { request, .. } = menu.action("bookmarks.apply") else {
        panic!("expected direct bookmark resolution");
    };
    run(&request.command, &request.arguments);
    assert_eq!(
        command(
            "log",
            &["--no-graph", "-r", "unrelated", "-T", "description"]
        ),
        "A\n"
    );
    assert_eq!(
        command(
            "bookmark",
            &["list", "topic", "-T", "if(!remote, conflict)"]
        ),
        "false"
    );
    assert_eq!(
        command("log", &["--no-graph", "-r", "topic", "-T", "description"]),
        format!("{target}\n")
    );
    command("new", &[&target_revset, "-mNext"]);
    command("bookmark", &["create", "round-trip", "-r", &target_revset]);
    for (destination, title) in [
        ("subject(Next)", "move 'round-trip' here"),
        (target_revset.as_str(), "move 'round-trip' backwards here"),
    ] {
        let commit = command("log", &["--no-graph", "-r", destination, "-T", "commit_id"]);
        let mut menu = Menu::new(
            2,
            Revision {
                change: destination.into(),
                commit: commit.clone(),
            },
        );
        for (kind, request) in menu.requests() {
            menu.loaded(kind, &run(&request.command, &request.arguments));
        }
        menu.action("bookmarks.bookmark_move");
        let index = menu
            .visible
            .iter()
            .position(|&i| menu.items[i].display_title() == title)
            .unwrap();
        let Outcome::ExecuteMenu { request, .. } = menu.apply_index(index) else {
            panic!("expected direct move");
        };
        run(&request.command, &request.arguments);
        assert_eq!(
            command(
                "log",
                &["--no-graph", "-r", "round-trip", "-T", "commit_id"]
            ),
            commit
        );
    }
}

#[test]
fn menu_layouts_support_blending_and_narrow_windows() {
    #[derive(serde::Deserialize)]
    struct Fixture {
        width: u16,
        height: u16,
        theme: String,
        filter: String,
        expected: String,
    }
    for (git, source) in [
        (true, include_str!("../assets/git-menu.json")),
        (false, include_str!("../assets/bookmark-menu.json")),
    ] {
        let fixtures: Vec<Fixture> = serde_json::from_str(source).unwrap();
        for fixture in fixtures {
            let mut theme = Theme::parse(&fixture.theme, true).unwrap();
            theme.background_blend = 0.4;
            theme.terminal.background = Some(crate::tui::theme::colors::Rgb([16; 3]));
            let revision = Revision {
                change: String::new(),
                commit: String::new(),
            };
            let mut menu = if git {
                Menu::new_git(1, revision, Vec::new())
            } else {
                Menu::new(1, revision)
            };
            menu.remotes = vec!["local".into(), "origin".into()];
            menu.remote = 1;
            menu.ensure_visible = false;
            menu.items = [
                (
                    "first operation",
                    "first description with longer words",
                    "a",
                ),
                ("second operation", "second description", "b"),
            ]
            .into_iter()
            .map(|(title, description, shortcut)| Item {
                title: title.into(),
                category: Category::Push,
                request: Some(Request::new("log", [] as [&str; 0])),
                shortcut,
                description: description.into(),
            })
            .collect();
            menu.visible = vec![0, 1];
            if fixture.filter == "category" {
                menu.category = Some(if git { Category::Push } else { Category::Move });
            }
            if fixture.filter == "editing" {
                menu.editing = true;
                menu.input.set("operation");
            }
            let area = Rect::new(0, 0, fixture.width, fixture.height);
            let mut display = Display::default();
            menu.render(&mut display, area, &theme, |_| ());
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            display.render(&mut buffer).unwrap();
            if git {
                crate::tui::render::assert_reference(
                    &buffer,
                    &fixture.expected,
                    &format!(
                        "width={} height={} filter={}",
                        fixture.width, fixture.height, fixture.filter
                    ),
                );
            } else {
                let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
                assert!(text.contains("Bookmark Operation"));
                assert!(!text.contains("Remotes:"));
            }
        }
    }
}

#[test]
fn bookmark_operations_use_each_refs_current_targets() {
    let mut menu = Menu::new(
        1,
        Revision {
            change: "change".into(),
            commit: "current".into(),
        },
    );
    menu.loaded(
        Read::Bookmarks,
        concat!(
            "\"split\"\t\".\"\ttrue\tfalse\ttrue\tfalse\t\"\"\t[\"other\",\"current\"]\n",
            "\"split\"\t\"origin\"\ttrue\ttrue\tfalse\tfalse\t\"other\"\t[\"other\"]\n",
            "\"split\"\t\"backup\"\ttrue\ttrue\tfalse\tfalse\t\"cur\"\t[\"current\"]\n",
            "\"remote-only\"\t\"origin\"\ttrue\tfalse\tfalse\tfalse\t\"cur\"\t[\"current\"]\n",
            "\"elsewhere\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"other\"\t[\"other\"]\n",
        ),
    );
    menu.loaded(
        Read::Movable,
        concat!(
            "\"elsewhere\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"other\"\n",
            "\"elsewhere\"\t\"origin\"\ttrue\ttrue\tfalse\ttrue\t\"newer\"\n",
        ),
    );
    let titles = |menu: &Menu| {
        menu.visible
            .iter()
            .map(|index| menu.items[*index].display_title().into_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        titles(&menu),
        [
            "move conflicted 'split' here",
            "move 'split'",
            "delete 'split'",
            "track 'remote-only@origin'",
            "untrack 'split@backup'",
            "forget 'remote-only'",
            "forget 'split'",
            "move 'elsewhere' here",
            "delete 'elsewhere'",
            "untrack 'split@origin'",
            "forget 'elsewhere'",
        ]
    );

    menu.cursor = 3;
    assert_eq!(menu.action("bookmarks.bookmark_move"), Outcome::Changed);
    assert_eq!(
        titles(&menu),
        [
            "move conflicted 'split' here",
            "move 'split'",
            "move 'elsewhere' here"
        ]
    );
    assert_eq!(menu.action("bookmarks.bookmark_move"), Outcome::Changed);
    menu.action("bookmarks.move_down");
    assert_eq!(
        menu.action("bookmarks.apply"),
        Outcome::MoveBookmark("split".into())
    );
}

#[test]
fn local_bookmark_tracking_requires_a_configured_remote_without_a_branch() {
    let mut menu = Menu::new(
        1,
        Revision {
            change: "change".into(),
            commit: "current".into(),
        },
    );
    menu.loaded(
        Read::Bookmarks,
        concat!(
            "\"feature*\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"cur\"\t[\"current\"]\n",
            "\"feature*\"\t\"backup\"\ttrue\tfalse\tfalse\tfalse\t\"other\"\t[\"other\"]\n",
            "\"feature*\"\t\"upstream\"\tfalse\ttrue\tfalse\tfalse\t\"\"\t[]\n",
            "\"elsewhere\"\t\".\"\ttrue\tfalse\tfalse\tfalse\t\"other\"\t[\"other\"]\n",
        ),
    );

    menu.action("bookmarks.bookmark_track");
    assert_eq!(menu.items[menu.visible[0]].title, "track 'feature*@backup'");
    menu.loaded(
        Read::Remotes,
        "origin url\nbackup url\nupstream url\n\"镜像\" url\n",
    );
    let titles = menu
        .visible
        .iter()
        .map(|&index| menu.items[index].title.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        titles,
        [
            "track 'feature*@origin'",
            "track 'feature*@镜像'",
            "track 'elsewhere@origin'",
            "track 'feature*@backup'"
        ]
    );

    menu.action("bookmarks.bookmark_untrack");
    assert_eq!(menu.visible.len(), 1);
    assert_eq!(
        menu.items[menu.visible[0]].title,
        "untrack 'feature*@upstream'"
    );
    let Outcome::ExecuteMenu { request, .. } = menu.action("bookmarks.apply") else {
        panic!("Untrack must submit a command");
    };
    assert_eq!(request.command, "bookmark");
    assert_eq!(
        request.arguments,
        [
            "untrack",
            "exact:\"feature*\"",
            "--remote",
            "exact:\"upstream\""
        ]
    );
}

#[test]
#[ignore = "requires KK_TEST_BINARY pointing to a built kk executable"]
fn tracks_remote_and_local_bookmarks_at_the_current_commit() {
    use std::process::Command;

    let binary = std::env::var_os("KK_TEST_BINARY").unwrap();
    let temporary_root = std::env::var_os("TEMP_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let directory = tempfile::tempdir_in(temporary_root).unwrap();
    let source = directory.path().join("source");
    std::fs::create_dir(&source).unwrap();

    let run = |command: &mut Command| {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let git = |args: &[&str]| {
        run(Command::new("git")
            .current_dir(&source)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args))
    };
    git(&["init", "-b", "main"]);
    git(&["commit", "--allow-empty", "-m", "base"]);
    git(&["branch", "elsewhere"]);
    git(&["switch", "-c", "topic"]);
    git(&["commit", "--allow-empty", "-m", "topic"]);
    git(&["switch", "main"]);

    let kk = |directory: &std::path::Path, request: &Request| {
        run(Command::new(&binary)
            .current_dir(directory)
            .args([
                "--config",
                "user.name=Test",
                "--config",
                "user.email=test@example.com",
            ])
            .arg(&request.command)
            .args(&request.arguments))
    };
    kk(directory.path(), &Request::new("clone", ["source", "work"]));
    let work = directory.path().join("work");
    let commit = kk(&work, &backend::query("topic@origin", "commit_id"));
    let mut menu = Menu::new(
        1,
        Revision {
            change: "topic@origin".into(),
            commit,
        },
    );
    for (kind, request) in menu.requests() {
        menu.loaded(kind, &kk(&work, &request));
    }

    menu.action("bookmarks.bookmark_track");
    assert!(
        menu.visible
            .iter()
            .any(|&i| menu.items[i].title == "track 'elsewhere@origin'")
    );
    assert_eq!(menu.items[menu.visible[0]].title, "track 'topic@origin'");
    let Outcome::ExecuteMenu { request, .. } = menu.action("bookmarks.apply") else {
        panic!("Track must submit a command");
    };
    kk(&work, &request);
    assert_eq!(
        kk(
            &work,
            &backend::query("topic & topic@origin", "description")
        ),
        "topic\n"
    );

    let remote_refs = git(&["show-ref", "--heads"]);
    let revision = Revision {
        change: "@".into(),
        commit: kk(&work, &backend::query("@", "commit_id")),
    };
    kk(
        &work,
        &bookmarks::Set::new(revision.clone(), "local-only").apply(),
    );

    let open_menu = || {
        let mut menu = Menu::new(1, revision.clone());
        for (kind, request) in menu.requests() {
            menu.loaded(kind, &kk(&work, &request));
        }
        menu
    };
    for (action, title) in [
        ("bookmarks.bookmark_track", "track 'local-only@origin'"),
        ("bookmarks.bookmark_untrack", "untrack 'local-only@origin'"),
    ] {
        let mut menu = open_menu();
        menu.action(action);
        assert_eq!(menu.items[menu.visible[0]].title, title);
        let Outcome::ExecuteMenu { request, .. } = menu.action("bookmarks.apply") else {
            panic!("{action} must submit a command");
        };
        kk(&work, &request);
        let listing = kk(
            &work,
            &Request::new("bookmark", ["list", "-a", "local-only"]),
        );
        assert_eq!(
            listing.contains("@origin (not created yet)"),
            action == "bookmarks.bookmark_track"
        );
        assert_eq!(git(&["show-ref", "--heads"]), remote_refs);
    }
}
