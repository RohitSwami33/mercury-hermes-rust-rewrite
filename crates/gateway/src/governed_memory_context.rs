//! Host side of the protected service's per-turn Context delivery protocol.
use super::*;
use mercury_engine::native_memory::{ContextHandoff, ContextProjection, MemoryTool};
use mercury_reliquary_plugin::{
    ContextHistory, GovernedClient, GovernedClientSession, GovernedContextId,
    GovernedContextOperation, GovernedRelTarget, MemoryContextDeliveryOutcome,
    MemoryContextProjection, MemoryDeliveryOperation,
};

pub(super) struct ProtectedContext {
    client: GovernedClient,
    session: Arc<GovernedClientSession>,
    id: GovernedContextId,
    history: ContextHistory,
    turn: String,
    pending: Option<MemoryDeliveryOperation>,
    exact_tools: bool,
}

impl ProtectedContext {
    pub(super) fn begin(
        client: GovernedClient,
        session: GovernedClientSession,
        target: GovernedRelTarget,
        conversation: &str,
        turn: &str,
        history: ContextHistory,
    ) -> Result<Self> {
        let id = client.begin_memory_context(&session, target, conversation.into(), turn.into())?;
        let mut context = Self {
            client,
            session: Arc::new(session),
            id,
            history,
            turn: turn.into(),
            pending: None,
            exact_tools: false,
        };
        for operation in context.history.confirmed_for_turn(turn)? {
            context.call::<MemoryContextDeliveryOutcome>(
                GovernedContextOperation::RestoreConfirmed {
                    stable_id: operation.stable_id.clone(),
                    payload_digest: operation.payload_digest,
                    operation,
                },
            )?;
        }
        context.refresh_exact_tools();
        Ok(context)
    }

    pub(super) fn call<T: serde::de::DeserializeOwned>(
        &self,
        operation: GovernedContextOperation,
    ) -> Result<T> {
        let result = self
            .client
            .memory_context(&self.session, self.id, operation)?;
        Ok(serde_json::from_value(result)?)
    }

    pub(super) fn retrieve(
        &self,
        question: String,
        package_ids: Vec<String>,
        admitted_ns: i64,
        calendar_zone: &str,
    ) -> Result<String> {
        self.call(GovernedContextOperation::Retrieve {
            question,
            earlier: self.history.confirmed_packages(package_ids)?,
            request_time_ns: admitted_ns,
            calendar_zone: calendar_zone.to_owned(),
        })
    }

    pub(super) fn projections(&self, ids: &[String]) -> Vec<ContextProjection> {
        ids.iter()
            .filter_map(|result_id| {
                let (item, delivered): (MemoryContextProjection, bool) = self
                    .call(GovernedContextOperation::Projection {
                        result_id: result_id.clone(),
                    })
                    .ok()?;
                Some(ContextProjection {
                    result_id: item.result_id,
                    content: item.content,
                    delivered,
                })
            })
            .collect()
    }

    pub(super) fn prepare(&mut self, items: &[ContextProjection]) -> Result<ContextHandoff> {
        let projections = items
            .iter()
            .map(|item| MemoryContextProjection {
                result_id: item.result_id.clone(),
                content: item.content.clone(),
            })
            .collect();
        let operation: MemoryDeliveryOperation =
            self.call(GovernedContextOperation::Prepare { projections })?;
        ensure!(
            operation.payload.starts_with(b"RLCTXD01") && operation.payload.len() > 40,
            "The protected service did not seal the Context receipt"
        );
        let id = operation.stable_id.clone();
        if let Err(error) = self.history.prepare(&self.turn, operation.clone(), items) {
            let _ = self.resolve(&operation, false);
            return Err(error);
        }
        self.pending = Some(operation);
        Ok(ContextHandoff {
            operation: id,
            tools: MemoryTool::context_tools(self.exact_tools),
        })
    }

    fn refresh_exact_tools(&mut self) {
        self.exact_tools = self
            .call(GovernedContextOperation::HasExactTools)
            .unwrap_or(false);
    }

    pub(super) fn has_exact_tools(&self) -> bool {
        self.exact_tools
    }

    pub(super) fn record_receipt(&self, id: &str, received: bool) -> Result<()> {
        self.history.complete(&self.turn, id, received)
    }

    pub(super) fn reconcile(&mut self) -> Result<()> {
        let Some(operation) = &self.pending else {
            return Ok(());
        };
        let Some(received) = self
            .history
            .provider_receipt(&self.turn, &operation.stable_id)?
        else {
            return Ok(());
        };
        let outcome = self.resolve(operation, received)?;
        if outcome != MemoryContextDeliveryOutcome::Pending {
            self.pending = None;
        }
        self.refresh_exact_tools();
        Ok(())
    }

    fn resolve(
        &self,
        operation: &MemoryDeliveryOperation,
        received: bool,
    ) -> Result<MemoryContextDeliveryOutcome> {
        self.call(GovernedContextOperation::Resolve {
            stable_id: operation.stable_id.clone(),
            payload_digest: operation.payload_digest,
            confirmed_consumption: received,
        })
    }
}

impl Drop for ProtectedContext {
    fn drop(&mut self) {
        // Drop can run on the engine's async executor.
        let client = self.client.clone();
        let session = self.session.clone();
        let id = self.id;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || {
                let _ = client.memory_context(&session, id, GovernedContextOperation::Close);
            });
        } else {
            let _ = client.memory_context(&session, id, GovernedContextOperation::Close);
        }
    }
}
