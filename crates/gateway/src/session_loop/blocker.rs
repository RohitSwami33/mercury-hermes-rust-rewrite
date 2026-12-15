//! A paused goal can check one fact without a model turn or tool access.
//! Only a new, completed operator turn can supply the missing attachment.
use super::*;
use crate::{Authority, EffectActor, View};
use mercury_engine::Attachment;

#[cfg(test)]
mod tests;

const BACKOFF_MS: [u64; 3] = [120_000, 300_000, 600_000];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Blocker {
    pub(super) name: String,
    pub(super) checks: usize,
    revision: u64,
    since_ms: i64,
    admission_floor: usize,
}

impl Blocker {
    pub(super) fn progress(&self, due: Option<i64>) -> String {
        let count = format!(" · {}/{} checks", self.checks, BACKOFF_MS.len());
        match due {
            Some(due) => {
                let ms = due
                    .saturating_sub(chrono::Utc::now().timestamp_millis())
                    .max(0) as u64;
                format!("{count} · next check in {}s", ms.div_ceil(1000))
            }
            None => format!("{count} · use /goal resume to continue"),
        }
    }
}

fn mentioned(text: &str, name: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || "`'\"<>()[]{}:;,".contains(c))
        .any(|word| word == name || word.strip_suffix('.') == Some(name))
}

fn named_file(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        && name.contains('.')
        && !name.contains("..")
        && !name.ends_with('.')
}

impl LoopState {
    pub(super) fn can_pause(&self) -> bool {
        self.status == LoopStatus::Running
            || (self.status == LoopStatus::Paused
                && self
                    .goal
                    .as_ref()
                    .is_some_and(|goal| goal.blocker.is_some()))
    }

    pub(super) fn wait_for_user(
        &mut self,
        reason: Option<Value>,
        file: Option<Value>,
        reply: Option<&str>,
        floor: Option<usize>,
        now_ms: i64,
    ) {
        let why = verdict_reason(
            reason.as_ref().and_then(Value::as_str).map(str::to_owned),
            "The goal needs your input",
        );
        self.close(
            LoopStatus::Paused,
            format!("{why}. Use /goal resume to continue."),
        );
        let (Some(Value::String(name)), Some(reply), Some(admission_floor)) = (file, reply, floor)
        else {
            return;
        };
        // A mixed reason could include a request for approval or a separate
        // question. Only accept the single typed missing-input condition.
        if reason.is_some()
            || self.budget_spent()
            || !named_file(&name)
            || !mentioned(&self.spec.prompt, &name)
            || !mentioned(reply, &name)
        {
            return;
        }
        let Some(goal) = self.goal.as_mut() else {
            return;
        };
        self.reason = Some(format!("Waiting for you to attach {name}"));
        goal.blocker = Some(Blocker {
            name,
            checks: 0,
            revision: goal.revision,
            since_ms: now_ms,
            admission_floor,
        });
        self.next_due_ms = Some(after(now_ms, BACKOFF_MS[0]));
    }

    fn due_blocker(&self, now_ms: i64) -> Option<&Blocker> {
        let goal = self.goal.as_ref()?;
        let blocker = goal.blocker.as_ref()?;
        (self.status == LoopStatus::Paused
            && self.active.is_none()
            && self.next_due_ms? <= now_ms
            && goal.revision == blocker.revision
            && blocker.checks < BACKOFF_MS.len()
            && !self.budget_spent())
        .then_some(blocker)
    }

    fn charge_check(&mut self, now_ms: i64) -> Option<Blocker> {
        let mut check = self.due_blocker(now_ms)?.clone();
        check.checks += 1;
        self.runs = self.runs.saturating_add(1);
        self.last_fired_ms = now_ms;
        self.updated_ms = now_ms;
        self.next_due_ms = BACKOFF_MS
            .get(check.checks)
            .filter(|_| !self.budget_spent())
            .map(|delay| after(now_ms, *delay));
        self.goal.as_mut()?.blocker = Some(check.clone());
        Some(check)
    }

    fn clear_verified_blocker(&mut self, check: &Check, now_ms: i64) -> bool {
        if self.id != check.loop_id
            || self.status != LoopStatus::Paused
            || self.active.is_some()
            || self.budget_spent()
            || !self.goal.as_ref().is_some_and(|goal| {
                goal.revision == check.blocker.revision
                    && goal.blocker.as_ref() == Some(&check.blocker)
            })
        {
            return false;
        }
        if let Some(goal) = self.goal.as_mut() {
            goal.blocker = None;
        }
        self.status = LoopStatus::Running;
        self.updated_ms = now_ms.max(self.updated_ms);
        self.next_due_ms = Some(self.updated_ms);
        self.reason = None;
        true
    }
}

#[derive(PartialEq, Eq)]
struct Input {
    receipt: String,
    attachment: Attachment,
}

// The same predicate runs before and after reading the one stored snapshot.
// Never use assistant text, a tool result or a filename as proof on its own.
fn evidence(view: &View, blocker: &Blocker) -> Option<Input> {
    view.authority
        .receipts
        .iter()
        .skip(blocker.admission_floor)
        .rev()
        .find_map(|receipt| {
            if !matches!(receipt.actor, Some(EffectActor::Operator { .. }))
                || receipt.unattended
                || receipt.loop_occurrence.is_some()
                || receipt.peer_admission.is_some()
                || receipt.status != "terminal"
                || receipt.outcome.as_deref() != Some("complete")
                || receipt.admitted_ns.div_euclid(1_000_000) <= blocker.since_ms
            {
                return None;
            }
            let turn = view.history.turns.get(receipt.turn_index?)?;
            if turn.status != mercury_engine::Status::Complete {
                return None;
            }
            let attachment = receipt
                .attachments
                .iter()
                .find(|file| file.name == blocker.name && turn.attachments.contains(file))?;
            Some(Input {
                receipt: receipt.id.clone(),
                attachment: attachment.clone(),
            })
        })
}

pub(crate) struct Check {
    loop_id: String,
    blocker: Blocker,
    input: Option<Input>,
}

fn idle(view: &View) -> bool {
    !view.running
        && view.authority.allows_background()
        && view.approvals.is_empty()
        && view.clarifications.is_empty()
        && view
            .authority
            .receipts
            .iter()
            .all(|r| r.status == "terminal")
}

impl Shared {
    fn save_check(
        &self,
        session: &LiveSession,
        id: &str,
        view: &mut View,
        next: Authority,
    ) -> anyhow::Result<()> {
        next.persist(&session.writer, None)?;
        view.authority = next;
        view.revision += 1;
        let state = json!({"loop":view.authority.session_loop});
        self.emit_locked(session, id, view, "session.loop", state);
        self.scheduler_notify.notify_one();
        Ok(())
    }

    pub(crate) fn claim_goal_check(
        &self,
        session: &LiveSession,
        now_ms: i64,
    ) -> anyhow::Result<Option<Check>> {
        let summary = lock(&session.summary);
        let mut view = lock(&session.view);
        if self.shutdown.is_cancelled()
            || self.admission_paused.is_cancelled()
            || summary.archived
            || summary
                .bot
                .as_deref()
                .is_some_and(|bot| bot.starts_with("group:"))
            || view
                .authority
                .session_loop
                .as_ref()
                .and_then(|state| state.due_blocker(now_ms))
                .is_none()
            || !idle(&view)
        {
            return Ok(None);
        }
        let mut next = view.authority.clone();
        let state = next.session_loop.as_mut().expect("checked goal");
        let blocker = state.charge_check(now_ms).expect("due while locked");
        let check = Check {
            loop_id: state.id.clone(),
            input: evidence(&view, &blocker),
            blocker,
        };
        // Persist the debit and next deadline together before reading any
        // bytes. A crash can cost one attempt, never replay it for free.
        self.save_check(session, &summary.id, &mut view, next)?;
        Ok(Some(check))
    }

    pub(crate) async fn verify_goal_check(
        &self,
        session: &LiveSession,
        check: Check,
    ) -> anyhow::Result<()> {
        let Some(input) = &check.input else {
            return Ok(());
        };
        let path = session.dir.clone();
        let attachment = input.attachment.clone();
        let valid = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || attachment.validate_snapshot(&path)),
        )
        .await;
        if !matches!(valid, Ok(Ok(Ok(())))) {
            return Ok(());
        }
        let _catalog = self.catalog_edits.lock().await;
        let summary = lock(&session.summary);
        let mut view = lock(&session.view);
        if self.shutdown.is_cancelled()
            || self.admission_paused.is_cancelled()
            || summary.archived
            || summary
                .bot
                .as_deref()
                .is_some_and(|bot| bot.starts_with("group:"))
            || !idle(&view)
            || evidence(&view, &check.blocker) != check.input
        {
            return Ok(());
        }
        let mut next = view.authority.clone();
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Some(state) = next.session_loop.as_mut()
            && state.clear_verified_blocker(&check, now_ms)
        {
            self.save_check(session, &summary.id, &mut view, next)?;
        }
        Ok(())
    }
}
