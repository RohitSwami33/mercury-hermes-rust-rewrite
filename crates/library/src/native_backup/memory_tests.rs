use super::*;
use mercury_engine::memory::MemoryStore;
use serde_json::{Value, json};

#[test]
fn a_pre_deletion_backup_does_not_reactivate_notes_or_change_a_persona() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = Library::open(dir.path().join("home"))?;
    let home = source.root();
    fs::write(home.join("SOUL.md"), "Original instructions")?;
    let notes = home.join("memories");
    let mut store = MemoryStore::open(&notes)?;
    let write =
        store.prepare(&json!({"action":"add","target":"memory","content":"Purple seed"}))?;
    assert_eq!(store.apply_approved(write)?["success"], true);
    fs::write(notes.join("USER.md"), "User preference")?;
    fs::write(notes.join("MEMORY.md.bak.1"), "Older hidden facts")?;
    fs::write(notes.join("provider.db"), "Private index")?;
    fs::write(home.join("honcho.json"), "Provider credentials")?;
    fs::write(home.join("desktop-preferences.json"), "{}")?;
    let before = dir.path().join("before.json");
    source.export_native_backup(&before)?;
    let plan = inspect_native_backup(&before)?;
    assert_eq!(
        plan.memory_recovery_files(),
        ["SOUL.md", "memories/MEMORY.md", "memories/USER.md"]
    );

    let remove =
        store.prepare(&json!({"action":"remove","target":"memory","old_text":"Purple seed"}))?;
    assert_eq!(store.apply_approved(remove)?["success"], true);
    fs::write(home.join("SOUL.md"), "Current instructions")?;
    let after = dir.path().join("after.json");
    source.export_native_backup(&after)?;
    let fresh = inspect_native_backup(&after)?;
    let report = source.import_native_backup(&plan)?;
    let recovered = report.recovery_directory.join("profile");
    assert_eq!(
        fs::read_to_string(recovered.join("SOUL.md"))?,
        "Original instructions"
    );
    assert_eq!(
        fs::read_to_string(recovered.join("memories/MEMORY.md"))?,
        "Purple seed"
    );
    assert_eq!(
        fs::read_to_string(recovered.join("memories/USER.md"))?,
        "User preference"
    );
    for name in [
        "memories/provider.db",
        "memories/MEMORY.md.bak.1",
        "memories/MEMORY.md.lock",
        "honcho.json",
    ] {
        assert!(!recovered.join(name).exists());
    }
    let manifest: Value =
        serde_json::from_slice(&fs::read(report.recovery_directory.join("manifest.json"))?)?;
    assert_eq!(
        manifest["memory_recovery_files"],
        json!(plan.memory_recovery_files())
    );
    let scope = manifest["memory_scope"].as_str().unwrap();
    assert!(scope.contains("Reliquary") && scope.contains("plugin"));
    let library = Library::open(home)?;
    assert_eq!(
        fs::read_to_string(library.root().join("SOUL.md"))?,
        "Current instructions"
    );
    assert!(MemoryStore::open(&notes)?.entries("memory")?.is_empty());

    let other = Library::open(dir.path().join("other"))?;
    let restored = other
        .import_native_backup(&fresh)?
        .recovery_directory
        .join("profile");
    assert_eq!(fs::read(restored.join("memories/MEMORY.md"))?, b"");
    assert_eq!(
        fs::read_to_string(restored.join("SOUL.md"))?,
        "Current instructions"
    );
    assert!(!other.root().join("SOUL.md").exists());
    assert!(!other.root().join("memories/MEMORY.md").exists());
    Ok(())
}
