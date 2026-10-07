// Translate the POSIX syntax accepted by Go's regexp package into the syntax
// used by regex-automata. Matching priority is handled by the caller.
pub fn translate(pattern: &str) -> Option<String> {
    Parser { rest: pattern }.expression(0)
}

struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn next(&mut self) -> Option<char> {
        let value = self.rest.chars().next()?;
        self.rest = &self.rest[value.len_utf8()..];
        Some(value)
    }

    fn expression(&mut self, depth: usize) -> Option<String> {
        if depth > 250 {
            return None;
        }
        let mut result = String::new();
        let mut atom: Option<String> = None;
        while let Some(character) = self.next() {
            let repeat = match character {
                '*' | '+' | '?' => Some(character.to_string()),
                '{' => self.repeat()?,
                _ => None,
            };
            if let Some(repeat) = repeat {
                let previous = atom.take()?;
                atom = Some(format!("(?:{previous}){repeat}"));
                continue;
            }
            if let Some(previous) = atom.take() {
                result.push_str(&previous);
            }
            atom = Some(match character {
                ')' => return (depth > 0).then_some(result),
                '(' => format!("(?:{})", self.expression(depth + 1)?),
                '|' => {
                    result.push('|');
                    continue;
                }
                '.' | '^' | '$' => character.to_string(),
                '[' => self.class()?,
                '\\' => self.escape()?,
                _ => regex::escape(&character.to_string()),
            });
        }
        if depth != 0 {
            return None;
        }
        result.push_str(atom.as_deref().unwrap_or(""));
        Some(result)
    }

    fn repeat(&mut self) -> Option<Option<String>> {
        let Some(end) = self.rest.find('}') else {
            return Some(None);
        };
        let range = &self.rest[..end];
        let valid_number = |number: &str| {
            !number.is_empty()
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && (number == "0" || !number.starts_with('0'))
        };
        let (minimum, maximum) = range.split_once(',').unwrap_or((range, range));
        if !valid_number(minimum) || (!maximum.is_empty() && !valid_number(maximum)) {
            return Some(None);
        }
        let min: usize = minimum.parse().ok()?;
        let max: Option<usize> = if maximum.is_empty() {
            None
        } else {
            Some(maximum.parse().ok()?)
        };
        if min > 1000 || max.is_some_and(|max| max > 1000 || max < min) {
            return None;
        }
        self.rest = &self.rest[end + 1..];
        Some(Some(format!("{{{range}}}")))
    }

    fn escape(&mut self) -> Option<String> {
        let character = self.next()?;
        let decoded = match character {
            'a' => '\u{7}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\u{b}',
            'x' => {
                let digits = if self.rest.starts_with('{') {
                    let end = self.rest.find('}')?;
                    let digits = &self.rest[1..end];
                    self.rest = &self.rest[end + 1..];
                    digits
                } else {
                    let digits = self.rest.get(..2)?;
                    self.rest = &self.rest[2..];
                    digits
                };
                if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                char::from_u32(u32::from_str_radix(digits, 16).ok()?)?
            }
            '0'..='7' => {
                let mut value = character.to_digit(8)?;
                let mut count = 1;
                while count < 3 {
                    let Some(digit) = self.rest.chars().next().and_then(|value| value.to_digit(8))
                    else {
                        break;
                    };
                    self.next();
                    value = value * 8 + digit;
                    count += 1;
                }
                if count == 1 && character != '0' {
                    return None;
                }
                char::from_u32(value)?
            }
            value if value.is_ascii() && !value.is_ascii_alphanumeric() => value,
            _ => return None,
        };
        Some(regex::escape(&decoded.to_string()))
    }

    fn class(&mut self) -> Option<String> {
        let mut result = String::from("[");
        if self.rest.starts_with('^') {
            self.next();
            result.push_str("^\\n");
        }
        let mut first = true;
        while first || !self.rest.starts_with(']') {
            if self.rest.is_empty() {
                return None;
            }
            if self.rest.starts_with('-') && !first && !self.rest.starts_with("-]") {
                return None;
            }
            first = false;
            if self.rest.starts_with("[:") {
                if let Some(end) = self.rest.find(":]") {
                    result.push_str(&self.rest[..end + 2]);
                    self.rest = &self.rest[end + 2..];
                    continue;
                }
            }
            result.push_str(&self.class_character()?);
            if self.rest.starts_with('-') && !self.rest.starts_with("-]") {
                self.next();
                result.push('-');
                result.push_str(&self.class_character()?);
            }
        }
        self.next();
        result.push(']');
        Some(result)
    }

    fn class_character(&mut self) -> Option<String> {
        let character = self.next()?;
        if character == '\\' {
            return self.escape();
        }
        Some(regex::escape(&character.to_string()))
    }
}
