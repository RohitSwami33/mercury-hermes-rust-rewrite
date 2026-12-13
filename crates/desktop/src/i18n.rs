//! Desktop language follows the active appearance preferences. Only application
//! copy passes through the catalog, never chat content, paths, or protocol IDs.
pub(crate) use mercury_engine::language::Language;
#[cfg(not(test))]
use std::sync::LazyLock;

mod catalog;

#[cfg(not(test))]
static SYSTEM: LazyLock<Language> = LazyLock::new(Language::detect);

// The desktop has one active appearance, shared by views and worker tasks.
// Keep parallel headless UI tests independent of each other and the host locale.
#[cfg(not(test))]
static ACTIVE: std::sync::RwLock<Language> = std::sync::RwLock::new(Language::English);
#[cfg(test)]
thread_local! {
    static ACTIVE: std::cell::Cell<Language> = const { std::cell::Cell::new(Language::English) };
}

pub(crate) fn activate(preference: Option<Language>) {
    #[cfg(not(test))]
    {
        *ACTIVE.write().unwrap() = preference.unwrap_or(*SYSTEM);
    }
    #[cfg(test)]
    ACTIVE.set(preference.unwrap_or(Language::English));
}

pub(crate) fn language() -> Language {
    #[cfg(not(test))]
    {
        *ACTIVE.read().unwrap()
    }
    #[cfg(test)]
    ACTIVE.get()
}

pub(crate) fn tr(key: &str) -> &str {
    catalog::translate(language(), key)
}

pub(crate) fn plural(count: usize) -> &'static str {
    if language() == Language::English && count != 1 {
        "s"
    } else {
        ""
    }
}

// Keep Rust's placeholder checking and evaluate only the active variant.
macro_rules! tr_format {
    ($en:literal, $cn:literal, $tw:literal $(, $($args:tt)*)?) => {{
        use $crate::i18n::Language;
        match $crate::i18n::language() {
            Language::English => format!($en $(, $($args)*)?),
            Language::Simplified => format!($cn $(, $($args)*)?),
            Language::Traditional => format!($tw $(, $($args)*)?),
        }
    }};
}
pub(crate) use tr_format;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::{Action, InterfaceLanguage, State};

    #[test]
    fn plural_suffix_is_english_only() {
        for (lang, expected) in [
            (Language::English, ["s", "", "s"]),
            (Language::Simplified, ["", "", ""]),
            (Language::Traditional, ["", "", ""]),
        ] {
            activate(Some(lang));
            assert_eq!([0, 1, 2].map(plural), expected);
        }
    }

    #[test]
    fn language_persists_across_restarts_and_failed_saves_restore_the_last_choice() {
        let root = tempfile::tempdir().unwrap();
        let prefs = root.path().join("appearance-preferences.json");
        std::fs::write(&prefs, r#"{"mode":"dark","ui_scale":100}"#).unwrap();
        let mut state = State::load(root.path());
        assert_eq!(state.preferences.language.0, None);
        for (lang, tag, settings, count) in [
            (Language::Simplified, "zh-Hans", "设置", "另有 2 条"),
            (Language::Traditional, "zh-Hant", "設定", "另有 2 則"),
            (Language::English, "en", "Settings", "2 more"),
        ] {
            let action = Action::Language(InterfaceLanguage(Some(lang)));
            let _ = state.update(action, root.path()).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&prefs).unwrap()).unwrap();
            assert_eq!(saved["mode"], "dark");
            assert_eq!(saved["language"], tag);
            state = State::load(root.path());
            assert_eq!(state.preferences.language.0, Some(lang));
            assert_eq!(tr("Settings"), settings);
            assert_eq!(tr_format!("{} more", "另有 {} 条", "另有 {} 則", 2), count);
            assert!(
                state
                    .update(
                        Action::Language(InterfaceLanguage(None)),
                        &root.path().join("missing")
                    )
                    .is_err()
            );
            assert_eq!(language(), lang);
            assert_eq!(state.preferences.language.0, Some(lang));
        }
        let _ = state
            .update(Action::Language(InterfaceLanguage(None)), root.path())
            .unwrap();
        assert_eq!(State::load(root.path()).preferences.language.0, None);
    }
}
