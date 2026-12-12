use super::*;

fn fixture() -> (tempfile::TempDir, Store, ExternalFire, DateTime<Utc>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_gateway(dir.path()).unwrap();
    let now = instant("2026-10-20T09:00:00Z").unwrap();
    let job = store
        .create(
            Draft {
                name: "Brief".into(),
                prompt: "summarize".into(),
                deliver: "inbox".into(),
                schedule: "every 1m".into(),
                ..Default::default()
            },
            now,
        )
        .unwrap();
    let fire = store.arm_external("home", &job.id, now).unwrap().fire;
    let at = instant(&fire.fire_at).unwrap();
    (dir, store, fire, at)
}

#[test]
fn a_manual_run_an_external_slot_and_its_retries_survive_owner_restart() {
    let (dir, store, fire, at) = fixture();
    let before = at - Duration::seconds(1);
    let manual = store
        .claim_gateway_now(&fire.job_id, "manual", before)
        .unwrap();
    assert!(manual.run.manual && manual.run.scheduled_instant.is_none());
    store.begin(&manual, before).unwrap();
    assert!(store.fire_external(&fire, at, true).is_err());
    store
        .finish_gateway_inbox(&manual, "by hand".into(), at)
        .unwrap();

    let first = store.fire_external(&fire, at, true).unwrap();
    assert!(!first.duplicate);
    assert_ne!(manual.run.id, first.run_id);
    assert!(store.fire_external(&fire, at, true).unwrap().duplicate);
    assert!(store.claim_due(at).unwrap().is_empty());
    drop(store);

    let owner = Store::open_gateway(dir.path()).unwrap();
    let retry = owner.fire_external(&fire, at, true).unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.run_id, first.run_id);
    let mut claims = owner.gateway_claims().unwrap();
    assert_eq!(claims.len(), 1);
    let claim = claims.pop().unwrap();
    assert_eq!(claim.run.scheduled_instant, Some(fire.fire_at.clone()));
    assert!(!claim.run.manual);
    owner.begin(&claim, at).unwrap();
    owner
        .finish_gateway_output(&claim, "on time".into(), at)
        .unwrap();
    drop(owner);

    let owner = Store::open_gateway(dir.path()).unwrap();
    owner.publish_inbox_delivery(&first.run_id, at).unwrap();
    owner.publish_inbox_delivery(&first.run_id, at).unwrap();
    let next = owner.arm_external("home", &fire.job_id, at).unwrap();
    assert_ne!(next.fire.fire_at, fire.fire_at);
    assert!(owner.fire_external(&fire, at, true).unwrap().duplicate);
    assert_eq!(owner.runs(&fire.job_id).unwrap().len(), 2);
    let (items, _) = owner.inbox_items(10).unwrap();
    assert_eq!(items.len(), 2);
    assert!(
        items
            .iter()
            .any(|item| item.run_id == first.run_id && item.output == "on time")
    );
    assert!(
        items
            .iter()
            .any(|item| item.run_id == manual.run.id && item.output == "by hand")
    );
}

#[test]
fn simultaneous_external_delivery_and_native_sweep_share_a_single_claim() {
    let (_dir, store, fire, at) = fixture();
    std::thread::scope(|scope| {
        let local = scope.spawn(|| store.claim_due(at).unwrap());
        let other = scope.spawn(|| store.fire_external(&fire, at, true).unwrap());
        let external = store.fire_external(&fire, at, true).unwrap();
        let other = other.join().unwrap();
        assert_eq!(external.run_id, other.run_id);
        assert_eq!(
            local.join().unwrap().len()
                + usize::from(!external.duplicate)
                + usize::from(!other.duplicate),
            1
        );
    });
    assert_eq!(store.gateway_claims().unwrap().len(), 1);
    assert_eq!(store.runs(&fire.job_id).unwrap().len(), 1);
}

#[test]
fn a_ticket_is_scoped_to_one_profile_revision_and_time_window() {
    let (dir, store, mut fire, at) = fixture();
    let before = at - Duration::seconds(1);
    let persisted = String::from_utf8(export(dir.path()).unwrap().unwrap()).unwrap();
    assert!(!persisted.contains(&fire.token));
    assert!(store.fire_external(&fire, before, true).is_err());
    assert!(
        store
            .fire_external(&fire, at + Duration::seconds(120), true)
            .is_err()
    );
    assert!(store.fire_external(&fire, at, false).is_err());
    fire.profile_id = "elsewhere".into();
    assert!(store.fire_external(&fire, at, true).is_err());
    fire.profile_id = "home".into();
    fire.job_id.push('x');
    assert!(store.fire_external(&fire, at, true).is_err());
    fire.job_id.pop();
    fire.fire_at = stamp(before);
    assert!(store.fire_external(&fire, at, true).is_err());
    fire.fire_at = stamp(at);
    let ticket = store.arm_external("home", &fire.job_id, before).unwrap();
    assert!(store.fire_external(&fire, at, true).is_err());
    fire.token = "z".repeat(43);
    assert!(store.fire_external(&fire, at, true).is_err());
    let job = store.jobs().unwrap().pop().unwrap();
    store.update(&job.id, job.draft(), before).unwrap();
    assert!(store.fire_external(&ticket.fire, at, true).is_err());
    let new = store.arm_external("home", &job.id, before).unwrap().fire;
    store.pause(&job.id, before).unwrap();
    assert!(store.arm_external("home", &job.id, before).is_err());
    store.resume(&job.id, before).unwrap();
    assert!(
        store
            .fire_external(&new, instant(&new.fire_at).unwrap(), true)
            .is_err()
    );
    assert!(store.all_runs().unwrap().is_empty());
}

#[test]
fn a_full_scheduler_does_not_consume_a_valid_ticket() {
    let (_dir, store, fire, at) = fixture();
    let mut others = Vec::new();
    for name in ["first", "second"] {
        let job = store
            .create(
                Draft {
                    prompt: name.into(),
                    paused: true,
                    ..Default::default()
                },
                at,
            )
            .unwrap();
        others.push(store.claim_gateway_now(&job.id, name, at).unwrap());
    }
    assert!(store.fire_external(&fire, at, true).is_err());
    assert!(store.runs(&fire.job_id).unwrap().is_empty());
    store.begin(&others[0], at).unwrap();
    store
        .finish(
            &others[0],
            Outcome::Completed {
                output: String::new(),
            },
            at,
        )
        .unwrap();
    assert!(!store.fire_external(&fire, at, true).unwrap().duplicate);
}
