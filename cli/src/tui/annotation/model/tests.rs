use super::*;
use crate::tui::annotation::LineRange;

const PATCH: &str = concat!(
    "diff --git a/space name.txt b/space name.txt\n",
    "--- a/space name.txt\n+++ b/space name.txt\n",
    "@@ -1,2 +1,2 @@\n-old value\n+new value\n context\n",
    "diff --git a/deleted b/deleted\ndeleted file mode 100644\n",
    "--- a/deleted\n+++ /dev/null\n@@ -1 +0,0 @@\n-removed\n"
);

fn patch_read(review: &mut Review, revision: &str) -> Read {
    review
        .load_revision(revision.into())
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read(read @ Read::Patch { .. }, _) => Some(read),
            _ => None,
        })
        .unwrap()
}

fn loaded() -> Review {
    let mut review = Review::new(1, "one".into());
    let read = patch_read(&mut review, "one");
    review.complete(read, Ok(PATCH.into()));
    review
}

#[test]
fn annotation_cells_and_cursor_match_reference() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    use crate::tui::render::Display;
    use crate::tui::theme::Theme;
    #[derive(serde::Deserialize)]
    struct Fixture {
        width: u16,
        height: u16,
        dark: bool,
        kind: String,
        patch: String,
        expected: String,
        cursor: Option<(u16, u16)>,
    }
    let fixtures: Vec<Fixture> =
        serde_json::from_str(include_str!("../../assets/annotation-display.json")).unwrap();
    let mut failures = Vec::new();
    for fixture in fixtures {
        let mut theme =
            Theme::parse(include_str!("../../assets/default.toml"), fixture.dark).unwrap();
        theme.terminal.background = Some(crate::tui::theme::colors::Rgb(
            [if fixture.dark { 16 } else { 240 }; 3],
        ));
        let mut review = Review::new(1, "abcdefghijklmnop".into());
        let read = patch_read(&mut review, "abcdefghijklmnop");
        review.complete(read, Ok(fixture.patch));
        review.document.description = "Review changes 中文".into();
        review.cursor = 2;
        match fixture.kind.as_str() {
            "range" => {
                review.anchor = Some(1);
                review.cursor = 3;
            }
            "wrap" => {
                review.wrap = true;
                review.cursor = 4;
            }
            "horizontal" => review.horizontal = 8,
            "full" => {
                review.document.presentation = Presentation::File;
                review.document.files[0].content = Some(Ok(vec![
                    "package main".into(),
                    "return \"new value 中文\"".into(),
                    "// a longer comment with several words for wrapping".into(),
                ]));
                review.cursor = 1;
            }
            _ => {}
        }
        let area = Rect::new(0, 0, fixture.width, fixture.height);
        review.render(&mut Display::default(), area, &theme, |hit| hit);
        if matches!(
            fixture.kind.as_str(),
            "comment" | "confirmation" | "discard"
        ) {
            review.action("annotation.add");
            review
                .editor
                .as_mut()
                .unwrap()
                .insert("Explain this change 中文\nSecond comment line");
            review.action("annotation.editor.save");
        }
        if fixture.kind == "confirmation" || fixture.kind == "discard" {
            review.action("ui.cancel");
            review.confirmation = Some(fixture.kind == "discard");
        }
        if fixture.kind.starts_with("editor") {
            review.action("annotation.add");
            let editor = review.editor.as_mut().unwrap();
            if fixture.kind != "editor_empty" {
                let mut value = "Explain this change 中文 with more words".to_owned();
                if fixture.kind == "editor_long" {
                    value = format!("{}last", format!("{value}\n").repeat(6));
                }
                editor.set(&value);
            }
            if fixture.kind == "editor_selected" {
                editor.cursor = 0;
                editor.key(
                    crossterm::event::KeyEvent::new(
                        crossterm::event::KeyCode::Char('g'),
                        crossterm::event::KeyModifiers::CONTROL,
                    ),
                    usize::from(fixture.width),
                    4,
                );
            }
        }
        let mut display = Display::default();
        review.render(&mut display, area, &theme, |hit| hit);
        let mut buffer = Buffer::empty(area);
        display.render(&mut buffer).unwrap();
        let context = format!(
            "annotation {} dark={} {}x{}",
            fixture.kind, fixture.dark, fixture.width, fixture.height
        );
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::tui::render::assert_reference(&buffer, &fixture.expected, &context);
            assert_eq!(display.cursor, fixture.cursor, "{context}: cursor");
        }))
        .is_err()
        {
            failures.push(context);
        }
    }
    assert!(
        failures.is_empty(),
        "Failed references: {}",
        failures.join(", ")
    );
}

#[test]
fn pending_navigation_preserves_new_drafts_and_rejects_superseded_results() {
    let mut review = loaded();
    let old = patch_read(&mut review, "two");
    let latest = patch_read(&mut review, "three");
    review.complete(old, Ok(PATCH.into()));
    assert_eq!(review.document.revision, "one");
    review.action("annotation.add");
    review
        .editor
        .as_mut()
        .unwrap()
        .insert("draft while loading");
    let effects = review.complete(latest, Ok(PATCH.into()));
    assert!(matches!(effects.as_slice(), [Effect::Flash(_)]));
    assert_eq!(review.document.revision, "one");
    assert_eq!(
        review.editor.as_ref().unwrap().value(),
        "draft while loading"
    );
    review.action("annotation.editor.save");
    assert_eq!(review.store.items[0].revision, "one");
    assert_eq!(review.store.items[0].old, LineRange { start: 1, end: 1 });
    let read = patch_read(&mut review, "two");
    review.complete(read, Err("missing revision".into()));
    assert_eq!(review.document.revision, "one");
    assert!(review.document.error.is_none());
}

#[test]
fn comments_keep_both_sides_and_empty_edits_do_not_delete_them() {
    let mut review = loaded();
    review.action("annotation.select_down");
    review.action("annotation.add");
    review
        .editor
        .as_mut()
        .unwrap()
        .insert("  explain change\nnext line  ");
    review.action("annotation.editor.save");
    let comment = review.store.items[0].clone();
    assert_eq!(comment.old, LineRange { start: 1, end: 1 });
    assert_eq!(comment.new, LineRange { start: 1, end: 1 });
    assert_eq!(comment.snippet, "-old value\n+new value");
    assert_eq!(comment.comment, "explain change\nnext line");
    review.action("annotation.add");
    review.editor.as_mut().unwrap().clear();
    review.action("annotation.editor.save");
    assert_eq!(review.store.items, vec![comment]);
    review.action("ui.cancel");
    assert_eq!(review.confirmation, Some(false));
    review.action("annotation.confirmation.next");
    review.action("annotation.confirmation.next");
    assert_eq!(review.confirmation, Some(true));
    review.action("annotation.confirmation.prev");
    review.action("annotation.confirmation.prev");
    assert_eq!(review.confirmation, Some(false));
    review.action("annotation.confirmation.apply");
    assert!(review.confirmation.is_none());
    review.copied_version = review.store.version;
    assert!(matches!(
        review.action("ui.cancel").unwrap().as_slice(),
        [Effect::Close]
    ));
}

#[test]
fn full_file_reads_use_parent_for_deletions_and_do_not_cross_reload_generations() {
    let mut review = loaded();
    review.action("annotation.next_file");
    let effects = review.action("annotation.toggle_presentation").unwrap();
    let (read, request) = match effects.into_iter().next().unwrap() {
        Effect::Read(read, request) => (read, request),
        _ => panic!("expected file read"),
    };
    assert_eq!(request, backend::file_show("one-", "deleted"));
    let other = patch_read(&mut review, "two");
    review.complete(other, Ok(PATCH.into()));
    let again = patch_read(&mut review, "one");
    review.complete(again, Ok(PATCH.into()));
    review.complete(read, Ok("stale content".into()));
    assert!(review.document.files[1].content.is_none());
    let effects = review.pick(Pick::File, "deleted".into());
    let read = match effects.into_iter().next().unwrap() {
        Effect::Read(read, _) => read,
        _ => panic!("expected file read"),
    };
    review.complete(read, Ok("removed\n".into()));
    review.action("annotation.add");
    review.editor.as_mut().unwrap().insert("deleted line");
    review.action("annotation.editor.save");
    assert_eq!(review.store.items[0].old, LineRange { start: 1, end: 1 });
    assert_eq!(review.store.items[0].new, LineRange::default());
}

#[test]
fn comment_picker_returns_to_other_revisions_and_loads_context_outside_the_patch() {
    let mut review = loaded();
    let id = review.store.add(Annotation {
        revision: "two".into(),
        file: "space name.txt".into(),
        new: LineRange { start: 3, end: 3 },
        comment: "outside patch".into(),
        ..Annotation::default()
    });
    let effects = review.pick(Pick::Comment, id.to_string());
    let read = effects
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Read(read @ Read::Patch { .. }, _) => Some(read),
            _ => None,
        })
        .unwrap();
    let effects = review.complete(read, Ok(PATCH.into()));
    assert_eq!(review.document.presentation, Presentation::File);
    let read = match effects.into_iter().next().unwrap() {
        Effect::Read(read, _) => read,
        _ => panic!("expected file read"),
    };
    review.complete(read, Ok("new value\ncontext\noutside patch\n".into()));
    assert_eq!(review.cursor, 2);
    assert_eq!(review.focused, Some(id));
    review.action("annotation.add");
    assert_eq!(review.editor.as_ref().unwrap().value(), "outside patch");
}
