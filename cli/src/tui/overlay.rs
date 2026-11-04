use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use super::bindings::Leak;
use super::bindings::Scope;
use super::command::Request;
use super::help;
use super::input;
use super::input::Input;
use super::layout::List;
use super::render::Display;
use super::theme::Theme;

mod command_failure;
pub use command_failure::CommandFailure;

#[derive(Clone, Debug)]
pub enum Hit {
    Picker(super::picker::Hit),
    Menu(super::menu::Hit),
    Choice(usize),
    Confirmation(usize),
    Scroll,
}

#[derive(Clone, Debug)]
pub struct InputDialog {
    pub id: u64,
    pub title: String,
    pub prompt: String,
    pub input: Input,
}

#[derive(Clone, Debug)]
pub struct Choice {
    pub command_failure: Option<CommandFailure>,
    pub id: u64,
    pub title: String,
    pub options: Vec<String>,
    pub visible: Vec<usize>,
    pub cursor: usize,
    pub ordered: bool,
    pub filtering: bool,
    pub input: Input,
    list: List,
    ensure_visible: bool,
}

#[derive(Clone, Debug)]
pub struct Help {
    pub groups: Vec<help::Group>,
    pub filtering: bool,
    pub input: Input,
    pub scroll: usize,
}

#[derive(Clone, Debug)]
pub struct Confirmation {
    pub id: u64,
    pub command: &'static str,
    pub content: Text<'static>,
    pub selected: usize,
    pub loaded: bool,
}

#[derive(Clone, Debug)]
pub enum Overlay {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Rbuild(super::rbuild::Dialog),
    Picker(super::picker::Picker),
    Menu(super::menu::Menu),
    Input(InputDialog),
    Choose(Choice),
    Help(Help),
    Confirmation(Confirmation),
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Build(Request),
    Pick {
        value: String,
        force: bool,
    },
    Unhandled,
    Changed,
    Close(Option<String>),
    Execute(Request),
    ExecuteMenu {
        request: Request,
        id: u64,
        close: bool,
    },
}

impl Overlay {
    pub fn from_lua(id: u64, kind: &str, payload: &Value) -> Result<Self, String> {
        let empty = Vec::new();
        let arguments = payload.as_array().unwrap_or(&empty);
        let first = arguments.first().unwrap_or(&Value::Null);
        let text = |key| first.get(key).map(lua_string).unwrap_or_default();
        if kind == "input" {
            let prompt = text("prompt");
            return Ok(Self::Input(InputDialog {
                id,
                title: text("title"),
                prompt: if prompt.is_empty() {
                    "> ".into()
                } else {
                    prompt
                },
                input: Input::new(&text("value"), false),
            }));
        }
        let options: Vec<String> = if arguments.len() == 1 && first.is_object() {
            match first.get("options") {
                Some(Value::String(value)) => vec![value.clone()],
                Some(Value::Array(values)) => values.iter().map(lua_string).collect(),
                _ => Vec::new(),
            }
        } else if arguments.len() == 1 && first.is_array() {
            first.as_array().unwrap().iter().map(lua_string).collect()
        } else {
            arguments.iter().map(lua_string).collect()
        };
        let ordered = match first.get("ordered") {
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err("choose.ordered must be a boolean".into()),
            None => false,
        };
        Ok(Self::Choose(Choice {
            command_failure: None,
            id,
            title: text("title"),
            visible: (0..options.len()).collect(),
            options,
            cursor: 0,
            ordered,
            filtering: false,
            input: Input::new("", false),
            list: List::default(),
            ensure_visible: true,
        }))
    }

    pub fn id(&self) -> Option<u64> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Rbuild(_) => None,
            Self::Input(dialog) => Some(dialog.id),
            Self::Choose(dialog) => Some(dialog.id),
            Self::Help(_) | Self::Confirmation(_) | Self::Menu(_) | Self::Picker(_) => None,
        }
    }

    pub fn scopes(&self) -> Vec<Scope<'static>> {
        if let Self::Menu(menu) = self {
            return menu.scopes();
        }
        let (name, filtering, leak) = match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Rbuild(_) => ("rbuild", false, Leak::None),
            Self::Picker(_) => ("revisions.target_picker", false, Leak::None),
            Self::Input(_) => ("input", false, Leak::None),
            Self::Choose(dialog) if dialog.command_failure.is_some() => {
                ("choose", false, Leak::None)
            }
            Self::Choose(dialog) => ("choose", dialog.filtering, Leak::All),
            Self::Help(dialog) => ("help", dialog.filtering, Leak::All),
            Self::Confirmation(dialog) => (dialog.command, false, Leak::None),
            Self::Menu(_) => unreachable!(),
        };
        let mut scopes = Vec::new();
        if filtering {
            scopes.push(Scope {
                name: if name == "choose" {
                    "choose.filter"
                } else {
                    "help.filter"
                },
                leak: Leak::None,
                global: false,
            });
        }
        scopes.push(Scope {
            name,
            leak,
            global: false,
        });
        scopes
    }

    pub fn action(&mut self, action: &str) -> Outcome {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Rbuild(_) => {
                return if action == "ui.cancel" {
                    Outcome::Close(None)
                } else {
                    Outcome::Unhandled
                };
            }
            Self::Picker(picker) => return picker.action(action, false),
            Self::Menu(menu) => return menu.action(action),
            Self::Confirmation(dialog) => {
                if action == "ui.cancel" {
                    return Outcome::Close(None);
                }
                let action = action
                    .strip_prefix(dialog.command)
                    .and_then(|suffix| suffix.strip_prefix('.'));
                match action {
                    Some("cancel") => return Outcome::Close(None),
                    Some("prev") => dialog.selected = 0,
                    Some("next") => dialog.selected = 1,
                    Some("apply") => return dialog.apply(),
                    _ => return Outcome::Unhandled,
                }
            }
            Self::Input(dialog) => match action {
                "input.apply" => return Outcome::Close(Some(dialog.input.value())),
                "input.cancel" | "ui.cancel" => return Outcome::Close(None),
                _ => return Outcome::Unhandled,
            },
            Self::Choose(dialog) => match action {
                "choose.filter" if dialog.command_failure.is_none() => dialog.filtering = true,
                "choose.cancel" | "ui.cancel" if dialog.filtering => {
                    dialog.filtering = false;
                    dialog.input.set("");
                    dialog.visible = (0..dialog.options.len()).collect();
                    dialog.cursor = 0;
                }
                "choose.cancel" | "ui.cancel" => return Outcome::Close(None),
                "choose.apply" => return Outcome::Close(dialog.selected()),
                "choose.move_up" => dialog.cursor = dialog.cursor.saturating_sub(1),
                "choose.move_down" => {
                    dialog.cursor = (dialog.cursor + 1).min(dialog.visible.len().saturating_sub(1))
                }
                _ => return Outcome::Unhandled,
            },
            Self::Help(dialog) => match action {
                "help.close" => return Outcome::Close(None),
                "help.filter" => dialog.filtering = true,
                "help.apply" => dialog.filtering = false,
                "help.cancel" | "ui.cancel" if dialog.filtering => {
                    dialog.filtering = false;
                    dialog.input.set("");
                    dialog.scroll = 0;
                }
                "help.cancel" | "ui.cancel" => return Outcome::Close(None),
                "help.scroll_up" => dialog.scroll = dialog.scroll.saturating_sub(1),
                "help.scroll_down" => dialog.scroll = dialog.scroll.saturating_add(1),
                "help.page_up" => dialog.scroll = dialog.scroll.saturating_sub(10),
                "help.page_down" => dialog.scroll = dialog.scroll.saturating_add(10),
                "help.move_top" => dialog.scroll = 0,
                "help.move_bottom" => dialog.scroll = usize::MAX,
                _ => return Outcome::Unhandled,
            },
        }
        if let Self::Choose(dialog) = self {
            dialog.ensure_visible = true;
        }
        Outcome::Changed
    }

    pub fn key(&mut self, key: KeyEvent, width: usize) -> (input::Effect, Outcome) {
        if let Self::Picker(picker) = self {
            return (picker.key(key, width), Outcome::Changed);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Self::Rbuild(dialog) = self {
            return (input::Effect::None, dialog.key(key));
        }
        if let Self::Menu(menu) = self {
            return menu.key(key, width);
        }
        if let Self::Confirmation(dialog) = self {
            if super::bindings::key_matches("y", key) {
                dialog.selected = 0;
                return (input::Effect::None, dialog.apply());
            }
            if super::bindings::key_matches("n", key) {
                return (input::Effect::None, Outcome::Close(None));
            }
        }
        if let Self::Choose(dialog) = self {
            if let Some(failure) = &mut dialog.command_failure {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    let all = key.code == KeyCode::Char('a');
                    if all || key.code == KeyCode::Char('c') {
                        return (
                            failure
                                .copy_text(all)
                                .map(input::Effect::Copy)
                                .unwrap_or(input::Effect::None),
                            Outcome::Changed,
                        );
                    }
                }
                match key.code {
                    KeyCode::PageUp => failure.scroll = failure.scroll.saturating_sub(10),
                    KeyCode::PageDown => failure.scroll = failure.scroll.saturating_add(10),
                    _ => return (input::Effect::None, Outcome::Unhandled),
                }
                return (input::Effect::None, Outcome::Changed);
            }
            if !dialog.filtering && dialog.ordered && key.modifiers == KeyModifiers::empty() {
                if let KeyCode::Char(character @ '1'..='9') = key.code {
                    let index = character as usize - '1' as usize;
                    if index < dialog.visible.len() {
                        dialog.cursor = index;
                        return (input::Effect::None, Outcome::Close(dialog.selected()));
                    }
                }
            }
        }
        let effect = match self {
            Self::Input(dialog) => dialog.input.key(key, width.min(40), 1),
            Self::Choose(dialog) if dialog.filtering => {
                dialog.input.key(key, width.saturating_sub(8), 1)
            }
            Self::Help(dialog) if dialog.filtering => dialog.input.key(key, 40, 1),
            _ => return (input::Effect::None, Outcome::Unhandled),
        };
        self.filter_changed();
        (effect, Outcome::Changed)
    }

    pub fn paste(&mut self, text: &str) {
        match self {
            Self::Picker(picker) => {
                picker.paste(text);
                return;
            }
            Self::Menu(menu) => {
                menu.paste(text);
                return;
            }
            Self::Input(dialog) => dialog.input.insert(text),
            Self::Choose(dialog) if dialog.filtering => dialog.input.insert(text),
            Self::Help(dialog) if dialog.filtering => dialog.input.insert(text),
            _ => return,
        }
        self.filter_changed();
    }

    pub fn mouse(&mut self, hit: Hit, delta: isize) -> Outcome {
        match (self, hit) {
            (Self::Picker(picker), Hit::Picker(hit)) => picker.mouse(hit, delta),
            (Self::Menu(menu), Hit::Menu(hit)) => menu.mouse(hit, delta),
            (Self::Confirmation(dialog), Hit::Confirmation(index)) => {
                dialog.selected = index;
                dialog.apply()
            }
            (Self::Choose(dialog), Hit::Choice(index)) if index < dialog.visible.len() => {
                dialog.cursor = index;
                Outcome::Close(dialog.selected())
            }
            (Self::Choose(dialog), Hit::Scroll) if dialog.command_failure.is_some() => {
                let failure = dialog.command_failure.as_mut().unwrap();
                failure.scroll = failure.scroll.saturating_add_signed(delta);
                Outcome::Changed
            }
            (Self::Choose(dialog), Hit::Scroll) => {
                dialog.list.scroll(delta);
                dialog.ensure_visible = false;
                Outcome::Changed
            }
            (Self::Help(dialog), Hit::Scroll) => {
                dialog.scroll = dialog.scroll.saturating_add_signed(delta);
                Outcome::Changed
            }
            _ => Outcome::Unhandled,
        }
    }

    fn filter_changed(&mut self) {
        match self {
            Self::Choose(dialog) if dialog.filtering => {
                // The reference limits the choice filter to 100 characters.
                let value: String = dialog.input.value().chars().take(100).collect();
                if value != dialog.input.value() {
                    dialog.input.set(&value);
                }
                let query = value.to_lowercase();
                dialog.visible = dialog
                    .options
                    .iter()
                    .enumerate()
                    .filter(|(_, option)| option.to_lowercase().contains(&query))
                    .map(|(index, _)| index)
                    .collect();
                if dialog.cursor >= dialog.visible.len() {
                    dialog.cursor = 0;
                }
                dialog.ensure_visible = true;
            }
            Self::Help(dialog) if dialog.filtering => dialog.scroll = 0,
            _ => {}
        }
    }

    pub fn render<M: Clone>(
        &mut self,
        display: &mut Display<M>,
        area: Rect,
        theme: &Theme,
        message: impl Fn(Hit) -> M,
    ) {
        display.cursor = None;
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Rbuild(dialog) => dialog.render(display, area, theme),
            Self::Picker(picker) => {
                picker.render(display, area, theme, |hit| message(Hit::Picker(hit)))
            }
            Self::Menu(menu) => menu.render(display, area, theme, |hit| message(Hit::Menu(hit))),
            Self::Confirmation(dialog) => {
                let scope = dialog.command;
                let question = format!("Are you sure you want to {} last change?", dialog.command);
                let width = dialog.content.width().max(question.width() + 15) + 4;
                let height = dialog.content.height() + 6;
                let frame = center(area, width, height);
                let content = border(display, area, frame, scope, theme, 150, false);
                let padded = Rect::new(
                    content.x + 1,
                    content.y + 1,
                    content.width.saturating_sub(2),
                    content.height.saturating_sub(2),
                );
                let style = theme.style(scope, "confirmation", "text", false);
                let mut lines = dialog.content.lines.clone();
                if !dialog.loaded {
                    lines = vec![Line::styled("loading", style)];
                }
                lines.push(Line::default());
                let mut spans = vec![Span::styled(format!(" {question} "), style)];
                let mut x = 2 + question.width();
                for (index, option) in ["Yes", "No"].iter().enumerate() {
                    let option_style = theme.selection(
                        scope,
                        "confirmation",
                        if index == dialog.selected {
                            ""
                        } else {
                            "dimmed"
                        },
                        index == dialog.selected,
                    );
                    let width = option.width() + 4;
                    spans.push(Span::styled(format!("  {option}  "), option_style));
                    let hit = Rect::new(
                        padded.x.saturating_add(x as u16),
                        padded.y.saturating_add(lines.len() as u16),
                        width as u16,
                        1,
                    )
                    .intersection(padded);
                    display.interact(
                        hit,
                        152,
                        true,
                        false,
                        Some(message(Hit::Confirmation(index))),
                    );
                    x += width;
                }
                lines.push(Line::from(spans));
                display.text(padded, Text::from(lines), 151, true);
            }
            Self::Input(dialog) => {
                let input_width = usize::from(area.width.saturating_sub(4)).min(40);
                let width = (input_width + dialog.prompt.width()).max(dialog.title.width()) + 4;
                let frame = center(area, width, if dialog.title.is_empty() { 3 } else { 4 });
                let content = border(display, area, frame, "input", theme, 150, true);
                let mut y = content.y;
                if !dialog.title.is_empty() {
                    display.text(
                        Rect::new(content.x + 1, y, content.width.saturating_sub(2), 1),
                        Text::styled(
                            dialog.title.clone(),
                            theme.style("input", "", "title", false),
                        ),
                        151,
                        false,
                    );
                    y += 1;
                }
                let (lines, cursor) = dialog.input.view(input_width, 1);
                display.text(
                    Rect::new(content.x + 1, y, content.width.saturating_sub(2), 1),
                    Text::styled(
                        format!(
                            "{}{}",
                            dialog.prompt,
                            lines.first().cloned().unwrap_or_default()
                        ),
                        theme.style("input", "", "text", false),
                    ),
                    151,
                    false,
                );
                set_cursor(
                    display,
                    content,
                    content.x + 1 + (dialog.prompt.width() + cursor.0) as u16,
                    y,
                );
            }
            Self::Choose(dialog) => {
                if dialog.command_failure.is_some() {
                    dialog.render_command_failure(display, area, theme, message);
                    return;
                }
                let title_height = usize::from(!dialog.title.is_empty());
                let input_height = usize::from(dialog.filtering);
                let width = dialog
                    .options
                    .iter()
                    .map(|option| option.width() + 2 + if dialog.ordered { 3 } else { 0 })
                    .max()
                    .unwrap_or(0)
                    .max(dialog.title.width())
                    .max(if dialog.filtering { 25 } else { 0 });
                let list_height = dialog.options.len().min(20).min(
                    usize::from(area.height.saturating_sub(2))
                        .saturating_sub(title_height + input_height),
                );
                let frame = center(
                    area,
                    width + 2,
                    list_height + title_height + input_height + 2,
                );
                let content = border(display, area, frame, "choose", theme, 100, true);
                let mut list = content;
                if title_height > 0 {
                    let title = theme.style("choose", "", "title", false);
                    display.text(
                        Rect::new(list.x, list.y, list.width, 1),
                        Text::styled(dialog.title.clone(), title),
                        101,
                        false,
                    );
                    display.highlight(Rect::new(list.x, list.y, list.width, 1), title, 101, true);
                    list.y += 1;
                    list.height = list.height.saturating_sub(1);
                }
                if dialog.filtering {
                    let input = theme.style("choose", "", "input", false);
                    let (lines, cursor) = dialog
                        .input
                        .view(usize::from(list.width.saturating_sub(8)), 1);
                    display.text(
                        Rect::new(list.x, list.y, list.width, 1),
                        Text::styled(
                            format!("filter: {}", lines.first().cloned().unwrap_or_default()),
                            input,
                        ),
                        101,
                        false,
                    );
                    display.highlight(Rect::new(list.x, list.y, list.width, 1), input, 101, true);
                    set_cursor(display, content, list.x + 8 + cursor.0 as u16, list.y);
                    list.y += 1;
                    list.height = list.height.saturating_sub(1);
                }
                let heights = vec![1; dialog.visible.len()];
                let visible = dialog.list.layout(
                    list,
                    &heights,
                    dialog.ensure_visible.then_some(dialog.cursor),
                );
                for item in visible {
                    let selected = item.index == dialog.cursor;
                    let style =
                        theme.selection("choose", "", if selected { "" } else { "text" }, selected);
                    let option = &dialog.options[dialog.visible[item.index]];
                    let label = if dialog.ordered && item.index < 9 {
                        format!("{}. {option}", item.index + 1)
                    } else {
                        option.clone()
                    };
                    let wrapped = super::render::wrap(
                        Line::raw(label),
                        usize::from(item.area.width.saturating_sub(2)).max(1),
                    );
                    let label = format!(
                        " {}",
                        wrapped.first().map_or(String::new(), ToString::to_string)
                    );
                    display.fill(item.area, " ", style, 101);
                    display.text(item.area, Text::styled(label, style), 101, true);
                    display.interact(
                        item.area,
                        102,
                        true,
                        false,
                        Some(message(Hit::Choice(item.index))),
                    );
                }
                display.interact(list, 102, false, true, Some(message(Hit::Scroll)));
                dialog.ensure_visible = false;
            }
            Self::Help(dialog) => {
                let frame = center(
                    area,
                    usize::from(area.width.min(90).saturating_sub(2)),
                    usize::from(area.height.min(50).saturating_sub(2)),
                );
                if frame.width <= 2 || frame.height <= 2 {
                    display.interact(area, 99, true, true, None);
                    return;
                }
                let content = border(display, area, frame, "help", theme, 100, false);
                let dimmed = theme.style("help", "", "dimmed", false);
                let shortcut = theme.style("help", "", "shortcut", false);
                display.fill(content, " ", dimmed, 101);
                display.text(
                    Rect::new(content.x, content.y, content.width, 1),
                    Text::styled("  Keybindings  ", theme.style("help", "", "title", false)),
                    101,
                    false,
                );
                let (input, cursor) = dialog.input.view(40, 1);
                let value = input.first().cloned().unwrap_or_default();
                let text = if value.is_empty() { "search" } else { &value };
                display.text(
                    Rect::new(content.x, content.y + 1, content.width, 1),
                    Text::from(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(
                            "/ ",
                            ratatui::style::Style::new().fg(ratatui::style::Color::Indexed(7)),
                        ),
                        Span::styled(
                            text.to_owned(),
                            if value.is_empty() { dimmed } else { shortcut },
                        ),
                        Span::raw(" "),
                        Span::styled(
                            " ".repeat(40usize.saturating_sub(text.width())),
                            if value.is_empty() { dimmed } else { shortcut },
                        ),
                    ])),
                    101,
                    false,
                );
                if dialog.filtering {
                    display.cursor = Some((content.x + 4 + cursor.0 as u16, content.y + 1));
                }
                let query = dialog.input.value().trim().to_lowercase();
                let mut groups: Vec<_> = dialog
                    .groups
                    .iter()
                    .filter_map(|group| {
                        let entries: Vec<_> = group
                            .entries
                            .iter()
                            .filter(|entry| {
                                query.is_empty()
                                    || group.name.to_lowercase().contains(&query)
                                    || entry.key.to_lowercase().contains(&query)
                                    || entry.description.to_lowercase().contains(&query)
                            })
                            .cloned()
                            .collect();
                        (!entries.is_empty()).then(|| help::Group {
                            name: group.name.clone(),
                            entries,
                        })
                    })
                    .collect();
                // kkui uses a nil filtered slice for zero matches, which shows
                // the complete catalog again while retaining the search text.
                if groups.is_empty() {
                    groups.clone_from(&dialog.groups);
                }
                let lines = help::grid(&groups, content.width.into(), theme);
                let height = content.height.saturating_sub(3);
                dialog.scroll = dialog.scroll.min(lines.len().saturating_sub(height.into()));
                let list = Rect::new(content.x, content.y + 3, content.width, height);
                display.text(
                    list,
                    Text::from(
                        lines
                            .into_iter()
                            .skip(dialog.scroll)
                            .take(height.into())
                            .collect::<Vec<_>>(),
                    ),
                    101,
                    false,
                );
                display.interact(list, 102, false, true, Some(message(Hit::Scroll)));
                display.highlight(content, dimmed, 101, true);
            }
        }
    }
}

impl Choice {
    fn selected(&self) -> Option<String> {
        self.visible
            .get(self.cursor)
            .map(|&index| self.options[index].clone())
    }
}

impl Confirmation {
    fn apply(&self) -> Outcome {
        if self.selected != 0 {
            return Outcome::Close(None);
        }
        if !self.loaded {
            return Outcome::Changed;
        }
        Outcome::Execute(Request::new(self.command, std::iter::empty::<&str>()))
    }
}

fn lua_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => "nil".into(),
        _ => value.to_string(),
    }
}

pub(super) fn center(area: Rect, width: usize, height: usize) -> Rect {
    let width = width.min(usize::from(area.width)) as u16;
    let height = height.min(usize::from(area.height)) as u16;
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

pub(super) fn set_cursor<M: Clone>(display: &mut Display<M>, area: Rect, x: u16, y: u16) {
    if area.width > 0 && area.height > 0 {
        display.cursor = Some((x.min(area.right() - 1), y.min(area.bottom() - 1)));
    }
}

pub(super) fn border<M: Clone>(
    display: &mut Display<M>,
    screen: Rect,
    frame: Rect,
    scope: &str,
    theme: &Theme,
    z: i32,
    rounded: bool,
) -> Rect {
    let style = theme.style(scope, "", "border", false);
    display.interact(screen, z - 1, true, true, None);
    display.fill(frame, " ", theme.style(scope, "", "", false), z);
    if frame.width < 2 || frame.height < 2 {
        return Rect::new(frame.x, frame.y, 0, 0);
    }
    let width = usize::from(frame.width - 2);
    let (tl, tr, bl, br) = if rounded {
        ('╭', '╮', '╰', '╯')
    } else {
        ('┌', '┐', '└', '┘')
    };
    let mut lines = vec![Line::styled(
        format!("{tl}{}{tr}", "─".repeat(width)),
        style,
    )];
    for _ in 0..frame.height - 2 {
        lines.push(Line::from(vec![
            Span::styled("│", style),
            Span::raw(" ".repeat(width)),
            Span::styled("│", style),
        ]));
    }
    lines.push(Line::styled(
        format!("{bl}{}{br}", "─".repeat(width)),
        style,
    ));
    display.text(frame, Text::from(lines), z, true);
    Rect::new(frame.x + 1, frame.y + 1, frame.width - 2, frame.height - 2)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn help_cells_and_cursor_match_reference() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Entry {
            label: String,
            desc: String,
            overridden: bool,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Group {
            name: String,
            entries: Vec<Entry>,
        }
        #[derive(serde::Deserialize)]
        struct Fixture {
            width: u16,
            height: u16,
            theme: String,
            groups: Vec<Group>,
            query: String,
            filtering: bool,
            scroll: usize,
            cursor: Option<(u16, u16)>,
            expected: String,
        }
        let fixtures: Vec<Fixture> =
            serde_json::from_str(include_str!("assets/help-display.json")).unwrap();
        let mut failures = Vec::new();
        for fixture in fixtures {
            let theme = Theme::parse(&fixture.theme, true).unwrap();
            let groups = fixture
                .groups
                .into_iter()
                .map(|group| help::Group {
                    name: group.name,
                    entries: group
                        .entries
                        .into_iter()
                        .map(|entry| help::Entry {
                            key: entry.label,
                            description: entry.desc,
                            overridden: entry.overridden,
                        })
                        .collect(),
                })
                .collect();
            let mut dialog = Overlay::Help(Help {
                groups,
                input: Input::new(&fixture.query, false),
                filtering: fixture.filtering,
                scroll: fixture.scroll,
            });
            let area = Rect::new(0, 0, fixture.width, fixture.height);
            let mut display = Display::default();
            dialog.render(&mut display, area, &theme, |hit| hit);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            display.render(&mut buffer).unwrap();
            let context = format!(
                "help {}x{} query={:?} filtering={} scroll={}",
                fixture.width, fixture.height, fixture.query, fixture.filtering, fixture.scroll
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
    fn choice_cells_match_go_reference_including_blending_and_narrow_windows() {
        #[derive(serde::Deserialize, Debug)]
        struct Fixture {
            width: u16,
            height: u16,
            theme: String,
            filter: String,
            ordered: bool,
            expected: String,
        }
        let fixtures: Vec<Fixture> =
            serde_json::from_str(include_str!("assets/choose.json")).unwrap();
        for fixture in fixtures {
            let mut theme = Theme::parse(&fixture.theme, true).unwrap();
            theme.background_blend = 0.4;
            theme.terminal.background = Some(crate::tui::theme::colors::Rgb([16; 3]));
            let mut dialog = Overlay::from_lua(
                1,
                "choose",
                &json!([{
                    "title": "Choose", "ordered": fixture.ordered,
                    "options": ["one", "two 界", "three longer option"]
                }]),
            )
            .unwrap();
            dialog.action("choose.move_down");
            if !fixture.filter.is_empty() {
                dialog.action("choose.filter");
                dialog.paste(&fixture.filter);
            }
            let area = Rect::new(0, 0, fixture.width, fixture.height);
            let mut display = Display::default();
            dialog.render(&mut display, area, &theme, |_| ());
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            display.render(&mut buffer).unwrap();
            crate::tui::render::assert_reference(
                &buffer,
                &fixture.expected,
                &format!("{fixture:?}"),
            );
        }
    }

    #[test]
    fn choice_forms_filter_cancel_and_ordered_shortcuts_match_lua_api() {
        for arguments in [
            json!(["one", "two"]),
            json!([["one", "two"]]),
            json!([{ "options": ["one", "two"] }]),
        ] {
            let mut dialog = Overlay::from_lua(1, "choose", &arguments).unwrap();
            dialog.action("choose.move_down");
            assert_eq!(
                dialog.action("choose.apply"),
                Outcome::Close(Some("two".into()))
            );
        }
        let mut dialog = Overlay::from_lua(
            2,
            "choose",
            &json!([{ "options": ["one", "two"], "ordered": true }]),
        )
        .unwrap();
        dialog.action("choose.filter");
        dialog.paste("two");
        assert_eq!(dialog.action("choose.cancel"), Outcome::Changed);
        assert_eq!(
            dialog
                .key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::empty()), 40)
                .1,
            Outcome::Close(Some("two".into()))
        );
        assert_eq!(dialog.action("choose.cancel"), Outcome::Close(None));
    }

    #[test]
    fn input_distinguishes_cancel_from_empty_submission() {
        let mut dialog = Overlay::from_lua(3, "input", &json!([])).unwrap();
        assert_eq!(
            dialog.action("input.apply"),
            Outcome::Close(Some(String::new()))
        );
        assert_eq!(dialog.action("input.cancel"), Outcome::Close(None));
    }
}
