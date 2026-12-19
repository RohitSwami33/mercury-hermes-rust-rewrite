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
    let folder = comparison(folder);
    let target = comparison(target);
    folder.root == target.root
        && (folder.root != Root::Relative || !folder.segments.is_empty())
        && folder.segments.len() <= target.segments.len()
        && folder.segments.iter().zip(&target.segments).all(|(left, right)| left == right)
}

/// Segment count of the comparison form, used to rank the deepest folder.
pub fn path_depth(path: &Path) -> usize {
    comparison(path).segments.len()
}

#[derive(PartialEq, Eq)]
enum Root { Relative, Posix, Drive, Unc, Windows }

struct Comparison {
    root: Root,
    segments: Vec<String>,
}

fn comparison(path: &Path) -> Comparison {
    let raw = path.to_string_lossy();
    let windows = is_windows_path(&raw);
    let root = if raw.starts_with("//") || raw.starts_with("\\\\") {
        Root::Unc
    } else if windows && raw.as_bytes().get(1) == Some(&b':') {
        Root::Drive
    } else if raw.starts_with('\\') {
        Root::Windows
    } else if raw.starts_with('/') {
        Root::Posix
    } else {
        Root::Relative
    };
    let segments = raw.split(|ch| ch == '/' || (windows && ch == '\\'))
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let normalized = mercury_engine::text::nfc(segment);
            if windows { normalized.to_lowercase() } else { normalized }
        })
        .collect();
    Comparison { root, segments }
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
    fn roots_and_platform_separators_remain_distinct() {
        assert!(path_within(Path::new("work"), Path::new("work/notes")));
        assert!(!path_within(Path::new("c:"), Path::new("c:/work")));
        assert!(path_within(Path::new("/"), Path::new("/repo/child")));
        assert!(path_within(Path::new("/"), Path::new("/")));
        assert!(!path_within(Path::new(""), Path::new("/")));
        assert!(!path_within(Path::new("/work/team"), Path::new(r"/work/team\other")));
        assert!(!path_within(Path::new("//server/share"), Path::new("/server/share/x")));
        assert!(path_within(Path::new(r"\\server\share"), Path::new("//SERVER/share/x")));
        assert!(!path_within(Path::new("work/team"), Path::new("/work/team/x")));
        assert!(!path_within(Path::new(r"\work"), Path::new("/work/x")));
    }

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
