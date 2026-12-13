//! What the bundled snapshot carries after the reconciliation with upstream `56b897886c`, and what
//! an offline profile does with it: an entry that arrived with the checkpoint installs from the
//! snapshot, a moved pin updates through its reviewed provenance and stays switched off, an entry
//! upstream withdrew is no longer offered, a catalog that moves a plugin's repository or folder
//! leaves the installed copy where a human reviewed it, and a refresh that moves no pin rewrites
//! nothing. The package trees are plain directories, so no clone and no catalog endpoint is reached.
use super::*;
use crate::plugins::{CatalogEntry, Installed, PluginProvenance, PluginSource, index, install_checkout};

fn sha(c: char) -> String { std::iter::repeat_n(c, 40).collect() }

/// An installed record at `source`'s pin, carrying the provenance an install writes, so the update
/// path can admit it: `pending` reads the pin and the source location from this record.
fn record(name: &str, source: &PluginSource, enabled: bool) -> Installed {
    let provenance = PluginProvenance {
        version: 1, source: source.clone(), checkout_sha256: sha('c'),
        python_requirements: Vec::new(), python_packages_sha256: None,
    };
    Installed { name: name.into(), title: name.into(), sha: source.commit.clone(), enabled, provenance: Some(provenance), ..Default::default() }
}

fn write_installed(root: &Path, list: &[Installed]) {
    fs::create_dir_all(dir(root)).unwrap();
    fs::write(index(root), serde_json::to_vec(list).unwrap()).unwrap();
}

/// A package tree as `checked_catalog_source` hands one to `install_checkout`: an Agent Plugins v1
/// manifest with no servers, so the install needs no Python runtime and no network.
fn package(base: &Path, version: &str) -> PathBuf {
    let root = base.join(format!("package-{version}"));
    fs::create_dir_all(&root).unwrap();
    let manifest = serde_json::json!({"name": "fixture", "version": version, "description": "a fixture package", "skills": []});
    fs::write(root.join("plugin.json"), manifest.to_string()).unwrap();
    root
}

/// A published catalog the refresh applies, in the shape `parse_live` reads.
fn live(entries: serde_json::Value, removed: serde_json::Value) -> Vec<u8> {
    serde_json::json!({"generated_at": "2026-12-12T00:00:00Z", "entries": entries, "removed": removed}).to_string().into_bytes()
}

/// The slate this snapshot was taken from (published 2026-12-12T15:31:50Z, reconciled entry by
/// entry against upstream `56b897886c`): 3,063 entries, 165 of them absent from the 2,899-row
/// snapshot it replaces, 200 with a moved pin, repository, folder or platform, and one —
/// `hermes-kame-provider` — withdrawn upstream on 2026-12-07. A regeneration filtered to the
/// refreshing host, or taken from a stale download, fails here before it can ship a fallback
/// catalog that hides plugins or offers old pins.
#[test]
fn the_bundled_catalog_is_the_reconciled_slate() {
    let rows = bundled();
    assert_eq!(rows.len(), 3063, "the bundled catalog is stale; reconcile it with the published catalog");
    assert!(rows.iter().all(|row| valid_name(&row.name) && row.entry.sha.len() == 40 && row.entry.repo.starts_with("https://")),
        "every row the reader keeps can be installed offline");
    const OFFICIAL: &str = "https://github.com/NousResearch/hermes-official-plugins";
    // The official plugins are pinned one commit at a time: memory-wiki, homeassistant and camofox
    // share a2cd37a6, bubblewrap moved to e4bebe24 and is Linux-only, and spotify keeps the
    // f814c83d pin the previous snapshot carried.
    for (name, subdir, pin) in [
        ("hermes-memory-wiki", "memory-wiki", "a2cd37a61a887b9f82125be046bb7e096e349610"),
        ("homeassistant", "homeassistant", "a2cd37a61a887b9f82125be046bb7e096e349610"),
        ("camofox", "camofox", "a2cd37a61a887b9f82125be046bb7e096e349610"),
        ("bubblewrap", "bubblewrap", "e4bebe24b33aabd1680aec8409b6d79699b3a8d0"),
        ("spotify", "spotify", "f814c83d070944b376f16b20379867d64cef3d4b"),
    ] {
        let row = rows.iter().find(|row| row.name == name).unwrap_or_else(|| panic!("{name} is not in the bundled catalog"));
        assert_eq!((row.entry.repo.as_str(), row.entry.subdir.as_str(), row.entry.sha.as_str()), (OFFICIAL, subdir, pin), "{name} source");
    }
    let apify = rows.iter().find(|row| row.name == "apify").expect("apify is not in the bundled catalog");
    assert_eq!(apify.entry.sha, APIFY_COMMIT, "a pin this refresh kept");
    // Published with this range: an official connector and a proof tool, the two plugins whose
    // manifest filenames differ from their IDs, and the underscore ID an older reader dropped.
    for name in ["hermes-mobile-app-connector", "proof-finder", "loop-brake", "hostd-client", "hermes_otel"] {
        assert!(rows.iter().any(|row| row.name == name), "{name} was published with this slate");
    }
    for name in ["apple-keychain", "account-switcher", "android-emulator"] {
        assert!(rows.iter().any(|row| row.name == name), "{name} only runs on a system other than this one");
    }
    assert!(rows.iter().all(|row| row.name != "hermes-kame-provider"), "upstream withdrew this entry, so the snapshot must not offer it");
}

/// Slug-shaped manifest filenames are not plugin IDs: upstream ships `hermes-hostd.yaml` for
/// `hostd-client` and `hermes-loop-brake.yaml` for `loop-brake`. Matching the file name against the
/// catalog would lose both, so the snapshot keys the row by canonical ID.
#[test]
fn entries_are_keyed_by_canonical_id_not_by_their_manifest_filename() {
    let rows = bundled();
    for (id, repo, pin) in [
        ("loop-brake", "https://github.com/noblebrown-69/hermes-loop-brake", "0026ead61c5c69bb8ae09e5f69d81ba3f99ebed1"),
        ("hostd-client", "https://github.com/violetSoftware/hermes-hostd-plugin", "3c325c9d3143edf81a019dfa6155587e6d9e7ad5"),
    ] {
        let row = rows.iter().find(|row| row.name == id).unwrap_or_else(|| panic!("{id} is not in the bundled catalog"));
        assert_eq!((row.entry.repo.as_str(), row.entry.sha.as_str()), (repo, pin), "{id} source");
    }
    for slug in ["hermes-loop-brake", "hermes-hostd"] {
        assert!(rows.iter().all(|row| row.name != slug), "{slug} is a manifest filename, not an ID");
    }
    let home = tempfile::tempdir().unwrap();
    let offered: Vec<String> = catalog(home.path()).into_iter().map(|row| row.name).collect();
    assert_eq!(offered.contains(&"hostd-client".to_owned()), host_platform() == "linux", "hostd-client runs on Linux only");
    assert_eq!(offered.contains(&"loop-brake".to_owned()), host_platform() != "windows", "loop-brake runs off Windows");
}

/// A profile that never fetched anything installs straight from the snapshot: the row carries the
/// reviewed repository, folder and pin, so no catalog request stands between a fresh profile and an
/// install. The tree is the package `checked_catalog_source` would hand over after its clone.
#[test]
fn an_entry_that_arrived_with_the_checkpoint_installs_from_the_snapshot() {
    let home = tempfile::tempdir().unwrap();
    assert!(!cache(home.path()).exists() && status(home.path()).checked_at.is_none(), "a fresh profile has no fetched catalog");
    let row = catalog(home.path()).into_iter().find(|row| row.name == "hermes-mobile-app-connector").expect("the official connector arrived with this slate");
    assert!(row.runs_here(), "an unrestricted entry is offered on {}", host_platform());
    assert_eq!(row.entry.sha, "49283ed8d9b2e96918cc732e631fa49234dfacbb");

    let installed = install_checkout(home.path(), &row.entry, &package(home.path(), "1.0.0"), None, |_, _| unreachable!()).unwrap();
    assert_eq!(installed.sha, row.entry.sha, "the record keeps the catalog pin");
    assert!(installed.enabled, "a catalog install starts switched on");
    let provenance = installed.provenance.expect("an install records its reviewed source");
    assert!(provenance.source.same_location(&PluginSource::from_catalog(&row.entry).unwrap()));
}

/// A pin that moved since the last snapshot updates an installation whose provenance still matches
/// its source, and the plugin stays switched off: install_checkout carries the previous flag over.
#[test]
fn a_revised_pin_updates_a_switched_off_install_and_keeps_it_off() {
    let home = tempfile::tempdir().unwrap();
    let previous = "f814c83d070944b376f16b20379867d64cef3d4b";
    let row = bundled().into_iter().find(|row| row.name == "hermes-memory-wiki").expect("memory wiki is bundled");
    assert_eq!(row.entry.sha, "a2cd37a61a887b9f82125be046bb7e096e349610", "the pin this refresh moved");
    let source = PluginSource::from_catalog(&CatalogEntry { sha: previous.into(), ..row.entry.clone() }).unwrap();
    write_installed(home.path(), &[record("hermes-memory-wiki", &source, false)]);

    let tree = package(home.path(), "1.1.0");
    let outcomes = update_all(home.path(), &bundled(), |root, entry, previous_source| {
        assert_eq!((entry.name.as_str(), previous_source.commit.as_str()), ("hermes-memory-wiki", previous));
        install_checkout(root, entry, &tree, Some(previous_source), |_, _| unreachable!())
    }).unwrap();

    assert_eq!(outcomes, [Outcome::Updated { name: "hermes-memory-wiki".into(), from: previous.into(), to: row.entry.sha.clone() }]);
    let after = installed(home.path()).unwrap();
    assert!(!after[0].enabled, "a switched-off plugin stays off through an automatic update");
    assert_eq!(after[0].revision, 1);
    let provenance = after[0].provenance.clone().expect("the update re-records its source");
    assert_eq!(provenance.source.commit, after[0].sha, "provenance follows the new pin");
    assert!(provenance.source.same_location(&PluginSource::from_catalog(&row.entry).unwrap()));
}

/// `hermes-kame-provider` left upstream with no `removed.yaml` entry, so nothing can mark it: the
/// snapshot stops offering it and the installed copy keeps running, which is what the module
/// promises for a plugin the catalog withdrew.
#[test]
fn the_entry_upstream_withdrew_is_no_longer_offered_and_its_install_is_left_alone() {
    let home = tempfile::tempdir().unwrap();
    // The source the 2,899-row snapshot published, before upstream removed the manifest.
    let gone = PluginSource {
        repository: "https://github.com/Kame696/kame-api-rotation-for-hermes".into(),
        commit: "dc8cb11c32c6295a110581a7fc1b8c4c58506efb".into(), subdir: "hermes-kame-provider".into(),
    };
    write_installed(home.path(), &[record("hermes-kame-provider", &gone, true)]);
    assert!(bundled().iter().all(|row| row.name != "hermes-kame-provider"), "the manifest was removed upstream");
    assert!(catalog(home.path()).iter().all(|row| row.name != "hermes-kame-provider"), "a plugin the catalog withdrew is not offered");

    let outcomes = update_all(home.path(), &bundled(), |_, entry, _| panic!("{} must not be updated: the catalog withdrew it", entry.name)).unwrap();
    assert!(outcomes.is_empty(), "a withdrawn entry is neither an update nor a failure");
    let after = installed(home.path()).unwrap();
    assert_eq!(after[0].sha, gone.commit, "the installed copy keeps its pin");
    assert!(after[0].enabled && after[0].provenance.is_some(), "and is reported, not removed");
}

/// Two entries changed where they live at this checkpoint: `acedatacloud` moved repository and
/// `opendockit` moved folder. An installation is only ever re-pinned inside the source a human
/// reviewed, so neither is handed an automatic update; the row points at the new place instead.
#[test]
fn a_catalog_entry_that_moved_repository_or_folder_is_not_updated_automatically() {
    let home = tempfile::tempdir().unwrap();
    let old = PluginSource {
        repository: "https://github.com/AceDataCloud/AceDataCloudModelProviderHermes".into(),
        commit: "5e019277ff45ff14097a6d18d40abace46919719".into(), subdir: String::new(),
    };
    write_installed(home.path(), &[record("acedatacloud", &old, true)]);
    let row = bundled().into_iter().find(|row| row.name == "acedatacloud").expect("acedatacloud is bundled");
    assert_eq!(row.entry.repo, "https://github.com/AceDataCloud/ModelProviderHermes", "the repository moved with this slate");

    let outcomes = update_all(home.path(), &bundled(), |_, entry, _| panic!("{} moved source and must be reviewed", entry.name)).unwrap();
    assert!(outcomes.is_empty(), "a moved source is not an automatic update");
    let after = installed(home.path()).unwrap();
    assert_eq!((after[0].sha.as_str(), after[0].enabled), (old.commit.as_str(), true), "the reviewed install stays where it is");
}

/// A refresh that moves no pin rewrites no record: a switched-off plugin stays off with its
/// provenance, a plugin the catalog withdrew stays installed, and the removal is reported. The
/// pin-move path is the one `a_revised_pin_updates_a_switched_off_install_and_keeps_it_off` drives;
/// a move needs a clone, so it is not repeated here.
#[test]
fn a_live_refresh_keeps_disabled_state_and_reviewed_provenance() {
    let home = tempfile::tempdir().unwrap();
    let notes = PluginSource { repository: "https://github.com/a/b".into(), commit: sha('1'), subdir: String::new() };
    let gone = PluginSource {
        repository: "https://github.com/Kame696/kame-api-rotation-for-hermes".into(),
        commit: sha('2'), subdir: "hermes-kame-provider".into(),
    };
    let records = [record("notes", &notes, false), record("hermes-kame-provider", &gone, true)];
    write_installed(home.path(), &records);
    let body = live(serde_json::json!([
        {"name": "notes", "repo": "https://github.com/a/b", "sha": sha('1')},
        {"name": "brand-new", "repo": "https://github.com/a/c", "sha": sha('3')},
    ]), serde_json::json!([{"name": "hermes-kame-provider", "reason": "Folded into notes."}]));

    let status = apply_catalog(home.path(), Ok(Fetched::Changed { body, etag: Some("\"v1\"".into()) })).unwrap();

    assert_eq!(status.outcomes, [Outcome::Withdrawn { name: "hermes-kame-provider".into(), reason: "Folded into notes.".into() }]);
    assert_eq!(installed(home.path()).unwrap(), records, "a refresh that moves no pin rewrites no record");
    let offered: Vec<String> = catalog(home.path()).into_iter().map(|row| row.name).collect();
    assert_eq!(offered, ["notes", "brand-new"], "the withdrawn plugin is no longer offered");
}

/// The refreshed snapshot's platform declarations still decide what this system is offered:
/// `bubblewrap` narrowed to Linux with this slate, `adeptory` regained Linux, `factonio` became
/// Linux and macOS, and the macOS-only plugins stay away from the other systems.
#[test]
fn the_refreshed_snapshot_keeps_the_platform_selection() {
    let home = tempfile::tempdir().unwrap();
    let offered: Vec<String> = catalog(home.path()).into_iter().map(|row| row.name).collect();
    let has = |name: &str| offered.iter().any(|offered| offered == name);
    let rows = bundled();
    let systems = |name: &str| rows.iter().find(|row| row.name == name).unwrap_or_else(|| panic!("{name} is bundled")).platforms.clone();
    assert_eq!(systems("bubblewrap"), ["linux"]);
    assert_eq!(systems("adeptory"), ["windows", "linux"]);
    assert_eq!(systems("factonio"), ["linux", "macos"]);
    assert_eq!(systems("ds4"), ["macos"]);
    assert_eq!(systems("ctrlall"), ["macos"]);
    assert_eq!(systems("frame"), ["linux", "macos"]);
    let (ds4, frame, bubblewrap) = match host_platform() {
        "macos" => (true, true, false), "linux" => (false, true, true), _ => (false, false, false),
    };
    assert_eq!((has("ds4"), has("frame"), has("bubblewrap")), (ds4, frame, bubblewrap), "on {}", host_platform());
    assert!(rows.iter().filter(|row| !row.runs_here()).all(|row| !has(&row.name)), "a plugin for another system is not offered here");
    assert!(has("hermes_otel"), "a canonical underscore ID is offered where it runs");
}
