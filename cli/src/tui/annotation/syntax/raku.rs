// Raku's Chroma lexer changes its first/last rules while scanning nested
// delimiters. Keep those rules on the registry, and restoration stacks on each
// tokenisation, matching the lifetime of the reference lexer and LexerState.

use super::*;

#[derive(Default)]
struct Groups {
    values: Vec<String>,
    names: Vec<String>,
    named: BTreeMap<String, String>,
}

impl Groups {
    fn capture(regex: &Regex, captures: &fancy_regex::Captures<'_, str>) -> Self {
        let names: Vec<_> = regex.capture_names().collect();
        // .NET numbers unnamed captures before named captures.
        let order = (0..names.len())
            .filter(|index| names[*index].is_none())
            .chain((1..names.len()).filter(|index| names[*index].is_some()));
        let mut groups = Self::default();
        for (number, index) in order.enumerate() {
            let name = names[index].map_or_else(|| number.to_string(), str::to_owned);
            let value = captures
                .get(index)
                .map_or("", |capture| capture.as_str())
                .to_owned();
            groups.names.push(name.clone());
            groups.values.push(value.clone());
            groups.named.insert(name, value);
        }
        groups
    }

    fn get(&self, name: &str) -> &str {
        self.named.get(name).map_or("", String::as_str)
    }

    fn set(&mut self, name: &str, value: impl Into<String>) {
        self.named.insert(name.into(), value.into());
    }
}

struct State<'a> {
    text: &'a str,
    position: usize,
    stack: Vec<Vec<String>>,
    replacements: BTreeMap<(String, bool), Vec<Rc<Rule>>>,
}

fn node(kind: &str, attributes: &[(&str, &str)], children: Vec<Node>) -> Node {
    Node {
        kind: kind.into(),
        attributes: attributes
            .iter()
            .map(|(key, value)| ((*key).into(), vec![(*value).into()]))
            .collect(),
        children,
        text: String::new(),
    }
}

fn token(kind: &str) -> Node {
    node("token", &[("type", kind)], Vec::new())
}

fn using(state: &str) -> Node {
    node("usingself", &[("state", state)], Vec::new())
}

fn delimiter_pattern(delimiter: &str, count: usize) -> String {
    format!(
        r"(?<!(?<!\\)\\){}",
        regex::escape(&delimiter.repeat(count.max(1)))
    )
}

fn dynamic_rule(
    pattern: &str,
    emitter: Option<Node>,
    mutations: Vec<Node>,
) -> Result<Rc<Rule>, String> {
    Ok(Rc::new(Rule {
        // Dynamic Chroma rules have neither the ordinary multiline/dot-all
        // flags nor its \G prefix. Matching still requires the current offset.
        regex: RegexBuilder::new(&character_classes(pattern))
            .backtrack_limit(100_000)
            .build()
            .map_err(|error| error.to_string())?,
        lookbehind: None,
        emitter,
        mutations,
    }))
}

impl Registry {
    pub(super) fn raku_tokens(
        &self,
        lexer: usize,
        source: &str,
        initial: &str,
        _nested: bool,
        budget: &mut Budget,
        depth: usize,
    ) -> Result<Vec<Token>, String> {
        let compiled = self.compiled(lexer)?;
        let mut state = State {
            text: source,
            position: 0,
            stack: vec![vec![initial.into()]],
            replacements: BTreeMap::new(),
        };
        let mut tokens = Vec::new();
        while state.position < source.len() && !state.stack.is_empty() {
            budget.step(depth)?;
            let current = state.stack.last().unwrap().clone();
            let mut matched = false;
            for name in &current {
                let rules = compiled.states.get(name).ok_or("unknown Raku state")?;
                for (index, rule) in rules.iter().enumerate() {
                    let replacement = if index == 0 {
                        self.raku_rules
                            .borrow()
                            .get(&(name.clone(), false))
                            .cloned()
                    } else if index + 1 == rules.len() {
                        self.raku_rules.borrow().get(&(name.clone(), true)).cloned()
                    } else {
                        None
                    };
                    let rule = replacement.as_ref().unwrap_or(rule);
                    let Some(captures) = rule
                        .regex
                        .captures_from_pos(source, state.position)
                        .map_err(|error| error.to_string())?
                    else {
                        continue;
                    };
                    let full = captures.get(0).unwrap();
                    if full.start() != state.position {
                        continue;
                    }
                    matched = true;
                    state.position = full.end();
                    let mut groups = Groups::capture(&rule.regex, &captures);
                    for mutation in &rule.mutations {
                        self.raku_mutate(
                            mutation,
                            &mut groups,
                            &current,
                            &mut state,
                            budget,
                            depth,
                        )?;
                    }
                    if let Some(emitter) = &rule.emitter {
                        self.raku_emit(emitter, &groups, lexer, &mut tokens, budget, depth + 1)?;
                    }
                    break;
                }
                if matched {
                    break;
                }
            }
            if !matched {
                let character = source[state.position..].chars().next().unwrap();
                if character == '\n' && current != [initial] {
                    state.stack = vec![vec![initial.into()]];
                    continue;
                }
                let end = state.position + character.len_utf8();
                push(&mut tokens, "Error", &source[state.position..end]);
                state.position = end;
            }
        }
        if state.stack.is_empty() && state.position < source.len() {
            push(&mut tokens, "Error", &source[state.position..]);
        }
        Ok(tokens)
    }

    fn raku_mutate(
        &self,
        mutation: &Node,
        groups: &mut Groups,
        current: &[String],
        state: &mut State<'_>,
        budget: &mut Budget,
        depth: usize,
    ) -> Result<(), String> {
        match mutation.kind.as_str() {
            "mutators" => {
                for child in &mutation.children {
                    self.raku_mutate(child, groups, current, state, budget, depth)?;
                }
            }
            "raku-restore" => {
                let key = (
                    mutation.attr("state").into(),
                    mutation.attr("bottom") == "true",
                );
                if let Some(stack) = state
                    .replacements
                    .get_mut(&key)
                    .filter(|stack| stack.len() > 1)
                {
                    stack.pop();
                    self.raku_rules
                        .borrow_mut()
                        .insert(key, stack.last().unwrap().clone());
                }
            }
            "raku-replace" => {
                let pattern = if mutation.attr("delimiter").is_empty() {
                    mutation.attr("pattern").to_owned()
                } else {
                    delimiter_pattern(
                        mutation.attr("delimiter"),
                        mutation.attr("count").parse().unwrap_or(1),
                    )
                };
                self.raku_replace(
                    mutation.attr("state"),
                    mutation.attr("position") == "-1",
                    &pattern,
                    token(mutation.attr("type")),
                    false,
                    state,
                )?;
                if mutation.attr("pop-state") == "true" {
                    state.stack.pop();
                }
                if mutation.attr("push-state") == "true" {
                    state.stack.push(vec![mutation.attr("state").into()]);
                }
            }
            "raku-brackets" => self.raku_brackets(mutation, groups, state, budget, depth)?,
            _ => mutate(mutation, current, &mut state.stack)?,
        }
        Ok(())
    }

    fn raku_replace(
        &self,
        name: &str,
        bottom: bool,
        pattern: &str,
        emitter: Node,
        restore_bottom: bool,
        state: &mut State<'_>,
    ) -> Result<(), String> {
        let mut mutations = Vec::new();
        if !bottom {
            mutations.push(node("pop", &[("depth", "1")], Vec::new()));
            mutations.push(node("raku-restore", &[("state", name)], Vec::new()));
        }
        if restore_bottom {
            mutations.push(node(
                "raku-restore",
                &[("state", name), ("bottom", "true")],
                Vec::new(),
            ));
        }
        let rule = dynamic_rule(pattern, Some(emitter), mutations)?;
        let key = (name.to_owned(), bottom);
        let stack = state.replacements.entry(key.clone()).or_default();
        if stack.is_empty() {
            stack.push(dynamic_rule(r"\A\z", None, Vec::new())?);
        }
        stack.push(rule.clone());
        self.raku_rules.borrow_mut().insert(key, rule);
        Ok(())
    }

    fn raku_brackets(
        &self,
        mutation: &Node,
        groups: &mut Groups,
        state: &mut State<'_>,
        budget: &mut Budget,
        depth: usize,
    ) -> Result<(), String> {
        let class = mutation.attr("class");
        let opening = if class == "2" {
            groups
                .values
                .get(1..5)
                .ok_or("missing POD opening")?
                .join("")
        } else {
            groups.get("opening_delimiters").to_owned()
        };
        let first = opening.chars().next().ok_or("missing Raku delimiter")?;
        let mirrored = mutation
            .attr("opening")
            .chars()
            .zip(mutation.attr("closing").chars())
            .find_map(|(open, close)| (open == first).then_some(close));
        let mut closing = mirrored.map_or_else(
            || opening.clone(),
            |close| close.to_string().repeat(opening.chars().count()),
        );
        match class {
            "3" => {
                let kind = match groups.get("keyword") {
                    "B" => "GenericStrong",
                    "I" => "GenericEmph",
                    "U" => "GenericUnderline",
                    _ => "LiteralStringOther",
                };
                self.raku_replace("pod-formatter", true, ".+?", token(kind), false, state)?;
                self.raku_replace(
                    "pod-formatter",
                    false,
                    &delimiter_pattern(&closing, 1),
                    token("Punctuation"),
                    true,
                    state,
                )?;
                state.stack.push(vec!["pod-formatter".into()]);
                return Ok(());
            }
            "6" | "7" => {
                let (pattern, emitter) = if class == "6" {
                    let delimiter =
                        mirrored.map_or_else(|| opening.clone(), |value| value.to_string());
                    (delimiter_pattern(&delimiter, 1), token("Punctuation"))
                } else {
                    let delimiter = regex::escape(&opening);
                    (
                        format!(r"({delimiter})((?:\\\\|\\/|.)*?)({delimiter})"),
                        node(
                            "bygroups",
                            &[],
                            vec![token("Punctuation"), using("qq"), token("Punctuation")],
                        ),
                    )
                };
                self.raku_replace("regex", false, &pattern, emitter, false, state)?;
                state.stack.pop();
                state.stack.push(vec!["regex".into()]);
                return Ok(());
            }
            _ => {}
        }

        let mut end = state.text.len();
        if mirrored.is_none() && class != "2" {
            end = index_at(state.text, &closing, state.position).unwrap_or(end);
        } else {
            let pod = if class == "2" {
                Some(
                    RegexBuilder::new(&format!(
                        r"{}=end\s+{}",
                        groups.get("ws"),
                        regex::escape(groups.get("name"))
                    ))
                    .backtrack_limit(100_000)
                    .build()
                    .map_err(|error| error.to_string())?,
                )
            } else {
                None
            };
            let mut nesting = 1;
            let mut search = state.position;
            while nesting > 0 {
                budget.step(depth)?;
                let next_close = if let Some(regex) = &pod {
                    let found = regex
                        .find_from_pos(state.text, search)
                        .map_err(|error| error.to_string())?;
                    if let Some(found) = found {
                        closing = found.as_str().into();
                        Some(found.start())
                    } else {
                        None
                    }
                } else {
                    index_at(state.text, &closing, search)
                };
                let Some(close) = next_close else { break };
                let open = index_at(state.text, &opening, search);
                if let Some(open) = open.filter(|open| *open < close) {
                    nesting += 1;
                    search = open + opening.len();
                } else {
                    nesting -= 1;
                    end = close;
                    search = close + closing.len();
                }
            }
        }

        let mut consumed = closing.len();
        if class == "0"
            && groups
                .get("adverbs")
                .split(':')
                .any(|value| value == "to" || value == "heredoc")
        {
            if end < state.text.len() {
                let terminator = &state.text[state.position..end];
                if !terminator.is_empty() {
                    let close = index_at(state.text, terminator, end);
                    end = close.unwrap_or(state.text.len());
                    consumed = terminator.len();
                    let start = advance(
                        state.text,
                        state.position,
                        terminator.chars().count() + opening.chars().count() + 1,
                    );
                    if start > end {
                        return Err("invalid Raku heredoc boundary".into());
                    }
                    groups.set(
                        "opening_delimiters",
                        format!("{opening}{}", &state.text[state.position..start]),
                    );
                    groups.set("value", &state.text[start..end]);
                    if close.is_some() {
                        groups.set("closing_delimiters", terminator);
                    }
                    state.position = (end + consumed).min(state.text.len());
                    return Ok(());
                }
                consumed = 0;
            } else {
                end = advance(state.text, state.position, 1);
                consumed = 0;
            }
        }
        let after = (end + consumed).min(state.text.len());
        if matches!(class, "0" | "1" | "2" | "4") {
            groups.set("value", &state.text[state.position..end]);
            if class != "0" || consumed > 0 {
                groups.set("closing_delimiters", closing);
            }
        } else {
            groups.values[0].push_str(&state.text[state.position..after]);
            groups.values.truncate(1);
        }
        state.position = after;
        Ok(())
    }

    fn raku_emit(
        &self,
        emitter: &Node,
        groups: &Groups,
        lexer: usize,
        tokens: &mut Vec<Token>,
        budget: &mut Budget,
        depth: usize,
    ) -> Result<(), String> {
        budget.step(depth)?;
        match emitter.kind.as_str() {
            "by-group-names" => {
                for name in &groups.names[1..] {
                    if let Some(group) = emitter
                        .children
                        .iter()
                        .find(|child| child.attr("name") == name)
                    {
                        if let Some(child) = group.children.first() {
                            self.emit(
                                child,
                                &[groups.get(name)],
                                lexer,
                                tokens,
                                budget,
                                depth + 1,
                            )?;
                        }
                    } else {
                        push(tokens, "Error", groups.get(name));
                    }
                }
            }
            "raku-colon-pair" => {
                push(tokens, "Punctuation", groups.get("colon"));
                let key = groups.get("key");
                if emitter.attr("type") == "NameAttribute" {
                    push(tokens, "NameAttribute", key);
                } else {
                    let state = if !key.is_empty() && key.chars().all(|ch| ch.is_ascii_digit()) {
                        "common"
                    } else {
                        "Q"
                    };
                    tokens.extend(self.tokenise(lexer, key, state, true, budget, depth + 1)?);
                }
                push(tokens, "Punctuation", groups.get("opening_delimiters"));
                let state = match groups.get("opening_delimiters") {
                    "(" | "{" | "[" => Some("root"),
                    "<<" | "«" => Some("ww"),
                    "<" => Some("Q"),
                    _ => None,
                };
                if let Some(state) = state {
                    tokens.extend(self.tokenise(
                        lexer,
                        groups.get("value"),
                        state,
                        true,
                        budget,
                        depth + 1,
                    )?);
                }
                push(tokens, "Punctuation", groups.get("closing_delimiters"));
            }
            "raku-quote" => {
                for (name, kind) in [
                    ("keyword", "Keyword"),
                    ("adverbs", "LiteralStringAffix"),
                    ("ws", "Text"),
                    ("opening_delimiters", "Punctuation"),
                ] {
                    push(tokens, kind, groups.get(name));
                }
                let adverbs: Vec<_> = groups.get("adverbs").split(':').collect();
                let has = |names: &[&str]| names.iter().any(|name| adverbs.contains(name));
                let closure = has(&["c", "closure"]);
                let variable = has(&["s", "scalar", "a", "array", "h", "hash", "f", "function"]);
                let state = if groups.get("keyword") == "qq" || has(&["qq"]) {
                    "qq"
                } else if has(&["ww"]) {
                    "ww"
                } else if closure && variable {
                    "qq"
                } else if closure {
                    "Q-closure"
                } else if variable {
                    "Q-variable"
                } else {
                    "Q"
                };
                tokens.extend(self.tokenise(
                    lexer,
                    groups.get("value"),
                    state,
                    true,
                    budget,
                    depth + 1,
                )?);
                push(tokens, "Punctuation", groups.get("closing_delimiters"));
            }
            "raku-pod-code" => {
                for (name, kind) in [
                    ("ws", "Comment"),
                    ("keyword", "Keyword"),
                    ("ws2", "Keyword"),
                    ("name", "Keyword"),
                ] {
                    push(tokens, kind, groups.get(name));
                }
                tokens.extend(self.tokenise(
                    lexer,
                    groups.get("config"),
                    "colon-pair-attribute",
                    true,
                    budget,
                    depth + 1,
                )?);
                let language = regex::Regex::new(r":lang\W+(\w+)").unwrap();
                let language = language.captures(groups.get("config"));
                let target = language.as_ref().and_then(|groups| self.get(&groups[1]));
                if let Some(target) = target {
                    tokens.extend(self.tokenise(
                        target,
                        groups.get("value"),
                        "root",
                        false,
                        budget,
                        depth + 1,
                    )?);
                } else {
                    push(tokens, "LiteralStringDoc", groups.get("value"));
                }
                for (name, kind) in [
                    ("ws3", "Comment"),
                    ("end_keyword", "Keyword"),
                    ("ws4", "Keyword"),
                    ("name", "Keyword"),
                ] {
                    push(tokens, kind, groups.get(name));
                }
            }
            _ => {
                let values: Vec<_> = groups.values.iter().map(String::as_str).collect();
                self.emit(emitter, &values, lexer, tokens, budget, depth + 1)?;
            }
        }
        Ok(())
    }
}

fn advance(text: &str, position: usize, count: usize) -> usize {
    text[position..]
        .char_indices()
        .nth(count)
        .map_or(text.len(), |(offset, _)| position + offset)
}

fn index_at(text: &str, needle: &str, mut position: usize) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    while position < text.len() {
        let found = position + text[position..].find(needle)?;
        let prefix = &text[..found];
        if !prefix.ends_with('\\') || prefix.ends_with("\\\\") {
            return Some(found);
        }
        position = advance(text, found, 1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_raku_tokens() {
        #[derive(Deserialize)]
        struct Case {
            source: String,
            tokens: Vec<Token>,
        }
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../assets/chroma-raku.json")).unwrap();
        let registry = Registry::load().unwrap();
        let lexer = registry.get("Raku").unwrap();
        registry.compiled(lexer).unwrap();
        let mut failures = Vec::new();
        for case in cases {
            // The exporter starts a fresh Chroma lexer for each independent
            // source, while nested tokenisation shares its dynamically set rules.
            registry.raku_rules.borrow_mut().clear();
            // Annotation highlights individual lines. This fixture also checks
            // an entire upstream document: grant it a larger test-only budget
            // to compare state transitions independently of the UI work limit.
            let actual = if case.source.len() > 1024 {
                let mut budget = Budget {
                    deadline: Instant::now() + Duration::from_secs(10),
                    steps: 1_000_000,
                };
                registry
                    .tokenise(lexer, &case.source, "root", false, &mut budget, 0)
                    .map(coalesce)
            } else {
                registry.tokens(lexer, &case.source)
            };
            if actual.as_ref().ok() != Some(&case.tokens) {
                let offset = actual.as_ref().map_or(0, |actual| {
                    actual
                        .iter()
                        .zip(&case.tokens)
                        .take_while(|(actual, expected)| actual == expected)
                        .count()
                });
                failures.push(format!(
                    "{:?}: token {offset}\nactual: {:?}\nexpect: {:?}",
                    case.source.chars().take(180).collect::<String>(),
                    actual.as_ref().map(|tokens| tokens
                        .iter()
                        .skip(offset)
                        .take(4)
                        .collect::<Vec<_>>()),
                    case.tokens.iter().skip(offset).take(4).collect::<Vec<_>>()
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} failed:\n{}",
            failures.len(),
            failures
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    #[test]
    fn malformed_reference_inputs_are_bounded() {
        let cases: Vec<BTreeMap<String, String>> =
            serde_json::from_str(include_str!("../../assets/chroma-raku-excluded.json")).unwrap();
        let registry = Registry::load().unwrap();
        let lexer = registry.get("Raku").unwrap();
        registry.compiled(lexer).unwrap();
        for case in cases {
            registry.raku_rules.borrow_mut().clear();
            let start = Instant::now();
            let result = registry.tokens(lexer, &case["source"]);
            if let Ok(tokens) = result {
                assert!(!tokens.iter().any(|token| token.value.contains('\0')));
            }
            assert!(start.elapsed() < Duration::from_secs(2));
        }
    }
}
