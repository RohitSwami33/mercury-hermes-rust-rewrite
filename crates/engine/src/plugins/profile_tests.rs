use super::*;
use crate::profile_home::{ProfileWrite, ensure_identity, write_identity};

/// Stand in for the storage layer, which depends on the engine. A second
/// acquisition fails immediately if the registry is held during a fetch.
#[derive(Clone)]
pub(super) struct NamedProfile {
    root: PathBuf,
    id: String,
    lock: PathBuf,
}

impl NamedProfile {
    pub(super) fn open(registry: &Path) -> Self {
        let root = registry.join("profiles/work");
        fs::create_dir_all(&root).unwrap();
        let id = ensure_identity(&root).unwrap();
        Self {
            root,
            id,
            lock: registry.join("profiles.lock"),
        }
    }

    pub(super) fn replace(&self) {
        let _guard = self
            .lock_for_write()
            .expect("registry must be free during a download");
        write_identity(&self.root).unwrap();
    }
}

impl ProfileTarget for NamedProfile {
    fn lock_for_write(&self) -> Result<ProfileWrite<'_>> {
        let lock = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.lock)?;
        fs2::FileExt::try_lock_exclusive(&lock)?;
        ProfileWrite::locked(&self.root, Some(&self.id), lock)
    }
}

#[test]
fn a_review_cannot_be_published_even_by_the_new_owner_of_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    let profile = NamedProfile::open(dir.path());
    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("plugin.json"), r#"{"name":"kit"}"#).unwrap();
    let pin = CatalogEntry {
        name: "kit".into(),
        repo: "https://example.test/fixtures/plugins".into(),
        sha: "a".repeat(40),
        ..Default::default()
    };
    let reviewed = review_catalog_checkout(
        profile.root.canonicalize().unwrap(),
        Some(profile.id.clone()),
        pin,
        &source,
    )
    .unwrap();
    profile.replace();
    let next = NamedProfile::open(dir.path());
    assert_ne!(profile.id, next.id);
    let error = install(&profile, &reviewed.entry).unwrap_err();
    assert!(format!("{error:#}").contains("created again"));
    assert!(reviewed.install(&profile).is_err());
    assert!(
        reviewed
            .install(&next)
            .unwrap_err()
            .to_string()
            .contains("different profile")
    );
    assert!(!next.root.join("plugins").exists());
    assert!(!next.root.join("plugin-data").exists());
}

#[tokio::test]
async fn a_queued_sign_in_refuses_a_replacement_before_opening_the_browser() {
    let dir = tempfile::tempdir().unwrap();
    let profile = NamedProfile::open(dir.path());
    profile.replace();
    let error = sign_in(&profile, "kit", |_| panic!("stale sign-in opened a browser"))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("created again"));
    assert!(!profile.root.join("plugins").exists());
    assert!(!profile.root.join("plugin-data").exists());
}
