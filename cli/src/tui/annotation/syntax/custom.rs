use super::*;

pub(super) fn analyse(name: &str, source: &str) -> Option<f32> {
    Some(match name {
        "Go" => {
            if source.contains("package ") {
                if source.contains("fmt.") { 0.5 } else { 0.1 }
            } else {
                0.0
            }
        }
        "dns" => {
            if regex::Regex::new(r"(?m)^@\s+IN\s+SOA\s+")
                .unwrap()
                .is_match(source)
            {
                1.0
            } else {
                0.0
            }
        }
        "Zed" => {
            let definition = source.contains("definition ");
            let relation = source.contains("relation ");
            let permission = source.contains("permission ");
            if definition && relation && permission {
                0.9
            } else if definition || relation {
                0.5
            } else if permission {
                0.25
            } else {
                0.0
            }
        }
        "MySQL" => {
            let backticks = regex::Regex::new(r"`[a-zA-Z_][a-zA-Z_0-9]*`")
                .unwrap()
                .find_iter(source)
                .count();
            let brackets = regex::Regex::new(r"\[[a-zA-Z_][a-zA-Z_0-9]*\]")
                .unwrap()
                .find_iter(source)
                .count();
            if backticks + brackets >= 1 && backticks >= 2 * brackets {
                0.5
            } else if backticks > brackets {
                0.2
            } else if backticks > 0 {
                0.1
            } else {
                0.0
            }
        }
        _ => return None,
    })
}

pub(super) fn frontmatter(source: &str) -> Option<(&str, &str)> {
    let first = source.find('\n')?;
    if source[..first].trim_end_matches('\r') != "---" {
        return None;
    }
    let mut offset = first + 1;
    for line in source[offset..].split_inclusive('\n') {
        if !line.ends_with('\n') {
            break;
        }
        offset += line.len();
        if line.trim_end_matches('\n').trim_end_matches('\r') == "---" {
            return Some(source.split_at(offset));
        }
    }
    None
}

pub(super) fn haxe(
    groups: &[&str],
    stack: &mut Vec<Vec<String>>,
    saved: &mut Vec<Vec<Vec<String>>>,
) {
    let directive = groups.get(2).copied().unwrap_or("");
    match directive {
        "if" => saved.push(stack.clone()),
        "else" | "elseif" => {
            if let Some(previous) = saved.last() {
                *stack = previous.clone();
            }
        }
        "end" => {
            saved.pop();
        }
        _ => {}
    }
    match directive {
        "if" | "elseif" => stack.push(vec!["preproc-expr".into()]),
        "error" => stack.push(vec!["preproc-error".into()]),
        _ => {}
    }
}

impl Registry {
    pub(super) fn wrap(
        &self,
        lexer: usize,
        source: &str,
        mut tokens: Vec<Token>,
        initial: &str,
        nested: bool,
        budget: &mut Budget,
        depth: usize,
    ) -> Result<Vec<Token>, String> {
        let definition = &self.definitions[lexer];
        for token in &mut tokens {
            let original = token.kind.clone();
            for mapping in &definition.remaps {
                if mapping.from == original
                    && (mapping.words.is_empty() || mapping.words.contains(&token.value))
                {
                    token.kind.clone_from(&mapping.to);
                }
            }
        }
        if !definition.delegate.is_empty() {
            let target = self
                .get(&definition.delegate)
                .ok_or("missing delegated lexer")?;
            if tokens.iter().all(|token| token.kind == "Other") {
                // DelegatingLexer retries the original input when the outer
                // language found no insertions. Its EnsureNL is not inherited.
                return self.tokenise(target, source, initial, nested, budget, depth + 1);
            }
            let others: String = tokens
                .iter()
                .filter(|token| token.kind == "Other")
                .map(|token| token.value.as_str())
                .collect();
            let delegated = self.tokenise(target, &others, initial, nested, budget, depth + 1)?;
            let mut source = delegated.into_iter();
            let mut pending = source.next();
            let mut result = Vec::new();
            for token in tokens {
                if token.kind != "Other" {
                    result.push(token);
                    continue;
                }
                let mut remaining = token.value.len();
                while remaining > 0 {
                    let Some(mut token) = pending.take() else {
                        break;
                    };
                    let length = remaining.min(token.value.len());
                    if !token.value.is_char_boundary(length) {
                        return Err("delegated lexer split a character".into());
                    }
                    let tail = token.value.split_off(length);
                    remaining -= length;
                    let kind = token.kind.clone();
                    result.push(token);
                    pending = if tail.is_empty() {
                        source.next()
                    } else {
                        Some(Token { kind, value: tail })
                    };
                }
            }
            if let Some(token) = pending {
                result.push(token);
            }
            result.extend(source);
            tokens = result;
        }
        if definition.name == "HTTP" {
            let mut content_type = String::new();
            let mut header = false;
            let mut result = Vec::new();
            for mut token in tokens {
                if token.kind == "Name" && token.value.eq_ignore_ascii_case("content-type") {
                    header = true;
                } else if token.kind == "Literal" && header {
                    header = false;
                    content_type = token
                        .value
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                } else if token.kind == "Generic" && !content_type.is_empty() {
                    let target = self.match_mime(&content_type).or_else(|| {
                        let (prefix, _) = content_type.split_once('/')?;
                        let (_, suffix) = content_type.rsplit_once('+')?;
                        self.match_mime(&format!("{prefix}/{suffix}"))
                    });
                    if let Some(target) = target {
                        result.extend(self.tokenise(
                            target,
                            &token.value,
                            "root",
                            false,
                            budget,
                            depth + 1,
                        )?);
                        continue;
                    }
                    token.kind = "Text".into();
                }
                result.push(token);
            }
            tokens = result;
        }
        Ok(tokens)
    }

    fn match_mime(&self, name: &str) -> Option<usize> {
        let mut best = None;
        for (index, definition) in self.definitions.iter().enumerate() {
            if definition.mime_types.iter().any(|mime| mime == name)
                && best.is_none_or(|previous: usize| {
                    definition.priority() > self.definitions[previous].priority()
                })
            {
                best = Some(index);
            }
        }
        best
    }
}
