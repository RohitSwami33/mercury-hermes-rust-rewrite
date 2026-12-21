//! A paused draft or an Inbox prompt routine is created once. The editor names each draft with a random key and
//! the job keeps a receipt of it, so a save retried after a lost reply returns the job the first
//! attempt committed and never a second one.
//!
//! The key is a UUIDv7, so it carries the time it was made and is good for [`KEY_LIFETIME`]. A key
//! whose job is removed is remembered as spent until it is too old to be accepted anyway, so no
//! retry, however late, recreates a deleted routine.
use super::*;
use ring::digest::{SHA256, digest};

/// The receipt a paused draft's job carries, under upstream's field name.
const RECEIPT: &str = "paused_draft";
const INBOX_RECEIPT: &str = "inbox_request";
/// The keys whose jobs were removed, each as its hash and the time the key was made, in the
/// document beside the jobs.
const RETIRED: &str = "retired_drafts";
/// Keys made before this millisecond are refused. It only moves forward, so a spent key that was
/// forgotten stays refused when the clock is set back.
const EXPIRED_BEFORE: &str = "drafts_expired_before";
/// How long after it was made a key can still create its routine.
const KEY_LIFETIME: Duration = Duration::hours(24);
/// How far ahead of this machine's clock an editor's clock may run.
const CLOCK_SKEW: Duration = Duration::minutes(5);
/// Spent keys are never dropped to make room. Past this many, new paused drafts wait until the
/// oldest expire.
const MAX_RETIRED: usize = 4096;

/// A previous attempt already committed this draft, and the job or the request no longer matches.
#[derive(Debug, PartialEq, Eq)]
pub struct DraftConflict;

impl std::fmt::Display for DraftConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This routine was already saved. Open it in Routines to review or edit it.")
    }
}

impl std::error::Error for DraftConflict {}

/// The key is older than [`KEY_LIFETIME`], so whether its routine was once saved and deleted is no
/// longer known.
#[derive(Debug, PartialEq, Eq)]
pub struct DraftExpired;

impl std::fmt::Display for DraftExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This draft waited too long to be saved. Check Routines for an earlier copy, then save it again.")
    }
}

impl std::error::Error for DraftExpired {}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The millisecond a key was made: a canonical lowercase UUIDv7, the only key an editor sends.
fn made_at(key: &str) -> Option<i64> {
    let canonical = key.len() == 36 && key.bytes().enumerate().all(|(at, byte)| match at {
        8 | 13 | 18 | 23 => byte == b'-',
        14 => byte == b'7',
        19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
        _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
    });
    canonical.then(|| i64::from_str_radix(&[&key[..8], &key[9..13]].concat(), 16).ok()).flatten()
}

pub fn is_draft_key(key: &str) -> bool {
    made_at(key).is_some()
}

/// Whether a key an editor still holds is too old to save with. The store also refuses it.
pub fn draft_key_expired(key: &str, now: DateTime<Utc>) -> bool {
    made_at(key).is_none_or(|made| made < (now - KEY_LIFETIME).timestamp_millis())
}

fn spent(key: &str) -> String {
    hex(digest(&SHA256, key.as_bytes()).as_ref())
}

fn retired(document: &mut Document) -> &mut Vec<serde_json::Value> {
    let retired = document.extra.entry(RETIRED.into()).or_insert_with(|| serde_json::json!([]));
    if !retired.is_array() {
        *retired = serde_json::json!([]);
    }
    retired.as_array_mut().expect("the retired list is an array")
}

/// Refuse a key that is too old or dated ahead of the clock, and forget the spent keys that are now
/// refused for their age. Returns how many spent keys are still remembered.
fn admit(document: &mut Document, made: i64, now: DateTime<Utc>) -> Result<usize> {
    let floor = document.extra.get(EXPIRED_BEFORE).and_then(serde_json::Value::as_i64).unwrap_or(i64::MIN);
    let cutoff = floor.max((now - KEY_LIFETIME).timestamp_millis());
    if made < cutoff {
        return Err(DraftExpired.into());
    }
    ensure!(made <= (now + CLOCK_SKEW).timestamp_millis(), "A paused draft key is dated in the future");
    let retired = retired(document);
    let remembered = retired.len();
    retired.retain(|entry| entry["made"].as_i64().is_some_and(|made| made >= cutoff));
    let kept = retired.len();
    if kept < remembered {
        document.extra.insert(EXPIRED_BEFORE.into(), cutoff.into());
    }
    Ok(kept)
}

/// The request as it was sent, not as it parses: a relative time resolves differently each attempt.
fn request_digest(draft: &Draft) -> String {
    let request = serde_json::json!([
        draft.name, draft.prompt, draft.schedule, draft.timezone, draft.workdir, draft.model,
        draft.provider, draft.repeat, draft.deliver, draft.catch_up, draft.grace_minutes,
        draft.script, draft.no_agent, draft.monitor, draft.required_skills,
    ]);
    hex(digest(&SHA256, request.to_string().as_bytes()).as_ref())
}

/// Note on the receipt that its job went live, so a late retry of the save can no longer claim it
/// as the untouched draft, whatever is done to the job afterwards.
pub(super) fn went_live(job: &mut Job) {
    if job.enabled && let Some(receipt) = job.extra.get_mut(RECEIPT).and_then(serde_json::Value::as_object_mut) {
        receipt.insert("resumed".into(), true.into());
    }
}

fn receipt_key(job: &Job) -> Option<&str> {
    job.extra.get(RECEIPT).or_else(|| job.extra.get(INBOX_RECEIPT))?.get("id")?.as_str()
}

/// Spend the key of a job that is being removed, in the same write that removes it.
pub(super) fn retire(document: &mut Document, job_id: &str) {
    let key = document.jobs.iter().find(|job| job.id == job_id)
        .and_then(receipt_key).map(str::to_owned);
    let Some((key, made)) = key.and_then(|key| Some((spent(&key), made_at(&key)?))) else { return };
    retired(document).push(serde_json::json!({"key": key, "made": made}));
}

impl Store {
    /// Create the paused job for `key`, or return the one an earlier attempt created. The job never
    /// runs before an explicit resume. A retry conflicts when it carries different content, when
    /// the job has been resumed since, or when the job was removed, and a key with no job is
    /// refused as expired once it is older than [`KEY_LIFETIME`].
    pub fn create_paused_draft(&self, key: &str, draft: Draft, now: DateTime<Utc>) -> Result<Job> {
        ensure!(draft.paused, "Paused creation requires paused=true");
        self.save_once(key, draft, now, RECEIPT)
    }

    /// An active prompt with the profile defaults. Replays acknowledge the original ID
    /// without changing a routine that was later edited, paused or completed.
    pub fn create_inbox_routine(
        &self, key: &str, name: String, prompt: String, schedule: String, now: DateTime<Utc>,
    ) -> Result<String> {
        let draft = Draft { name, prompt, schedule, deliver: "inbox".into(), ..Default::default() };
        Ok(self.save_once(key, draft, now, INBOX_RECEIPT)?.id)
    }

    fn save_once(&self, key: &str, draft: Draft, now: DateTime<Utc>, field: &str) -> Result<Job> {
        let made = made_at(key).context("A routine needs a UUIDv7 key")?;
        let receipt = serde_json::json!({"id": key, "digest": request_digest(&draft)});
        let spent = spent(key);
        self.transaction(|document| {
            // The receipt is looked up before the draft is parsed, so a one-shot whose time has
            // passed since the first attempt still answers with the job that attempt saved.
            if let Some(job) = document.jobs.iter().find(|job| receipt_key(job) == Some(key)) {
                let same = job.extra.get(field) == Some(&receipt) && (field == INBOX_RECEIPT || !job.enabled);
                return if same { Ok(job.clone()) } else { Err(DraftConflict.into()) };
            }
            let remembered = admit(document, made, now)?;
            if retired(document).iter().any(|entry| entry["key"] == spent.as_str()) {
                return Err(DraftConflict.into());
            }
            ensure!(remembered < MAX_RETIRED, "Too many paused drafts were deleted today. Try again later.");
            ensure!(document.jobs.len() < MAX_JOBS, "Too many scheduled jobs");
            let mut job = build(draft, now, None)?;
            job.extra.insert(field.into(), receipt);
            document.jobs.push(job.clone());
            Ok(job)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two keys made at 2026-12-01T10:00:00Z, the time these tests start at.
    const KEY: &str = "01a2310c-0100-7a52-8a0e-9c1d3f2a6b7c";
    const OTHER: &str = "01a2310c-0100-7f3b-9c6d-8e9f0a1b2c3d";

    /// The `number`th key made at `made`.
    fn key(made: DateTime<Utc>, number: u64) -> String {
        let made = made.timestamp_millis();
        format!("{:08x}-{:04x}-7000-8000-{number:012x}", made >> 16, made & 0xffff)
    }

    fn conflict(result: Result<Job>) {
        result.unwrap_err().downcast::<DraftConflict>().expect("a draft conflict");
    }

    fn expired(result: Result<Job>) {
        result.unwrap_err().downcast::<DraftExpired>().expect("an expired draft key");
    }

    fn draft(schedule: &str) -> Draft {
        Draft { prompt: "Summarize the inbox".into(), schedule: schedule.into(), paused: true, ..Default::default() }
    }

    #[test]
    fn inbox_creation_replays_the_id_without_rescheduling_or_reviving_a_deleted_job() {
        let temp = tempfile::tempdir().unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let save = |prompt: &str, at| Store::open(temp.path()).unwrap().create_inbox_routine(
            KEY, "Daily".into(), prompt.into(), "in 5m".into(), at,
        );
        let id = save("Report", now).unwrap();
        let store = Store::open(temp.path()).unwrap();
        let later = now + Duration::minutes(1);
        assert_eq!(save("Report", later).unwrap(), id);
        let jobs = store.jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].enabled && jobs[0].delivers_to_inbox());
        assert_eq!(jobs[0].name, "Daily");
        assert_eq!(jobs[0].next_run_at.as_deref(), Some("2026-12-01T10:05:00Z"));
        assert!(save("Other", later).unwrap_err().is::<DraftConflict>());
        conflict(store.create_paused_draft(KEY, draft("in 5m"), later));
        store.pause(&id, later).unwrap();
        assert_eq!(save("Report", later).unwrap(), id);
        assert!(!store.jobs().unwrap()[0].enabled);
        store.remove(&id).unwrap();
        assert!(save("Report", later).unwrap_err().is::<DraftConflict>());
        assert!(store.jobs().unwrap().is_empty());
    }

    #[test]
    fn a_due_draft_saved_paused_waits_for_an_explicit_resume() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let saved = store.create_paused_draft(KEY, draft("2026-12-01T10:00:30Z"), now).unwrap();
        assert_eq!((saved.enabled, saved.state.as_str(), saved.next_run_at.as_deref()), (false, "paused", None));
        let due = now + Duration::minutes(1);
        assert!(store.claim_due(due).unwrap().is_empty(), "a paused draft never runs on its own");

        // It can be edited while it waits, and a repeat of the save still answers with it.
        let mut edited = saved.draft();
        edited.schedule = "2026-12-01T12:00:00Z".into();
        edited.paused = true;
        store.update(&saved.id, edited, due).unwrap();
        assert_eq!(store.create_paused_draft(KEY, draft("2026-12-01T10:00:30Z"), due).unwrap().id, saved.id);
        assert!(store.claim_due(due).unwrap().is_empty());

        store.resume(&saved.id, due).unwrap();
        let claims = store.claim_due(instant("2026-12-01T12:00:00Z").unwrap()).unwrap();
        assert_eq!(claims.iter().map(|claim| claim.job.id.as_str()).collect::<Vec<_>>(), [saved.id.as_str()]);
    }

    #[test]
    fn a_retried_save_returns_the_first_job_even_after_its_time_has_passed() {
        let temp = tempfile::tempdir().unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let first = Store::open(temp.path()).unwrap().create_paused_draft(KEY, draft("2026-12-01T10:05:00Z"), now).unwrap();

        // A new owner after a restart, well past the one-shot's time.
        let store = Store::open(temp.path()).unwrap();
        let later = now + Duration::hours(3);
        let again = store.create_paused_draft(KEY, draft("2026-12-01T10:05:00Z"), later).unwrap();
        assert_eq!(again.id, first.id);
        assert_eq!(store.jobs().unwrap().len(), 1);

        // The same draft under another key is another routine, and plain creation is unchanged.
        let second = store.create_paused_draft(OTHER, draft("every 1h"), later).unwrap();
        let plain = store.create(Draft { paused: false, ..draft("every 1h") }, later).unwrap();
        assert_ne!(second.id, first.id);
        assert!(plain.enabled && plain.next_run_at.is_some() && !plain.extra.contains_key(RECEIPT));
        assert_eq!(store.jobs().unwrap().len(), 3);
    }

    #[test]
    fn concurrent_saves_of_one_draft_create_one_job() {
        let temp = tempfile::tempdir().unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        Store::open(temp.path()).unwrap();
        let saves: Vec<_> = (0..8)
            .map(|_| {
                let root = temp.path().to_owned();
                std::thread::spawn(move || Store::open(&root).unwrap().create_paused_draft(KEY, draft("every 1h"), now).unwrap().id)
            })
            .collect();
        let ids: Vec<String> = saves.into_iter().map(|save| save.join().unwrap()).collect();
        assert!(ids.iter().all(|id| id == &ids[0]), "{ids:?}");
        assert_eq!(Store::open(temp.path()).unwrap().jobs().unwrap().len(), 1);
    }

    #[test]
    fn changed_content_a_resumed_job_and_a_deleted_job_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let saved = store.create_paused_draft(KEY, draft("every 1h"), now).unwrap();

        let mut changed = draft("every 1h");
        changed.prompt = "Summarize the calendar".into();
        conflict(store.create_paused_draft(KEY, changed, now));
        assert_eq!(store.jobs().unwrap().len(), 1, "a conflict creates nothing");
        assert_eq!(store.create_paused_draft(KEY, draft("every 1h"), now).unwrap().id, saved.id);

        store.resume(&saved.id, now).unwrap();
        conflict(store.create_paused_draft(KEY, draft("every 1h"), now));
        // Pausing it again does not make the old save repeatable: it has been live since.
        store.pause(&saved.id, now).unwrap();
        conflict(store.create_paused_draft(KEY, draft("every 1h"), now));
        // An edit that enables a draft counts as a resume too.
        let enabled = store.create_paused_draft(OTHER, draft("every 1h"), now).unwrap();
        store.update(&enabled.id, Draft { paused: false, ..draft("every 1h") }, now).unwrap();
        store.pause(&enabled.id, now).unwrap();
        conflict(store.create_paused_draft(OTHER, draft("every 1h"), now));
        store.remove(&enabled.id).unwrap();

        store.remove(&saved.id).unwrap();
        conflict(store.create_paused_draft(KEY, draft("every 1h"), now));
        assert!(store.jobs().unwrap().is_empty(), "a deleted routine is not recreated by a late retry");
        // The spent key outlives a restart, and is stored only as a hash.
        conflict(Store::open(temp.path()).unwrap().create_paused_draft(KEY, draft("every 1h"), now));
        let retired = store.read().unwrap().extra[RETIRED].clone();
        assert_eq!(retired.as_array().unwrap().len(), 2);
        assert!(!retired.to_string().contains(KEY));
    }

    #[test]
    fn a_key_lasts_exactly_its_lifetime_and_carries_the_uuid_variant() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        // The last millisecond of the lifetime still saves. One earlier does not.
        let edge = key(now - KEY_LIFETIME, 1);
        assert!(!draft_key_expired(&edge, now));
        store.create_paused_draft(&edge, draft("2026-12-01T10:05:00Z"), now).unwrap();
        let older = key(now - KEY_LIFETIME - Duration::milliseconds(1), 2);
        assert!(draft_key_expired(&older, now));
        expired(store.create_paused_draft(&older, draft("2026-12-01T10:05:00Z"), now));
        assert_eq!(store.jobs().unwrap().len(), 1);

        let with_variant = |variant: char| {
            let mut key = KEY.to_owned();
            key.replace_range(19..20, &variant.to_string());
            key
        };
        for variant in ['8', '9', 'a', 'b'] {
            assert!(is_draft_key(&with_variant(variant)), "{variant}");
        }
        for variant in ['0', '7', 'c', 'f'] {
            assert!(!is_draft_key(&with_variant(variant)), "{variant}");
        }

        // Each refusal tells the user what to do next.
        assert!(DraftConflict.to_string().contains("already saved"));
        assert!(DraftExpired.to_string().contains("waited too long"));
    }

    #[test]
    fn only_forgetting_an_expired_key_moves_the_saved_cutoff() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let made = |age: Duration| (now - age).timestamp_millis();
        let cutoff = made(KEY_LIFETIME);
        store.transaction(|document| {
            // One spent key that is still young: an ordinary admission remembers it and writes no cutoff.
            retired(document).push(serde_json::json!({"key": "young", "made": made(Duration::hours(1))}));
            assert_eq!(admit(document, made(Duration::zero()), now)?, 1);
            assert!(!document.extra.contains_key(EXPIRED_BEFORE));
            // Nor does it replace a cutoff that is already saved.
            document.extra.insert(EXPIRED_BEFORE.into(), 5.into());
            assert_eq!(admit(document, made(Duration::zero()), now)?, 1);
            assert_eq!(document.extra[EXPIRED_BEFORE], 5);

            // A spent key past its lifetime is forgotten, and the cutoff that refuses it is saved.
            retired(document).push(serde_json::json!({"key": "old", "made": cutoff - 1}));
            assert_eq!(admit(document, made(Duration::zero()), now)?, 1);
            assert_eq!(document.extra[EXPIRED_BEFORE], cutoff);
            assert_eq!(retired(document).iter().map(|entry| entry["key"].as_str().unwrap()).collect::<Vec<_>>(), ["young"]);
            Ok(())
        }).unwrap();
    }

    #[test]
    fn a_draft_key_is_a_uuid_and_each_profile_has_its_own() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let (first, second) = (Store::open(one.path()).unwrap(), Store::open(two.path()).unwrap());
        assert_eq!(key(now, 0x9c1d3f2a6b7c)[..14], KEY[..14], "the fixture keys are dated at the start");
        let random = "0b9f5c1e-7a52-4a0e-9c1d-3f2a6b7c8d9e";
        for key in ["", "draft", random, &KEY.to_uppercase(), &KEY.replace('-', ""), &format!("{KEY} ")] {
            assert!(first.create_paused_draft(key, draft("every 1h"), now).is_err(), "{key:?}");
            assert!(!is_draft_key(key) && draft_key_expired(key, now), "{key:?}");
        }
        // A key is good from the moment it is made until a day later, on this machine's clock.
        let ahead = key(now + Duration::minutes(6), 1);
        assert!(first.create_paused_draft(&ahead, draft("every 1h"), now).is_err(), "a key from the future");
        first.create_paused_draft(&key(now + Duration::minutes(4), 1), draft("every 1h"), now).unwrap();
        assert!(!draft_key_expired(KEY, now + Duration::hours(24)) && draft_key_expired(KEY, now + Duration::hours(25)));
        assert!(first.create_paused_draft(KEY, Draft { paused: false, ..draft("every 1h") }, now).is_err());
        let ours = first.create_paused_draft(KEY, draft("every 1h"), now).unwrap();
        first.remove(&ours.id).unwrap();
        let theirs = second.create_paused_draft(KEY, draft("every 1h"), now).unwrap();
        assert_eq!(second.jobs().unwrap().len(), 1, "a key spent in one profile is free in another");
        assert_ne!(theirs.id, ours.id);
        conflict(first.create_paused_draft(KEY, draft("every 1h"), now));
    }

    #[test]
    fn a_deleted_draft_is_never_recreated_however_many_keys_are_spent_after_it() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::open(one.path()).unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let removed = store.create_paused_draft(KEY, draft("every 1h"), now).unwrap();
        store.remove(&removed.id).unwrap();

        // Every other slot fills with a key spent the same day, and one more draft is deleted.
        store.transaction(|document| {
            let filler = (1..MAX_RETIRED as u64).map(|number| serde_json::json!({"key": spent(&key(now, number)), "made": now.timestamp_millis()}));
            retired(document).extend(filler);
            Ok(())
        }).unwrap();
        let waiting = store.create_paused_draft(OTHER, draft("every 2h"), now).unwrap_err();
        assert!(waiting.to_string().contains("Too many paused drafts"), "a full list refuses new drafts: {waiting:#}");
        store.transaction(|document| Ok(retired(document).truncate(MAX_RETIRED - 1))).unwrap();
        let last = store.create_paused_draft(OTHER, draft("every 2h"), now).unwrap();
        store.remove(&last.id).unwrap();
        assert_eq!(store.read().unwrap().extra[RETIRED].as_array().unwrap().len(), MAX_RETIRED);

        // Nothing was dropped to make room: after a restart the first key is still spent.
        let store = Store::open(one.path()).unwrap();
        conflict(store.create_paused_draft(KEY, draft("every 1h"), now));
        conflict(store.create_paused_draft(OTHER, draft("every 2h"), now + Duration::hours(23)));

        // A day on, the list empties as a new draft is saved, and the old keys are refused for
        // their age instead. Setting the clock back does not bring them back.
        let tomorrow = now + Duration::hours(25);
        expired(store.create_paused_draft(KEY, draft("every 1h"), tomorrow));
        store.create_paused_draft(&key(tomorrow, 1), draft("every 3h"), tomorrow).unwrap();
        assert!(store.read().unwrap().extra[RETIRED].as_array().unwrap().is_empty());
        let store = Store::open(one.path()).unwrap();
        for clock in [tomorrow, now, now - Duration::hours(1)] {
            expired(store.create_paused_draft(KEY, draft("every 1h"), clock));
            expired(store.create_paused_draft(OTHER, draft("every 2h"), clock));
        }
        assert_eq!(store.jobs().unwrap().len(), 1, "no retry of a deleted draft created a routine");

        // A job that still exists answers its own key at any age, and another profile's store
        // knows none of this.
        let kept = store.create_paused_draft(&key(tomorrow, 1), draft("every 3h"), tomorrow + Duration::days(30)).unwrap();
        assert_eq!(kept.id, store.jobs().unwrap()[0].id);
        Store::open(two.path()).unwrap().create_paused_draft(KEY, draft("every 1h"), now).unwrap();
    }
}
