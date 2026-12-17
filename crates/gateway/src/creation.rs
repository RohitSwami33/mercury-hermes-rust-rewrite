//! Creation-request identity for `session.create` retries.
//!
//! A retry under a committed request identity must carry the same request.
//! When it does not, the refusal names the fields that changed -- never their
//! values: a value may be a credential or a private path, and the refusal is
//! both logged and framed to the client.

use super::{RpcError, Settings};
use mercury_engine::models::GenerationOptions;
use mercury_library::Library;
use serde_json::Value;
use std::collections::HashMap;

/// Every field a creation fingerprint carries, in the sorted order a refusal
/// lists them. A difference outside this set is reported as `request`.
const FIELDS: [&str; 7] = [
    "cwd",
    "generation_options",
    "model",
    "project_id",
    "provider",
    "source",
    "title",
];

/// The refusal for a retried creation that changed fields, keeping the
/// `request_conflict` identity while naming what diverged. `None` when the
/// retry is the same request in a different representation.
pub(super) fn conflict(saved: &str, retry: &str, default_model: Option<&str>) -> Option<RpcError> {
    let fields = changed_fields(saved, retry, default_model);
    (!fields.is_empty()).then(|| RpcError::conflict(&fields))
}

/// The session a retried creation resolves to: the in-memory receipt or the
/// catalog's saved settings, or a refusal naming what changed.
pub(super) fn existing_session(
    creates: &HashMap<String, (String, String)>,
    library: &Library,
    key: &str,
    fingerprint: &str,
    default_model: Option<&str>,
) -> Result<Option<String>, RpcError> {
    if let Some((saved, id)) = creates.get(key) {
        if let Some(error) = conflict(saved, fingerprint, default_model) {
            return Err(error);
        }
        return Ok(Some(id.clone()));
    }
    for summary in library.sessions(None).map_err(RpcError::internal)? {
        // An unreadable file cannot prove a match; the catalog's key still
        // fences a duplicate, and the create then reports the damage.
        let Ok(settings) = Settings::read(&summary.directory) else {
            continue;
        };
        if settings.creation_key.as_deref() == Some(key) {
            if let Some(error) = conflict(
                settings.creation_fingerprint.as_deref().unwrap_or_default(),
                fingerprint,
                default_model,
            ) {
                return Err(error);
            }
            return Ok(Some(summary.id));
        }
    }
    Ok(None)
}

/// A refusal raised from inside the library's creation callback, where only an
/// `anyhow::Error` can travel. The caller turns it back into [`RpcError`].
#[derive(Debug)]
pub(super) struct CreationConflict {
    fields: Vec<String>,
}

impl CreationConflict {
    /// The conflict between two stored fingerprints, or `None` when they are
    /// the same request.
    pub(super) fn new(saved: Option<&str>, retry: Option<&str>, default_model: Option<&str>) -> Option<Self> {
        let fields = changed_fields(saved.unwrap_or_default(), retry.unwrap_or_default(), default_model);
        (!fields.is_empty()).then_some(Self { fields })
    }

    /// A conflict whose changed fields cannot be named (the request identity
    /// itself differs), so the refusal falls back to `request`.
    pub(super) fn request() -> Self {
        Self { fields: vec!["request".into()] }
    }

    pub(super) fn rpc(self) -> RpcError {
        RpcError::conflict(&self.fields)
    }
}

impl std::fmt::Display for CreationConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Creation request identity was reused with different options; changed: {}",
            self.fields.join(", ")
        )
    }
}

impl std::error::Error for CreationConflict {}

/// The conflict a creation that found its directory already initialized must
/// report, or `None` when the retry is the same request.
pub(super) fn commit_conflict(
    existing: &Settings,
    prepared: &Settings,
    default_model: Option<&str>,
) -> Option<CreationConflict> {
    if existing.creation_key != prepared.creation_key {
        return Some(CreationConflict::request());
    }
    CreationConflict::new(
        existing.creation_fingerprint.as_deref(),
        prepared.creation_fingerprint.as_deref(),
        default_model,
    )
}

/// Turn a creation-callback error back into its RPC refusal, keeping a
/// conflict's named fields.
pub(super) fn rpc_error(error: anyhow::Error) -> RpcError {
    match error.downcast::<CreationConflict>() {
        Ok(conflict) => conflict.rpc(),
        Err(error) => RpcError::internal(error),
    }
}

/// Names of the fingerprint fields that differ, sorted and deduplicated.
///
/// Absent and `null` are the same value for every field, generation options are
/// compared after a round trip through their own default (so `{}`, an omitted
/// object and the full serialized default are one request), and a missing model
/// is the selected provider's model when there is one. Names only: a value may
/// be a credential or a private path, so none is ever read back out.
fn changed_fields(saved: &str, retry: &str, default_model: Option<&str>) -> Vec<String> {
    let (Ok(saved), Ok(retry)) = (
        serde_json::from_str::<Value>(saved),
        serde_json::from_str::<Value>(retry),
    ) else {
        return vec!["request".into()];
    };
    let saved = normalized(saved, default_model);
    let retry = normalized(retry, default_model);
    let changed: Vec<String> = FIELDS
        .iter()
        .filter(|field| saved.get(**field) != retry.get(**field))
        .map(|field| (*field).to_owned())
        .collect();
    if changed.is_empty() && saved != retry {
        return vec!["request".into()];
    }
    changed
}

fn normalized(mut request: Value, default_model: Option<&str>) -> Value {
    let Some(fields) = request.as_object_mut() else {
        return request;
    };
    for field in FIELDS.iter().filter(|field| **field != "generation_options") {
        if fields.get(*field).is_none_or(Value::is_null) {
            fields.insert((*field).into(), Value::Null);
        }
    }
    if let Some(model) = default_model
        && let Some(field) = fields.get_mut("model")
        && field.is_null()
    {
        *field = Value::String(model.to_owned());
    }
    let options = match fields.get("generation_options") {
        None | Some(Value::Null) => Some(GenerationOptions::default()),
        Some(value) => serde_json::from_value(value.clone()).ok(),
    };
    if let Some(options) = options
        && let Ok(value) = serde_json::to_value(options)
    {
        fields.insert("generation_options".into(), value);
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fields(saved: Value, retry: Value) -> Vec<String> {
        changed_fields(&saved.to_string(), &retry.to_string(), None)
    }

    #[test]
    fn an_unchanged_request_names_nothing() {
        let request = json!({"title":"Alpha","model":"fixture-model","source":"gui"});
        assert_eq!(fields(request.clone(), request), Vec::<String>::new());
    }

    #[test]
    fn changed_fields_are_named_sorted_and_value_free() {
        let saved = json!({"title":"Alpha","model":"sk-first-secret","cwd":"/srv/one","source":"gui"});
        let retry = json!({"source":"gui","cwd":"/srv/two","model":"sk-second-secret","title":"Beta"});
        assert_eq!(fields(saved, retry), ["cwd", "model", "title"]);
    }

    #[test]
    fn absent_and_null_are_the_same_optional_value() {
        let saved = json!({"title":"Alpha","source":"gui"});
        let retry = json!({"title":"Alpha","source":"gui","model":null,"cwd":null,"project_id":null,"provider":null});
        assert_eq!(fields(saved, retry), Vec::<String>::new());
    }

    #[test]
    fn explicit_generation_defaults_match_an_omitted_object() {
        let omitted = json!({"title":"Alpha","source":"gui"});
        let empty = json!({"title":"Alpha","source":"gui","generation_options":{}});
        let full = json!({
            "title":"Alpha",
            "source":"gui",
            "generation_options": serde_json::to_value(GenerationOptions::default()).unwrap(),
        });
        assert_eq!(fields(omitted.clone(), empty.clone()), Vec::<String>::new());
        assert_eq!(fields(omitted, full), Vec::<String>::new());
        assert_eq!(fields(empty, json!({"title":"Alpha","source":"gui","generation_options":{"reasoning_effort":"high"}})), ["generation_options"]);
    }

    #[test]
    fn a_missing_model_is_the_providers_model_only_when_one_is_selected() {
        let saved = json!({"title":"Alpha","source":"gui"});
        let retry = json!({"title":"Alpha","source":"gui","model":"fixture-model"});
        assert_eq!(changed_fields(&saved.to_string(), &retry.to_string(), Some("fixture-model")), Vec::<String>::new());
        assert_eq!(changed_fields(&saved.to_string(), &retry.to_string(), None), ["model"]);
        let other = json!({"title":"Alpha","source":"gui","model":"other-model"});
        assert_eq!(changed_fields(&saved.to_string(), &other.to_string(), Some("fixture-model")), ["model"]);
    }

    #[test]
    fn an_unreadable_or_unknown_difference_falls_back_to_request() {
        assert_eq!(changed_fields("not json", "{}", None), ["request"]);
        assert_eq!(fields(json!({"title":"Alpha"}), json!({"title":"Alpha","future_field":1})), ["request"]);
    }

    #[test]
    fn the_refusal_keeps_the_conflict_identity_and_lists_names_in_data() {
        let error = conflict(
            &json!({"title":"Alpha","model":"sk-secret-value"}).to_string(),
            &json!({"title":"Beta","model":"sk-secret-value"}).to_string(),
            None,
        )
        .expect("a changed request is refused")
        .value();
        assert_eq!(error["code"], 4001);
        assert_eq!(error["data"], json!({"reason":"request_conflict","fields":["title"]}));
        assert_eq!(error["message"], "Creation request identity was reused with different options; changed: title");
        assert!(!error.to_string().contains("sk-secret-value"));
        assert!(
            conflict(
                &json!({"title":"Alpha"}).to_string(),
                &json!({"title":"Alpha","model":null}).to_string(),
                None
            )
            .is_none(),
            "an equivalent retry is not refused"
        );
    }
}
