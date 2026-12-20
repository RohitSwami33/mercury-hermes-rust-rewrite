use super::*;

use mercury_gateway_core::stock_plugins::WorkerJob;
use serde_json::json;

fn home() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin-data/kanban");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("enabled"), []).unwrap();
    dir
}

fn call(root: &Path, method: &str, params: Value) -> Value {
    let WorkerAction::Reply(value) = command(root, "alpha", method, params).unwrap() else {
        panic!("unexpected dispatch")
    };
    value
}

fn setup(root: &Path, board: &str) -> Value {
    call(
        root,
        "kanban.board.create",
        json!({"board":board,"lanes":{"draft":1,"check":2}}),
    )
}

fn spec(board: &str, task: &str) -> Value {
    json!({"board":board,"task_id":task,"title":"Test card","lane":"draft"})
}

fn pick(board: &str, req: &str) -> Value {
    json!({"board":board,"lane":"draft","worker":"ann","request_id":req})
}

fn ticket(root: &Path, board: &str, req: &str) -> Value {
    let mut t = call(root, "kanban.claim", pick(board, req))["claim"].clone();
    t["board"] = json!(board);
    t
}

fn job(root: &Path, t: &Value, cancel: bool) -> WorkerJob {
    let cmd = if cancel {
        "kanban.cancel"
    } else {
        "kanban.run"
    };
    let WorkerAction::Dispatch(job) = command(root, "alpha", cmd, t.clone()).unwrap() else {
        panic!("expected job")
    };
    job
}

fn receipt(session: &str, outcome: &str) -> WorkerReport {
    WorkerReport::Receipt(
        json!({"ref":{"session_id":session,"profile_id":"alpha"},"admission_id":"one",
    "status":"terminal","outcome":outcome,"result":{"answer":42}}),
    )
}

fn snapshot(root: &Path, board: &str) -> Value {
    call(root, "kanban.list", json!({"board":board}))
}

#[test]
fn optional_per_profile_storage_rejects_external_locations_and_mutated_routes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert!(!enabled(root));
    let create = json!({"board":"dev","lanes":{"draft":1}});
    assert!(command(root, "alpha", "kanban.board.create", create.clone()).is_err());
    assert!(!root.join("plugin-data").exists());
    let tmp = home();
    let root = tmp.path();
    assert!(enabled(root));
    assert!(command(root, "alpha", "kanban.list", json!({"board":"dev"})).is_err());
    assert!(!root.join("plugin-data/kanban/boards.sqlite3").exists());
    let view = setup(root, "dev");
    assert_eq!(view, setup(root, "dev"));
    assert!(command(root, "alpha", "kanban.board.create", create).is_err());
    assert!(command(root, "other", "kanban.list", json!({"board":"dev"})).is_err());
    for params in [
        json!({"board":"dev","db":"external"}),
        json!({"board":"../dev"}),
        json!("dev"),
        json!({"board":""}),
    ] {
        assert!(command(root, "alpha", "kanban.list", params).is_err());
    }
    for key in ["dev", "kanban:dev", "kanban:../:a", "worker:dev:test"] {
        assert!(bind(root, key, "id").is_err());
    }
    fs::remove_file(root.join("plugin-data/kanban/enabled")).unwrap();
    assert!(!enabled(root));
    assert!(command(root, "alpha", "kanban.list", json!({"board":"dev"})).is_err());
}

#[cfg(unix)]
#[test]
fn linked_plugin_home_marker_or_database_never_enables_cross_profile_writes() {
    use std::os::unix::fs::symlink;
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    let target = root.join("plugin-data/kanban");
    for path in [
        "plugin-data",
        "plugin-data/kanban",
        "plugin-data/kanban/enabled",
    ] {
        let other = tempfile::tempdir().unwrap();
        let link = other.path().join(path);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(root.join(path), link).unwrap();
        assert!(!enabled(other.path()));
    }
    let other = home();
    symlink(
        target.join("boards.sqlite3"),
        other.path().join("plugin-data/kanban/boards.sqlite3"),
    )
    .unwrap();
    assert!(
        command(
            other.path(),
            "alpha",
            "kanban.card.create",
            spec("dev", "secret")
        )
        .is_err()
    );
    assert_eq!(snapshot(root, "dev")["cards"], json!([]));
}

#[test]
fn prerequisite_result_releases_only_its_own_board_and_reports_the_same_history_to_a_second_reader()
{
    let alpha = home();
    let other = home();
    let root = alpha.path();
    for (home, board) in [(root, "red"), (root, "blue"), (other.path(), "red")] {
        setup(home, board);
        let mut spec = spec(board, "first");
        spec["attachments"] = json!({"notes.txt":"初稿"});
        spec["body"] = json!("make a draft");
        spec["model"] = json!("pinned");
        spec["provider"] = json!("endpoint:test");
        let added = call(home, "kanban.card.create", spec.clone());
        assert_eq!(added, call(home, "kanban.card.create", spec));
        call(
            home,
            "kanban.card.create",
            json!({"board":board,"task_id":"second","lane":"check","title":"Review","dependencies":["first"]}),
        );
    }
    let next = json!({"board":"red","lane":"check","request_id":"q","worker":"reviewer"});
    assert!(call(root, "kanban.claim", next.clone())["claim"].is_null());
    let t = ticket(root, "red", "one");
    assert_eq!(t, ticket(root, "red", "one"));
    let info = call(root, "kanban.claim", pick("red", "one"));
    assert_eq!(info["profile"], "alpha");
    assert_eq!(info["worker"], "ann");
    assert_eq!(info["lane"], "draft");
    assert_eq!(info["claim"]["task_id"], "first");
    assert_ne!(t, ticket(root, "blue", "one"));
    assert_ne!(t, ticket(other.path(), "red", "one"));
    let mut forged = t.clone();
    forged["board"] = json!("blue");
    assert!(command(root, "alpha", "kanban.run", forged).is_err());
    assert!(command(other.path(), "alpha", "kanban.run", t.clone()).is_err());
    let job = job(root, &t, false);
    assert_eq!(job.model.as_deref(), Some("pinned"));
    assert_eq!(job.provider.as_deref(), Some("endpoint:test"));
    assert!(
        job.prompt
            .contains("make a draft\n\nAttachment notes.txt\n初稿")
    );
    assert!(job.title.contains("Test card"));
    assert!(bind(root, &job.key, "session").unwrap());
    let done = record(root, &job.key, receipt("session", "complete")).unwrap();
    assert_eq!(done["state"], "done");
    assert_eq!(done["receipt"]["result"]["answer"], 42);
    assert_eq!(
        done,
        record(root, &job.key, receipt("session", "failed")).unwrap()
    );
    assert_eq!(done, call(root, "kanban.run", t));
    let visible = snapshot(root, "red");
    assert_eq!(visible["events"].as_array().unwrap().len(), 5);
    assert_eq!(visible["events"][4]["state"], "done");
    assert_eq!(visible["cards"][0], done);
    assert!(!visible.to_string().contains("claim_lock"));
    assert!(!visible.to_string().contains(&job.key));
    assert_eq!(
        call(root, "kanban.claim", next.clone())["claim"]["task_id"],
        "second"
    );
    assert!(call(other.path(), "kanban.claim", next.clone())["claim"].is_null());
    let mut blue = next;
    blue["board"] = json!("blue");
    assert!(call(root, "kanban.claim", blue)["claim"].is_null());
}

#[test]
fn competing_claims_have_one_winner_across_connections_and_cannot_reuse_earlier_tickets() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    for name in ["a", "b", "c"] {
        call(root, "kanban.card.create", spec("dev", name));
    }
    let start = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let start = &start;
        let claims = ["ann", "joe"].map(|req| {
            scope.spawn(move || {
                start.wait();
                call(root, "kanban.claim", pick("dev", req))
            })
        });
        claims.map(|handle| handle.join().unwrap())
    });
    assert_eq!(results.iter().filter(|r| !r["claim"].is_null()).count(), 1);
    let req = if results[0]["claim"].is_null() {
        "joe"
    } else {
        "ann"
    };
    let mut forged = pick("dev", req);
    forged["worker"] = json!("other");
    assert!(command(root, "alpha", "kanban.claim", forged).is_err());
    let mut wrong_lane = pick("dev", req);
    wrong_lane["lane"] = json!("check");
    assert!(command(root, "alpha", "kanban.claim", wrong_lane).is_err());
    let t = ticket(root, "dev", req);
    let mut stale = t.clone();
    stale["run_id"] = json!(0);
    assert!(command(root, "alpha", "kanban.run", stale).is_err());
    let key = job(root, &t, false).key;
    let cancelled = call(root, "kanban.cancel", t.clone());
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(call(root, "kanban.cancel", t.clone()), cancelled);
    assert!(!bind(root, &key, "late").unwrap());
    assert_eq!(
        record(root, &key, receipt("late", "complete")).unwrap(),
        cancelled
    );
    assert!(
        command(
            root,
            "alpha",
            "kanban.retry",
            json!({"board":"dev","task_id":"a","run_id":0})
        )
        .is_err()
    );
    let retry = json!({"board":"dev","task_id":"a","run_id":1});
    assert_eq!(call(root, "kanban.retry", retry.clone())["state"], "ready");
    assert!(command(root, "alpha", "kanban.retry", retry).is_err());
    assert!(command(root, "alpha", "kanban.claim", pick("dev", req)).is_err());
    assert!(command(root, "alpha", "kanban.run", t.clone()).is_err());
    let again = ticket(root, "dev", "fresh");
    assert_ne!(again["run_id"], t["run_id"]);
    assert_ne!(again["claim_lock"], t["claim_lock"]);
    assert_ne!(job(root, &again, false).key, key);
    assert!(!bind(root, &key, "late").unwrap());
    assert!(record(root, &key, receipt("late", "complete")).is_err());
    assert!(command(root, "alpha", "kanban.cancel", t).is_err());
}

#[test]
fn interrupted_submission_reconciles_only_its_own_session_and_never_frees_an_uncertain_lane() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    for name in ["a", "b"] {
        call(root, "kanban.card.create", spec("dev", name));
    }
    let t = ticket(root, "dev", "req");
    let first = job(root, &t, false);
    let key = &first.key;
    assert!(first.session.is_none());
    assert_eq!(job(root, &t, false).key, *key);
    assert!(bind(root, key, "").is_err());
    let bound = std::thread::scope(|scope| {
        ["s", "t"]
            .map(|id| scope.spawn(move || bind(root, key, id).unwrap()))
            .map(|h| h.join().unwrap())
    });
    assert_ne!(bound[0], bound[1]);
    let id = if bound[0] { "s" } else { "t" };
    assert_eq!(job(root, &t, false).session.as_deref(), Some(id));
    let p = json!({"board":"dev"});
    assert_eq!(
        pending(root, "alpha", "kanban.list", &p).unwrap(),
        vec![(key.clone(), id.to_owned())]
    );
    assert!(pending(root, "alpha", "kanban.run", &p).unwrap().is_empty());
    assert!(pending(root, "beta", "kanban.claim", &p).is_err());
    assert!(!bind(root, key, id).unwrap());
    assert_eq!(
        record(root, key, WorkerReport::Uncertain).unwrap()["state"],
        "uncertain"
    );
    assert_eq!(
        record(root, key, WorkerReport::ModelUnavailable).unwrap()["state"],
        "uncertain"
    );
    assert!(call(root, "kanban.claim", pick("dev", "two"))["claim"].is_null());
    assert!(
        command(
            root,
            "alpha",
            "kanban.retry",
            json!({"board":"dev","task_id":"a","run_id":1})
        )
        .is_err()
    );
    assert!(record(root, key, receipt("wrong", "complete")).is_err());
    let cancel = job(root, &t, true);
    assert!(cancel.cancel);
    assert_eq!(cancel.session.as_deref(), Some(id));
    let running = WorkerReport::Receipt(
        json!({"status":"started","admission_id":"one","ref":{"session_id":id}}),
    );
    assert_eq!(record(root, key, running).unwrap()["state"], "running");
    let swapped = WorkerReport::Receipt(
        json!({"status":"terminal","admission_id":"two","ref":{"session_id":id},"outcome":"complete"}),
    );
    assert!(record(root, key, swapped).is_err());
    assert!(
        record(
            root,
            key,
            WorkerReport::Receipt(json!({"ref":{"session_id":id}}))
        )
        .is_err()
    );
    assert_eq!(
        record(root, key, receipt(id, "cancelled")).unwrap()["state"],
        "cancelled"
    );
    assert_eq!(
        call(root, "kanban.claim", pick("dev", "two"))["claim"]["task_id"],
        "b"
    );
    assert!(
        pending(root, "alpha", "kanban.list", &p)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_definitive_gateway_error_frees_the_lane_and_keeps_retry_available() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    for task in ["a", "b"] {
        call(root, "kanban.card.create", spec("dev", task));
    }
    let first = ticket(root, "dev", "first");
    assert_eq!(first["task_id"], "a");
    let key = job(root, &first, false).key;
    assert!(bind(root, &key, "worker-a").unwrap());
    assert_eq!(record(root, &key, receipt("worker-a", "error")).unwrap()["state"], "failed");
    let next = ticket(root, "dev", "next");
    assert_eq!(next["task_id"], "b", "a terminal error releases the only lane");
    assert_eq!(call(root, "kanban.retry", json!({"board":"dev","task_id":"a","run_id":1}))["state"], "ready");
}

#[test]
fn an_unknown_gateway_error_keeps_its_lane_and_cannot_be_retried() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    call(root, "kanban.card.create", spec("dev", "a"));
    call(root, "kanban.card.create", spec("dev", "b"));
    let first = ticket(root, "dev", "first");
    let key = job(root, &first, false).key;
    assert!(bind(root, &key, "worker-a").unwrap());
    let WorkerReport::Receipt(mut report) = receipt("worker-a", "error") else { unreachable!() };
    report["result"]["unknown_execution"] = json!(true);
    assert_eq!(record(root, &key, WorkerReport::Receipt(report)).unwrap()["state"], "uncertain");
    assert!(call(root, "kanban.claim", pick("dev", "next"))["claim"].is_null());
    assert!(command(root, "alpha", "kanban.retry", json!({"board":"dev","task_id":"a","run_id":1})).is_err());
}

#[test]
fn retryable_infrastructure_and_blocked_model_have_different_board_specific_recovery() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "oncall");
    call(root, "kanban.card.create", spec("oncall", "a"));
    let t = ticket(root, "oncall", "req");
    let key = job(root, &t, false).key;
    let transient = record(root, &key, WorkerReport::Retryable).unwrap();
    assert_eq!(transient["state"], "claimed");
    assert!(
        transient["recovery"]
            .as_str()
            .unwrap()
            .contains("kanban.run for board oncall")
    );
    assert_eq!(job(root, &t, false).key, key);
    let blocked = record(root, &key, WorkerReport::ModelUnavailable).unwrap();
    assert_eq!(blocked["state"], "blocked");
    assert!(
        blocked["recovery"]
            .as_str()
            .unwrap()
            .contains("kanban.retry for board oncall")
    );
    assert!(!bind(root, &key, "session").unwrap());
    let retry = json!({"board":"oncall","task_id":"a","run_id":1,"model":"new","provider":"endpoint:local"});
    call(root, "kanban.retry", retry);
    let second = ticket(root, "oncall", "req2");
    let replacement = job(root, &second, false);
    assert_eq!(replacement.model.as_deref(), Some("new"));
    assert_eq!(replacement.provider.as_deref(), Some("endpoint:local"));
    assert!(bind(root, &replacement.key, "session").unwrap());
    assert_eq!(
        record(root, &replacement.key, receipt("session", "failed")).unwrap()["state"],
        "failed"
    );
}

fn review_request() -> board::Verification {
    serde_json::from_value(json!({"task_id":"a","run_id":1})).unwrap()
}

fn proof(requirement: &evidence::Requirement, legacy: bool) -> Result<evidence::Review> {
    use evidence::{Observation, Source, evaluate};
    let head = "a".repeat(40);
    Ok(evaluate(
        requirement,
        head.clone(),
        vec![Observation {
            head,
            context: "test".into(),
            source: if legacy {
                Source::CommitStatus
            } else {
                Source::CheckRun
            },
            expected_app: None,
            app_id: Some(14),
            url: Some("https://example.org/source".into()),
            state: "success".into(),
            attributable: false,
        }],
    ))
}

#[test]
fn only_the_checked_run_releases_dependents_and_unverifiable_evidence_survives_a_restart() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    let mut spec = spec("dev", "a");
    spec["check"] = json!({"owner":"acme","repo":"demo","pull":7,"app_id":14,"context":"test"});
    call(root, "kanban.card.create", spec);
    call(
        root,
        "kanban.card.create",
        json!({"board":"dev","task_id":"b","title":"Follow up","lane":"draft","dependencies":["a"]}),
    );
    let t = ticket(root, "dev", "req");
    assert!(
        verify(root, "alpha", "dev", review_request(), |_| panic!(
            "not finished"
        ))
        .is_err()
    );
    let key = job(root, &t, false).key;
    assert!(bind(root, &key, "s").unwrap());
    let waiting = record(root, &key, receipt("s", "complete")).unwrap();
    assert_eq!(waiting["state"], "awaiting_check");
    assert!(call(root, "kanban.claim", pick("dev", "next"))["claim"].is_null());
    assert!(
        verify(root, "wrong", "dev", review_request(), |_| panic!(
            "wrong profile"
        ))
        .is_err()
    );
    let stale = serde_json::from_value(json!({"task_id":"a","run_id":2})).unwrap();
    assert!(verify(root, "alpha", "dev", stale, |_| panic!("wrong run")).is_err());
    let check = |legacy| {
        verify(root, "alpha", "dev", review_request(), |req| {
            proof(req, legacy)
        })
    };
    check(true).unwrap();
    let blocked = snapshot(root, "dev")["cards"][0].clone();
    let evidence = &blocked["evidence"]["observations"][0];
    assert_eq!(blocked["state"], "awaiting_check");
    assert!(
        blocked["recovery"]
            .as_str()
            .unwrap()
            .contains("unverifiable")
    );
    assert_eq!(evidence["expected_app"], 14);
    assert_eq!(evidence["source"], "commit_status");
    assert_eq!(evidence["head"], "a".repeat(40));
    assert_eq!(evidence["context"], "test");
    assert_eq!(evidence["state"], "success");
    assert_eq!(evidence["url"], "https://example.org/source");
    assert_eq!(evidence["attributable"], false);
    assert!(evidence["app_id"].is_null());
    assert!(call(root, "kanban.claim", pick("dev", "next"))["claim"].is_null());
    assert!(
        command(
            root,
            "alpha",
            "kanban.verify",
            json!({"board":"dev","task_id":"a","run_id":1,"success":true})
        )
        .is_err()
    );
    verify(root, "alpha", "dev", review_request(), |_| {
        anyhow::bail!("offline")
    })
    .unwrap();
    let offline = snapshot(root, "dev")["cards"][0].clone();
    assert_eq!(offline["evidence"], blocked["evidence"]);
    assert_eq!(offline["state"], "awaiting_check");
    assert!(
        offline["recovery"]
            .as_str()
            .unwrap()
            .contains("unavailable")
    );
    #[cfg(not(feature = "github-checks"))]
    assert_eq!(
        call(
            root,
            "kanban.verify",
            json!({"board":"dev","task_id":"a","run_id":1})
        ),
        offline
    );
    // An overlapping request settles first while the previous lookup is in flight.
    let late = verify(root, "alpha", "dev", review_request(), |req| {
        check(false)?;
        proof(req, true)
    });
    assert!(late.is_err());
    let done = snapshot(root, "dev")["cards"][0].clone();
    assert_eq!(done["state"], "done");
    assert_eq!(done["evidence"]["observations"][0]["app_id"], 14);
    assert_eq!(done, call(root, "kanban.run", t));
    assert_eq!(
        call(root, "kanban.claim", pick("dev", "next"))["claim"]["task_id"],
        "b"
    );
}

#[test]
fn invalid_or_ambiguous_cards_do_not_change_the_board() {
    let tmp = home();
    let root = tmp.path();
    for lanes in [
        json!({}),
        json!({"no":0}),
        json!({"large":33}),
        json!({"../ext":1}),
    ] {
        assert!(
            command(
                root,
                "alpha",
                "kanban.board.create",
                json!({"board":"dev","lanes":lanes})
            )
            .is_err()
        );
    }
    let initial = setup(root, "dev");
    for (name, value) in [
        ("title", json!(" ")),
        ("title", json!("a".repeat(161))),
        ("task_id", json!("../red")),
        ("task_id", json!("x".repeat(65))),
        ("lane", json!("other")),
        ("attachments", json!({"../notes":"x"})),
        ("attachments", json!({"":"x"})),
        ("body", json!("x".repeat(65_536))),
        ("dependencies", json!(["missing"])),
        ("dependencies", json!(["a"])),
        ("model", json!("")),
        ("model", json!("x".repeat(257))),
        ("provider", json!("test\nprovider")),
        ("file", json!("file")),
    ] {
        let mut card = spec("dev", "a");
        card[name] = value;
        assert!(
            command(root, "alpha", "kanban.card.create", card).is_err(),
            "{name}"
        );
    }
    for (name, value) in [
        ("owner", json!("../demo")),
        ("repo", json!("..")),
        ("repo", json!("test?x")),
        ("pull", json!(0)),
        ("context", json!("")),
        ("app_id", json!(0)),
        ("app_id", json!(-1)),
        ("state", json!("success")),
    ] {
        let mut card = spec("dev", "a");
        card["check"] = json!({"owner":"acme","repo":"test","pull":1,"context":"build"});
        card["check"][name] = value;
        assert!(
            command(root, "alpha", "kanban.card.create", card).is_err(),
            "{name}"
        );
    }
    assert_eq!(snapshot(root, "dev"), initial);
    call(root, "kanban.card.create", spec("dev", "a"));
    let mut changed = spec("dev", "a");
    changed["body"] = json!("changed");
    assert!(command(root, "alpha", "kanban.card.create", changed).is_err());
}

#[test]
fn event_sequence_is_monotonic_and_keeps_the_latest_512_changes() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    call(root, "kanban.card.create", spec("dev", "a"));
    transaction(root, "dev", None, |board| {
        for run in 1..=171 {
            let WorkerAction::Reply(locked) = board.handle(Command::parse(
                "kanban.claim",
                json!({"worker":"a","lane":"draft","request_id":run.to_string()}),
            )?)?
            else {
                panic!()
            };
            let claim = locked["claim"].clone();
            assert_eq!(claim["run_id"], run);
            board.handle(Command::parse("kanban.cancel", claim)?)?;
            board.handle(Command::parse(
                "kanban.retry",
                json!({"task_id":"a","run_id":run}),
            )?)?;
        }
        Ok(())
    })
    .unwrap();
    let history = snapshot(root, "dev")["events"].as_array().unwrap().clone();
    assert_eq!(history.len(), 512);
    assert_eq!(history[0]["sequence"], 3);
    assert_eq!(history[0]["worker"], "a");
    assert_eq!(history[511]["sequence"], 514);
    assert_eq!(history[511]["state"], "ready");
}

#[test]
fn pre_admission_refusals_and_late_or_missing_reports_cannot_free_a_running_card() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    call(root, "kanban.card.create", spec("dev", "a"));
    let key = job(root, &ticket(root, "dev", "id"), false).key;
    for report in [WorkerReport::Uncertain, WorkerReport::RejectedRoute] {
        assert_eq!(record(root, &key, report).unwrap()["state"], "claimed");
    }
    assert!(bind(root, &key, "one").unwrap());
    assert_eq!(
        record(root, &key, WorkerReport::Retryable).unwrap()["state"],
        "dispatching"
    );
    assert_eq!(
        record(root, &key, WorkerReport::RejectedRoute).unwrap()["state"],
        "blocked"
    );
    call(
        root,
        "kanban.retry",
        json!({"board":"dev","task_id":"a","run_id":1}),
    );
    let key = job(root, &ticket(root, "dev", "id2"), false).key;
    assert!(bind(root, &key, "two").unwrap());
    let running = || {
        WorkerReport::Receipt(
            json!({"status":"queued","admission_id":"id","ref":{"session_id":"two"}}),
        )
    };
    assert_eq!(record(root, &key, running()).unwrap()["state"], "running");
    let history = snapshot(root, "dev")["events"].clone();
    record(root, &key, running()).unwrap();
    assert_eq!(snapshot(root, "dev")["events"], history);
    assert_eq!(
        record(root, &key, WorkerReport::RejectedRoute).unwrap()["state"],
        "running"
    );
    assert_eq!(
        record(root, &key, WorkerReport::Uncertain).unwrap()["state"],
        "uncertain"
    );
    let interrupted = WorkerReport::Receipt(
        json!({"status":"terminal","admission_id":"id","ref":{"session_id":"two"},"outcome":"interrupted","result":{"unknown_execution":true}}),
    );
    let uncertain = record(root, &key, interrupted).unwrap();
    assert_eq!(uncertain["state"], "uncertain");
    assert!(uncertain["recovery"].is_string());
    assert!(
        command(
            root,
            "alpha",
            "kanban.retry",
            json!({"board":"dev","task_id":"a","run_id":2})
        )
        .is_err()
    );
}

#[test]
fn large_worker_results_link_to_the_native_receipt_only_above_the_retained_limit() {
    let tmp = home();
    let root = tmp.path();
    setup(root, "dev");
    for size in [16_382, 16_383] {
        let name = size.to_string();
        call(root, "kanban.card.create", spec("dev", &name));
        let key = job(root, &ticket(root, "dev", &name), false).key;
        assert!(bind(root, &key, "two").unwrap());
        let value = "x".repeat(size);
        let report = WorkerReport::Receipt(
            json!({"status":"terminal","admission_id":"id","ref":{"session_id":"two"},"outcome":"complete","result":value}),
        );
        let done = record(root, &key, report).unwrap();
        let result = &done["receipt"]["result"];
        if size == 16_382 {
            assert_eq!(result, &value)
        } else {
            assert_eq!(result["truncated"], true)
        }
        let history = snapshot(root, "dev");
        let event = history["events"].as_array().unwrap().last().unwrap();
        assert_eq!(event["admission_id"], "id");
        assert_eq!(event["session_id"], "two");
    }
}

#[test]
fn verification_validates_the_repository_before_attempting_a_lookup() {
    let invalid = evidence::Requirement {
        owner: "acme".into(),
        repo: "..".into(),
        context: "ci".into(),
        app_id: None,
        pull: 7,
    };
    assert!(
        lookup(&invalid)
            .err()
            .unwrap()
            .to_string()
            .contains("Invalid repository")
    );
}
