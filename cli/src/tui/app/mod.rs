use std::path::PathBuf;

use ansi_to_tui::IntoText as _;
use crossterm::event::Event;
use crossterm::event::KeyEventKind;
use crossterm::event::MouseButton;
use crossterm::event::MouseEventKind;
use ratatui::layout::Rect;
use ratatui::text::Text;

use super::annotation::model as annotation;
use super::backend;
use super::bindings::Dispatcher;
use super::bindings::Leak;
use super::bindings::Resolution;
use super::bindings::Scope;
use super::bookmark_pane;
use super::bookmarks;
use super::command::Request;
use super::config::Configuration;
use super::details;
use super::history;
use super::history::Revisions;
use super::history::Ticket;
use super::input;
use super::input::Input;
use super::layout::List;
use super::layout::Placement;
use super::layout::Split;
use super::operations;
use super::operations::Applied;
use super::oplog::OperationLog;
use super::overlay;
use super::overlay::Overlay;
use super::recall::Histories;
use super::render::Display;
use super::render::MouseKind;
use super::render::MouseResult;
use super::revset;
use super::suggestions;
use super::theme::Theme;

mod actions;
mod annotation_actions;
mod bookmark_actions;
mod bookmark_pane_actions;
mod details_actions;
mod diff_actions;
mod file_actions;
mod graph_actions;
mod navigation;
mod picker_actions;
mod revset_actions;
#[cfg(test)]
mod tests;
mod view;
mod workspace_actions;

#[derive(Clone, Debug)]
pub enum Read {
    Workspaces(u64),
    RevsetSource {
        generation: u64,
        source: revset::Source,
    },
    RevsetValidation {
        generation: u64,
        edit: u64,
        value: String,
    },
    Annotation {
        id: u64,
        kind: annotation::Read,
    },
    StartupOperation,
    History(Ticket),
    Preview(u64),
    Description(u64, String),
    BookmarkSuggestions(u64),
    CommandCompletion {
        generation: u64,
        value: String,
        cursor: usize,
    },
    BookmarkPane(u64),
    BookmarkTrack {
        generation: u64,
        selection: Vec<(bookmarks::Bookmark, bookmark_pane::Node)>,
    },
    Files(u64),
    Picker {
        id: u64,
        source: super::picker::Source,
    },
    Menu {
        id: u64,
        kind: super::menu::Read,
    },
    Evolution(u64),
    Oplog(u64),
    Confirmation(u64),
    Details {
        operation: u64,
        generation: u64,
    },
    Highlights(u64),
    Parents(u64),
    AbsorbDefaults(u64),
    AbsorbTargets(u64),
    AbandonTargets(u64),
    WorkspaceAncestors {
        dialog: u64,
        bounded: bool,
    },
    Navigate {
        query: u64,
        selection: u64,
        ensure_view: bool,
    },
    Diff,
    DiffLoaded {
        generation: u64,
        request: Request,
    },
    DiffSummary(u64),
    DiffFile {
        generation: u64,
        file_generation: u64,
        path: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub enum Effect {
    HistoryMore(Ticket),
    Menu {
        id: u64,
        request: Request,
        workspace: PathBuf,
    },
    Read {
        kind: Read,
        request: Request,
        workspace: PathBuf,
    },
    Snapshot(Ticket),
    Execute {
        applied: Applied,
        abandon_checked: Vec<(String, String)>,
        workspace: PathBuf,
        operation_generation: u64,
        selection_generation: u64,
    },
    Shell {
        command: String,
        workspace: PathBuf,
    },
    PromptCommand(PromptCommand),
    Paste,
    Copy(String),
    CopyAnnotation {
        id: u64,
        version: u64,
        count: usize,
        text: String,
    },
    Quit,
    Suspend,
}

#[derive(Clone, Debug)]
pub enum Reply {
    AnnotationCopied {
        id: u64,
        version: u64,
        count: usize,
        result: Result<(), String>,
    },
    PromptCommand {
        command: PromptCommand,
        result: Result<(), String>,
    },
    Menu {
        id: u64,
        workspace: PathBuf,
        request: Request,
        result: Result<Vec<u8>, String>,
    },
    Read {
        kind: Read,
        workspace: PathBuf,
        result: Result<Vec<u8>, String>,
    },
    Snapshot {
        ticket: Ticket,
        result: Result<String, String>,
        cancelled: bool,
    },
    Executed {
        workspace: PathBuf,
        applied: Applied,
        abandon_checked: Vec<(String, String)>,
        operation_generation: u64,
        selection_generation: u64,
        result: Result<Vec<u8>, String>,
    },
}

#[derive(Clone, Debug, Default)]
pub struct TextView {
    pub text: Text<'static>,
    pub offset: usize,
    pub horizontal_offset: usize,
    pub area: Rect,
    pub wrap: bool,
    pub max_width: usize,
    wrapped: Option<(u16, Vec<ratatui::text::Line<'static>>)>,
}

impl TextView {
    pub fn set(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.text = bytes.into_text().map_err(|error| error.to_string())?;
        self.max_width = self.text.width();
        self.offset = 0;
        self.horizontal_offset = 0;
        self.wrapped = None;
        Ok(())
    }

    pub fn scroll(&mut self, amount: isize) {
        let height = usize::from(self.area.height);
        let maximum = self.lines().len().saturating_sub(height);
        self.offset = self.offset.saturating_add_signed(amount).min(maximum);
    }

    pub fn set_diff(&mut self, bytes: &[u8]) -> Result<(), String> {
        use unicode_width::UnicodeWidthStr as _;
        let mut bytes: Vec<_> = bytes
            .iter()
            .copied()
            .filter(|byte| *byte != b'\r')
            .collect();
        if bytes.is_empty() {
            bytes.extend_from_slice(b"(empty)");
        }
        self.set(&bytes)?;
        if bytes.ends_with(b"\n") {
            self.text.lines.push(ratatui::text::Line::default());
        }
        for line in &mut self.text.lines {
            let mut column = 0;
            for span in &mut line.spans {
                let mut parts = span.content.split('\t');
                let first = parts.next().unwrap_or_default();
                let mut expanded = first.to_owned();
                column += first.width();
                for part in parts {
                    let count = 4 - column % 4;
                    expanded.extend(std::iter::repeat_n(' ', count));
                    expanded.push_str(part);
                    column += count + part.width();
                }
                span.content = expanded.into();
            }
        }
        self.max_width = self.text.width();
        Ok(())
    }

    pub fn lines(&mut self) -> &[ratatui::text::Line<'static>] {
        use ratatui::text::Line;
        use ratatui::text::Span;
        use unicode_width::UnicodeWidthStr as _;
        if !self.wrap {
            return &self.text.lines;
        }
        let width = self.area.width.max(1);
        if self
            .wrapped
            .as_ref()
            .is_some_and(|cached| cached.0 == width)
        {
            return &self.wrapped.as_ref().unwrap().1;
        }
        let mut lines = Vec::new();
        for line in &self.text.lines {
            let mut spans = Vec::new();
            let mut columns = 0;
            for grapheme in line.styled_graphemes(self.text.style) {
                let size = grapheme.symbol.width();
                if columns > 0 && columns + size > usize::from(width) {
                    lines.push(Line::from(std::mem::take(&mut spans)));
                    columns = 0;
                }
                spans.push(Span::styled(grapheme.symbol.to_owned(), grapheme.style));
                columns += size;
            }
            lines.push(Line::from(spans));
        }
        &self.wrapped.insert((width, lines)).1
    }
}

#[derive(Clone, Debug)]
pub struct Describe {
    pub revision: operations::Revision,
    pub input: Input,
    pub original: String,
    pub loaded: bool,
    pub discard_confirmation: bool,
    pub discard_selected: bool,
}

#[derive(Clone, Debug)]
pub enum Operation {
    Rewrite(operations::Rewrite),
    Squash(operations::Squash),
    NewBetween(operations::NewBetween),
    SetParents(operations::SetParents),
    Abandon(operations::Abandon),
    Absorb(operations::Absorb),
    DiffRange(operations::DiffRange),
    Describe(Describe),
    Details(details::Details),
    Evolution(history::Evolution),
    SetBookmark(bookmarks::Set),
    BookmarkTarget(bookmarks::Target),
}

impl Operation {
    fn selects_revisions(&self) -> bool {
        match self {
            Self::Rewrite(_)
            | Self::Squash(_)
            | Self::NewBetween(_)
            | Self::SetParents(_)
            | Self::Abandon(_)
            | Self::Absorb(_)
            | Self::DiffRange(_)
            | Self::BookmarkTarget(_) => true,
            Self::Evolution(operation) => operation.restoring,
            Self::Details(_) | Self::Describe(_) | Self::SetBookmark(_) => false,
        }
    }

    fn scope(&self) -> &'static str {
        match self {
            Self::Rewrite(operation) => match operation.kind {
                operations::RewriteKind::Rebase => "revisions.rebase",
                operations::RewriteKind::Revert => "revisions.revert",
                operations::RewriteKind::Duplicate => "revisions.duplicate",
            },
            Self::Squash(_) => "revisions.squash",
            Self::NewBetween(_) => "revisions.new_between",
            Self::SetParents(_) => "revisions.set_parents",
            Self::Abandon(_) => "revisions.abandon",
            Self::Absorb(_) => "revisions.absorb",
            Self::DiffRange(_) => "revisions.diff_range",
            Self::Describe(operation) if operation.discard_confirmation => {
                "revisions.inline_describe.confirmation"
            }
            Self::Describe(_) => "revisions.inline_describe",
            Self::Details(_) => "revisions.details",
            Self::Evolution(operation) if operation.restoring => "revisions.evolog.restore",
            Self::Evolution(_) => "revisions.evolog",
            Self::SetBookmark(_) => "revisions.set_bookmark",
            Self::BookmarkTarget(_) => "revisions.bookmark_target",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Files,
    Revset,
    Search,
    Kk,
    Shell,
}

#[derive(Clone, Debug)]
pub struct Prompt {
    pub command_completion: Option<super::command_completion::Completion>,
    pub kind: PromptKind,
    pub input: Input,
    pub suggestions: Option<suggestions::Suggestions>,
    pub completion: Option<revset::Editor>,
    pub prefix: Option<super::prefix_suggestions::PrefixSuggestions>,
    edit_generation: u64,
}

#[derive(Clone, Debug)]
pub struct PromptCommand {
    pub kind: PromptKind,
    pub line: String,
    pub request: Option<Request>,
    pub environment: std::collections::BTreeMap<String, String>,
    pub workspace: PathBuf,
    pub generation: u64,
}

impl Prompt {
    fn new(kind: PromptKind, value: &str) -> Self {
        Self {
            command_completion: (kind == PromptKind::Kk)
                .then(super::command_completion::Completion::new),
            kind,
            input: Input::new(value, false),
            suggestions: None,
            completion: None,
            prefix: None,
            edit_generation: 0,
        }
    }

    fn edited(&mut self) {
        self.edit_generation = self.edit_generation.wrapping_add(1);
        if let Some(prefix) = &mut self.prefix {
            prefix.edited(&self.input.value());
        }
        if let Some(completion) = &mut self.completion {
            completion.edited(&self.input.value());
        }
        if let Some(suggestions) = &mut self.suggestions {
            suggestions.search(&self.input.value());
        }
    }
}

#[derive(Clone, Debug)]
pub enum MouseAction {
    CommandHistory(usize),
    RevsetCompletion(revset::Hit),
    Annotation(annotation::Hit),
    BookmarkPane(bookmark_pane::Hit),
    Evolution(usize),
    EvolutionScroll,
    Oplog(usize),
    OplogScroll,
    Overlay(overlay::Hit),
    Revision(usize),
    File(usize),
    DetailsScroll,
    DetailsConfirmation(usize),
    DescribeConfirmation(usize),
    HistoryScroll,
    PreviewScroll,
    DiffScroll,
    Separator,
    Revset,
}

struct PendingSearch {
    start: usize,
    next: usize,
    backwards: bool,
}

enum Startup {
    ReadingOperation,
    Failed,
    Ready(String),
    Complete,
}

pub struct App {
    startup: Startup,
    pub working_directory: PathBuf,
    files: Option<super::file_search::Files>,
    pub config: Configuration,
    pub theme: Theme,
    backend_colors: toml::Table,
    pub revisions: Revisions,
    affected_changes: Vec<String>,
    pub operation: Option<Operation>,
    ace_jump: Option<super::ace_jump::Jump>,
    pub prompt: Option<Prompt>,
    prompt_generation: u64,
    pub preview: TextView,
    pub preview_visible: bool,
    pub split: Split,
    bookmark_pane: bookmark_pane::Pane,
    pub diff: Option<super::diff::Diff>,
    pub annotation: Option<annotation::Review>,
    diff_generation: u64,
    pub overlay: Option<Overlay>,
    pub oplog: Option<OperationLog>,
    pub dialog_results: std::collections::BTreeMap<u64, Option<String>>,
    pub status_expanded: bool,
    status_truncated: bool,
    status_mode: String,
    pub search: String,
    pending_search: Option<PendingSearch>,
    workspace_jump: Option<(String, Vec<String>)>,
    pub flash: super::flash::Flash,
    pub write_busy: bool,
    pub executing: bool,
    pub refresh_failed: bool,
    password: Option<super::password::Password>,
    pub size: Rect,
    pub history_list: List,
    pub history_height: u16,
    pub histories: Histories,
    pub display: Display<MouseAction>,
    dispatcher: Dispatcher,
    effects: Vec<Effect>,
    log_template: String,
    workspace_template: String,
    default_revset: String,
    revset_aliases: std::collections::BTreeMap<String, String>,
    revset_history: Vec<String>,
    revset_draft: Option<String>,
    maximum_log_count: usize,
    ensure_visible: bool,
    dragging: Option<Rect>,
    split_area: Rect,
    operation_generation: u64,
    operation_query_generation: u64,
    preview_generation: u64,
    oplog_generation: u64,
    select_after_refresh: Option<navigation::RefreshSelection>,
    selection_generation: u64,
    navigation_generation: u64,
    pub refresh_count: u64,
    pub close_count: u64,
    pub last_closed_applied: bool,
    next_dialog: u64,
}

impl App {
    #[cfg(test)]
    pub fn initialize(workspace: PathBuf, config: Configuration) -> Result<Self, String> {
        Self::initialize_with_dark_mode(workspace, config, true, None)
    }

    pub fn initialize_with_dark_mode(
        workspace: PathBuf,
        config: Configuration,
        dark: bool,
        revset: Option<&str>,
    ) -> Result<Self, String> {
        let theme = Theme::resolve(&config, dark, &toml::Table::new())?;
        let dispatcher = Dispatcher::new(
            config
                .bindings
                .iter()
                .filter(|binding| !binding.scope.is_empty() && !binding.action.is_empty())
                .cloned()
                .collect(),
        )?;
        let percent = config
            .number(&["preview", "width_percentage"])
            .unwrap_or(50.0);
        let placement = match config
            .get(&["preview", "position"])
            .and_then(toml::Value::as_str)
        {
            Some("bottom") => Placement::Bottom,
            Some("right") => Placement::Right,
            _ => Placement::Auto,
        };
        let maximum_log_count = config
            .get(&["limit"])
            .and_then(toml::Value::as_integer)
            .unwrap_or(0)
            .max(0) as usize;
        let revset = revset
            .or_else(|| {
                config
                    .get(&["revisions", "revset"])
                    .and_then(toml::Value::as_str)
            })
            .unwrap_or("")
            .to_owned();
        let mut app = Self {
            startup: Startup::ReadingOperation,
            affected_changes: Vec::new(),
            flash: super::flash::Flash::new(std::time::Duration::from_secs(
                config
                    .get(&["ui", "flash_message_display_seconds"])
                    .and_then(toml::Value::as_integer)
                    .unwrap_or(4)
                    .max(0) as u64,
            )),
            write_busy: false,
            executing: false,
            refresh_failed: false,
            password: None,
            working_directory: workspace.clone(),
            files: None,
            histories: Histories::new(config.paths.history.clone()),
            preview_visible: config
                .get(&["preview", "show_at_start"])
                .and_then(toml::Value::as_bool)
                .unwrap_or(false),
            config,
            theme,
            backend_colors: toml::Table::new(),
            revisions: Revisions::new(workspace, revset.clone()),
            dispatcher,
            operation: None,
            ace_jump: None,
            prompt: None,
            prompt_generation: 0,
            preview: TextView::default(),
            split: Split::new(percent, placement),
            bookmark_pane: bookmark_pane::Pane::new(),
            diff: None,
            annotation: None,
            diff_generation: 0,
            overlay: None,
            oplog: None,
            dialog_results: std::collections::BTreeMap::new(),
            status_expanded: false,
            status_truncated: false,
            status_mode: String::new(),
            search: String::new(),
            pending_search: None,
            workspace_jump: None,
            size: Rect::default(),
            history_list: List::default(),
            history_height: 0,
            display: Display::default(),
            effects: Vec::new(),
            log_template: String::new(),
            workspace_template: "builtin_workspace_list".into(),
            default_revset: revset,
            revset_aliases: std::collections::BTreeMap::new(),
            revset_history: Vec::new(),
            revset_draft: None,
            maximum_log_count,
            ensure_visible: true,
            dragging: None,
            split_area: Rect::default(),
            operation_generation: 0,
            operation_query_generation: 0,
            preview_generation: 0,
            oplog_generation: 0,
            select_after_refresh: None,
            selection_generation: 0,
            navigation_generation: 0,
            refresh_count: 0,
            close_count: 0,
            last_closed_applied: false,
            next_dialog: 0,
        };
        app.read(Read::StartupOperation, backend::operation_id());
        Ok(app)
    }

    pub fn has_pending_effects(&self) -> bool {
        !self.effects.is_empty()
    }

    pub fn drain_effects(&mut self) -> Vec<Effect> {
        if let Some(prompt) = &mut self.prompt
            && let Some(completion) = &mut prompt.command_completion
            && let Some(arguments) = completion.query(&prompt.input)
        {
            let kind = Read::CommandCompletion {
                generation: self.prompt_generation,
                value: prompt.input.value(),
                cursor: prompt.input.cursor,
            };
            self.read(kind, Request::new("--", arguments));
        }
        std::mem::take(&mut self.effects)
    }

    fn resolve_theme(&self, config: &Configuration) -> Result<Theme, String> {
        let mut theme = Theme::resolve(config, self.theme.terminal.dark, &self.backend_colors)?;
        theme.terminal = self.theme.terminal.clone();
        Ok(theme)
    }

    fn install_theme(&mut self, theme: Theme) {
        self.theme = theme;
        if let Some(review) = &mut self.annotation {
            review.theme_changed();
        }
    }

    pub fn terminal_appearance(&mut self, appearance: super::terminal::input::Appearance) {
        use super::terminal::input::Appearance;
        let previous = self.theme.terminal.clone();
        match appearance {
            Appearance::Dark(dark) => self.theme.terminal.dark = dark,
            Appearance::Background(background) => {
                self.theme.terminal.background = Some(background);
                self.theme.terminal.dark = background.is_dark();
            }
            Appearance::Palette(slot, color) => {
                self.theme.terminal.palette.insert(slot, color);
            }
            Appearance::Foreground(_) | Appearance::Mode(_) => return,
        }
        if previous.dark != self.theme.terminal.dark
            || (self.theme.background_blend > 0.0 && previous != self.theme.terminal)
        {
            match self.resolve_theme(&self.config) {
                Ok(theme) => self.install_theme(theme),
                Err(error) => self.flash.error(error),
            }
        }
    }

    pub fn set_theme(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("theme name is required".into());
        }
        let mut config = self.config.clone();
        let ui = config
            .document
            .get_mut("ui")
            .and_then(toml::Value::as_table_mut)
            .ok_or("ui configuration is missing")?;
        let mut variants = match ui.get("theme") {
            Some(toml::Value::Table(variants)) => variants.clone(),
            Some(toml::Value::String(previous)) => toml::Table::from_iter([
                ("light".into(), previous.clone().into()),
                ("dark".into(), previous.clone().into()),
            ]),
            _ => toml::Table::new(),
        };
        variants.insert(
            if self.theme.terminal.dark {
                "dark"
            } else {
                "light"
            }
            .into(),
            name.into(),
        );
        ui.insert("theme".into(), variants.into());
        let theme = self.resolve_theme(&config)?;
        self.config = config;
        self.install_theme(theme);
        Ok(())
    }

    fn finish_overlay(&mut self, value: Option<String>) {
        self.workspace_jump = None;
        if let Some(overlay) = self.overlay.take() {
            if let Overlay::Choose(dialog) = &overlay {
                if let Some(failure) = &dialog.command_failure {
                    if value.as_deref() == Some(failure.retry_label)
                        && failure.workspace == self.revisions.workspace
                    {
                        if let Some(request) = &failure.retry {
                            self.execute(Applied {
                                request: request.clone(),
                                interactive: false,
                                select: None,
                                display_diff: false,
                                keep_operation: false,
                                on_success: None,
                            });
                        }
                    }
                    self.dispatcher.reset();
                    return;
                }
            }
            if let Some(id) = overlay.id() {
                if self
                    .bookmark_pane
                    .rename
                    .as_ref()
                    .is_some_and(|rename| rename.id == id)
                {
                    let rename = self.bookmark_pane.rename.take().unwrap();
                    if let Some(value) = value
                        .map(|value| value.trim().to_owned())
                        .filter(|value| !value.is_empty() && value != &rename.name)
                    {
                        self.bookmark_pane.selection_hint = Some(value.clone());
                        self.run_pane_requests(vec![Request::new(
                            "bookmark",
                            ["rename", &rename.name, &value],
                        )]);
                    }
                } else {
                    self.dialog_results.insert(id, value);
                }
            }
            self.close_count = self.close_count.wrapping_add(1);
            self.last_closed_applied = false;
        }
        self.dispatcher.reset();
    }

    fn overlay_outcome(&mut self, outcome: overlay::Outcome) -> bool {
        match outcome {
            overlay::Outcome::NavigateWorkspace { commit, parents } => {
                self.finish_overlay(None);
                self.pending_search = None;
                self.select_after_refresh = None;
                self.workspace_jump = Some((commit, parents));
                self.continue_workspace_jump();
            }
            overlay::Outcome::MoveBookmark(name) => {
                self.finish_overlay(None);
                if let Some(revision) = self.current() {
                    self.focus_primary();
                    self.start_operation(Operation::BookmarkTarget(bookmarks::Target {
                        revision,
                        name: Some(name),
                    }));
                }
            }
            overlay::Outcome::RefreshWorkspaces => self.refresh_workspaces(),
            overlay::Outcome::Pick { value, force } => self.apply_picked(value, force),
            overlay::Outcome::ExecuteMenu { request, id, close } => {
                if close {
                    self.finish_overlay(None);
                    self.last_closed_applied = true;
                }
                self.effects.push(Effect::Menu {
                    id,
                    request,
                    workspace: self.revisions.workspace.clone(),
                });
            }
            overlay::Outcome::Execute(request) => {
                self.finish_overlay(None);
                self.execute(Applied {
                    request,
                    interactive: false,
                    select: None,
                    display_diff: false,
                    keep_operation: false,
                    on_success: None,
                });
            }
            overlay::Outcome::Close(value) => self.finish_overlay(value),
            overlay::Outcome::Changed => {}
            overlay::Outcome::Unhandled => return false,
        }
        true
    }

    pub fn record_affected_changes(&mut self, workspace: &std::path::Path, output: Option<&str>) {
        if workspace != self.revisions.workspace {
            return;
        }
        self.affected_changes = output
            .into_iter()
            .flat_map(str::lines)
            .filter(|line| line.starts_with(' '))
            .filter_map(|line| line.split_whitespace().next())
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| matches!(byte, b'k'..=b'z')))
            .map(str::to_owned)
            .collect();
    }

    #[cfg(test)]
    pub fn change_workspace(&mut self, workspace: PathBuf) {
        self.affected_changes.clear();
        self.annotation = None;
        self.set_prompt(None);
        self.revset_draft = None;
        self.bookmark_pane = bookmark_pane::Pane::new();
        self.split.focused = false;
        self.files = None;
        self.working_directory = workspace.clone();
        self.ace_jump = None;
        self.finish_overlay(None);
        self.close_operation();
        self.revisions.change_workspace(workspace);
        self.revisions.rows.clear();
        self.revisions.checked.clear();
        self.revisions.cursor = 0;
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview = TextView::default();
        self.history_list = List::default();
        self.close_diff();
        self.oplog = None;
        self.oplog_generation = self.oplog_generation.wrapping_add(1);
        self.select_after_refresh = None;
        self.ensure_visible = true;
        self.refresh(true);
    }

    fn read(&mut self, mut kind: Read, request: Request) {
        if matches!(kind, Read::Diff) {
            self.diff_generation = self.diff_generation.wrapping_add(1);
            kind = Read::DiffLoaded {
                generation: self.diff_generation,
                request: request.clone(),
            };
        }
        if let Read::Navigate {
            query, selection, ..
        } = &mut kind
        {
            self.navigation_generation = self.navigation_generation.wrapping_add(1);
            *query = self.navigation_generation;
            *selection = self.selection_generation;
        }
        if let Read::Highlights(generation)
        | Read::AbsorbDefaults(generation)
        | Read::AbsorbTargets(generation)
        | Read::AbandonTargets(generation) = &mut kind
        {
            self.operation_query_generation = self.operation_query_generation.wrapping_add(1);
            *generation = self.operation_query_generation;
        }
        self.effects.push(Effect::Read {
            kind,
            request,
            workspace: self.revisions.workspace.clone(),
        });
    }

    fn snapshot(&mut self) {
        if matches!(self.startup, Startup::ReadingOperation | Startup::Failed) {
            return;
        }
        if let Some(ticket) = self.revisions.request_snapshot() {
            self.effects.push(Effect::Snapshot(ticket));
        }
    }

    pub fn refresh(&mut self, snapshot: bool) {
        self.refresh_with_minimum(snapshot, self.revisions.rows.len());
    }

    pub(super) fn reload_history_page(&mut self) {
        // Replace the entire visible prefix, including the requested next page.
        let minimum = self
            .revisions
            .rows
            .len()
            .saturating_add(self.log_batch_size().unwrap_or(1));
        self.request_history(minimum);
    }

    fn refresh_with_minimum(&mut self, snapshot: bool, minimum_rows: usize) {
        self.workspace_jump = None;
        self.pending_search = None;
        if matches!(self.startup, Startup::Failed) {
            self.startup = Startup::ReadingOperation;
            self.read(Read::StartupOperation, backend::operation_id());
        }
        self.request_bookmark_pane();
        if self.oplog.is_some() {
            self.request_oplog();
        }
        self.request_history(minimum_rows);
        if snapshot {
            self.snapshot();
        }
    }

    fn request_history(&mut self, minimum_rows: usize) {
        if !self.log_template.is_empty() && !matches!(self.startup, Startup::ReadingOperation) {
            let mut request = backend::log(
                &self.revisions.revset,
                self.maximum_log_count,
                &self.log_template,
            );
            if let Startup::Ready(operation) = &self.startup {
                request.history.as_mut().unwrap().operation = Some(operation.clone());
                request.global_args = vec!["--at-operation".into(), operation.into()];
            }
            self.startup = Startup::Complete;
            let ticket = self.revisions.request_recorded_with_minimum(minimum_rows);
            self.read(Read::History(ticket), request);
        }
    }

    fn current(&self) -> Option<operations::Revision> {
        self.revisions
            .selected()
            .map(|revision| operations::Revision {
                change: revision.change_id.clone(),
                commit: revision.commit_id.clone(),
            })
    }

    pub fn log_batch_size(&self) -> Option<usize> {
        if self
            .config
            .get(&["revisions", "log_batching"])
            .and_then(toml::Value::as_bool)
            == Some(false)
        {
            return None;
        }
        Some(
            self.config
                .get(&["revisions", "log_batch_size"])
                .and_then(toml::Value::as_integer)
                .filter(|size| *size > 0)
                .unwrap_or(50) as usize,
        )
    }

    pub(super) fn more_history(&mut self) {
        if let Some(ticket) = self.revisions.request_more() {
            self.effects.push(Effect::HistoryMore(ticket));
        }
    }

    pub fn history_batch(&mut self, ticket: &Ticket, batch: history::stream::Batch) -> bool {
        let published = self.revisions.append_stream(ticket, batch);
        if published {
            self.history_updated();
        } else if self.revisions.accepts(ticket) && self.revisions.stream_needs_more() {
            self.more_history();
        }
        published
    }

    pub fn history_failed(&mut self, ticket: &Ticket, error: String) {
        if self.write_busy && self.revisions.accepts(ticket) {
            self.refresh_failed = true;
        }
        if self.revisions.fail_stream(ticket, error) {
            self.fail_details_opening();
            self.workspace_jump = None;
            self.pending_search = None;
            self.refresh_count = self.refresh_count.wrapping_add(1);
            self.select_after_refresh = None;
        }
    }

    fn history_updated(&mut self) {
        self.continue_search();
        self.continue_workspace_jump();
        self.refresh_count = self.refresh_count.wrapping_add(1);
        if let Some(target) = self.select_after_refresh.take() {
            if self.revisions.error.is_none()
                && target.selection == self.selection_generation
                && let Some(index) = self.revision_index(&target.revision)
            {
                self.revisions.cursor = index;
                self.ensure_visible = true;
            }
        }
        if self
            .operation
            .as_ref()
            .is_some_and(Operation::selects_revisions)
        {
            self.sync_operation_target();
        }

        self.update_details_from_history();
        self.sync_bookmark_pane();
    }

    fn selected(&self) -> Vec<String> {
        if self.revisions.checked.is_empty() {
            self.current()
                .map(|current| vec![current.change])
                .unwrap_or_default()
        } else {
            self.revisions.checked.values().cloned().collect()
        }
    }

    fn selected_revisions(&self) -> Vec<operations::Revision> {
        if self.revisions.checked.is_empty() {
            self.current().into_iter().collect()
        } else {
            self.revisions
                .checked
                .iter()
                .map(|(commit, change)| operations::Revision {
                    change: change.clone(),
                    commit: commit.clone(),
                })
                .collect()
        }
    }

    fn start_operation(&mut self, operation: Operation) {
        self.workspace_jump = None;
        self.ace_jump = None;
        self.pending_search = None;
        self.diff_generation = self.diff_generation.wrapping_add(1);
        self.navigation_generation = self.navigation_generation.wrapping_add(1);
        self.operation_query_generation = self.operation_query_generation.wrapping_add(1);
        self.operation_generation = self.operation_generation.wrapping_add(1);
        self.operation = Some(operation);
        self.ensure_visible = true;
        self.dispatcher.reset();
    }

    fn close_operation(&mut self) {
        self.ace_jump = None;
        self.operation_query_generation = self.operation_query_generation.wrapping_add(1);
        if self.operation.is_some() {
            self.close_count = self.close_count.wrapping_add(1);
            self.last_closed_applied = false;
        }
        self.operation_generation = self.operation_generation.wrapping_add(1);
        self.operation = None;
        self.dispatcher.reset();
        self.revisions.description_draft = None;
    }

    pub(super) fn cancel_pending_absorb_targets(&mut self) {
        if let Some(Operation::Absorb(operation)) = &mut self.operation
            && operation.pending_selection()
        {
            operation.cancel_pending_selection();
            self.operation_query_generation = self.operation_query_generation.wrapping_add(1);
        }
    }

    fn execute(&mut self, applied: Applied) {
        let abandon_checked = if applied.request.command == "abandon" {
            self.revisions.checked.clone().into_iter().collect()
        } else {
            Vec::new()
        };
        self.effects.push(Effect::Execute {
            abandon_checked,
            applied,
            workspace: self.revisions.workspace.clone(),
            operation_generation: self.operation_generation,
            selection_generation: self.selection_generation,
        });
    }

    pub fn reply(&mut self, reply: Reply) {
        self.complete_reply(reply, true);
    }

    pub fn command_error(&mut self, error: String) {
        if self.write_busy {
            self.flash.defer_error(error);
        } else {
            self.flash.error(error);
        }
    }

    fn command_failed(&mut self, request: &Request, error: &str) -> bool {
        let Some(dialog) = overlay::CommandFailure::dialog(
            self.next_dialog.wrapping_add(1),
            self.revisions.workspace.clone(),
            request.clone(),
            error,
        ) else {
            return false;
        };
        self.flash.dismiss_error(error);
        self.finish_overlay(None);
        self.next_dialog = self.next_dialog.wrapping_add(1);
        self.overlay = Some(dialog);
        self.dispatcher.reset();
        true
    }

    pub fn complete_reply(&mut self, reply: Reply, report_error: bool) {
        let input_scopes = self.dispatcher.has_pending().then(|| self.scopes());
        self.handle_reply(reply, report_error);
        if input_scopes.is_some_and(|scopes| scopes != self.scopes()) {
            self.dispatcher.reset();
        }
    }

    fn handle_reply(&mut self, reply: Reply, report_error: bool) {
        match reply {
            Reply::AnnotationCopied {
                id,
                version,
                count,
                result,
            } => {
                if let Some(review) = self.annotation.as_mut().filter(|review| review.id == id) {
                    let label = if count == 1 {
                        "annotation"
                    } else {
                        "annotations"
                    };
                    match result {
                        Ok(()) => {
                            review.copied_version = version;
                            self.flash.message(format!("Copied {count} {label}"), false);
                        }
                        Err(error) => self.flash.error(format!("Failed to copy {label}: {error}")),
                    }
                }
            }
            Reply::PromptCommand { command, result } => {
                if command.workspace != self.revisions.workspace {
                    return;
                }
                self.refresh(false);
                if let Err(error) = result {
                    let handled = command
                        .request
                        .as_ref()
                        .is_some_and(|request| self.command_failed(request, &error));
                    if report_error && !handled {
                        self.command_error(error);
                    }
                    if handled {
                        return;
                    }
                    if command.generation == self.prompt_generation && self.prompt.is_none() {
                        self.open_command_prompt(command.kind, &command.line);
                    }
                }
            }
            Reply::Menu {
                id,
                workspace,
                request,
                result,
            } => {
                if workspace != self.revisions.workspace {
                    return;
                }
                if matches!(&self.overlay, Some(Overlay::Menu(menu)) if menu.id == id) {
                    self.finish_overlay(None);
                    self.last_closed_applied = true;
                }
                if let Err(error) = result {
                    let handled = self.command_failed(&request, &error);
                    if report_error && !handled {
                        self.command_error(error);
                    }
                }
                self.refresh(false);
            }
            Reply::Snapshot {
                ticket,
                result,
                cancelled,
            } => {
                let valid = self.revisions.accepts_snapshot(&ticket);
                if valid
                    && let (Startup::Ready(operation), Ok(latest)) = (&mut self.startup, &result)
                {
                    operation.clone_from(latest);
                }
                let failed = result.is_err() && !cancelled;
                let completion = self.revisions.complete_snapshot(&ticket, result, cancelled);
                let opening = valid
                    && matches!(&self.operation,
                    Some(Operation::Details(details)) if details.opening == Some(details::Opening::Snapshot));
                let mut refresh_recorded = completion.refresh_recorded;
                if opening {
                    if let Some(Operation::Details(details)) = &mut self.operation {
                        details.refresh_after_snapshot |= refresh_recorded;
                        refresh_recorded =
                            !self.revisions.syncing() && details.refresh_after_snapshot;
                    }
                }
                if opening && failed {
                    self.fail_details_opening();
                } else if opening && !self.revisions.syncing() {
                    if let Some(Operation::Details(details)) = &mut self.operation {
                        details.opening = Some(if refresh_recorded {
                            details::Opening::History
                        } else {
                            details::Opening::Files
                        });
                    }
                    if !refresh_recorded {
                        self.request_details();
                    }
                }
                if refresh_recorded {
                    self.refresh(false);
                }
                if let Some(ticket) = completion.next_snapshot {
                    self.effects.push(Effect::Snapshot(ticket));
                }
                if let Some(warning) = completion.warning {
                    self.flash.error(warning);
                }
            }
            Reply::Executed {
                abandon_checked,
                workspace,
                applied,
                operation_generation,
                selection_generation,
                result,
            } => {
                if workspace != self.revisions.workspace {
                    return;
                }
                match result {
                    Ok(bytes) if applied.display_diff => {
                        if operation_generation == self.operation_generation {
                            self.diff_generation = self.diff_generation.wrapping_add(1);
                            self.show_diff_from(&bytes, Some(applied.request));
                        }
                    }
                    Ok(_) => {
                        for (commit, change) in abandon_checked {
                            if self.revisions.checked.get(&commit) == Some(&change) {
                                self.revisions.checked.shift_remove(&commit);
                            }
                        }
                        let current_operation = self.operation_generation == operation_generation;
                        if self.operation_generation == operation_generation {
                            if applied.keep_operation {
                                if let Some(Operation::Details(details)) = &mut self.operation {
                                    details.confirmation = None;
                                }
                            } else {
                                self.close_operation();
                                self.last_closed_applied = true;
                            }
                        }
                        if self.selection_generation == selection_generation {
                            self.select_after_refresh =
                                applied.select.map(|revision| navigation::RefreshSelection {
                                    revision,
                                    selection: self.selection_generation,
                                });
                        }
                        // A saved inline draft can continue in the terminal
                        // editor. Never reopen an older operation after the user
                        // has closed it or started a different one while saving.
                        if let Some(next) = applied.on_success.filter(|_| current_operation) {
                            self.execute(*next);
                        }
                        self.refresh(false);
                        self.request_preview();
                    }
                    Err(error) => {
                        self.refresh(false);
                        let handled = self.command_failed(&applied.request, &error);
                        if report_error && !handled {
                            self.command_error(error);
                        }
                    }
                }
            }
            Reply::Read {
                kind,
                workspace,
                result,
            } => {
                if workspace != self.revisions.workspace {
                    return;
                }
                self.complete_read(kind, result);
            }
        }
    }

    pub(super) fn apply_config(&mut self, document: toml::Table) {
        let get = |table: &str, key: &str| {
            document
                .get(table)
                .and_then(|value| value.get(key))
                .and_then(toml::Value::as_str)
        };
        self.workspace_template = get("templates", "workspace_list")
            .unwrap_or("builtin_workspace_list")
            .to_owned();
        self.revset_aliases = document
            .get("revset-aliases")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| {
                value.as_str().map(|value| (name.clone(), value.to_owned()))
            })
            .collect();
        self.log_template = self
            .config
            .get(&["revisions", "template"])
            .and_then(toml::Value::as_str)
            .filter(|value| !value.is_empty())
            .or_else(|| get("templates", "log"))
            .unwrap_or("builtin_log_compact")
            .to_owned();
        if self.default_revset.is_empty() {
            self.default_revset = get("revsets", "log").unwrap_or("").to_owned();
            self.revisions.revset.clone_from(&self.default_revset);
        }
        self.backend_colors = document
            .get("colors")
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default();
        match self.resolve_theme(&self.config) {
            Ok(theme) => self.install_theme(theme),
            Err(error) => self.flash.error(error),
        }
        self.refresh(false);
        self.refresh_workspaces();
    }

    fn complete_read(&mut self, kind: Read, result: Result<Vec<u8>, String>) {
        if matches!(kind, Read::StartupOperation) {
            if !matches!(self.startup, Startup::ReadingOperation) {
                return;
            }
            let result = result.and_then(|bytes| {
                let operation = String::from_utf8_lossy(&bytes).trim().to_owned();
                if operation.is_empty() {
                    Err("Empty operation ID".into())
                } else {
                    Ok(operation)
                }
            });
            match result {
                Ok(operation) => {
                    self.revisions.initialize_operation(operation.clone());
                    self.startup = Startup::Ready(operation);
                    self.refresh(false);
                    self.snapshot();
                }
                Err(error) => {
                    self.startup = Startup::Failed;
                    self.flash
                        .error(format!("Cannot read startup operation: {error}"));
                }
            }
            return;
        }
        if let Read::Workspaces(id) = kind {
            if let Some(Overlay::Workspaces(dialog)) = &mut self.overlay
                && dialog.id == id
            {
                dialog.received(result);
            }
            return;
        }
        if self.write_busy && result.is_err() {
            self.refresh_failed = true;
        }
        if let Read::CommandCompletion {
            generation,
            value,
            cursor,
        } = kind
        {
            if generation == self.prompt_generation
                && let Some(prompt) = &mut self.prompt
                && prompt.input.value() == value
                && prompt.input.cursor == cursor
                && let Some(completion) = &mut prompt.command_completion
                && let Ok(bytes) = result
            {
                completion.loaded(&prompt.input, &String::from_utf8_lossy(&bytes));
            }
            return;
        }
        if matches!(
            kind,
            Read::RevsetSource { .. } | Read::RevsetValidation { .. }
        ) {
            self.complete_revset(kind, result);
            return;
        }
        if let Read::Annotation { id, kind } = kind {
            if let Some(review) = self.annotation.as_mut().filter(|review| review.id == id) {
                let effects = review.complete(
                    kind,
                    result.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
                );
                self.annotation_effects(effects);
            }
            return;
        }
        if let Read::History(ticket) = kind {
            let result = result.and_then(|bytes| history::parse_log(&bytes));
            if self.write_busy && self.revisions.accepts(&ticket) && result.is_err() {
                self.refresh_failed = true;
            }
            let failure = result.as_ref().err().cloned();
            if self.revisions.complete_recorded(&ticket, result) {
                if let Some(error) = failure {
                    self.fail_details_opening();
                    self.flash.error(error);
                }
                self.history_updated();
            }
            return;
        }
        let current = match &kind {
            Read::WorkspaceAncestors { dialog, .. } => {
                self.workspace_jump.is_some() && *dialog == self.next_dialog
            }
            Read::DiffLoaded { generation, .. } => *generation == self.diff_generation,
            Read::DiffSummary(generation) => self
                .diff
                .as_ref()
                .is_some_and(|diff| diff.generation == *generation),
            Read::DiffFile {
                generation,
                file_generation,
                ..
            } => self.diff.as_ref().is_some_and(|diff| {
                diff.generation == *generation && diff.file_generation == *file_generation
            }),
            Read::Picker { id, .. } => {
                matches!(&self.overlay, Some(Overlay::Picker(picker)) if picker.id == *id)
            }
            Read::BookmarkPane(generation) | Read::BookmarkTrack { generation, .. } => {
                self.bookmark_pane.visible && *generation == self.bookmark_pane.generation
            }
            Read::Files(id) => self.files.as_ref().is_some_and(|files| files.id == *id),
            Read::Menu { id, .. } => {
                matches!(&self.overlay, Some(Overlay::Menu(menu)) if menu.id == *id)
            }
            Read::Navigate {
                query, selection, ..
            } => *query == self.navigation_generation && *selection == self.selection_generation,
            Read::Confirmation(id) => {
                matches!(&self.overlay, Some(Overlay::Confirmation(dialog)) if dialog.id == *id)
            }
            Read::Oplog(generation) => *generation == self.oplog_generation && self.oplog.is_some(),
            Read::Details {
                operation,
                generation,
            } => {
                *operation == self.operation_generation
                    && matches!(&self.operation,
                    Some(Operation::Details(details)) if details.generation == *generation)
            }
            Read::Preview(generation) => {
                *generation == self.preview_generation && self.preview_visible
            }
            Read::Description(generation, _)
            | Read::BookmarkSuggestions(generation)
            | Read::Evolution(generation)
            | Read::Parents(generation) => *generation == self.operation_generation,
            Read::Highlights(generation)
            | Read::AbsorbDefaults(generation)
            | Read::AbsorbTargets(generation)
            | Read::AbandonTargets(generation) => *generation == self.operation_query_generation,
            _ => true,
        };
        if !current {
            return;
        }
        if let Read::DiffSummary(_) = kind {
            if let Some(diff) = &mut self.diff {
                diff.files = result
                    .and_then(|bytes| {
                        details::parse_diff_summary(
                            &bytes,
                            &self.revisions.workspace,
                            &self.working_directory,
                        )
                    })
                    .map(Some);
            }
            return;
        }
        if matches!(kind, Read::AbsorbDefaults(_) | Read::AbsorbTargets(_)) {
            if let Some(Operation::Absorb(operation)) = &mut self.operation {
                let output = result.as_deref().map(String::from_utf8_lossy);
                let outcome = if matches!(kind, Read::AbsorbDefaults(_)) {
                    operation.load_defaults(output.as_deref().unwrap_or_default());
                    result.map(|_| ())
                } else {
                    operation.finish_selection(output.as_deref().map_err(|error| error.as_str()))
                };
                let next_query = operation.selection_query();
                if let Err(error) = outcome {
                    self.flash.error(error);
                }
                if let Some(query) = next_query {
                    self.read(Read::AbsorbTargets(self.operation_query_generation), query);
                }
            }
            return;
        }

        let bytes = match result {
            Ok(bytes) => bytes,
            Err(_) if matches!(kind, Read::Picker { .. }) => return,
            Err(error) => {
                if matches!(kind, Read::WorkspaceAncestors { .. }) {
                    self.workspace_jump = None;
                }
                if matches!(kind, Read::Details { .. }) {
                    self.fail_details_opening();
                }
                self.flash.error(error);
                return;
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        match kind {
            Read::Picker { source, .. } => {
                if let Some(Overlay::Picker(picker)) = &mut self.overlay {
                    picker.load(source, &text);
                }
            }
            Read::BookmarkPane(_) => self.bookmark_pane.load(&text),
            Read::BookmarkTrack { selection, .. } => {
                if self.split.focused && !self.bookmark_pane.filtering && self.overlay.is_none() {
                    let configured = self
                        .config
                        .get(&["git", "default_remote"])
                        .and_then(toml::Value::as_str)
                        .unwrap_or("");
                    let names: Vec<_> = text
                        .lines()
                        .filter_map(|line| line.split_whitespace().next())
                        .collect();
                    let default = names
                        .iter()
                        .find(|name| **name == configured)
                        .or_else(|| names.first())
                        .copied()
                        .unwrap_or("");
                    self.bookmark_pane
                        .batch_confirmation("track", selection, default);
                }
            }
            Read::Workspaces(_) => unreachable!("workspace reads are handled above"),
            Read::Confirmation(_) => {
                if let Some(Overlay::Confirmation(dialog)) = &mut self.overlay {
                    match bytes.into_text() {
                        Ok(text) => {
                            dialog.content = text;
                            dialog.loaded = true;
                        }
                        Err(error) => self.flash.error(error.to_string()),
                    }
                }
            }
            Read::Evolution(_) => {
                if let Some(Operation::Evolution(evolution)) = &mut self.operation {
                    match history::parse_log(&bytes) {
                        Ok(rows) => {
                            evolution.rows = rows;
                            evolution.cursor = 0;
                            evolution.ensure_visible = true;
                            self.ensure_visible = true;
                            self.request_preview();
                        }
                        Err(error) => self.flash.error(error),
                    }
                }
            }
            Read::Oplog(_) => {
                if let Some(oplog) = &mut self.oplog {
                    if let Err(error) = oplog.load(&bytes) {
                        self.flash.error(error);
                    }
                    self.request_preview();
                }
            }
            Read::Files(_) => {
                if let Some(files) = &mut self.files {
                    let query = self
                        .prompt
                        .as_ref()
                        .map(|prompt| prompt.input.value())
                        .unwrap_or_default();
                    files.load(
                        &text,
                        &self.revisions.workspace,
                        &self.working_directory,
                        &query,
                    );
                }
            }
            Read::Details { .. } => {
                if let Some(Operation::Details(details)) = &mut self.operation {
                    let workspace = &self.revisions.workspace;
                    if let Err(error) = details.load(&bytes, workspace, &self.working_directory) {
                        self.fail_details_opening();
                        self.flash.error(error);
                        return;
                    }
                    self.ensure_visible = true;
                    self.request_preview();
                }
            }
            Read::Preview(_) => {
                if let Err(error) = self.preview.set(&bytes) {
                    self.flash.error(error);
                }
            }
            Read::Menu { kind, .. } => {
                if let Some(Overlay::Menu(menu)) = &mut self.overlay {
                    menu.loaded(kind, &text);
                }
            }
            Read::BookmarkSuggestions(_) => {
                if let Some(Operation::SetBookmark(operation)) = &mut self.operation {
                    operation.suggestions = bookmarks::parse(&text)
                        .into_iter()
                        .filter(|bookmark| !bookmark.name.is_empty() && !bookmark.backwards)
                        .map(|bookmark| bookmark.name)
                        .collect();
                }
            }
            Read::Description(..) => {
                if let Some(Operation::Describe(operation)) = &mut self.operation {
                    if !operation.loaded {
                        operation.original = text.to_string();
                        operation.input.set(&operation.original);
                        operation.loaded = true;
                    }
                }
            }
            Read::Highlights(_) => {
                if let Some(Operation::Rewrite(operation)) = &mut self.operation {
                    operation.highlighted = text
                        .lines()
                        .filter(|line| !line.is_empty())
                        .map(str::to_owned)
                        .collect();
                }
            }
            Read::Parents(_) => {
                if let Some(Operation::SetParents(operation)) = &mut self.operation {
                    operation.parents = text.split_whitespace().map(str::to_owned).collect();
                }
            }
            Read::AbsorbDefaults(_) | Read::AbsorbTargets(_) => {
                unreachable!("absorb replies are handled above");
            }
            Read::AbandonTargets(_) => {
                if let Some(Operation::Abandon(operation)) = &mut self.operation {
                    operation.resolved = text
                        .lines()
                        .filter(|line| !line.is_empty())
                        .map(str::to_owned)
                        .collect();
                }
            }
            Read::WorkspaceAncestors { bounded, .. } => {
                self.select_workspace_ancestor(&text, bounded)
            }
            Read::Navigate { ensure_view, .. } => {
                if let Some(index) = text
                    .trim()
                    .split(';')
                    .find_map(|target| self.revision_index(target))
                {
                    self.select(index);
                    self.ensure_visible = ensure_view;
                }
            }
            Read::DiffLoaded { request, .. } => self.show_diff_from(&bytes, Some(request)),
            Read::DiffFile { path, .. } => {
                if let Some(diff) = &mut self.diff {
                    match diff.view.set_diff(&bytes) {
                        Ok(()) => diff.selected_file = path,
                        Err(error) => self.flash.error(error),
                    }
                }
            }
            Read::Diff | Read::DiffSummary(_) => unreachable!(),
            Read::History(_)
            | Read::StartupOperation
            | Read::Annotation { .. }
            | Read::CommandCompletion { .. }
            | Read::RevsetSource { .. }
            | Read::RevsetValidation { .. } => unreachable!(),
        }
    }

    fn show_diff(&mut self, bytes: &[u8]) {
        self.diff_generation = self.diff_generation.wrapping_add(1);
        self.show_diff_from(bytes, None);
    }

    fn show_diff_from(&mut self, bytes: &[u8], request: Option<Request>) {
        let mut view = TextView::default();
        match view.set_diff(bytes) {
            Ok(()) => {
                self.diff = Some(super::diff::Diff::new(
                    view,
                    request.clone(),
                    self.diff_generation,
                ));
                if let Some(request) = request {
                    self.read(
                        Read::DiffSummary(self.diff_generation),
                        request.arg("--summary"),
                    );
                }
            }
            Err(error) => self.flash.error(error),
        }
    }

    fn select(&mut self, index: usize) {
        self.workspace_jump = None;
        self.pending_search = None;
        if index >= self.revisions.rows.len() {
            self.more_history();
        }
        self.selection_generation = self.selection_generation.wrapping_add(1);
        self.revisions.cursor = index.min(self.revisions.rows.len().saturating_sub(1));
        self.ensure_visible = true;
        self.sync_operation_target();
        if let Some(Operation::Rewrite(operation)) = &self.operation {
            if operation.source == operations::Source::Branch
                && let Some(query) = operation.highlight_query()
            {
                self.read(Read::Highlights(self.operation_generation), query);
            }
        }
        self.request_preview();
        self.request_details();
        self.sync_bookmark_pane();
    }

    fn sync_operation_target(&mut self) {
        if let Some(current) = self.current() {
            match &mut self.operation {
                Some(Operation::Rewrite(operation)) => operation.current = current,
                Some(Operation::Squash(operation)) => operation.current = current,
                Some(Operation::NewBetween(operation)) => operation.current = current,
                Some(Operation::DiffRange(operation)) => operation.select(current),
                Some(Operation::Evolution(evolution)) => evolution.target = current,
                Some(Operation::BookmarkTarget(operation)) => operation.revision = current,
                Some(Operation::Details(details)) if details.revision != current => {
                    *details = details::Details::new(current);
                    self.operation_generation = self.operation_generation.wrapping_add(1);
                }
                _ => {}
            }
        }
    }

    fn request_preview(&mut self) {
        if !self.preview_visible {
            return;
        }
        let mut replacements = std::collections::BTreeMap::from([
            ("$revset", self.revisions.revset.clone()),
            ("$preview_width", self.preview.area.width.to_string()),
        ]);
        let file = match &self.operation {
            Some(Operation::Details(details)) => details.current().map(|file| file.path.clone()),
            _ => None,
        };
        let command = if let Some(oplog) = &self.oplog {
            let Some(row) = oplog.current() else {
                return;
            };
            replacements.insert("$operation_id", row.id.clone());
            "oplog_command"
        } else if let Some(Operation::Evolution(evolution)) = &self.operation {
            let Some(row) = evolution.current() else {
                return;
            };
            replacements.insert("$commit_id", row.commit_id.clone());
            "evolog_command"
        } else {
            let Some(current) = self.current() else {
                return;
            };
            replacements.insert("$change_id", current.change);
            replacements.insert("$commit_id", current.commit);
            if file.is_some() {
                "file_command"
            } else {
                "revision_command"
            }
        };
        let Some(arguments) = self
            .config
            .get(&["preview", command])
            .and_then(toml::Value::as_array)
        else {
            return;
        };
        let arguments: Vec<_> = arguments
            .iter()
            .filter_map(toml::Value::as_str)
            .map(str::to_owned)
            .collect();
        if let Some(file) = file {
            replacements.insert("$file", file);
        }
        match backend::preview(&arguments, &replacements) {
            Ok(mut request) => {
                // Keep custom command substitutions as configured. Native readers can
                // use the unambiguous identity already attached to each history row.
                if let Some(row) = self.revisions.selected() {
                    match &mut request.preview {
                        Some(
                            super::preview::Preview::Revision(id)
                            | super::preview::Preview::File(id, _),
                        ) => {
                            *id = row.full_change_id().to_owned();
                        }
                        _ => {}
                    }
                }
                self.preview_generation = self.preview_generation.wrapping_add(1);
                self.read(Read::Preview(self.preview_generation), request);
            }
            Err(error) => self.flash.error(error),
        }
    }

    pub fn scopes(&self) -> Vec<Scope<'static>> {
        let mut scopes = Vec::new();
        let scope = |name, leak, global| Scope {
            name,
            leak,
            global,
            excluded_actions: &[],
        };
        if self.password.is_some() {
            return vec![scope("password", Leak::None, false)];
        }
        if self.flash.history_open() {
            return vec![
                scope("command_history", Leak::Global, false),
                scope("ui", Leak::None, true),
            ];
        }
        if let Some(prompt) = &self.prompt {
            scopes.push(scope(
                match prompt.kind {
                    PromptKind::Files => "file_search",
                    PromptKind::Revset => "revset",
                    PromptKind::Search => "revisions.quick_search.input",
                    PromptKind::Kk | PromptKind::Shell => "status.input",
                },
                Leak::None,
                false,
            ));
        }
        if let Some(review) = &self.annotation {
            if let Some(overlay) = &self.overlay {
                scopes.extend(overlay.scopes());
            }
            scopes.push(scope(
                review.scope(),
                if review.editor.is_some() || review.confirmation.is_some() {
                    Leak::None
                } else {
                    Leak::Global
                },
                false,
            ));
            scopes.push(scope("ui", Leak::None, true));
            return scopes;
        }
        if self.diff.is_some() {
            if let Some(overlay) = &self.overlay {
                scopes.extend(overlay.scopes());
            }
            scopes.push(scope("diff", Leak::Global, false));
            scopes.push(scope("ui", Leak::None, true));
            return scopes;
        }
        if let Some(overlay) = &self.overlay {
            scopes.extend(overlay.scopes());
            scopes.push(scope("revset", Leak::All, false));
            scopes.push(scope("ui", Leak::None, true));
            return scopes;
        }
        if self.bookmark_pane.visible && self.split.focused {
            scopes.push(scope(
                self.bookmark_pane.scope(),
                if self.bookmark_pane.filtering || self.bookmark_pane.confirmation.is_some() {
                    Leak::None
                } else {
                    Leak::Global
                },
                false,
            ));
            scopes.push(scope("ui", Leak::None, true));
            return scopes;
        }
        if let Some(oplog) = &self.oplog {
            if !oplog.search.is_empty() {
                scopes.push(scope("oplog.quick_search", Leak::None, false));
            }
            scopes.push(scope("oplog", Leak::All, false));
            if self.preview_visible {
                scopes.push(scope("ui.preview", Leak::All, true));
            }
            scopes.push(scope("revset", Leak::All, false));
            scopes.push(scope("ui", Leak::None, true));
            return scopes;
        }
        if let Some(operation) = &self.operation {
            // The jump layer owns text keys while retaining the active operation.
            if self.ace_jump.is_some() {
                scopes.push(scope("revisions.ace_jump", Leak::None, false));
            }
            if let Operation::Details(details) = operation {
                if let Some(confirmation) = &details.confirmation {
                    let mut confirmation_scope =
                        scope("revisions.details.confirmation", Leak::None, false);
                    if confirmation.action == details::Action::Absorb {
                        confirmation_scope.excluded_actions =
                            &["revisions.details.confirmation.interactive"];
                    }
                    scopes.push(confirmation_scope);
                }
                if details.filter != details::Filter::Off {
                    scopes.push(scope(
                        "revisions.details.filter",
                        if details.filter == details::Filter::Editing {
                            Leak::None
                        } else {
                            Leak::All
                        },
                        false,
                    ));
                }
            }
            scopes.push(scope(
                operation.scope(),
                if matches!(
                    operation,
                    Operation::Describe(_) | Operation::SetBookmark(_)
                ) {
                    Leak::None
                } else {
                    Leak::Global
                },
                false,
            ));
        }
        if self.operation.is_none() && self.ace_jump.is_some() {
            scopes.push(scope("revisions.ace_jump", Leak::None, false));
        }
        if !self.search.is_empty() {
            scopes.push(scope("revisions.quick_search", Leak::All, false));
        }
        if !self.split.focused {
            scopes.push(scope("revisions", Leak::All, false));
        }
        let selects_revisions = self
            .operation
            .as_ref()
            .is_some_and(Operation::selects_revisions);
        if selects_revisions {
            scopes.push(scope("revisions.operation_navigation", Leak::All, true));
        }
        if self.preview_visible {
            scopes.push(scope("ui.preview", Leak::All, true));
        }
        scopes.push(scope("revset", Leak::All, false));
        let mut ui = scope("ui", Leak::All, true);
        if selects_revisions {
            ui.excluded_actions = &["ui.focus_next_pane", "ui.toggle_bookmark_pane"];
        }
        scopes.push(ui);
        scopes
    }

    pub fn askpass(&mut self, event: super::askpass::Event) {
        match event {
            super::askpass::Event::Open(prompt) => {
                self.password = Some(super::password::Password::new(prompt));
                self.dragging = None;
                self.dispatcher.reset();
            }
            super::askpass::Event::Close(id)
                if self
                    .password
                    .as_ref()
                    .is_some_and(|password| password.id == id) =>
            {
                self.password = None;
                self.dispatcher.reset();
            }
            _ => {}
        }
    }

    pub fn password_active(&self) -> bool {
        self.password.is_some()
    }

    pub fn event(&mut self, event: Event) {
        if (self.write_busy || self.opening_details())
            && self.password.is_none()
            && !matches!(event, Event::Resize(..))
        {
            return;
        }

        if self.password.is_some() {
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    match self.dispatcher.resolve(key, &self.scopes()) {
                        Resolution::Action(binding) => {
                            self.action(&binding.action, &binding.args, false);
                        }
                        Resolution::Unmatched => {
                            let effect = self.password.as_mut().unwrap().input.key(
                                key,
                                usize::from(self.size.width.saturating_sub(6)),
                                1,
                            );
                            self.input_effect(effect);
                        }
                        _ => {}
                    }
                    return;
                }
                Event::Paste(ref value) => {
                    self.password.as_mut().unwrap().input.insert(value);
                    return;
                }
                Event::Mouse(_) => return,
                _ => {}
            }
        }
        let input_scopes = self.dispatcher.has_pending().then(|| self.scopes());
        self.handle_event(event);
        if input_scopes.is_some_and(|scopes| scopes != self.scopes()) {
            self.dispatcher.reset();
        }
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Resize(width, height) => {
                self.size = Rect::new(0, 0, width, height);
                self.ensure_visible = true;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if self.flash.history_open() {
                    if let Resolution::Action(binding) =
                        self.dispatcher.resolve(key, &self.scopes())
                    {
                        self.action(&binding.action, &binding.args, false);
                    }
                    return;
                }
                if self.overlay.is_none()
                    && matches!(
                        key.code,
                        crossterm::event::KeyCode::Tab | crossterm::event::KeyCode::BackTab
                    )
                    && let Some(prompt) = &mut self.prompt
                    && let Some(completion) = &mut prompt.command_completion
                {
                    completion.complete(
                        &mut prompt.input,
                        key.code == crossterm::event::KeyCode::BackTab,
                    );
                    return;
                }

                match self.dispatcher.resolve(key, &self.scopes()) {
                    Resolution::Action(binding) => {
                        self.action(&binding.action, &binding.args, false);
                    }
                    Resolution::Pending(continuations) => {
                        self.flash.message(
                            continuations
                                .iter()
                                .map(|continuation| {
                                    format!("{} {}", continuation.key, continuation.description)
                                })
                                .collect::<Vec<_>>()
                                .join(" • "),
                            false,
                        );
                    }
                    Resolution::Unmatched => {
                        let effect = if let Some(overlay) = &mut self.overlay {
                            let (effect, outcome) = overlay.key(key, self.size.width.into());
                            self.overlay_outcome(outcome);
                            effect
                        } else if let Some(prompt) = &mut self.prompt {
                            let before = prompt.input.value();
                            let effect = if prompt
                                .prefix
                                .as_mut()
                                .is_some_and(|prefix| prefix.key(key, &mut prompt.input))
                            {
                                input::Effect::None
                            } else {
                                prompt.input.key(
                                    key,
                                    usize::from(self.size.width.saturating_sub(12)),
                                    1,
                                )
                            };
                            if before != prompt.input.value() {
                                prompt.edited();
                            }
                            effect
                        } else if let Some(review) = &mut self.annotation {
                            review.ensure_visible = true;
                            if let Some(editor) = &mut review.editor {
                                editor.key(
                                    key,
                                    usize::from(self.size.width.saturating_sub(15).max(1)),
                                    4,
                                )
                            } else {
                                input::Effect::None
                            }
                        } else if self.bookmark_pane.visible && self.split.focused {
                            if self.bookmark_pane.filtering {
                                let previous = self.bookmark_pane.input.value();
                                let effect = self.bookmark_pane.input.key(
                                    key,
                                    usize::from(self.size.width.saturating_sub(12)),
                                    1,
                                );
                                if previous != self.bookmark_pane.input.value() {
                                    self.bookmark_pane.filter_changed();
                                }
                                effect
                            } else {
                                input::Effect::None
                            }
                        } else if let Some(jump) = &mut self.ace_jump {
                            if let Some(revision) = jump.key(key) {
                                self.finish_ace_jump(Some(revision));
                            }
                            input::Effect::None
                        } else if let Some(Operation::SetBookmark(operation)) = &mut self.operation
                        {
                            let effect = operation.input.key(
                                key,
                                usize::from(self.size.width.saturating_sub(4)),
                                1,
                            );
                            operation.edited();
                            effect
                        } else if let Some(Operation::Describe(operation)) = &mut self.operation {
                            if operation.loaded && !operation.discard_confirmation {
                                let effect = operation.input.key(
                                    key,
                                    usize::from(self.size.width.saturating_sub(4)),
                                    usize::from(self.size.height.saturating_sub(3)),
                                );
                                self.revisions.description_draft = Some((
                                    operation.revision.change.clone(),
                                    operation.input.value(),
                                ));
                                effect
                            } else {
                                input::Effect::None
                            }
                        } else if let Some(Operation::Details(details)) = &mut self.operation {
                            if details.filter == details::Filter::Editing
                                && details.confirmation.is_none()
                            {
                                let effect = details.input.key(
                                    key,
                                    usize::from(self.size.width.saturating_sub(4)),
                                    1,
                                );
                                details.filter_changed();
                                self.ensure_visible = true;
                                self.request_preview();
                                effect
                            } else {
                                input::Effect::None
                            }
                        } else {
                            input::Effect::None
                        };
                        self.input_effect(effect);
                    }
                    Resolution::Consumed => {}
                }
                self.update_file_query();
                self.request_revset_remotes();
            }
            Event::Paste(value) => {
                if self.flash.history_open() {
                    return;
                }
                if let Some(overlay) = &mut self.overlay {
                    overlay.paste(&value);
                } else if let Some(prompt) = &mut self.prompt {
                    prompt.input.insert(&value);
                    prompt.edited();
                } else if let Some(review) = &mut self.annotation {
                    if let Some(editor) = &mut review.editor {
                        editor.insert(&value);
                        review.ensure_visible = true;
                    }
                } else if self.bookmark_pane.visible && self.split.focused {
                    if self.bookmark_pane.filtering {
                        self.bookmark_pane.input.insert(&value);
                        self.bookmark_pane.filter_changed();
                    }
                } else if self.ace_jump.is_some() {
                    return;
                } else if let Some(Operation::SetBookmark(operation)) = &mut self.operation {
                    operation.input.insert(&value);
                    operation.edited();
                } else if let Some(Operation::Describe(operation)) = &mut self.operation {
                    if operation.loaded && !operation.discard_confirmation {
                        operation.input.insert(&value);
                        self.revisions.description_draft =
                            Some((operation.revision.change.clone(), operation.input.value()));
                    }
                } else if let Some(Operation::Details(details)) = &mut self.operation {
                    if details.filter == details::Filter::Editing && details.confirmation.is_none()
                    {
                        details.input.insert(&value);
                        details.filter_changed();
                        self.ensure_visible = true;
                        self.request_preview();
                    }
                }
                self.update_file_query();
                self.request_revset_remotes();
            }
            Event::Mouse(event) => {
                if self
                    .config
                    .get(&["ui", "mouse_support"])
                    .and_then(toml::Value::as_bool)
                    == Some(false)
                {
                    return;
                }
                match event.kind {
                    MouseEventKind::Up(_) => self.dragging = None,
                    MouseEventKind::Drag(MouseButton::Left) => {
                        if let Some(area) = self.dragging {
                            self.split.drag_to(area, event.column, event.row);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left)
                    | MouseEventKind::ScrollUp
                    | MouseEventKind::ScrollDown => {
                        let click = event.kind == MouseEventKind::Down(MouseButton::Left);
                        let kind = if click {
                            MouseKind::Click
                        } else {
                            MouseKind::Scroll
                        };
                        let delta = if event.kind == MouseEventKind::ScrollUp {
                            -3
                        } else {
                            3
                        };
                        if let MouseResult::Message(action) =
                            self.display.mouse(event.column, event.row, kind)
                        {
                            match action {
                                MouseAction::CommandHistory(index) => self.flash.select(index),
                                MouseAction::RevsetCompletion(hit) => {
                                    if let Some(prompt) = &mut self.prompt {
                                        if let Some(completion) = &mut prompt.completion {
                                            completion.mouse(hit, delta, &mut prompt.input);
                                            prompt.edit_generation =
                                                prompt.edit_generation.wrapping_add(1);
                                        }
                                    }
                                    self.request_revset_remotes();
                                }
                                MouseAction::Annotation(hit) => {
                                    if let Some(review) = &mut self.annotation {
                                        let effects = review.mouse(hit, delta);
                                        self.annotation_effects(effects);
                                    }
                                }
                                MouseAction::BookmarkPane(hit) => {
                                    self.pane_mouse(hit, delta, event.modifiers)
                                }
                                MouseAction::Evolution(index) => {
                                    if let Some(Operation::Evolution(evolution)) =
                                        &mut self.operation
                                    {
                                        evolution.cursor =
                                            index.min(evolution.rows.len().saturating_sub(1));
                                        evolution.ensure_visible = true;
                                        self.ensure_visible = true;
                                        self.request_preview();
                                    }
                                }
                                MouseAction::EvolutionScroll => {
                                    if let Some(Operation::Evolution(evolution)) =
                                        &mut self.operation
                                    {
                                        evolution.list.scroll(delta);
                                        evolution.ensure_visible = false;
                                        self.ensure_visible = false;
                                    }
                                }
                                MouseAction::Oplog(index) => {
                                    if let Some(oplog) = &mut self.oplog {
                                        oplog.cursor =
                                            index.min(oplog.rows.len().saturating_sub(1));
                                        oplog.ensure_visible = true;
                                        self.request_preview();
                                    }
                                }
                                MouseAction::OplogScroll => {
                                    if let Some(oplog) = &mut self.oplog {
                                        oplog.list.scroll(delta);
                                        oplog.ensure_visible = false;
                                    }
                                }
                                MouseAction::Overlay(hit) => {
                                    if let Some(overlay) = &mut self.overlay {
                                        let outcome = overlay.mouse(hit, delta);
                                        self.overlay_outcome(outcome);
                                    }
                                }
                                MouseAction::File(index) => {
                                    if let Some(Operation::Details(details)) = &mut self.operation {
                                        if details.confirmation.is_none() {
                                            let previous = details.cursor;
                                            details.cursor = index;
                                            details.ensure_visible = true;
                                            if event
                                                .modifiers
                                                .contains(crossterm::event::KeyModifiers::ALT)
                                            {
                                                details.range_select(previous, index);
                                            } else if event
                                                .modifiers
                                                .contains(crossterm::event::KeyModifiers::CONTROL)
                                            {
                                                details.toggle();
                                            }
                                            self.ensure_visible = true;
                                            self.request_preview();
                                        }
                                    }
                                }
                                MouseAction::DetailsScroll => {
                                    if let Some(Operation::Details(details)) = &mut self.operation {
                                        details.list.scroll(delta);
                                        details.ensure_visible = false;
                                        self.ensure_visible = false;
                                    }
                                }
                                MouseAction::DetailsConfirmation(index) => {
                                    self.apply_details_confirmation(index)
                                }
                                MouseAction::DescribeConfirmation(index) => {
                                    if let Some(Operation::Describe(operation)) =
                                        &mut self.operation
                                    {
                                        if operation.discard_confirmation {
                                            if index == 0 {
                                                self.close_operation();
                                            } else {
                                                operation.discard_confirmation = false;
                                            }
                                        }
                                    }
                                }
                                MouseAction::Revision(index) => {
                                    self.focus_primary();
                                    self.select(index);
                                    if !self
                                        .operation
                                        .as_ref()
                                        .is_some_and(Operation::selects_revisions)
                                        && event
                                            .modifiers
                                            .contains(crossterm::event::KeyModifiers::CONTROL)
                                    {
                                        self.toggle_selected();
                                    }
                                }
                                MouseAction::HistoryScroll => {
                                    if delta > 0
                                        && self.history_list.visible.last().is_some_and(|item| {
                                            item.index + 1 >= self.revisions.rows.len()
                                        })
                                    {
                                        self.more_history();
                                    }
                                    self.history_list.scroll(delta);
                                    self.ensure_visible = false;
                                }
                                MouseAction::PreviewScroll => self.preview.scroll(delta),
                                MouseAction::DiffScroll => {
                                    if let Some(diff) = &mut self.diff {
                                        diff.view.scroll(delta);
                                    }
                                }
                                MouseAction::Separator => self.dragging = Some(self.split_area),
                                MouseAction::Revset => {
                                    if !self.operation.as_ref().is_some_and(|operation| {
                                        operation.selects_revisions()
                                            || matches!(operation, Operation::Describe(_))
                                            || matches!(operation, Operation::Details(details)
                                                if details.confirmation.is_some())
                                    }) && self.bookmark_pane.confirmation.is_none()
                                    {
                                        self.open_revset(false);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn input_effect(&mut self, effect: input::Effect) {
        match effect {
            input::Effect::None => {}
            input::Effect::Paste => self.effects.push(Effect::Paste),
            input::Effect::Copy(value) => self.effects.push(Effect::Copy(value)),
        }
    }

    fn toggle_selected(&mut self) {
        if let Some(revision) = self.current() {
            if self
                .revisions
                .checked
                .shift_remove(&revision.commit)
                .is_none()
            {
                self.revisions
                    .checked
                    .insert(revision.commit, revision.change);
            }
        }
    }

    pub fn sync_selection_state(&self, state: &mut super::selection::State) {
        use super::selection::Selected;
        use super::selection::SelectionKind;
        state.highlighted = self.current().map(|revision| Selected {
            kind: SelectionKind::Revision,
            change_id: Some(revision.change),
            commit_id: Some(revision.commit),
            file: None,
            operation_id: None,
        });
        state.checked = self
            .revisions
            .checked
            .iter()
            .map(|(commit, change)| Selected {
                kind: SelectionKind::Revision,
                change_id: Some(change.clone()),
                commit_id: Some(commit.clone()),
                file: None,
                operation_id: None,
            })
            .collect();
        if let Some(Operation::Details(details)) = &self.operation {
            let selected_file = |file: &details::File| Selected {
                kind: SelectionKind::File,
                change_id: Some(details.revision.change.clone()),
                commit_id: Some(details.revision.commit.clone()),
                file: Some(file.path.clone()),
                operation_id: None,
            };
            state.highlighted = details.current().map(selected_file);
            state.checked = details
                .files
                .iter()
                .filter(|file| file.selected)
                .map(selected_file)
                .collect();
        }
        if let Some(Operation::Evolution(evolution)) = &self.operation {
            state.highlighted = evolution.current().map(|revision| Selected {
                kind: SelectionKind::Commit,
                change_id: None,
                commit_id: Some(revision.commit_id.clone()),
                file: None,
                operation_id: None,
            });
            state.checked.clear();
        }
        if let Some(oplog) = &self.oplog {
            state.highlighted = oplog.current().map(|row| Selected {
                kind: SelectionKind::Operation,
                change_id: None,
                commit_id: None,
                file: None,
                operation_id: Some(row.id.clone()),
            });
            state.checked.clear();
        }
        state.revset.clone_from(&self.revisions.revset);
    }
}
