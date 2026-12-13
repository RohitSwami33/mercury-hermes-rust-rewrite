//! Imported routines are inert drafts. An operator can retain local delivery
//! or explicitly bind one reviewed revision to a verified gateway route.
use super::*;

const REVIEW: &str = "import_review_pending";

impl Job {
    pub fn import_review_pending(&self) -> bool {
        self.extra.get(REVIEW).and_then(serde_json::Value::as_bool) == Some(true)
    }
}

impl Store {
    /// Never inherit an enabled schedule, script or channel from another installation.
    pub fn stage_import(&self, mut draft: Draft, now: DateTime<Utc>) -> Result<Job> {
        ensure!(
            !draft.no_agent && draft.script.is_empty() && draft.monitor.is_empty(),
            "Executable routines require manual setup"
        );
        draft.deliver = "local".into();
        draft.paused = true;
        let mut job = build(draft, now, None)?;
        job.extra.insert(REVIEW.into(), true.into());
        self.transaction(|document| {
            ensure!(document.jobs.len() < MAX_JOBS, "Too many scheduled jobs");
            document.jobs.push(job.clone());
            Ok(job)
        })
    }

    /// The owner verifies the provider catalog and authorizes the destination
    /// before calling this. Save both choices and the next slot atomically.
    pub fn activate_import(
        &self,
        id: &str,
        revision: u64,
        provider: &crate::Config,
        deliver: &str,
        now: DateTime<Utc>,
    ) -> Result<Job> {
        ensure!(
            self.gateway && self.owns_scheduler(),
            "Gateway scheduler does not own this profile"
        );
        provider.validate()?;
        let scope = crate::credentials::scope_for(&provider.base_url, provider.kind)?;
        self.activate_reviewed(
            id,
            revision,
            Some((provider.model.clone(), scope)),
            deliver,
            now,
        )
    }

    /// Explicit desktop review uses the profile's own model and local delivery.
    /// A normal resume, edit or manual run never acknowledges the import.
    pub fn activate_import_locally(
        &self,
        id: &str,
        revision: u64,
        now: DateTime<Utc>,
    ) -> Result<Job> {
        self.activate_reviewed(id, revision, None, "local", now)
    }

    fn activate_reviewed(
        &self,
        id: &str,
        revision: u64,
        route: Option<(String, String)>,
        deliver: &str,
        now: DateTime<Utc>,
    ) -> Result<Job> {
        self.transaction(|document| {
            let job = find(document, id)?;
            ensure!(
                job.definition_revision == revision
                    && job.import_review_pending()
                    && !job.enabled
                    && job.paused_at.is_some()
                    && !exhausted(job),
                "Review the current paused import before activating it"
            );
            let mut draft = job.draft();
            ensure!(
                !draft.no_agent && draft.script.is_empty() && draft.monitor.is_empty(),
                "Executable routines require manual setup"
            );
            (draft.model, draft.provider) = route.unzip();
            draft.deliver = deliver.to_owned();
            // Build paused for the usual validation and revision bump. Use the
            // original schedule for one-shots so an elapsed time is never moved.
            let mut reviewed = build(draft, now, Some(job))?;
            let next = first(&reviewed.schedule, now, reviewed.timezone())?
                .context("This routine has no future occurrence")?;
            ensure!(next > now, "This occurrence is already past");
            reviewed.enabled = true;
            reviewed.state = "scheduled".into();
            reviewed.paused_at = None;
            reviewed.next_run_at = Some(stamp(next));
            reviewed.extra.remove(REVIEW);
            *job = reviewed.clone();
            Ok(reviewed)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_requires_review_and_works_normally_after_activation() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let now = Utc::now();
        let job = store
            .stage_import(
                Draft {
                    prompt: "Summarize the report".into(),
                    schedule: "every 1h".into(),
                    ..Draft::default()
                },
                now,
            )
            .unwrap();
        let saved = || store.jobs().unwrap().pop().unwrap();
        assert!(saved().import_review_pending());
        assert!(store.resume(&job.id, now).is_err());
        assert!(store.claim_now(&job.id, now).is_err());
        let inert = saved();
        assert!(!inert.enabled);
        assert!(inert.next_run_at.is_none());
        assert!(
            store
                .activate_import_locally(&job.id, job.definition_revision + 1, now)
                .is_err()
        );
        assert!(saved().import_review_pending());
        store
            .activate_import_locally(&job.id, job.definition_revision, now)
            .unwrap();
        assert!(!saved().import_review_pending());
        store.pause(&job.id, now).unwrap();
        assert!(!saved().enabled);
        store.resume(&job.id, now).unwrap();
        let resumed = saved();
        assert!(resumed.enabled);
        assert!(resumed.next_run_at.is_some());
        assert!(resumed.paused_at.is_none());
    }
}
