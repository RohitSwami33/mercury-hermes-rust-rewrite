//! Per-connection request dispatch.
//!
//! Requests arrive in wire order. Everything that transitions state, controls a turn or
//! reads control state runs on one ordered lane, so a client's ordering expectations
//! hold. Independent read projections run beside that lane, bounded, so a slow read
//! cannot hold up admission of a later prompt on the same socket.

use std::future::Future;
use std::sync::Arc;

use mercury_engine::CancellationToken;
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc};

use super::SocketReply;

/// How many independent reads may run beside the ordered lane on one connection.
pub(super) const MAX_CONCURRENT_READS: usize = 4;

/// Resolving a cold session can load it and evict another session. Only
/// parallelize session projections on this socket's existing subscriptions.
fn independent_read(request: &serde_json::Result<Value>, live: impl Fn(&str) -> bool) -> bool {
    let Ok(frame) = request else { return false };
    match frame["method"].as_str() {
        Some("session.events.stats" | "session.search") => true,
        Some("session.usage" | "session.context_breakdown" | "session.stats") => {
            frame["params"]["session_id"].as_str().is_some_and(live)
        }
        _ => false,
    }
}

fn request_method(request: &serde_json::Result<Value>) -> Option<&str> {
    request.as_ref().ok()?["method"].as_str()
}

/// Serve one connection's request queue until it closes or the connection stops.
///
/// Workers acquire their permits off the ordered lane. Permit waiters are
/// bounded by one input queue, so a burst can still be backpressured.
pub(super) async fn dispatch_requests<H, F>(
    mut queued: mpsc::Receiver<serde_json::Result<Value>>,
    replies: mpsc::Sender<SocketReply>,
    stop: CancellationToken,
    live: impl Fn(&str) -> bool,
    handle: H,
) where
    H: Fn(serde_json::Result<Value>) -> F + Clone + Send + 'static,
    F: Future<Output = Option<SocketReply>> + Send + 'static,
{
    let reads = Arc::new(Semaphore::new(MAX_CONCURRENT_READS));
    let bound = MAX_CONCURRENT_READS + queued.max_capacity();
    let mut workers = tokio::task::JoinSet::new();
    loop {
        let request = tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = replies.closed() => break,
            Some(_) = workers.join_next() => continue,
            request = queued.recv(), if workers.len() < bound => request,
        };
        let Some(request) = request else { break };
        if !independent_read(&request, &live) {
            // A pending projection must not reopen a session after we release it.
            if matches!(
                request_method(&request),
                Some("session.close" | "session.detach" | "session.resume" | "session.activate")
            ) {
                while !workers.is_empty() {
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => return,
                        _ = replies.closed() => return,
                        _ = workers.join_next() => {}
                    }
                }
            }
            if let Some(reply) = handle(request).await
                && replies.send(reply).await.is_err()
            {
                break;
            }
            continue;
        }
        let reads = reads.clone();
        let handle = handle.clone();
        let replies = replies.clone();
        let stop = stop.clone();
        workers.spawn(async move {
            tokio::select! {
                biased;
                _ = stop.cancelled() => {}
                _ = async move {
                    let Ok(_permit) = reads.acquire().await else { return };
                    if let Some(reply) = handle(request).await {
                        let _ = replies.send(reply).await;
                    }
                } => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    fn request(id: u64, method: &str) -> serde_json::Result<Value> {
        Ok(json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"session_id":"live"}}))
    }

    fn reply(id: u64) -> SocketReply {
        SocketReply { frame: json!({"jsonrpc":"2.0","id":id}).into(), resume: None }
    }

    fn id_of(request: &serde_json::Result<Value>) -> u64 {
        request.as_ref().unwrap()["id"].as_u64().unwrap()
    }

    fn method_of(request: &serde_json::Result<Value>) -> String {
        request_method(request).unwrap_or_default().to_owned()
    }

    /// A handler-side barrier: `enter` counts the request and waits for `open`.
    #[derive(Clone)]
    struct Gate {
        release: Arc<Semaphore>,
    }

    impl Gate {
        fn new() -> Self {
            Self { release: Arc::new(Semaphore::new(0)) }
        }
        async fn enter(&self, started: &AtomicUsize) {
            started.fetch_add(1, Ordering::SeqCst);
            let _ = self.release.acquire().await;
        }
        fn open(&self, slots: usize) {
            self.release.add_permits(slots);
        }
    }

    async fn wait_starts(started: &AtomicUsize, count: usize) {
        timeout(Duration::from_secs(5), async {
            while started.load(Ordering::SeqCst) < count {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the expected reads start");
    }

    /// Run the dispatcher over a fresh queue, returning the client end and the reply stream.
    fn serve<H, F>(
        handle: H,
    ) -> (
        mpsc::Sender<serde_json::Result<Value>>,
        mpsc::Receiver<SocketReply>,
        CancellationToken,
        tokio::task::JoinHandle<()>,
    )
    where
        H: Fn(serde_json::Result<Value>) -> F + Clone + Send + 'static,
        F: Future<Output = Option<SocketReply>> + Send + 'static,
    {
        let (requests, queued) = mpsc::channel(8);
        let (replies, delivered) = mpsc::channel(8);
        let stop = CancellationToken::new();
        let dispatch = tokio::spawn(dispatch_requests(queued, replies, stop.clone(), |id| id == "live", handle));
        (requests, delivered, stop, dispatch)
    }

    #[test]
    fn only_projection_reads_leave_the_ordered_lane() {
        for method in [
            "session.usage",
            "session.context_breakdown",
            "session.stats",
            "session.events.stats",
            "session.search",
        ] {
            assert!(independent_read(&request(1, method), |s| s == "live"), "{method}");
        }
        for method in [
            "prompt.submit",
            "session.status",
            "session.resume",
            "session.activate",
            "session.history",
            "session.create",
            "session.close",
            "session.detach",
            "session.control.read",
            "session.search.rebuild",
            "approval.pending",
            "approval.respond",
            "session.interrupt",
            "gateway.ping",
            "",
        ] {
            assert!(!independent_read(&request(1, method), |_| true), "{method} keeps wire order");
        }
        for method in ["session.usage", "session.stats", "session.context_breakdown"] {
            assert!(!independent_read(&request(1, method), |_| false), "cold {method}");
            let missing = Ok(json!({"method":method,"params":{}}));
            assert!(!independent_read(&missing, |_| true));
        }
    }

    #[tokio::test]
    async fn a_slow_projection_does_not_delay_a_later_prompt() {
        let gate = Gate::new();
        let started = Arc::new(AtomicUsize::new(0));
        let admitted = Arc::new(Semaphore::new(0));
        let handle = {
            let (gate, started, admitted) = (gate.clone(), started.clone(), admitted.clone());
            move |request: serde_json::Result<Value>| {
                let (id, method) = (id_of(&request), method_of(&request));
                let (gate, started, admitted) = (gate.clone(), started.clone(), admitted.clone());
                async move {
                    match method.as_str() {
                        "session.usage" => gate.enter(&started).await,
                        "prompt.submit" => admitted.add_permits(1),
                        _ => {}
                    }
                    Some(reply(id))
                }
            }
        };
        let (requests, mut delivered, _stop, dispatch) = serve(handle);
        requests.send(request(1, "session.usage")).await.unwrap();
        wait_starts(&started, 1).await;
        requests.send(request(2, "prompt.submit")).await.unwrap();
        // Admission: the prompt's handler runs while the projection is still held.
        let _admitted = timeout(Duration::from_secs(5), admitted.acquire())
            .await
            .expect("the prompt is admitted while the projection is held")
            .unwrap();
        // First visible output: its reply reaches the client before the projection answers.
        let first = timeout(Duration::from_secs(5), delivered.recv())
            .await
            .expect("the prompt is answered")
            .unwrap();
        assert_eq!(first.frame.value["id"], json!(2));
        assert!(delivered.try_recv().is_err(), "the held projection has not answered");
        gate.open(1);
        let second = timeout(Duration::from_secs(5), delivered.recv())
            .await
            .expect("the projection is answered")
            .unwrap();
        assert_eq!(second.frame.value["id"], json!(1));
        drop(requests);
        timeout(Duration::from_secs(5), dispatch)
            .await
            .expect("dispatch finished")
            .unwrap();
    }

    #[tokio::test]
    async fn a_state_transition_keeps_wire_order() {
        let gate = Gate::new();
        let started = Arc::new(AtomicUsize::new(0));
        let admitted = Arc::new(Semaphore::new(0));
        let handle = {
            let (gate, started, admitted) = (gate.clone(), started.clone(), admitted.clone());
            move |request: serde_json::Result<Value>| {
                let (id, method) = (id_of(&request), method_of(&request));
                let (gate, started, admitted) = (gate.clone(), started.clone(), admitted.clone());
                async move {
                    match method.as_str() {
                        "session.resume" => gate.enter(&started).await,
                        "prompt.submit" => admitted.add_permits(1),
                        _ => {}
                    }
                    Some(reply(id))
                }
            }
        };
        let (requests, mut delivered, _stop, dispatch) = serve(handle);
        requests.send(request(1, "session.resume")).await.unwrap();
        wait_starts(&started, 1).await;
        requests.send(request(2, "prompt.submit")).await.unwrap();
        assert!(
            timeout(Duration::from_millis(250), admitted.acquire()).await.is_err(),
            "a state transition holds the lane"
        );
        gate.open(1);
        let first = timeout(Duration::from_secs(5), delivered.recv()).await.unwrap().unwrap();
        assert_eq!(first.frame.value["id"], json!(1));
        let second = timeout(Duration::from_secs(5), delivered.recv()).await.unwrap().unwrap();
        assert_eq!(second.frame.value["id"], json!(2));
        drop(requests);
        timeout(Duration::from_secs(5), dispatch).await.expect("dispatch finished").unwrap();
    }

    #[tokio::test]
    async fn concurrent_reads_deliver_by_request_id_not_start_order() {
        let gate = Gate::new();
        let started = Arc::new(AtomicUsize::new(0));
        let handle = {
            let (gate, started) = (gate.clone(), started.clone());
            move |request: serde_json::Result<Value>| {
                let (id, method) = (id_of(&request), method_of(&request));
                let (gate, started) = (gate.clone(), started.clone());
                async move {
                    if method == "session.usage" {
                        gate.enter(&started).await;
                    }
                    Some(reply(id))
                }
            }
        };
        let (requests, mut delivered, _stop, dispatch) = serve(handle);
        requests.send(request(1, "session.usage")).await.unwrap();
        wait_starts(&started, 1).await;
        requests.send(request(2, "session.stats")).await.unwrap();
        let fast = timeout(Duration::from_secs(5), delivered.recv()).await.unwrap().unwrap();
        assert_eq!(fast.frame.value["id"], json!(2), "the fast read answers first");
        gate.open(1);
        let slow = timeout(Duration::from_secs(5), delivered.recv()).await.unwrap().unwrap();
        assert_eq!(slow.frame.value["id"], json!(1));
        drop(requests);
        timeout(Duration::from_secs(5), dispatch).await.expect("dispatch finished").unwrap();
    }

    #[tokio::test]
    async fn reads_wait_for_a_slot_past_the_cap() {
        assert_eq!(MAX_CONCURRENT_READS, 4, "the documented cap");
        let gate = Gate::new();
        let started = Arc::new(AtomicUsize::new(0));
        let handle = {
            let (gate, started) = (gate.clone(), started.clone());
            move |request: serde_json::Result<Value>| {
                let (id, method) = (id_of(&request), method_of(&request));
                let (gate, started) = (gate.clone(), started.clone());
                async move {
                    if method == "session.usage" {
                        gate.enter(&started).await;
                    }
                    Some(reply(id))
                }
            }
        };
        let (requests, mut delivered, _stop, dispatch) = serve(handle);
        for id in 0..MAX_CONCURRENT_READS as u64 {
            requests.send(request(id, "session.usage")).await.unwrap();
        }
        wait_starts(&started, MAX_CONCURRENT_READS).await;
        requests.send(request(99, "session.usage")).await.unwrap();
        requests.send(request(100, "prompt.submit")).await.unwrap();
        let prompt = timeout(Duration::from_secs(5), delivered.recv())
            .await
            .expect("a waiting read must not stall prompt admission")
            .unwrap();
        assert_eq!(prompt.frame.value["id"], json!(100));
        assert_eq!(
            started.load(Ordering::SeqCst),
            MAX_CONCURRENT_READS,
            "a read past the cap waits for a slot"
        );
        gate.open(1);
        wait_starts(&started, MAX_CONCURRENT_READS + 1).await;
        gate.open(MAX_CONCURRENT_READS);
        drop(requests);
        timeout(Duration::from_secs(5), dispatch).await.expect("dispatch finished").unwrap();
    }

    #[tokio::test]
    async fn a_full_read_backlog_applies_backpressure_and_stops_on_disconnect() {
        let started = Arc::new(AtomicUsize::new(0));
        let gate = Gate::new();
        let count = started.clone();
        let (requests, mut delivered, stop, dispatch) = serve(move |request| {
            let (gate, count) = (gate.clone(), count.clone());
            async move {
                gate.enter(&count).await;
                Some(reply(id_of(&request)))
            }
        });
        // Four active, eight waiting for permits, eight still in the reader's queue.
        timeout(Duration::from_secs(5), async {
            for id in 0..20 {
                requests.send(request(id, "session.usage")).await.unwrap();
            }
            wait_starts(&started, 4).await;
        })
        .await
        .expect("a bounded burst fits");
        assert!(timeout(Duration::from_millis(250), requests.reserve()).await.is_err());
        assert_eq!(started.load(Ordering::SeqCst), 4);
        stop.cancel();
        timeout(Duration::from_secs(5), dispatch).await.unwrap().unwrap();
        assert!(timeout(Duration::from_secs(5), delivered.recv()).await.unwrap().is_none());
        assert_eq!(started.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn a_subscription_change_waits_for_pending_reads() {
        for method in ["session.close", "session.detach", "session.activate", "session.resume"] {
            let gate = Gate::new();
            let started = Arc::new(AtomicUsize::new(0));
            let (hold, count) = (gate.clone(), started.clone());
            let (requests, mut delivered, _stop, dispatch) = serve(move |request| {
                let (hold, count) = (hold.clone(), count.clone());
                async move {
                    if id_of(&request) == 1 {
                        hold.enter(&count).await;
                    }
                    Some(reply(id_of(&request)))
                }
            });
            requests.send(request(1, "session.usage")).await.unwrap();
            wait_starts(&started, 1).await;
            requests.send(request(2, method)).await.unwrap();
            assert!(timeout(Duration::from_millis(100), delivered.recv()).await.is_err(), "{method}");
            gate.open(1);
            for id in [1, 2] {
                let next = timeout(Duration::from_secs(5), delivered.recv()).await.unwrap().unwrap();
                assert_eq!(next.frame.value["id"], json!(id));
            }
            drop(requests);
            timeout(Duration::from_secs(5), dispatch).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn a_revoked_connection_drops_an_in_flight_read() {
        let gate = Gate::new();
        let started = Arc::new(AtomicUsize::new(0));
        let handle = {
            let (gate, started) = (gate.clone(), started.clone());
            move |request: serde_json::Result<Value>| {
                let (id, method) = (id_of(&request), method_of(&request));
                let (gate, started) = (gate.clone(), started.clone());
                async move {
                    if method == "session.usage" {
                        gate.enter(&started).await;
                    }
                    Some(reply(id))
                }
            }
        };
        let (requests, mut delivered, stop, dispatch) = serve(handle);
        requests.send(request(1, "session.usage")).await.unwrap();
        wait_starts(&started, 1).await;
        stop.cancel();
        timeout(Duration::from_secs(5), dispatch)
            .await
            .expect("dispatch stops on revocation")
            .unwrap();
        gate.open(1);
        let late = timeout(Duration::from_millis(300), delivered.recv()).await;
        assert!(matches!(late, Err(_) | Ok(None)), "a revoked read sends no reply");
        drop(requests);
    }

    #[tokio::test]
    async fn a_closed_reply_stream_stops_the_ordered_lane() {
        let reached = Arc::new(Semaphore::new(0));
        let handle = {
            let reached = reached.clone();
            move |request: serde_json::Result<Value>| {
                let (id, method) = (id_of(&request), method_of(&request));
                let reached = reached.clone();
                async move {
                    if method == "session.info" {
                        reached.add_permits(1);
                    }
                    Some(reply(id))
                }
            }
        };
        let (requests, delivered, _stop, dispatch) = serve(handle);
        requests.try_send(request(1, "session.history")).unwrap();
        requests.try_send(request(2, "session.info")).unwrap();
        drop(delivered);
        timeout(Duration::from_secs(5), dispatch)
            .await
            .expect("dispatch stops when the writer is gone")
            .unwrap();
        assert!(
            timeout(Duration::from_millis(250), reached.acquire()).await.is_err(),
            "a request behind a failed reply is not dispatched"
        );
    }

    #[tokio::test]
    async fn a_malformed_frame_is_answered_before_the_next_request() {
        let handle = |request: serde_json::Result<Value>| async move {
            Some(match request {
                Ok(frame) => reply(frame["id"].as_u64().unwrap()),
                Err(_) => SocketReply {
                    frame: json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700}}).into(),
                    resume: None,
                },
            })
        };
        let (requests, mut delivered, _stop, dispatch) = serve(handle);
        requests
            .send(Err(serde_json::Error::io(std::io::Error::other("bad frame"))))
            .await
            .unwrap();
        let answer = timeout(Duration::from_secs(5), delivered.recv())
            .await
            .expect("a malformed frame is answered")
            .unwrap();
        assert_eq!(answer.frame.value["error"]["code"], json!(-32700));
        requests.send(request(7, "session.info")).await.unwrap();
        let next = timeout(Duration::from_secs(5), delivered.recv()).await.unwrap().unwrap();
        assert_eq!(next.frame.value["id"], json!(7));
        drop(requests);
        timeout(Duration::from_secs(5), dispatch).await.expect("dispatch finished").unwrap();
    }
}
