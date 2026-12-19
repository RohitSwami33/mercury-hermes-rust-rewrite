//! Wordings that say the endpoint does not serve the requested model.
//!
//! Several OpenAI-compatible servers (llama.cpp's router among them) answer a 400 whose text puts
//! the requested id between "model" and "not found" (`model 'Foo-Q4_K_M' not found`). No plain
//! phrase matches that, so the reply was treated as a malformed request instead of a missing model.
//! The classifier and the fallback path read the same matcher so they cannot drift apart.

use regex::Regex;
use std::sync::OnceLock;

/// Plain phrases that name a model the endpoint does not have. A 404 from OpenRouter with no
/// endpoint supporting tool use, and a retired :free route, are model-level too: the slug is dead
/// for every credential, so the turn belongs on another route rather than in a retry loop.
const PHRASES: &[&str] = &[
    "is not a valid model",
    "invalid model id",
    "invalid model name",
    "model not found",
    "model_not_found",
    "model does not exist",
    "no such model",
    "unknown model",
    "unsupported model",
    "no endpoints found that support tool use",
    "openrouter catalog",
    "is no longer free",
];

/// A quoted id after the word "model", optionally "was" before "not found". Anchored this way so
/// `tool 'x' not found` stays a request-shape error.
fn quoted() -> &'static Regex {
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    QUOTED.get_or_init(|| {
        Regex::new(r#"\bmodel\s+['"`][^'"`]+['"`]\s+(?:(?:is|was)\s+)?(?:not\s+found|does\s+not\s+exist|unavailable)"#).expect("missing-model pattern")
    })
}

/// True when a provider's error text says the endpoint does not have the requested model.
pub(super) fn names_missing_model(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    !text.is_empty() && !text.contains("model parameter")
        && (PHRASES.iter().any(|phrase| text.contains(phrase)) || quoted().is_match(&text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{FailureKind, ProviderFailure, classify_failure, can_fallback};
    use reqwest::StatusCode;
    use serde_json::json;

    #[test]
    fn structured_model_errors_and_request_shape_errors_take_distinct_routes() {
        use crate::provider::provider_error;
        for (status, code, message, expected, fallback) in [
            (400, "invalid_request_error", "Tool 'x' does not exist", FailureKind::Rejection, false),
            (400, "unsupported_parameter", "Invalid model parameter: temperature", FailureKind::Rejection, false),
            (400, "unsupported_parameter", "Unsupported model parameter: temperature", FailureKind::Rejection, false),
            (400, "unknown_parameter", "Unknown model parameter: top_p", FailureKind::Rejection, false),
            (400, "", "Unsupported model parameter: temperature", FailureKind::Rejection, false),
            (400, "", "Unknown model parameter: top_p", FailureKind::Rejection, false),
            (400, "unsupported_parameter", "model not found", FailureKind::Rejection, false),
            (400, "unknown_parameter", "model not found", FailureKind::Rejection, false),
            (404, "model_not_found", "This deployment is unavailable", FailureKind::ModelNotFound, true),
            (400, "invalid_request_error", "Unsupported model: retired", FailureKind::ModelNotFound, true),
            (400, "invalid_request_error", "Unknown model 'retired'", FailureKind::ModelNotFound, true),
            (400, "authentication_error", "Invalid access token: model 'retired' does not exist", FailureKind::Authentication, true),
        ] {
            let error = provider_error(&json!({"status":status,"error":{"code":code,"message":message}}));
            assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, expected, "{message}");
            assert_eq!(can_fallback(&error), fallback, "{message}");
        }
        assert!(names_missing_model("Model 'retired' does not exist"));
        assert!(names_missing_model("Model 'retired' is unavailable"));
        assert!(names_missing_model("Invalid model name: retired"));
        assert!(!names_missing_model("Unsupported model parameter: temperature"));
        assert!(!names_missing_model("Unknown model parameter: top_p"));
        assert_eq!(kind(StatusCode::BAD_REQUEST, "invalid api key: the provided key does not exist"), FailureKind::Authentication);
    }

    fn kind(status: StatusCode, message: &str) -> FailureKind {
        classify_failure(Some(status), &json!({"error": {"message": message}}), message, true)
    }

    #[test]
    fn a_quoted_model_id_between_model_and_not_found_is_a_missing_model() {
        assert!(names_missing_model("model 'Foo-Q4_K_M' not found"));
        assert!(names_missing_model("Model \"mercury-3\" was not found"));
        assert!(names_missing_model("model `deepseek-r1` not found"));
        assert!(!names_missing_model("tool 'Foo-Q4_K_M' not found"));
        assert!(!names_missing_model(""));
    }

    #[test]
    fn llama_routers_400_names_the_missing_model_instead_of_a_malformed_request() {
        let message = "model 'Foo-Q4_K_M' not found";
        assert_eq!(kind(StatusCode::BAD_REQUEST, message), FailureKind::ModelNotFound);
        // The router also types the body `invalid_request_error`; the missing-model verdict wins.
        let body = json!({"error": {"type": "invalid_request_error", "message": message}});
        assert_eq!(classify_failure(Some(StatusCode::BAD_REQUEST), &body, message, true), FailureKind::ModelNotFound);
        assert_eq!(kind(StatusCode::NOT_FOUND, "model not found"), FailureKind::ModelNotFound);
    }

    #[test]
    fn a_request_shape_error_still_lets_command_code_reresolve_its_wire() {
        let unsupported = kind(StatusCode::BAD_REQUEST, "model 'deepseek/deepseek-v4.1-flash' not found");
        assert_eq!(unsupported, FailureKind::ModelNotFound);
        assert!(matches!(unsupported, FailureKind::Rejection | FailureKind::ModelNotFound));
        assert_eq!(kind(StatusCode::BAD_REQUEST, "tool 'x' not found"), FailureKind::Rejection);
        assert_eq!(kind(StatusCode::BAD_REQUEST, "invalid temperature value"), FailureKind::Rejection);
    }

    #[test]
    fn a_missing_model_moves_the_turn_to_the_next_route() {
        let failure: anyhow::Error =
            ProviderFailure::new(FailureKind::ModelNotFound, "model not found").into();
        assert!(can_fallback(&failure));
        assert_eq!(failure.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::ModelNotFound);
    }
}
