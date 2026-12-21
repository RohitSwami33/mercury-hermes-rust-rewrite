//! Submission identity: what makes a send a retry of an earlier one, and which turn an
//! interrupting retry names.
use serde_json::Value;

/// What a composer send does with a running reply: wait behind it, or replace the one it names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Delivery {
    Queue,
    Interrupt,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Origin {
    Composer,
    QuickEntry,
    Transcript,
}

pub(crate) struct PendingSubmission {
    pub(crate) id: String,
    pub(crate) params: Value,
    pub(crate) origin: Origin,
}

impl PendingSubmission {
    /// A retry is the same submission while the words and files are the same. The interrupt
    /// target is not part of the input: after a lost acknowledgement that turn may be gone.
    pub(crate) fn same_submission(&self, params: &Value, origin: Origin) -> bool {
        self.origin == origin && retry_shape(&self.params) == retry_shape(params)
    }

    /// The send names the turn it replaces, so its acknowledgement may be lost while that
    /// turn keeps running: the retry has to keep this submission identity.
    pub(crate) fn interrupts(&self) -> bool {
        self.params.get("interrupt_admission_id").is_some()
    }
}

/// The turn an interrupting retry names: the pending submission's own target when the words and
/// files are the same, because the turn that replaced it must never be stopped by a replay.
/// An interrupt that finished before its acknowledgement arrived leaves an idle composer holding an
/// uncertain replacement. Retrying that same draft goes out as the interrupt it was, with the
/// target it named, so the gateway replays the stored receipt or admits it as that replacement.
pub(crate) fn retry_interrupt(
    pending: Option<&PendingSubmission>,
    params: &Value,
    origin: Origin,
    running: bool,
    stock: bool,
) -> Option<String> {
    if running || stock {
        return None;
    }
    let pending = pending.filter(|pending| pending.interrupts() && pending.same_submission(params, origin))?;
    pending.params["interrupt_admission_id"].as_str().map(str::to_owned)
}

pub(crate) fn kept_target(pending: Option<&PendingSubmission>, params: &Value, origin: Origin, target: &str) -> String {
    pending
        .filter(|pending| pending.same_submission(params, origin))
        .and_then(|pending| pending.params["interrupt_admission_id"].as_str())
        .map_or_else(|| target.to_owned(), str::to_owned)
}

/// The payload a retry names, without the interrupt target it happened to carry.
pub(crate) fn retry_shape(params: &Value) -> Value {
    let mut shape = params.clone();
    if let Some(object) = shape.as_object_mut() {
        object.remove("interrupt_admission_id");
    }
    shape
}
