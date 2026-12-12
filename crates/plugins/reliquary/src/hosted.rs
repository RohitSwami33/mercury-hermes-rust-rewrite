//! Execute Reliquary Switchboard routes through Mercury's authenticated inference.

use super::switchboard::general_decision_route;
use anyhow::{Context, Result};
use mercury_engine::{
    inference::{CompletionInference, EmbeddingInference, InferenceTarget, ProviderRoute, StructuredTool},
};
use reliquary_memory::{
    ConfiguredRuntime, ConfiguredRuntimeError, EmbeddingEndpoint, EmbeddingEndpointError,
    EmbeddingNormalization, GeneralEndpoint, GeneralEndpointError, GeneralTool, HostedModelRoute,
    HostedSwitchboardConfig, ModelSlot, SwitchboardEmbeddingMode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::runtime::Handle;

/// Persist the non-secret identity of the selected embedding space.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct EmbeddingIdentity {
    pub(super) provider: String,
    model: String,
    dimensions: u32,
    input_type_handling: String,
    normalization: String,
}

// Reliquary invokes these endpoints from its workers or Mercury's blocking pool.
struct Completion {
    inference: CompletionInference,
    executor: Handle,
}

impl GeneralEndpoint for Completion {
    fn model(&self) -> &str {
        &self.inference.route().model
    }

    fn complete_json(
        &self,
        system: &str,
        user: &str,
        name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        self.executor
            .block_on(self.inference.complete_json(system, user, name, schema))
            .map_err(|_| {
                GeneralEndpointError::Failure("Mercury structured completion failed".into())
            })
    }
    fn complete_json_with_tool(
        &self,
        system: &str,
        user: &str,
        name: &str,
        schema: &Value,
        tool: GeneralTool<'_>,
        run: &mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
    ) -> Result<Value, GeneralEndpointError> {
        let tool = StructuredTool {
            name: tool.name,
            schema: tool.schema,
            max_results: tool.max_results,
            max_input_bytes: tool.max_input_bytes,
        };
        self.executor
            .block_on(self.inference.complete_json_with_tool(
                system,
                user,
                name,
                schema,
                tool,
                &mut |arguments| Ok(run(arguments)?),
            ))
            .map_err(|_| {
                GeneralEndpointError::Failure("Mercury structured tool completion failed".into())
            })
    }
}

#[test]
fn invalid_tool_limits_fail_without_invoking_the_callback() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let home = tempfile::tempdir().unwrap();
    let config = mercury_engine::Config {
        base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: "fixture".into(),
        ..Default::default()
    };
    let inference = runtime.block_on(CompletionInference::open(
        home.path(), &config, &InferenceTarget::Chat, None, None,
    )).unwrap();
    let endpoint = Completion { inference, executor: runtime.handle().clone() };
    let schema = serde_json::json!({"type":"object"});
    let tool = GeneralTool { name: "lookup", schema: &schema, max_results: 0, max_input_bytes: 1024 };
    let error = endpoint.complete_json_with_tool("system", "input", "result", &schema, tool,
        &mut |_| panic!("invalid tool must not run")).unwrap_err();
    assert!(matches!(error, GeneralEndpointError::Failure(message)
        if message == "Mercury structured tool completion failed"));
}

pub(super) struct GeneralDecisionCompletion {
    home: PathBuf,
    route: HostedModelRoute,
    endpoint: Arc<Completion>,
}

impl GeneralDecisionCompletion {
    pub(super) fn is_current(&self) -> bool {
        general_decision_route(&self.home).is_ok_and(|saved| saved.as_ref() == Some(&self.route))
            && self
                .route
                .endpoint
                .strip_prefix("endpoint:")
                .is_none_or(|id| {
                    self.endpoint
                        .inference
                        .matches_saved_endpoint(&self.home, id, self.route.model.as_deref())
                        .unwrap_or(false)
                })
    }

    fn check_route(&self) -> Result<(), GeneralEndpointError> {
        if self.is_current() {
            return Ok(());
        }
        Err(GeneralEndpointError::Failure(
            "The saved General Decision route changed".into(),
        ))
    }
}

impl GeneralEndpoint for GeneralDecisionCompletion {
    fn model(&self) -> &str {
        self.endpoint.model()
    }

    fn complete_json(
        &self,
        system: &str,
        user: &str,
        name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        self.check_route()?;
        let result = self.endpoint.complete_json(system, user, name, schema)?;
        self.check_route()?;
        Ok(result)
    }
}

struct Embedding {
    inference: EmbeddingInference,
    executor: Handle,
    normalization: EmbeddingNormalization,
}

impl EmbeddingEndpoint for Embedding {
    fn model(&self) -> Option<&str> {
        Some(&self.inference.route().model)
    }

    fn dimensions(&self) -> u32 {
        self.inference.dimensions()
    }

    fn normalization(&self) -> EmbeddingNormalization {
        self.normalization
    }

    fn supports_bounded_embedding(&self) -> bool {
        true
    }

    fn embed(
        &self,
        mode: SwitchboardEmbeddingMode,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        self.embed_bounded(mode, inputs, usize::MAX)
    }

    fn embed_bounded(
        &self,
        _: SwitchboardEmbeddingMode,
        inputs: &[String],
        max: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        let mut vectors = self
            .executor
            .block_on(self.inference.embed(inputs, max))
            .map_err(|_| {
                EmbeddingEndpointError::Failure("Mercury embedding request failed".into())
            })?;
        if self.normalization == EmbeddingNormalization::L2 {
            for vector in &mut vectors {
                let norm = vector
                    .iter()
                    .map(|value| f64::from(*value).powi(2))
                    .sum::<f64>()
                    .sqrt();
                if !norm.is_finite() || norm == 0.0 {
                    return Err(EmbeddingEndpointError::InvalidResponse(
                        "zero or non-finite embedding",
                    ));
                }
                for value in vector {
                    *value = (f64::from(*value) / norm) as f32;
                }
            }
        }
        Ok(vectors)
    }
}

pub(super) struct HostedRuntime {
    pub(super) runtime: ConfiguredRuntime,
    pub(super) embedding: EmbeddingIdentity,
    pub(super) decision: Option<Arc<GeneralDecisionCompletion>>,
}

pub(super) fn from_switchboard(
    home: &Path,
    chat: &ProviderRoute,
    config: &HostedSwitchboardConfig,
) -> Result<Option<HostedRuntime>> {
    let Some(route) = config.model(ModelSlot::Embedding) else {
        return Ok(None);
    };
    let settings = route
        .embedding
        .as_ref()
        .context("Missing Switchboard embedding settings")?;
    let executor = Handle::try_current().context("Mercury inference runtime is unavailable")?;
    let target = InferenceTarget::parse(&route.endpoint)?;
    let inference = executor.block_on(EmbeddingInference::open(
        home,
        &target,
        route.model.as_deref(),
        settings.dimensions,
    ))?;
    let resolved = inference.route();
    let metadata = EmbeddingIdentity {
        provider: resolved.provider.clone(),
        model: resolved.model.clone(),
        dimensions: inference.dimensions(),
        normalization: match settings.normalization {
            EmbeddingNormalization::None => "none",
            EmbeddingNormalization::L2 => "l2",
        }
        .into(),
        input_type_handling: "shared".into(),
    };
    let embedding = Arc::new(Embedding {
        inference,
        executor: executor.clone(),
        normalization: settings.normalization,
    });
    let mut completions = BTreeMap::new();
    for slot in ModelSlot::ALL {
        if slot == ModelSlot::Embedding {
            continue;
        }
        let Some(route) = config.model(slot) else {
            continue;
        };
        let key = (&route.endpoint, &route.model, &route.reasoning_effort);
        if let Entry::Vacant(binding) = completions.entry(key) {
            let target = InferenceTarget::parse(&route.endpoint)
                .with_context(|| format!("Invalid Mercury selection for {}", slot.object_key()))?;
            let inference = executor
                .block_on(CompletionInference::open_route(
                    home,
                    chat,
                    &target,
                    route.model.as_deref(),
                    route.reasoning_effort.as_deref(),
                ))
                .with_context(|| {
                    format!(
                        "Could not resolve Mercury inference for {}",
                        slot.object_key()
                    )
                })?;
            binding.insert(Arc::new(Completion {
                inference,
                executor: executor.clone(),
            }));
        }
    }
    let mut decision = None;
    let runtime = ConfiguredRuntime::hosted_switchboard(
        config,
        |slot, route| {
            let endpoint = completions
                .get(&(&route.endpoint, &route.model, &route.reasoning_effort))
                .cloned()
                .ok_or(ConfiguredRuntimeError::Setup {
                    route: slot.object_key(),
                })?;
            let provider = endpoint.inference.route().provider.clone();
            let endpoint: Arc<dyn GeneralEndpoint> = if slot == ModelSlot::GeneralDecision {
                let bound = Arc::new(GeneralDecisionCompletion {
                    home: home.to_owned(),
                    route: route.clone(),
                    endpoint,
                });
                decision = Some(bound.clone());
                bound
            } else {
                endpoint
            };
            Ok((provider, endpoint))
        },
        |_, _| Ok((metadata.provider.clone(), embedding.clone())),
    )?;
    Ok(Some(HostedRuntime {
        runtime,
        embedding: metadata,
        decision,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use serde_json::json;

    #[tokio::test]
    async fn hosted_completion_returns_the_local_tool_result_to_inference() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let app = Router::new().route("/v1/chat/completions", post(|Json(request): Json<Value>| async move {
                let messages = request["messages"].as_array().unwrap();
                let choice = if messages.len() == 2 {
                    assert_eq!(request["tools"][0]["function"]["name"], "measure");
                    json!({"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[
                        {"id":"measure-1","type":"function","function":{"name":"measure","arguments":"{\"text\":\"mercury\"}"}}
                    ]}})
                } else {
                    let tool = messages.last().unwrap();
                    assert_eq!(tool["tool_call_id"], "measure-1");
                    json!({"finish_reason":"stop","message":{"content":tool["content"]}})
                };
                Json(json!({"choices":[choice]}))
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let profile = tempfile::tempdir().unwrap();
        let config = mercury_engine::Config {
            base_url: format!("http://{address}/v1"),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let inference = CompletionInference::open(profile.path(), &config, &InferenceTarget::Chat, None, None)
            .await.unwrap();
        let endpoint = Completion { inference, executor: Handle::current() };
        let result = tokio::task::spawn_blocking(move || {
            let schema = json!({"type":"object"});
            let tool = GeneralTool { name: "measure", schema: &schema, max_results: 1, max_input_bytes: 4096 };
            let mut calls = 0;
            let result = endpoint.complete_json_with_tool("system", "input", "result", &schema, tool, &mut |args| {
                calls += 1;
                assert_eq!(args, json!({"text":"mercury"}));
                Ok(json!({"size":7}))
            }).unwrap();
            assert_eq!(calls, 1);
            result
        }).await.unwrap();
        assert_eq!(result, json!({"size":7}));
        server.abort();
    }
}
