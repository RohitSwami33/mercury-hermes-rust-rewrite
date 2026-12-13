use super::*;
use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use std::{collections::VecDeque, sync::Arc};

// The pending challenge and the failure memo are process state, as in the Python agent.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Reply = (u16, Value, Option<&'static str>);

#[derive(Default)]
struct Script {
    create: VecDeque<Reply>,
    token: VecDeque<Reply>,
    status: VecDeque<Value>,
    calls: Vec<(String, Value)>,
}

struct Fake { portal: String, script: Arc<std::sync::Mutex<Script>>, _server: tokio::task::JoinHandle<()> }

impl Fake {
    async fn start() -> Self {
        async fn reply(script: &std::sync::Mutex<Script>, route: &str, body: Value) -> (axum::http::StatusCode, HeaderMap, Json<Value>) {
            let mut script = script.lock().unwrap();
            script.calls.push((route.into(), body));
            let next = match route {
                "create" => script.create.pop_front(),
                "token" => script.token.pop_front(),
                _ => Some((200, script.status.pop_front().unwrap_or(json!({"status":"none"})), None)),
            };
            let (status, body, retry) = next.unwrap_or((500, json!({}), None));
            let mut headers = HeaderMap::new();
            if let Some(retry) = retry { headers.insert("retry-after", retry.parse().unwrap()); }
            (axum::http::StatusCode::from_u16(status).unwrap(), headers, Json(body))
        }
        let script = Arc::new(std::sync::Mutex::new(Script::default()));
        let app = Router::new()
            .route("/api/anonymous/create", post(|State(s): State<Arc<std::sync::Mutex<Script>>>, Json(b): Json<Value>| async move { reply(&s, "create", b).await }))
            .route("/api/anonymous/token", post(|State(s): State<Arc<std::sync::Mutex<Script>>>, Json(b): Json<Value>| async move { reply(&s, "token", b).await }))
            .route("/api/anonymous/challenge/status", post(|State(s): State<Arc<std::sync::Mutex<Script>>>, Json(b): Json<Value>| async move { reply(&s, "status", b).await }))
            .with_state(script.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let portal = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        *LAST_FAILURE.lock().unwrap() = None;
        *PENDING.lock().unwrap() = None;
        Self { portal, script, _server: server }
    }
    fn calls(&self, route: &str) -> usize { self.script.lock().unwrap().calls.iter().filter(|(r, _)| r == route).count() }
}

const FRESH: Install = Install { signed_in: false, provider_configured: false };

fn fresh(dir: &std::path::Path, portal: &str) -> FreeTier {
    let tier = FreeTier::at(dir, portal).unwrap();
    tier.reserve().unwrap();
    tier
}
fn minted() -> Reply { (201, json!({"user_id":"u1","org_id":"o1","token":"anon_fixture","idle_ttl_days":30}), None) }
fn exchanged(host: &str) -> Reply { (200, json!({"access_token":"jwt-fixture","expires_in":900,"inference_base_url":host}), None) }

#[tokio::test]
async fn a_fresh_install_claims_the_trial_once_and_runs_on_the_welcome_host() {
    let _serial = SERIAL.lock().await;
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let used = FreeTier::at(dir.path(), &fake.portal).unwrap();
    assert_eq!(used.blocker(FRESH), Some("Mercury was used on this machine"), "no first-launch reservation");
    let tier = fresh(dir.path(), &fake.portal);
    assert!(tier.status(FRESH).enabled && !tier.status(FRESH).available, "claimable before the claim");
    for blocked in [Install { signed_in: true, ..FRESH }, Install { provider_configured: true, ..FRESH }] {
        assert!(tier.blocker(blocked).is_some());
        assert!(!tier.claim(blocked, false).await.unwrap().has_guest);
    }
    assert_eq!(fake.calls("create"), 0, "a blocked claim never reaches the service");

    fake.script.lock().unwrap().create.push_back(minted());
    let status = tier.claim(FRESH, false).await.unwrap();
    assert!(status.available && status.has_guest && status.notice_pending);
    // An exchange that names another host still routes to the welcome host only.
    fake.script.lock().unwrap().token.push_back(exchanged("https://elsewhere.example/v1"));
    let (token, base) = tier.inference().await.unwrap().unwrap();
    assert_eq!((token.as_str(), base.as_str()), ("jwt-fixture", crate::portal::WELCOME));
    tier.inference().await.unwrap().unwrap();
    assert_eq!(fake.calls("token"), 1, "a live token is reused");
    let exchange = &fake.script.lock().unwrap().calls.iter().find(|(r, _)| r == "token").unwrap().1.clone();
    assert_eq!((exchange["token"].as_str(), exchange["purpose"].as_str()), (Some("anon_fixture"), Some("inference")));

    assert!(tier.ack_notice().unwrap());
    assert!(!tier.status(FRESH).notice_pending);
    // Signing in replaces the identity; the claim is never made again for this OS user.
    tier.forget().unwrap();
    assert!(!tier.active() && tier.inference().await.unwrap().is_none());
    assert_eq!(tier.blocker(FRESH), Some("Mercury was used on this machine"));
    assert_eq!(fake.calls("create"), 1);
}

#[tokio::test]
async fn a_refused_claim_reports_its_code_and_waits_out_its_cooldown_unless_retried() {
    let _serial = SERIAL.lock().await;
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let tier = fresh(dir.path(), &fake.portal);
    fake.script.lock().unwrap().create.push_back((429, json!({"error":"temporarily_unavailable"}), Some("120")));
    let status = tier.claim(FRESH, false).await.unwrap();
    let failure = status.failure.clone().unwrap();
    assert_eq!((failure.error_code.as_str(), failure.retryable, failure.retry_after), (RATE_LIMITED, true, Some(120.0)));
    assert!(failure.error.contains("about 2 minutes"), "{}", failure.error);
    assert_eq!(status.to_json()["error_code"], RATE_LIMITED);
    let memo = tier.claim(FRESH, false).await.unwrap_err();
    assert_eq!(memo.downcast_ref::<Failure>().unwrap().error_code, RATE_LIMITED);
    assert_eq!(fake.calls("create"), 1, "inside the cooldown nothing is sent");
    // The user's own retry goes through, and a terminal refusal says so.
    fake.script.lock().unwrap().create.push_back((404, json!({"error":"not_found"}), None));
    let closed = tier.claim(FRESH, true).await.unwrap().failure.unwrap();
    assert_eq!((closed.error_code.as_str(), closed.retryable), (GATE_CLOSED, false));
    fake.script.lock().unwrap().create.push_back(minted());
    assert!(tier.claim(FRESH, true).await.unwrap().available);
}

#[tokio::test]
async fn a_browser_check_is_published_while_it_is_worked_then_the_exchange_retries() {
    let _serial = SERIAL.lock().await;
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let tier = Arc::new(fresh(dir.path(), &fake.portal));
    fake.script.lock().unwrap().create.push_back(minted());
    tier.claim(FRESH, false).await.unwrap();
    let url = format!("{}/challenge/abc", fake.portal);
    {
        let mut script = fake.script.lock().unwrap();
        script.token.push_back((428, json!({"error":"challenge_required","challenges":[
            {"type":"browser","url":"https://evil.example/c","required":true},
            {"type":"browser","url":url,"required":true,"interval":1,"expires_in":60}]}), None));
        script.token.push_back(exchanged(crate::portal::WELCOME));
        script.status.extend([json!({"status":"pending"}), json!({"status":"pending"}), json!({"status":"none"})]);
    }
    let worker = tokio::spawn({ let tier = tier.clone(); async move { tier.inference().await } });
    let mut seen = None;
    for _ in 0..50 {
        if let Some(challenge) = pending_challenge() { seen = Some(challenge); break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let seen = seen.expect("the check is published while it is pending");
    assert_eq!(seen.url, url, "only a URL on the portal's own origin is offered");
    assert_eq!(tier.status(FRESH).to_json()["challenge"]["url"], url);
    assert!(!record_challenge_outcome("https://evil.example/c", seen.attempt, "passed"));
    let (token, _) = worker.await.unwrap().unwrap().unwrap();
    assert_eq!(token, "jwt-fixture");
    assert!(pending_challenge().is_none(), "a finished check is no longer offered");
    assert_eq!(fake.calls("token"), 2);
}

#[tokio::test]
async fn a_challenge_off_the_portal_origin_or_a_dead_credential_ends_in_a_sign_in() {
    let _serial = SERIAL.lock().await;
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let tier = fresh(dir.path(), &fake.portal);
    fake.script.lock().unwrap().create.push_back(minted());
    tier.claim(FRESH, false).await.unwrap();
    fake.script.lock().unwrap().token.push_back((428, json!({"error":"challenge_required","message":"Sign in to keep going.","challenges":[{"type":"browser","url":"https://evil.example/c"}]}), None));
    let refused = tier.inference().await.unwrap_err();
    let refused = refused.downcast_ref::<Failure>().unwrap();
    assert_eq!((refused.error_code.as_str(), refused.error.as_str()), (SIGNIN_REQUIRED, "Sign in to keep going."));
    assert!(tier.active(), "a refusal keeps the identity");
    fake.script.lock().unwrap().token.push_back((404, json!({"error":"unknown_token"}), None));
    let dead = tier.inference().await.unwrap_err();
    assert_eq!(dead.downcast_ref::<Failure>().unwrap().error_code, CREDENTIAL_DEAD);
    assert!(!tier.active() && !tier.status(FRESH).enabled, "a lost claim is never made again");
}

#[test]
fn the_sign_in_offer_comes_due_once_per_finished_task() {
    let dir = tempfile::tempdir().unwrap();
    let tier = FreeTier::at(dir.path(), "http://127.0.0.1:1").unwrap();
    // Without the welcome trial the offer cannot show, due or not.
    tier.record_task_done(TRIAL_OFFER).unwrap();
    assert!(!tier.claim_offer(TRIAL_OFFER).unwrap());
    assert_eq!(tier.offer_due_in(TRIAL_OFFER).unwrap(), None);

    // The trial carries inference: the offer is due one delay after the task.
    tier.save(&Guest { token: "anon_fixture".into(), welcome_claim: true, ..Guest::default() }).unwrap();
    let due_in = tier.offer_due_in(TRIAL_OFFER).unwrap().expect("the offer is pending");
    assert!(due_in > 0 && (due_in as f64) <= OFFER_DELAY_S, "due in {due_in}s");
    assert!(!tier.claim_offer(TRIAL_OFFER).unwrap(), "not due yet");

    // Backdate the record past the delay: exactly one caller claims it.
    let path = dir.path().join("sign_in_offer.json");
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let past = Utc::now().timestamp() as f64 - OFFER_DELAY_S - 5.0;
    record["first_task_at"] = json!(past);
    record["last_task_at"] = json!(past);
    std::fs::write(&path, record.to_string()).unwrap();
    assert_eq!(tier.offer_due_in(TRIAL_OFFER).unwrap(), Some(0));
    assert!(tier.claim_offer(TRIAL_OFFER).unwrap());
    assert!(!tier.claim_offer(TRIAL_OFFER).unwrap(), "claimed once");
    assert_eq!(tier.offer_due_in(TRIAL_OFFER).unwrap(), None, "nothing finished since the offer");

    // A new finished task re-arms the offer behind the reoffer wait.
    tier.record_task_done(TRIAL_OFFER).unwrap();
    assert!(tier.offer_due_in(TRIAL_OFFER).unwrap().is_some_and(|due| due > 0));
    assert!(!tier.claim_offer(TRIAL_OFFER).unwrap());

    // The connector offer never shows here, and unknown kinds are refused.
    assert_eq!(tier.offer_due_in(CONNECTOR_OFFER).unwrap(), None);
    assert!(!tier.claim_offer(CONNECTOR_OFFER).unwrap());
    assert!(tier.claim_offer("billing").is_err());
}

#[test]
fn status_surfaces_the_offer_due_in() {
    let dir = tempfile::tempdir().unwrap();
    let tier = FreeTier::at(dir.path(), "http://127.0.0.1:1").unwrap();
    assert!(tier.status(FRESH).to_json().get("nudge_due_in").is_none(), "nothing pending");
    tier.save(&Guest { token: "anon_fixture".into(), welcome_claim: true, ..Guest::default() }).unwrap();
    tier.record_task_done(TRIAL_OFFER).unwrap();
    let status = tier.status(FRESH).to_json();
    let due = status["nudge_due_in"].as_u64().expect("the trial offer is pending");
    assert!(due > 0 && (due as f64) <= OFFER_DELAY_S, "due in {due}s");
    assert!(status.get("connector_nudge_due_in").is_none(), "the connector offer never shows here");
}

#[test]
fn a_blank_kind_means_the_trial_and_the_former_filename_migrates_on_write() {
    let dir = tempfile::tempdir().unwrap();
    let tier = FreeTier::at(dir.path(), "http://127.0.0.1:1").unwrap();
    tier.save(&Guest { token: "anon_fixture".into(), welcome_claim: true, ..Guest::default() }).unwrap();
    tier.record_task_done("").unwrap();
    assert_eq!(tier.offer_due_in("  ").unwrap(), tier.offer_due_in(TRIAL_OFFER).unwrap());
    assert!(dir.path().join("sign_in_offer.json").exists());

    // A record under the former name still reads, and the next write moves it.
    let legacy = dir.path().join("sign-in-offer.json");
    let current = dir.path().join("sign_in_offer.json");
    std::fs::rename(&current, &legacy).unwrap();
    assert!(tier.offer_due_in(TRIAL_OFFER).unwrap().is_some(), "the former name still reads");
    tier.record_task_done(TRIAL_OFFER).unwrap();
    assert!(current.exists(), "the write lands under the current name");
    assert!(!legacy.exists(), "the former name is dropped on write");
}

#[test]
fn a_task_stamped_in_the_offer_instant_still_counts_after_it() {
    // A task finishing in the very instant an offer was claimed must not
    // collapse onto the claim: the due check reads last_task_at <=
    // last_offered_at as nothing new finished, losing the re-arm.
    let mut record = OfferRecord { first_task_at: 100.0, last_task_at: 100.0, offers: 1, last_offered_at: 200.0 };
    stamp_finished_task(&mut record, 200.0);
    assert!(record.last_task_at > record.last_offered_at, "stamp {} past offer {}", record.last_task_at, record.last_offered_at);
    // A repeat stamp in the same instant as the previous task advances too,
    // so the write is never a no-op that skips the legacy migration.
    let previous = record.last_task_at;
    stamp_finished_task(&mut record, previous);
    assert!(record.last_task_at > previous, "stamp {} past previous {}", record.last_task_at, previous);
}

#[test]
fn waits_are_spoken_not_counted() {
    assert_eq!(friendly_wait(5.0), "a few seconds");
    assert_eq!(friendly_wait(60.0), "about a minute");
    assert_eq!(friendly_wait(300.0), "about 5 minutes");
    assert_eq!(friendly_wait(4000.0), "about an hour");
    assert_eq!(friendly_wait(f64::NAN), "a few seconds");
}

#[test]
fn reoffer_waits_grow_exactly_with_the_offer_count() {
    let dir = tempfile::tempdir().unwrap();
    let tier = FreeTier::at(dir.path(), "http://127.0.0.1:1").unwrap();
    tier.save(&Guest {
        token: "anon_fixture".into(),
        welcome_claim: true,
        ..Guest::default()
    })
    .unwrap();
    let record = |offers: u64| OfferRecord {
        first_task_at: 1000.0,
        last_task_at: 2000.0,
        offers,
        last_offered_at: 1500.0,
    };
    // First offer: one delay after the first finished task.
    assert_eq!(tier.offer_due_at(&record(0), TRIAL_OFFER), Some(1180.0));
    // Reoffers: 1h, then 4h, then 24h (capped), after the last offer.
    assert_eq!(tier.offer_due_at(&record(1), TRIAL_OFFER), Some(5100.0));
    assert_eq!(tier.offer_due_at(&record(2), TRIAL_OFFER), Some(15900.0));
    assert_eq!(tier.offer_due_at(&record(3), TRIAL_OFFER), Some(87900.0));
    assert_eq!(tier.offer_due_at(&record(9), TRIAL_OFFER), Some(87900.0));
}
