//! Profile-local request bindings. Only key and body digests plus a pointer
//! are stored here. Admission, execution and terminal results stay in the
//! native session ledger. The owner is the sole writer for this profile.
use super::run_projection::{key_conflict, key_storage_error as storage};
use super::*;
use mercury_engine::db::{Document, open, read_document, write_document};

const STRIPES: usize = 32;
const RETAIN_SECONDS: i64 = 24 * 60 * 60;

#[derive(Clone, Default)]
pub(super) struct Locks(Arc<[Mutex<()>; STRIPES]>);

pub(super) fn digest(value: &Value) -> String {
    blake3::hash(value.to_string().as_bytes())
        .to_hex()
        .to_string()
}

pub(super) fn key(
    headers: &HeaderMap,
    access: &auth::Access,
    purpose: &str,
) -> Result<Option<String>, Response> {
    let mut values = headers.get_all("idempotency-key").iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    let value = first.as_bytes();
    if values.next().is_some()
        || !(1..=255).contains(&value.len())
        || !value.iter().all(u8::is_ascii_graphic)
    {
        return Err(invalid(
            "Idempotency-Key must be one value of 1 to 255 visible ASCII characters",
        ));
    }
    Ok(Some(digest(&json!([purpose, access.run_scope(), value]))))
}

#[derive(Serialize, Deserialize)]
struct Binding {
    fingerprint: String,
    updated: i64,
    run_id: Option<String>,
}

pub(super) struct Reservation<'a> {
    _lock: tokio::sync::MutexGuard<'a, ()>,
    root: PathBuf,
    document: String,
    key: String,
    fingerprint: String,
    pub(super) run_id: Option<String>,
    fresh: bool,
}

enum Change {
    Reserve,
    Publish(String),
    Release,
}

impl Locks {
    pub(super) async fn reserve(
        &self,
        shared: &Shared,
        key: &str,
        fingerprint: String,
    ) -> Result<Reservation<'_>, RpcError> {
        let stripe = (blake3::hash(key.as_bytes()).as_bytes()[0] as usize) % STRIPES;
        let mut held = Reservation {
            _lock: self.0[stripe].lock().await,
            root: shared.library.root().to_owned(),
            document: format!("public-run-keys-{stripe}"),
            key: key.to_owned(),
            fingerprint,
            run_id: None,
            fresh: false,
        };
        (held.fresh, held.run_id) = held.change(Change::Reserve).await?;
        Ok(held)
    }
}

impl Reservation<'_> {
    pub(super) async fn publish(&self, id: &str) -> Result<(), RpcError> {
        self.change(Change::Publish(id.to_owned()))
            .await
            .map(|_| ())
    }

    pub(super) async fn release(&self) -> Result<(), RpcError> {
        if self.fresh {
            self.change(Change::Release).await?;
        }
        Ok(())
    }

    async fn change(&self, change: Change) -> Result<(bool, Option<String>), RpcError> {
        let root = self.root.clone();
        let document = self.document.clone();
        let key = self.key.clone();
        let fingerprint = self.fingerprint.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = open(&root).map_err(storage)?;
            let before = read_document(&mut connection, &document).map_err(storage)?;
            let mut after = before.clone().unwrap_or_else(|| Document {
                body: "1".into(),
                ..Default::default()
            });
            let now = chrono::Utc::now().timestamp();
            let (fresh, mut binding) = binding(&mut after, &key, fingerprint, now)?;
            if !matches!(change, Change::Release) {
                if let Change::Publish(id) = change {
                    binding.run_id = Some(id);
                }
                after.records.push((
                    "request".into(),
                    key,
                    serde_json::to_string(&binding).map_err(storage)?,
                ));
            }
            write_document(&mut connection, &document, before.as_ref(), &after).map_err(storage)?;
            Ok((fresh, binding.run_id))
        })
        .await
        .map_err(storage)?
    }
}

fn binding(
    document: &mut Document,
    key: &str,
    fingerprint: String,
    now: i64,
) -> Result<(bool, Binding), RpcError> {
    if document.body != "1" {
        return Err(storage("version"));
    }
    let mut previous = None;
    for (kind, id, body) in std::mem::take(&mut document.records) {
        let mut entry: Binding = serde_json::from_str(&body).map_err(storage)?;
        if kind != "request" {
            return Err(storage("record"));
        }
        if id == key {
            if entry.fingerprint != fingerprint {
                return Err(key_conflict());
            }
            entry.updated = now;
            previous = Some(entry);
        } else if now.saturating_sub(entry.updated) < RETAIN_SECONDS {
            document.records.push((kind, id, body));
        }
    }
    if let Some(previous) = previous {
        return Ok((false, previous));
    }
    Ok((
        true,
        Binding {
            fingerprint,
            updated: now,
            run_id: None,
        },
    ))
}
