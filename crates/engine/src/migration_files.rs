//! Host-local files left by a stock dashboard migration.
use cap_std::{ambient_authority, fs::Dir};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default)]
pub(crate) struct ProfileHomes(Vec<PathBuf>);

impl ProfileHomes {
    pub(crate) fn configured() -> Self {
        let mut homes = Self::default();
        let stock = std::env::var_os("HERMES_HOME")
            .map(PathBuf::from)
            .or_else(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".hermes")));
        for root in stock
            .into_iter()
            .chain(crate::history::Store::default_dir().ok())
            .chain(crate::native_root::application_dir().ok())
        {
            homes.include(&root);
        }
        if let Ok(old) = crate::native_root::legacy_dir() {
            homes.include(&old);
            homes.include(&crate::native_root::backup(&old));
            homes.include(&crate::native_root::pending(&old));
        }
        homes
    }

    pub(crate) fn include(&mut self, home: &Path) {
        let home = home.canonicalize().unwrap_or_else(|_| home.to_owned());
        let registry = home
            .parent()
            .filter(|parent| parent.ends_with("profiles"))
            .and_then(Path::parent)
            .unwrap_or(&home);
        if !self.0.iter().any(|known| known == registry) {
            self.0.push(registry.to_owned());
        }
    }

    pub(crate) fn contains_migration_file(&self, path: &Path) -> bool {
        self.0.iter().any(|home| {
            let Some(relative) = relative_to_home(path, home) else {
                return false;
            };
            let mut parts = relative.iter();
            let Some(mut store) = parts.next() else {
                return false;
            };
            if store == "profiles"
                || (store.eq_ignore_ascii_case("profiles")
                    && same_directory(&home.join("profiles"), &home.join(store)))
            {
                let Some(name) = parts.nth(1) else {
                    return false;
                };
                store = name;
            }
            store.eq_ignore_ascii_case("backend_migration")
                || store.eq_ignore_ascii_case("backend_migration.json")
        })
    }
}

// Exact spelling needs no filesystem access. Case variants match the
// profile's reserved paths when they identify the same directory.
fn relative_to_home<'a>(path: &'a Path, home: &Path) -> Option<&'a Path> {
    if let Ok(relative) = path.strip_prefix(home) {
        return Some(relative);
    }
    let mut remaining = path.components();
    for expected in home.components() {
        if !remaining.next()?.as_os_str().eq_ignore_ascii_case(expected.as_os_str()) {
            return None;
        }
    }
    let relative = remaining.as_path();
    let candidate = path.ancestors().nth(relative.components().count())?;
    same_directory(home, candidate).then_some(relative)
}

fn same_directory(left: &Path, right: &Path) -> bool {
    let identity = |path| match Dir::open_ambient_dir(path, ambient_authority()) {
        Ok(directory) => crate::checkpoint::identity(&directory).map_err(|_| ()),
        Err(error) => match error.kind() {
            ErrorKind::NotFound => Ok(None),
            _ => Err(()),
        },
    };
    match (identity(left), identity(right)) {
        (Ok(Some(left)), Ok(Some(right))) => left == right,
        (Ok(None), _) | (_, Ok(None)) => false,
        // If an existing directory cannot be inspected, keep the name protected.
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_homes_include_stock_and_native_roots() {
        // configured() and the direct read below must observe one HERMES_HOME:
        // hold the crate-wide serial lock so the Portal borrowed-token test
        // cannot point it at its fixture between the two reads. Sync test,
        // hence blocking_lock (see crate::test_serial).
        let _serial = crate::test_serial::MERCURY_HOME_SERIAL.blocking_lock();
        let homes = ProfileHomes::configured();
        let (native, _) = crate::native_root::resolve().unwrap();
        let old = crate::native_root::legacy_dir().unwrap();
        let stock = std::env::var_os("HERMES_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| directories::BaseDirs::new().unwrap().home_dir().join(".hermes"));

        for home in [native, stock, crate::native_root::backup(&old), crate::native_root::pending(&old), old] {
            let home = home.canonicalize().unwrap_or(home);
            assert!(homes.contains_migration_file(&home.join("backend_migration.json")));
        }
    }

    #[test]
    fn case_variants_only_match_the_same_profile_directories() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let home = root.join("mercury");
        let profiles = home.join("profiles");
        std::fs::create_dir(&home).unwrap();
        let mut homes = ProfileHomes::default();
        homes.include(&home);
        homes.include(&home);
        assert_eq!(homes.0.len(), 1);
        assert!(same_directory(&home, &home));
        assert!(homes.contains_migration_file(&home.join("profiles/work/backend_migration")));
        std::fs::create_dir(&profiles).unwrap();

        for (_original, path, suffix) in [
            (&home, root.join("Mercury"), "backend_migration"),
            (&profiles, home.join("Profiles"), "work/backend_migration"),
        ] {
            let aliases_existing = path.exists();
            assert_eq!(homes.contains_migration_file(&path.join(suffix)), aliases_existing);
            if !aliases_existing {
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(_original, &path).unwrap();
                    assert!(homes.contains_migration_file(&path.join(suffix)));
                    std::fs::remove_file(&path).unwrap();
                }
                std::fs::create_dir(&path).unwrap();
                assert!(!homes.contains_migration_file(&path.join(suffix)));
            }
        }
        assert!(homes.contains_migration_file(&home.join("backend_migration")));
        assert!(homes.contains_migration_file(&home.join("profiles/work/backend_migration")));
    }
}
