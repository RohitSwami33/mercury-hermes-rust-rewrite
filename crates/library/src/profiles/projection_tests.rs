use super::*;

/// The projection this app writes, naming one folder, as the memory host reads it.
pub(super) fn owned_projection(home: &Path, owner: impl AsRef<Path>) {
    let db = rusqlite::Connection::open(home.join("state.db")).unwrap();
    db.execute_batch(&format!("PRAGMA application_id={PROJECTION_APPLICATION_ID}; PRAGMA user_version={PROJECTION_VERSION}; CREATE TABLE projection_owner (home TEXT NOT NULL);")).unwrap();
    db.execute("INSERT INTO projection_owner VALUES (?1)", [owner.as_ref().to_string_lossy()]).unwrap();
}
pub(super) fn claimed(home: &Path) -> String {
    rusqlite::Connection::open(home.join("state.db")).unwrap().query_row("SELECT home FROM projection_owner", [], |row| row.get(0)).unwrap()
}

#[test]
fn staged_projection_must_belong_to_the_source_before_rebinding() {
    let stage = tempfile::tempdir().unwrap();
    let old = stage.path().join("old");
    let new = stage.path().join("new");
    relocate_projection(stage.path(), &old, &new).unwrap();
    assert!(!stage.path().join("state.db").exists());

    owned_projection(stage.path(), ordinary(&old));
    assert!(relocate_projection(stage.path(), &new, &old).is_err());
    assert_eq!(claimed(stage.path()), ordinary(&old).to_string_lossy());
    relocate_projection(stage.path(), &old, &new).unwrap();
    assert_eq!(claimed(stage.path()), ordinary(&new).to_string_lossy());
}
