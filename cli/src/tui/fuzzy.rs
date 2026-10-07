// Port of github.com/sahilm/fuzzy v0.1.3; see assets/FUZZY-LICENSE.
use regex::Regex;

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Match {
    pub index: usize,
    pub offsets: Vec<usize>,
    pub score: i64,
}

pub fn search(query: &str, values: &[String]) -> Vec<Match> {
    search_words(query.split_whitespace(), values)
}

pub fn search_literal(query: &str, values: &[String]) -> Vec<Match> {
    if query.is_empty() {
        return Vec::new();
    }
    search_words(std::iter::once(query), values)
}

fn search_words<'a>(words: impl Iterator<Item = &'a str>, values: &[String]) -> Vec<Match> {
    let mut matches: Vec<_> = (0..values.len())
        .map(|index| Match {
            index,
            offsets: Vec::new(),
            score: 0,
        })
        .collect();
    for word in words {
        let characters: Vec<_> = word.chars().collect();
        let folds: Vec<_> = characters
            .iter()
            .map(|character| {
                Regex::new(&format!(
                    "(?i)\\A{}\\z",
                    regex::escape(&character.to_string())
                ))
                .unwrap()
            })
            .collect();
        matches = matches
            .into_iter()
            .filter_map(|previous| {
                find(&characters, &folds, &values[previous.index]).map(|(offsets, score)| Match {
                    index: previous.index,
                    offsets,
                    score,
                })
            })
            .collect();
        matches.sort_by(|a, b| b.score.cmp(&a.score));
    }
    matches
}

fn find(pattern: &[char], folds: &[Regex], value: &str) -> Option<(Vec<usize>, i64)> {
    let value = value.split('\0').next().unwrap_or("");
    let chars: Vec<_> = value.char_indices().collect();
    let mut offsets = Vec::new();
    let mut score = 0i64;
    let mut pattern_index = 0;
    let mut best_score = -1i64;
    let mut best_offset = None;
    let mut adjacent = 0i64;
    let equal = |character: char, index: usize| {
        if character.is_ascii() && pattern[index].is_ascii() {
            character.eq_ignore_ascii_case(&pattern[index])
        } else {
            folds[index].is_match(&character.to_string())
        }
    };
    for (position, &(offset, character)) in chars.iter().enumerate() {
        if equal(character, pattern_index) {
            let mut candidate = if offset == 0 { 10i64 } else { 0 };
            if let Some(&(previous_offset, previous)) =
                position.checked_sub(1).and_then(|index| chars.get(index))
            {
                if previous.is_lowercase() && character.is_uppercase() {
                    candidate += 20;
                }
                if "/-_ .\\".contains(previous) {
                    candidate += 20;
                }
                if offsets.last() == Some(&previous_offset) {
                    let bonus = adjacent.wrapping_mul(2).wrapping_add(5);
                    candidate = candidate.wrapping_add(bonus);
                    adjacent = adjacent.wrapping_add(bonus);
                }
            }
            if candidate > best_score {
                best_score = candidate;
                best_offset = Some(offset);
            }
        }
        let next = chars.get(position + 1).map(|&(_, character)| character);
        if next.is_none()
            || (pattern_index + 1 < pattern.len()
                && next.is_some_and(|character| equal(character, pattern_index + 1)))
        {
            if let Some(offset) = best_offset {
                if offsets.is_empty() {
                    best_score += (offset as i64 * -5).max(-15);
                }
                score = score.wrapping_add(best_score);
                offsets.push(offset);
                best_score = -1;
                pattern_index += 1;
            }
        }
    }
    score = score.wrapping_add(offsets.len() as i64 - value.len() as i64);
    (offsets.len() == pattern.len()).then_some((offsets, score))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_frozen_kkui_fuzzy_results_including_scores_and_byte_offsets() {
        #[derive(serde::Deserialize)]
        struct Case {
            query: String,
            values: Vec<String>,
            matches: Vec<Match>,
        }
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("assets/fuzzy-cases.json")).unwrap();
        for case in cases {
            assert_eq!(
                search(&case.query, &case.values),
                case.matches,
                "query {:?}",
                case.query
            );
        }
    }

    #[test]
    fn ranked_paths_refine_each_word_and_keep_original_indexes() {
        let values = ["src/SomeClass.rs", "tests/some_class.rs", "src/other.rs"].map(str::to_owned);
        let all = search("sc", &values);
        assert_eq!(all.len(), 3);
        let refined = search("sc src Some", &values);
        assert_eq!(refined.len(), 1);
        assert_eq!(refined[0].index, 0);
        assert_eq!(refined[0].offsets, [4, 5, 6, 7]);
        assert_eq!(search("", &values).len(), 3);
        assert!(search("missing", &values).is_empty());
    }

    #[test]
    fn unicode_folding_and_byte_offsets_match_the_reference() {
        let values = ["Kelvin", "k", "ı", "I", "Σ", "ς"].map(str::to_owned);
        let matches = search("k", &values);
        assert_eq!(
            matches.iter().map(|item| item.index).collect::<Vec<_>>(),
            [1, 0]
        );
        assert_eq!(
            search("i", &values)
                .iter()
                .map(|item| item.index)
                .collect::<Vec<_>>(),
            [3, 0]
        );
        assert_eq!(search("σ", &values).len(), 2);
        assert_eq!(search("lv", &values)[0].offsets, [4, 5]);
    }
}
