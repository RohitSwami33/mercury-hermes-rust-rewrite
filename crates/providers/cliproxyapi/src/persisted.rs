use super::{
    CatalogKey, Route, Snapshot, SourceCatalog,
    storage::{Disk, Index, index_path, read_index},
};
use anyhow::Result;
use mercury_engine::models::Model;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const STORAGE: &str = "cliproxyapi-catalog";
const SOURCE_STORAGE: &str = "cliproxyapi-source-catalog";

#[derive(Clone, Deserialize, Serialize)]
struct Catalog {
    fetched_at: i64,
    models: Vec<Model>,
    routes: HashMap<String, Route>,
}

fn fingerprint<T>(index: &Index<T>, digest: [u8; 32]) -> String {
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    index.fingerprint(&digest)
}

pub(super) fn load(key: &CatalogKey) -> Result<Option<Snapshot>> {
    let mut index: Index<Catalog> = read_index(&index_path(STORAGE, &key.root)?)?;
    let catalog = match index
        .records
        .remove(&fingerprint(&index, key.credentials_and_options))
    {
        Some(catalog) => catalog,
        None if key.legacy_digest != key.credentials_and_options => {
            let Some(catalog) = index
                .records
                .remove(&fingerprint(&index, key.legacy_digest))
            else {
                return Ok(None);
            };
            // Re-key an exact pre-upgrade match without changing its freshness.
            let _ = update(key, catalog.clone());
            catalog
        }
        None => return Ok(None),
    };
    Ok(Some(Snapshot {
        loaded: loaded_at(catalog.fetched_at),
        fetched_at: catalog.fetched_at,
        restored: true,
        extended: true,
        models: catalog.models.into(),
        routes: catalog.routes,
        // Billing listings have separate, per-key durable storage.
        billing: Default::default(),
    }))
}

pub(super) fn loaded_at(fetched_at: i64) -> Instant {
    let age = chrono::Utc::now()
        .timestamp_millis()
        .saturating_sub(fetched_at)
        .max(0) as u64;
    let now = Instant::now();
    now.checked_sub(Duration::from_millis(age).min(super::CATALOG_TTL))
        .unwrap_or(now)
}

pub(super) fn load_source(key: &CatalogKey) -> Result<Option<SourceCatalog>> {
    let mut index: Index<SourceCatalog> = read_index(&index_path(SOURCE_STORAGE, &key.root)?)?;
    let id = fingerprint(&index, key.source_digest);
    Ok(index.records.remove(&id).or_else(|| {
        let legacy = fingerprint(&index, key.legacy_source_digest);
        index.records.remove(&legacy)
    }))
}

pub(super) fn save_source(key: &CatalogKey, source: SourceCatalog) -> Result<()> {
    store(SOURCE_STORAGE, key, key.source_digest, source, |entry| {
        entry.fetched_at
    })
}

pub(super) fn save(key: &CatalogKey, snapshot: &Snapshot, fetched_at: i64) -> Result<()> {
    update(
        key,
        Catalog {
            fetched_at,
            models: snapshot.models.to_vec(),
            routes: snapshot.routes.clone(),
        },
    )
}

fn update(key: &CatalogKey, catalog: Catalog) -> Result<()> {
    store(
        STORAGE,
        key,
        key.credentials_and_options,
        catalog,
        |entry| entry.fetched_at,
    )
}

fn store<T: Serialize + serde::de::DeserializeOwned>(
    namespace: &str,
    key: &CatalogKey,
    digest: [u8; 32],
    record: T,
    fetched_at: impl Fn(&T) -> i64,
) -> Result<()> {
    let path = index_path(namespace, &key.root)?;
    let disk = Disk::open_catalog_write(path.clone())?;
    let mut index: Index<T> = read_index(&path)?;
    let fingerprint = fingerprint(&index, digest);
    if index
        .records
        .get(&fingerprint)
        .is_some_and(|prior| fetched_at(prior) > fetched_at(&record))
    {
        return Ok(());
    }
    index.records.insert(fingerprint, record);
    while index.records.len() > 8 {
        let oldest = index
            .records
            .iter()
            .min_by_key(|(_, catalog)| fetched_at(catalog))
            .map(|(key, _)| key.clone())
            .expect("catalogs are present");
        index.records.remove(&oldest);
    }
    disk.save(&index)
}
