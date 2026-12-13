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

#[test]
fn only_an_enabled_unpaused_unexhausted_job_can_be_armed() {
    let (_dir, store, _fire, at) = fixture();
    let mut job = store.jobs().unwrap().pop().unwrap();
    for enabled in [true, false] {
        for paused in [true, false] {
            for used in [0, 1, 2] {
                job.enabled = enabled;
                job.paused_at = paused.then(|| stamp(at));
                job.repeat.times = Some(1);
                job.repeat.completed = used;
                assert_eq!(scheduled(&job), enabled && !paused && used == 0);
            }
        }
    }
}

#[test]
fn grace_and_cleanup_use_the_exact_expiry_boundary() {
    let (_dir, store, fire, at) = fixture();
    let mut job = store.jobs().unwrap().pop().unwrap();
    assert_eq!(occurrence_grace(&job, at).unwrap(), 120);
    job.grace_minutes = Some(0);
    assert_eq!(occurrence_grace(&job, at).unwrap(), 30);
    job.grace_minutes = Some(7);
    assert_eq!(occurrence_grace(&job, at).unwrap(), 420);
    let expires = at + Duration::seconds(120);
    let second = store.create(job.draft(), expires).unwrap();
    assert!(store.fire_external(&fire, expires, true).is_err());
    let next = store.arm_external("home", &second.id, expires).unwrap();
    assert_eq!(
        instant(&next.expires_at).unwrap() - instant(&next.fire.fire_at).unwrap(),
        Duration::seconds(300)
    );
    let pending = permits(&store.read().unwrap()).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending.contains_key(&fingerprint(&next.fire.token)));
    assert!(!pending.contains_key(&fingerprint(&fire.token)));
}

#[test]
fn pausing_editing_or_removing_one_job_only_revokes_its_own_tickets() {
    let (dir, store, fire, at) = fixture();
    let now = at - Duration::seconds(10);
    let first = store.jobs().unwrap().pop().unwrap();
    let other = store.create(first.draft(), now).unwrap();
    let retained = store.arm_external("home", &other.id, now).unwrap().fire;
    let check = |revoked: &ExternalFire| {
        let pending = permits(&store.read().unwrap()).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending.contains_key(&fingerprint(&retained.token)));
        assert!(!pending.contains_key(&fingerprint(&revoked.token)));
    };
    store.pause(&first.id, now).unwrap();
    check(&fire);
    store.resume(&first.id, now).unwrap();
    let edited = store.arm_external("home", &first.id, now).unwrap().fire;
    store.update(&first.id, first.draft(), now).unwrap();
    check(&edited);
    let last = store.arm_external("home", &first.id, now).unwrap().fire;
    let run = store.claim_gateway_now(&first.id, "manual", now).unwrap();
    store.remove(&first.id).unwrap();
    check(&last);
    assert!(store.remove(&first.id).is_err());
    assert_eq!(store.jobs().unwrap().len(), 1);
    assert!(
        store
            .all_runs()
            .unwrap()
            .iter()
            .any(|r| r.id == run.run.id && r.cancel_requested)
    );
    drop(store);
    let owner = Store::open_gateway(dir.path()).unwrap();
    assert_eq!(owner.jobs().unwrap()[0].id, other.id);
    assert!(
        owner
            .fire_external(&last, instant(&last.fire_at).unwrap(), true)
            .is_err()
    );
    assert!(
        !owner
            .fire_external(&retained, instant(&retained.fire_at).unwrap(), true)
            .unwrap()
            .duplicate
    );
}

#[test]
fn the_next_slot_stays_distinct_from_the_previous_scheduled_receipt() {
    let (_dir, store, fire, at) = fixture();
    let previous = store.fire_external(&fire, at, true).unwrap();
    let claim = store.gateway_claims().unwrap().pop().unwrap();
    store.begin(&claim, at).unwrap();
    store
        .finish_gateway_inbox(&claim, "first".into(), at)
        .unwrap();
    let next = store.arm_external("home", &fire.job_id, at).unwrap().fire;
    let due = instant(&next.fire_at).unwrap();
    assert!(due > at);
    let second = store.fire_external(&next, due, true).unwrap();
    assert!(!second.duplicate);
    assert_ne!(second.run_id, previous.run_id);
    assert_eq!(
        store.fire_external(&next, due, true).unwrap().run_id,
        second.run_id
    );
    assert_eq!(
        store.fire_external(&fire, due, true).unwrap().run_id,
        previous.run_id
    );
    assert_eq!(store.runs(&fire.job_id).unwrap().len(), 2);
}

#[test]
fn both_timer_and_external_receipts_outlive_run_pruning_and_restart() {
    for native in [false, true] {
        let (dir, store, fire, at) = fixture();
        let winner = if native {
            store.claim_due(at).unwrap().pop().unwrap().run.id
        } else {
            store.fire_external(&fire, at, true).unwrap().run_id
        };
        let claim = store.gateway_claims().unwrap().pop().unwrap();
        store.begin(&claim, at).unwrap();
        store
            .finish_gateway_inbox(&claim, "done".into(), at)
            .unwrap();
        store
            .transaction(|doc| {
                let mut seed = doc.runs[0].clone();
                seed.manual = true;
                seed.scheduled_instant = None;
                seed.gateway_job = None;
                for i in 1..MAX_RUNS {
                    seed.id = format!("old-{i}");
                    seed.gateway_request_id = Some(format!("manual-{i}"));
                    doc.runs.push(seed.clone());
                }
                Ok(())
            })
            .unwrap();
        store
            .claim_gateway_now(&fire.job_id, "another", at)
            .unwrap();
        assert!(
            !store
                .runs(&fire.job_id)
                .unwrap()
                .iter()
                .any(|r| r.id == winner)
        );
        drop(store);
        let owner = Store::open_gateway(dir.path()).unwrap();
        let retry = owner.fire_external(&fire, at, true).unwrap();
        assert!(retry.duplicate);
        assert_eq!(retry.run_id, winner);
        assert!(
            owner
                .fire_external(&fire, at + Duration::seconds(301), true)
                .is_err()
        );
    }
}

#[test]
fn earlier_permits_can_still_resolve_a_retained_run() {
    let (_dir, store, fire, at) = fixture();
    let winner = store.fire_external(&fire, at, true).unwrap();
    store
        .transaction(|doc| {
            doc.extra.get_mut(KEY).unwrap()[fingerprint(&fire.token)]
                .as_object_mut()
                .unwrap()
                .remove("run_id");
            Ok(())
        })
        .unwrap();
    assert_eq!(
        store.fire_external(&fire, at, true).unwrap().run_id,
        winner.run_id
    );
}
