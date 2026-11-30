const MIN_TOKEN_LEN: usize = 16;

// the login line can't be longer than this, so neither can a token
pub const MAX_TOKEN_LEN: usize = 1024;

pub fn check_strength(token: &str) -> Result<(), String> {
    if token.trim().len() < MIN_TOKEN_LEN {
        return Err(
            format!("FERRITE_TOKEN must be at least {} characters, not counting spaces around it", MIN_TOKEN_LEN)
        );
    }
    if token.len() > MAX_TOKEN_LEN {
        return Err(format!("FERRITE_TOKEN can be at most {} characters", MAX_TOKEN_LEN));
    }
    Ok(())
}

// Does the same work for a guess that matches the first characters as for one that
// matches none, and for a short guess as for a long one, so that the time doesn't give
// the token away, or how long it is. Both are padded to the longest a token can be.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..MAX_TOKEN_LEN.max(a.len()).max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_compares_every_byte() {
        assert!(same(b"abcdef", b"abcdef"));
        assert!(same(b"", b""));
        assert!(!same(b"abcdef", b"abcdeg"));
        assert!(!same(b"abcdef", b"xbcdef"));
        assert!(!same(b"abcdef", b"abcde"));
        assert!(!same(b"abcde", b"abcdef"));
        assert!(!same(b"abcdef", b""));
        assert!(!same(b"", b"a"));
        // the extra bytes are zeros when padded, so a zero must not match a missing byte
        assert!(!same(b"abc\0", b"abc"));
        assert!(!same(b"abc", b"abc\0"));
    }

    #[test]
    fn short_tokens_are_refused() {
        assert!(check_strength("").is_err());
        assert!(check_strength("hunter2").is_err());
        assert!(check_strength(&"x".repeat(15)).is_err());
        assert!(check_strength(&"x".repeat(16)).is_ok());
    }

    #[test]
    fn a_token_has_to_be_long_without_the_spaces_around_it_and_not_too_long() {
        assert!(check_strength(&" ".repeat(16)).is_err());
        assert!(check_strength(&format!("{}{}", " ".repeat(10), "x".repeat(10))).is_err());
        assert!(check_strength(&format!(" {} ", "x".repeat(16))).is_ok());
        assert!(check_strength(&"x".repeat(MAX_TOKEN_LEN)).is_ok());
        assert!(check_strength(&"x".repeat(MAX_TOKEN_LEN + 1)).is_err());
    }

    #[test]
    fn comparing_does_not_care_how_long_either_side_is() {
        let long = "x".repeat(MAX_TOKEN_LEN);
        assert!(same(long.as_bytes(), long.as_bytes()));
        assert!(!same(long.as_bytes(), &long.as_bytes()[1..]));
        assert!(!same(b"x", long.as_bytes()));
        // longer than any token, as a line with room can't be, still compares right
        let huge = "x".repeat(MAX_TOKEN_LEN * 3);
        assert!(same(huge.as_bytes(), huge.as_bytes()));
        assert!(!same(huge.as_bytes(), long.as_bytes()));
        assert!(!same(long.as_bytes(), huge.as_bytes()));
    }
}
