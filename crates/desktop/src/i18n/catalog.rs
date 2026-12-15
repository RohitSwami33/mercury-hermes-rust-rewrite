//! English source, Simplified Chinese, Traditional Chinese. Keep rows sorted by
//! the exact English key. English-only sessions never load the catalog.
use super::Language;
use std::sync::LazyLock;

static MESSAGES: LazyLock<Vec<[String; 3]>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/zh.json")).expect("tested Chinese catalog")
});

pub(super) fn translate(language: Language, key: &str) -> &str {
    if language == Language::English {
        return key;
    }
    let Ok(index) = MESSAGES.binary_search_by(|entry| entry[0].as_str().cmp(key)) else {
        return key;
    };
    let [_, simplified, traditional] = &MESSAGES[index];
    language.select(key, simplified, traditional)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_scripts_cover_each_key_in_strict_order() {
        let mut previous = "";
        for [key, simplified, traditional] in MESSAGES.iter() {
            assert!(
                key.as_str() > previous,
                "{key:?} should come after {previous:?}"
            );
            assert!(
                !simplified.trim().is_empty() && !traditional.trim().is_empty(),
                "{key}"
            );
            assert_eq!(translate(Language::English, key), key);
            assert_eq!(translate(Language::Simplified, key), simplified);
            assert_eq!(translate(Language::Traditional, key), traditional);
            previous = key;
        }
        assert_eq!(translate(Language::Traditional, "unlisted"), "unlisted");
    }
}
