const MIN_TOKEN_LEN: usize = 16;

pub fn check_strength(token: &str) -> Result<(), String> {
    if token.len() < MIN_TOKEN_LEN {
        return Err(format!("FERRITE_TOKEN must be at least {} characters", MIN_TOKEN_LEN));
    }
    Ok(())
}

// Takes as long for a wrong guess that matches the first characters as for one
// that matches none, so the time doesn't give the token away a character at a time.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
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
}
