//! One-use scheduled slots shared by the native sweep and private scheduler adapters.
//! The permit stores the token digest and winning run ID, independent of run retention.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};

const KEY: &str = "external_occurrences_v1";
const INVALID: &str = "Invalid or expired routine occurrence";

#[derive(Serialize, Deserialize)]
pub struct ExternalFire {
    pub profile_id: String,
    pub job_id: String,
    pub fire_at: String,
    pub token: String,
}

#[derive(Serialize)]
pub struct ExternalTicket {
    #[serde(flatten)]
    pub fire: ExternalFire,
    pub expires_at: String,
}

#[derive(Serialize)]
pub struct ExternalReceipt {
    pub run_id: String,
    pub duplicate: bool,
}

#[derive(Serialize, Deserialize)]
struct Permit {
    profile_id: String,
    job_id: String,
    revision: u64,
    fire_at: String,
    expires_at_s: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
}

type Permits = BTreeMap<String, Permit>;

fn permits(document: &Document) -> Result<Permits> {
    match document.extra.get(KEY) {
        Some(value) => Ok(serde_json::from_value(value.clone())?),
        None => Ok(Permits::new()),
    }
}

pub(super) fn revoke(document: &mut Document, id: &str) -> Result<()> {
    if document.extra.contains_key(KEY) {
        let mut pending = permits(document)?;
        pending.retain(|_, permit| permit.job_id != id);
        document
            .extra
            .insert(KEY.into(), serde_json::to_value(pending)?);
    }
    Ok(())
}

// Both the timer and the external adapter pass through the same claim.
pub(super) fn record_winner(document: &mut Document, run: &Run) -> Result<()> {
    let Some(at) = run.scheduled_instant.as_deref() else {
        return Ok(());
    };
    let mut pending = permits(document)?;
    let slot = (run.job_id.as_str(), run.definition_revision, at);
    if let Some(permit) = pending
        .values_mut()
        .find(|p| (p.job_id.as_str(), p.revision, p.fire_at.as_str()) == slot)
    {
        permit.run_id = Some(run.id.clone());
        document
            .extra
            .insert(KEY.into(), serde_json::to_value(pending)?);
    }
    Ok(())
}

fn fingerprint(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, token.as_bytes()))
}

fn scheduled(job: &Job) -> bool {
    job.enabled && job.paused_at.is_none() && !exhausted(job)
}

impl Store {
    /// Issue a ticket for the stored next slot only. Re-arming replaces the
    /// ticket for this slot, leaving recent receipts for earlier slots valid.
    pub fn arm_external(
        &self,
        profile_id: &str,
        job_id: &str,
        now: DateTime<Utc>,
    ) -> Result<ExternalTicket> {
        ensure!(
            self.gateway && self.owns_scheduler(),
            "Gateway scheduler does not own this profile"
        );
        ensure!(
            !profile_id.is_empty() && profile_id.len() <= 256,
            "Invalid profile"
        );
        let mut bytes = [0; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("Could not issue routine ticket"))?;
        let token = URL_SAFE_NO_PAD.encode(bytes);
        self.transaction(|document| {
            let job = document
                .jobs
                .iter()
                .find(|job| job.id == job_id)
                .context("Scheduled job not found")?;
            ensure!(scheduled(job), "Routine is not active");
            let fire_at = job.next_run_at.clone().context("No scheduled occurrence")?;
            let at = instant(&fire_at)?;
            // Even a catch-up routine never accepts a late external wakeup
            // indefinitely. The native scheduler still owns missed slots.
            let grace = occurrence_grace(job, at)?.min(300);
            let expires_at = at
                .checked_add_signed(Duration::seconds(grace))
                .context(INVALID)?;
            ensure!(now < expires_at, "{INVALID}");
            let mut pending = permits(document)?;
            pending.retain(|_, permit| {
                permit.expires_at_s > now.timestamp()
                    && (permit.job_id != job_id || permit.fire_at != fire_at)
            });
            ensure!(
                pending.len() < MAX_JOBS + MAX_RUNS,
                "Too many pending routine tickets"
            );
            pending.insert(
                fingerprint(&token),
                Permit {
                    profile_id: profile_id.to_owned(),
                    job_id: job_id.to_owned(),
                    revision: job.definition_revision,
                    fire_at: fire_at.clone(),
                    expires_at_s: expires_at.timestamp(),
                    run_id: None,
                },
            );
            document
                .extra
                .insert(KEY.into(), serde_json::to_value(pending)?);
            Ok(ExternalTicket {
                fire: ExternalFire {
                    profile_id: profile_id.to_owned(),
                    job_id: job_id.to_owned(),
                    fire_at,
                    token,
                },
                expires_at: stamp(expires_at),
            })
        })
    }

    /// Check the authority and claim under the same transaction as a local
    /// sweep. Never translate a late retry into a request for the next slot.
    pub fn fire_external(
        &self,
        fire: &ExternalFire,
        now: DateTime<Utc>,
        model_ready: bool,
    ) -> Result<ExternalReceipt> {
        ensure!(
            self.gateway && self.owns_scheduler(),
            "Gateway scheduler does not own this profile"
        );
        ensure!(fire.token.len() == 43, "{INVALID}");
        self.transaction(|document| {
            let permit = permits(document)?
                .remove(&fingerprint(&fire.token))
                .context(INVALID)?;
            ensure!(
                permit.profile_id == fire.profile_id
                    && permit.job_id == fire.job_id
                    && permit.fire_at == fire.fire_at
                    && instant(&permit.fire_at)? <= now
                    && now.timestamp() < permit.expires_at_s,
                "{INVALID}"
            );
            let index = document
                .jobs
                .iter()
                .position(|job| job.id == fire.job_id)
                .context(INVALID)?;
            let job = &document.jobs[index];
            ensure!(permit.revision == job.definition_revision, "{INVALID}");
            if let Some(run_id) = permit.run_id {
                return Ok(ExternalReceipt {
                    run_id,
                    duplicate: true,
                });
            }
            // Before receipts were stored on permits, only the run identified the winner.
            if let Some(run) = document.runs.iter().find(|run| {
                run.job_id == job.id
                    && run.definition_revision == permit.revision
                    && !run.manual
                    && run.scheduled_instant.as_deref() == Some(&permit.fire_at)
            }) {
                return Ok(ExternalReceipt {
                    run_id: run.id.clone(),
                    duplicate: true,
                });
            }
            ensure!(
                scheduled(job) && job.next_run_at.as_ref() == Some(&permit.fire_at),
                "{INVALID}"
            );
            ensure!(
                model_ready || job.no_agent(),
                "Routine needs a configured model"
            );
            let active = document
                .runs
                .iter()
                .filter(|run| run.status.live() || run.has_pending_delivery());
            ensure!(
                !active.clone().any(|run| run.job_id == job.id) && active.take(2).count() < 2,
                "Scheduler busy, retry this occurrence"
            );
            let claim = claim(
                document,
                index,
                false,
                now,
                &self.owner.id,
                &self.root,
                true,
                None,
            )?;
            prune(document);
            Ok(ExternalReceipt {
                run_id: claim.run.id,
                duplicate: false,
            })
        })
    }
}

#[cfg(test)]
mod tests;
