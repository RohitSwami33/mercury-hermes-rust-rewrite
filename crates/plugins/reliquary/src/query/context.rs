//! Reliquary's native turn adapter for the engine's confirmed model handoff.

use super::{GatewayMemoryQuery, QUERY_SLOTS};
use crate::memory::{ensure_directory, read_state, regular_file, save_state};
use anyhow::{Context, Result, ensure};
use mercury_engine::{
    inference::ProviderRoute,
    native_memory::{
        ContextHandoff, ContextProjection, MemoryRequest, MemorySelection, MemoryTool,
    },
};
use reliquary_memory::{
    EarlierMemoryContextPackage, MemoryContextClock, MemoryContextDeliveryOutcome,
    MemoryContextFollowUp, MemoryContextProjection, MemoryContextTurn, MemoryDeliveryOperation,
    MemoryDeliveryStatus, RelDependencyScope,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct ContextHistory(PathBuf);

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Confirmed,
    Rejected,
}

#[derive(Serialize, Deserialize)]
struct OperationRecord {
    turn: String,
    operation: MemoryDeliveryOperation,
    status: Status,
}

impl ContextHistory {
    pub fn new(root: PathBuf) -> Self {
        Self(root)
    }

    fn path(&self, kind: &str, key: &str) -> PathBuf {
        self.0.join(kind).join(key)
    }

    fn read(&self, id: &str) -> Result<Option<OperationRecord>> {
        ensure!(valid_operation(id), "Invalid Context operation");
        regular_file(&self.path("operations", id))?
            .map(read_state)
            .transpose()
    }

    pub(crate) fn status(&self, id: &str) -> Result<MemoryDeliveryStatus, String> {
        let record = self
            .read(id)
            .map_err(|_| "Context delivery history unavailable".to_owned())?;
        match record {
            None => Ok(MemoryDeliveryStatus::NotFound),
            Some(record) if record.operation.stable_id == id => Ok(match record.status {
                Status::Pending => MemoryDeliveryStatus::Pending,
                Status::Confirmed => MemoryDeliveryStatus::Confirmed(record.operation),
                Status::Rejected => MemoryDeliveryStatus::Rejected,
            }),
            Some(_) => Err("Context delivery history identity mismatch".into()),
        }
    }

    fn records(&self, turn: &str) -> Result<Vec<OperationRecord>> {
        let entries = match fs::read_dir(self.path("turns", &turn_key(turn))) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut records = Vec::new();
        for entry in entries {
            let id = entry?.file_name().to_string_lossy().into_owned();
            if valid_operation(&id)
                && let Some(record) = self.read(&id)?.filter(|record| record.turn == turn)
            {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Recover confirmed native model receipts for this exact receiving turn.
    pub fn confirmed_for_turn(&self, turn: &str) -> Result<Vec<MemoryDeliveryOperation>> {
        Ok(self
            .records(turn)?
            .into_iter()
            .filter(|record| record.status == Status::Confirmed)
            .map(|record| record.operation)
            .collect())
    }

    /// Recover a known provider outcome after an interrupted service acknowledgment.
    pub fn provider_receipt(&self, turn: &str, id: &str) -> Result<Option<bool>> {
        let record = self.read(id)?.filter(|record| record.turn == turn);
        Ok(record.and_then(|record| match record.status {
            Status::Pending => None,
            Status::Confirmed => Some(true),
            Status::Rejected => Some(false),
        }))
    }

    /// Resolve package IDs only through the local receiving host's confirmed receipts.
    pub fn confirmed_packages(
        &self,
        package_ids: Vec<String>,
    ) -> Result<Vec<(EarlierMemoryContextPackage, MemoryDeliveryOperation)>> {
        let mut packages = Vec::new();
        for id in package_ids {
            let locator = self.earlier(id);
            if valid_operation(&locator.delivery_id)
                && let Some(record) = self.read(&locator.delivery_id)?
                && record.status == Status::Confirmed
                && record.operation.stable_id == locator.delivery_id
            {
                packages.push((locator, record.operation));
            }
        }
        Ok(packages)
    }

    fn earlier(&self, package_id: String) -> EarlierMemoryContextPackage {
        let delivery_id =
            if package_id.len() == 32 && package_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                regular_file(&self.path("results", &package_id))
                    .ok()
                    .flatten()
                    .and_then(|file| read_state::<String>(file).ok())
                    .filter(|id| valid_operation(id))
            } else {
                None
            }
            .unwrap_or_default();
        EarlierMemoryContextPackage {
            package_id,
            delivery_id,
        }
    }

    pub fn prepare(
        &self,
        turn: &str,
        operation: MemoryDeliveryOperation,
        projections: &[ContextProjection],
    ) -> Result<()> {
        let id = &operation.stable_id;
        let prior = self.read(id)?;
        ensure!(
            prior.as_ref().is_none_or(|record| record.turn == turn
                && record.operation == operation
                && record.status != Status::Confirmed),
            "Conflicting Context delivery"
        );
        ensure_directory(&self.0)?;
        for path in ["operations", "results", "turns"] {
            ensure_directory(&self.0.join(path))?;
        }
        ensure_directory(&self.path("turns", &turn_key(turn)))?;
        save_state(&self.path("turns", &turn_key(turn)).join(id), id, true)?;
        for projection in projections {
            save_state(&self.path("results", &projection.result_id), id, true)?;
        }
        if !prior.is_some_and(|record| record.status == Status::Pending) {
            let path = self.path("operations", id);
            let record = OperationRecord {
                turn: turn.to_owned(),
                operation,
                status: Status::Pending,
            };
            save_state(&path, &record, true)?;
        }
        Ok(())
    }

    pub fn complete(&self, turn: &str, id: &str, received: bool) -> Result<()> {
        let mut record = self.read(id)?.context("Unknown Context delivery")?;
        let status = if received {
            Status::Confirmed
        } else {
            Status::Rejected
        };
        ensure!(
            record.turn == turn && (record.status == Status::Pending || record.status == status),
            "Conflicting Context delivery status"
        );
        if record.status == Status::Pending {
            record.status = status;
            save_state(&self.path("operations", id), &record, true)?;
        }
        Ok(())
    }
}

pub(super) struct ContextState {
    core: MemoryContextTurn,
    pending: Option<String>,
}

impl GatewayMemoryQuery {
    fn with_context<T>(&self, run: impl FnOnce(&mut ContextState) -> Result<T>) -> Result<T> {
        self.check_session()?;
        let mut state = self
            .context
            .lock()
            .map_err(|_| anyhow::anyhow!("Context turn lock unavailable"))?;
        if state.is_none() {
            let (owner, instance) = self.memory.route(&self.binding)?;
            let phy = Some(self.memory.recall.clone());
            let mut core = match self.memory.knowledge_scope(Some(&self.binding)) {
                RelDependencyScope::All => instance.begin_memory_context_turn(
                    Some(owner),
                    phy,
                    &self.turn.session_id,
                    &self.turn.admission_id,
                )?,
                scope => instance.begin_memory_context_turn_with_dependencies(
                    owner,
                    phy,
                    &self.turn.session_id,
                    &self.turn.admission_id,
                    scope,
                )?,
            };
            let mut pending = None;
            for record in self
                .memory
                .context_history
                .records(&self.turn.admission_id)?
            {
                let id = record.operation.stable_id;
                match record.status {
                    Status::Confirmed => {
                        core.resolve_delivery(&id, &self.memory.context_router)?;
                    }
                    Status::Pending => pending = Some(id),
                    Status::Rejected => {}
                }
            }
            *state = Some(ContextState { core, pending });
        }
        let state = state.as_mut().expect("Context state initialized");
        if let Some(id) = state.pending.clone()
            && matches!(self.memory.context_history.read(&id)?, Some(record) if record.status != Status::Pending)
        {
            state
                .core
                .resolve_delivery(&id, &self.memory.context_router)?;
            state.pending = None;
        }
        let result = run(state)?;
        self.check_session()?;
        Ok(result)
    }

    pub(super) fn context_tools(&self) -> Vec<MemoryTool> {
        let exact = self.context.try_lock().is_ok_and(|state| {
            state
                .as_ref()
                .is_some_and(|state| state.core.has_exact_tools())
        });
        MemoryTool::context_tools(exact)
    }

    pub(super) fn invoke_context(
        &self,
        request: MemoryRequest,
        route: &ProviderRoute,
    ) -> Result<MemorySelection> {
        let deadline = Instant::now() + Duration::from_secs(58);
        let id = self.with_context(|state| match request {
            MemoryRequest::Context {
                question,
                earlier_packages,
            } => {
                let _permit = QUERY_SLOTS
                    .try_acquire()
                    .context("Memory query capacity reached")?;
                let (owner, instance) = self.memory.route(&self.binding)?;
                let runtime = self
                    .memory
                    .runtime_on_route(owner, instance, route)?
                    .context("Missing memory model route")?;
                let earlier = earlier_packages
                    .into_iter()
                    .map(|id| self.memory.context_history.earlier(id))
                    .collect::<Vec<_>>();
                let clock = MemoryContextClock {
                    request_time_ns: self.turn.admitted_ns,
                    calendar_zone: &self.turn.calendar_zone,
                };
                Ok(state.core.retrieve(
                    &question,
                    &earlier,
                    clock,
                    &runtime,
                    &self.memory.context_router,
                    || Instant::now() < deadline,
                )?)
            }
            MemoryRequest::ArchiveRead { reference } => Ok(state
                .core
                .exact(MemoryContextFollowUp::Archive, &reference)?),
            MemoryRequest::EchoRead { reference } => {
                Ok(state.core.exact(MemoryContextFollowUp::Echo, &reference)?)
            }
            MemoryRequest::MemoryRead { reference } => Ok(state
                .core
                .exact(MemoryContextFollowUp::Memory, &reference)?),
            MemoryRequest::ContextTraverse { reference } => Ok(state
                .core
                .exact(MemoryContextFollowUp::Traverse, &reference)?),
            _ => anyhow::bail!("General memory queries use memory_context_retrieval"),
        })?;
        Ok(MemorySelection::Context { result_id: id })
    }

    pub(super) fn availability_notice(
        &self,
        prompt: &str,
        route: &ProviderRoute,
    ) -> Result<Option<String>> {
        let _permit = QUERY_SLOTS
            .try_acquire()
            .context("Memory query capacity reached")?;
        self.check_session()?;
        let (owner, instance) = self.memory.route(&self.binding)?;
        let runtime = self
            .memory
            .runtime_on_route(owner, instance, route)?
            .context("Missing memory model route")?;
        let notice = self
            .memory
            .notice_instance
            .memory_context_availability_notice(
                owner,
                self.memory.recall.clone(),
                &self.memory.notice_rel_labels,
                &self.turn.admission_id,
                prompt,
                &runtime,
            )?;
        self.check_session()?;
        Ok(notice)
    }

    pub(super) fn materialize_context(&self, ids: &[String]) -> Result<Vec<ContextProjection>> {
        self.with_context(|state| {
            Ok(ids
                .iter()
                .filter_map(|id| {
                    let projection = state.core.projection(id).ok()?;
                    Some(ContextProjection {
                        delivered: state.core.already_delivered(id),
                        result_id: projection.result_id,
                        content: projection.content,
                    })
                })
                .collect())
        })
    }

    pub(super) fn prepare_handoff(
        &self,
        projections: &[ContextProjection],
    ) -> Result<ContextHandoff> {
        self.with_context(|state| {
            let attached = projections
                .iter()
                .map(|item| MemoryContextProjection {
                    result_id: item.result_id.clone(),
                    content: item.content.clone(),
                })
                .collect::<Vec<_>>();
            let delivery = state
                .core
                .prepare_delivery(&attached, &self.memory.context_router)?;
            let operation = delivery.operation.stable_id.clone();
            ensure!(
                state
                    .pending
                    .as_ref()
                    .is_none_or(|pending| pending == &operation),
                "Previous Context delivery requires reconciliation"
            );
            self.memory.context_history.prepare(
                &self.turn.admission_id,
                delivery.operation,
                projections,
            )?;
            state.pending = Some(operation.clone());
            Ok(ContextHandoff {
                operation,
                tools: MemoryTool::context_tools(
                    delivery.opens_exact_tools || state.core.has_exact_tools(),
                ),
            })
        })
    }

    pub(super) fn complete_handoff(&self, operation: &str, received: bool) -> Result<()> {
        self.memory
            .context_history
            .complete(&self.turn.admission_id, operation, received)?;
        self.with_context(|state| {
            let resolution = state
                .core
                .resolve_delivery(operation, &self.memory.context_router)?;
            if !matches!(resolution, MemoryContextDeliveryOutcome::Pending) {
                state.pending = None;
            }
            Ok(())
        })
    }
}

fn valid_operation(id: &str) -> bool {
    id.strip_prefix("agentic-use-")
        .is_some_and(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn turn_key(turn: &str) -> String {
    blake3::hash(turn.as_bytes()).to_hex().to_string()
}
