use crate::Library;
use mercury_engine::{
    plugins::{self, Installed, updates},
    settings::ProfileSettings,
};
use serde_json::json;
use std::{fs, path::Path};

fn window() -> (tempfile::TempDir, Library, Library) {
    let temp = tempfile::tempdir().unwrap();
    let registry = Library::open(temp.path()).unwrap();
    let work = registry.create_profile("work").unwrap();
    let window = Library::open(&work.path).unwrap();
    (temp, registry, window)
}

fn populate(root: &Path) {
    let plugins = root.join("plugins");
    fs::create_dir_all(plugins.join("kit")).unwrap();
    fs::write(plugins.join("kit/README.md"), "keep").unwrap();
    let kit = Installed {
        name: "kit".into(),
        enabled: true,
        ..Default::default()
    };
    fs::write(
        plugins.join("installed.json"),
        serde_json::to_vec(&[kit]).unwrap(),
    )
    .unwrap();
}

#[test]
fn a_late_catalog_result_cannot_revive_a_retired_name() {
    for rename in [true, false] {
        let (_temp, registry, old) = window();
        if rename {
            registry.rename_profile("work", "office").unwrap();
        } else {
            registry.delete_profile("work").unwrap();
        }
        for catalog_error in [None, Some("offline".into())] {
            let status = updates::Status {
                catalog_error,
                ..Default::default()
            };
            assert!(updates::save_status(&old, &status).is_err());
            assert!(updates::save_status(old.root(), &status).is_err());
            assert!(!old.root().exists());
            assert!(
                !registry
                    .profiles()
                    .unwrap()
                    .iter()
                    .any(|p| p.name == "work")
            );
        }
    }
}

#[test]
fn queued_actions_cannot_change_the_profile_that_reused_a_name() {
    for populated in [true, false] {
        let (_temp, registry, old) = window();
        registry.rename_profile("work", "office").unwrap();
        let replacement = Library::open(registry.create_profile("work").unwrap().path).unwrap();
        assert_ne!(old.identity(), replacement.identity());
        let root = replacement.root();
        let plugins = root.join("plugins");
        if populated {
            populate(root);
        }
        let index = fs::read(plugins.join("installed.json")).ok();
        let changes = json!({"clock_tools": false});
        assert!(plugins::set_enabled(&old, "kit", false).is_err());
        assert!(ProfileSettings::update(&old, changes.as_object().unwrap()).is_err());
        assert!(ProfileSettings::update_dotted(&old, "clock_tools", json!(false)).is_err());
        assert!(plugins::uninstall(&old, "kit").is_err());
        assert!(old.merge_plugin_config("kit", &Default::default()).is_err());
        assert!(!root.join("plugin-data").exists());
        assert!(updates::save_status(&old, &Default::default()).is_err());
        assert!(updates::apply_pending_updates(&old, &[]).is_err());
        // A delayed caller cannot substitute the bare path to the replacement.
        assert!(plugins::set_enabled(old.root(), "kit", false).is_err());
        assert!(ProfileSettings::update(old.root(), changes.as_object().unwrap()).is_err());
        assert!(plugins::uninstall(old.root(), "kit").is_err());
        assert!(updates::save_status(old.root(), &Default::default()).is_err());
        assert!(!root.join("agent-settings.json").exists());
        assert!(!root.join("agent-settings.lock").exists());
        assert!(!plugins.join("auto-update.json").exists());
        assert!(!plugins.join(".install.lock").exists());
        assert_eq!(fs::read(plugins.join("installed.json")).ok(), index);
        if populated {
            assert_eq!(
                fs::read_to_string(plugins.join("kit/README.md")).unwrap(),
                "keep"
            );
        } else {
            assert!(!plugins.exists());
        }
    }
}

#[test]
fn live_profiles_can_apply_queued_changes() {
    let (_temp, registry, work) = window();
    for profile in [&work, &registry] {
        let root = profile.root();
        populate(root);
        let status = updates::Status {
            checked_at: Some(42),
            ..Default::default()
        };
        updates::save_status(profile, &status).unwrap();
        assert_eq!(updates::status(root).checked_at, Some(42));
        let patch = json!({"label":"live"});
        profile
            .merge_plugin_config("kit", patch.as_object().unwrap())
            .unwrap();
        assert_eq!(plugins::config(root, "kit")["label"], "live");
        plugins::set_enabled(profile, "kit", false).unwrap();
        assert!(!plugins::installed(root).unwrap()[0].enabled);
        let changes = json!({"clock_tools": false});
        ProfileSettings::update(profile, changes.as_object().unwrap()).unwrap();
        assert!(!ProfileSettings::load(root).unwrap().clock_tools);
        plugins::uninstall(profile, "kit").unwrap();
        assert!(plugins::installed(root).unwrap().is_empty());
        assert!(!root.join("plugins/kit").exists());
    }
}

#[test]
fn a_nested_soul_edit_locks_both_registries_until_the_write_finishes() {
    let (_temp, registry, parent) = window();
    parent.create_bot("Worker", "", "", "").unwrap();
    let locks = parent.lock_soul("worker").unwrap();
    for root in [registry.root(), parent.root()] {
        let file = fs::OpenOptions::new().read(true).write(true).open(root.join("profiles.lock")).unwrap();
        let busy = fs2::FileExt::try_lock_exclusive(&file).unwrap_err();
        assert_eq!(busy.raw_os_error(), fs2::lock_contended_error().raw_os_error());
    }
    drop(locks);
    parent.set_profile_soul("worker", "saved", None).unwrap();
    assert_eq!(parent.bot_soul("worker").unwrap(), "saved");
}

#[test]
fn a_registry_change_cannot_interleave_with_a_local_edit() {
    let (_temp, registry, profile) = window();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(registry.root().join("profiles.lock"))
        .unwrap();
    ProfileSettings::transact(&profile, |previous| {
        let busy = fs2::FileExt::try_lock_exclusive(&lock).unwrap_err();
        assert_eq!(
            busy.raw_os_error(),
            fs2::lock_contended_error().raw_os_error()
        );
        Ok(previous.clone())
    })
    .unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
}

#[test]
fn unfinished_deletion_blocks_a_queued_edit_even_when_the_id_still_matches() {
    let (_temp, registry, profile) = window();
    populate(profile.root());
    registry
        .delete_profile_with_cleanup("work", |_| anyhow::bail!("cleanup refused"))
        .unwrap_err();
    assert!(profile.root().is_dir());
    let status = updates::Status::default();
    assert!(updates::save_status(&profile, &status).is_err());
    assert!(plugins::uninstall(&profile, "kit").is_err());
    assert!(!profile.root().join("plugins/auto-update.json").exists());
    assert!(profile.root().join("plugins/kit/README.md").exists());
}
