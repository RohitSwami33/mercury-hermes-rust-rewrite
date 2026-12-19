//! Creation-request identity for `session.create` retries.
//!
//! A retry under a committed request identity must carry the same request.
//! When it does not, the refusal names the fields that changed -- never their
//! values: a value may be a credential or a private path, and the refusal is
//! both logged and framed to the client.

use mercury_engine::models::GenerationOptions;
use serde_json::Value;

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

/// Names of the fingerprint fields that differ, sorted and deduplicated.
///
/// `committed_model` is the model the stored creation actually resolved to. It
/// stands in for a saved request that omitted the model only when the retry
/// names one, so an unchanged omission still replays after the provider's
/// default moved, and naming the committed model replays while naming another
/// one conflicts. The retry is never resolved against the live default, and
/// without committed evidence a saved omission only matches another omission.
///
/// Absent and `null` are the same value for every field, and generation options
/// compare after a round trip through their own default (so `{}`, an omitted
/// object and the full serialized default are one request). Names only: a value
/// may be a credential or a private path, so none is ever read back out.
pub(super) fn changed_fields(saved: &str, retry: &str, committed_model: Option<&str>) -> Vec<String> {
    let (Ok(saved), Ok(retry)) = (
        serde_json::from_str::<Value>(saved),
        serde_json::from_str::<Value>(retry),
    ) else {
        return vec!["request".into()];
    };
    // A saved omission stands for the committed model only against a retry that
    // names one: two omissions are the same request whatever the default is now.
    let named = retry.get("model").is_some_and(|model| !model.is_null());
    let saved = normalized(saved, committed_model.filter(|_| named));
    let retry = normalized(retry, None);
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

fn normalized(mut request: Value, model: Option<&str>) -> Value {
    let Some(fields) = request.as_object_mut() else {
        return request;
    };
    for field in FIELDS.iter().filter(|field| **field != "generation_options") {
        if fields.get(*field).is_none_or(Value::is_null) {
            fields.insert((*field).into(), Value::Null);
        }
    }
    if let Some(model) = model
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

    fn committed(saved: Value, retry: Value, model: &str) -> Vec<String> {
        changed_fields(&saved.to_string(), &retry.to_string(), Some(model))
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
    fn a_saved_omission_uses_the_committed_model_while_a_retry_omission_stays_an_omission() {
        let omitted = json!({"title":"Alpha","source":"gui"});
        let model_a = json!({"title":"Alpha","source":"gui","model":"model-a"});
        let model_b = json!({"title":"Alpha","source":"gui","model":"model-b"});
        // An unchanged omission replays even after the provider's default moved.
        assert_eq!(committed(omitted.clone(), omitted.clone(), "model-a"), Vec::<String>::new());
        // The committed model is the evidence: naming it replays, another one conflicts.
        assert_eq!(committed(omitted.clone(), model_a.clone(), "model-a"), Vec::<String>::new());
        assert_eq!(committed(omitted.clone(), model_b, "model-a"), ["model"]);
        // Without committed evidence an omission only matches an omission.
        assert_eq!(fields(omitted.clone(), model_a.clone()), ["model"]);
        // An explicit saved model is compared as itself, not re-read through a live default.
        assert_eq!(committed(model_a, omitted, "model-b"), ["model"]);
    }

    #[test]
    fn an_unreadable_or_unknown_difference_falls_back_to_request() {
        assert_eq!(changed_fields("not json", "{}", None), ["request"]);
        assert_eq!(fields(json!({"title":"Alpha"}), json!({"title":"Alpha","future_field":1})), ["request"]);
    }
}
