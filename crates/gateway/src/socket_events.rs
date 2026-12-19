//! Fair, bounded event delivery lanes for one WebSocket.
//!
//! The writer uses a separate queue for control replies. Each session has an
//! independent backlog and can recover from overflow on the same socket.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use tokio::sync::Notify;

pub(crate) mod client_mcp;

const MAX_PENDING_EVENTS: usize = 256;
const MAX_PENDING_BYTES: usize = 512 * 1024;
const MAX_REPLAY_POSITIONS: usize = 256;

/// The replay boundary observed by one socket before it attached a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReplayPosition {
    pub epoch: String,
    pub sequence: u64,
    pub snapshot_required: bool,
}

#[derive(Default)]
pub(super) struct SocketEvents {
    state: Mutex<State>,
    ready: Notify,
}

#[derive(Default)]
struct State {
    streams: HashMap<String, Stream>,
    /// Session IDs which currently have exactly one turn in the writer's
    /// round-robin schedule.
    scheduled: VecDeque<String>,
    /// Insertion order makes the capacity policy explicit and deterministic.
    replay: VecDeque<(String, ReplayPosition)>,
    replay_cutoff_evicted: bool,
    /// Increments for every new stream, including a remove/recreate of the
    /// same session ID.  It is deliberately socket-local.
    next_generation: u64,
}

struct Stream {
    requests: client_mcp::Requests,
    generation: u64,
    paused: bool,
    overflowed: bool,
    frames: VecDeque<Arc<str>>,
    bytes: usize,
    scheduled: bool,
}

impl Stream {
    fn empty(generation: u64, paused: bool) -> Self {
        Self {
            generation,
            paused,
            overflowed: false,
            requests: client_mcp::Requests::default(),
            frames: VecDeque::new(),
            bytes: 0,
            scheduled: false,
        }
    }

    fn accepts(&self, bytes: usize) -> bool {
        self.frames.len() < MAX_PENDING_EVENTS
            && self
                .bytes
                .checked_add(bytes)
                .is_some_and(|total| total <= MAX_PENDING_BYTES)
    }
}

impl SocketEvents {
    /// Remember the replay result only until this socket consumes it at a
    /// later `session.resume`.  Replacing a session's entry refreshes its
    /// insertion position, so a busy socket cannot pin stale boundaries.
    pub(super) fn remember_replay(&self, sid: &str, position: ReplayPosition) {
        let mut state = lock(&self.state);
        state.replay.retain(|(saved, _)| saved != sid);
        while state.replay.len() >= MAX_REPLAY_POSITIONS {
            state.replay.pop_front();
            state.replay_cutoff_evicted = true;
        }
        state.replay.push_back((sid.to_owned(), position));
    }

    /// Return a saved position and whether an absent position may have been evicted.
    pub(super) fn take_replay(&self, sid: &str) -> (Option<ReplayPosition>, bool) {
        let mut state = lock(&self.state);
        let position = state
            .replay
            .iter()
            .position(|(saved, _)| saved == sid)
            .and_then(|index| state.replay.remove(index))
            .map(|(_, position)| position);
        let missing_cutoff = position.is_none() && state.replay_cutoff_evicted;
        (position, missing_cutoff)
    }

    /// A paused subscription is live: it has already reserved its stream but
    /// begins publishing after the writer sends its RPC reply.
    pub(super) fn is_live(&self, sid: &str) -> bool {
        lock(&self.state)
            .streams
            .get(sid)
            .is_some_and(|stream| !stream.overflowed)
    }

    pub(super) fn has_gap(&self, sid: &str) -> bool {
        lock(&self.state)
            .streams
            .get(sid)
            .is_some_and(|stream| stream.overflowed)
    }

    /// Install a stream paused behind its resume reply. An oversized tail
    /// creates an empty stream and asks the caller to return a fresh snapshot.
    pub(super) fn attach(&self, sid: &str, frames: Vec<Arc<str>>) -> bool {
        let bytes = frames
            .iter()
            .try_fold(0usize, |total, frame| total.checked_add(frame.len()));
        let fits = frames.len() <= MAX_PENDING_EVENTS
            && bytes.is_some_and(|total| total <= MAX_PENDING_BYTES);

        let mut state = lock(&self.state);
        state.scheduled.retain(|saved| saved != sid);
        let mut stream = Stream::empty(next_generation(&mut state), true);
        if fits {
            stream.bytes = bytes.expect("a fitting frame list has a byte total");
            stream.frames = frames.into();
        }
        state.streams.insert(sid.to_owned(), stream);
        fits
    }

    /// Ensure ordinary live events have a lane.  In particular, do not turn a
    /// gap into a live stream until a later resume has explicitly replaced it.
    pub(super) fn ensure_attached(&self, sid: &str) {
        let mut state = lock(&self.state);
        if !state.streams.contains_key(sid) {
            let generation = next_generation(&mut state);
            state
                .streams
                .insert(sid.to_owned(), Stream::empty(generation, false));
        }
    }

    /// The current reply barrier token, if this stream still waits behind its
    /// resume reply.  A later attach always has a distinct token.
    pub(super) fn paused_generation(&self, sid: &str) -> Option<u64> {
        lock(&self.state)
            .streams
            .get(sid)
            .and_then(|stream| stream.paused.then_some(stream.generation))
    }

    /// Release the reply barrier only if the writer has sent the reply for
    /// this exact attachment.  An old queued reply must not release a
    /// replacement stream for the same session ID.
    pub(super) fn unpause(&self, sid: &str, generation: u64) {
        let notify = {
            let mut state = lock(&self.state);
            let Some(stream) = state.streams.get_mut(sid) else {
                return;
            };
            if stream.generation != generation {
                return;
            }
            stream.paused = false;
            schedule(&mut state, sid)
        };
        if notify {
            self.ready.notify_one();
        }
    }

    /// Drop all delivery and replay state when this socket releases a session.
    pub(super) fn remove(&self, sid: &str) {
        let mut state = lock(&self.state);
        state.streams.remove(sid);
        state.scheduled.retain(|saved| saved != sid);
        state.replay.retain(|(saved, _)| saved != sid);
    }

    /// Add a normal event without awaiting.  A full lane is converted into a
    /// single unsequenced recovery gap and remains paused for normal events
    /// until `attach` replaces it on a later resume.
    pub(super) fn publish(&self, sid: &str, frame: Arc<str>, gap: impl FnOnce() -> Arc<str>) {
        let notify = {
            let mut state = lock(&self.state);
            let Some(stream) = state.streams.get_mut(sid) else {
                return;
            };
            if stream.overflowed {
                return;
            }
            if stream.accepts(frame.len()) {
                stream.bytes += frame.len();
                stream.frames.push_back(frame);
            } else {
                stream.frames.clear();
                stream.bytes = 0;
                stream.overflowed = true;
                stream.requests = client_mcp::Requests::default();
                let gap = gap();
                stream.bytes = gap.len();
                stream.frames.push_back(gap);
            }
            schedule(&mut state, sid)
        };
        if notify {
            self.ready.notify_one();
        }
    }

    /// Take one frame from the next ready subscription.  A stream is
    /// requeued only after one frame, which prevents a burst from monopolizing
    /// the writer.  The only await is on `Notify`; cancelling a pending call
    /// therefore cannot remove a queued frame.
    pub(super) async fn next(&self) -> Arc<str> {
        loop {
            // Register before inspecting state so an enqueue between the
            // inspection and await leaves a notification permit behind.
            let notified = self.ready.notified();
            if let Some(frame) = self.take_next() {
                return frame;
            }
            notified.await;
        }
    }

    fn take_next(&self) -> Option<Arc<str>> {
        let mut state = lock(&self.state);
        while let Some(sid) = state.scheduled.pop_front() {
            let Some(stream) = state.streams.get_mut(&sid) else {
                continue;
            };
            if !stream.scheduled {
                continue;
            }
            stream.scheduled = false;
            if stream.paused {
                continue;
            }
            let Some(frame) = stream.frames.pop_front() else {
                continue;
            };
            stream.bytes = stream.bytes.saturating_sub(frame.len());
            let requeue = !stream.frames.is_empty();
            if requeue {
                stream.scheduled = true;
            }
            if requeue {
                state.scheduled.push_back(sid);
            }
            return Some(frame);
        }
        None
    }
}

fn schedule(state: &mut State, sid: &str) -> bool {
    let should_schedule = state.streams.get_mut(sid).is_some_and(|stream| {
        if stream.paused || stream.scheduled || stream.frames.is_empty() {
            false
        } else {
            stream.scheduled = true;
            true
        }
    });
    if should_schedule {
        state.scheduled.push_back(sid.to_owned());
    }
    should_schedule
}

fn next_generation(state: &mut State) -> u64 {
    state.next_generation = state
        .next_generation
        .checked_add(1)
        .expect("socket event stream generation exhausted");
    state.next_generation
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: &str) -> Arc<str> {
        Arc::from(value)
    }

    #[tokio::test]
    async fn takes_one_ready_frame_per_stream_in_rotation() {
        let events = SocketEvents::default();
        events.ensure_attached("a");
        events.ensure_attached("b");
        events.publish("a", frame("a1"), || frame("gap"));
        events.publish("a", frame("a2"), || frame("gap"));
        events.publish("b", frame("b1"), || frame("gap"));

        assert_eq!(&*events.next().await, "a1");
        assert_eq!(&*events.next().await, "b1");
        assert_eq!(&*events.next().await, "a2");
    }

    #[tokio::test]
    async fn paused_tail_waits_for_reply_barrier() {
        let events = SocketEvents::default();
        assert!(events.attach("a", vec![frame("tail")]));
        assert!(events.is_live("a"));
        let generation = events.paused_generation("a").unwrap();
        events.unpause("a", generation);
        assert_eq!(&*events.next().await, "tail");
    }

    #[tokio::test]
    async fn late_reply_acknowledgement_cannot_release_a_replacement_stream() {
        let events = SocketEvents::default();
        assert!(events.attach("a", vec![frame("old")]));
        let old = events.paused_generation("a").unwrap();
        assert!(events.attach("a", vec![frame("new")]));
        let new = events.paused_generation("a").unwrap();
        assert_ne!(old, new);

        events.unpause("a", old);
        assert_eq!(events.paused_generation("a"), Some(new));
        events.unpause("a", new);
        assert_eq!(&*events.next().await, "new");
    }

    #[tokio::test]
    async fn overflow_keeps_one_gap_and_does_not_revive_until_reattach() {
        let events = SocketEvents::default();
        events.ensure_attached("a");
        for _ in 0..MAX_PENDING_EVENTS {
            events.publish("a", frame("event"), || frame("gap"));
        }
        events.publish("a", frame("overflow"), || frame("gap"));
        events.publish("a", frame("later"), || frame("second-gap"));

        assert!(!events.is_live("a"));
        assert_eq!(&*events.next().await, "gap");
        assert!(events.attach("a", vec![]));
        assert!(events.is_live("a"));
    }

    #[test]
    fn remembered_replay_is_bounded_and_consumed_once() {
        let events = SocketEvents::default();
        for sequence in 0..=MAX_REPLAY_POSITIONS {
            events.remember_replay(
                &format!("s{sequence}"),
                ReplayPosition {
                    epoch: "epoch".into(),
                    sequence: sequence as u64,
                    snapshot_required: false,
                },
            );
        }
        assert_eq!(events.take_replay("s0"), (None, true));
        let (position, missing_cutoff) = events.take_replay("s1");
        assert_eq!(position.unwrap().sequence, 1);
        assert!(!missing_cutoff);
        assert_eq!(events.take_replay("s1"), (None, true));
    }

    #[test]
    fn oversized_tail_requests_snapshot_but_keeps_an_empty_live_stream() {
        let events = SocketEvents::default();
        let frames = (0..=MAX_PENDING_EVENTS).map(|_| frame("x")).collect();
        assert!(!events.attach("a", frames));
        assert!(events.is_live("a"));
    }
}
