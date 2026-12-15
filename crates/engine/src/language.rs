//! Language of human-facing text. Never use a UI locale to choose a provider or region.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    #[serde(rename = "en")]
    English,
    #[serde(rename = "zh-Hans", alias = "zh-CN")]
    Simplified,
    #[serde(rename = "zh-Hant", alias = "zh-TW")]
    Traditional,
}

impl Language {
    pub fn detect() -> Self {
        let locale = std::env::var("MERCURY_LANGUAGE")
            .ok()
            .filter(|tag| !tag.trim().is_empty())
            .or_else(sys_locale::get_locale);
        Self::from_locale(locale.as_deref().unwrap_or_default())
    }

    fn from_locale(locale: &str) -> Self {
        let tag = locale
            .trim()
            .split(['.', '@'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut parts = tag.split(['-', '_']);
        if parts.next() != Some("zh") {
            return Self::English;
        }
        // An explicit script takes precedence over regional defaults. Don't
        // interpret private use or extension subtags as a region.
        let mut language = Self::Simplified;
        for part in parts {
            match part {
                "hans" => return Self::Simplified,
                "hant" => return Self::Traditional,
                "tw" | "hk" | "mo" => language = Self::Traditional,
                _ if part.len() <= 1 => break,
                _ => {}
            }
        }
        language
    }

    pub fn select<T>(self, english: T, simplified: T, traditional: T) -> T {
        match self {
            Self::English => english,
            Self::Simplified => simplified,
            Self::Traditional => traditional,
        }
    }

    /// Leave the original automatic speech recognition policy intact in English.
    pub fn speech_locale(self) -> &'static str {
        self.select("", "zh-CN", "zh-TW")
    }
}

#[cfg(test)]
mod tests {
    use super::Language::*;

    #[test]
    fn language_override_wins_and_blank_uses_system_locale() {
        if let Ok(expected) = std::env::var("MERCURY_TEST_SPEECH_LOCALE") {
            assert_eq!(super::Language::detect().speech_locale(), expected);
            return;
        }
        let system = super::Language::from_locale(&sys_locale::get_locale().unwrap_or_default());
        for (tag, expected) in [
            ("zh-TW", "zh-TW"),
            ("zh-CN", "zh-CN"),
            ("  ", system.speech_locale()),
        ] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("MERCURY_LANGUAGE", tag)
                .env("MERCURY_TEST_SPEECH_LOCALE", expected)
                .status()
                .unwrap();
            assert!(status.success(), "{tag}");
        }
    }

    #[test]
    fn script_takes_precedence_over_region_and_unknown_languages_fall_back() {
        for (language, speech, tags) in [
            (
                English,
                "",
                &["", "en", "fr-FR", "zho", "en-HK", "C.UTF-8"][..],
            ),
            (
                Simplified,
                "zh-CN",
                &[
                    "zh",
                    "zh_CN.UTF-8",
                    "zh-SG",
                    "zh-Hans-HK",
                    "zh-HK-Hans",
                    "zh-CN-x-tw",
                    "zh--tw",
                ][..],
            ),
            (
                Traditional,
                "zh-TW",
                &[
                    "zh-Hant",
                    "zh-Hant-CN",
                    "zh-CN-Hant",
                    "ZH_tw",
                    " zh_HK.UTF-8 ",
                    "zh-MO",
                ][..],
            ),
        ] {
            assert_eq!(language.speech_locale(), speech);
            for tag in tags {
                assert_eq!(super::Language::from_locale(tag), language, "{tag}");
            }
        }
    }
}
