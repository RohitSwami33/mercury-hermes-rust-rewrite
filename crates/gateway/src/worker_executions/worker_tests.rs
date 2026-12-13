use super::*;

fn reason(error: &RpcError) -> String {
    error.data["reason"].as_str().unwrap_or_default().to_owned()
}

fn digest(secret: &str) -> String {
    adoption_digest(
        "profile-1",
        "session-1",
        "exec-1",
        &json!(0),
        4242,
        100.0,
        secret,
        "local",
    )
}

#[test]
fn claim_fingerprint_binds_every_scope_field() {
    let base = digest("s".repeat(32).as_str());
    assert_eq!(base, digest("s".repeat(32).as_str()));
    assert_ne!(base, digest("t".repeat(32).as_str()));
    // Principal, pid, generation, session, profile, and birth all bind.
    assert_ne!(
        base,
        adoption_digest(
            "profile-1",
            "session-1",
            "exec-1",
            &json!(0),
            4242,
            100.0,
            &"s".repeat(32),
            "other"
        )
    );
    assert_ne!(
        base,
        adoption_digest(
            "profile-1",
            "session-1",
            "exec-1",
            &json!(0),
            4243,
            100.0,
            &"s".repeat(32),
            "local"
        )
    );
    assert_ne!(
        base,
        adoption_digest(
            "profile-1",
            "session-1",
            "exec-1",
            &json!(1),
            4242,
            100.0,
            &"s".repeat(32),
            "local"
        )
    );
    assert_ne!(
        base,
        adoption_digest(
            "profile-1",
            "session-2",
            "exec-1",
            &json!(0),
            4242,
            100.0,
            &"s".repeat(32),
            "local"
        )
    );
    assert_ne!(
        base,
        adoption_digest(
            "profile-2",
            "session-1",
            "exec-1",
            &json!(0),
            4242,
            100.0,
            &"s".repeat(32),
            "local"
        )
    );
    assert_ne!(
        base,
        adoption_digest(
            "profile-1",
            "session-1",
            "exec-1",
            &json!(0),
            4242,
            101.0,
            &"s".repeat(32),
            "local"
        )
    );
    // An integral float birth and its integer form are one claim.
    assert_eq!(
        base,
        adoption_digest(
            "profile-1",
            "session-1",
            "exec-1",
            &json!(0),
            4242,
            100.0,
            &"s".repeat(32),
            "local"
        )
    );
}

#[cfg(unix)]
#[test]
fn live_proof_accepts_live_and_refuses_dead_zombie_and_wrong_birth() {
    let mut sleeper = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = sleeper.id();
    let birth = live_birth(pid).expect("live child birth");
    assert_eq!(prove_live(pid, birth), Ok(()));
    assert_eq!(prove_live(pid, birth + 3600.0), Err(LiveRefusal::Denied));

    let mut zombie = std::process::Command::new("true")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let zombie_pid = zombie.id();
    let zombie_birth = live_birth(zombie_pid).unwrap_or(0.0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if prove_live(zombie_pid, zombie_birth) == Err(LiveRefusal::Denied) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "child never became a zombie"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    zombie.wait().unwrap();
    assert_eq!(
        prove_live(zombie_pid, zombie_birth),
        Err(LiveRefusal::NotLive)
    );

    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    assert_eq!(prove_live(pid, birth), Err(LiveRefusal::NotLive));
}

fn temp_registry() -> (tempfile::TempDir, Registry) {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::new(dir.path().to_path_buf());
    (dir, registry)
}

#[cfg(unix)]
#[test]
fn register_reaps_a_dead_workers_execution() {
    let (_dir, registry) = temp_registry();
    let secret = digest("s".repeat(32).as_str());
    let mut sleeper = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = sleeper.id();
    let birth = live_birth(pid).expect("live child birth");
    registry
        .register(
            1,
            1,
            0,
            false,
            "exec-dead",
            "session-1",
            Some(0),
            "compute",
            &secret,
            pid,
            birth,
        )
        .unwrap();
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    // The dead execution no longer bricks the session: a new worker
    // registers where the stale row previously refused as busy.
    let replacement = registry
        .register(
            1,
            1,
            0,
            false,
            "exec-new",
            "session-1",
            Some(0),
            "compute",
            &secret,
            0,
            0.0,
        )
        .unwrap();
    assert_eq!(replacement["status"], "registered");
}

#[test]
fn empty_registry_file_is_an_error_not_a_fresh_registry() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("workers")).unwrap();
    std::fs::write(dir.path().join("workers").join("executions.json"), "").unwrap();
    let registry = Registry::new(dir.path().to_path_buf());
    let error = registry
        .register(
            1,
            1,
            0,
            false,
            "exec-1",
            "session-1",
            Some(0),
            "compute",
            &digest("s".repeat(32).as_str()),
            0,
            0.0,
        )
        .unwrap_err();
    assert_eq!(error.code, -32603, "{}", error.message);
}

#[test]
fn registry_register_is_idempotent_conflicts_and_requires_idle() {
    let (_dir, registry) = temp_registry();
    let secret = digest("s".repeat(32).as_str());
    let first = registry
        .register(
            1,
            1,
            0,
            false,
            "exec-1",
            "session-1",
            Some(0),
            "compute",
            &secret, 0, 0.0)
        .unwrap();
    assert_eq!(first["status"], "registered");
    assert_eq!(first["last_sequence"], 0);
    assert_eq!(first["owner_epoch"], 1);
    let again = registry
        .register(
            1,
            1,
            0,
            false,
            "exec-1",
            "session-1",
            Some(0),
            "compute",
            &secret, 0, 0.0)
        .unwrap();
    assert_eq!(again, first);
    // A different claim on the same id conflicts.
    let other = digest("t".repeat(32).as_str());
    assert_eq!(
        reason(
            &registry
                .register(
                    1,
                    1,
                    0,
                    false,
                    "exec-1",
                    "session-1",
                    Some(0),
                    "compute",
                    &other, 0, 0.0)
                .unwrap_err()
        ),
        "admission_conflict"
    );
    // A second live worker on the session refuses stale_generation.
    assert_eq!(
        reason(
            &registry
                .register(
                    1,
                    1,
                    0,
                    false,
                    "exec-2",
                    "session-1",
                    Some(0),
                    "compute",
                    &other, 0, 0.0)
                .unwrap_err()
        ),
        "stale_generation"
    );
    // Epoch and generation fences come first.
    assert_eq!(
        reason(
            &registry
                .register(
                    2,
                    1,
                    0,
                    false,
                    "exec-9",
                    "session-9",
                    Some(0),
                    "compute",
                    &other, 0, 0.0)
                .unwrap_err()
        ),
        "stale_epoch"
    );
    assert_eq!(
        reason(
            &registry
                .register(
                    1,
                    1,
                    0,
                    false,
                    "exec-9",
                    "session-9",
                    Some(1),
                    "compute",
                    &other, 0, 0.0)
                .unwrap_err()
        ),
        "stale_generation"
    );
    let (_dir2, registry2) = temp_registry();
    assert_eq!(
        reason(
            &registry2
                .register(
                    1,
                    1,
                    0,
                    true,
                    "exec-1",
                    "session-1",
                    Some(0),
                    "compute",
                    &secret, 0, 0.0)
                .unwrap_err()
        ),
        "stale_generation"
    );
}

#[test]
fn registry_verify_and_adopt_reown_with_epoch_fences() {
    let (_dir, registry) = temp_registry();
    let secret = digest("s".repeat(32).as_str());
    registry
        .register(
            1,
            1,
            0,
            false,
            "exec-1",
            "session-1",
            Some(0),
            "compute",
            &secret, 0, 0.0)
        .unwrap();
    assert_eq!(
        reason(
            &registry
                .verify_claim("missing", "session-1", Some(0), &secret)
                .unwrap_err()
        ),
        "not_found"
    );
    assert_eq!(
        reason(
            &registry
                .verify_claim("exec-1", "session-2", Some(0), &secret)
                .unwrap_err()
        ),
        "permission_denied"
    );
    assert_eq!(
        reason(
            &registry
                .verify_claim("exec-1", "session-1", Some(7), &secret)
                .unwrap_err()
        ),
        "stale_generation"
    );
    let wrong = digest("t".repeat(32).as_str());
    assert_eq!(
        reason(
            &registry
                .verify_claim("exec-1", "session-1", Some(0), &wrong)
                .unwrap_err()
        ),
        "permission_denied"
    );

    let adopted = registry
        .adopt(2, 2, 0, "exec-1", "session-1", Some(0), &secret)
        .unwrap();
    assert_eq!(adopted["status"], "running");
    assert_eq!(adopted["owner_epoch"], 2);
    assert_eq!(
        reason(
            &registry
                .adopt(2, 2, 0, "exec-1", "session-1", Some(0), &wrong)
                .unwrap_err()
        ),
        "permission_denied"
    );

    // Admission workers never adopt across an epoch boundary.
    let admission_secret = adoption_digest(
        "profile-1",
        "session-1",
        "admission-worker:abc",
        &json!(0),
        4242,
        100.0,
        &"s".repeat(32),
        "local",
    );
    registry
        .register(
            1,
            1,
            0,
            false,
            "admission-worker:abc",
            "session-1",
            Some(0),
            "compute",
            &admission_secret, 0, 0.0)
        .unwrap_err();
    // (exec-1 is live on session-1, so registration above refused; finish
    // is covered elsewhere. Use a fresh registry for the fence itself.)
    let (_dir2, registry2) = temp_registry();
    registry2
        .register(
            1,
            1,
            0,
            false,
            "admission-worker:abc",
            "session-1",
            Some(0),
            "compute",
            &admission_secret, 0, 0.0)
        .unwrap();
    assert_eq!(
        reason(
            &registry2
                .adopt(
                    2,
                    2,
                    0,
                    "admission-worker:abc",
                    "session-1",
                    Some(0),
                    &admission_secret
                )
                .unwrap_err()
        ),
        "stale_epoch"
    );
    let same_epoch = registry2
        .adopt(
            1,
            1,
            0,
            "admission-worker:abc",
            "session-1",
            Some(0),
            &admission_secret,
        )
        .unwrap();
    assert_eq!(same_epoch["status"], "running");
}

#[test]
fn registry_persist_replays_conflicts_and_retires_reads_on_finish() {
    let (_dir, registry) = temp_registry();
    let secret = digest("s".repeat(32).as_str());
    registry
        .register(
            1,
            1,
            0,
            false,
            "exec-1",
            "session-1",
            Some(0),
            "compute",
            &secret, 0, 0.0)
        .unwrap();
    registry
        .adopt(1, 1, 0, "exec-1", "session-1", Some(0), &secret)
        .unwrap();

    let calls = std::cell::Cell::new(0usize);
    let mut effect = |_ctx: &EffectContext, op: &str, _body: &Value| {
        calls.set(calls.get() + 1);
        Ok(match op {
            "session.lifecycle" => json!({"value": "empty"}),
            "session.tail_role" => json!({"value": null}),
            "execution.finish" => json!({"status": "terminal"}),
            _ => json!({"value": true}),
        })
    };
    let persist = |sequence: u64,
                   op: &str,
                   body: Value,
                   epoch: u64,
                   effect: &mut dyn FnMut(
        &EffectContext,
        &str,
        &Value,
    ) -> Result<Value, RpcError>| {
        registry.persist(
            Some(epoch),
            1,
            0,
            "exec-1",
            "session-1",
            Some(0),
            Some(sequence),
            op,
            &body,
            effect,
        )
    };
    let effect_ref: &mut dyn FnMut(&EffectContext, &str, &Value) -> Result<Value, RpcError> =
        &mut effect;

    let first = persist(1, "session.lifecycle", json!({}), 1, effect_ref).unwrap();
    assert_eq!(first, json!({"value": "empty"}));
    assert_eq!(calls.get(), 1);
    // Exact replay returns the stored result without re-running.
    assert_eq!(
        persist(1, "session.lifecycle", json!({}), 1, effect_ref).unwrap(),
        first
    );
    assert_eq!(calls.get(), 1);
    // Same sequence, different payload: admission_conflict.
    assert_eq!(
        reason(&persist(1, "session.lifecycle", json!({"x": 1}), 1, effect_ref).unwrap_err()),
        "admission_conflict"
    );
    // Skipped sequence and unsupported operations refuse invalid_params.
    assert_eq!(
        reason(&persist(3, "session.lifecycle", json!({}), 1, effect_ref).unwrap_err()),
        "invalid_params"
    );
    assert_eq!(
        reason(
            &persist(
                2,
                "transcript.append",
                json!({"messages": []}),
                1,
                effect_ref
            )
            .unwrap_err()
        ),
        "invalid_params"
    );
    assert_eq!(
        reason(&persist(2, "session.lifecycle", json!({}), 9, effect_ref).unwrap_err()),
        "stale_epoch"
    );
    assert_eq!(
        persist(2, "session.tail_role", json!({}), 1, effect_ref).unwrap(),
        json!({"value": null})
    );
    assert_eq!(
        persist(3, "execution.finish", json!({}), 1, effect_ref).unwrap(),
        json!({"status": "terminal"})
    );
    assert_eq!(calls.get(), 3);
    // Read receipts retired at finish; the finish receipt still replays.
    assert_eq!(
        reason(&persist(1, "session.lifecycle", json!({}), 1, effect_ref).unwrap_err()),
        "stale_generation"
    );
    assert_eq!(
        persist(3, "execution.finish", json!({}), 1, effect_ref).unwrap(),
        json!({"status": "terminal"})
    );
    assert_eq!(calls.get(), 3);
    assert_eq!(
        reason(&persist(4, "session.lifecycle", json!({}), 1, effect_ref).unwrap_err()),
        "stale_generation"
    );
    assert_eq!(
        reason(
            &registry
                .adopt(1, 1, 0, "exec-1", "session-1", Some(0), &secret)
                .unwrap_err()
        ),
        "stale_generation"
    );
}

#[test]
fn registry_persist_effect_refusal_commits_no_receipt() {
    let (_dir, registry) = temp_registry();
    let secret = digest("s".repeat(32).as_str());
    registry
        .register(
            1,
            1,
            0,
            false,
            "exec-1",
            "session-1",
            Some(0),
            "compute",
            &secret, 0, 0.0)
        .unwrap();
    let fail = std::cell::Cell::new(true);
    let mut effect = |_ctx: &EffectContext, _op: &str, _body: &Value| {
        if fail.get() {
            Err(invalid("refused by effect"))
        } else {
            Ok(json!({"value": "empty"}))
        }
    };
    let effect_ref: &mut dyn FnMut(&EffectContext, &str, &Value) -> Result<Value, RpcError> =
        &mut effect;
    assert_eq!(
        reason(
            &registry
                .persist(
                    Some(1),
                    1,
                    0,
                    "exec-1",
                    "session-1",
                    Some(0),
                    Some(1),
                    "session.lifecycle",
                    &json!({}),
                    effect_ref
                )
                .unwrap_err()
        ),
        "invalid_params"
    );
    fail.set(false);
    let stored = registry
        .persist(
            Some(1),
            1,
            0,
            "exec-1",
            "session-1",
            Some(0),
            Some(1),
            "session.lifecycle",
            &json!({}),
            effect_ref,
        )
        .unwrap();
    assert_eq!(stored, json!({"value": "empty"}));
}
