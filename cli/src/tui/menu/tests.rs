use super::*;

#[test]
fn menu_cells_match_go_reference_including_blending_and_narrow_windows() {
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
                Menu::new(1, revision, &[])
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
                distance: 0,
                remote: None,
                request: Request::new("log", [] as [&str; 0]),
                shortcut,
                description: Some(description.into()),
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
            crate::tui::render::assert_reference(
                &buffer,
                &fixture.expected,
                &format!(
                    "git={git} width={} height={} filter={}",
                    fixture.width, fixture.height, fixture.filter
                ),
            );
        }
    }
}
