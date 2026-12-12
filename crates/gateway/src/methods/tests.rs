use super::*;

mod mcp;
mod profile;

fn peer(local_native: bool) -> Peer {
    Peer { id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native, provider_admin: local_native, verified_identity: None, member: None, principal: None, allow_unattached: false }
}

#[tokio::test]
async fn session_control_reads_idle_and_drives_the_live_loop_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();

    // Idle read returns the upstream snapshot shape with empty state.
    let idle = call("session.control.read", json!({"session_id":sid})).await.unwrap();
    assert_eq!(idle["control"]["goal"], Value::Null);
    assert_eq!(idle["control"]["heartbeat"], Value::Null);
    assert_eq!(idle["control"]["loop"], Value::Null);
    assert_eq!(idle["control"]["revision"], "");
    assert_eq!(idle["control"]["updated_at"].as_f64(), Some(0.0));

    // Shape probes with {} fail on missing parameters, never -32601.
    let probe = call("session.control", json!({})).await.unwrap_err();
    assert_eq!(probe.code, 4004);
    assert!(probe.message.contains("action is required"), "{}", probe.message);
    let probe = call("session.control.read", json!({})).await.unwrap_err();
    assert_ne!(probe.code, -32601);
    assert!(probe.message.contains("session_id"), "{}", probe.message);

    // Unknown sessions error like prompt.receipt siblings (4004 not_found).
    let missing = call("session.control.read", json!({"session_id":"missing-session"})).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    assert_eq!(missing.data["reason"], "not_found");
    let missing = call("session.control", json!({"session_id":"missing-session","action":"loop.pause"})).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    assert_eq!(missing.data["reason"], "not_found");

    // Set a loop through the same slash path real clients use.
    let started = call("slash.exec", json!({"session_id":sid,"command":"/loop every 1h fixture loop --later --forever"})).await.unwrap();
    assert_eq!(started["result"]["loop"]["status"], "running");
    let active = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(active["loop"]["status"], "active");
    assert_eq!(active["loop"]["prompt"], "fixture loop");
    assert_eq!(active["loop"]["mode"], "interval");
    assert_eq!(active["loop"]["interval_seconds"].as_f64(), Some(3600.0));
    assert!(active["loop"]["next_due_at"].as_f64().is_some_and(|due| due > 0.0));
    assert!(!active["revision"].as_str().unwrap().is_empty());
    let reread = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(reread["revision"], active["revision"]);

    // loop.pause mutates the live loop state: the slash accessor real
    // clients (and the scheduler's due check) read now reports paused.
    let paused = call("session.control", json!({"session_id":sid,"action":"loop.pause"})).await.unwrap();
    assert_eq!(paused["control"]["loop"]["status"], "paused");
    assert_eq!(paused["control"]["loop"]["paused_reason"], "Paused by the operator");
    assert_eq!(paused["dispatch"]["type"], "exec");
    assert!(paused["dispatch"]["output"].as_str().unwrap().contains("paused"));
    assert_eq!(paused["dispatch"]["notice"], Value::Null);
    assert_eq!(paused["dispatch"]["message"], Value::Null);
    assert_eq!(paused["dispatch"]["display"], Value::Null);
    let slash = call("slash.exec", json!({"session_id":sid,"command":"/loop status"})).await.unwrap();
    assert_eq!(slash["result"]["loop"]["status"], "paused");
    let read_back = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(read_back["loop"]["status"], "paused");
    assert_ne!(read_back["revision"], active["revision"]);

    let resumed = call("session.control", json!({"session_id":sid,"action":"loop.resume"})).await.unwrap();
    assert_eq!(resumed["control"]["loop"]["status"], "active");

    // Goal actions drive the local goal state; over a plain loop they
    // leave it alone. Heartbeat has no local equivalent: refuse, never fake.
    for action in ["goal.pause", "goal.resume", "goal.clear", "goal.unwait"] {
        let acted = call("session.control", json!({"session_id":sid,"action":action})).await.unwrap();
        assert_eq!(acted["control"]["goal"], Value::Null, "{action}");
        assert_eq!(acted["control"]["loop"]["status"], "active", "{action}");
    }
    let subgoal = call("session.control", json!({"session_id":sid,"action":"subgoal.clear"})).await.unwrap_err();
    assert_eq!(subgoal.data["reason"], "goal_inactive");
    for action in ["heartbeat.pause", "heartbeat.resume", "heartbeat.clear"] {
        let refused = call("session.control", json!({"session_id":sid,"action":action})).await.unwrap_err();
        assert_eq!(refused.code, 4001, "{action}");
        assert_eq!(refused.data["reason"], "unsupported_control", "{action}");
    }
    let unknown = call("session.control", json!({"session_id":sid,"action":"loop.explode"})).await.unwrap_err();
    assert_eq!(unknown.code, 4004);
    assert!(unknown.message.contains("unknown action"), "{}", unknown.message);
    let gate = call("session.control", json!({"session_id":sid,"action":"goal.gate.add"})).await.unwrap_err();
    assert_eq!(gate.code, 4004);

    // Stop hides the loop from the snapshot, as upstream cleared state does.
    let stopped = call("session.control", json!({"session_id":sid,"action":"loop.stop"})).await.unwrap();
    assert_eq!(stopped["control"]["loop"], Value::Null);
    assert_eq!(stopped["control"]["revision"], "");
    let slash = call("slash.exec", json!({"session_id":sid,"command":"/loop status"})).await.unwrap();
    assert_eq!(slash["result"]["loop"]["status"], "stopped");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_delegation_pauses_leave_flag_and_ledgers_agreed() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Pauses"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();

    let live = gateway.shared.session(&sid).await.unwrap();
    let flag = || gateway.shared.delegation_paused.load(std::sync::atomic::Ordering::SeqCst);

    // The flag store must happen inside the held sessions lock, as one
    // unit with the ledger pushes. Hold that lock here: a dispatched
    // pause cannot store until we release it, so the flag must not move
    // while the lock is held. A store-before-lock order flips the flag
    // during this window even though the pushes still wait, which is
    // how the two halves would diverge.
    for paused in [true, false] {
        assert_eq!(flag(), !paused);
        assert_eq!(live.delegations.is_paused(), !paused);
        let sessions = gateway.shared.sessions.lock().await;
        let shared = gateway.shared.clone();
        let dispatch = tokio::spawn(async move {
            let params = json!({"paused": paused});
            let peer = peer(true);
            shared.dispatch("delegation.pause", &params, &peer).await
        });
        // Give the spawned dispatch bounded chances to run up to the
        // lock while we hold it, checking the flag each time. On this
        // current-thread runtime each yield lets the spawned dispatch
        // run to the lock await and park there, which the checks
        // above witness (flag unmoved, dispatch unfinished); if the
        // deadline expires first, fail loudly instead of proceeding
        // without that witness.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        for _ in 0..100 {
            assert_eq!(
                flag(),
                !paused,
                "pause flag moved while the sessions lock was held"
            );
            assert!(
                !dispatch.is_finished(),
                "pause dispatch finished while the sessions lock was held"
            );
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "spawned delegation.pause dispatch did not reach the sessions lock await within the bounded yields while the lock was held"
                );
            }
            tokio::task::yield_now().await;
        }
        drop(sessions);
        dispatch.await.unwrap().unwrap();
        assert_eq!(flag(), paused);
        assert_eq!(live.delegations.is_paused(), paused);
    }

    // Two operators pause and unpause at once. Whichever call takes the
    // session lock last wins both halves, so after each round the
    // profile flag and every live ledger must agree.
    for _ in 0..4 {
        let race = |paused: bool| {
            let shared = gateway.shared.clone();
            let peer = peer(true);
            tokio::spawn(async move {
                let params = json!({"paused": paused});
                shared.dispatch("delegation.pause", &params, &peer).await
            })
        };
        let (pausing, unpausing) = (race(true), race(false));
        pausing.await.unwrap().unwrap();
        unpausing.await.unwrap().unwrap();
        let flag = gateway.shared.delegation_paused.load(std::sync::atomic::Ordering::SeqCst);
        let sessions = gateway.shared.sessions.lock().await;
        assert!(!sessions.is_empty());
        for session in sessions.values() {
            assert_eq!(session.delegations.is_paused(), flag);
        }
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_control_drives_the_goal_lifecycle_and_it_survives_a_restart() {
    use crate::session_loop::{LoopCommand, LoopSpec};

    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Goal control"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();

    // A goal through the same start path /goal uses; due in an hour so
    // the scheduler cannot fire a wakeup into this test.
    let session = gateway.shared.session(&sid).await.unwrap();
    let mut spec = LoopSpec::goal("Ship the fixture".into());
    spec.later = true;
    spec.interval_ms = Some(3_600_000);
    let started = gateway
        .shared
        .control_session_loop(session.clone(), LoopCommand::Start(spec), None)
        .await
        .unwrap();
    assert!(started["output"].as_str().unwrap().starts_with("Goal running"), "{}", started["output"]);
    drop(session);

    let active = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(active["goal"]["title"], "Ship the fixture");
    assert_eq!(active["goal"]["status"], "active");
    assert_eq!(active["goal"]["turns_used"], 0);
    assert_eq!(active["goal"]["max_turns"], 20);
    assert_eq!(active["goal"]["subgoals"], json!([]));
    assert_eq!(active["goal"]["gates"], json!([]));
    assert_eq!(active["goal"]["contract"]["outcome"], "");
    assert_eq!(active["goal"]["criteria"].as_array().unwrap().len(), 1);
    assert_eq!(active["goal"]["criteria"][0]["text"], "Ship the fixture");
    assert_eq!(active["goal"]["criteria"][0]["evidence"], Value::Null);
    assert_eq!(active["goal"]["revision"], 1);
    assert_eq!(active["goal"]["parked"], Value::Null);
    assert!(active["goal"].get("wait_barrier").is_none());
    assert!(!active["revision"].as_str().unwrap().is_empty());
    assert!(active["updated_at"].as_f64().is_some_and(|updated| updated > 0.0));
    let reread = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(reread["revision"], active["revision"]);

    // Subgoal edits append criteria; the snapshot revision moves with them.
    let added = call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"  Tests pass  "}})).await.unwrap();
    assert_eq!(added["dispatch"]["type"], "exec");
    assert_eq!(added["control"]["goal"]["subgoals"], json!(["Tests pass"]));
    assert_eq!(added["control"]["goal"]["criteria"].as_array().unwrap().len(), 2);
    assert_eq!(added["control"]["goal"]["criteria"][1]["text"], "Tests pass");
    assert_eq!(added["control"]["goal"]["revision"], 2);
    assert_ne!(added["control"]["revision"], active["revision"]);

    // Kept validation: blank text and a zero index never reach the state.
    let blank = call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"  "}})).await.unwrap_err();
    assert_eq!(blank.code, 4004);
    let zero = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":0}})).await.unwrap_err();
    assert_eq!(zero.code, 4004);
    let bounds = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":99}})).await.unwrap_err();
    assert_eq!(bounds.data["reason"], "invalid_params");
    assert!(bounds.message.contains("Choose a criterion"), "{}", bounds.message);

    // Pause suspends the goal and drops any barrier; resume reactivates it.
    let paused = call("session.control", json!({"session_id":sid,"action":"goal.pause"})).await.unwrap();
    assert_eq!(paused["control"]["goal"]["status"], "paused");
    assert_eq!(paused["control"]["goal"]["paused_reason"], "Paused by the operator");
    assert_eq!(paused["control"]["goal"]["parked"], Value::Null);
    assert_eq!(paused["control"]["loop"]["status"], "paused");
    let unwaited = call("session.control", json!({"session_id":sid,"action":"goal.unwait"})).await.unwrap();
    assert_eq!(unwaited["control"]["goal"]["status"], "paused");

    let resumed = call("session.control", json!({"session_id":sid,"action":"goal.resume"})).await.unwrap();
    assert_eq!(resumed["control"]["goal"]["status"], "active");
    assert_eq!(resumed["control"]["goal"]["parked"], Value::Null);
    // Re-pause at once so no wakeup can fire into the rest of the test.
    call("session.control", json!({"session_id":sid,"action":"goal.pause"})).await.unwrap();

    // Subgoal indexes count added criteria: 1 is the first added one.
    let removed = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":1}})).await.unwrap();
    assert_eq!(removed["control"]["goal"]["subgoals"], json!([]));
    assert_eq!(removed["control"]["goal"]["criteria"].as_array().unwrap().len(), 1);
    call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"Announce it"}})).await.unwrap();
    let cleared = call("session.control", json!({"session_id":sid,"action":"subgoal.clear"})).await.unwrap();
    assert_eq!(cleared["control"]["goal"]["criteria"].as_array().unwrap().len(), 1);
    let bounds = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":1}})).await.unwrap_err();
    assert_eq!(bounds.data["reason"], "invalid_params");

    // The goal persists inside the loop state across a gateway restart.
    gateway.shutdown().await.unwrap();
    let config2 = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway2 = Gateway::start(GatewayConfig::new(dir.path(), config2)).await.unwrap();
    let local2 = peer(true);
    gateway2.shared.dispatch("session.resume", &json!({"session_id":sid}), &local2).await.unwrap();
    let restored = gateway2.shared.dispatch("session.control.read", &json!({"session_id":sid}), &local2).await.unwrap()["control"].clone();
    assert_eq!(restored["goal"]["title"], "Ship the fixture");
    assert_eq!(restored["goal"]["status"], "paused");
    assert_eq!(restored["goal"]["criteria"].as_array().unwrap().len(), 1);
    assert_eq!(restored["goal"]["criteria"][0]["text"], "Ship the fixture");

    // Clear removes the goal; a later resume has nothing to resume.
    let cleared = gateway2.shared.dispatch("session.control", &json!({"session_id":sid,"action":"goal.clear"}), &local2).await.unwrap();
    assert_eq!(cleared["control"]["goal"], Value::Null);
    assert_eq!(cleared["control"]["loop"], Value::Null);
    assert_eq!(cleared["control"]["revision"], "");
    let resumed = gateway2.shared.dispatch("session.control", &json!({"session_id":sid,"action":"goal.resume"}), &local2).await.unwrap();
    assert_eq!(resumed["control"]["goal"], Value::Null);
    gateway2.shutdown().await.unwrap();
}

#[tokio::test]
async fn cron_manage_keeps_the_limit_and_zone_it_is_given_and_never_guesses_a_name() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let call = |params: Value| { let shared = gateway.shared.clone(); async move { shared.dispatch("cron.manage", &params, &peer(true)).await } };
    let error = call(json!({"action":"create","name":"finite","prompt":"sample","repeat":4_294_967_296_u64})).await.unwrap_err();
    assert!(error.message.contains("repeat"), "{}", error.message);
    assert!(call(json!({"action":"create","name":"finite","prompt":"sample","repeat":"three"})).await.is_err());
    assert!(gateway.shared.scheduler.jobs().unwrap().is_empty());
    call(json!({"action":"create","name":"daily","prompt":"sample","repeat":3,"timezone":"Australia/Sydney"})).await.unwrap();
    let job = gateway.shared.scheduler.jobs().unwrap().pop().unwrap();
    assert_eq!((job.timezone(), job.repeat.times), ("Australia/Sydney", Some(3)));
    assert!(call(json!({"action":"create","name":"bad zone","prompt":"sample","timezone":"Mars/Base"})).await.is_err());
    call(json!({"action":"create","name":"daily","prompt":"another"})).await.unwrap();
    let error = call(json!({"action":"pause","name":"daily"})).await.unwrap_err();
    assert!(error.message.contains("Several jobs"), "{}", error.message);
    assert!(gateway.shared.scheduler.jobs().unwrap().iter().all(|job| job.enabled), "neither was paused");
    call(json!({"action":"pause","name":job.id})).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn cron_manage_refuses_a_new_run_after_the_owner_starts_draining() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let job = gateway.shared.scheduler.create(cron::Draft {
        prompt: "report".into(), paused: true, ..Default::default()
    }, chrono::Utc::now()).unwrap();
    {
        let _admissions = lock(&gateway.shared.admissions);
        gateway.shared.shutdown.cancel();
    }
    let error = gateway.shared.dispatch("cron.manage", &json!({"action":"run","name":job.id}), &peer(true)).await.unwrap_err();
    assert!(error.message.contains("shutting down"));
    assert!(gateway.shared.scheduler.runs(&job.id).unwrap().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cron_submit_status_and_cancel_match_the_admission_contract() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    // Draft form: creates the job a `cron.manage` list then shows.
    let created = call("cron.submit", json!({"name":"daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
    let job_id = created["job_id"].as_str().unwrap().to_owned();
    assert_eq!(created["id"], job_id);
    assert_eq!(created["job"]["name"], "daily");
    let listed = call("cron.manage", json!({"action":"list"})).await.unwrap();
    assert!(listed["jobs"].as_array().unwrap().iter().any(|job| job["job_id"] == job_id));

    let empty = call("cron.status", json!({"job_id":job_id})).await.unwrap();
    assert_eq!(empty["status"], "missing");
    assert_eq!(empty["runs"].as_array().unwrap().len(), 0);
    assert_eq!(empty["job"]["job_id"], job_id);

    let missing = call("cron.status", json!({"job_id":"no-such-job"})).await.unwrap_err();
    assert_eq!(missing.code, 4004, "{}", missing.message);

    // Admission form: one firing under the caller's request identity.
    let admitted = call("cron.submit", json!({"job_id":job_id,"request_id":"req-1","extra_prompt":null})).await.unwrap();
    let admission_id = admitted["admission_id"].as_str().unwrap().to_owned();
    let session_id = admitted["session_id"].as_str().unwrap().to_owned();
    assert_eq!(admitted["run_id"], admission_id);
    let again = call("cron.submit", json!({"job_id":job_id,"request_id":"req-1","extra_prompt":null})).await.unwrap();
    assert_eq!(again["admission_id"], admission_id, "the same request identity admits once");

    let observed = call("cron.status", json!({"session_id":session_id,"admission_id":admission_id})).await.unwrap();
    assert!(matches!(observed["status"].as_str().unwrap(), "queued" | "started" | "terminal"));
    assert_eq!(observed["job"]["job_id"], job_id);
    // Nothing listens at the fixture address, so the run settles terminal.
    let terminal = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = call("cron.status", json!({"job_id":job_id})).await.unwrap();
            if status["status"] == "terminal" { break status; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    assert!(terminal["result"].is_array());

    // Cancelling a terminal admission leaves it terminal, in upstream shape.
    assert_eq!(call("cron.cancel", json!({"session_id":session_id,"admission_id":admission_id})).await.unwrap(), json!({"ok":true}));
    assert_eq!(call("cron.status", json!({"job_id":job_id})).await.unwrap()["status"], "terminal");
    // A mismatched session or unknown admission is permission_denied, as upstream.
    assert_eq!(call("cron.status", json!({"session_id":"other","admission_id":admission_id})).await.unwrap_err().code, 4403);
    assert_eq!(call("cron.cancel", json!({"session_id":session_id,"admission_id":"unknown"})).await.unwrap_err().code, 4403);

    // Wrong peer: reads pass, writes need the private local client, like cron.manage.
    let other = peer(false);
    assert!(gateway.shared.dispatch("cron.status", &json!({"job_id":job_id}), &other).await.is_ok());
    for (method, params) in [
        ("cron.submit", json!({"name":"x","prompt":"y","schedule":"0 9 * * *"})),
        ("cron.cancel", json!({"run_id":admission_id})),
        ("cron.recover", json!({})),
    ] {
        assert_eq!(gateway.shared.dispatch(method, &params, &other).await.unwrap_err().code, 4403, "{method}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_kanban_run_admits_a_claim_once_and_refuses_stale_or_foreign_claims() {
    use mercury_library::kanban::{KanbanStore, NewTask, request_id_for};

    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let root = gateway.shared.library.root().to_owned();
    let store = KanbanStore::for_profile(&root, None).unwrap();
    let profile = gateway.shared.profile_name.clone();
    let now = chrono::Utc::now().timestamp();
    let claim = |title: &str, body: Option<&str>, assignee: &str, claimed_at: i64| {
        let created = store
            .create_task(
                &NewTask { board: "default", title, body, assignee: Some(assignee), priority: 0, created_by: None },
                claimed_at,
            )
            .unwrap();
        let claimed = store.claim_next_due("default", assignee, claimed_at).unwrap().unwrap();
        assert_eq!(claimed.task.id, created.id);
        (created.id, claimed.run_id, claimed.claim_lock)
    };
    let run_params = |board: &str, task_id: &str, run_id: i64, claim_lock: &str| {
        json!({"board":board, "task_id":task_id, "run_id":run_id, "claim_lock":claim_lock})
    };

    // Admit once: exact KanbanRunResult / AdmissionStatus shapes.
    let (task_id, run_id, claim_lock) = claim("Ship it", Some("details"), &profile, now);
    let admitted = call("kanban.run", run_params("default", &task_id, run_id, &claim_lock)).await.unwrap();
    let session_id = admitted["session_id"].as_str().unwrap().to_owned();
    let receipt = &admitted["receipt"];
    let keys: std::collections::BTreeSet<&str> =
        receipt.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["admission_id", "authority_epoch", "execution_generation", "outcome", "ref", "sequence", "status"]
            .into_iter()
            .collect(),
        "receipt carries exactly the AdmissionStatus keys"
    );
    let ref_keys: std::collections::BTreeSet<&str> =
        receipt["ref"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(ref_keys, ["profile_id", "session_id"].into_iter().collect());
    assert_eq!(receipt["ref"]["session_id"], session_id);
    assert!(matches!(receipt["status"].as_str().unwrap(), "queued" | "started" | "terminal"));
    assert!(!receipt["admission_id"].as_str().unwrap().is_empty());
    let saved = store.owner_admission(&task_id, run_id).unwrap().unwrap();
    assert_eq!(saved.session_id, session_id);
    assert_eq!(saved.request_id, request_id_for("default", &task_id, run_id));

    // Retry returns the original admission, never a second session.
    let again = call("kanban.run", run_params("default", &task_id, run_id, &claim_lock)).await.unwrap();
    assert_eq!(again["session_id"], session_id);
    assert_eq!(again["receipt"]["admission_id"], receipt["admission_id"]);

    // Recorded-but-never-admitted crash recovery revalidates the claim: a
    // marker recorded while the claim was live must not resurrect it after
    // expiry. Build that state directly (session + marker, no receipt).
    let (late_task, late_run, late_lock) = claim("Late retry", None, &profile, now - 2_000);
    let late_request = request_id_for("default", &late_task, late_run);
    let late_session = gateway
        .shared
        .library
        .create_background_session("Kanban · Late retry", &late_request, |_| Ok(()))
        .unwrap();
    store
        .record_owner_admitted(
            "default",
            &late_task,
            late_run,
            &late_lock,
            &late_session.id,
            &late_request,
            now - 2_000,
        )
        .unwrap();
    let refused = call("kanban.run", run_params("default", &late_task, late_run, &late_lock))
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4001, "{}", refused.message);
    assert_eq!(refused.data["reason"], "stale_kanban_claim");

    // Same attempt under a different claim lock: saved-claim mismatch.
    let mismatched = call("kanban.run", run_params("default", &task_id, run_id, "different-lock")).await.unwrap_err();
    assert_eq!(mismatched.code, 4403, "{}", mismatched.message);
    assert_eq!(mismatched.data["reason"], "permission_denied");

    // Stale lock, expired claim, unknown task: all 4001 stale_kanban_claim.
    let (stale_task, stale_run, _) = claim("Stale lock", None, &profile, now);
    let refused = call("kanban.run", run_params("default", &stale_task, stale_run, "wrong")).await.unwrap_err();
    assert_eq!(refused.code, 4001, "{}", refused.message);
    assert_eq!(refused.data["reason"], "stale_kanban_claim");

    let (expired_task, expired_run, expired_lock) = claim("Expired", None, &profile, now - 2_000);
    let refused = call("kanban.run", run_params("default", &expired_task, expired_run, &expired_lock)).await.unwrap_err();
    assert_eq!(refused.code, 4001, "{}", refused.message);
    assert_eq!(refused.data["reason"], "stale_kanban_claim");

    let refused = call("kanban.run", run_params("default", "t-missing", 1, "lock")).await.unwrap_err();
    assert_eq!(refused.code, 4001, "{}", refused.message);
    assert_eq!(refused.data["reason"], "stale_kanban_claim");

    // Slug escape is an invalid claim, not a parameter error.
    let refused = call("kanban.run", run_params("../evil", &task_id, run_id, &claim_lock)).await.unwrap_err();
    assert_eq!(refused.code, 4001, "{}", refused.message);
    assert_eq!(refused.data["reason"], "invalid_kanban_claim");

    // Closed params: extra keys and non-integer run_id are -32602.
    let mut extra = run_params("default", &task_id, run_id, &claim_lock);
    extra["surprise"] = json!(1);
    let refused = call("kanban.run", extra).await.unwrap_err();
    assert_eq!(refused.code, -32602, "{}", refused.message);
    let refused = call("kanban.run", json!({"board":"default","task_id":task_id,"run_id":1.5,"claim_lock":claim_lock})).await.unwrap_err();
    assert_eq!(refused.code, -32602, "{}", refused.message);

    // Another profile's card refuses as profile_mismatch.
    let (foreign_task, foreign_run, foreign_lock) = claim("Foreign", None, "other-profile", now);
    let refused = call("kanban.run", run_params("default", &foreign_task, foreign_run, &foreign_lock)).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{}", refused.message);
    assert_eq!(refused.data["reason"], "profile_mismatch");

    // An explicit db naming another file in the profile is refused.
    let other_db = root.join("other.db");
    std::fs::write(&other_db, []).unwrap();
    let mut params = run_params("default", &task_id, run_id, &claim_lock);
    params["db"] = json!(other_db.to_string_lossy());
    let refused = gateway.shared.dispatch("kanban.run", &params, &local).await.unwrap_err();
    assert_eq!(refused.code, 4001, "{}", refused.message);
    assert_eq!(refused.data["reason"], "invalid_kanban_claim");

    // Oversize body refuses before any session or marker is created.
    let huge = "x".repeat(MAX_PROMPT_BYTES);
    let (big_task, big_run, big_lock) = claim("Huge", Some(&huge), &profile, now);
    let refused = call("kanban.run", run_params("default", &big_task, big_run, &big_lock)).await.unwrap_err();
    assert_eq!(refused.code, -32602, "{}", refused.message);
    assert!(store.owner_admission(&big_task, big_run).unwrap().is_none());
    assert!(
        gateway.shared.library.session_for_request_key(&request_id_for("default", &big_task, big_run)).is_none(),
        "no session was created for the refused oversize prompt"
    );

    // Writes need the private local client, like cron.submit.
    let other = peer(false);
    let (task_id2, run_id2, lock2) = claim("Second", None, &profile, now);
    let refused = gateway.shared.dispatch("kanban.run", &run_params("default", &task_id2, run_id2, &lock2), &other).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{}", refused.message);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cron_submit_applies_extra_prompt_once_and_recover_refuses_a_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let created = call("cron.submit", json!({"name":"extra-daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
    let job_id = created["job_id"].as_str().unwrap().to_owned();

    // The store caps trigger identities at 200 bytes, so a 201-byte
    // request_id is invalid_params here, not an internal error later.
    let too_long = call("cron.submit", json!({"job_id":job_id,"request_id":"x".repeat(201),"extra_prompt":null})).await.unwrap_err();
    assert_eq!(too_long.code, -32602, "{}", too_long.message);

    let admitted = call("cron.submit", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_ONE"})).await.unwrap();
    let admission_id = admitted["admission_id"].as_str().unwrap().to_owned();
    let session_id = admitted["session_id"].as_str().unwrap().to_owned();
    assert_eq!(admitted["job"]["prompt_preview"], "report\n\nEXTRA_ONE");
    let again = call("cron.submit", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_TWO"})).await.unwrap();
    assert_eq!(again["admission_id"], admission_id, "the same request identity admits once, first extra included");

    // The firing's own turn carries the job prompt plus the extra.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = call("cron.status", json!({"job_id":job_id})).await.unwrap();
            if status["status"] == "terminal" { break status; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    let history_dir = gateway.shared.library.session_dir(&session_id).unwrap();
    let history = read_history(&history_dir).unwrap();
    assert!(history.turns.iter().any(|turn| turn.prompt == "report\n\nEXTRA_ONE"), "turn prompts: {:?}", history.turns.iter().map(|turn| turn.prompt.as_str()).collect::<Vec<_>>());

    // Identity recover with the admitted extra observes the firing;
    // a different (or missing) extra is an admission conflict.
    let recovered = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_ONE"})).await.unwrap();
    assert_eq!(recovered["status"], "terminal");
    let conflict = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_TWO"})).await.unwrap_err();
    assert_eq!(conflict.code, 4001, "{}", conflict.message);
    assert_eq!(conflict.data["reason"], "admission_conflict");
    let missing_extra = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req"})).await.unwrap_err();
    assert_eq!(missing_extra.data["reason"], "admission_conflict");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cron_cancel_settles_a_queued_run_and_leaves_terminal_runs() {
    use mercury_engine::cron::{Outcome, RunStatus};
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    // Hold the scheduler itself so the queued claim cannot start before the cancel lands.
    let original = gateway.scheduler_task.take().unwrap();
    original.abort();
    let _ = original.await;
    let local = peer(true);
    let store = &gateway.shared.scheduler;
    let job = store.create(cron::Draft { prompt: "queued".into(), paused: true, ..Default::default() }, chrono::Utc::now()).unwrap();
    let claim = store.claim_gateway_now(&job.id, "cancel-queued", chrono::Utc::now()).unwrap();
    let cancelled = gateway.shared.dispatch("cron.cancel", &json!({"run_id":claim.run.id}), &local).await.unwrap();
    assert_eq!(cancelled["ok"], true);
    assert!(store.runs(&job.id).unwrap()[0].cancel_requested);
    // Restart the loop: it observes the latch and settles the queued run cancelled.
    let restarted = scheduler::start(gateway.shared.clone(), store.clone());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if store.runs(&job.id).unwrap()[0].status == RunStatus::Cancelled { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();

    let done = store.create(cron::Draft { prompt: "done".into(), paused: true, ..Default::default() }, chrono::Utc::now()).unwrap();
    let finished = store.claim_gateway_now(&done.id, "already-done", chrono::Utc::now()).unwrap();
    store.finish(&finished, Outcome::Completed { output: "done".into() }, chrono::Utc::now()).unwrap();
    let after = gateway.shared.dispatch("cron.cancel", &json!({"run_id":finished.run.id}), &local).await.unwrap();
    assert_eq!(after["status"], "terminal");
    assert_eq!(store.runs(&done.id).unwrap()[0].status, RunStatus::Completed);

    assert_eq!(gateway.shared.dispatch("cron.cancel", &json!({"run_id":"unknown-run"}), &local).await.unwrap_err().code, 4004);
    restarted.abort();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cron_recover_settles_stuck_runs_and_skips_uncertain_admissions() {
    use axum::{Json, Router, routing::post};
    use mercury_engine::cron::RunStatus;
    use tokio::net::TcpListener;

    async fn model(Json(_request): Json<Value>) -> Json<Value> {
        Json(json!({"choices":[{"message":{"content":"done"}}]}))
    }

    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", post(model))).await.unwrap();
    });
    let config = Config { base_url: base, model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    // The scan must not race the live loop; drive the store directly, as scheduler tests do.
    let scheduler_task = gateway.scheduler_task.take().unwrap();
    scheduler_task.abort();
    let _ = scheduler_task.await;
    let local = peer(true);
    let store = &gateway.shared.scheduler;
    let now = chrono::Utc::now();

    // Stuck: chat bound, then deleted.
    let deleted_job = store.create(cron::Draft { prompt: "deleted".into(), paused: true, ..Default::default() }, now).unwrap();
    let deleted = store.claim_gateway_now(&deleted_job.id, "recover-deleted", now).unwrap();
    let deleted_chat = gateway.shared.library.create_background_session("Run chat", "recover-deleted", |_| Ok(())).unwrap();
    store.bind_gateway_session(&deleted.run.id, &deleted_chat.id).unwrap();
    store.begin(&deleted, now).unwrap();
    gateway.shared.library.set_session_flags(&deleted_chat.id, Some(true), None).unwrap();
    gateway.shared.library.delete_archived(&deleted_chat.id).unwrap();

    // Stuck: running with no chat ever bound.
    let unbound_job = store.create(cron::Draft { prompt: "unbound".into(), paused: true, ..Default::default() }, now).unwrap();
    let unbound = store.claim_gateway_now(&unbound_job.id, "recover-unbound", now).unwrap();
    store.begin(&unbound, now).unwrap();

    // Uncertain: a saved admission still started, mirroring the scheduler fixture.
    let uncertain_job = store.create(cron::Draft { prompt: "scheduled".into(), paused: true, ..Default::default() }, now).unwrap();
    let uncertain = store.claim_gateway_now(&uncertain_job.id, "recover-uncertain", now).unwrap();
    let workspace = dir.path().canonicalize().unwrap();
    let chat = gateway.shared.library.create_background_session(
        "Run · scheduled", &format!("scheduled-run:{}", uncertain.run.id),
        |summary| Settings { source: "scheduled".into(), cwd: Some(workspace.clone()), model: Some("fixture".into()), ..Default::default() }.save(&summary.directory)).unwrap();
    store.bind_gateway_session(&uncertain.run.id, &chat.id).unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    store.begin(&uncertain, now).unwrap();
    let submission = format!("cron:{}", uncertain.run.id);
    gateway.shared.submit_background(session.clone(), "scheduled".into(), submission.clone(), false, false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while gateway.shared.submission_receipt(&session, &submission).is_none_or(|receipt| receipt["status"] != "terminal") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let workers = std::mem::take(&mut *lock(&gateway.shared.turns));
    for worker in workers { worker.await.unwrap(); }
    let path = session.dir.clone();
    gateway.shared.sessions.lock().await.remove(&chat.id);
    drop(session);
    let mut record = mercury_engine::conversation_json(&path).unwrap().unwrap();
    record["authority"]["receipts"][0]["status"] = json!("started");
    record["authority"]["receipts"][0]["outcome"] = Value::Null;
    record["authority"]["receipts"][0]["result"] = Value::Null;
    record["turns"][0]["status"] = json!({"state":"running"});
    mercury_engine::restore_conversation(&path, record.clone()).unwrap();

    let recovered = gateway.shared.dispatch("cron.recover", &json!({}), &local).await.unwrap();
    assert_eq!(recovered["recovered"], 2);
    assert_eq!(recovered["skipped_uncertain"], 1);
    let settled: Vec<&str> = recovered["settled_run_ids"].as_array().unwrap().iter().map(|id| id.as_str().unwrap()).collect();
    assert!(settled.contains(&deleted.run.id.as_str()) && settled.contains(&unbound.run.id.as_str()));
    let deleted_run = store.runs(&deleted_job.id).unwrap().into_iter().next().unwrap();
    assert_eq!(deleted_run.status, RunStatus::Failed);
    assert!(deleted_run.error.unwrap().contains("chat was deleted"));
    let unbound_run = store.runs(&unbound_job.id).unwrap().into_iter().next().unwrap();
    assert_eq!(unbound_run.status, RunStatus::Failed);
    assert!(unbound_run.error.unwrap().contains("before this run's chat was bound"));
    assert_eq!(store.runs(&uncertain_job.id).unwrap()[0].status, RunStatus::Running, "uncertain admission untouched");
    assert_eq!(mercury_engine::conversation_json(&path).unwrap().unwrap(), record);

    // Upstream form: re-observe by request identity, or answer missing.
    let observed = gateway.shared.dispatch("cron.recover",
        &json!({"job_id":uncertain_job.id,"request_id":"recover-uncertain","extra_prompt":null}), &local).await.unwrap();
    assert_eq!(observed["status"], "started");
    assert_eq!(observed["admission_id"], uncertain.run.id);
    assert_eq!(observed["job"]["job_id"], uncertain_job.id);
    let missing = gateway.shared.dispatch("cron.recover",
        &json!({"job_id":deleted_job.id,"request_id":"never-admitted","extra_prompt":null}), &local).await.unwrap();
    assert_eq!(missing, json!({"status":"missing","result":null}));

    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn a_chat_reopens_after_its_profile_folder_moves() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let (before, after) = (dir.path().join("work"), dir.path().join("office"));
    let gateway = Gateway::start(GatewayConfig::new(&before, config.clone())).await.unwrap();
    let local = peer(true);
    let session = gateway.shared.dispatch("session.create", &json!({"title":"Chat"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    // Renaming saves the chat's settings, with its workspace's absolute path.
    gateway.shared.dispatch("session.title", &json!({"session_id":session,"title":"Renamed"}), &local).await.unwrap();
    gateway.shared.dispatch("session.close", &json!({"session_id":session}), &local).await.unwrap();
    gateway.shutdown().await.unwrap();
    // As a profile rename does.
    fs::rename(&before, &after).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(&after, config)).await.unwrap();
    gateway.shared.dispatch("session.resume", &json!({"session_id":session}), &local).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn reopening_keeps_an_existing_workspace_with_a_matching_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let root = dir.path().join("profile");
    let gateway = Gateway::start(GatewayConfig::new(&root, config.clone())).await.unwrap();
    let peer = peer(true);
    let created = gateway.shared.dispatch("session.create", &json!({}), &peer).await.unwrap();
    let id = created["session_id"].as_str().unwrap();
    gateway.shared.dispatch("session.close", &json!({"session_id":id}), &peer).await.unwrap();
    gateway.shutdown().await.unwrap();

    let workspace = dir.path().join("custom").join("sessions").join(id).join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let session = Library::open(&root).unwrap().session(id).unwrap();
    let mut settings = Settings::read(&session.directory).unwrap();
    settings.cwd = Some(workspace.clone());
    settings.save(&session.directory).unwrap();

    let reopened = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let snapshot = reopened.shared.dispatch("session.resume", &json!({"session_id":id}), &peer).await.unwrap();
    assert_eq!(Path::new(snapshot["info"]["cwd"].as_str().unwrap()), workspace);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_chat_list_says_which_chats_are_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await.unwrap();
    let pinned = call("session.create", json!({"title":"Pinned"})).await["session_id"].as_str().unwrap().to_owned();
    call("session.create", json!({"title":"Loose"})).await;
    call("catalog.session.set", json!({"session_id":pinned,"pinned":true})).await;
    let rows = call("session.list", json!({"scope":"stored"})).await;
    let pin = |title: &str| rows["sessions"].as_array().unwrap().iter().find(|row| row["title"] == title).unwrap()["pinned"].clone();
    assert_eq!((pin("Pinned"), pin("Loose")), (json!(true), json!(false)));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn every_advertised_method_answers_in_its_published_shape() {
    // Free-tier RPCs use the installation directory even with a temporary gateway.
    // Keep them off the user's profile and any pending native upgrade.
    const CHILD: &str = "MERCURY_TEST_RPC_HOME";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "methods::tests::every_advertised_method_answers_in_its_published_shape"])
            .env(CHILD, "1")
            .env("MERCURY_DATA_DIR", home.path())
            .status().unwrap();
        assert!(status.success());
        return;
    }
    use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};

    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Design");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("notes.md"), "x").unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| Box::pin(shared.dispatch(method, &params, &local)).await;

    let made = call("projects.create", json!({"name":"Design work","folders":[folder],"use":true})).await.unwrap();
    let id = made["project"]["id"].as_str().unwrap().to_owned();
    assert_eq!(call("projects.list", json!({})).await.unwrap()["active_id"], id);
    assert_eq!(call("projects.update", json!({"id":id,"name":"Renamed"})).await.unwrap()["project"]["name"], "Renamed");
    assert_eq!(call("projects.get", json!({"id":id})).await.unwrap()["project"]["name"], "Renamed");
    assert_eq!(call("projects.for_cwd", json!({"cwd":folder})).await.unwrap()["project"]["id"], id);
    assert_eq!(call("complete.path", json!({"cwd":folder,"word":"@no"})).await.unwrap()["items"][0]["text"], "notes.md");
    call("projects.set_active", json!({"id":null})).await.unwrap();
    let node = call("projects.project_sessions", json!({"project_id":id})).await.unwrap()["project"].clone();
    assert_eq!(node["id"], id);
    assert_eq!(node["sessionCount"].as_u64(), Some(0));
    let deleted = call("projects.delete", json!({"id":id})).await.unwrap();
    assert_eq!(deleted["projects"], json!([]));
    assert_eq!(deleted["active_id"], json!(null));

    assert!(call("profiles.create", json!({"name":"work","soul":"Be brief."})).await.unwrap()["soul_written"] == true);
    assert_eq!(call("profiles.describe", json!({"name":"work"})).await.unwrap()["soul"], "Be brief.");
    assert!(call("profiles.list", json!({})).await.unwrap()["profiles"].as_array().unwrap().iter().any(|p| p["name"] == "work"));
    assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "smart");
    assert_eq!(call("config.set", json!({"key":"approval_mode","value":"smart"})).await.unwrap()["value"], "smart");

    // Spawn-tree snapshots: list answers {} in the loop below, but save and
    // load need their arguments exercised here.
    let tree = call("spawn_tree.save", json!({"session_id":"shape","finished_at":1700000100.0,"label":"shape run","subagents":[{"id":"a"}]})).await.unwrap();
    assert_eq!(call("spawn_tree.load", json!({"path":tree["path"].clone()})).await.unwrap()["label"], "shape run");
    let trees = call("spawn_tree.list", json!({"session_id":"shape"})).await.unwrap();
    assert_eq!(trees["entries"].as_array().unwrap().len(), 1);
    assert_eq!(trees["entries"][0]["path"], tree["path"]);

    let job = call("cron.manage", json!({"action":"create","name":"daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
    assert_eq!(job["jobs"][0]["name"], "daily");
    assert_eq!(call("cron.manage", json!({"action":"pause","name":"daily"})).await.unwrap()["jobs"][0]["enabled"], false);
    assert_eq!(call("cron.manage", json!({"action":"remove","name":"daily"})).await.unwrap()["count"], 0);

    let session = call("session.create", json!({"title":"Chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":session})).await.unwrap();
    let of = || json!({"session_id":session});
    assert_eq!(call("session.most_recent", json!({})).await.unwrap()["session_id"], session);
    assert_eq!(call("session.usage", of()).await.unwrap()["context_estimated"], true);
    assert_eq!(call("session.context_breakdown", of()).await.unwrap()["categories"].as_array().unwrap().len(), 4);
    assert_eq!(call("session.compress", of()).await.unwrap()["status"], "noop");
    assert_eq!(call("rollback.list", of()).await.unwrap()["enabled"], false);
    call("session.close", of()).await.unwrap();
    assert_eq!(call("session.archive", of()).await.unwrap()["archived"], true);
    assert_eq!(call("session.delete", of()).await.unwrap()["deleted"], session);

    // Its url and outcome are required, as upstream's FreeTierChallengeResultParams.
    assert!(call("free_tier.challenge_result", json!({"url":"https://challenge.example/a","outcome":"closed"})).await.unwrap()["accepted"].is_boolean());
    // The screen's lease: one viewer takes over, and the public view never carries its id.
    let taken = call("display.lease.acquire", json!({"viewer_id":"viewer-a"})).await.unwrap();
    assert_eq!(taken["lease"]["holder"], "human");
    assert!(taken["lease"]["viewer_id"].is_null());
    assert_eq!(call("display.status", json!({})).await.unwrap()["lease"]["holder"], "human");
    assert_eq!(call("display.thumbnail", json!({})).await.unwrap()["available"], false);
    assert_eq!(call("display.lease.release", json!({"viewer_id":"viewer-a"})).await.unwrap()["lease"]["holder"], "agent");
    // Starting needs a Linux host with Xvnc and Xfce, which this test does not assume.
    let store = Store::new(shared.library.root());
    let propose = |name: &str| {
        store
            .propose(vec![Operation {
                name: name.into(),
                action: SkillAction::Create,
                expected_revision: None,
                files: vec![FileEdit::Put {
                    path: "SKILL.md".into(),
                    content: format!(
                        "---\nname: {name}\ndescription: Method fixture\n---\nReview this procedure.\n"
                    ),
                }],
            }])
            .unwrap()
    };
    let review = propose("method-fixture");
    assert_eq!(
        call("skill.review.list", json!({})).await.unwrap()["reviews"][0]["id"],
        review.id
    );
    assert_eq!(
        call("skill.review.get", json!({"proposal_id":review.id})).await.unwrap()["revision"],
        review.revision
    );
    let decision = json!({"proposal_id":review.id,"expected_revision":review.revision});
    assert_eq!(call("skill.review.approve", decision).await.unwrap()["status"], "approved");
    let protection = json!({"name":"method-fixture","expected_revision":1,"protected":true});
    assert_eq!(call("skill.protect", protection).await.unwrap()["protected"], true);
    let pinned = json!({"name":"method-fixture","expected_revision":2,"pinned":true});
    assert_eq!(call("skill.curator.pin", pinned).await.unwrap()["pinned"], true);
    let policy = json!({"idle_seconds":30,"interval_seconds":60,"stale_days":14,"archive_days":30});
    assert_eq!(call("skill.curator.configure", json!({"policy":policy})).await.unwrap()["policy"], policy);
    let graph = call("skill.learning.graph", json!({"name":"method-fixture"})).await.unwrap();
    assert_eq!(graph["skills"][0]["id"], "method-fixture");
    assert_eq!(graph["skills"][0]["pinned"], true);
    let restorable = propose("restore-fixture");
    store.resolve(&restorable.id, &restorable.revision, true).unwrap();
    let archive = store.propose(vec![Operation {
        name: "restore-fixture".into(),
        action: SkillAction::Archive,
        expected_revision: Some(1),
        files: vec![],
    }]).unwrap();
    store.resolve(&archive.id, &archive.revision, true).unwrap();
    assert_eq!(call("skill.curator.restore", json!({"name":"restore-fixture","expected_revision":2})).await.unwrap()["archived"], false);
    let edit = store.propose(vec![Operation {
        name: "restore-fixture".into(),
        action: SkillAction::Edit,
        expected_revision: Some(3),
        files: vec![FileEdit::Put {
            path: "SKILL.md".into(),
            content: "---\nname: restore-fixture\ndescription: Method fixture\n---\nA changed procedure.\n".into(),
        }],
    }]).unwrap();
    store.resolve(&edit.id, &edit.revision, true).unwrap();
    let rollback = call("skill.rollback", json!({"name":"restore-fixture","revision":1})).await.unwrap();
    assert_eq!((rollback["status"].as_str(), rollback["skills"][0].as_str()), (Some("pending"), Some("restore-fixture")));
    let review = propose("rejection-fixture");
    let decision = json!({"proposal_id":review.id,"expected_revision":review.revision});
    assert_eq!(call("skill.review.reject", decision).await.unwrap()["status"], "rejected");

    // Bot-relay deliver/reply need their envelope arguments exercised here;
    // roster.sync, outbox.drain, and bot_delivery.list answer {} in the loop.
    let relay_id = "0123456789abcdef0123456789abcdef";
    let delivered = call("bot_relay.deliver", json!({"id":relay_id,"profile":"work","message":"shape check"})).await.unwrap();
    assert_eq!(delivered["status"], "queued");
    assert_eq!(delivered["delivery_id"], relay_id);
    assert_eq!(call("bot_relay.reply", json!({"id":relay_id,"reply":"shape reply"})).await.unwrap(), json!({"ok":true}));
    let cancel_id = "c".repeat(32);
    call("bot_relay.deliver", json!({"id":cancel_id,"profile":"work","message":"shape cancel","from_profile":"work"})).await.unwrap();
    assert_eq!(call("bot_relay.cancel", json!({"id":cancel_id,"author_id":"bot:work"})).await.unwrap()["status"], "cancelled");
    let settle_id = "d".repeat(32);
    call("bot_relay.deliver", json!({"id":settle_id,"profile":"work","message":"shape settle","from_profile":"work"})).await.unwrap();
    assert_eq!(call("bot_relay.settle", json!({"id":settle_id})).await.unwrap()["reason"], "runtime_coordination_required");

    // Worker verbs need a live producer claim (pid/birth/secret); exercise
    // register -> adopt -> persist(finish) on a fresh session.
    #[cfg(unix)]
    {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let birth = crate::worker_executions::live_birth(pid).unwrap();
        let worker_sid = call("session.create", json!({"title":"Worker shape"}))
            .await
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let generation = call("session.resume", json!({"session_id":worker_sid}))
            .await
            .unwrap()["execution_generation"]
            .as_u64()
            .unwrap();
        let profile_id = shared.profile_id.clone();
        let epoch = shared.authority_epoch;
        let secret = "w".repeat(32);
        let scope = |extra: Value| {
            let mut params = json!({
                "profile_id": profile_id,
                "session_id": worker_sid,
                "execution_id": "shape-fixture",
                "generation": generation,
                "pid": pid,
                "birth": birth,
                "secret": secret,
            });
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            params
        };
        let registered = call("worker.register", scope(json!({"kind":"compute"})))
            .await
            .unwrap();
        assert_eq!(registered["status"], "registered");
        let adopted = call("worker.adopt", scope(json!({}))).await.unwrap();
        assert_eq!(adopted["status"], "running");
        let finished = call(
            "worker.persist",
            scope(json!({"epoch":epoch,"sequence":1,"operation":"execution.finish","payload":{}})),
        )
        .await
        .unwrap();
        assert_eq!(finished["status"], "terminal");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    // Delegation doors need a resumed session; seed its ledger while closed
    // so the reopen recovers one interrupted and one completed child.
    {
        use mercury_engine::subagents::Progress;
        use std::collections::BTreeMap;
        let owner = call("session.create", json!({"title":"Delegation shape"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":owner})).await.unwrap();
        let ledger: BTreeMap<String, Progress> = BTreeMap::from([
            ("child-held".into(), Progress { id: "child-held".into(), delegation_id: "batch".into(), goal: "Hold".into(), status: "running".into(), started_at: 1700000000, updated_at: 1700000000, ..Default::default() }),
            ("child-done".into(), Progress { id: "child-done".into(), delegation_id: "batch".into(), goal: "Finish".into(), status: "completed".into(), summary: Some("Done".into()), task_index: 1, started_at: 1700000000, updated_at: 1700000060, ..Default::default() }),
        ]);
        let dir = shared.library.session_dir(&owner).unwrap();
        fs::write(dir.join("delegations.json"), serde_json::to_vec(&ledger).unwrap()).unwrap();
        call("session.resume", json!({"session_id":owner})).await.unwrap();
        let listed = call("subagent.list", json!({"session_id":owner})).await.unwrap();
        assert_eq!(listed["subagents"], json!([]));
        assert_eq!(listed["delegations"].as_array().unwrap().len(), 1);
        assert_eq!(listed["delegations"][0]["delegation_id"], "batch");
        assert_eq!(listed["delegations"][0]["status"], "interrupted");
        let missed = call("subagent.interrupt", json!({"session_id":owner,"subagent_id":"child-held"})).await.unwrap();
        assert_eq!(missed, json!({"found":false,"subagent_id":"child-held"}));
        assert_eq!(call("subagent.roster", json!({})).await.unwrap()["sessions"], json!([]));
        let status = call("delegation.status", json!({})).await.unwrap();
        assert_eq!(status["active"], json!([]));
        assert_eq!(status["paused"], false);
        assert_eq!(status["max_spawn_depth"], 1);
        assert_eq!(status["max_concurrent_children"], 3);
        assert_eq!(call("delegation.pause", json!({"paused":true})).await.unwrap(), json!({"paused":true}));
        assert_eq!(call("delegation.status", json!({})).await.unwrap()["paused"], true);
        assert_eq!(call("delegation.pause", json!({"paused":false})).await.unwrap(), json!({"paused":false}));
    }

    // Image verbs need a resumed session and real bytes; exercise them here.
    {
        use base64::Engine as _;
        let png = |width: u32, height: u32| {
            let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
            data.extend_from_slice(&13u32.to_be_bytes());
            data.extend_from_slice(b"IHDR");
            data.extend_from_slice(&width.to_be_bytes());
            data.extend_from_slice(&height.to_be_bytes());
            data
        };
        let image_sid = call("session.create", json!({"title":"Images"}))
            .await
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        call("session.resume", json!({"session_id":image_sid})).await.unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(png(2, 3));
        let attached = call(
            "image.attach_bytes",
            json!({"session_id":image_sid,"content_base64":encoded,"filename":"pixel.png"}),
        )
        .await
        .unwrap();
        assert_eq!(attached["attached"], true);
        assert_eq!(attached["name"], "pixel.png");
        assert_eq!(attached["count"], 1);
        let host = dir.path().join("host-pixel.png");
        fs::write(&host, png(4, 5)).unwrap();
        let by_path = call("image.attach", json!({"session_id":image_sid,"path":host}))
            .await
            .unwrap();
        assert_eq!(by_path["name"], "host-pixel.png");
        assert_eq!(by_path["count"], 2);
        let detached = call(
            "image.detach",
            json!({"session_id":image_sid,"path":attached["path"].clone()}),
        )
        .await
        .unwrap();
        assert_eq!(detached, json!({"detached":true,"count":1}));
    }

    let unanswered = [
        "llm.oneshot", "command.resolve", "skill.curator.consolidate",
        "free_tier.challenge_result", "display.start", "display.lease.acquire",
    ];
    let exercised_with_arguments = [
        "cron.cancel", "cron.recover", "cron.status", "cron.submit", "kanban.run",
        "image.attach", "image.attach_bytes", "image.detach",
        "worker.register", "worker.adopt", "worker.persist",
        "bot_relay.cancel", "bot_relay.deliver", "bot_relay.reply", "bot_relay.settle",
        "config.get", "config.set", "tools.configure", "mcp.servers.test",
        "profiles.configure", "profiles.create", "profiles.get_asset", "profiles.set_asset", "projects.archive", "projects.create", "projects.delete", "projects.project_sessions", "projects.update", "projects.get",
        "skill.curator.configure", "skill.curator.pin", "skill.curator.restore",
        "skill.protect", "skill.review.get", "skill.review.approve", "skill.review.reject",
        "spawn_tree.load", "spawn_tree.save",
        "delegation.pause", "delegation.status",
        "subagent.interrupt", "subagent.list", "subagent.roster",
        "inbox.read", "skill.rollback",
    ];
    for method in METHODS.iter().filter(|name| !name.starts_with("session.") && !name.starts_with("rollback.") && !unanswered.contains(name)
        && !exercised_with_arguments.contains(name))
    {
        call(method, json!({})).await.unwrap_or_else(|error| panic!("{method}: {}", error.message));
    }

    // Another authenticated client may look, and may not change the profile.
    let other = peer(false);
    for (method, params) in [("projects.create", json!({"folders":[folder]})), ("profiles.create", json!({"name":"x"})), ("cron.manage", json!({"action":"run","name":"a"})), ("session.delete", of())] {
        assert!(shared.dispatch(method, &params, &other).await.is_err(), "{method}");
    }
    assert!(shared.dispatch("projects.list", &json!({}), &other).await.is_ok());
    assert!(shared.dispatch("skill.learning.graph", &json!({}), &other).await.is_err());
    assert!(shared.dispatch("skill.curator.status", &json!({}), &other).await.is_err());
    assert_eq!(METHODS.len(), METHODS.iter().collect::<std::collections::BTreeSet<_>>().len());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn events_stats_counts_replay_buffers() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let empty = call("session.events.stats", json!({})).await.unwrap();
    assert_eq!(empty["sessions"], 0);
    assert_eq!(empty["events"], 0);
    assert_eq!(empty["bytes"], 0);
    assert_eq!(empty["max_per_session"], 512);
    assert_eq!(empty["max_bytes_per_session"], 524_288);
    assert_eq!(empty["max_bytes_process"], 33_554_432);

    let id = call("session.create", json!({"title":"Stats"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let session = shared.session(&id).await.unwrap();
    shared.emit(&session, "message.delta", json!({"text":"hi"}));
    shared.emit(&session, "message.done", json!({"text":"done"}));

    let stats = call("session.events.stats", json!({"profile":null})).await.unwrap();
    let replayed = call("session.events.since", json!({"session_id":id})).await.unwrap();
    assert_eq!(stats["sessions"], 1);
    assert_eq!(stats["events"], replayed["count"]);
    assert!(stats["bytes"].as_u64().unwrap() > 0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_detach_hands_back_without_closing() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let viewer = peer(true);
    let id = shared.dispatch("session.create", &json!({"title":"Detach"}), &viewer).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &viewer).await.unwrap();
    let subscription = snapshot["subscription_id"].as_str().unwrap().to_owned();
    // A subscription this peer does not hold answers detached:false, changing nothing.
    let refused = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":"nope"}), &viewer).await.unwrap();
    assert_eq!(refused, json!({"session_id":id,"subscription_id":"nope","detached":false}));
    let live = shared.session(&id).await.unwrap();
    assert!(lock(&live.peers).contains_key(&viewer.id));
    // Detaching mid-turn ends only this viewer's hold: the session stays live.
    lock(&live.view).running = true;
    let detached = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":subscription}), &viewer).await.unwrap();
    assert_eq!(detached["detached"], true);
    assert!(lock(&live.peers).is_empty());
    assert!(shared.dispatch("prompt.submit", &json!({"session_id":id,"request_id":"after-detach","text":"hi"}), &viewer).await.is_err(), "a detached peer can no longer submit");
    lock(&live.view).running = false;
    drop(live);
    // The stored row stays listed and resumable by a new peer.
    let next = peer(true);
    let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &next).await.unwrap();
    assert_eq!(snapshot["subscription_id"], json!(format!("{}:{id}", next.id)));
    assert!(shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":snapshot["subscription_id"].clone(),"end_reason":"Not Snake"}), &next).await.is_err());
    // A closing detach evicts the idle live session; its row stays resumable.
    let closing = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":snapshot["subscription_id"].clone(),"end_reason":"cli_close"}), &next).await.unwrap();
    assert_eq!(closing["detached"], true);
    assert!(!shared.sessions.lock().await.contains_key(&id));
    assert!(shared.library.session(&id).is_ok());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_detach_eviction_never_removes_a_concurrently_resumed_viewer() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    // Race the closing detach against a second peer's resume many
    // times. Whichever runs first, the resumed viewer must end up
    // subscribed to the live session in the table: the detach holds
    // the session-table lock across its idle check and removal (as
    // `session.close` does), so it can never evict a session another
    // client resumed in between.
    for iteration in 0..25 {
        let viewer = peer(true);
        let other = peer(true);
        let id = shared.dispatch("session.create", &json!({"title":format!("Detach race {iteration}")}), &viewer).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &viewer).await.unwrap();
        let subscription = snapshot["subscription_id"].as_str().unwrap().to_owned();
        let detach_shared = shared.clone();
        let detach_id = id.clone();
        let detach_sub = subscription.clone();
        let detach_peer = viewer.clone();
        let detach = tokio::spawn(async move {
            detach_shared.dispatch("session.detach", &json!({"session_id":detach_id,"subscription_id":detach_sub,"end_reason":"cli_close"}), &detach_peer).await
        });
        let resume_shared = shared.clone();
        let resume_id = id.clone();
        let resume_peer = other.clone();
        let resume = tokio::spawn(async move {
            resume_shared.dispatch("session.resume", &json!({"session_id":resume_id}), &resume_peer).await
        });
        let detached = detach.await.unwrap().unwrap();
        assert_eq!(detached["detached"], true, "iteration {iteration}");
        resume.await.unwrap().unwrap();
        let live = shared.session(&id).await.unwrap();
        let peers = lock(&live.peers);
        assert!(peers.contains_key(&other.id), "iteration {iteration}: resumed viewer lost its live session");
        assert!(!peers.contains_key(&viewer.id), "iteration {iteration}: detaching viewer still subscribed");
        drop(peers);
        drop(live);
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn account_usage_answers_contract_shape_and_rejects_unknown_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let id = shared.dispatch("session.create", &json!({"title":"Usage"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    // The fixture route is neither OpenCode Go nor Nous: no lines are
    // sourced, so the account blocks stay honestly empty/null.
    let usage = shared.dispatch("session.account_usage", &json!({"session_id":id}), &local).await.unwrap();
    assert_eq!(usage["lines"], json!([]));
    assert_eq!(usage["nous_lines"], json!([]));
    assert_eq!(usage["nous_route"], false);
    assert_eq!(usage["nous_usage"], Value::Null);
    assert!(shared.dispatch("session.account_usage", &json!({"session_id":"missing"}), &local).await.is_err());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_prune_modes_never_delete_live_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    // An ended (archived, closed) chat and a running live one.
    let old = call("session.create", json!({"title":"Old"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":old})).await.unwrap();
    call("catalog.session.set", json!({"session_id":old,"archived":true})).await.unwrap();
    let running = call("session.create", json!({"title":"Running"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let live = shared.session(&running).await.unwrap();
    lock(&live.view).running = true;
    call("catalog.session.set", json!({"session_id":running,"archived":true})).await.unwrap();
    // Dry run counts the ended chat without deleting anything.
    let dry = call("session.prune", json!({"filters":{"older_than_days":0},"dry_run":true})).await.unwrap();
    assert_eq!(dry["deleted"], 1, "{dry}");
    assert_eq!(dry["skipped"], 1, "{dry}");
    assert_eq!(dry["dry_run"], true);
    assert!(shared.library.session(&old).is_ok());
    // The real prune deletes only the ended chat; the running one survives.
    let pruned = call("session.prune", json!({"filters":{"older_than_days":0}})).await.unwrap();
    assert_eq!(pruned["deleted"], 1, "{pruned}");
    assert_eq!(pruned["skipped"], 1, "{pruned}");
    assert!(shared.library.session(&old).is_err());
    assert!(shared.library.session(&running).is_ok());
    lock(&live.view).running = false;
    // Named ids: the live and the unknown session are skipped, in order.
    let named = call("session.prune", json!({"ids":[running,"missing"]})).await.unwrap();
    assert_eq!(named["deleted"], 0, "{named}");
    assert_eq!(named["skipped_ids"], json!([running,"missing"]));
    // Exactly one mode is required.
    assert!(call("session.prune", json!({})).await.is_err());
    assert!(call("session.prune", json!({"ids":[],"empty":true})).await.is_err());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_prune_empty_and_never_active_sweeps() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let draft = call("session.create", json!({"title":"Draft"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":draft})).await.unwrap();
    // Creating the next chat moves the catalog's active marker off the draft
    // (the library never deletes its active session).
    call("session.create", json!({"title":"Next"})).await.unwrap();
    let swept = call("session.prune", json!({"empty":true})).await.unwrap();
    assert_eq!(swept["deleted"], 1, "{swept}");
    assert!(shared.library.session(&draft).is_err());
    let idle = call("session.create", json!({"title":"Idle"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":idle})).await.unwrap();
    let keeper = call("session.create", json!({"title":"Keeper"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":keeper})).await.unwrap();
    // Keep detached writers for both the candidate and the active chat.
    let held = shared.session(&idle).await.unwrap();
    let busy = call("session.prune", json!({"ids":[idle],"dry_run":true})).await.unwrap();
    assert_eq!(busy["skipped_ids"], json!([idle]));
    drop(held);
    drop(shared.session(&keeper).await.unwrap());
    assert!(call("session.prune", json!({"ids":false})).await.is_err());
    assert!(shared.sessions.lock().await.contains_key(&keeper));
    let dry = call("session.prune", json!({"never_active_days":0,"dry_run":true})).await.unwrap();
    assert_eq!(dry["routing_deleted"], 1, "{dry}");
    assert!(shared.sessions.lock().await.contains_key(&idle));
    let swept = call("session.prune", json!({"never_active_days":0})).await.unwrap();
    assert!(shared.sessions.lock().await.contains_key(&keeper));
    assert_eq!(swept["deleted"], 1, "{swept}");
    assert_eq!(swept["routing_deleted"], 1, "{swept}");
    assert!(swept["skipped"].is_number());
    assert!(shared.library.session(&idle).is_err());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_branch_forks_a_live_session() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let root = dir.path().join("data");
    // Seed a stored parent with two turns before the gateway opens it.
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Parent chat")).unwrap();
    let mut history = mercury_engine::History::default();
    for prompt in ["first question", "second question"] {
        history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: prompt.to_owned(),
            model: "fixture".to_owned(),
            entries: vec![mercury_engine::Entry::Assistant {
                text: "answer".to_owned(),
                calls: vec![],
                continuation: None,
            }],
            status: mercury_engine::Status::Complete,
        });
    }
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);

    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Shape probe: no session_id is invalid params, not a crash.
    let probe = call("session.branch", json!({})).await.unwrap_err();
    assert_eq!(probe.code, -32602);

    call("session.resume", json!({"session_id": parent.id})).await.unwrap();
    let branched = call("session.branch", json!({"session_id": parent.id})).await.unwrap();
    let child = branched["session_id"].as_str().unwrap().to_owned();
    assert_ne!(child, parent.id);
    assert_eq!(branched["stored_session_id"], child);
    assert_eq!(branched["parent"], parent.id);
    assert_eq!(branched["title"], "Parent chat #2");
    assert_eq!(branched["info"]["title"], "Parent chat #2");
    assert!(branched["message_count"].as_u64().unwrap() >= 2);
    assert!(branched["messages"].to_string().contains("first question"));

    // Unknown source is 4004; a source with no turns is 4008.
    let missing = call("session.branch", json!({"session_id": "missing-session"})).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    let empty = call("session.create", json!({"title": "Empty"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let nothing = call("session.branch", json!({"session_id": empty})).await.unwrap_err();
    assert_eq!(nothing.code, 4008);

    // name + count + idempotency_key mirror the upstream contract.
    let fork = json!({"session_id": parent.id, "name": "Fork", "count": 1, "idempotency_key": "retry-1"});
    let first = call("session.branch", fork.clone()).await.unwrap();
    let retry = call("session.branch", fork).await.unwrap();
    assert_eq!(first["title"], "Fork");
    assert_eq!(first["session_id"], retry["session_id"]);
    assert!(first["message_count"].as_u64().unwrap() < branched["message_count"].as_u64().unwrap());
    assert!(!first["messages"].to_string().contains("second question"));

    // branch_whole is the same fork without the echoed transcript.
    let whole = call("session.branch_whole", json!({"session_id": parent.id})).await.unwrap();
    assert_eq!(whole["parent"], parent.id);
    assert_eq!(whole["messages"], json!([]));
    assert_eq!(whole["messages_omitted"], true);
    gateway.shutdown().await.unwrap();
}

#[test]
fn reads_the_battery_report() {
    let text = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t87%; charging; 0:40 remaining";
    assert_eq!(battery_report(text).unwrap(), json!({"available":true,"percent":87,"plugged":true}));
    assert!(battery_report("Now drawing from 'AC Power'").is_none());
}
#[tokio::test]
async fn an_unreadable_conversation_is_left_out_of_the_session_list() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call =
        async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let good = call("session.create", json!({"title":"Good"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let bad = call("session.create", json!({"title":"Bad"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    call("session.close", json!({"session_id":good}))
        .await
        .unwrap();
    call("session.close", json!({"session_id":bad}))
        .await
        .unwrap();
    fs::write(
        shared
            .library
            .session_dir(&bad)
            .unwrap()
            .join("gateway.json"),
        "{not json",
    )
    .unwrap();

    let listed = call("session.list", json!({"scope":"stored"}))
        .await
        .unwrap();
    let ids: Vec<_> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].clone())
        .collect();
    assert_eq!(ids, vec![json!(good)]);
    // A keyed create still succeeds while another conversation is damaged.
    call(
        "session.create",
        json!({"title":"Keyed","request_id":"fixture-key"}),
    )
    .await
    .unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_control_requires_attachment_and_keeps_a_paused_loop_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config.clone())).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Control"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let session = json!({"session_id":sid});
    call("session.resume", session.clone()).await.unwrap();
    call("slash.exec", json!({"session_id":sid,"command":"/loop every 1h fixture loop --later --forever"})).await.unwrap();
    let active = call("session.control.read", session.clone()).await.unwrap();
    let updated = active["control"]["updated_at"].as_f64().unwrap();
    assert!(updated > 0.0 && updated < active["control"]["loop"]["next_due_at"].as_f64().unwrap());

    let pause = json!({"session_id":sid,"action":"loop.pause"});
    for other in [peer(true), Peer { canonical: false, ..peer(false) }] {
        assert!(gateway.shared.dispatch("session.control.read", &session, &other).await.is_err());
        assert!(gateway.shared.dispatch("session.control", &pause, &other).await.is_err());
    }
    for action in [json!(true), json!(-1), json!("x".repeat(10000))] {
        assert!(call("session.control", json!({"session_id":sid,"action":action})).await.is_err());
    }
    assert_eq!(call("session.control.read", session.clone()).await.unwrap()["control"]["loop"]["status"], "active");
    let paused = call("session.control", pause).await.unwrap();
    call("session.title", json!({"session_id":sid,"title":"Renamed"})).await.unwrap();
    let renamed = call("session.control.read", session.clone()).await.unwrap();
    assert_eq!(renamed["control"]["updated_at"], paused["control"]["updated_at"]);
    gateway.shutdown().await.unwrap();

    let reopened = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    reopened.shared.dispatch("session.resume", &session, &local).await.unwrap();
    let restored = reopened.shared.dispatch("session.control.read", &session, &local).await.unwrap();
    assert_eq!(restored["control"]["loop"]["status"], "paused");
    assert_eq!(restored["control"]["revision"], paused["control"]["revision"]);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn moving_a_chat_between_projects_follows_the_destination_and_refuses_an_open_chat() {
    let dir = tempfile::tempdir().unwrap();
    let (site, docs) = (dir.path().join("site"), dir.path().join("docs"));
    fs::create_dir(&site).unwrap();
    fs::create_dir(&docs).unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("profile"), config)).await.unwrap();
    let shared = gateway.shared.clone();
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
            let site_id = call("projects.create", json!({"primary_path":site,"name":"Site"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
    let docs_id = call("projects.create", json!({"primary_path":docs,"name":"Docs"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
    let created = call("session.create", json!({"title":"Plan","project_id":site_id})).await.unwrap();
    let id = created["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":id})).await.unwrap();

    // A destination that is not a project, and a missing one, are refused before anything moves.
    assert_eq!(call("catalog.session.move", json!({"session_id":id})).await.unwrap_err().code, -32602);
    assert_eq!(call("catalog.session.move", json!({"session_id":id,"project_id":""})).await.unwrap_err().code, -32602);
    assert_eq!(call("catalog.session.move", json!({"session_id":id,"project_id":"project-missing"})).await.unwrap_err().code, 4004);
    assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(site_id.as_str()));

    // The moved chat keeps its folder and files, and comes back in the destination workspace.
    let moved = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap();
    assert_eq!(moved["session"]["project_id"], json!(docs_id));
    assert_eq!(moved["session"]["directory"], json!(shared.library.session_dir(&id).unwrap().to_string_lossy()), "the chat keeps the folder it owns");
    let resumed = call("session.resume", json!({"session_id":id})).await.unwrap();
    assert_eq!(resumed["info"]["cwd"], json!(fs::canonicalize(&docs).unwrap().to_string_lossy()));
    assert_eq!(resumed["info"]["project_id"], json!(docs_id));
    let settings = Settings::read(&shared.library.session_dir(&id).unwrap()).unwrap();
    assert_eq!(settings.cwd.as_deref(), Some(fs::canonicalize(&docs).unwrap().as_path()));

    // A chat that is still open cannot move: its engine owns the workspace it opened with.
    let busy = call("catalog.session.move", json!({"session_id":id,"project_id":site_id})).await.unwrap_err();
    assert_eq!(busy.code, 4001);
    assert!(busy.message.contains("Close this conversation"), "{}", busy.message);
    assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(docs_id.as_str()));

    // Moving out of every project returns it to its own folder.
    call("session.close", json!({"session_id":id})).await.unwrap();
    let loose = call("catalog.session.move", json!({"session_id":id,"project_id":Value::Null})).await.unwrap();
    assert_eq!(loose["session"]["project_id"], Value::Null);
    let resumed = call("session.resume", json!({"session_id":id})).await.unwrap();
    assert_eq!(resumed["info"]["cwd"], json!(shared.library.session_dir(&id).unwrap().join("workspace").to_string_lossy()));
    drop(shared);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_prompt_refresh_aborts_the_move_and_a_retry_repairs_it() {
    use rusqlite::Connection;

    let dir = tempfile::tempdir().unwrap();
    let (site, docs) = (dir.path().join("site"), dir.path().join("docs"));
    fs::create_dir(&site).unwrap();
    fs::create_dir(&docs).unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let root = dir.path().join("profile");
    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = gateway.shared.clone();
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let site_id = call("projects.create", json!({"primary_path":site,"name":"Site"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
    let docs_id = call("projects.create", json!({"primary_path":docs,"name":"Docs"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
    let id = call("session.create", json!({"title":"Plan","project_id":site_id})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":id})).await.unwrap();
    let session_dir = shared.library.session_dir(&id).unwrap();
    let db_path = root.join("mercury.db");
    let conversation = format!("sessions/{id}");

    // Pin a snapshot that names the source workspace's instructions. A move must clear it.
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(r#"
            CREATE TABLE IF NOT EXISTS conversation_prompt_snapshots (
                conversation TEXT NOT NULL, scope TEXT NOT NULL, body TEXT NOT NULL,
                PRIMARY KEY (conversation, scope))
        "#).unwrap();
        db.execute(
            "INSERT INTO conversation_prompt_snapshots (conversation, scope, body)
             VALUES (?1, ?2, ?3) ON CONFLICT (conversation, scope) DO UPDATE SET body = excluded.body",
            rusqlite::params![conversation, "native", serde_json::to_string(&json!({"system":"source workspace instructions","tools":[]})).unwrap()],
        ).unwrap();
    }
    let snapshot_rows = |conversation: &str| -> i64 {
        Connection::open(&db_path).unwrap().query_row(
            "SELECT count(*) FROM conversation_prompt_snapshots WHERE conversation = ?1",
            [conversation], |row| row.get(0),
        ).unwrap()
    };
    assert_eq!(snapshot_rows(&conversation), 1, "the source snapshot must be pinned before the move");

    // A bot belongs to its roster. Reject a move without invalidating its pinned instructions.
    let bot = shared.library.create_bot("Ada", "", "", "").unwrap();
    let chat = shared.library.bot_chat(&bot.name).unwrap();
    let bot_conversation = format!("sessions/{}", chat.id);
    Connection::open(&db_path).unwrap().execute(
        "INSERT INTO conversation_prompt_snapshots (conversation, scope, body)
         SELECT ?1, scope, body FROM conversation_prompt_snapshots WHERE conversation = ?2",
        [&bot_conversation, &conversation],
    ).unwrap();
    assert_eq!(snapshot_rows(&bot_conversation), 1);
    assert_eq!(call("catalog.session.move", json!({"session_id":chat.id,"project_id":docs_id})).await.unwrap_err().code, -32602);
    assert_eq!(snapshot_rows(&bot_conversation), 1, "a refused move cleared the bot's prompt");
    let before_cwd = Settings::read(&session_dir).unwrap().cwd;

    // Fail only the snapshot clear: the trigger aborts its DELETE while catalog and settings
    // writes would still succeed. The old unwrap_or(false) called that a successful move.
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(r#"
            CREATE TRIGGER reject_snapshot_clear BEFORE DELETE ON conversation_prompt_snapshots
            BEGIN SELECT RAISE(ABORT, 'fixture rejected the prompt snapshot write'); END;
        "#).unwrap();
    }
    let failed = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap_err();
    assert_eq!(failed.code, -32603, "{failed:?}");
    assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(site_id.as_str()), "a failed refresh must not publish the destination");
    assert_eq!(Settings::read(&session_dir).unwrap().cwd, before_cwd, "settings must not change on a failed refresh");
    assert_eq!(snapshot_rows(&conversation), 1, "the stale source snapshot must survive for the retry");

    // Drop the fixture and retry: the move clears the snapshot and lands in the destination.
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch("DROP TRIGGER reject_snapshot_clear;").unwrap();
    }
    let moved = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap();
    assert_eq!(moved["moved"], json!(true));
    assert_eq!(moved["context_refreshed"], json!(true));
    assert_eq!(moved["session"]["project_id"], json!(docs_id));
    assert_eq!(snapshot_rows(&conversation), 0, "the retry repaired the stale source snapshot");
    assert_ne!(Settings::read(&session_dir).unwrap().cwd, before_cwd);

    drop(shared);
    gateway.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn worker_register_adopt_persist_round_trip_over_dispatch() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let birth = crate::worker_executions::live_birth(pid).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let remote = peer(false);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Worker chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let resumed = call("session.resume", json!({"session_id":sid})).await.unwrap();
    let generation = resumed["execution_generation"].as_u64().unwrap();
    let profile_id = gateway.shared.profile_id.clone();
    let epoch = gateway.shared.authority_epoch;
    let secret = "w".repeat(32);
    let scope = |execution_id: &str, pid: u32, birth: f64, secret: &str| {
        json!({
            "profile_id": profile_id,
            "session_id": sid,
            "execution_id": execution_id,
            "generation": generation,
            "pid": pid,
            "birth": birth,
            "secret": secret,
        })
    };
    let mut register_params = scope("compute-fixture", pid, birth, &secret);
    register_params["kind"] = json!("compute");

    let registered = call("worker.register", register_params.clone()).await.unwrap();
    assert_eq!(registered["status"], "registered");
    assert_eq!(registered["owner_epoch"], epoch);
    assert_eq!(registered["last_sequence"], 0);
    assert_eq!(registered["generation"], generation);
    // Identical re-register is idempotent.
    assert_eq!(call("worker.register", register_params.clone()).await.unwrap(), registered);
    // A different claim on the same execution id conflicts.
    let mut conflict = scope("compute-fixture", pid, birth, &"x".repeat(32));
    conflict["kind"] = json!("compute");
    let conflict = call("worker.register", conflict).await.unwrap_err();
    assert_eq!(conflict.data["reason"], "admission_conflict", "{conflict:?}");
    // Only compute producers register.
    let mut kanban = scope("kanban-fixture", pid, birth, &secret);
    kanban["kind"] = json!("kanban");
    let kanban = call("worker.register", kanban).await.unwrap_err();
    assert_eq!(kanban.data["reason"], "unsupported_producer", "{kanban:?}");
    // A dead pid refuses worker_not_live.
    let mut dead = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let dead_pid = dead.id();
    let dead_birth = crate::worker_executions::live_birth(dead_pid).unwrap();
    dead.kill().unwrap();
    dead.wait().unwrap();
    let mut dead_params = scope("dead-fixture", dead_pid, dead_birth, &secret);
    dead_params["kind"] = json!("compute");
    let dead = call("worker.register", dead_params).await.unwrap_err();
    assert_eq!(dead.data["reason"], "worker_not_live", "{dead:?}");

    // Adopt needs the registered claim; a wrong secret refuses.
    let wrong_scope = scope("compute-fixture", pid, birth, &"x".repeat(32));
    let wrong = call("worker.adopt", wrong_scope).await.unwrap_err();
    assert_eq!(wrong.data["reason"], "permission_denied", "{wrong:?}");
    let adopt_params = scope("compute-fixture", pid, birth, &secret);
    let adopted = call("worker.adopt", adopt_params.clone()).await.unwrap();
    assert_eq!(adopted["status"], "running");
    assert_eq!(adopted["owner_epoch"], epoch);

    let persist = |sequence: u64, operation: &str, body: Value| {
        let mut params = scope("compute-fixture", pid, birth, &secret);
        params["epoch"] = json!(epoch);
        params["sequence"] = json!(sequence);
        params["operation"] = json!(operation);
        params["payload"] = body;
        params
    };
    // session.title settles through the real catalog.
    let titled = call("worker.persist", persist(1, "session.title", json!({"title":"Worker Title","source":"user"}))).await.unwrap();
    assert_eq!(titled, json!({"value": true}));
    assert_eq!(gateway.shared.library.session(&sid).unwrap().title, "Worker Title");
    // Exact replay returns the stored receipt; a changed payload conflicts.
    assert_eq!(call("worker.persist", persist(1, "session.title", json!({"title":"Worker Title","source":"user"}))).await.unwrap(), titled);
    let conflict = call("worker.persist", persist(1, "session.title", json!({"title":"Other","source":"user"}))).await.unwrap_err();
    assert_eq!(conflict.data["reason"], "admission_conflict", "{conflict:?}");
    // next_title dedupes against the titled session.
    let next = call("worker.persist", persist(2, "session.next_title", json!({"base_title":"Worker Title"}))).await.unwrap();
    assert_eq!(next, json!({"value": "Worker Title #2"}));
    // Reads over the (empty) transcript.
    assert_eq!(call("worker.persist", persist(3, "session.lifecycle", json!({}))).await.unwrap(), json!({"value": "empty"}));
    assert_eq!(call("worker.persist", persist(4, "session.tail_role", json!({}))).await.unwrap(), json!({"value": null}));
    // The closed subset refuses everything it cannot settle.
    let refused = call("worker.persist", persist(5, "transcript.append", json!({"messages":[]}))).await.unwrap_err();
    assert_eq!(refused.data["reason"], "invalid_params", "{refused:?}");
    // Finish terminates; its receipt replays, retired reads refuse.
    assert_eq!(call("worker.persist", persist(5, "execution.finish", json!({}))).await.unwrap(), json!({"status": "terminal"}));
    let retired = call("worker.persist", persist(3, "session.lifecycle", json!({}))).await.unwrap_err();
    assert_eq!(retired.data["reason"], "stale_generation", "{retired:?}");
    assert_eq!(call("worker.persist", persist(5, "execution.finish", json!({}))).await.unwrap(), json!({"status": "terminal"}));

    // A canonical but non-local peer is refused before the handler: worker
    // verbs are private-local only, with no scoped-grant operation.
    let remote_refusal = gateway
        .shared
        .dispatch("worker.register", &register_params, &remote)
        .await
        .unwrap_err();
    assert_eq!(remote_refusal.code, 4403, "{remote_refusal:?}");
    assert_eq!(remote_refusal.data["reason"], "permission_denied");
    for method in ["worker.adopt", "worker.persist", "worker.register"] {
        assert!(crate::permissions::operation(method).is_none(), "{method}");
    }

    child.kill().unwrap();
    child.wait().unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn image_attach_bytes_submit_consumes_and_detach_drops_and_path_needs_local_native() {
    use base64::Engine as _;
    let png = |width: u32, height: u32| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data
    };
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let remote = peer(false);
    let sid = shared.dispatch("session.create", &json!({"title":"Images"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();

    // attach_bytes stages the snapshot and answers the upstream meta shape.
    let bytes = png(2, 3);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let attached = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"filename":"pixel.png"}), &local)
        .await
        .unwrap();
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["name"], "pixel.png");
    assert_eq!(attached["width"], 2);
    assert_eq!(attached["height"], 3);
    assert_eq!(attached["token_estimate"], 85);
    assert_eq!(attached["bytes"], bytes.len());
    assert_eq!(attached["count"], 1);
    let staged_path = attached["path"].as_str().unwrap().to_owned();
    assert!(staged_path.contains("attachments"), "{staged_path}");
    // The `data` alias and a data-URL wrapper decode the same way.
    let aliased = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"data":format!("data:image/png;base64,{encoded}")}), &local)
        .await
        .unwrap();
    assert_eq!(aliased["path"], staged_path);
    assert_eq!(aliased["name"], "image.png");

    // Strict keys and content refusals leave the staged set untouched.
    let probe = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"surprise":true}), &local)
        .await
        .unwrap_err();
    assert_eq!(probe.data["reason"], "invalid_params", "{probe:?}");
    let probe = shared.dispatch("image.attach_bytes", &json!({"session_id":sid}), &local).await.unwrap_err();
    assert!(probe.message.contains("content_base64 required"), "{}", probe.message);
    let text_b64 = base64::engine::general_purpose::STANDARD.encode(b"plain text, not an image");
    let probe = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":text_b64,"filename":"notes.png"}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("unsupported image"), "{}", probe.message);
    // A filename declaring a different image type than the magic bytes
    // prove refuses; the error names the file only, never the payload.
    let mismatch = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"filename":"pixel.jpg"}), &local)
        .await
        .unwrap_err();
    assert!(mismatch.message.contains("does not match"), "{}", mismatch.message);
    assert!(!mismatch.message.contains(&encoded[..16]), "{}", mismatch.message);
    let mut oversize = b"\x89PNG\r\n\x1a\n".to_vec();
    oversize.resize(4 * 1024 * 1024 + 1, 0);
    let oversize_b64 = base64::engine::general_purpose::STANDARD.encode(&oversize);
    let probe = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":oversize_b64}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("4 MiB"), "{}", probe.message);
    assert!(!probe.message.contains(&oversize_b64[..32]), "{}", probe.message);
    let live = shared.session(&sid).await.unwrap();
    assert_eq!(lock(&live.view).authority.staged.len(), 1);

    // Detach drops the staged snapshot; submitting it afterwards refuses.
    let missed = shared
        .dispatch("image.detach", &json!({"session_id":sid,"path":"/nowhere"}), &local)
        .await
        .unwrap();
    assert_eq!(missed, json!({"detached":false,"count":1}));
    let detached = shared
        .dispatch("image.detach", &json!({"session_id":sid,"path":staged_path.clone()}), &local)
        .await
        .unwrap();
    assert_eq!(detached, json!({"detached":true,"count":0}));
    let probe = shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"after-detach","text":"look","attachments":[{"path":staged_path,"mime":"image/png"}]}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("not staged"), "{}", probe.message);

    // Re-attaching and submitting consumes the staged image into the receipt.
    let reattached = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"filename":"pixel.png"}), &local)
        .await
        .unwrap();
    shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"image-1","text":"look","attachments":[{"path":reattached["path"].clone(),"mime":"image/png"}]}), &local)
        .await
        .unwrap();
    let receipt_attachments = {
        let view = lock(&live.view);
        view.authority.receipts.back().unwrap().attachments.clone()
    };
    assert_eq!(receipt_attachments.len(), 1);
    assert_eq!(receipt_attachments[0].media_type, "image/png");
    assert_eq!(receipt_attachments[0].name, "pixel.png");

    // The path variant reads a host file for a local-native peer only.
    let host = dir.path().join("host-pixel.png");
    fs::write(&host, png(6, 7)).unwrap();
    let refused = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":host}), &remote)
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert_eq!(refused.data["reason"], "permission_denied");
    let by_path = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":host}), &local)
        .await
        .unwrap();
    assert_eq!(by_path["name"], "host-pixel.png");
    assert_eq!(by_path["width"], 6);
    assert_eq!(by_path["height"], 7);
    let missing = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":dir.path().join("missing.png")}), &local)
        .await
        .unwrap_err();
    assert!(missing.message.contains("image not found"), "{}", missing.message);
    let fake = dir.path().join("fake.png");
    fs::write(&fake, b"plain text in image clothing").unwrap();
    let probe = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":fake}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("unsupported image"), "{}", probe.message);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn image_attach_refuses_a_member_peer_over_dispatch() {
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId,
    };
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let mut config = GatewayConfig::new(
        home.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: "fixture".into(),
            ..Default::default()
        },
    );
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let identity = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "image-member-fixture".into(),
    };
    let catalog = shared
        .auth
        .teams
        .initialize(
            &identity.issuer,
            reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture"),
        )
        .unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::general_scope(catalog.profile());
    let assignment = Assignment { member: MemberId::new(), role: RoleId::new(), scope };
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::AddMember {
                        member: assignment.member,
                        source: MembershipSource::Teams,
                        identity: identity.policy_binding(),
                    },
                    PolicyChange::CreateRole {
                        role: assignment.role,
                        definition: RoleDefinition {
                            name: "Participate".into(),
                            tier: 0,
                            permissions: [Permission::Access].into(),
                            scopes: [scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(assignment),
                    PolicyChange::SetTeamsEnabled(true),
                ],
            },
        )
        .unwrap();
    let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
    let member = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        provider_admin: false,
        verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
        member: Some(actor),
        principal: None,
        allow_unattached: false,
    };
    let local = peer(true);
    let sid = shared.dispatch("session.create", &json!({"title":"Images"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let host = home.path().join("host-pixel.png");
    fs::write(&host, b"\x89PNG\r\n\x1a\nfixture").unwrap();
    let refused = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":host}), &member)
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert!(lock(&shared.session(&sid).await.unwrap().view).authority.staged.is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn image_staging_refuses_beyond_count_and_combined_caps() {
    use base64::Engine as _;
    let png = |width: u32, size: usize| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.resize(size.max(data.len()), 0);
        data
    };
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let sid = shared.dispatch("session.create", &json!({"title":"Images"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    let attach = |bytes: Vec<u8>| {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let sid = sid.clone();
        let local = local.clone();
        async move { shared.dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded}), &local).await }
    };
    // Combined cap: two 3 MiB snapshots stage, the third (9 MiB) refuses.
    let first = attach(png(1, 3 * 1024 * 1024)).await.unwrap();
    attach(png(2, 3 * 1024 * 1024)).await.unwrap();
    let probe = attach(png(3, 3 * 1024 * 1024)).await.unwrap_err();
    assert!(probe.message.contains("combined limit"), "{}", probe.message);
    assert_eq!(lock(&shared.session(&sid).await.unwrap().view).authority.staged.len(), 2);
    // Detaching frees combined room; the same bytes then stage.
    shared.dispatch("image.detach", &json!({"session_id":sid,"path":first["path"].clone()}), &local).await.unwrap();
    attach(png(3, 3 * 1024 * 1024)).await.unwrap();
    // Count cap: fill to eight distinct snapshots, the ninth refuses.
    for width in 10..16 {
        attach(png(width, 64)).await.unwrap();
    }
    let probe = attach(png(99, 64)).await.unwrap_err();
    assert!(probe.message.contains("too many staged"), "{}", probe.message);
    assert_eq!(lock(&shared.session(&sid).await.unwrap().view).authority.staged.len(), 8);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stored_session_verbs_hide_move_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let listed = |rows: &Value| rows["sessions"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();

    // set_hidden: live tier, stored tier, list filtering, and validation.
    let live_sid = call("session.create", json!({"title":"Hidden live"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":live_sid})).await.unwrap();
    let stored_sid = call("session.create", json!({"title":"Hidden stored"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let kept_sid = call("session.create", json!({"title":"Kept visible"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let probe = call("session.set_hidden", json!({"session_id":live_sid})).await.unwrap_err();
    assert!(probe.message.contains("hidden required"), "{probe:?}");
    assert_eq!(call("session.set_hidden", json!({"session_id":"missing-session","hidden":true})).await.unwrap_err().code, 4004);
    let hidden = call("session.set_hidden", json!({"session_id":live_sid,"hidden":true})).await.unwrap();
    assert_eq!(hidden, json!({"hidden":true,"session_key":live_sid}));
    assert_eq!(call("session.set_hidden", json!({"session_id":stored_sid,"hidden":true})).await.unwrap()["session_key"], stored_sid);
    let visible = listed(&call("session.list", json!({"scope":"stored"})).await.unwrap());
    assert_eq!(visible, [kept_sid.clone()]);
    let everyone = listed(&call("session.list", json!({"scope":"stored","include_hidden":true})).await.unwrap());
    assert!(everyone.contains(&live_sid) && everyone.contains(&stored_sid) && everyone.contains(&kept_sid), "{everyone:?}");
    // The live session's own info advertises the flag, and unhiding restores the list.
    assert_eq!(call("session.info", json!({"session_id":live_sid})).await.unwrap()["stored_session_id"], live_sid);
    assert!(gateway.shared.library.session(&live_sid).unwrap().hidden);
    call("session.set_hidden", json!({"session_id":live_sid,"hidden":false})).await.unwrap();
    assert!(listed(&call("session.list", json!({"scope":"stored"})).await.unwrap()).contains(&live_sid));
    call("session.set_hidden", json!({"session_id":live_sid,"hidden":true})).await.unwrap();

    // workspace.move: stored re-home, live follow, and validation.
    let folder = dir.path().join("moved-workspace");
    std::fs::create_dir(&folder).unwrap();
    let canonical = std::fs::canonicalize(&folder).unwrap();
    assert!(call("session.workspace.move", json!({"cwd":folder})).await.unwrap_err().message.contains("session_key required"));
    assert!(call("session.workspace.move", json!({"session_key":kept_sid})).await.unwrap_err().message.contains("cwd"), "cwd is required");
    assert!(call("session.workspace.move", json!({"session_key":kept_sid,"cwd":dir.path().join("missing")})).await.unwrap_err().message.contains("does not exist"));
    assert_eq!(call("session.workspace.move", json!({"session_key":"missing-session","cwd":folder})).await.unwrap_err().code, 4004);
    // Both addresses at once, naming different chats: refused, nothing moves or flips.
    let smuggled = call("session.workspace.move", json!({"session_id":kept_sid,"session_key":live_sid,"cwd":folder})).await.unwrap_err();
    assert!(smuggled.message.contains("disagree"), "{smuggled:?}");
    assert_eq!(gateway.shared.library.workspace_for_session(&kept_sid).unwrap(), None);
    assert_eq!(gateway.shared.library.workspace_for_session(&live_sid).unwrap(), None);
    let smuggled_hide = call("session.set_hidden", json!({"session_id":live_sid,"session_key":kept_sid,"hidden":true})).await.unwrap_err();
    assert!(smuggled_hide.message.contains("disagree"), "{smuggled_hide:?}");
    assert!(!gateway.shared.library.session(&kept_sid).unwrap().hidden);
    let moved = call("session.workspace.move", json!({"session_key":kept_sid,"cwd":folder})).await.unwrap();
    assert_eq!(moved["cwd"], json!(canonical));
    assert_eq!(moved["branch"], Value::Null, "a plain folder has no git branch: {moved:?}");
    assert_eq!(gateway.shared.library.workspace_for_session(&kept_sid).unwrap(), Some(canonical.clone()));
    // A live session follows the move in its own info view.
    let live_moved = call("session.workspace.move", json!({"session_key":live_sid,"cwd":folder})).await.unwrap();
    assert_eq!(live_moved["cwd"], json!(canonical));
    let info = call("session.info", json!({"session_id":live_sid})).await.unwrap();
    assert_eq!(info["cwd"], json!(canonical.to_string_lossy()));
    assert_eq!(info["project_id"], json!(gateway.shared.library.session(&live_sid).unwrap().project_id));

    // session.save: the export document lands under sessions/saved.
    let missing = call("session.save", json!({"session_id":"missing-session"})).await.unwrap_err();
    assert_eq!(missing.code, 4004, "{missing:?}");
    let saved = call("session.save", json!({"session_id":kept_sid})).await.unwrap();
    let file = saved["file"].as_str().unwrap().to_owned();
    assert!(file.ends_with(".json"), "{file}");
    assert!(std::path::Path::new(&file).starts_with(gateway.shared.library.root().join("sessions").join("saved")), "{file}");
    let document: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(document["id"], kept_sid);
    assert!(document["messages"].is_array(), "{document}");
    assert_eq!(document["title"], "Kept visible");
    // A second save in the same second keeps a distinct file.
    let again = call("session.save", json!({"session_id":kept_sid})).await.unwrap();
    assert_ne!(again["file"], saved["file"]);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stored_branch_and_undo_follow_the_stored_parent() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let root = dir.path().join("data");
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Stored parent")).unwrap();
    let mut history = mercury_engine::History::default();
    for prompt in ["first question", "second question"] {
        history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: prompt.to_owned(),
            model: "fixture".to_owned(),
            entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
            status: mercury_engine::Status::Complete,
        });
    }
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);

    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Validation and the unknown-parent verdict.
    assert_eq!(call("session.branch_stored", json!({})).await.unwrap_err().code, -32602);
    assert_eq!(call("session.branch_stored", json!({"parent_session_id":"missing-session"})).await.unwrap_err().code, 4004);
    assert!(call("session.undo", json!({"session_id":parent.id,"intent":"sideways"})).await.unwrap_err().message.contains("intent"));

    // A stored-only parent branches whole, without the transcript crossing the wire.
    let branched = call("session.branch_stored", json!({"parent_session_id":parent.id})).await.unwrap();
    let child = branched["stored_session_id"].as_str().unwrap().to_owned();
    assert_ne!(child, parent.id);
    assert_eq!(branched["parent"], parent.id);
    assert_eq!(branched["messages"], json!([]));
    assert_eq!(branched["messages_omitted"], true);
    assert!(branched["message_count"].as_u64().unwrap() >= 2, "{branched}");

    // An explicit cwd re-homes the child after the copy.
    let folder = dir.path().join("branch-home");
    std::fs::create_dir(&folder).unwrap();
    let moved = call("session.branch_stored", json!({"parent_session_id":parent.id,"cwd":folder})).await.unwrap();
    let moved_child = moved["stored_session_id"].as_str().unwrap().to_owned();
    assert_eq!(shared.library.workspace_for_session(&moved_child).unwrap(), Some(std::fs::canonicalize(&folder).unwrap()));
    assert_eq!(moved["info"]["cwd"], json!(std::fs::canonicalize(&folder).unwrap().to_string_lossy()));

    // A bad cwd is refused before the copy: no orphan child is left behind.
    let catalogued = |library: &Library| library.list_sessions(&mercury_library::SessionQuery { archive: mercury_library::ArchiveFilter::All, include_hidden: true, ..Default::default() }).unwrap().len();
    let before = catalogued(&shared.library);
    let refused = call("session.branch_stored", json!({"parent_session_id":parent.id,"cwd":dir.path().join("missing-folder")})).await.unwrap_err();
    assert!(refused.message.contains("does not exist"), "{refused:?}");
    assert_eq!(catalogued(&shared.library), before, "a refused cwd move copies nothing");

    // Undo needs this socket attached; a fresh peer is refused before any rewind.
    let stranger = peer(true);
    let unattached = shared.dispatch("session.undo", &json!({"session_id":parent.id}), &stranger).await.unwrap_err();
    assert_eq!(unattached.code, 4001, "{unattached:?}");
    assert!(unattached.message.contains("not_attached") || unattached.message.contains("Resume"), "{unattached:?}");

    // Attached undo drops the last turn and reports the transcript rows removed.
    call("session.resume", json!({"session_id":parent.id})).await.unwrap();
    assert_eq!(call("session.info", json!({"session_id":parent.id})).await.unwrap()["hidden"], false);
    let undone = call("session.undo", json!({"session_id":parent.id})).await.unwrap();
    assert!(undone["removed"].as_u64().unwrap() >= 1, "{undone}");
    assert_eq!(undone["undo_hint"], Value::Null);
    let parent_dir = shared.library.session_dir(&parent.id).unwrap();
    assert_eq!(mercury_engine::conversation_turns(&parent_dir).unwrap(), 1);

    // A branch of a hidden parent stays hidden instead of resurfacing it.
    call("session.set_hidden", json!({"session_id":parent.id,"hidden":true})).await.unwrap();
    let hidden_branch = call("session.branch_stored", json!({"parent_session_id":parent.id})).await.unwrap();
    let hidden_child = hidden_branch["stored_session_id"].as_str().unwrap().to_owned();
    assert!(shared.library.session(&hidden_child).unwrap().hidden, "the child inherits the parent's hidden flag");
    call("session.set_hidden", json!({"session_id":parent.id,"hidden":false})).await.unwrap();

    // The private stored-session writes refuse a canonical non-local peer,
    // including branching (with or without a cwd move) around the move gate.
    let remote = peer(false);
    let branches_before = shared.library.branches(&parent.id).unwrap().len();
    for (method, params) in [
        ("session.set_hidden", json!({"session_id":parent.id,"hidden":true})),
        ("session.workspace.move", json!({"session_key":parent.id,"cwd":folder})),
        ("session.branch_stored", json!({"parent_session_id":parent.id})),
        ("session.branch_stored", json!({"parent_session_id":parent.id,"cwd":folder})),
        ("session.save", json!({"session_id":parent.id})),
    ] {
        let refused = shared.dispatch(method, &params, &remote).await.unwrap_err();
        assert_eq!(refused.code, 4403, "{method}: {refused:?}");
    }
    assert_eq!(shared.library.branches(&parent.id).unwrap().len(), branches_before, "a refused remote branch copies nothing");
    // Nothing landed: the chat is still visible and unmoved in the catalog.
    assert!(!shared.library.session(&parent.id).unwrap().hidden);
    gateway.shutdown().await.unwrap();
}
