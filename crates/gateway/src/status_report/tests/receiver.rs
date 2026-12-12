use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::{Request, State as ServiceState},
    http::Response,
    routing::any,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

struct RequestSeen {
    uri: String,
    method: String,
    headers: HeaderMap,
    body: Bytes,
    answer: oneshot::Sender<Response<String>>,
}

async fn receive(
    ServiceState(out): ServiceState<mpsc::UnboundedSender<RequestSeen>>,
    request: Request,
) -> Response<String> {
    let (parts, stream) = request.into_parts();
    let body = axum::body::to_bytes(stream, 8192).await.unwrap();
    let (answer, response) = oneshot::channel();
    let _ = out.send(RequestSeen {
        uri: parts.uri.to_string(),
        method: parts.method.to_string(),
        headers: parts.headers,
        body,
        answer,
    });
    response
        .await
        .unwrap_or_else(|_| Response::new(String::new()))
}

struct Receiver {
    target: Arc<Target>,
    client: reqwest::Client,
    requests: mpsc::UnboundedReceiver<RequestSeen>,
    server: tokio::task::JoinHandle<()>,
}
impl Drop for Receiver {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Receiver {
    async fn new() -> Self {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert.pem().into_bytes(),
            signing_key.serialize_pem().into_bytes(),
        )
        .await
        .unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (out, requests) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            axum_server::tls_rustls::from_tcp_rustls(listener, tls)
                .unwrap()
                .serve(
                    Router::new()
                        .fallback(any(receive))
                        .with_state(out)
                        .into_make_service(),
                )
                .await
                .unwrap();
        });
        let target = Arc::new(
            Target::parse(&format!(
                "https://{addr}/report?zone=a%2Bb&t=a+b%2Fc%3D#private"
            ))
            .unwrap(),
        );
        let client = target::client()
            .add_root_certificate(reqwest::Certificate::from_der(cert.der().as_ref()).unwrap())
            .build()
            .unwrap();
        Self {
            target,
            client,
            requests,
            server,
        }
    }
    async fn next(&mut self) -> RequestSeen {
        timeout(Duration::from_secs(10), self.requests.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn tls_post_keeps_the_stamp_out_of_the_url_and_refuses_redirects() {
    let mut receiver = Receiver::new().await;
    let (target, client) = (receiver.target.clone(), receiver.client.clone());
    let task =
        tokio::spawn(async move { target.post(&client, b"{}", Duration::from_secs(3)).await });
    let request = receiver.next().await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.uri, "/report?zone=a%2Bb");
    assert_eq!(request.headers["authorization"], "Bearer a+b/c=");
    assert_eq!(request.headers["content-type"], "application/json");
    assert_eq!(
        request.headers["user-agent"],
        "mercury-gateway-status-report/1"
    );
    request
        .answer
        .send(
            Response::builder()
                .status(307)
                .header("location", "/other")
                .body(String::new())
                .unwrap(),
        )
        .unwrap();
    assert_eq!(task.await.unwrap(), Reply::Refused);
    assert!(receiver.requests.try_recv().is_err());
}

#[tokio::test]
async fn failed_beat_reuses_its_bytes_and_drain_finishes_with_a_stalled_receiver() {
    let home = tempfile::tempdir().unwrap();
    let gateway = crate::Gateway::start(crate::GatewayConfig::new(
        home.path(),
        mercury_engine::Config::from_env(),
    ))
    .await
    .unwrap();
    let mut receiver = Receiver::new().await;
    let leases = home.path().join("leases");
    let task = tokio::spawn(run(
        Arc::downgrade(&gateway.shared),
        receiver.target.clone(),
        leases.clone(),
        receiver.client.clone(),
        gateway.shared.admission_paused.clone(),
        gateway.shared.shutdown.clone(),
    ));
    let first = receiver.next().await;
    let body: Value = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(body["seq"], 1);
    assert_eq!(body["kind"], "beat");
    assert_eq!(body["boot_id"].as_str().unwrap().len(), 32);
    assert!(receiver.target.try_lease(&leases).is_err());
    first
        .answer
        .send(Response::builder().status(502).body(String::new()).unwrap())
        .unwrap();
    let retry = receiver.next().await;
    assert_eq!(retry.body, first.body);

    gateway.shared.start_drain(Duration::ZERO).unwrap();
    let last = receiver.next().await;
    let final_body: Value = serde_json::from_slice(&last.body).unwrap();
    assert_eq!(final_body["seq"], 2);
    assert_eq!(final_body["kind"], "beat");
    assert_eq!(final_body["boot_id"], body["boot_id"]);
    assert_eq!(final_body["status"]["gateway_state"], "draining");
    // Both open replies remain unanswered. Neither gets to hold the owner lock indefinitely.
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(receiver.requests.try_recv().is_err());
    assert!(receiver.target.try_lease(&leases).is_ok());
    gateway.shutdown().await.unwrap();
}
