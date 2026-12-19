//! Presentation of skill descriptions. Never alter the source document or
//! compute a revision from the shortened index row.
use std::{borrow::Cow, sync::LazyLock};

pub(crate) fn one_line(text: &str) -> Cow<'_, str> {
    static BREAKS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[\n\r\x0b\x0c\x1c-\x1e\x{85}\x{2028}\x{2029}]+")
            .expect("fixed line separator pattern")
    });
    BREAKS.replace_all(text, " ")
}

#[derive(serde::Deserialize)]
struct Header {
    description: String,
}

/// Read only the frontmatter. A block scalar may span blank lines. Leave
/// malformed or legacy headers to the source's existing fallback parser.
pub(crate) fn from_header(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut header = String::new();
    for line in lines {
        if line.trim_end() == "---" {
            let parsed: Header = serde_yaml::from_str(&header).ok()?;
            let description = parsed.description.trim();
            return (!description.is_empty()).then(|| one_line(description).into_owned());
        }
        if header.len() + line.len() >= 8192 {
            return None;
        }
        header.push_str(line);
        header.push('\n');
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_run_of_row_separators_becomes_one_space_but_other_spacing_survives() {
        let text = "a\n\r\u{b}\u{c}\u{1c}\u{1d}\u{1e}\u{85}\u{2028}\u{2029}b\t\u{a0}  c";
        assert_eq!(one_line(text), "a b\t\u{a0}  c");
        assert_eq!(one_line("a\r\nb\n\nc\u{2028}d"), "a b c d");
        assert_eq!(one_line(""), "");
    }

    #[test]
    fn only_a_complete_bounded_header_can_supply_an_index_description() {
        let doc = "---\r\nname: notes\r\ndescription: |-\r\n  一\r\n\r\n  二\r\n---\r\nbody";
        assert_eq!(from_header(doc).as_deref(), Some("一 二"));
        assert_eq!(
            from_header("---\ndescription: >\n  one\n  two\n---").as_deref(),
            Some("one two")
        );
        for input in [
            "",
            "description: body",
            "---\ndescription: unfinished",
            "---\ndescription: ' '\n---",
            "---\nname: notes\n---\ndescription: body",
            "---\ndescription: [\n---",
        ] {
            assert!(from_header(input).is_none(), "{input}");
        }
        let exact = "x".repeat(8192 - "description: \n".len());
        assert_eq!(
            from_header(&format!("---\ndescription: {exact}\n---")).as_deref(),
            Some(exact.as_str())
        );
        assert!(from_header(&format!("---\ndescription: {exact}x\n---")).is_none());
    }
}
