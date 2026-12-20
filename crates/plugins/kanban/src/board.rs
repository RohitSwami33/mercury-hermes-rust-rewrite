use super::evidence::{Requirement, Review};
use anyhow::{Context, Result, bail, ensure};
use mercury_gateway_core::stock_plugins::{WorkerAction, WorkerJob, WorkerReport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Verification {
    task_id: String,
    run_id: u64,
}

#[derive(PartialEq)]
pub(super) struct Snapshot {
    pub requirement: Requirement,
    key: String,
    previous: Option<Review>,
}

pub(super) fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "Use a short alphanumeric identifier with dashes or underscores"
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Setup {
    lanes: BTreeMap<String, usize>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Spec {
    task_id: String,
    title: String,
    lane: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    attachments: BTreeMap<String, String>,
    check: Option<Requirement>,
    model: Option<String>,
    provider: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pick {
    worker: String,
    request_id: String,
    lane: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ticket {
    task_id: String,
    run_id: u64,
    claim_lock: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Retry {
    task_id: String,
    run_id: u64,
    model: Option<String>,
    provider: Option<String>,
}

pub(super) enum Command {
    Setup(Setup),
    Add(Spec),
    List,
    Claim(Pick),
    Run(Ticket),
    Cancel(Ticket),
    Retry(Retry),
}

impl Command {
    pub(super) fn parse(method: &str, request: Value) -> Result<Self> {
        Ok(match method {
            "kanban.board.create" => Self::Setup(serde_json::from_value(request)?),
            "kanban.card.create" => Self::Add(serde_json::from_value(request)?),
            "kanban.list" if request == json!({}) => Self::List,
            "kanban.claim" => Self::Claim(serde_json::from_value(request)?),
            "kanban.run" => Self::Run(serde_json::from_value(request)?),
            "kanban.cancel" => Self::Cancel(serde_json::from_value(request)?),
            "kanban.retry" => Self::Retry(serde_json::from_value(request)?),
            _ => bail!("Unknown Kanban command or unexpected fields"),
        })
    }

    pub(super) fn new_board(&self, name: &str, profile: &str) -> Result<Option<Board>> {
        let Self::Setup(config) = self else {
            return Ok(None);
        };
        ensure!(
            (1..=16).contains(&config.lanes.len()),
            "Supply one to sixteen lanes"
        );
        for (lane, capacity) in &config.lanes {
            validate_name(lane)?;
            ensure!((1..=32).contains(capacity), "Lane capacity must be 1 to 32");
        }
        Ok(Some(Board {
            name: name.into(),
            profile: profile.into(),
            lanes: config.lanes.clone(),
            cards: Vec::new(),
            issued: BTreeMap::new(),
            events: VecDeque::new(),
            sequence: 0,
        }))
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Ready,
    Claimed,
    Dispatching,
    Running,
    Uncertain,
    AwaitingCheck,
    Done,
    Cancelled,
    Failed,
    Blocked,
}

impl Phase {
    fn occupied(self) -> bool {
        matches!(
            self,
            Self::Claimed | Self::Dispatching | Self::Running | Self::Uncertain
        )
    }

    fn can_retry(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled | Self::Blocked)
    }
}

#[derive(Serialize, Deserialize)]
struct Claim {
    run_id: u64,
    worker: String,
    claim_lock: String,
    key: String,
    session: Option<String>,
    receipt: Option<Value>,
}

#[derive(Serialize, Deserialize)]
struct Card {
    spec: Spec,
    phase: Phase,
    claim: Option<Claim>,
    recovery: Option<String>,
    evidence: Option<Review>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Board {
    pub(super) profile: String,
    pub(super) name: String,
    lanes: BTreeMap<String, usize>,
    cards: Vec<Card>,
    issued: BTreeMap<String, u64>,
    events: VecDeque<Value>,
    sequence: u64,
}

fn validate_route(model: &Option<String>, provider: &Option<String>) -> Result<()> {
    for field in model.iter().chain(provider) {
        ensure!(
            !field.trim().is_empty() && field.len() <= 256 && !field.chars().any(char::is_control),
            "Invalid model or provider"
        );
    }
    Ok(())
}

impl Spec {
    fn validate(&self) -> Result<()> {
        validate_name(&self.task_id)?;
        validate_route(&self.model, &self.provider)?;
        if let Some(check) = &self.check {
            check.validate()?;
        }
        ensure!(
            !self.title.trim().is_empty() && self.title.chars().count() <= 160,
            "Enter a title of 1 to 160 characters"
        );
        ensure!(
            self.attachments.len() <= 8 && self.dependencies.len() <= 32,
            "Too many attachments or dependencies"
        );
        for name in self.attachments.keys() {
            ensure!(
                name.len() <= 128
                    && !name.trim().is_empty()
                    && !name.contains(['/', '\\'])
                    && !name.chars().any(char::is_control),
                "Supply a display name for each text attachment"
            );
        }
        ensure!(
            self.prompt().len() <= 64 * 1024,
            "The card and text attachments exceed 64 KiB"
        );
        Ok(())
    }

    fn prompt(&self) -> String {
        let mut text = format!(
            "work kanban task {}\n\n{}\n{}",
            self.task_id, self.title, self.body
        );
        for (name, contents) in &self.attachments {
            text.push_str(&format!("\n\nAttachment {name}\n{contents}"));
        }
        text
    }
}

impl Board {
    pub(super) fn handle(&mut self, request: Command) -> Result<WorkerAction> {
        let reply = match request {
            Command::Setup(config) => {
                ensure!(
                    config.lanes == self.lanes,
                    "Board already exists with different lanes"
                );
                self.snapshot()
            }
            Command::Add(spec) => self.add(spec)?,
            Command::List => self.snapshot(),
            Command::Claim(pick) => self.claim(pick)?,
            Command::Run(ticket) => return self.dispatch(ticket, false),
            Command::Cancel(ticket) => return self.dispatch(ticket, true),
            Command::Retry(retry) => self.retry(retry)?,
        };
        Ok(WorkerAction::Reply(reply))
    }

    pub(super) fn verification(&self, request: &Verification) -> Result<Snapshot> {
        let card = &self.cards[self.index(&request.task_id)?];
        let claim = card.claim.as_ref().context("No claimed run")?;
        ensure!(
            card.phase == Phase::AwaitingCheck && claim.run_id == request.run_id,
            "This run is not awaiting verification"
        );
        Ok(Snapshot {
            requirement: card
                .spec
                .check
                .clone()
                .context("Missing check requirement")?,
            key: claim.key.clone(),
            previous: card.evidence.clone(),
        })
    }

    pub(super) fn apply(
        &mut self,
        request: &Verification,
        snapshot: Snapshot,
        review: Result<Review>,
    ) -> Result<Value> {
        ensure!(
            self.verification(request)? == snapshot,
            "Check evidence changed during verification"
        );
        let i = self.index(&request.task_id)?;
        let card = &mut self.cards[i];
        if let Ok(report) = review {
            card.recovery = report.recovery.clone();
            if card.recovery.is_none() {
                card.phase = Phase::Done
            }
            card.evidence = Some(report);
        } else {
            card.recovery =
                Some("Check integration unavailable or PR changed. Retry kanban.verify".into());
        }
        Ok(self.changed(i))
    }

    fn index(&self, task_id: &str) -> Result<usize> {
        self.cards
            .iter()
            .position(|card| card.spec.task_id == task_id)
            .context("Unknown card")
    }

    fn view(&self, i: usize) -> Value {
        let card = &self.cards[i];
        let claim = card.claim.as_ref();
        json!({"board":self.name,"profile":self.profile,"card":card.spec,
            "state":card.phase,"recovery":card.recovery,"evidence":card.evidence,
            "run_id":claim.map(|c| c.run_id),"worker":claim.map(|c| &c.worker),
            "session_id":claim.and_then(|c| c.session.as_ref()),
            "receipt":claim.and_then(|c| c.receipt.as_ref())})
    }

    fn snapshot(&self) -> Value {
        let cards: Vec<_> = (0..self.cards.len()).map(|i| self.view(i)).collect();
        json!({"profile":self.profile,"board":self.name,"lanes":self.lanes,"cards":cards,"events":self.events})
    }

    fn changed(&mut self, index: usize) -> Value {
        self.sequence += 1;
        let card = &self.cards[index];
        self.events.push_back(json!({"sequence":self.sequence,"task_id":card.spec.task_id,
            "run_id":card.claim.as_ref().map(|c| c.run_id),"state":card.phase,"recovery":card.recovery,
            "worker":card.claim.as_ref().map(|c| &c.worker),
            "session_id":card.claim.as_ref().and_then(|c| c.session.as_ref()),
            "admission_id":card.claim.as_ref().and_then(|c| c.receipt.as_ref()).map(|r| &r["admission_id"])}));
        if self.events.len() > 512 {
            self.events.pop_front();
        }
        self.view(index)
    }

    fn add(&mut self, spec: Spec) -> Result<Value> {
        spec.validate()?;
        if let Ok(i) = self.index(&spec.task_id) {
            ensure!(self.cards[i].spec == spec, "Card id already used");
            return Ok(self.view(i));
        }
        // Leave room for claims, audit events, bounded worker results and
        // verification data even if every remaining card finishes together.
        ensure!(
            self.cards.len() < 256 && serde_json::to_vec(self)?.len() < 6 * 1024 * 1024,
            "Board is full"
        );
        ensure!(self.lanes.contains_key(&spec.lane), "Unknown lane");
        // Dependencies always point to older cards. A cycle cannot be introduced.
        for dependency in &spec.dependencies {
            self.index(dependency)
                .context("A dependency must exist on this board")?;
        }
        self.cards.push(Card {
            spec,
            phase: Phase::Ready,
            claim: None,
            recovery: None,
            evidence: None,
        });
        Ok(self.changed(self.cards.len() - 1))
    }

    fn ticket(&self, index: usize) -> Value {
        let card = &self.cards[index];
        let claim = card.claim.as_ref().expect("claimed card");
        json!({"profile":self.profile,"board":self.name,"worker":claim.worker,"lane":card.spec.lane,
          "claim":{"task_id":card.spec.task_id,"run_id":claim.run_id,"claim_lock":claim.claim_lock}})
    }

    fn claim(&mut self, pick: Pick) -> Result<Value> {
        validate_name(&pick.request_id)?;
        validate_name(&pick.worker)?;
        let limit = self.lanes.get(&pick.lane).context("Unknown lane")?;
        if let Some(run) = self.issued.get(&pick.request_id) {
            let i = self
                .cards
                .iter()
                .position(|card| {
                    card.claim
                        .as_ref()
                        .is_some_and(|claim| claim.run_id == *run)
                })
                .context("This claim was superseded")?;
            let card = &self.cards[i];
            ensure!(
                card.spec.lane == pick.lane
                    && card
                        .claim
                        .as_ref()
                        .is_some_and(|claim| claim.worker == pick.worker),
                "Claim request belongs to a different worker or lane"
            );
            return Ok(self.ticket(i));
        }
        let none = json!({"board":self.name,"profile":self.profile,"claim":null});
        let active = self
            .cards
            .iter()
            .filter(|card| card.spec.lane == pick.lane && card.phase.occupied())
            .count();
        if active >= *limit {
            return Ok(none);
        }
        let Some(index) = self.cards.iter().position(|card| {
            card.spec.lane == pick.lane
                && card.phase == Phase::Ready
                && card.spec.dependencies.iter().all(|id| {
                    self.index(id)
                        .is_ok_and(|i| self.cards[i].phase == Phase::Done)
                })
        }) else {
            return Ok(none);
        };
        ensure!(self.issued.len() < 4096, "Claim history limit reached");
        let run_id = self.issued.len() as u64 + 1;
        self.issued.insert(pick.request_id, run_id);
        self.cards[index].claim = Some(Claim {
            run_id,
            worker: pick.worker,
            claim_lock: Uuid::new_v4().to_string(),
            key: format!("kanban:{}:{}", self.name, Uuid::new_v4()),
            session: None,
            receipt: None,
        });
        self.cards[index].phase = Phase::Claimed;
        self.changed(index);
        Ok(self.ticket(index))
    }

    fn dispatch(&mut self, ticket: Ticket, cancel: bool) -> Result<WorkerAction> {
        let i = self.index(&ticket.task_id)?;
        let card = &mut self.cards[i];
        let claim = card.claim.as_ref().context("Card is not claimed")?;
        ensure!(
            ticket.run_id == claim.run_id && ticket.claim_lock == claim.claim_lock,
            "Stale claim"
        );
        if !card.phase.occupied() {
            return Ok(WorkerAction::Reply(self.view(i)));
        }
        if cancel && claim.session.is_none() {
            card.phase = Phase::Cancelled;
            card.recovery = None;
            return Ok(WorkerAction::Reply(self.changed(i)));
        }
        Ok(WorkerAction::Dispatch(WorkerJob {
            key: claim.key.clone(),
            title: format!("Kanban · {}", card.spec.title),
            prompt: card.spec.prompt(),
            provider: card.spec.provider.clone(),
            model: card.spec.model.clone(),
            session: claim.session.clone(),
            cancel,
        }))
    }

    fn retry(&mut self, retry: Retry) -> Result<Value> {
        let i = self.index(&retry.task_id)?;
        let card = &mut self.cards[i];
        ensure!(
            card.phase.can_retry(),
            "Retry requires a failed, cancelled or blocked card"
        );
        ensure!(
            card.claim
                .as_ref()
                .is_some_and(|claim| claim.run_id == retry.run_id),
            "Stale retry"
        );
        validate_route(&retry.model, &retry.provider)?;
        if retry.model.is_some() {
            card.spec.model = retry.model;
        }
        if retry.provider.is_some() {
            card.spec.provider = retry.provider;
        }
        card.phase = Phase::Ready;
        card.recovery = None;
        card.claim = None;
        Ok(self.changed(i))
    }

    fn find_key(&self, key: &str) -> Option<usize> {
        self.cards
            .iter()
            .position(|card| card.claim.as_ref().is_some_and(|claim| claim.key == key))
    }

    pub(super) fn pending(&self) -> Vec<(String, String)> {
        self.cards
            .iter()
            .filter(|card| card.phase.occupied())
            .filter_map(|card| {
                let claim = card.claim.as_ref()?;
                Some((claim.key.clone(), claim.session.clone()?))
            })
            .collect()
    }

    pub(super) fn bind(&mut self, key: &str, session: &str) -> Result<bool> {
        ensure!(!session.is_empty(), "Empty worker session");
        let Some(i) = self.find_key(key) else {
            return Ok(false);
        };
        let card = &mut self.cards[i];
        if card.phase != Phase::Claimed {
            return Ok(false);
        }
        let claim = card.claim.as_mut().context("Missing worker claim")?;
        if claim.session.is_some() {
            return Ok(false);
        }
        claim.session = Some(session.to_owned());
        card.phase = Phase::Dispatching;
        card.recovery = None;
        self.changed(i);
        Ok(true)
    }

    pub(super) fn record(&mut self, key: &str, report: WorkerReport) -> Result<Value> {
        let i = self.find_key(key).context("Stale worker report")?;
        let card = &mut self.cards[i];
        if !card.phase.occupied() {
            return Ok(self.view(i));
        }
        let claim = card.claim.as_mut().context("Missing worker claim")?;
        let old = card.phase;
        let (phase, recovery) = match report {
            WorkerReport::Retryable if claim.session.is_none() => (
                Phase::Claimed,
                Some(format!(
                    "Retry kanban.run for board {} when this profile is readable",
                    self.name
                )),
            ),
            WorkerReport::ModelUnavailable if claim.session.is_none() => (
                Phase::Blocked,
                Some(format!(
                    "Correct the model or provider with kanban.retry for board {}",
                    self.name
                )),
            ),
            WorkerReport::RejectedRoute if claim.session.is_some() && claim.receipt.is_none() => (
                Phase::Blocked,
                Some(format!(
                    "Select a valid provider with kanban.retry for board {}",
                    self.name
                )),
            ),
            WorkerReport::Uncertain if claim.session.is_some() => (
                Phase::Uncertain,
                Some("Check the worker receipt before continuing".to_owned()),
            ),
            WorkerReport::Receipt(value) => {
                let phase = claim.accept(value)?;
                if phase == Phase::Done && card.spec.check.is_some() {
                    (
                        Phase::AwaitingCheck,
                        Some("Verify the current PR head with kanban.verify".into()),
                    )
                } else if phase == Phase::Uncertain {
                    (
                        phase,
                        Some("Check the worker receipt before continuing".to_owned()),
                    )
                } else {
                    (phase, None)
                }
            }
            // A second caller may already have bound this claim.
            _ => return Ok(self.view(i)),
        };
        if old == phase && card.recovery == recovery {
            return Ok(self.view(i));
        }
        card.phase = phase;
        card.recovery = recovery;
        Ok(self.changed(i))
    }
}

impl Claim {
    fn accept(&mut self, mut receipt: Value) -> Result<Phase> {
        let session = self
            .session
            .as_deref()
            .context("Worker session is not bound")?;
        ensure!(
            receipt["ref"]["session_id"].as_str() == Some(session),
            "Worker receipt belongs to a different session"
        );
        let id = receipt["admission_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Missing admission")?;
        if let Some(previous) = &self.receipt {
            ensure!(previous["admission_id"] == id, "Worker admission changed");
        }
        let phase = match receipt["status"].as_str() {
            _ if receipt["result"]["unknown_execution"] == true => Phase::Uncertain,
            Some("terminal") => match receipt["outcome"].as_str() {
                Some("complete") => Phase::Done,
                Some("cancelled" | "interrupted") => Phase::Cancelled,
                Some("failed" | "error") => Phase::Failed,
                _ => Phase::Uncertain,
            },
            Some("queued" | "running" | "started") => Phase::Running,
            _ => Phase::Uncertain,
        };
        if serde_json::to_vec(&receipt["result"])?.len() > 16 * 1024 {
            receipt["result"] =
                json!({"truncated":true,"detail":"See the original worker receipt"});
        }
        self.receipt = Some(receipt);
        Ok(phase)
    }
}
