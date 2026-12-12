#[cfg(test)]
mod tests;

use super::super::{LiveSession, Settings, Shared, TELEGRAM_ROUTE_PREFIX, TELEGRAM_SOURCE, lock};
use mercury_telegram::{
    Client, CpaReply, DeliveryOutcome, ErrorKind, Identity, MAX_TEXT_UNITS, Store, Token,
    TurnOutcome, Work, WorkStage, text_units,
};
use std::{
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;

pub(super) struct Connector {
    pub(super) store: Store,
    pub(super) client: Client,
    pub(super) bot: Identity,
    pub(super) cancel: CancellationToken,
}

impl Connector {
    pub(super) async fn run(
        self: &Arc<Self>,
        owner: Option<Weak<Shared>>,
        drain_checks: mpsc::Receiver<oneshot::Sender<bool>>,
    ) -> Result<(), String> {
        let intake_pause = owner.as_ref().and_then(Weak::upgrade)
            .map_or_else(CancellationToken::new, |owner| owner.admission_paused.clone());
        let (poll, agent) = tokio::join!(
            async {
                let result = tokio::select! {
                    biased;
                    _ = intake_pause.cancelled() => {
                        self.cancel.cancelled().await;
                        Ok(())
                    }
                    result = self.poll(owner.clone()) => result,
                };
                self.cancel.cancel();
                result
            },
            async {
                // The owner handles control replies in both modes. The inbox checks model reply policy.
                let result = if let Some(owner) = owner.clone() {
                    self.agent(owner, drain_checks).await
                } else {
                    self.cancel.cancelled().await;
                    Ok(())
                };
                self.cancel.cancel();
                result
            },
        );
        poll.and(agent)
    }

    async fn stored<T: Send + 'static>(
        &self,
        action: impl FnOnce(&Store, &Identity, &Token) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let store = self.store.clone();
        let bot = self.bot.clone();
        let token = self.client.credential().clone();
        tokio::task::spawn_blocking(move || action(&store, &bot, &token))
            .await
            .map_err(|_| "Telegram storage task stopped unexpectedly".to_owned())?
    }

    async fn poll(&self, owner: Option<Weak<Shared>>) -> Result<(), String> {
        while !self.cancel.is_cancelled() {
            let offset = self
                .stored(|store, bot, _| store.poll_offset(bot, now()))
                .await?;
            match self.client.poll(self.bot.id, offset, &self.cancel).await {
                Ok(batch) => {
                    let owner = owner.clone();
                    self.stored(move |store, bot, token| {
                        let owner = match owner {
                            Some(owner) => match owner.upgrade() {
                                Some(owner) => Some(owner),
                                None => return Ok(()),
                            },
                            None => None,
                        };
                        store.commit_poll_guarded(
                            bot,
                            token,
                            &batch.messages,
                            offset,
                            batch.next_offset,
                            now(),
                            || {
                                let admissions = owner.as_ref().map(|owner| lock(&owner.admissions));
                                if owner.as_ref().is_some_and(|owner| !owner.is_accepting_work()) {
                                    return None;
                                }
                                Some(admissions)
                            },
                        )
                    })
                    .await?;
                    if batch.next_offset == offset {
                        // A server returning immediately must not spin the gateway.
                        self.wait(Duration::from_millis(100)).await;
                    }
                }
                Err(error)
                    if matches!(error.kind, ErrorKind::Retryable | ErrorKind::RateLimited) =>
                {
                    self.wait(Duration::from_secs(error.retry_after.unwrap_or(3).max(1)))
                        .await;
                }
                Err(error) if error.kind == ErrorKind::Cancelled => return Ok(()),
                Err(error) => return Err(format!("Telegram polling stopped ({:?})", error.kind)),
            }
        }
        Ok(())
    }

    async fn wait(&self, duration: Duration) {
        tokio::select! {
            _ = self.cancel.cancelled() => {}
            _ = time::sleep(duration) => {}
        }
    }

    async fn agent(
        self: &Arc<Self>,
        owner: Weak<Shared>,
        mut drain_checks: mpsc::Receiver<oneshot::Sender<bool>>,
    ) -> Result<(), String> {
        let mut tick = time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut sends = JoinSet::new();
        let mut reports = JoinSet::new();
        let mut result = loop {
            let check = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break Ok(()),
                Some(sent) = sends.join_next(), if !sends.is_empty() => {
                    if let Err(error) = joined_send(sent) { break Err(error); }
                    continue;
                }
                Some(report) = reports.join_next(), if !reports.is_empty() => {
                    if let Err(error) = joined_send(report) { break Err(error); }
                    continue;
                }
                Some(check) = drain_checks.recv() => Some(check),
                _ = tick.tick() => None,
            };
            let Some(owner) = owner.upgrade() else { break Ok(()); };
            if let Err(error) = self.advance(owner, &mut sends, &mut reports).await { break Err(error); }
            if let Some(check) = check {
                let _ = check.send(!sends.is_empty() || !reports.is_empty());
            }
        };
        self.cancel.cancel();
        reports.shutdown().await;
        // A cancelled request may already have reached Telegram. Keep the
        // bot lease until all claimed attempts have recorded their outcome.
        while let Some(sent) = sends.join_next().await {
            result = result.and(joined_send(sent));
        }
        result
    }

    async fn advance(
        self: &Arc<Self>,
        owner: Arc<Shared>,
        sends: &mut JoinSet<Result<(), String>>,
        reports: &mut JoinSet<Result<(), String>>,
    ) -> Result<(), String> {
        let heads = self.stored(|store, bot, _| store.ready(bot, now())).await?;
        for work in heads {
            if self.cancel.is_cancelled() {
                break;
            }
            if work.stage == WorkStage::Received
                && let Some(args) = self.bot.cpa_args(&work.text)
            {
                if reports.is_empty() && let Ok(admitted) = owner.admit_operation() {
                    let (connector, owner, args) = (self.clone(), owner.clone(), args.to_owned());
                    reports.spawn(async move {
                        let _admitted = admitted;
                        connector.advance_cpa(&owner, work, &args).await
                    });
                }
                continue;
            }
            match work.stage {
                WorkStage::Received | WorkStage::TurnUnknown => {
                    self.advance_turn(&owner, work).await?
                }
                WorkStage::Pending => {
                    let session = if work.cpa_reply.is_some() {
                        None
                    } else {
                        match self.session_for(&owner, work.chat_id, false).await? {
                            Route::Session(session) => Some(session),
                            Route::Busy => continue,
                            Route::Missing | Route::Blocked => {
                                self.record_turn(
                                    work.update_id,
                                    TurnOutcome::Blocked("route_unavailable"),
                                )
                                .await?;
                                continue;
                            }
                        }
                    };
                    let (work, attempt) = self
                        .stored(move |store, bot, token| {
                            let attempt = store.begin_send(bot, token, &work, now())?;
                            Ok((work, attempt))
                        })
                        .await?;
                    if let Some(attempt) = attempt {
                        let connector = self.clone();
                        sends.spawn(async move {
                            // A catalog delete must wait for an already claimed delivery.
                            let _session = session;
                            connector.send(work, attempt).await
                        });
                    }
                }
            }
        }
        Ok(())
    }

    async fn advance_cpa(&self, owner: &Shared, work: Work, args: &str) -> Result<(), String> {
        let user = work.chat_id;
        let operator = self
            .stored(move |store, bot, token| store.cpa_operator(bot, token, user))
            .await?;
        let (text, kind) = if !operator {
            (
                "This Telegram user does not have permission to check CLIProxyAPI accounts.".into(),
                CpaReply::Denied,
            )
        } else if !owner.cpa_command_enabled() {
            (crate::cpa_status::UNAVAILABLE.into(), CpaReply::Report)
        } else if !work.head {
            // The control can answer while an earlier turn still owns the chat queue.
            (crate::cpa_status::BUSY.into(), CpaReply::Report)
        } else {
            let report = owner
                .cpa_report(args)
                .await
                .unwrap_or_else(|error| error.to_string());
            (report, CpaReply::Report)
        };
        let text =
            reply_text(&text).unwrap_or_else(|| "No CLIProxyAPI account status available".into());
        self.record_turn(work.update_id, TurnOutcome::CpaReply(text, kind))
            .await
    }

    async fn advance_turn(&self, owner: &Arc<Shared>, work: Work) -> Result<(), String> {
        let chat = work.chat_id;
        let allowed = self
            .stored(move |store, bot, token| {
                store
                    .with_agent_policy(bot, token, chat, || Ok(()))
                    .map(|checked| checked.is_some())
            })
            .await?;
        let session = match self
            .session_for(owner, chat, allowed && work.stage == WorkStage::Received && owner.is_accepting_work())
            .await?
        {
            Route::Session(session) => session,
            Route::Busy => return Ok(()),
            Route::Missing | Route::Blocked
                if work.stage == WorkStage::Received && (!allowed || !owner.is_accepting_work()) => return Ok(()),
            Route::Missing | Route::Blocked => {
                return self
                    .record_turn(work.update_id, TurnOutcome::Blocked("route_unavailable"))
                    .await;
            }
        };
        let input = submission_key(self.bot.id, work.update_id, &work.message);
        // A turn submitted before message identities were part of the key keeps its old key.
        let receipt = owner.submission_receipt(&session, &input).or_else(|| {
            (work.stage == WorkStage::TurnUnknown)
                .then(|| {
                    owner.submission_receipt(
                        &session,
                        &legacy_submission_key(self.bot.id, work.update_id),
                    )
                })
                .flatten()
        });
        let receipt = match receipt {
            Some(receipt) => receipt,
            None if work.stage == WorkStage::TurnUnknown => {
                return self
                    .record_turn(work.update_id, TurnOutcome::Blocked("receipt_unavailable"))
                    .await;
            }
            None if !allowed || !owner.is_accepting_work() => return Ok(()),
            None => {
                match owner
                    .submit_telegram(session.clone(), work.text, input)
                    .await
                {
                    Ok(receipt) => receipt,
                    // Nothing was admitted: a fault the owner can fix (storage, a restart, a settings
                    // change) leaves the message to be submitted again, not discarded.
                    Err(error) if matches!(error.data["reason"].as_str(),
                        Some("owner_draining" | "shutdown" | "internal_error" | "owner_changed" | "revision_conflict")) => return Ok(()),
                    Err(error) if error.data["reason"] == "admission_conflict" => {
                        return self
                            .record_turn(work.update_id, TurnOutcome::Blocked("admission_conflict"))
                            .await;
                    }
                    Err(_) => {
                        return self
                            .record_turn(work.update_id, TurnOutcome::Failed("admission_failed"))
                            .await;
                    }
                }
            }
        };
        match receipt["status"].as_str() {
            Some("queued") if allowed && !self.cancel.is_cancelled() && owner.is_accepting_work() => {
                let owner_for_claim = owner.clone();
                let session_for_claim = session.clone();
                self
                    .stored(move |store, bot, token| {
                        store
                            .with_agent_policy(bot, token, chat, || {
                                owner_for_claim
                                    .start_telegram_turn(session_for_claim)
                                    .map_err(|e| e.to_string())
                            })
                    })
                    .await?;
                Ok(())
            }
            Some("unknown") if work.stage != WorkStage::TurnUnknown => {
                self.record_turn(work.update_id, TurnOutcome::Unknown).await
            }
            Some("terminal") if receipt["outcome"] == "complete" => {
                let outcome = receipt["result"]["text"]
                    .as_str()
                    .and_then(reply_text)
                    .map(TurnOutcome::Reply)
                    .unwrap_or(TurnOutcome::Failed("empty_reply"));
                self.record_turn(work.update_id, outcome).await
            }
            Some("terminal") => {
                self.record_turn(work.update_id, TurnOutcome::Failed("turn_incomplete"))
                    .await
            }
            _ => Ok(()),
        }
    }

    async fn session_for(
        &self,
        owner: &Arc<Shared>,
        chat: i64,
        create: bool,
    ) -> Result<Route, String> {
        let key = format!("{TELEGRAM_ROUTE_PREFIX}{}:{chat}", self.bot.id);
        let id = match self
            .stored(move |store, bot, _| store.route(bot, chat))
            .await?
        {
            Some(id) => id,
            None if !create => return Ok(Route::Missing),
            None => {
                let owner = owner.clone();
                let creation_key = key.clone();
                let created = self.stored(move |store, bot, _| {
                    let _admissions = lock(&owner.admissions);
                    if !owner.is_accepting_work() {
                        return Ok(Err(Route::Missing));
                    }
                    let mut conflict = false;
                    let result = owner.library.create_background_session(
                        &format!("Telegram · {chat}"),
                        &creation_key,
                        |summary| {
                            let settings = Settings::read(&summary.directory)?;
                            if settings.is_telegram_session()
                                && settings.creation_key.as_ref() == Some(&creation_key)
                            {
                                return Ok(());
                            }
                            if !settings.source.is_empty()
                                || settings.creation_key.is_some()
                                || mercury_engine::has_conversation(&summary.directory)?
                            {
                                conflict = true;
                                anyhow::bail!("This conversation is owned by a different route");
                            }
                            Settings {
                                source: TELEGRAM_SOURCE.to_owned(),
                                creation_key: Some(creation_key.clone()),
                                ..Default::default()
                            }
                            .save(&summary.directory)
                        },
                    );
                    if conflict {
                        Ok(Err(Route::Blocked))
                    } else {
                        let summary = result.map_err(|error| error.to_string())?;
                        store.save_route(bot, chat, &summary.id)?;
                        Ok(Ok(summary.id))
                    }
                })
                .await?;
                match created {
                    Ok(created) => created,
                    Err(route) => return Ok(route),
                }
            }
        };
        match owner.session(&id).await {
            Ok(session) => {
                let matches = {
                    let settings = lock(&session.settings);
                    settings.is_telegram_session() && settings.creation_key.as_deref() == Some(&key)
                };
                Ok(if matches {
                    Route::Session(session)
                } else {
                    Route::Blocked
                })
            }
            Err(error)
                if matches!(
                    error.data["reason"].as_str(),
                    Some("session_limit" | "session_busy")
                ) =>
            {
                Ok(Route::Busy)
            }
            Err(_) => Ok(Route::Blocked),
        }
    }

    async fn record_turn(&self, id: i64, outcome: TurnOutcome) -> Result<(), String> {
        self.stored(move |store, bot, _| store.record_turn(bot, id, outcome))
            .await
    }

    async fn send(&self, work: Work, attempt: i64) -> Result<(), String> {
        let outcome = match self
            .client
            .send(work.chat_id, &work.text, &self.cancel)
            .await
        {
            Ok(receipt) => DeliveryOutcome::Sent(receipt),
            Err(error) if error.kind == ErrorKind::RateLimited => {
                let seconds = error.retry_after.unwrap_or(3).max(1);
                DeliveryOutcome::RateLimited {
                    retry_at: now().saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX)),
                }
            }
            Err(error) if error.kind == ErrorKind::Rejected => DeliveryOutcome::Failed,
            Err(_) => DeliveryOutcome::Unknown,
        };
        self.stored(move |store, bot, _| store.record_delivery(bot, &work, attempt, outcome))
            .await
    }
}

enum Route {
    Session(Arc<LiveSession>),
    Busy,
    Missing,
    Blocked,
}

pub(crate) fn submission_key(bot: i64, update: i64, message: &str) -> String {
    format!("telegram:{bot}:{update}:{message}")
}
pub(crate) fn legacy_submission_key(bot: i64, update: i64) -> String {
    format!("telegram:{bot}:{update}")
}

fn reply_text(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text_units(text) <= MAX_TEXT_UNITS {
        return Some(text.to_owned());
    }
    const SUFFIX: &str = "\n… [truncated]";
    let budget = MAX_TEXT_UNITS - text_units(SUFFIX);
    let mut used = 0;
    let mut reply: String = text
        .chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= budget
        })
        .collect();
    reply.push_str(SUFFIX);
    Some(reply)
}

fn joined_send(result: Result<Result<(), String>, tokio::task::JoinError>) -> Result<(), String> {
    result.map_err(|_| "Telegram delivery task stopped unexpectedly".to_owned())?
}

pub(super) fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
