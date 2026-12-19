//! Shared Unicode normalization for text and path comparisons.
use unicode_normalization::UnicodeNormalization;

/// Returns `text` normalized to Unicode NFC, composing decomposed accents.
pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nfc_composes_decomposed_accents() {
        assert_eq!(nfc("Cafe\u{301}"), "Caf\u{e9}");
        assert_eq!(nfc("plain"), "plain");
    }
}
