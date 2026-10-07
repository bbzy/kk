use super::*;

#[test]
fn describe_cells_and_cursor_match_reference_wrapping_and_confirmations() {
    #[derive(serde::Deserialize)]
    struct Fixture {
        width: u16,
        height: u16,
        theme: String,
        value: String,
        confirmation: usize,
        position: String,
        cursor: Option<(usize, usize)>,
        expected: String,
    }
    let fixtures: Vec<Fixture> =
        serde_json::from_str(include_str!("../../assets/describe-display.json")).unwrap();
    for fixture in fixtures {
        let mut theme = Theme::parse(&fixture.theme, true).unwrap();
        theme.background_blend = 0.4;
        theme.terminal.background = Some(crate::tui::theme::colors::Rgb([16; 3]));
        let mut operation = Describe {
            revision: operations::Revision {
                change: "one".into(),
                commit: "aaa".into(),
            },
            input: Input::new(&fixture.value, true),
            original: fixture.value.clone(),
            loaded: true,
            discard_confirmation: fixture.confirmation > 0,
            discard_selected: fixture.confirmation == 1,
        };
        if fixture.position != "end" {
            operation.input.cursor = 0;
        }
        if fixture.position == "selected" {
            operation.input.key(
                crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('g'),
                    crossterm::event::KeyModifiers::CONTROL,
                ),
                usize::from(fixture.width),
                usize::from(fixture.height),
            );
        }
        let (lines, _, cursor) =
            describe_lines(&mut operation, &theme, usize::from(fixture.width), None);
        let context = format!(
            "describe width={} value={:?} confirmation={} position={}",
            fixture.width, fixture.value, fixture.confirmation, fixture.position
        );
        assert_eq!(
            lines.len(),
            usize::from(fixture.height),
            "{context}: height"
        );
        assert_eq!(cursor, fixture.cursor, "{context}: cursor");
        let area = Rect::new(0, 0, fixture.width, fixture.height);
        let mut display: Display<MouseAction> = Display::default();
        let selected = theme.blended("revisions", "", "", true);
        for (index, line) in lines.into_iter().enumerate() {
            let row = Rect::new(0, index as u16, fixture.width, 1);
            display.fill(row, " ", selected, 0);
            display.text(row, Text::from(line), 0, true);
            display.highlight(row, selected, 1, false);
        }
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        crate::tui::render::assert_reference(&buffer, &fixture.expected, &context);
    }
}

#[test]
fn detail_cells_match_reference_filters_checks_conflicts_and_confirmations() {
    #[derive(serde::Deserialize)]
    struct Fixture {
        width: u16,
        height: u16,
        theme: String,
        filter: String,
        checked: bool,
        confirmation: bool,
        expected: String,
    }
    let fixtures: Vec<Fixture> =
        serde_json::from_str(include_str!("../../assets/details-display.json")).unwrap();
    for fixture in fixtures {
        let mut theme = Theme::parse(&fixture.theme, true).unwrap();
        theme.background_blend = 0.4;
        theme.terminal.background = Some(crate::tui::theme::colors::Rgb([16; 3]));
        let mut details = details::Details::new(operations::Revision {
            change: "one".into(),
            commit: "aaa".into(),
        });
        details.files = [
            ('M', "src/main.rs", "src/main.rs"),
            ('D', "space 文.txt", "space 文.txt"),
            ('A', "added.txt", "added.txt"),
            ('R', "old => new.txt", "new.txt"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (status, display, path))| details::File {
            status,
            display: display.into(),
            path: path.into(),
            selected: index == 0 && fixture.checked,
            conflict: index == 1,
        })
        .collect();
        details.visible = (0..details.files.len()).collect();
        details.cursor = 1;
        if !fixture.filter.is_empty() {
            details.input.set(&fixture.filter);
            details.filter = details::Filter::Applied;
            details.filter_changed();
        }
        if fixture.confirmation {
            details.confirmation = Some(details::Confirmation {
                action: details::Action::Restore,
                files: vec![],
                selected: 0,
            });
        }
        let (lines, _, _, _) = details_lines(
            &mut details,
            &theme,
            fixture.width,
            0,
            &Line::default(),
            Some(usize::from(fixture.height)),
        );
        let area = Rect::new(0, 0, fixture.width, fixture.height);
        let mut display: Display<MouseAction> = Display::default();
        let background = theme.style("revisions", "details", "text", false).bg;
        display.fill(
            area,
            " ",
            Style {
                bg: background,
                ..Style::default()
            },
            0,
        );
        for (index, line) in lines.into_iter().enumerate() {
            let row = Rect::new(0, index as u16, fixture.width, 1);
            display.fill(row, " ", line.style, 0);
            paint_detail_line(&mut display, row, line);
        }
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        crate::tui::render::assert_reference(
            &buffer,
            &fixture.expected,
            &format!(
                "details width={} height={} filter={:?} checked={} confirmation={}",
                fixture.width,
                fixture.height,
                fixture.filter,
                fixture.checked,
                fixture.confirmation
            ),
        );
    }
}
