use std::collections::BTreeSet;
use std::collections::VecDeque;

use indexmap::IndexMap;

use super::backend;
use super::command::Request;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    pub change: String,
    pub commit: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    Onto,
    Before,
    After,
    Insert,
}

impl Target {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "onto" => Some(Self::Onto),
            "before" => Some(Self::Before),
            "after" => Some(Self::After),
            "insert" => Some(Self::Insert),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Onto => "onto",
            Self::Before => "before",
            Self::After => "after",
            Self::Insert => "insert",
        }
    }

    fn arguments(self, current: &str, anchor: Option<&Revision>) -> Vec<String> {
        match self {
            Self::Onto => vec!["--onto".into(), current.into()],
            Self::Before => vec!["--insert-before".into(), current.into()],
            Self::After => vec!["--insert-after".into(), current.into()],
            Self::Insert => vec![
                "--insert-before".into(),
                current.into(),
                "--insert-after".into(),
                anchor.map_or("", |revision| &revision.change).into(),
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Revision,
    Branch,
    Descendants,
}

impl Source {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "revision" => Some(Self::Revision),
            "branch" => Some(Self::Branch),
            "source" => Some(Self::Descendants),
            _ => None,
        }
    }

    fn flag(self) -> &'static str {
        match self {
            Self::Revision => "--revisions",
            Self::Branch => "--branch",
            Self::Descendants => "--source",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewriteKind {
    Rebase,
    Revert,
    Duplicate,
}

#[derive(Clone, Debug)]
pub struct Rewrite {
    pub kind: RewriteKind,
    pub from: Vec<String>,
    pub current: Revision,
    pub source: Source,
    pub target: Target,
    pub insert_start: Option<Revision>,
    pub target_name: Option<String>,
    pub skip_emptied: bool,
    pub highlighted: BTreeSet<String>,
}

impl Rewrite {
    pub fn new(
        kind: RewriteKind,
        from: Vec<String>,
        current: Revision,
        source: Source,
        target: Target,
    ) -> Self {
        let highlighted = from.iter().cloned().collect();
        let insert_start = (target == Target::Insert).then(|| current.clone());
        Self {
            kind,
            from,
            current,
            source,
            target,
            insert_start,
            target_name: None,
            skip_emptied: false,
            highlighted,
        }
    }

    pub fn set_target(&mut self, target: Target) {
        self.target = target;
        if target == Target::Insert {
            self.insert_start = Some(self.current.clone());
        }
    }

    fn descendants_revset(&self) -> String {
        format!("({})::", self.from.join("|"))
    }

    pub fn highlight_query(&self) -> Option<Request> {
        let revset = match (self.kind, self.source) {
            (RewriteKind::Rebase | RewriteKind::Duplicate, Source::Descendants) => {
                self.descendants_revset()
            }
            (RewriteKind::Rebase, Source::Branch) => {
                format!("({}..({}))::", self.current.change, self.from.join("|"))
            }
            _ => return None,
        };
        Some(backend::query(&revset, backend::CHANGE_IDS))
    }

    pub fn apply(&self, force: bool) -> Applied {
        let name = match self.kind {
            RewriteKind::Rebase => "rebase",
            RewriteKind::Revert => "revert",
            RewriteKind::Duplicate => "duplicate",
        };
        let source_flag = match self.kind {
            RewriteKind::Rebase => self.source.flag(),
            RewriteKind::Revert if self.target != Target::Insert => "--revisions",
            RewriteKind::Revert | RewriteKind::Duplicate => "-r",
        };
        let current = self.target_name.as_deref().unwrap_or(&self.current.change);
        let request = if self.kind == RewriteKind::Duplicate && self.source == Source::Descendants {
            Request::new(name, [source_flag, &self.descendants_revset()])
        } else {
            backend::selected(name, source_flag, &self.from)
        };
        let mut request = request.args(self.target.arguments(current, self.insert_start.as_ref()));
        if self.kind == RewriteKind::Rebase {
            request = request
                .flag("--ignore-immutable", force)
                .flag("--skip-emptied", self.skip_emptied);
        }
        Applied {
            request,
            interactive: false,
            select: self.from.last().cloned(),
            display_diff: false,
            keep_operation: false,
            on_success: None,
        }
    }

    pub fn marker(&self, revision: &Revision) -> String {
        let mut marker = if self.highlighted.contains(&revision.change) {
            match self.kind {
                RewriteKind::Rebase => "<< move >>",
                RewriteKind::Revert => "<< revert >>",
                RewriteKind::Duplicate => "<< duplicate >>",
            }
        } else {
            ""
        };
        // Rebase replaces its source marker for an insertion anchor. The other
        // operations retain the source marker when an anchor is also a source.
        if self.target == Target::Insert && (marker.is_empty() || self.kind == RewriteKind::Rebase)
        {
            if self
                .insert_start
                .as_ref()
                .is_some_and(|anchor| anchor.change == revision.change)
            {
                marker = "<< after this >>";
            }
            if self.current.change == revision.change {
                marker = "<< before this >>";
            }
        }
        if self.skip_emptied && !marker.is_empty() {
            format!("{marker} (skip emptied)")
        } else {
            marker.into()
        }
    }
}

#[derive(Clone, Debug)]
pub struct Squash {
    pub from: Vec<String>,
    pub current: Revision,
    pub target_name: Option<String>,
    pub files: Vec<String>,
    pub keep_emptied: bool,
    pub use_destination_message: bool,
    pub interactive: bool,
}

impl Squash {
    pub fn new(from: Vec<String>, current: Revision, files: Vec<String>) -> Self {
        Self {
            from,
            current,
            target_name: None,
            files,
            keep_emptied: false,
            use_destination_message: false,
            interactive: false,
        }
    }

    pub fn apply(&self, force: bool) -> Applied {
        let request = backend::selected("squash", "--from", &self.from)
            .args([
                "--into",
                self.target_name.as_deref().unwrap_or(&self.current.change),
            ])
            .flag("--keep-emptied", self.keep_emptied)
            .flag("--use-destination-message", self.use_destination_message)
            .flag("--interactive", self.interactive)
            .flag("--ignore-immutable", force)
            .args(self.files.iter().map(|file| backend::file_pattern(file)));
        Applied {
            request,
            interactive: self.interactive || !self.use_destination_message,
            select: Some(self.current.change.clone()),
            display_diff: false,
            keep_operation: false,
            on_success: None,
        }
    }

    pub fn marker(&self, revision: &Revision) -> String {
        if revision.change == self.current.change {
            return if self.use_destination_message {
                "<< use this message >>"
            } else {
                "<< into >>"
            }
            .into();
        }
        if self.from.contains(&revision.change) {
            let marker = if self.keep_emptied {
                "<< keep empty >>"
            } else {
                "<< from >>"
            };
            return format!(
                "{marker}{}",
                if self.interactive {
                    " (interactive)"
                } else {
                    ""
                }
            );
        }
        String::new()
    }
}

#[derive(Clone, Debug)]
pub struct NewBetween {
    pub after: Vec<Revision>,
    pub targets: Vec<Revision>,
    pub current: Revision,
    pub target: Target,
}

impl NewBetween {
    pub fn new(after: Vec<Revision>, current: Revision) -> Self {
        Self {
            after,
            targets: Vec::new(),
            current,
            target: Target::Before,
        }
    }

    pub fn toggle(&mut self) {
        if let Some(index) = self
            .targets
            .iter()
            .position(|target| target.change == self.current.change)
        {
            self.targets.remove(index);
        } else {
            self.targets.push(self.current.clone());
        }
    }

    pub fn effective_targets(&self) -> &[Revision] {
        if self.targets.is_empty() {
            std::slice::from_ref(&self.current)
        } else {
            &self.targets
        }
    }

    pub fn apply(&self) -> Applied {
        let targets = self.effective_targets();
        let mut after: Vec<_> = self
            .after
            .iter()
            .map(|revision| revision.change.clone())
            .collect();
        let request = if self.after.len() == 1 && targets.len() == 1 && self.after[0] == targets[0]
        {
            backend::selected("new", "-r", &after)
        } else if self.target == Target::After {
            for revision in targets {
                if !after.contains(&revision.change) {
                    after.push(revision.change.clone());
                }
            }
            backend::selected("new", "--insert-after", &after)
        } else {
            let mut request = backend::selected("new", "--insert-after", &after);
            for revision in targets {
                request = request.args(["--insert-before", &revision.change]);
            }
            request
        };
        Applied {
            request,
            interactive: false,
            select: Some("@".into()),
            display_diff: false,
            keep_operation: false,
            on_success: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SetParents {
    pub target: Revision,
    pub parents: BTreeSet<String>,
    pub add: Vec<String>,
    pub remove: BTreeSet<String>,
}

impl SetParents {
    pub fn new(target: Revision) -> Self {
        Self {
            target,
            parents: BTreeSet::new(),
            add: Vec::new(),
            remove: BTreeSet::new(),
        }
    }

    pub fn toggle(&mut self, revision: &Revision) {
        if revision.change == self.target.change {
            return;
        }
        if self.parents.contains(&revision.commit) {
            if !self.remove.remove(&revision.change) {
                self.remove.insert(revision.change.clone());
            }
        } else if let Some(index) = self
            .add
            .iter()
            .position(|change| change == &revision.change)
        {
            self.add.remove(index);
        } else {
            self.add.push(revision.change.clone());
        }
    }

    pub fn apply(&self) -> Option<Applied> {
        if self.add.is_empty() && self.remove.is_empty() {
            return None;
        }
        let mut expression = format!("parents({})", self.target.change);
        for remove in &self.remove {
            expression.push_str(&format!(" ~ {remove}"));
        }
        let mut request = Request::new("rebase", ["-s", &self.target.change, "-d", &expression]);
        for add in &self.add {
            request = request.args(["-d", add]);
        }
        Some(Applied {
            request,
            interactive: false,
            select: Some(self.target.change.clone()),
            display_diff: false,
            keep_operation: false,
            on_success: None,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Abandon {
    pub selections: IndexMap<String, bool>,
    pub resolved: Vec<String>,
}

impl Abandon {
    pub fn new(selected: Vec<String>) -> Self {
        Self {
            selections: selected
                .iter()
                .map(|change| (change.clone(), false))
                .collect(),
            resolved: selected,
        }
    }

    pub fn toggle(&mut self, change: &str, descendants: bool) {
        if self.selections.get(change) == Some(&descendants) {
            self.selections.shift_remove(change);
        } else {
            self.selections.insert(change.into(), descendants);
        }
    }

    pub fn query(&self) -> Request {
        let parts: Vec<_> = self
            .selections
            .iter()
            .map(|(change, descendants)| {
                format!("{change}{}", if *descendants { "::" } else { "" })
            })
            .collect();
        backend::query(
            &if parts.is_empty() {
                "none()".into()
            } else {
                parts.join(" | ")
            },
            backend::CHANGE_IDS,
        )
    }

    pub fn apply(&self, force: bool) -> Option<Applied> {
        if self.resolved.is_empty() {
            return None;
        }
        let request = Request::new("abandon", ["--retain-bookmarks"])
            .args(self.resolved.iter().flat_map(|change| ["-r", change]))
            .flag("--ignore-immutable", force);
        Some(Applied {
            request,
            interactive: false,
            select: None,
            display_diff: false,
            keep_operation: false,
            on_success: None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AbsorbDirection {
    Ancestors,
    Descendants,
}

#[derive(Clone, Debug)]
struct AbsorbSelection {
    revision: String,
    range: bool,
}

#[derive(Clone, Debug)]
pub struct Absorb {
    pub source: String,
    defaults: BTreeSet<String>,
    pub targets: BTreeSet<String>,
    direction: AbsorbDirection,
    loading_defaults: bool,
    selections: VecDeque<AbsorbSelection>,
}

impl Absorb {
    pub fn new(source: String) -> Self {
        Self {
            source,
            defaults: BTreeSet::new(),
            targets: BTreeSet::new(),
            direction: AbsorbDirection::Ancestors,
            loading_defaults: true,
            selections: VecDeque::new(),
        }
    }

    pub fn default_query(&self) -> Request {
        backend::query(
            &format!(
                "(mutable() & ::({source})) ~ ({source})",
                source = self.source
            ),
            backend::CHANGE_IDS,
        )
    }

    pub fn load_defaults(&mut self, output: &str) {
        self.loading_defaults = false;
        self.defaults = output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && *line != self.source)
            .map(str::to_owned)
            .collect();
        self.targets.clone_from(&self.defaults);
    }

    pub fn queue_selection(&mut self, revision: String, range: bool) -> Option<Request> {
        self.selections
            .push_back(AbsorbSelection { revision, range });
        if !self.loading_defaults && self.selections.len() == 1 {
            self.selection_query()
        } else {
            None
        }
    }

    pub fn selection_query(&self) -> Option<Request> {
        let selection = self.selections.front()?;
        let source = &self.source;
        let cursor = &selection.revision;
        let ancestors = format!("({cursor})::({source})");
        let descendants = format!("({source})::({cursor})");
        let mut candidates = format!("(mutable() & ({ancestors} | {descendants})) ~ ({source})");
        if !selection.range {
            candidates = format!("({candidates}) & ({cursor})");
        }
        let forward = serde_json::to_string(&format!("({source})::")).unwrap();
        let template = format!(
            r#"if(self.contained_in({forward}), "descendant ", "ancestor ") ++ {}"#,
            backend::CHANGE_IDS,
        );
        Some(backend::query(&candidates, &template))
    }

    pub fn finish_selection(&mut self, output: Result<&str, &str>) -> Result<(), String> {
        let selection = self
            .selections
            .pop_front()
            .expect("pending absorb selection");
        let mut entries = output?.lines().filter_map(|line| {
            let (direction, target) = line.split_once(' ')?;
            let direction = match direction {
                "ancestor" => AbsorbDirection::Ancestors,
                "descendant" => AbsorbDirection::Descendants,
                _ => return None,
            };
            Some((direction, target))
        });
        let Some((direction, target)) = entries.next() else {
            return Err("Choose a mutable ancestor or descendant of the absorb source".into());
        };

        if selection.range {
            self.targets = std::iter::once(target)
                .chain(entries.filter_map(|(entry, target)| (entry == direction).then_some(target)))
                .map(str::to_owned)
                .collect();
        } else {
            if self.direction != direction {
                self.targets.clear();
            }
            if !self.targets.remove(target) {
                self.targets.insert(target.to_owned());
            }
        }
        self.direction = direction;
        Ok(())
    }

    pub fn pending_selection(&self) -> bool {
        self.loading_defaults || !self.selections.is_empty()
    }

    pub fn cancel_pending_selection(&mut self) {
        self.loading_defaults = false;
        self.selections.clear();
    }

    pub fn label(&self) -> &'static str {
        match self.direction {
            AbsorbDirection::Ancestors => "absorb ↑",
            AbsorbDirection::Descendants => "absorb ↓",
        }
    }

    pub fn apply(&self) -> Option<Applied> {
        if self.pending_selection() || self.targets.is_empty() {
            return None;
        }
        let targets =
            if self.direction == AbsorbDirection::Ancestors && self.targets == self.defaults {
                Vec::new()
            } else {
                self.targets.iter().cloned().collect()
            };
        Some(Applied {
            request: backend::absorb(&self.source, &targets, &[]),
            interactive: false,
            select: Some(self.source.clone()),
            display_diff: false,
            keep_operation: false,
            on_success: None,
        })
    }
}

#[derive(Clone, Debug)]
pub struct DiffRange {
    pub from: Revision,
    pub to: Revision,
    pub from_name: Option<String>,
    pub to_name: Option<String>,
    pub swapped: bool,
    pub has_to: bool,
}

impl DiffRange {
    pub fn new(from: Revision, to: Revision) -> Self {
        let has_to = from != to;
        Self {
            from,
            to,
            from_name: None,
            to_name: None,
            swapped: false,
            has_to,
        }
    }

    pub fn select(&mut self, revision: Revision) {
        let current = if self.swapped {
            &mut self.from
        } else {
            &mut self.to
        };
        if *current != revision {
            *current = revision;
            self.has_to = true;
        }
    }

    pub fn swap(&mut self) {
        std::mem::swap(&mut self.from, &mut self.to);
        self.swapped = !self.swapped;
    }

    pub fn apply(&self) -> Applied {
        let from = self.from_name.as_deref().unwrap_or(&self.from.change);
        let to = self
            .has_to
            .then(|| self.to_name.as_deref().unwrap_or(&self.to.change));
        Applied {
            request: backend::diff_range(from, to),
            interactive: false,
            select: None,
            display_diff: true,
            keep_operation: false,
            on_success: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Applied {
    pub request: Request,
    pub interactive: bool,
    pub select: Option<String>,
    pub display_diff: bool,
    pub keep_operation: bool,
    pub on_success: Option<Box<Applied>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(change: &str) -> Revision {
        Revision {
            change: change.into(),
            commit: format!("commit-{change}"),
        }
    }

    #[test]
    fn insertion_freezes_its_anchor_while_cursor_movement_changes_only_the_destination() {
        let mut operation = Rewrite::new(
            RewriteKind::Rebase,
            vec!["source".into()],
            revision("anchor"),
            Source::Branch,
            Target::Onto,
        );
        operation.set_target(Target::Insert);
        operation.current = revision("destination");
        operation.skip_emptied = true;
        let applied = operation.apply(true);
        assert_eq!(
            applied.request.arguments,
            [
                "--branch",
                "source",
                "--insert-before",
                "destination",
                "--insert-after",
                "anchor",
                "--ignore-immutable",
                "--skip-emptied"
            ]
        );
        assert_eq!(applied.select.as_deref(), Some("source"));
        assert_eq!(
            operation.marker(&revision("anchor")),
            "<< after this >> (skip emptied)"
        );
        operation.source = Source::Descendants;
        assert!(
            operation
                .highlight_query()
                .unwrap()
                .arguments
                .contains(&"(source)::".into())
        );
    }

    #[test]
    fn squash_hands_off_the_terminal_for_description_or_interactive_selection() {
        let mut operation = Squash::new(
            vec!["a".into(), "b".into()],
            revision("c"),
            vec!["path with spaces".into()],
        );
        assert!(operation.apply(false).interactive);
        operation.use_destination_message = true;
        operation.keep_emptied = true;
        let applied = operation.apply(true);
        assert!(!applied.interactive);
        assert_eq!(
            applied.request.arguments,
            [
                "--from",
                "a",
                "--from",
                "b",
                "--into",
                "c",
                "--keep-emptied",
                "--use-destination-message",
                "--ignore-immutable",
                "file:\"path with spaces\""
            ]
        );
        operation.interactive = true;
        assert!(operation.apply(false).interactive);
        assert_eq!(
            operation.marker(&revision("a")),
            "<< keep empty >> (interactive)"
        );
    }

    #[test]
    fn new_between_same_anchor_creates_a_child_without_rebasing_existing_children() {
        let mut operation = NewBetween::new(vec![revision("a")], revision("a"));
        assert_eq!(operation.apply().request.arguments, ["-r", "a"]);
        operation.target = Target::After;
        assert_eq!(operation.apply().request.arguments, ["-r", "a"]);
        operation.current = revision("b");
        operation.toggle();
        operation.current = revision("a");
        operation.toggle();
        assert_eq!(
            operation.apply().request.arguments,
            ["--insert-after", "a", "--insert-after", "b"]
        );
        operation.target = Target::Before;
        assert_eq!(
            operation.apply().request.arguments,
            [
                "--insert-after",
                "a",
                "--insert-before",
                "b",
                "--insert-before",
                "a"
            ]
        );
    }

    #[test]
    fn set_parents_distinguishes_commit_membership_and_preserves_other_parents() {
        let mut operation = SetParents::new(revision("target"));
        operation.parents.insert("commit-parent".into());
        operation.toggle(&revision("parent"));
        operation.toggle(&revision("new-parent"));
        operation.toggle(&revision("target"));
        assert_eq!(
            operation.apply().unwrap().request.arguments,
            [
                "-s",
                "target",
                "-d",
                "parents(target) ~ parent",
                "-d",
                "new-parent"
            ]
        );
        operation.toggle(&revision("parent"));
        operation.toggle(&revision("new-parent"));
        assert!(operation.apply().is_none());
    }

    #[test]
    fn abandon_descendant_selection_replaces_single_selection_and_never_applies_empty_set() {
        let mut operation = Abandon::new(vec!["a".into()]);
        operation.toggle("a", true);
        assert_eq!(operation.query().arguments[1], "a::");
        operation.resolved = vec!["a".into(), "child".into()];
        assert_eq!(
            operation.apply(true).unwrap().request.arguments,
            [
                "--retain-bookmarks",
                "-r",
                "a",
                "-r",
                "child",
                "--ignore-immutable"
            ]
        );
        operation.toggle("a", true);
        operation.resolved.clear();
        assert!(operation.apply(false).is_none());
        assert_eq!(operation.query().arguments[1], "none()");
    }

    #[test]
    fn absorb_retains_default_target_policy_and_empty_explicit_selection_cancels() {
        let mut operation = Absorb::new("source".into());
        operation.load_defaults("source\na\nb\n");
        assert_eq!(
            operation.apply().unwrap().request.arguments,
            ["--from", "source", "--color", "never"]
        );
        operation.queue_selection("a".into(), false).unwrap();
        operation.finish_selection(Ok("ancestor a\n")).unwrap();
        assert_eq!(
            operation.apply().unwrap().request.arguments,
            ["--from", "source", "--color", "never", "--into", "b"]
        );
        operation.queue_selection("b".into(), false).unwrap();
        operation.finish_selection(Ok("ancestor b\n")).unwrap();
        operation.queue_selection("source".into(), false).unwrap();
        assert!(operation.finish_selection(Ok("")).is_err());
        assert!(operation.apply().is_none());
    }

    #[test]
    fn diff_range_defaults_to_working_copy_then_tracks_the_swapped_endpoint() {
        let mut operation = DiffRange::new(revision("a"), revision("a"));
        assert!(!operation.apply().request.arguments.contains(&"--to".into()));
        operation.select(revision("b"));
        operation.swap();
        operation.select(revision("c"));
        let applied = operation.apply();
        assert_eq!(
            &applied.request.arguments[..4],
            ["--from", "c", "--to", "a"]
        );
        assert!(applied.display_diff);
    }
}
