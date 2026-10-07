// Chroma 2.27.0 rule interpreter. The frozen rules and this port retain the
// upstream MIT license in assets/CHROMA-LICENSE. No Go runtime is involved.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use fancy_regex::Regex;
use fancy_regex::RegexBuilder;
use serde::Deserialize;

mod custom;
mod raku;

#[derive(Clone, Debug, Default, Deserialize)]
struct Node {
    kind: String,
    #[serde(default)]
    attributes: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    children: Vec<Node>,
    #[serde(default)]
    text: String,
}

impl Node {
    fn attr(&self, key: &str) -> &str {
        self.attributes
            .get(key)
            .and_then(|values| values.first())
            .map_or("", String::as_str)
    }

    fn child_number(&self, name: &str) -> usize {
        self.children
            .iter()
            .find(|child| child.kind == name)
            .and_then(|child| child.text.parse().ok())
            .unwrap_or(0)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Analysis {
    first: bool,
    patterns: Vec<AnalysisPattern>,
}

#[derive(Clone, Debug, Deserialize)]
struct AnalysisPattern {
    pattern: String,
    score: f32,
}

#[derive(Clone, Debug, Deserialize)]
struct Definition {
    name: String,
    aliases: Vec<String>,
    filenames: Vec<String>,
    alias_filenames: Vec<String>,
    insensitive: bool,
    dot_all: bool,
    multiline: bool,
    ensure_newline: bool,
    priority: f32,
    analyse: Option<Analysis>,
    delegate: String,
    remaps: Vec<Remap>,
    mime_types: Vec<String>,
    #[serde(default)]
    states: BTreeMap<String, Vec<Node>>,
}

#[derive(Clone, Debug, Deserialize)]
struct Remap {
    from: String,
    to: String,
    words: Vec<String>,
}

#[derive(Debug)]
struct Rule {
    regex: Regex,
    lookbehind: Option<(Regex, bool)>,
    emitter: Option<Node>,
    mutations: Vec<Node>,
}

#[derive(Debug)]
struct Compiled {
    states: BTreeMap<String, Vec<Rc<Rule>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(super) struct Token {
    pub kind: String,
    pub value: String,
}

#[derive(Clone, Debug)]
pub(super) struct Registry {
    definitions: Rc<Vec<Definition>>,
    compiled: RefCell<HashMap<usize, Result<Rc<Compiled>, String>>>,
    patterns: Rc<Vec<(Vec<globset::GlobMatcher>, Vec<globset::GlobMatcher>)>>,
    raku_rules: RefCell<BTreeMap<(String, bool), Rc<Rule>>>,
}

struct Budget {
    deadline: Instant,
    steps: usize,
}

impl Budget {
    fn step(&mut self, depth: usize) -> Result<(), String> {
        if self.steps == 0 || depth > 128 || Instant::now() >= self.deadline {
            return Err("syntax highlighting exceeded its work limit".into());
        }
        self.steps -= 1;
        Ok(())
    }
}

impl Definition {
    fn priority(&self) -> f32 {
        if self.priority == 0.0 {
            1.0
        } else {
            self.priority
        }
    }

    fn compile(&self) -> Result<Compiled, String> {
        let mut states = BTreeMap::new();
        for name in self.states.keys() {
            self.expand(name, &mut states, &mut Vec::new())?;
        }
        if !states.contains_key("root") {
            return Err(format!("{}: custom lexer has not been ported", self.name));
        }
        Ok(Compiled { states })
    }

    fn expand(
        &self,
        state: &str,
        states: &mut BTreeMap<String, Vec<Rc<Rule>>>,
        visiting: &mut Vec<String>,
    ) -> Result<(), String> {
        if states.contains_key(state) {
            return Ok(());
        }
        if visiting.iter().any(|name| name == state) {
            return Err(format!("{}: cyclic include {state}", self.name));
        }
        visiting.push(state.to_owned());
        let source = self
            .states
            .get(state)
            .ok_or_else(|| format!("{}: missing lexer state {state}", self.name))?;
        let mut rules = Vec::new();
        for (index, node) in source.iter().enumerate() {
            if node.kind == "custom" {
                return Err(format!(
                    "{}/{state}/{index}: custom rule has not been ported",
                    self.name
                ));
            }
            if let Some(include) = node.children.iter().find(|node| node.kind == "include") {
                let included = include.attr("state");
                self.expand(included, states, visiting)?;
                rules.extend(states[included].iter().cloned());
                continue;
            }
            let mut pattern = character_classes(node.attr("pattern"));
            if self.name == "Fish" {
                // These captures occur only inside the keyword lookbehind and
                // are not used by an emitter or backreference.
                pattern = pattern.replace(r"\b(continue|", r"\b(?:continue|");
            }
            if self.name == "V" || self.name == "V shell" {
                // An optional zero-width assertion without captures always
                // succeeds. Fancy-regex correctly rejects quantifying one.
                pattern = pattern.replace("(?=:if +)?", "");
            }
            let compile = |pattern: &str| {
                RegexBuilder::new(pattern)
                    .case_insensitive(self.insensitive)
                    .multi_line(self.multiline)
                    .dot_matches_new_line(self.dot_all)
                    .backtrack_limit(100_000)
                    .build()
            };
            let mut lookbehind = None;
            let mut regex = compile(&format!(r"\G(?:{pattern})"));
            if regex.is_err() && (self.name == "Fish" || self.name == "Svelte") {
                if let Some((assertion, positive, rest)) = leading_lookbehind(&pattern) {
                    // These two lexers use variable-length lookbehinds whose
                    // anchors/lookaheads exceed fancy-regex's reverse matcher.
                    // Match the assertion against the complete prefix instead.
                    lookbehind = Some((
                        compile(&format!(r"(?:{assertion})\z"))
                            .map_err(|error| error.to_string())?,
                        positive,
                    ));
                    regex = compile(&format!(r"\G(?:{rest})"));
                }
            }
            let regex = regex.map_err(|error| format!("{}/{state}/{index}: {error}", self.name))?;
            let mut mutations = Vec::new();
            let mut emitter = None;
            for child in &node.children {
                match child.kind.as_str() {
                    "push" | "pop" | "combined" | "mutators" | "haxe-preprocessor"
                    | "raku-brackets" | "raku-replace" => mutations.push(child.clone()),
                    _ => emitter = Some(child.clone()),
                }
            }
            rules.push(Rc::new(Rule {
                regex,
                lookbehind,
                emitter,
                mutations,
            }));
        }
        states.insert(state.to_owned(), rules);
        visiting.pop();
        Ok(())
    }
}

impl Registry {
    pub fn load() -> Result<Self, String> {
        let definitions: Vec<Definition> =
            serde_json::from_str(include_str!("../assets/chroma-lexers.json"))
                .map_err(|error| error.to_string())?;
        let globs = |patterns: &[String]| -> Result<Vec<globset::GlobMatcher>, String> {
            patterns
                .iter()
                .map(|pattern| {
                    globset::GlobBuilder::new(pattern)
                        .backslash_escape(true)
                        .literal_separator(true)
                        .build()
                        .map(|glob| glob.compile_matcher())
                        .map_err(|error| error.to_string())
                })
                .collect()
        };
        let patterns = definitions
            .iter()
            .map(|definition| {
                Ok((
                    globs(&definition.filenames)?,
                    globs(&definition.alias_filenames)?,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            definitions: Rc::new(definitions),
            compiled: RefCell::new(HashMap::new()),
            patterns: Rc::new(patterns),
            raku_rules: RefCell::new(BTreeMap::new()),
        })
    }

    fn compiled(&self, lexer: usize) -> Result<Rc<Compiled>, String> {
        self.compiled
            .borrow_mut()
            .entry(lexer)
            .or_insert_with(|| self.definitions[lexer].compile().map(Rc::new))
            .clone()
    }

    fn get(&self, name: &str) -> Option<usize> {
        for exact in [true, false] {
            for aliases in [false, true] {
                if let Some(index) = self.definitions.iter().rposition(|definition| {
                    let matches = |value: &str| {
                        if exact {
                            value == name
                        } else {
                            value.to_lowercase() == name.to_lowercase()
                        }
                    };
                    if aliases {
                        definition.aliases.iter().any(|alias| matches(alias))
                    } else {
                        matches(&definition.name)
                    }
                }) {
                    return Some(index);
                }
            }
        }
        let extension = self.match_path(&format!("filename.{name}"));
        let filename = self.match_path(name);
        match (extension, filename) {
            (Some(a), Some(b))
                if self.definitions[b].priority() > self.definitions[a].priority() =>
            {
                Some(b)
            }
            _ => extension.or(filename),
        }
    }

    fn match_path(&self, path: &str) -> Option<usize> {
        const SUFFIXES: &[&str] = &[
            "~",
            ".bak",
            ".old",
            ".orig",
            ".dpkg-dist",
            ".dpkg-old",
            ".ucf-dist",
            ".ucf-new",
            ".ucf-old",
            ".rpmnew",
            ".rpmorig",
            ".rpmsave",
            ".in",
        ];
        let name = std::path::Path::new(path).file_name()?.to_str()?;
        for aliases in [false, true] {
            let mut best = None;
            for (index, (primary, secondary)) in self.patterns.iter().enumerate() {
                let patterns = if aliases { secondary } else { primary };
                if patterns.iter().any(|pattern| {
                    pattern.is_match(name)
                        || SUFFIXES.iter().any(|suffix| {
                            name.strip_suffix(suffix)
                                .is_some_and(|name| pattern.is_match(name))
                        })
                }) && best.is_none_or(|previous: usize| {
                    self.definitions[index].priority() > self.definitions[previous].priority()
                }) {
                    best = Some(index);
                }
            }
            if best.is_some() {
                return best;
            }
        }
        None
    }

    pub fn select(&self, path: &str, source: &str) -> Option<usize> {
        self.match_path(path)
            .or_else(|| {
                let mut best = None;
                let mut score = 0.0;
                for index in 0..self.definitions.len() {
                    let candidate = self.analyse(index, source);
                    if candidate > score {
                        best = Some(index);
                        score = candidate;
                    }
                }
                best
            })
            // Chroma's unregistered fallback and its plaintext lexer use the same
            // rules. Reuse that definition rather than duplicating its rule set.
            .or_else(|| self.get("plaintext"))
    }

    fn analyse(&self, lexer: usize, source: &str) -> f32 {
        let definition = &self.definitions[lexer];
        if !definition.delegate.is_empty() {
            return self
                .get(&definition.delegate)
                .map_or(0.0, |lexer| self.analyse(lexer, source));
        }
        if let Some(score) = custom::analyse(&definition.name, source) {
            return score;
        }
        let mut score: f32 = 0.0;
        if let Some(analysis) = &definition.analyse {
            for pattern in &analysis.patterns {
                if RegexBuilder::new(&character_classes(&pattern.pattern))
                    .case_insensitive(definition.insensitive)
                    .backtrack_limit(100_000)
                    .build()
                    .is_ok_and(|regex| regex.is_match(source).unwrap_or(false))
                {
                    score += pattern.score;
                    if analysis.first {
                        break;
                    }
                }
            }
        }
        score.min(1.0)
    }

    pub fn tokens(&self, lexer: usize, source: &str) -> Result<Vec<Token>, String> {
        let source = source.replace("\r\n", "\n").replace('\r', "\n");
        let mut budget = Budget {
            deadline: Instant::now() + Duration::from_millis(250),
            steps: 100_000,
        };
        self.tokenise(lexer, &source, "root", false, &mut budget, 0)
            .map(coalesce)
    }

    fn tokenise(
        &self,
        lexer: usize,
        source: &str,
        initial: &str,
        nested: bool,
        budget: &mut Budget,
        depth: usize,
    ) -> Result<Vec<Token>, String> {
        budget.step(depth)?;
        if self.definitions[lexer].name == "Raku" {
            return self.raku_tokens(lexer, source, initial, nested, budget, depth);
        }
        if self.definitions[lexer].name == "markdown" {
            if let Some((front, rest)) = custom::frontmatter(source) {
                let yaml = self.get("YAML").ok_or("missing YAML lexer")?;
                let mut tokens = self.tokenise(yaml, front, initial, nested, budget, depth + 1)?;
                tokens.extend(self.tokenise(lexer, rest, initial, nested, budget, depth + 1)?);
                return Ok(tokens);
            }
        }
        let compiled = self.compiled(lexer)?;
        let extra_newline =
            !nested && self.definitions[lexer].ensure_newline && !source.ends_with('\n');
        let text = if extra_newline {
            format!("{source}\n")
        } else {
            source.to_owned()
        };
        let mut stack = vec![vec![initial.to_owned()]];
        let mut position = 0;
        let mut tokens = Vec::new();
        let mut haxe_stack = Vec::new();
        while position < source.len() && !stack.is_empty() {
            budget.step(depth)?;
            let states = stack.last().unwrap().clone();
            let mut matched = false;
            for state in &states {
                let rules = compiled
                    .states
                    .get(state)
                    .ok_or_else(|| format!("unknown syntax state {state}"))?;
                for rule in rules {
                    if let Some((assertion, positive)) = &rule.lookbehind {
                        if assertion
                            .is_match(&text[..position])
                            .map_err(|error| error.to_string())?
                            != *positive
                        {
                            continue;
                        }
                    }
                    let captures = rule
                        .regex
                        .captures_from_pos(&text, position)
                        .map_err(|error| error.to_string())?;
                    let Some(captures) = captures else {
                        continue;
                    };
                    let full = captures.get(0).unwrap();
                    if full.start() != position {
                        continue;
                    }
                    matched = true;
                    position = full.end();
                    let groups: Vec<_> = (0..captures.len())
                        .map(|index| captures.get(index).map_or("", |capture| capture.as_str()))
                        .collect();
                    for mutation in &rule.mutations {
                        if mutation.kind == "haxe-preprocessor" {
                            custom::haxe(&groups, &mut stack, &mut haxe_stack);
                        } else {
                            mutate(mutation, &states, &mut stack)?;
                        }
                    }
                    if let Some(emitter) = &rule.emitter {
                        self.emit(emitter, &groups, lexer, &mut tokens, budget, depth + 1)?;
                    }
                    break;
                }
                if matched {
                    break;
                }
            }
            if !matched {
                let character = text[position..].chars().next().unwrap();
                if character == '\n' && states != [initial] {
                    stack = vec![vec![initial.to_owned()]];
                    continue;
                }
                push(
                    &mut tokens,
                    "Error",
                    &text[position..position + character.len_utf8()],
                );
                position += character.len_utf8();
            }
        }
        if stack.is_empty() && position < text.len() {
            push(&mut tokens, "Error", &text[position..]);
        }
        self.wrap(lexer, source, tokens, initial, nested, budget, depth)
    }

    fn emit(
        &self,
        node: &Node,
        groups: &[&str],
        lexer: usize,
        tokens: &mut Vec<Token>,
        budget: &mut Budget,
        depth: usize,
    ) -> Result<(), String> {
        budget.step(depth)?;
        match node.kind.as_str() {
            "go-raw-string" => {
                push(tokens, "LiteralString", groups[1]);
                let template = self
                    .get("Go Text Template")
                    .ok_or("missing Go template lexer")?;
                for token in self.tokenise(template, groups[2], "root", true, budget, depth + 1)? {
                    push(
                        tokens,
                        if token.kind == "Other" {
                            "LiteralString"
                        } else {
                            &token.kind
                        },
                        &token.value,
                    );
                }
                push(tokens, "LiteralString", groups[3]);
            }
            "rst-code-block" => {
                for (kind, group) in [
                    "Punctuation",
                    "Text",
                    "OperatorWord",
                    "Punctuation",
                    "Text",
                    "Keyword",
                    "Text",
                ]
                .iter()
                .zip(&groups[1..8])
                {
                    push(tokens, kind, group);
                }
                let code = groups[8..].join("");
                if let Some(target) = self.get(groups[6]) {
                    tokens.extend(self.tokenise(
                        target,
                        &code,
                        "root",
                        false,
                        budget,
                        depth + 1,
                    )?);
                } else {
                    push(tokens, "LiteralString", &code);
                }
            }
            "token" => push(tokens, node.attr("type"), groups[0]),
            "bygroups" => {
                if node.children.len() + 1 != groups.len() {
                    push(tokens, "Error", groups[0]);
                } else {
                    for (emitter, group) in node.children.iter().zip(&groups[1..]) {
                        self.emit(emitter, &[*group], lexer, tokens, budget, depth + 1)?;
                    }
                }
            }
            "using" | "usingself" => {
                let target = if node.kind == "using" {
                    self.get(node.attr("lexer"))
                        .ok_or_else(|| format!("unknown lexer {}", node.attr("lexer")))?
                } else {
                    lexer
                };
                let state = if node.kind == "usingself" {
                    node.attr("state")
                } else {
                    "root"
                };
                for token in self.tokenise(target, groups[0], state, true, budget, depth + 1)? {
                    push(tokens, &token.kind, &token.value);
                }
            }
            "usingbygroup" => {
                let name = node.child_number("sublexer_name_group");
                let code = node.child_number("code_group");
                let emitters = node
                    .children
                    .iter()
                    .find(|node| node.kind == "emitters")
                    .ok_or("missing group emitters")?;
                let target = groups.get(name).and_then(|name| self.get(name));
                for (index, (emitter, group)) in
                    emitters.children.iter().zip(&groups[1..]).enumerate()
                {
                    if let Some(target) = target.filter(|_| index + 1 == code) {
                        for token in
                            self.tokenise(target, group, "root", false, budget, depth + 1)?
                        {
                            push(tokens, &token.kind, &token.value);
                        }
                    } else {
                        self.emit(emitter, &[*group], lexer, tokens, budget, depth + 1)?;
                    }
                }
            }
            _ => return Err(format!("unsupported syntax emitter {}", node.kind)),
        }
        Ok(())
    }
}

// .NET character classes treat a nested opening bracket and an initial closing
// bracket as literals. Rust's regex syntax gives the former set semantics.
fn leading_lookbehind(pattern: &str) -> Option<(&str, bool, &str)> {
    let positive = if pattern.starts_with("(?<=") {
        true
    } else if pattern.starts_with("(?<!") {
        false
    } else {
        return None;
    };
    let mut depth = 1;
    let mut escaped = false;
    let mut class = false;
    for (position, character) in pattern.char_indices().skip(4) {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '[' => class = true,
            ']' => class = false,
            '(' if !class => depth += 1,
            ')' if !class => {
                depth -= 1;
                if depth == 0 {
                    return Some((&pattern[4..position], positive, &pattern[position + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

fn character_classes(pattern: &str) -> String {
    // regexp2 2.8.0 drops the digit category when it follows the negated
    // word category in a class. Preserve the frozen reference's result,
    // including its classification of digits as identifiers in some lexers.
    let mut result = String::new();
    let mut characters = pattern.chars();
    let mut inside = false;
    let mut initial = false;
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                if let Some(escaped) = characters.next() {
                    // .NET quotes angle brackets; fancy-regex treats these as
                    // word-boundary extensions, including zero-width matches.
                    if escaped != '<' && escaped != '>' {
                        result.push(character);
                    }
                    result.push(escaped);
                    if inside && escaped == 'W' && characters.clone().take(2).eq(['\\', 'd']) {
                        characters.next();
                        characters.next();
                    }
                }
                initial = false;
            }
            '[' if inside => {
                result.push_str(r"\[");
                initial = false;
            }
            '[' => {
                result.push('[');
                inside = true;
                initial = true;
            }
            ']' if inside && initial => {
                result.push_str(r"\]");
                initial = false;
            }
            ']' => {
                result.push(']');
                inside = false;
            }
            '^' if inside && initial => result.push('^'),
            _ => {
                result.push(character);
                initial = false;
            }
        }
    }
    result
}

fn mutate(node: &Node, current: &[String], stack: &mut Vec<Vec<String>>) -> Result<(), String> {
    match node.kind.as_str() {
        "push" => {
            if let Some(states) = node.attributes.get("state") {
                for state in states {
                    if state == "#pop" {
                        stack.pop();
                    } else {
                        stack.push(vec![state.clone()]);
                    }
                }
            } else {
                stack.push(current.to_vec());
            }
        }
        "pop" => {
            let depth = node
                .attr("depth")
                .parse::<usize>()
                .map_err(|error| error.to_string())?;
            stack.truncate(
                stack
                    .len()
                    .checked_sub(depth)
                    .ok_or("syntax stack underflow")?,
            );
        }
        "combined" => stack.push(node.attributes.get("state").cloned().unwrap_or_default()),
        "mutators" => {
            for child in &node.children {
                mutate(child, current, stack)?;
            }
        }
        _ => return Err(format!("unsupported syntax mutator {}", node.kind)),
    }
    Ok(())
}

fn push(tokens: &mut Vec<Token>, kind: &str, value: &str) {
    if value.is_empty() || kind == "Ignore" {
        return;
    }
    tokens.push(Token {
        kind: kind.to_owned(),
        value: value.to_owned(),
    });
}

fn coalesce(tokens: Vec<Token>) -> Vec<Token> {
    let mut result: Vec<Token> = Vec::new();
    for token in tokens {
        if let Some(previous) = result
            .last_mut()
            .filter(|previous| previous.kind == token.kind)
        {
            previous.value.push_str(&token.value);
        } else {
            result.push(token);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_rule_compatibility() {
        let registry = Registry::load().unwrap();
        let failures: Vec<_> = registry
            .definitions
            .iter()
            .enumerate()
            .filter_map(|(index, _)| registry.compiled(index).err())
            .collect();
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    fn frozen_line_tokens() {
        #[derive(Deserialize)]
        struct Case {
            lexer: String,
            source: String,
            tokens: Vec<Token>,
        }
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../assets/chroma-cases.json")).unwrap();
        let registry = Registry::load().unwrap();
        let mut failures: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for case in cases {
            let lexer = registry.get(&case.lexer).unwrap();
            let actual = registry.tokens(lexer, &case.source);
            if actual.as_ref().ok() != Some(&case.tokens) {
                let entries = failures.entry(case.lexer.clone()).or_default();
                if entries.len() < 2 {
                    entries.push(format!(
                        "{} {:?}\nactual: {:?}\nexpect: {:?}",
                        case.lexer, case.source, actual, case.tokens
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{}",
            failures
                .values()
                .flatten()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    #[test]
    fn frozen_filename_and_content_selection() {
        #[derive(Deserialize)]
        struct Case {
            path: String,
            source: String,
            lexer: String,
        }
        let registry = Registry::load().unwrap();
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../assets/chroma-selection.json")).unwrap();
        let mut failures = Vec::new();
        for case in cases {
            let actual = registry
                .select(&case.path, &case.source)
                .map(|index| registry.definitions[index].name.as_str());
            let expected = if case.lexer == "fallback" {
                "plaintext"
            } else {
                case.lexer.as_str()
            };
            if actual != Some(expected) {
                failures.push(format!(
                    "{} {:?}: {actual:?} != {}",
                    case.path, case.source, case.lexer
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn nonprogressing_reference_rule_is_bounded() {
        let registry = Registry::load().unwrap();
        let lexer = registry.get("Jungle").unwrap();
        let start = Instant::now();
        assert!(
            registry
                .tokens(lexer, "fn main() { println!(\"你好 🙂\"); }")
                .is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
