//! The few case-insensitive searches the subtitle code makes of names
//! (`_FIRST_PART`, `_NOT_DIALOGUE`, `_DESCRIBED`), without a regex engine.
//!
//! Matching is CPython `re` with `re.IGNORECASE` on a `str`
//! (`Lib/re/_compiler.py`, `Modules/_sre/sre_lib.h`): a cased literal or
//! class compares the subject character's *simple* lowercase (`İ` -> `i`,
//! the Kelvin sign -> `k`) against the pattern's lowercase plus the
//! `_EXTRA_CASES` equivalents of it. Of that table only `i`/`ı` and
//! `s`/`ſ` concern these patterns, which are Latin.
//!
//! `\b` is Unicode: a word character is a letter, a number or `_`
//! (`Py_UNICODE_ISALNUM`). Rust's `is_alphanumeric` also counts the
//! `Other_Alphabetic` marks (Indic vowel signs and the like) as letters;
//! next to one of the ASCII keywords that is the one place this differs.

/// `_sre.unicode_tolower`: the simple lowercase mapping.
pub fn simple_lower(ch: char) -> char {
    if ch == '\u{130}' {
        // The only character whose full lowercase is two characters.
        return 'i';
    }
    let mut lower = ch.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(one), None) => one,
        _ => ch,
    }
}

/// `_EXTRA_CASES` for the letters these patterns use.
fn extra(lower: char) -> &'static [char] {
    match lower {
        'i' => &['\u{131}'],
        '\u{131}' => &['i'],
        's' => &['\u{17f}'],
        '\u{17f}' => &['s'],
        _ => &[],
    }
}

/// Whether `ch` matches the pattern character `want` (given lowercase).
fn same(ch: char, want: char) -> bool {
    let lower = simple_lower(ch);
    lower == want || extra(want).contains(&lower)
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// One piece of a pattern.
#[derive(Debug, Clone, Copy)]
pub enum Tok {
    /// A literal string, compared case-insensitively.
    Text(&'static str),
    /// `[...]`: any one of these, case-insensitively.
    Set(&'static str),
    /// `[...]*` of characters that have no case.
    Run(&'static str),
    /// `x?` of a one-character piece.
    OptSet(&'static str),
    /// `.?`
    OptAny,
    /// `\b`
    Boundary,
    /// `(?<![0-9a-z])` under IGNORECASE.
    NotAfterAlnum,
    /// `(?<![0-9])`
    NotAfterDigit,
    /// `(?![0-9])`
    NotBeforeDigit,
}

fn class_has(set: &str, ch: char) -> bool {
    let mut chars = set.chars().peekable();
    while let Some(first) = chars.next() {
        if chars.peek() == Some(&'-') {
            let mut ahead = chars.clone();
            ahead.next();
            if let Some(last) = ahead.next() {
                if (first..=last).any(|want| same(ch, want)) {
                    return true;
                }
                chars = ahead;
                continue;
            }
        }
        if same(ch, first) {
            return true;
        }
    }
    false
}

fn matches_at(text: &[char], at: usize, pattern: &[Tok]) -> bool {
    let Some((tok, rest)) = pattern.split_first() else {
        return true;
    };
    match *tok {
        Tok::Text(literal) => {
            let mut position = at;
            for want in literal.chars() {
                match text.get(position) {
                    Some(&ch) if same(ch, want) => position += 1,
                    _ => return false,
                }
            }
            matches_at(text, position, rest)
        }
        Tok::Set(set) => match text.get(at) {
            Some(&ch) if class_has(set, ch) => matches_at(text, at + 1, rest),
            _ => false,
        },
        Tok::Run(set) => {
            let mut end = at;
            while text.get(end).is_some_and(|ch| set.contains(*ch)) {
                end += 1;
            }
            (at..=end)
                .rev()
                .any(|position| matches_at(text, position, rest))
        }
        Tok::OptSet(set) => {
            (text.get(at).is_some_and(|&ch| class_has(set, ch)) && matches_at(text, at + 1, rest))
                || matches_at(text, at, rest)
        }
        Tok::OptAny => {
            (text.get(at).is_some_and(|&ch| ch != '\n') && matches_at(text, at + 1, rest))
                || matches_at(text, at, rest)
        }
        Tok::Boundary => {
            let before = at > 0 && is_word(text[at - 1]);
            let after = text.get(at).is_some_and(|&ch| is_word(ch));
            before != after && matches_at(text, at, rest)
        }
        Tok::NotAfterAlnum => {
            !(at > 0 && class_has("0-9a-z", text[at - 1])) && matches_at(text, at, rest)
        }
        Tok::NotAfterDigit => {
            !(at > 0 && text[at - 1].is_ascii_digit()) && matches_at(text, at, rest)
        }
        Tok::NotBeforeDigit => {
            !text.get(at).is_some_and(char::is_ascii_digit) && matches_at(text, at, rest)
        }
    }
}

/// `re.search(a|b|..., text, re.IGNORECASE) is not None`.
pub fn search(alternatives: &[&[Tok]], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    (0..=chars.len()).any(|at| {
        alternatives
            .iter()
            .any(|pattern| matches_at(&chars, at, pattern))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_follows_sre() {
        assert!(same('I', 'i'));
        assert!(same('\u{130}', 'i'), "İ lowers to i");
        assert!(same('\u{131}', 'i'), "ı is an extra case of i");
        assert!(same('\u{17f}', 's'), "ſ is an extra case of s");
        assert!(same('\u{212a}', 'k'), "the Kelvin sign lowers to k");
        assert!(!same('\u{131}', 'l'));
        assert!(same('I', '\u{131}'), "a pattern ı matches I");
    }

    #[test]
    fn a_range_class_folds_too() {
        assert!(class_has("0-9a-z", 'Q'));
        assert!(class_has("0-9a-z", '\u{131}'));
        assert!(class_has("0-9a-z", '7'));
        assert!(!class_has("0-9a-z", '_'));
    }
}
