//! Workspace path comparison shared by project lookup and folder grouping.
//!
//! Two spellings of the same folder can reach the catalog: the same path may be
//! NFC (typed paths, backend cwd) or NFD (macOS file pickers and filesystem
//! round-trips), and a Windows path may differ only in case or separator. The
//! comparison follows the sidebar's rules: split into segments, normalize each
//! to NFC, and fold case only for a Windows spelling. It is comparison-only;
//! stored paths keep the spelling they were given.
use std::path::Path;

/// True when `target` is `folder` itself or nested under it, segment-wise.
pub fn path_within(folder: &Path, target: &Path) -> bool {
    let folder = comparison_segments(folder);
    let target = comparison_segments(target);
    !folder.is_empty()
        && folder.len() <= target.len()
        && folder.iter().zip(&target).all(|(left, right)| left == right)
}

/// Segment count of the comparison form, used to rank the deepest folder.
pub fn path_depth(path: &Path) -> usize {
    comparison_segments(path).len()
}

fn comparison_segments(path: &Path) -> Vec<String> {
    let raw = path.to_string_lossy();
    let windows = is_windows_path(&raw);
    raw.split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let normalized = mercury_engine::text::nfc(segment);
            if windows { normalized.to_lowercase() } else { normalized }
        })
        .collect()
}

/// Windows spellings: drive-letter (`C:\…`), UNC (`\\srv`, `//srv`), or any
/// backslash-rooted path. A single leading `/` stays POSIX.
fn is_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\'))
        || path.starts_with('\\')
        || path.starts_with("//")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_comparison_normalizes_accents_and_windows_case() {
        let nfc = Path::new("/Users/ana/Caf\u{e9}");
        let nfd = Path::new("/Users/ana/Cafe\u{301}/notes");
        assert!(path_within(nfc, nfd));
        assert!(!path_within(nfd, nfc));
        assert_eq!(path_depth(nfd), 4);

        assert!(path_within(Path::new(r"C:\Work\Site"), Path::new("c:/work/site/src")));
        assert!(!path_within(Path::new(r"C:\Work\Site"), Path::new(r"C:\Work\SiteTwo")));
        assert!(!path_within(Path::new("/Users/Ana/Site"), Path::new("/users/ana/site/src")));
        assert!(!path_within(Path::new(""), Path::new("/anything")));
    }
}
