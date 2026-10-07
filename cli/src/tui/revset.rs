use std::collections::BTreeMap;
use std::collections::BTreeSet;

use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use serde::Deserialize;

use super::input::Input;
use super::layout::List;
use super::render::Display;
use super::theme::Theme;

pub fn render_header<M: Clone>(
    display: &mut Display<M>,
    area: Rect,
    theme: &Theme,
    current: &str,
    input: Option<&Input>,
) {
    let title = theme.style("revset", "", "title", false);
    let text = theme.style("revset", "", "text", false);
    let mut spans = vec![Span::styled("revset: ", title)];
    if let Some(input) = input {
        // The reference revset input has no width limit or horizontal viewport.
        let value = input.value();
        let offset = value
            .char_indices()
            .nth(input.cursor)
            .map_or(value.len(), |(index, _)| index);
        let end = offset + value[offset..].chars().next().map_or(0, char::len_utf8);
        spans.push(Span::styled(value[..offset].to_owned(), text));
        spans.push(Span::raw(if offset == end {
            " ".into()
        } else {
            value[offset..end].to_owned()
        }));
        spans.push(Span::styled(value[end..].to_owned(), text));
        display.cursor = Some((
            area.x
                .saturating_add(8)
                .saturating_add(input.cursor.try_into().unwrap_or(u16::MAX)),
            area.y,
        ));
    } else {
        spans.push(Span::styled(current.to_owned(), text));
    }
    display.text(area, Text::from(Line::from(spans)), 1, false);
}

#[derive(Clone, Debug, Deserialize)]
pub struct Function {
    name: String,
    signature: String,
    arguments: Option<Vec<Argument>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Argument {
    name: String,
    variadic: bool,
    positional: bool,
    named: bool,
    completion_source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Bookmarks,
    Tags,
    Remotes,
}

#[derive(Clone, Debug)]
pub enum Hit {
    Row(usize),
    Scroll,
}

#[derive(Clone, Debug)]
pub struct Item {
    name: String,
    insert: String,
    kind: &'static str,
    signature: String,
    start: usize,
    matched: usize,
}

impl Item {
    fn named(name: String, kind: &'static str) -> Self {
        Self {
            insert: name.clone(),
            name,
            kind,
            signature: String::new(),
            start: 0,
            matched: 0,
        }
    }

    fn apply(&self, typed: &str) -> String {
        format!("{}{}", &typed[..self.start], self.insert)
    }
}

#[derive(Clone, Debug)]
pub struct Editor {
    functions: Vec<Function>,
    static_items: Vec<Item>,
    dynamic: BTreeMap<Source, Vec<Item>>,
    history: Vec<String>,
    typed: String,
    items: Vec<Item>,
    selected: Option<usize>,
    signature: String,
    list: List,
    pub needs_remotes: bool,
    pub remotes_requested: bool,
}

impl Editor {
    pub fn initialize(
        aliases: &BTreeMap<String, String>,
        history: Vec<String>,
    ) -> Result<Self, String> {
        let functions: Vec<Function> =
            serde_json::from_str(include_str!("assets/revset-functions.json"))
                .map_err(|error| error.to_string())?;
        let mut static_items: Vec<_> = functions
            .iter()
            .map(|function| Item {
                name: function.name.clone(),
                insert: format!(
                    "{}{}",
                    function.name,
                    if function
                        .arguments
                        .as_ref()
                        .is_some_and(|args| !args.is_empty())
                    {
                        "("
                    } else {
                        "()"
                    }
                ),
                kind: "function",
                signature: function.signature.clone(),
                start: 0,
                matched: 0,
            })
            .collect();
        static_items.extend(aliases.iter().map(|(name, expansion)| {
            let mut item = Item::named(name.clone(), "alias");
            item.signature = format!("{name}: {expansion}");
            if name.ends_with(')') {
                if let Some((name, _)) = name.split_once('(') {
                    item.name = name.into();
                    item.insert = name.into();
                }
            }
            item
        }));
        Ok(Self {
            functions,
            static_items,
            dynamic: BTreeMap::new(),
            history,
            typed: String::new(),
            items: Vec::new(),
            selected: None,
            signature: String::new(),
            list: List::default(),
            needs_remotes: false,
            remotes_requested: false,
        })
    }

    pub fn edited(&mut self, input: &str) {
        self.typed = input.into();
        self.selected = None;
        self.list.start_line = 0;
        self.filter();
    }

    pub fn loaded(&mut self, source: Source, text: &str) {
        let items = match source {
            Source::Bookmarks => super::bookmarks::parse(text)
                .into_iter()
                .flat_map(|bookmark| {
                    let mut items = Vec::new();
                    if bookmark.local.is_some_and(|local| local.present) {
                        items.push(Item::named(bookmark.name.clone(), "bookmark"));
                    }
                    for remote in bookmark.remotes.into_iter().filter(|remote| remote.present) {
                        items.push(Item::named(
                            format!("{}@{}", bookmark.name, remote.name),
                            "bookmark",
                        ));
                    }
                    items
                })
                .collect(),
            Source::Tags => text
                .lines()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| Item::named(name.into(), "tag"))
                .collect(),
            Source::Remotes => text
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .map(|name| Item::named(name.into(), "remote"))
                .collect(),
        };
        self.dynamic.insert(source, items);
        self.filter();
    }

    fn filter(&mut self) {
        let selected = self
            .selected
            .and_then(|index| self.items.get(index))
            .map(|item| (item.kind, item.name.clone()));
        let context = Context::analyze(&self.typed);
        self.needs_remotes = false;
        self.signature = self
            .static_items
            .iter()
            .find(|item| item.name == context.function)
            .map(|item| item.signature.clone())
            .unwrap_or_default();
        self.items.clear();
        if self.typed.is_empty() {
            self.items.extend(
                self.history
                    .iter()
                    .map(|entry| Item::named(entry.clone(), "history")),
            );
            self.items.extend(self.revsets());
        } else if let Some(function) = self
            .functions
            .iter()
            .find(|function| function.name == context.function)
        {
            let args = function.arguments.as_deref().unwrap_or_default();
            let argument = if let Some(name) = &context.named {
                args.iter().find(|arg| arg.named && &arg.name == name)
            } else {
                self.items.extend(
                    args.iter()
                        .filter(|arg| arg.named && !context.used.contains(&arg.name))
                        .filter_map(|arg| {
                            let mut item = Item::named(format!("{}=", arg.name), "argument");
                            item.start = context.start;
                            item.matched = context.token.len();
                            item.name.starts_with(&context.token).then_some(item)
                        }),
                );
                let mut position = context.argument;
                args.iter().filter(|arg| arg.positional).find(|arg| {
                    if position == 0 || arg.variadic {
                        true
                    } else {
                        position -= 1;
                        false
                    }
                })
            };
            let source = argument
                .map(|argument| argument.completion_source.as_str())
                .unwrap_or("");
            self.needs_remotes = source == "remote";
            let candidates = match source {
                "revset" => self.revsets(),
                "remote" => self
                    .dynamic
                    .get(&Source::Remotes)
                    .cloned()
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            self.items
                .extend(matches(candidates, &context, context.named.is_some()));
        } else {
            self.items = matches(self.revsets(), &context, false);
        }
        self.selected = selected.and_then(|(kind, name)| {
            self.items
                .iter()
                .position(|item| item.kind == kind && item.name == name)
        });
    }

    fn revsets(&self) -> Vec<Item> {
        self.static_items
            .iter()
            .chain(self.dynamic.get(&Source::Bookmarks).into_iter().flatten())
            .chain(self.dynamic.get(&Source::Tags).into_iter().flatten())
            .cloned()
            .collect()
    }

    pub fn navigate(&mut self, reverse: bool, input: &mut Input) {
        if self.items.is_empty() {
            return;
        }
        let count = self.items.len();
        let index = match self.selected {
            None if reverse => count - 1,
            None => 0,
            Some(index) if reverse => (index + count - 1) % count,
            Some(index) => (index + 1) % count,
        };
        self.selected = Some(index);
        let item = &self.items[index];
        input.set(&item.apply(&self.typed));
        if item.kind == "argument" {
            self.edited(&input.value());
        }
    }

    pub fn mouse(&mut self, hit: Hit, delta: isize, input: &mut Input) {
        match hit {
            Hit::Row(index) => {
                if let Some(item) = self.items.get(index) {
                    input.set(&item.apply(&self.typed));
                    self.edited(&input.value());
                }
            }
            Hit::Scroll => {
                self.list.scroll(delta);
            }
        }
    }

    pub fn render<M: Clone>(
        &mut self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        message: impl Fn(Hit) -> M,
    ) {
        if area.height <= 1 {
            return;
        }
        let area = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        if self.items.is_empty() {
            let message = if !self.signature.is_empty() {
                &self.signature
            } else if !self.typed.is_empty() {
                "No suggestions"
            } else {
                return;
            };
            display.text(
                Rect { height: 1, ..area },
                Text::styled(
                    message.to_owned(),
                    theme.style("revset", "completion", "dimmed", false),
                ),
                100,
                true,
            );
            return;
        }
        let area = Rect {
            height: self.items.len().min(10) as u16,
            ..area
        };
        display.fill(
            area,
            " ",
            theme.style("revset", "completion", "", false),
            99,
        );
        let heights = vec![1; self.items.len()];
        self.list.layout(area, &heights, self.selected);
        for row in &self.list.visible {
            let item = &self.items[row.index];
            let selected = self.selected == Some(row.index);
            let style = |role| {
                if selected {
                    theme.blended("revset", "completion", role, true)
                } else {
                    theme.style("revset", "completion", role, false)
                }
            };
            if selected {
                display.fill(row.area, " ", style(""), 99);
            }
            let signature = item
                .signature
                .split_once("):")
                .or_else(|| item.signature.split_once(':'))
                .map(|(_, after)| after.trim())
                .unwrap_or(&item.signature);
            let spans = vec![
                Span::styled(format!("{:>10}", item.kind), style("dimmed")),
                Span::styled(" ", style("text")),
                Span::styled(item.name[..item.matched].to_owned(), style("matched")),
                Span::styled(item.name[item.matched..].to_owned(), style("text")),
                Span::styled(" ", style("text")),
                Span::styled(
                    if item.kind == "history" {
                        String::new()
                    } else {
                        signature.to_owned()
                    },
                    style("dimmed"),
                ),
            ];
            display.text(row.area, Text::from(Line::from(spans)), 100, true);
            if selected {
                display.highlight(row.area, style(""), 100, true);
            }
            display.interact(
                row.area,
                101,
                true,
                false,
                Some(message(Hit::Row(row.index))),
            );
        }
        display.interact(area, 101, false, true, Some(message(Hit::Scroll)));
    }
}

fn matches(items: Vec<Item>, context: &Context, allow_empty: bool) -> Vec<Item> {
    if context.token.is_empty() && !allow_empty {
        return Vec::new();
    }
    items
        .into_iter()
        .filter(|item| item.name.starts_with(&context.token))
        .map(|mut item| {
            item.start = context.start;
            item.matched = context.token.len();
            item
        })
        .collect()
}

#[derive(Debug, Default)]
struct Context {
    function: String,
    argument: usize,
    named: Option<String>,
    used: BTreeSet<String>,
    start: usize,
    token: String,
}

impl Context {
    fn analyze(input: &str) -> Self {
        let mut frames: Vec<Self> = Vec::new();
        let mut quote = None;
        let mut escaped = false;
        for (index, character) in input.char_indices() {
            if let Some(delimiter) = quote {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == delimiter {
                    quote = None;
                }
                continue;
            }
            match character {
                '\'' | '"' => quote = Some(character),
                '(' => {
                    let start = input[..index]
                        .char_indices()
                        .rev()
                        .find(|(_, c)| !c.is_alphanumeric() && *c != '_')
                        .map_or(0, |(i, c)| i + c.len_utf8());
                    frames.push(Self {
                        function: input[start..index].into(),
                        start: index + 1,
                        ..Self::default()
                    });
                }
                ')' => {
                    frames.pop();
                }
                ',' => {
                    if let Some(frame) = frames.last_mut() {
                        if let Some((name, _)) = input[frame.start..index].split_once('=') {
                            if !name.trim().is_empty() {
                                frame.used.insert(name.trim().into());
                            }
                        }
                        frame.argument += 1;
                        frame.start = index + 1;
                    }
                }
                _ => {}
            }
        }
        let Some(mut context) = frames.pop() else {
            let start = last_token(input);
            return Self {
                start,
                token: input[start..].into(),
                ..Self::default()
            };
        };
        context.start += input[context.start..].len() - input[context.start..].trim_start().len();
        if let Some((name, value)) = input[context.start..].split_once('=') {
            context.named = Some(name.trim().into());
            context.start += name.len() + 1 + value.len() - value.trim_start().len();
        } else {
            context.start += last_token(&input[context.start..]);
        }
        context.token = input[context.start..].into();
        context
    }
}

fn last_token(input: &str) -> usize {
    input
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace() || matches!(c, ',' | '|' | '&' | '~' | '(' | '.' | ':'))
        .map_or(0, |(index, c)| index + c.len_utf8())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revset_cells_and_cursor_match_reference() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            width: u16,
            height: u16,
            theme: String,
            kind: String,
            value: String,
            cursor: Option<(u16, u16)>,
            expected: String,
        }
        let fixtures: Vec<Fixture> =
            serde_json::from_str(include_str!("assets/revset-display.json")).unwrap();
        let mut failures = Vec::new();
        for fixture in fixtures {
            let mut theme = Theme::parse(&fixture.theme, true).unwrap();
            theme.background_blend = 0.4;
            theme.terminal.background = Some(crate::tui::theme::colors::Rgb([16; 3]));
            let input = Input::new(&fixture.value, false);
            let mut editor = Editor::initialize(&BTreeMap::new(), Vec::new()).unwrap();
            editor.typed = fixture.value.clone();
            if fixture.kind == "signature" {
                editor.signature = "author(pattern): commits matching author".into();
            }
            if matches!(
                fixture.kind.as_str(),
                "items" | "selected" | "last" | "scrolled"
            ) {
                for _ in 0..3 {
                    for kind in [
                        "function", "alias", "history", "bookmark", "tag", "remote", "argument",
                    ] {
                        let mut item = Item::named("author".into(), kind);
                        item.matched = 2;
                        item.signature = "author(pattern): description 中文".into();
                        editor.items.push(item);
                    }
                }
            }
            if fixture.kind == "selected" {
                editor.selected = Some(1);
            }
            if fixture.kind == "last" {
                editor.selected = Some(editor.items.len() - 1);
            }
            if fixture.kind == "scrolled" {
                editor.list.scroll(3);
            }
            let area = Rect::new(0, 0, fixture.width, fixture.height);
            let mut display: Display<Hit> = Display::default();
            render_header(
                &mut display,
                Rect { height: 1, ..area },
                &theme,
                "builtin_log()",
                (fixture.kind != "idle").then_some(&input),
            );
            if fixture.kind != "idle" {
                editor.render(&mut display, area, &theme, |hit| hit);
            }
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            display.render(&mut buffer).unwrap();
            let context = format!(
                "revset {} {}x{}",
                fixture.kind, fixture.width, fixture.height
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

    fn editor() -> Editor {
        Editor::initialize(
            &BTreeMap::from([("myalias(x)".into(), "ancestors(x)".into())]),
            vec!["mine()".into(), "all()".into()],
        )
        .unwrap()
    }

    #[test]
    fn completion_uses_function_argument_types_and_named_remote_values() {
        let mut editor = editor();
        editor.loaded(
            Source::Remotes,
            "origin https://example.invalid/repo\nupstream\n",
        );
        for (input, expected, kind) in [
            ("ancestors", "ancestors(", "function"),
            ("ancestors(visible_", "visible_heads()", "function"),
            ("ancestors( m", "mine()", "function"),
            ("present(@) | m", "mine()", "function"),
            ("untracked_remote_bookmarks(re", "remote=", "argument"),
            ("untracked_remote_bookmarks(foo, o", "origin", "remote"),
            ("remote_bookmarks(remote=", "origin", "remote"),
            ("remote_bookmarks(remote=u", "upstream", "remote"),
        ] {
            editor.edited(input);
            assert!(
                editor
                    .items
                    .iter()
                    .any(|item| item.insert == expected && item.kind == kind),
                "{input}"
            );
        }
        editor.edited("author(m");
        assert!(editor.items.is_empty());
        assert!(editor.signature.starts_with("author("));
        editor.edited("remote_bookmarks(remote=origin, ");
        assert!(!editor.items.iter().any(|item| item.insert == "remote="));
        editor.edited("");
        assert_eq!(editor.items[0].kind, "history");
        assert_eq!(editor.items[0].insert, "mine()");
        assert!(
            editor
                .items
                .iter()
                .any(|item| item.name == "myalias" && item.insert == "myalias")
        );
    }

    #[test]
    fn context_tracks_nested_calls_quotes_and_unicode_byte_boundaries() {
        let input = "remote_bookmarks(description(\"a,b=()\"), remote=up";
        let context = Context::analyze(input);
        assert_eq!(context.function, "remote_bookmarks");
        assert_eq!(context.argument, 1);
        assert_eq!(context.named.as_deref(), Some("remote"));
        assert_eq!(&input[context.start..], "up");
        let input = "mine() |\u{3000}中文";
        let context = Context::analyze(input);
        assert_eq!(context.token, "中文");
        assert_eq!(&input[context.start..], "中文");
    }

    #[test]
    fn cycling_keeps_typed_prefix_and_named_arguments_commit_before_loading_values() {
        let mut editor = editor();
        editor.edited("a");
        let mut input = Input::new("a", false);
        editor.navigate(false, &mut input);
        assert_eq!(input.value(), "all()");
        editor.loaded(Source::Tags, "a-tag\n");
        editor.navigate(false, &mut input);
        assert_eq!(input.value(), "ancestors(");
        assert_eq!(editor.typed, "a");
        editor.edited("remote_bookmarks(re");
        editor.navigate(false, &mut input);
        assert_eq!(input.value(), "remote_bookmarks(remote=");
        assert_eq!(editor.typed, input.value());
        assert!(editor.needs_remotes);
        editor.loaded(Source::Remotes, "origin\nupstream\n");
        editor.navigate(false, &mut input);
        assert_eq!(input.value(), "remote_bookmarks(remote=origin");
        editor.navigate(false, &mut input);
        assert_eq!(input.value(), "remote_bookmarks(remote=upstream");
    }
}
