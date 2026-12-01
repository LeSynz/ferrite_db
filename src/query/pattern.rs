use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use regex::{ Regex, RegexBuilder };

use crate::error::Error;

// a pattern is user input run on every document, so its length and compiled size are bounded
const MAX_PATTERN: usize = 4096;
const MAX_SIZE: usize = 256 << 10;
const MAX_DFA: usize = 1 << 20;
const CACHE_MAX: usize = 64;

// per thread, and when it is full the pattern asked for longest ago goes
#[derive(Default)]
struct Cache {
    // options, then pattern, with the tick it was last asked for
    entries: HashMap<String, HashMap<String, (Arc<Regex>, u64)>>,
    tick: u64,
}

impl Cache {
    fn get(&mut self, pattern: &str, options: &str) -> Option<Arc<Regex>> {
        self.tick += 1;
        let entry = self.entries.get_mut(options)?.get_mut(pattern)?;
        entry.1 = self.tick;
        Some(entry.0.clone())
    }

    fn len(&self) -> usize {
        self.entries.values().map(HashMap::len).sum()
    }

    fn insert(&mut self, pattern: &str, options: &str, regex: Arc<Regex>) {
        if self.len() >= CACHE_MAX {
            let oldest = self.entries
                .iter()
                .flat_map(|(options, by_pattern)| {
                    by_pattern.iter().map(move |(pattern, entry)| (entry.1, options, pattern))
                })
                .min_by_key(|(tick, ..)| *tick)
                .map(|(_, options, pattern)| (options.clone(), pattern.clone()));
            if let Some((options, pattern)) = oldest {
                if let Some(by_pattern) = self.entries.get_mut(&options) {
                    by_pattern.remove(&pattern);
                }
            }
        }
        self.tick += 1;
        self.entries
            .entry(options.to_string())
            .or_default()
            .insert(pattern.to_string(), (regex, self.tick));
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

pub fn check_options(options: &str) -> Result<(), Error> {
    if options.chars().all(|c| matches!(c, 'i' | 'm' | 's' | 'x')) {
        return Ok(());
    }
    Err(Error::invalid("$options can have i, m, s and x in it"))
}

// Shared, since cloning a Regex builds a new set of scratch space for it each time.
pub fn compile(pattern: &str, options: &str) -> Result<Arc<Regex>, Error> {
    if let Some(found) = CACHE.with(|cache| cache.borrow_mut().get(pattern, options)) {
        return Ok(found);
    }

    check_options(options)?;
    if pattern.len() > MAX_PATTERN {
        return Err(Error::limit(format!("a $regex can be at most {} bytes long", MAX_PATTERN)));
    }
    let has = |flag: char| options.contains(flag);
    let built = RegexBuilder::new(pattern)
        .case_insensitive(has('i'))
        .multi_line(has('m'))
        .dot_matches_new_line(has('s'))
        .ignore_whitespace(has('x'))
        .size_limit(MAX_SIZE)
        .dfa_size_limit(MAX_DFA)
        .build()
        .map_err(|e| {
            // the last line says what is wrong, the rest draws the pattern
            let message = e.to_string();
            let why = message.lines().last().unwrap_or("");
            Error::invalid(
                format!("not a regular expression: {}", why.trim_start_matches("error: "))
            )
        })?;
    let built = Arc::new(built);

    CACHE.with(|cache| cache.borrow_mut().insert(pattern, options, built.clone()));
    Ok(built)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_matches_anywhere_unless_it_is_anchored() {
        let re = compile("ab+c", "").unwrap();
        assert!(re.is_match("xxabbbcxx"));
        assert!(!re.is_match("ac"));
        assert!(compile("^ab", "").unwrap().is_match("abc"));
        assert!(!compile("^ab", "").unwrap().is_match("cab"));
        assert!(compile("ab$", "").unwrap().is_match("cab"));
    }

    #[test]
    fn the_options_are_i_m_s_and_x() {
        assert!(compile("abc", "i").unwrap().is_match("xABCx"));
        assert!(!compile("abc", "").unwrap().is_match("xABCx"));
        assert!(compile("^b", "m").unwrap().is_match("a\nb"));
        assert!(!compile("^b", "").unwrap().is_match("a\nb"));
        assert!(compile("a.b", "s").unwrap().is_match("a\nb"));
        assert!(!compile("a.b", "").unwrap().is_match("a\nb"));
        assert!(compile("a b # a comment", "x").unwrap().is_match("ab"));
        assert!(compile("^AB$", "ix").unwrap().is_match("ab"));
        for bad in ["g", "u", "I", "i m", "ii!"] {
            assert!(compile("a", bad).is_err(), "{}", bad);
        }
    }

    #[test]
    fn a_bad_pattern_is_an_error_that_says_what_is_wrong() {
        for bad in ["(", "[a-", "a{2,1}", "*a", "(?P<n>a)(?P<n>b)", "\\"] {
            let error = compile(bad, "").unwrap_err();
            assert!(matches!(error, Error::Invalid(_)), "{}", bad);
            assert!(error.message().starts_with("not a regular expression: "), "{}", error);
            assert!(!error.message().contains('\n'), "{}", error);
        }
    }

    #[test]
    fn a_pattern_has_a_size_and_a_length_limit() {
        assert!(compile(&"a".repeat(MAX_PATTERN), "").is_ok());
        assert!(matches!(compile(&"a".repeat(MAX_PATTERN + 1), ""), Err(Error::Limit(_))));
        assert!(compile("(\\w{100}){100}", "").is_err());
        assert!(compile("\\p{L}{1000}", "").is_err());
    }

    #[test]
    fn a_pattern_that_would_make_a_backtracking_matcher_run_for_ever_does_not() {
        let re = compile("^(a+)+$", "").unwrap();
        let text = format!("{}!", "a".repeat(5000));
        let start = std::time::Instant::now();
        assert!(!re.is_match(&text));
        assert!(start.elapsed().as_millis() < 500, "{:?}", start.elapsed());
    }

    #[test]
    fn the_same_pattern_is_built_once() {
        let first = compile("cached pattern", "i").unwrap();
        let again = compile("cached pattern", "i").unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert!(!Arc::ptr_eq(&first, &compile("cached pattern", "").unwrap()));
    }

    #[test]
    fn the_cache_does_not_grow_without_end() {
        for i in 0..CACHE_MAX * 3 {
            compile(&format!("pattern{}", i), "").unwrap();
        }
        let size = CACHE.with(|cache| cache.borrow().len());
        assert!(size <= CACHE_MAX, "{}", size);
    }

    #[test]
    fn a_full_cache_drops_the_one_asked_for_longest_ago() {
        let first = compile("keep me", "").unwrap();
        for i in 0..CACHE_MAX - 1 {
            compile(&format!("filler{}", i), "").unwrap();
            compile("keep me", "").unwrap();
        }
        compile("one more", "").unwrap();
        assert_eq!(
            CACHE.with(|cache| cache.borrow().len()),
            CACHE_MAX
        );
        assert!(Arc::ptr_eq(&first, &compile("keep me", "").unwrap()));
    }

    #[test]
    fn the_size_limit_still_takes_ordinary_patterns() {
        for pattern in [
            r"^\w+@\w+\.\w+$",
            r"\d{3}-\d{4}",
            r"(\w+\s){5}",
            r"^[A-Z][a-z]{1,20}(\s[A-Z][a-z]{1,20})*$",
        ] {
            assert!(compile(pattern, "i").is_ok(), "{}", pattern);
        }
    }
}
