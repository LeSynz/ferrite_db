use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use regex::{ Regex, RegexBuilder };

use crate::error::Error;

// A pattern is user input run against every document, so it is bounded: how long it
// is, and how big the matcher built from it gets. The regex crate matches in time
// proportional to the text, however the pattern is written, so there is no pattern
// that makes a match run for ever.
const MAX_PATTERN: usize = 4096;
const MAX_SIZE: usize = 1 << 20;
const CACHE_MAX: usize = 64;

// options, then pattern. A scan asks for the same one for every document, and building
// a matcher takes far longer than using one. Per thread, which is per connection.
type Cache = HashMap<String, HashMap<String, Arc<Regex>>>;

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(HashMap::new());
}

// Only these, as in MongoDB: i, m, s, x
pub fn check_options(options: &str) -> Result<(), Error> {
    if options.chars().all(|c| matches!(c, 'i' | 'm' | 's' | 'x')) {
        return Ok(());
    }
    Err(Error::invalid("$options can have i, m, s and x in it"))
}

// Shared, since cloning a Regex builds a new set of scratch space for it each time.
pub fn compile(pattern: &str, options: &str) -> Result<Arc<Regex>, Error> {
    let cached = CACHE.with(|cache| {
        cache
            .borrow()
            .get(options)
            .and_then(|by_pattern| by_pattern.get(pattern))
            .cloned()
    });
    if let Some(found) = cached {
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

    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.values().map(HashMap::len).sum::<usize>() >= CACHE_MAX {
            cache.clear();
        }
        cache.entry(options.to_string()).or_default().insert(pattern.to_string(), built.clone());
    });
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
        // small to write and huge to build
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
        compile("cached pattern", "i").unwrap();
        let counted = CACHE.with(|cache|
            cache
                .borrow()
                .get("i")
                .map(|m| m.len())
        );
        assert!(counted.is_some_and(|n| n >= 1));
        compile("cached pattern", "i").unwrap();
        let again = CACHE.with(|cache|
            cache
                .borrow()
                .get("i")
                .map(|m| m.len())
        );
        assert_eq!(counted, again);
    }

    #[test]
    fn the_cache_does_not_grow_without_end() {
        for i in 0..CACHE_MAX * 3 {
            compile(&format!("pattern{}", i), "").unwrap();
        }
        let size = CACHE.with(|cache| cache.borrow().values().map(HashMap::len).sum::<usize>());
        assert!(size <= CACHE_MAX, "{}", size);
    }
}
