//! What a stock upstream desktop part (`desktop/plugin.js`) adds to the app, read as text and never
//! run. Mercury shows such a part as a page; the other places stock Desktop lets a plugin draw
//! into (the composer, status bar, title bar, palette and the like) it cannot show.
use regex::Regex;
use std::{collections::BTreeSet, fs, io::Read, path::Path, sync::LazyLock};

const MAX_SOURCE: u64 = 4 * 1024 * 1024;
/// Areas Mercury shows as a page of their own.
const PAGE_AREAS: [&str; 3] = ["routes", "sidebar.nav", "panes"];
/// Areas Mercury shows beside a page, but that are no use on their own.
const SECONDARY_AREAS: [&str; 1] = ["settings.plugins"];

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DesktopParts {
    /// The areas it registers that Mercury can show.
    pub(crate) shown: BTreeSet<String>,
    /// The areas it registers that Mercury cannot show.
    pub(crate) unsupported: BTreeSet<String>,
}

impl DesktopParts {
    /// Whether Mercury can show it as a page.
    pub(crate) fn has_page(&self) -> bool {
        self.shown
            .iter()
            .any(|area| PAGE_AREAS.contains(&area.as_str()))
    }
}

/// The desktop part of the package at `root`, if it has one.
pub(crate) fn parts(root: &Path) -> Option<DesktopParts> {
    let mut source = String::new();
    fs::File::open(root.join("desktop/plugin.js"))
        .ok()?
        .take(MAX_SOURCE)
        .read_to_string(&mut source)
        .ok()?;
    Some(scan(&source))
}

fn scan(source: &str) -> DesktopParts {
    static AREA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\barea\s*:\s*['"`]([A-Za-z][\w.-]*)['"`]"#).unwrap());
    static GROUPED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(COMPOSER|STATUSBAR|TITLEBAR)_AREAS\s*\.\s*([A-Za-z]\w*)").unwrap()
    });
    static NAMED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(ROUTES|SIDEBAR_NAV|PANES|PALETTE|KEYBINDS|THEMES|SETTINGS_PLUGINS)_AREA\b")
            .unwrap()
    });
    static SETTINGS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bregisterSettingsPage\b").unwrap());
    let mut areas: BTreeSet<String> = AREA
        .captures_iter(source)
        .map(|found| found[1].to_owned())
        .collect();
    areas.extend(GROUPED.captures_iter(source).map(|found| {
        let group = match &found[1] {
            "COMPOSER" => "composer",
            "STATUSBAR" => "statusBar",
            _ => "titleBar",
        };
        format!("{group}.{}", &found[2])
    }));
    areas.extend(
        NAMED
            .captures_iter(source)
            .map(|found| found[1].to_ascii_lowercase().replace('_', ".")),
    );
    if SETTINGS.is_match(source) {
        areas.insert("settings.plugins".into());
    }
    let (shown, unsupported) = areas.into_iter().partition(|area| {
        PAGE_AREAS.contains(&area.as_str()) || SECONDARY_AREAS.contains(&area.as_str())
    });
    DesktopParts { shown, unsupported }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas_are_read_from_literals_constants_and_settings_pages() {
        let composer = scan(
            "ctx.register({ id: 'row', area: 'composer.top', render })\nctx.registerSettingsPage?.({ id: 'settings' })",
        );
        assert_eq!(
            composer.unsupported,
            BTreeSet::from(["composer.top".to_owned()])
        );
        assert_eq!(
            composer.shown,
            BTreeSet::from(["settings.plugins".to_owned()])
        );
        assert!(
            !composer.has_page(),
            "a settings page alone is not a page of its own"
        );

        let page = scan(
            "ctx.register({ area: ROUTES_AREA, render })\nctx.register({ area: SIDEBAR_NAV_AREA })\nctx.register({ area: STATUSBAR_AREAS.left })",
        );
        assert!(page.has_page());
        assert_eq!(
            page.shown,
            BTreeSet::from(["routes".to_owned(), "sidebar.nav".to_owned()])
        );
        assert_eq!(
            page.unsupported,
            BTreeSet::from(["statusBar.left".to_owned()])
        );

        let grouped = scan(
            "ctx.register({ area: COMPOSER_AREAS.bottom })\nctx.register({ area: TITLEBAR_AREAS.right, render })",
        );
        assert_eq!(
            grouped.unsupported,
            BTreeSet::from(["composer.bottom".to_owned(), "titleBar.right".to_owned()])
        );
        assert_eq!(scan("export default {}"), DesktopParts::default());
    }

    #[test]
    fn a_large_desktop_part_is_read_up_to_four_mebibytes() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("desktop")).unwrap();
        let padding = "// padding\n".repeat(1024 * 1024 / 11);
        fs::write(
            dir.path().join("desktop/plugin.js"),
            format!("{padding}ctx.register({{ area: ROUTES_AREA }})"),
        )
        .unwrap();
        assert!(
            parts(dir.path()).unwrap().has_page(),
            "an area a mebibyte in is still read"
        );
        let past = "// padding\n".repeat(4 * 1024 * 1024 / 11 + 1);
        fs::write(
            dir.path().join("desktop/plugin.js"),
            format!("{past}ctx.register({{ area: ROUTES_AREA }})"),
        )
        .unwrap();
        assert!(
            !parts(dir.path()).unwrap().has_page(),
            "nothing past the cap is read"
        );
        assert_eq!(parts(&dir.path().join("missing")), None);
    }
}
