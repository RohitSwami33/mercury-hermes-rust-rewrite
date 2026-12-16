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

/// Reads that only project committed state: each takes shared locks or none, never
/// transitions the session, and answers a snapshot rather than a value that depends on
/// an earlier request on the same socket. Control verbs, resumes and every mutation
/// stay on the ordered lane.
pub(super) fn independent_read(method: &str) -> bool {
    matches!(
        method,
        "session.usage"
            | "session.context_breakdown"
            | "session.stats"
            | "session.status"
            | "session.events.stats"
            | "session.search"
    )
}

fn request_method(request: &serde_json::Result<Value>) -> Option<&str> {
    request.as_ref().ok()?["method"].as_str()
}

/// Serve one connection's request queue until it closes or the connection stops.
///
/// The queue stays bounded, so a flooding client is still backpressured. A read that
/// finds every read slot busy waits for one instead of running on the ordered lane, so
/// the lane waits for the first read to finish rather than for the read behind it.
pub(super) async fn dispatch_requests<H, F>(
    mut queued: mpsc::Receiver<serde_json::Result<Value>>,
    replies: mpsc::Sender<SocketReply>,
    stop: CancellationToken,
    handle: H,
) where
    H: Fn(serde_json::Result<Value>) -> F + Clone + Send + 'static,
    F: Future<Output = Option<SocketReply>> + Send + 'static,
{
    let reads = Arc::new(Semaphore::new(MAX_CONCURRENT_READS));
    loop {
        let request = tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            request = queued.recv() => request,
        };
        let Some(request) = request else { break };
        if !request_method(&request).is_some_and(independent_read) {
            if let Some(reply) = handle(request).await
                && replies.send(reply).await.is_err()
            {
                break;
            }
            continue;
        }
        let permit = tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            permit = reads.clone().acquire_owned() => permit.ok(),
        };
        let Some(permit) = permit else { break };
        let handle = handle.clone();
        let replies = replies.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let reply = tokio::select! {
                biased;
                _ = stop.cancelled() => None,
                reply = handle(request) => reply,
            };
            if let Some(reply) = reply {
                let _ = replies.send(reply).await;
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
        Ok(json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}}))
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
        let dispatch = tokio::spawn(dispatch_requests(queued, replies, stop.clone(), handle));
        (requests, delivered, stop, dispatch)
    }

    #[test]
    fn only_projection_reads_leave_the_ordered_lane() {
        for method in [
            "session.usage",
            "session.context_breakdown",
            "session.stats",
            "session.status",
            "session.events.stats",
            "session.search",
        ] {
            assert!(independent_read(method), "{method} is a projection");
        }
        for method in [
            "prompt.submit",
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
            assert!(!independent_read(method), "{method} keeps wire order");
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
        let (requests, _delivered, _stop, dispatch) = serve(handle);
        for id in 0..MAX_CONCURRENT_READS as u64 {
            requests.send(request(id, "session.usage")).await.unwrap();
        }
        wait_starts(&started, MAX_CONCURRENT_READS).await;
        requests.send(request(99, "session.usage")).await.unwrap();
        sleep(Duration::from_millis(250)).await;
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
        drop(delivered);
        requests.send(request(1, "session.history")).await.unwrap();
        requests.send(request(2, "session.info")).await.unwrap();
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
