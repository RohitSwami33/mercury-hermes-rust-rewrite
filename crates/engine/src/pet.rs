//! Petdex pet store (`<profile home>/pets/`): the on-disk layout the desktop
//! pet gallery and the gateway `pet.*` verbs share.
//!
//! A pet is a `pet.json` plus a sprite sheet of 192x208 cells — the 9-row
//! Codex atlas or the older 8-row one — stored at `<home>/pets/<slug>/`
//! (`sprite.webp`, `spritesheet.webp`, `sprite.png`, or `spritesheet.png`).
//! The active pet is recorded by the `pets/active` file, whose contents are
//! the active slug; removing the file turns the display off. These helpers
//! are the canonical implementation of that layout: the desktop crate's
//! gallery delegates here, and the gateway reads and writes the same files
//! through them, so neither surface keeps a private copy of the format.
//!
//! The remote gallery is the public petdex manifest
//! (https://petdex.dev/api/manifest, read-only, no account). Downloads are
//! HTTPS-only and size-capped, mirroring the caps the desktop adopt flow
//! has always used.
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

pub const MANIFEST_URL: &str = "https://petdex.dev/api/manifest";
/// Download caps, matching the desktop gallery's long-standing bounds.
pub const MANIFEST_MAX_BYTES: usize = 20 * 1024 * 1024;
pub const SHEET_MAX_BYTES: usize = 40 * 1024 * 1024;
pub const PET_JSON_MAX_BYTES: usize = 256 * 1024;
/// Frame geometry of every pet sheet (see `petgen`).
pub const FRAME_W: u32 = crate::petgen::CELL_W;
pub const FRAME_H: u32 = crate::petgen::CELL_H;
/// Frames per row in legacy (8-row) sheets.
pub const LEGACY_FRAMES: u32 = 6;
/// Row names of the 9-row Codex atlas, in sheet order. Pinned to
/// `petgen::ROWS` by test.
pub const CODEX_ROWS: [&str; 9] = ["idle", "running-right", "running-left", "waving", "jumping", "failed", "waiting", "running", "review"];
/// Row names of the older 8-row atlas, in sheet order.
pub const LEGACY_ROWS: [&str; 8] = ["idle", "wave", "run", "failed", "review", "jump", "extra1", "extra2"];

/// One installed pet: its directory name plus what `pet.json` records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub slug: String,
    pub display_name: String,
    pub generated: bool,
}

/// One row of the remote petdex manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    pub slug: String,
    pub display_name: String,
    pub kind: String,
    pub submitted_by: String,
    pub spritesheet_url: String,
    pub pet_json_url: String,
    pub curated: Option<bool>,
}

/// The active pet with its sheet bytes loaded and validated.
#[derive(Debug, Clone)]
pub struct LoadedActive {
    pub slug: String,
    pub display_name: String,
    pub generated: bool,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

pub fn slug_valid(slug: &str) -> bool {
    if slug.is_empty()
        || slug.len() > 120
        || !slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return false;
    }
    // `active` is the record filename (`pets/active`), never a pet: a
    // pet directory with that name would shadow the record on disk.
    // Windows reserved device names are likewise never pet slugs.
    let lower = slug.to_ascii_lowercase();
    if lower == "active" || matches!(lower.as_str(), "con" | "prn" | "aux" | "nul") {
        return false;
    }
    let bytes = lower.as_bytes();
    let is_device_port = bytes.len() == 4
        && (bytes.starts_with(b"com") || bytes.starts_with(b"lpt"))
        && matches!(bytes[3], b'1'..=b'9');
    !is_device_port
}

/// `<home>/pets`.
pub fn pets_dir(root: &Path) -> PathBuf {
    root.join("pets")
}

/// Largest local `pets/active` record read; a valid slug is at most
/// 120 bytes, so anything past this cap is not a record this store
/// wrote and answers as "no active pet" instead of loading unbounded.
pub const ACTIVE_RECORD_MAX_BYTES: usize = 4 * 1024;
/// Largest local `pet.json` read on gallery/info paths. Downloads are
/// capped at [`PET_JSON_MAX_BYTES`]; a local file past this generous
/// bound is treated as absent (the row falls back to its slug) rather
/// than loaded unbounded.
pub const PET_JSON_LOCAL_MAX_BYTES: usize = 1024 * 1024;

/// The recorded active slug, if the `pets/active` file holds a valid one.
pub fn active_slug(root: &Path) -> Option<String> {
    let mut file = std::fs::File::open(pets_dir(root).join("active")).ok()?;
    let mut text = String::new();
    file.by_ref()
        .take((ACTIVE_RECORD_MAX_BYTES + 1) as u64)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() > ACTIVE_RECORD_MAX_BYTES {
        return None;
    }
    let slug = text.trim().to_owned();
    slug_valid(&slug).then_some(slug)
}

pub fn sheet_path(root: &Path, slug: &str) -> Option<PathBuf> {
    ["sprite.webp", "spritesheet.webp", "sprite.png", "spritesheet.png"]
        .iter()
        .map(|n| pets_dir(root).join(slug).join(n))
        .find(|p| p.is_file())
}

fn pet_json(root: &Path, slug: &str) -> Option<Value> {
    let mut file = std::fs::File::open(pets_dir(root).join(slug).join("pet.json")).ok()?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take((PET_JSON_LOCAL_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > PET_JSON_LOCAL_MAX_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn installed_row(root: &Path, slug: &str) -> Installed {
    let meta = pet_json(root, slug);
    let display_name = meta
        .as_ref()
        .and_then(|m| m["displayName"].as_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| slug.to_owned());
    let generated = meta.is_some_and(|m| m["generated"].as_bool() == Some(true));
    Installed { slug: slug.to_owned(), display_name, generated }
}

/// Installed pets: safe-named directories under `pets/` holding a sheet,
/// sorted by slug — the same set the desktop gallery lists as "your pets".
pub fn installed(root: &Path) -> Vec<Installed> {
    let mut slugs: Vec<String> = std::fs::read_dir(pets_dir(root))
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| slug_valid(n) && sheet_path(root, n).is_some())
                .collect()
        })
        .unwrap_or_default();
    slugs.sort();
    slugs.iter().map(|slug| installed_row(root, slug)).collect()
}

/// Record `slug` as the active pet, or clear the record with `None`.
/// The write goes through a same-directory temp file replaced atomically,
/// so a reader never sees a torn slug; a clear removes the file.
/// An unsafe slug is an error and writes nothing.
pub fn set_active(root: &Path, slug: Option<&str>) -> std::io::Result<()> {
    let dir = pets_dir(root);
    std::fs::create_dir_all(&dir)?;
    match slug {
        Some(slug) => {
            if !slug_valid(slug) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid pet slug",
                ));
            }
            let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
            std::io::Write::write_all(&mut temp, slug.as_bytes())?;
            temp.as_file().sync_all()?;
            temp.persist(dir.join("active"))
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            Ok(())
        }
        None => match std::fs::remove_file(dir.join("active")) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        },
    }
}

/// Does `root` record a usable active pet — an active slug whose sheet
/// exists and decodes to at least one full frame? This is the pet
/// display's on/off truth for both surfaces: the desktop renders nothing
/// without it, and the gateway answers `enabled: false` without it.
pub fn active_usable(root: &Path) -> bool {
    active_sheet_info(root).is_some()
}

fn active_sheet_info(root: &Path) -> Option<(String, PathBuf, u32, u32)> {
    let slug = active_slug(root)?;
    let path = sheet_path(root, &slug)?;
    let (width, height) = sheet_dimensions(&path)?;
    (width >= FRAME_W && height >= FRAME_H).then_some((slug, path, width, height))
}

/// Sheet pixel dimensions without decoding the image.
pub fn sheet_dimensions(path: &Path) -> Option<(u32, u32)> {
    image::ImageReader::open(path).ok()?.into_dimensions().ok()
}

/// Load the active pet's sheet bytes (capped at [`SHEET_MAX_BYTES`]) with
/// its dimensions. `None` when no usable active pet is recorded; `Err`
/// only when the sheet file itself cannot be read within the cap.
pub fn load_active(root: &Path) -> Result<Option<LoadedActive>, String> {
    let Some((slug, path, width, height)) = active_sheet_info(root) else {
        return Ok(None);
    };
    let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take((SHEET_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > SHEET_MAX_BYTES {
        return Err(format!(
            "The active pet's sprite sheet exceeds {} bytes",
            SHEET_MAX_BYTES
        ));
    }
    let row = installed_row(root, &slug);
    Ok(Some(LoadedActive {
        display_name: row.display_name,
        generated: row.generated,
        slug,
        path,
        bytes,
        width,
        height,
    }))
}

/// A content revision for sheet bytes: the hex SHA-256. Callers echo it
/// back as `knownRevision` to learn whether their copy is still current.
pub fn revision(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Row names for a sheet with `rows_present` frame rows: the Codex atlas
/// at nine rows or more, the legacy atlas below that.
pub fn taxonomy(rows_present: u32) -> Vec<&'static str> {
    if rows_present as usize >= CODEX_ROWS.len() {
        CODEX_ROWS.to_vec()
    } else {
        LEGACY_ROWS.iter().take(rows_present as usize).copied().collect()
    }
}

/// Frame geometry for a sheet of `width` x `height`: the state-row names
/// present and the canonical frame count per row — the Codex counts from
/// `petgen::ROWS` (capped by the columns the sheet actually has) for a
/// 9-row sheet, [`LEGACY_FRAMES`] per row for a legacy sheet.
pub fn frame_geometry(width: u32, height: u32) -> (Vec<&'static str>, Vec<u32>) {
    let rows_present = height / FRAME_H;
    let cols = (width / FRAME_W).max(1);
    let states = taxonomy(rows_present);
    let counts = if rows_present as usize >= CODEX_ROWS.len() {
        crate::petgen::ROWS.iter().map(|&(_, _, n)| n.min(cols)).collect()
    } else {
        vec![LEGACY_FRAMES.min(cols); states.len()]
    };
    (states, counts)
}

/// The manifest's pets, skipping any entry without a safe slug or a
/// sprite sheet URL (fields may be null) and de-duplicating by slug
/// (first row wins, so a repeated slug later in the manifest cannot
/// shadow the row a gallery already showed). A missing display name
/// falls back to the slug.
pub fn parse_manifest(doc: &Value) -> Vec<ManifestEntry> {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_owned();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    doc["pets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let e = ManifestEntry {
                slug: s(v, "slug"),
                display_name: s(v, "displayName"),
                kind: s(v, "kind"),
                submitted_by: s(v, "submittedBy"),
                spritesheet_url: s(v, "spritesheetUrl"),
                pet_json_url: s(v, "petJsonUrl"),
                curated: v["curated"].as_bool(),
            };
            (slug_valid(&e.slug) && !e.spritesheet_url.is_empty()).then(|| ManifestEntry {
                display_name: if e.display_name.is_empty() {
                    e.slug.clone()
                } else {
                    e.display_name.clone()
                },
                ..e
            })
        })
        .filter(|entry| seen.insert(entry.slug.clone()))
        .collect()
}

/// Redirects a pet download may follow: only HTTPS targets, at most five
/// hops. The initial URL is HTTPS-checked in [`download`], but a manifest
/// or sheet URL can still redirect — following an `http://` target would
/// silently downgrade the HTTPS-only promise, so any other scheme stops
/// the redirect (the response then fails the redirection check in
/// `download_with_client` instead of yielding a body).
fn pet_redirect(attempt: reqwest::redirect::Attempt<'_>) -> reqwest::redirect::Action {
    if attempt.previous().len() < 5 && attempt.url().scheme() == "https" {
        attempt.follow()
    } else {
        attempt.stop()
    }
}

/// Fetch `url` with `client`, refusing more than `max` bytes and refusing
/// a response that is still a redirect (the client's redirect policy
/// stopped following it). Split from [`download`] so tests can drive the
/// redirect policy against a loopback stub.
async fn download_with_client(
    client: &reqwest::Client,
    url: reqwest::Url,
    max: usize,
) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status().is_redirection() {
        return Err("pets download redirect refused".into());
    }
    let mut response = response.error_for_status().map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| e.to_string())?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > max {
            return Err("download too large".into());
        }
    }
    Ok(bytes)
}

/// Download `url` over HTTPS only (redirects included), refusing more
/// than `max` bytes.
pub async fn download(url: &str, max: usize) -> Result<Vec<u8>, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "bad URL".to_owned())?;
    if parsed.scheme() != "https" {
        return Err("pets download over HTTPS only".into());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(pet_redirect))
        .build()
        .map_err(|e| e.to_string())?;
    download_with_client(&client, parsed, max).await
}

/// Fetch and parse the remote petdex manifest.
pub async fn fetch_manifest() -> Result<Vec<ManifestEntry>, String> {
    let bytes = download(MANIFEST_URL, MANIFEST_MAX_BYTES).await?;
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(parse_manifest(&doc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_rows_match_petgen_taxonomy() {
        let names: Vec<&str> = crate::petgen::ROWS.iter().map(|&(name, _, _)| name).collect();
        assert_eq!(CODEX_ROWS.to_vec(), names);
        assert_eq!((FRAME_W, FRAME_H), (crate::petgen::CELL_W, crate::petgen::CELL_H));
    }

    #[test]
    fn slug_rules_match_the_desktop_gallery() {
        assert!(slug_valid("bongo-cat"));
        assert!(slug_valid("Pet_2"));
        assert!(!slug_valid(""));
        assert!(!slug_valid("has space"));
        assert!(!slug_valid("../escape"));
        assert!(!slug_valid("a/b"));
        assert!(!slug_valid(&"x".repeat(121)));
        // `active` is the record filename, never a pet slug (any case).
        assert!(!slug_valid("active"));
        assert!(!slug_valid("Active"));
        assert!(!slug_valid("ACTIVE"));
        assert!(slug_valid("active-cat"));
        // Windows reserved device names are never pet slugs.
        for device in ["con", "CON", "prn", "aux", "nul", "com1", "COM9", "lpt1", "Lpt9"] {
            assert!(!slug_valid(device), "{device}");
        }
        assert!(slug_valid("con1"));
        assert!(slug_valid("com10"));
        assert!(slug_valid("console-cat"));
    }

    #[test]
    fn oversize_local_reads_are_bounded() {
        let root = tempfile::tempdir().unwrap();
        let pet = pets_dir(root.path()).join("bongo");
        std::fs::create_dir_all(&pet).unwrap();
        std::fs::write(pet.join("sprite.png"), b"sheet").unwrap();
        // An oversize pet.json is treated as absent: the pet still
        // lists, named by its slug, and not marked generated.
        let oversize = vec![b'x'; PET_JSON_LOCAL_MAX_BYTES + 1];
        std::fs::write(pet.join("pet.json"), &oversize).unwrap();
        let installed = installed(root.path());
        assert_eq!(installed.len(), 1, "{installed:?}");
        assert_eq!(installed[0].display_name, "bongo");
        assert!(!installed[0].generated);
        // An oversize active record answers as no active pet.
        std::fs::write(
            pets_dir(root.path()).join("active"),
            vec![b'x'; ACTIVE_RECORD_MAX_BYTES + 1],
        )
        .unwrap();
        assert_eq!(active_slug(root.path()), None);
    }

    #[test]
    fn manifest_parsing_skips_unusable_rows() {
        let doc = serde_json::json!({"pets":[
            {"slug":"bongo","displayName":"Bongo","kind":"cat","submittedBy":"kim","spritesheetUrl":"https://x/s.webp","petJsonUrl":"https://x/p.json","curated":true},
            {"slug":"no-name","spritesheetUrl":"https://x/s.png"},
            {"slug":"bad/slug","spritesheetUrl":"https://x/s.webp"},
            {"slug":"no-sheet","displayName":"Nope"},
            {"slug":null,"spritesheetUrl":"https://x/s.webp"},
            null,
        ]});
        let entries = parse_manifest(&doc);
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0].display_name, "Bongo");
        assert_eq!(entries[0].curated, Some(true));
        assert_eq!(entries[1].display_name, "no-name", "missing name falls back to the slug");
        assert_eq!(entries[1].curated, None);
    }

    #[test]
    fn installed_active_and_set_active_round_trip_on_disk() {
        let root = tempfile::tempdir().unwrap();
        let pet = pets_dir(root.path()).join("bongo");
        std::fs::create_dir_all(&pet).unwrap();
        std::fs::write(pet.join("sprite.png"), b"sheet").unwrap();
        std::fs::write(pet.join("pet.json"), br#"{"displayName":"Bongo Cat","generated":true}"#).unwrap();
        // A directory without a sheet is not installed; an unsafe name is not either.
        std::fs::create_dir_all(pets_dir(root.path()).join("empty")).unwrap();
        std::fs::create_dir_all(pets_dir(root.path()).join("bad name")).unwrap();
        std::fs::write(pets_dir(root.path()).join("bad name").join("sprite.png"), b"sheet").unwrap();

        let installed = installed(root.path());
        assert_eq!(installed.len(), 1, "{installed:?}");
        assert_eq!(installed[0].display_name, "Bongo Cat");
        assert!(installed[0].generated);
        assert_eq!(active_slug(root.path()), None);
        assert!(!active_usable(root.path()));

        set_active(root.path(), Some("bongo")).unwrap();
        assert_eq!(active_slug(root.path()).as_deref(), Some("bongo"));
        assert_eq!(std::fs::read_to_string(pets_dir(root.path()).join("active")).unwrap(), "bongo");

        // An unsafe slug writes nothing and leaves the record untouched.
        assert!(set_active(root.path(), Some("../escape")).is_err());
        assert_eq!(active_slug(root.path()).as_deref(), Some("bongo"));

        set_active(root.path(), None).unwrap();
        assert_eq!(active_slug(root.path()), None);
        assert!(set_active(root.path(), None).is_ok(), "clearing twice stays clear");
    }

    #[test]
    fn frame_geometry_uses_codex_counts_and_legacy_six() {
        let (states, counts) = frame_geometry(FRAME_W * 8, FRAME_H * 9);
        assert_eq!(states, CODEX_ROWS.to_vec());
        assert_eq!(counts, vec![6, 8, 8, 4, 5, 8, 6, 6, 6]);
        // A narrower sheet caps every row at the columns it has.
        let (_, counts) = frame_geometry(FRAME_W * 3, FRAME_H * 9);
        assert_eq!(counts, vec![3; 9]);
        let (states, counts) = frame_geometry(FRAME_W * 9, FRAME_H * 8);
        assert_eq!(states.len(), 8);
        assert_eq!(counts, vec![6; 8]);
    }

    #[test]
    fn revision_is_a_stable_content_hash() {
        assert_eq!(revision(b"sheet"), revision(b"sheet"));
        assert_ne!(revision(b"sheet"), revision(b"other"));
        assert_eq!(revision(b"sheet").len(), 64);
    }

    #[tokio::test]
    async fn downloads_refuse_non_https_before_any_request() {
        assert_eq!(download("http://petdex.dev/x", 16).await.unwrap_err(), "pets download over HTTPS only");
        assert_eq!(download("not a url", 16).await.unwrap_err(), "bad URL");
    }

    #[test]
    fn manifest_parsing_dedupes_by_slug_first_row_wins() {
        let doc = serde_json::json!({"pets":[
            {"slug":"bongo","displayName":"First","spritesheetUrl":"https://x/one.webp"},
            {"slug":"bongo","displayName":"Second","spritesheetUrl":"https://x/two.webp"},
        ]});
        let entries = parse_manifest(&doc);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].display_name, "First");
        assert_eq!(entries[0].spritesheet_url, "https://x/one.webp");
    }

    #[tokio::test]
    async fn download_redirect_to_http_is_refused() {
        use std::io::{Read as _, Write as _};
        // Loopback stub: any request answers 302 to an http:// target on
        // the same stub. The production client policy (HTTPS targets
        // only) must refuse to follow it and surface no body. The public
        // `download` cannot be pointed at an http loopback (it refuses
        // non-HTTPS upfront), so the inner fetch drives the same policy.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hits_bg = hits.clone();
        let stop_bg = stop.clone();
        let stub = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept() else { break };
                if stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf);
                let response = format!(
                    "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{port}/final\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = socket.write_all(response.as_bytes());
            }
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::custom(pet_redirect))
            .build()
            .unwrap();
        let url = reqwest::Url::parse(&format!("http://127.0.0.1:{port}/start")).unwrap();
        let error = download_with_client(&client, url, 1024).await.unwrap_err();
        assert!(error.contains("redirect"), "{error}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        stub.join().unwrap();
    }
}
