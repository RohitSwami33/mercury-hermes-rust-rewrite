//! The selected chat's standing goal, read from the gateway's session control snapshot.
//!
//! A goal is dismissed from here only while a current snapshot says nothing is working on it, and
//! the gateway rechecks the revision that snapshot carried: a delayed read or a chat switch never
//! clears a replacement goal, and no model turn is submitted.
use super::*;

/// A goal untouched this long while the session sits idle has died off: nothing will move it.
pub(crate) const STALE_AFTER_MS: u64 = 6 * 60 * 60 * 1000;
/// A read older than this is no evidence for a one-click destructive action.
pub(crate) const FRESH_FOR_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * 60 * 1000;

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Active,
    Paused,
    Done,
}

impl Status {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "active" => Some(Self::Active),
            "paused" => Some(Self::Paused),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Goal {
    pub title: String,
    pub status: Status,
    pub turns_used: u64,
    pub max_turns: u64,
    /// The judge parked the goal on a background operation: it is waiting, not idle.
    pub parked: bool,
}

/// One `session.control` snapshot: what this chat's goal and loop were when it was read.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Snapshot {
    /// The gateway's identity for exactly this state; a dismissal sends it back.
    pub revision: String,
    /// Unix seconds of the last change to the goal or its loop.
    pub updated_at: f64,
    /// The loop is waiting on a reply, so a turn is in flight.
    pub awaiting: bool,
    pub goal: Option<Goal>,
}

pub(crate) fn parse(control: &Value) -> Option<Snapshot> {
    let object = control.as_object()?;
    let goal = match object.get("goal") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_goal(value)?),
    };
    Some(Snapshot {
        revision: object.get("revision")?.as_str()?.to_owned(),
        updated_at: object.get("updated_at")?.as_f64()?,
        awaiting: object
            .get("loop")
            .and_then(|loop_| loop_.get("awaiting_response"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        goal,
    })
}

fn parse_goal(value: &Value) -> Option<Goal> {
    let object = value.as_object()?;
    Some(Goal {
        title: object.get("title")?.as_str()?.to_owned(),
        status: Status::parse(object.get("status")?.as_str()?)?,
        turns_used: object.get("turns_used")?.as_u64()?,
        max_turns: object.get("max_turns")?.as_u64()?,
        parked: object
            .get("parked")
            .is_some_and(|parked| !parked.is_null()),
    })
}

/// A shown goal whose evidence has aged out is re-read; a fresh one needs nothing.
fn should_reread(shown: bool, fresh: bool) -> bool {
    shown && !fresh
}

fn millis(seconds: f64) -> u64 {
    (seconds.max(0.0) * 1000.0) as u64
}

/// How long the goal has gone without a turn, or `None` while something can still move it: a turn
/// is running, the loop awaits a reply, or a wait barrier (timer, process, session) owns the next
/// step.
pub(crate) fn idle_ms(snapshot: &Snapshot, busy: bool, now_ms: u64) -> Option<u64> {
    if busy || snapshot.awaiting || snapshot.goal.as_ref().is_some_and(|goal| goal.parked) {
        return None;
    }
    let last = millis(snapshot.updated_at);
    (last > 0).then(|| now_ms.saturating_sub(last))
}

/// Done goals, and goals idle past `STALE_AFTER_MS`, get a one-click dismiss: there is no running
/// work left to lose.
pub(crate) fn dismissable(snapshot: &Snapshot, busy: bool, now_ms: u64) -> bool {
    match snapshot.goal.as_ref() {
        None => false,
        Some(goal) if goal.status == Status::Done => true,
        Some(_) => idle_ms(snapshot, busy, now_ms).is_some_and(|idle| idle >= STALE_AFTER_MS),
    }
}

pub(crate) fn idle_label(idle: u64) -> String {
    let hours = idle / HOUR_MS;
    if hours >= 24 {
        crate::tr_format!("idle {}d", "空闲 {}天", "閒置 {}天", hours / 24)
    } else {
        crate::tr_format!("idle {}h", "空闲 {}小时", "閒置 {}小時", hours)
    }
}

/// The goal row's text: its state, progress and - for a stale goal - how long it has been idle.
pub(crate) fn summary(snapshot: &Snapshot, busy: bool, now_ms: u64) -> Option<String> {
    let goal = snapshot.goal.as_ref()?;
    let state = match goal.status {
        Status::Active => crate::tr_format!("Goal active", "目标进行中", "目標進行中"),
        Status::Paused => crate::tr_format!("Goal paused", "目标已暂停", "目標已暫停"),
        Status::Done => crate::tr_format!("Goal done", "目标已完成", "目標已完成"),
    };
    let mut text = if goal.max_turns > 0 {
        format!("{state} · {}/{}", goal.turns_used, goal.max_turns)
    } else {
        state
    };
    if goal.status != Status::Done
        && let Some(idle) = idle_ms(snapshot, busy, now_ms)
        && idle >= STALE_AFTER_MS
    {
        text.push_str(&format!(" · {}", idle_label(idle)));
    }
    Some(text)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Read,
    Clear,
}

/// One in-flight request. Its epoch and session are the identity a reply is checked against: a
/// reply for another chat, connection or window generation is dropped.
struct Request {
    connection: Arc<remote::Connection>,
    epoch: u64,
    sid: String,
    /// The control revision a dismissal was offered on.
    revision: String,
    cancel: CancellationToken,
}

#[derive(Clone)]
pub(crate) struct Reply {
    request: Arc<Request>,
    op: Op,
    result: Result<Value, String>,
}

#[derive(Clone)]
pub(crate) enum Action {
    /// Re-read the goal while the shown snapshot has aged out.
    Tick,
    /// Dismiss the selected idle goal.
    Dismiss,
    Finished(Reply),
}

struct Read {
    snapshot: Snapshot,
    sid: String,
    epoch: u64,
    at_ms: u64,
}

/// The goal state of the chat this window has selected.
#[derive(Default)]
pub(crate) struct State {
    read: Option<Read>,
    reading: Option<Arc<Request>>,
    error: Option<String>,
    pending: Option<Arc<Request>>,
}

impl State {
    pub(crate) fn reset(&mut self) {
        self.cancel();
        *self = Self::default();
    }

    fn cancel(&mut self) {
        for request in [self.reading.take(), self.pending.take()].into_iter().flatten() {
            request.cancel.cancel();
        }
    }

    /// The shown snapshot, only while it belongs to this chat and connection generation.
    pub(crate) fn current(&self, sid: Option<&str>, epoch: u64) -> Option<&Snapshot> {
        let read = self.read.as_ref()?;
        (read.epoch == epoch && Some(read.sid.as_str()) == sid).then_some(&read.snapshot)
    }

    /// Fresh evidence for a one-click action: a current, recent read, with no read in flight, no
    /// failed read and no dismissal already pending.
    pub(crate) fn fresh(&self, sid: Option<&str>, epoch: u64, now_ms: u64) -> Option<&Snapshot> {
        if self.reading.is_some() || self.error.is_some() || self.pending.is_some() {
            return None;
        }
        let read = self.read.as_ref()?;
        if read.epoch != epoch || Some(read.sid.as_str()) != sid {
            return None;
        }
        (now_ms.saturating_sub(read.at_ms) <= FRESH_FOR_MS).then_some(&read.snapshot)
    }

    /// Whether the shown goal may be dismissed right now.
    pub(crate) fn can_dismiss(
        &self,
        sid: Option<&str>,
        epoch: u64,
        now_ms: u64,
        busy: bool,
    ) -> bool {
        self.fresh(sid, epoch, now_ms)
            .is_some_and(|snapshot| dismissable(snapshot, busy, now_ms))
    }

    pub(crate) fn has_goal(&self) -> bool {
        self.read
            .as_ref()
            .is_some_and(|read| read.snapshot.goal.is_some())
    }

    fn learn(&mut self, value: &Value, sid: &str, epoch: u64, now_ms: u64) {
        match parse(&value["control"]) {
            Some(snapshot) => {
                self.read = Some(Read { snapshot, sid: sid.to_owned(), epoch, at_ms: now_ms });
                self.error = None;
            }
            None => self.failed(crate::tr_format!("The gateway returned an unreadable goal snapshot.", "网关返回了无法解析的目标状态。", "閘道傳回了無法解析的目標狀態。")),
        }
    }

    fn failed(&mut self, error: String) {
        // A failed read is never evidence: the dismiss affordance goes with it.
        self.read = None;
        self.error = Some(error);
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Mercury {
    fn goal_owns(&self, request: &Request) -> bool {
        request.epoch == self.run_id
            && self.chat.sid.as_deref() == Some(request.sid.as_str())
            && self.chat.ready
            && self
                .chat
                .connection
                .as_ref()
                .is_some_and(|connection| Arc::ptr_eq(connection, &request.connection))
    }

    /// Re-read the selected chat's goal. A native Mercury gateway serves the call; a stock one
    /// has no session control, so the row stays absent there.
    pub(crate) fn refresh_goal(&mut self) -> Task<Message> {
        let (Some(connection), Some(sid)) = (self.chat.connection.clone(), self.chat.sid.clone())
        else {
            return Task::none();
        };
        if !self.chat.ready
            || !connection.is_open()
            || connection.is_stock()
            || self.chat.goal.reading.is_some()
        {
            return Task::none();
        }
        let request = Arc::new(Request {
            connection,
            epoch: self.run_id,
            sid,
            revision: String::new(),
            cancel: CancellationToken::new(),
        });
        self.chat.goal.reading = Some(request.clone());
        Task::perform(
            async move {
                let result = request
                    .connection
                    .request("session.control.read", json!({"session_id": request.sid}))
                    .await;
                Reply { request, op: Op::Read, result }
            },
            |reply| Message::Goal(Action::Finished(reply)),
        )
    }

    /// Dismiss the selected goal once. Only a fresh snapshot of an idle goal offers this, and the
    /// sent revision is the one the gateway rechecks before it clears anything.
    pub(crate) fn dismiss_goal(&mut self) -> Task<Message> {
        let now = now_ms();
        let (Some(connection), Some(sid)) =
            (self.chat.connection.clone(), self.chat.sid.clone())
        else {
            return Task::none();
        };
        if !self.chat.ready
            || !self
                .chat
                .goal
                .can_dismiss(Some(&sid), self.run_id, now, self.running)
        {
            return Task::none();
        }
        let Some(revision) = self
            .chat
            .goal
            .fresh(Some(&sid), self.run_id, now)
            .map(|snapshot| snapshot.revision.clone())
        else {
            return Task::none();
        };
        let request = Arc::new(Request {
            connection,
            epoch: self.run_id,
            sid,
            revision,
            cancel: CancellationToken::new(),
        });
        self.chat.goal.pending = Some(request.clone());
        Task::perform(
            async move {
                let params = json!({
                    "session_id": request.sid,
                    "action": "goal.clear",
                    "args": {"revision": request.revision},
                });
                let result = request.connection.request("session.control", params).await;
                Reply { request, op: Op::Clear, result }
            },
            |reply| Message::Goal(Action::Finished(reply)),
        )
    }

    /// Event kinds the transcript dispatch does not name itself. The owner's pushed control
    /// snapshot is applied here, so the dispatch's default arm stays one arm.
    pub(crate) fn accept_other_event(&mut self, frame: &Value) {
        if frame["type"] == "session.control.update" {
            self.accept_goal_event(&frame["payload"]);
        }
    }

    /// A `session.control` snapshot the gateway pushed for this chat.
    pub(crate) fn accept_goal_event(&mut self, payload: &Value) {
        let Some(sid) = self.chat.sid.clone() else {
            return;
        };
        self.chat.goal.learn(payload, &sid, self.run_id, now_ms());
    }

    pub(crate) fn finish_goal(&mut self, reply: Reply) -> Task<Message> {
        let Reply { request, op, result } = reply;
        match op {
            Op::Read => {
                if !self
                    .chat
                    .goal
                    .reading
                    .as_ref()
                    .is_some_and(|reading| Arc::ptr_eq(reading, &request))
                {
                    return Task::none();
                }
                self.chat.goal.reading = None;
                if !self.goal_owns(&request) {
                    return Task::none();
                }
                match result {
                    Ok(value) => self
                        .chat
                        .goal
                        .learn(&value, &request.sid, request.epoch, now_ms()),
                    Err(error) => self.chat.goal.failed(error),
                }
            }
            Op::Clear => {
                if !self
                    .chat
                    .goal
                    .pending
                    .as_ref()
                    .is_some_and(|pending| Arc::ptr_eq(pending, &request))
                {
                    return Task::none();
                }
                self.chat.goal.pending = None;
                if !self.goal_owns(&request) {
                    return Task::none();
                }
                match result {
                    Ok(value) => {
                        self.chat
                            .goal
                            .learn(&value, &request.sid, request.epoch, now_ms());
                        self.note(crate::tr_format!("Goal dismissed", "目标已关闭", "目標已關閉"));
                    }
                    Err(error) => {
                        // Withhold the action until a read answers again.
                        self.chat.goal.error = Some(error.clone());
                        self.error(error);
                        return self.refresh_goal();
                    }
                }
            }
        }
        Task::none()
    }

    pub(crate) fn update_goal(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Tick => {
                let now = now_ms();
                let shown = self
                    .chat
                    .goal
                    .current(self.chat.sid.as_deref(), self.run_id)
                    .is_some_and(|snapshot| snapshot.goal.is_some());
                let fresh = self
                    .chat
                    .goal
                    .fresh(self.chat.sid.as_deref(), self.run_id, now)
                    .is_some();
                if should_reread(shown, fresh) {
                    return self.refresh_goal();
                }
                Task::none()
            }
            Action::Dismiss => self.dismiss_goal(),
            Action::Finished(reply) => self.finish_goal(reply),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction_tests::{element_texts, in_isolated_profile};

    const HOUR: u64 = 3_600_000;

    fn goal(status: Status, parked: bool) -> Goal {
        Goal { title: "Ship the fixture".into(), status, turns_used: 3, max_turns: 20, parked }
    }

    fn snapshot(status: Status, parked: bool, updated_at: f64, awaiting: bool) -> Snapshot {
        Snapshot { revision: "rev-1".into(), updated_at, awaiting, goal: Some(goal(status, parked)) }
    }

    fn control(status: &str, updated_at: f64, revision: &str) -> Value {
        json!({"control": {
            "goal": {"title":"Ship it", "status":status, "turns_used":2, "max_turns":20, "parked":null},
            "loop": null, "heartbeat": null, "revision": revision, "updated_at": updated_at,
        }})
    }

    #[test]
    fn a_control_snapshot_parses_only_its_published_shape() {
        let full = json!({
            "goal": {"title":"Ship it","status":"paused","turns_used":2,"max_turns":20,"parked":{"reason":"waiting"}},
            "loop": {"awaiting_response": true}, "heartbeat": null, "revision": "abc", "updated_at": 12.5,
        });
        assert_eq!(
            parse(&full),
            Some(Snapshot {
                revision: "abc".into(),
                updated_at: 12.5,
                awaiting: true,
                goal: Some(Goal { title: "Ship it".into(), status: Status::Paused, turns_used: 2, max_turns: 20, parked: true }),
            })
        );
        // No goal: a plain loop or an empty control still parses, with nothing to dismiss.
        for control in [
            json!({"goal": null, "loop": null, "revision": "", "updated_at": 0.0}),
            json!({"revision": "abc", "updated_at": 1.0}),
        ] {
            let parsed = parse(&control).expect("an absent goal is not a parse error");
            assert!(parsed.goal.is_none());
            assert!(!parsed.awaiting, "an absent loop awaits nothing: {control}");
        }
        let unparked = json!({"goal":{"title":"x","status":"active","turns_used":0,"max_turns":0,"parked":null},"revision":"r","updated_at":1.0});
        assert!(!parse(&unparked).unwrap().goal.unwrap().parked);
        // A shape the parser cannot trust reads as nothing at all.
        for broken in [
            json!(null),
            json!([]),
            json!({"updated_at": 1.0}),
            json!({"revision": "r"}),
            json!({"revision":"r","updated_at":1.0,"goal":{"title":"x","status":"weird","turns_used":0,"max_turns":0}}),
            json!({"revision":"r","updated_at":1.0,"goal":{"title":"x","status":"active","turns_used":-1,"max_turns":0}}),
            json!({"revision":"r","updated_at":1.0,"goal":{"title":7,"status":"active","turns_used":0,"max_turns":0}}),
        ] {
            assert_eq!(parse(&broken), None, "{broken}");
        }
    }

    #[test]
    fn idle_time_needs_nothing_working_on_the_goal() {
        let now = 10 * HOUR;
        let idle = |busy, awaiting, parked, seconds: f64| {
            idle_ms(&snapshot(Status::Active, parked, seconds, awaiting), busy, now)
        };
        assert_eq!(idle(false, false, false, 4.0 * 3600.0), Some(6 * HOUR));
        // A running turn, an awaited reply or a parked barrier can still move it.
        assert_eq!(idle(true, false, false, 4.0 * 3600.0), None);
        assert_eq!(idle(false, true, false, 4.0 * 3600.0), None);
        assert_eq!(idle(false, false, true, 4.0 * 3600.0), None);
        // A goal that never changed has no idle clock; a clock ahead of now reads as zero.
        assert_eq!(idle(false, false, false, 0.0), None);
        assert_eq!(idle(false, false, false, 11.0 * 3600.0), Some(0));
        // Fractional seconds are milliseconds: 9.9995 s is 9_999 ms, so 1 ms of idle at 10 s.
        assert_eq!(idle_ms(&snapshot(Status::Active, false, 9.9995, false), false, 10_000), Some(1));
    }

    #[test]
    fn a_goal_is_dismissable_when_done_or_idle_past_the_line() {
        let now = 100 * HOUR;
        let at = |status, updated: f64| snapshot(status, false, updated, false);
        // No goal is nothing to dismiss.
        assert!(!dismissable(&Snapshot { goal: None, ..at(Status::Active, 0.0) }, false, now));
        // Done goals go at once, even mid-turn.
        assert!(dismissable(&at(Status::Done, 99.0 * 3600.0), true, now));
        // An active or paused goal needs the full stale window, judged at the boundary.
        assert!(dismissable(&at(Status::Paused, 94.0 * 3600.0), false, now), "exactly six hours is stale");
        assert!(!dismissable(&at(Status::Paused, 94.0 * 3600.0 + 1.0), false, now), "one second less is not");
        // Parked, awaiting or running goals are not idle, whatever their clock says.
        assert!(!dismissable(&snapshot(Status::Active, true, 1.0, false), false, now));
        assert!(!dismissable(&snapshot(Status::Active, false, 1.0, true), false, now));
        assert!(!dismissable(&snapshot(Status::Active, false, 1.0, false), true, now));
    }

    #[test]
    fn the_goal_summary_names_its_state_progress_and_idle_time() {
        let now = 100 * HOUR;
        let row = |status, updated: f64, busy| {
            summary(&snapshot(status, false, updated, false), busy, now)
        };
        assert_eq!(row(Status::Active, 99.0 * 3600.0, false).unwrap(), "Goal active · 3/20");
        assert_eq!(row(Status::Paused, 93.0 * 3600.0, false).unwrap(), "Goal paused · 3/20 · idle 7h");
        assert_eq!(row(Status::Done, 1.0, false).unwrap(), "Goal done · 3/20", "a done goal needs no idle suffix");
        // A goal with no turn budget shows only its state, and no goal shows nothing.
        let mut unlimited = snapshot(Status::Active, false, 0.0, false);
        unlimited.goal.as_mut().unwrap().max_turns = 0;
        assert_eq!(summary(&unlimited, false, now).unwrap(), "Goal active");
        assert_eq!(summary(&Snapshot { goal: None, ..unlimited }, false, now), None);
        // A fresh goal shows no idle suffix, and neither does one something is working on.
        assert_eq!(row(Status::Active, 99.5 * 3600.0, false).unwrap(), "Goal active · 3/20");
        assert_eq!(row(Status::Active, 93.0 * 3600.0, true).unwrap(), "Goal active · 3/20");
    }

    #[test]
    fn a_shown_goal_is_reread_only_when_its_evidence_aged_out() {
        for (shown, fresh, reread) in [
            (true, false, true),
            (true, true, false),
            (false, false, false),
            (false, true, false),
        ] {
            assert_eq!(should_reread(shown, fresh), reread, "shown={shown} fresh={fresh}");
        }
    }

    #[test]
    fn the_idle_label_counts_days_past_a_day() {
        for (idle, label) in [
            (0, "idle 0h"),
            (HOUR - 1, "idle 0h"),
            (HOUR, "idle 1h"),
            (23 * HOUR, "idle 23h"),
            (24 * HOUR, "idle 1d"),
            (49 * HOUR, "idle 2d"),
        ] {
            assert_eq!(idle_label(idle), label, "{idle}");
        }
    }

    fn pooled(app: &mut Mercury) -> Arc<remote::Connection> {
        let root = app.library.as_ref().unwrap().root().to_owned();
        connections::save_test_token(&root, "http://127.0.0.1:1", "fixture").unwrap();
        let route = remote::Route::remote(&root, "http://127.0.0.1:1", "").unwrap();
        let connection = app.pooled_gateway(root, route);
        app.chat.tasks.clear();
        connection
    }

    fn opened() -> (Mercury, Arc<remote::Connection>) {
        let (mut app, _) = Mercury::new();
        app.chat.tasks.clear();
        let connection = pooled(&mut app);
        app.chat.connection = Some(connection.clone());
        app.chat.sid = Some("chat-a".into());
        app.chat.ready = true;
        (app, connection)
    }

    #[tokio::test]
    async fn only_a_fresh_snapshot_of_this_session_offers_a_dismissal() {
        if !in_isolated_profile() {
            return;
        }
        let (mut app, connection) = opened();
        let epoch = app.run_id;
        let request = Arc::new(Request {
            connection,
            epoch,
            sid: "chat-a".into(),
            revision: "rev-1".into(),
            cancel: CancellationToken::new(),
        });
        let now = 10 * HOUR;
        app.chat.goal.learn(&control("active", 0.0, "rev-1"), "chat-a", epoch, now);
        assert!(app.chat.goal.current(Some("chat-a"), epoch).is_some());
        assert!(!app.chat.goal.can_dismiss(Some("chat-a"), epoch, now, false), "a goal that never ran is not idle");

        app.chat.goal.learn(&control("paused", 1.0, "rev-1"), "chat-a", epoch, now);
        assert!(app.chat.goal.can_dismiss(Some("chat-a"), epoch, now, false));
        // Exactly at the freshness boundary is still fresh; one millisecond later it is not.
        assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now + FRESH_FOR_MS).is_some());
        assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now + FRESH_FOR_MS + 1).is_none());
        // A snapshot of another chat, another window generation or no chat at all is not this one.
        assert!(app.chat.goal.fresh(Some("chat-b"), epoch, now).is_none());
        assert!(app.chat.goal.fresh(None, epoch, now).is_none());
        assert!(app.chat.goal.fresh(Some("chat-a"), epoch + 1, now).is_none());
        // A read in flight, a failed read and a pending dismissal each withhold the action.
        app.chat.goal.reading = Some(request.clone());
        assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now).is_none());
        app.chat.goal.reading = None;
        app.chat.goal.error = Some("boom".into());
        assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now).is_none());
        app.chat.goal.error = None;
        app.chat.goal.pending = Some(request);
        assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now).is_none());
        // A running turn withholds it as well, and resetting drops everything.
        assert!(!app.chat.goal.can_dismiss(Some("chat-a"), epoch, now, true));
        app.chat.goal.reset();
        assert!(app.chat.goal.reading.is_none() && app.chat.goal.pending.is_none());
        assert!(app.chat.goal.current(Some("chat-a"), epoch).is_none());
    }

    #[tokio::test]
    async fn a_goal_reply_applies_only_to_the_request_that_owns_it() {
        if !in_isolated_profile() {
            return;
        }
        let (mut app, connection) = opened();
        let epoch = app.run_id;
        let make = |revision: &str, epoch: u64, sid: &str| {
            Arc::new(Request {
                connection: connection.clone(),
                epoch,
                sid: sid.into(),
                revision: revision.into(),
                cancel: CancellationToken::new(),
            })
        };

        // A read for this chat applies its snapshot.
        let read = make("rev-1", epoch, "chat-a");
        app.chat.goal.reading = Some(read.clone());
        let _ = app.finish_goal(Reply { request: read, op: Op::Read, result: Ok(control("paused", 1.0, "rev-1")) });
        assert!(app.chat.goal.reading.is_none());
        assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-1");

        // A read reply for another window generation is dropped and leaves the live one pending.
        let live = make("rev-1", epoch, "chat-a");
        app.chat.goal.reading = Some(live.clone());
        let late = make("rev-2", epoch + 1, "chat-a");
        let _ = app.finish_goal(Reply { request: late, op: Op::Read, result: Ok(control("active", 1.0, "rev-2")) });
        assert!(app.chat.goal.reading.as_ref().is_some_and(|reading| Arc::ptr_eq(reading, &live)));
        assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-1");

        // A reply for another chat is dropped too.
        let other_chat = make("rev-3", epoch, "chat-b");
        app.chat.goal.reading = Some(other_chat.clone());
        let _ = app.finish_goal(Reply { request: other_chat, op: Op::Read, result: Ok(control("active", 1.0, "rev-3")) });
        assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-1");

        // A failed read is not evidence: the snapshot and its dismissal go.
        app.chat.goal.reading = Some(live.clone());
        let _ = app.finish_goal(Reply { request: live, op: Op::Read, result: Err("gateway said no".into()) });
        assert_eq!(app.chat.goal.error.as_deref(), Some("gateway said no"));
        assert!(app.chat.goal.current(Some("chat-a"), epoch).is_none());

        // A clear applies only to the pending request.
        let clear = make("rev-1", epoch, "chat-a");
        app.chat.goal.pending = Some(clear.clone());
        let impostor = make("rev-1", epoch, "chat-a");
        let _ = app.finish_goal(Reply { request: impostor, op: Op::Clear, result: Ok(control("paused", 1.0, "rev-2")) });
        assert!(app.chat.goal.pending.is_some(), "another request does not settle the pending one");
        assert!(app.chat.goal.current(Some("chat-a"), epoch).is_none());

        // The matching clear applies the owner's answer.
        let _ = app.finish_goal(Reply { request: clear, op: Op::Clear, result: Ok(control("active", 2.0, "rev-3")) });
        assert!(app.chat.goal.pending.is_none());
        assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-3");

        // A clear whose window generation moved on settles nothing.
        let moved = make("rev-3", epoch + 1, "chat-a");
        app.chat.goal.pending = Some(moved.clone());
        let _ = app.finish_goal(Reply { request: moved, op: Op::Clear, result: Ok(control("done", 3.0, "rev-4")) });
        assert!(app.chat.goal.pending.is_none());
        assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-3");
        // A chat that is not ready owns nothing either.
        let late = make("rev-5", epoch, "chat-a");
        app.chat.goal.pending = Some(late.clone());
        app.chat.ready = false;
        let _ = app.finish_goal(Reply { request: late, op: Op::Clear, result: Ok(control("done", 3.0, "rev-5")) });
        assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-3");
    }

    #[tokio::test]
    async fn the_composer_offers_dismiss_only_for_a_fresh_idle_goal() {
        if !in_isolated_profile() {
            return;
        }
        let (mut app, _) = opened();
        let now = now_ms();
        let at = |app: &mut Mercury, updated_at: f64| {
            app.chat.goal.learn(&control("paused", updated_at, "rev-1"), "chat-a", app.run_id, now);
        };
        let closes = |texts: &[String]| texts.iter().filter(|text| text.as_str() == "\u{ea76}").count();
        at(&mut app, now as f64 / 1000.0);
        let texts = element_texts(app.composer_view());
        assert!(texts.iter().any(|text| text.contains("Goal paused")), "{texts:?}");
        let without = closes(&texts);

        // An idle goal gains the dismiss control; a fresh one does not.
        at(&mut app, 1.0);
        let texts = element_texts(app.composer_view());
        assert!(texts.iter().any(|text| text.contains("Goal paused")), "{texts:?}");
        assert_eq!(closes(&texts), without + 1, "an idle goal offers one more close control: {texts:?}");
        assert!(app.chat.goal.can_dismiss(app.chat.session_id(), app.run_id, now, false));

        // No goal, no row.
        app.chat.goal.reset();
        let texts = element_texts(app.composer_view());
        assert!(!texts.iter().any(|text| text.contains("Goal")), "{texts:?}");
        assert_eq!(closes(&texts), without);
    }
}
