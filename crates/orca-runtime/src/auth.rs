//! Constant-time auth token comparison.

use subtle::ConstantTimeEq;

/// Compare the configured token with the one in the request without an early
/// exit on the first differing byte.
///
/// `subtle` still returns immediately when the lengths differ; the token length
/// is not secret, and the CLI always sends a full-length token.
pub fn token_matches(expected: &str, provided: &str) -> bool {
    expected.as_bytes().ct_eq(provided.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_exact_token() {
        assert!(token_matches("tok-abc", "tok-abc"));
        assert!(!token_matches("tok-abc", "tok-abd"));
        assert!(!token_matches("tok-abc", "tok-abc "));
        assert!(!token_matches("tok-abc", "tok"));
        assert!(!token_matches("tok-abc", ""));
    }
}
