//! Brings a reviewed profile's routines into Mercury, paused. Nothing imported runs until the
//! operator checks where it delivers and resumes it, so a moved profile never runs the same job on
//! two installations.
use super::stage::Staged;
use super::*;
use mercury_engine::cron::{Draft, Store};

impl Library {
    pub(super) fn stage_routines(
        &self,
        root: &Path,
        preview: &ImportPreview,
    ) -> Result<Vec<Staged>> {
        let wanted: HashMap<&str, &PreviewItem> = preview
            .items
            .iter()
            .filter(|item| item.kind == PreviewKind::Routine)
            .map(|item| (item.origin.as_str(), item))
            .collect();
        if wanted.is_empty() {
            return Ok(vec![]);
        }
        let document: Value = serde_json::from_slice(&fs::read(root.join("cron/jobs.json"))?)
            .context("cron/jobs.json is not valid JSON; fix or remove it and retry")?;
        let jobs = document
            .get("jobs")
            .unwrap_or(&document)
            .as_array()
            .context("cron/jobs.json does not hold a list of jobs")?;
        let store = Store::open_view(self.root())?;
        let mut staged = vec![];
        for (index, job) in jobs.iter().enumerate() {
            let id = job
                .get("id")
                .and_then(Value::as_str)
                .map_or_else(|| format!("#{index}"), str::to_owned);
            let Some(item) = wanted.get(format!("upstream:routine:{id}").as_str()) else {
                continue;
            };
            staged.push(stage_routine(&store, item, job)?);
        }
        Ok(staged)
    }
}

fn stage_routine(store: &Store, item: &PreviewItem, job: &Value) -> Result<Staged> {
    let pending = |reason: String| {
        Ok(Staged::Pending(PreviewItem {
            reason,
            ..(*item).clone()
        }))
    };
    let (draft, notes) = match routine_draft(job) {
        Ok(found) => found,
        Err(reason) => return pending(reason),
    };
    if let Some(existing) = store.jobs()?.into_iter().find(|existing| {
        let saved = existing.draft();
        // Mercury names an unnamed routine itself, so only a name the job carried must match.
        (draft.name.is_empty() || saved.name == draft.name)
            && saved.prompt == draft.prompt
            && saved.schedule == draft.schedule
    }) {
        let reason = "Already imported; it keeps the state you gave it in Mercury".to_owned();
        return Ok(Staged::Routine(
            PreviewItem {
                reason,
                ..(*item).clone()
            },
            existing.id,
        ));
    }
    match store.create(draft, chrono::Utc::now()) {
        Ok(created) => {
            let mut reason = "Imported paused so it cannot run twice; resume it after checking where it delivers".to_owned();
            for note in notes {
                reason.push_str(". ");
                reason.push_str(&note);
            }
            Ok(Staged::Routine(
                PreviewItem {
                    reason,
                    ..(*item).clone()
                },
                created.id,
            ))
        }
        Err(error) => pending(format!("Not imported: {error:#}")),
    }
}

/// The paused Mercury routine for one upstream job, and what changed on the way. A job Mercury
/// cannot hold as it is gives the reason instead.
fn routine_draft(job: &Value) -> std::result::Result<(Draft, Vec<String>), String> {
    let text = |key: &str| {
        job.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let runs_script = ["script", "monitor_script", "monitor_url"]
        .iter()
        .any(|key| text(key).is_some())
        || job.get("no_agent").and_then(Value::as_bool) == Some(true);
    if runs_script {
        return Err("It runs a script or watches for changes; review that and recreate it in Mercury by hand".into());
    }
    let prompt = text("prompt").ok_or("It has no prompt")?;
    let schedule = match job.get("schedule") {
        Some(Value::String(schedule)) => schedule.clone(),
        Some(schedule) => {
            let field = |key: &str| schedule.get(key).and_then(Value::as_str).map(str::to_owned);
            field("expr")
                .or_else(|| field("run_at"))
                .or_else(|| {
                    schedule
                        .get("minutes")
                        .and_then(Value::as_u64)
                        .map(|minutes| format!("every {minutes}m"))
                })
                .ok_or("Its schedule is not one Mercury reads")?
        }
        None => return Err("It has no schedule".into()),
    };
    let mut notes = vec![];
    // Channel routes do not move, so every routine starts with the default local delivery.
    if let Some(target) = text("deliver").filter(|target| *target != "local") {
        notes.push(format!(
            "It delivered to {target} in upstream and delivers locally until you choose a channel"
        ));
    }
    let workdir = text("workdir").map(PathBuf::from).filter(|folder| {
        let present = folder.is_dir();
        if !present {
            notes.push(format!(
                "Its working folder {} is not on this computer",
                folder.display()
            ));
        }
        present
    });
    let number = |key: &str| {
        job.get(key)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
    };
    Ok((
        Draft {
            name: text("name").unwrap_or_default().to_owned(),
            prompt: prompt.to_owned(),
            schedule,
            timezone: text("timezone").unwrap_or("UTC").to_owned(),
            workdir,
            model: text("model").map(str::to_owned),
            provider: text("provider").map(str::to_owned),
            repeat: job
                .get("repeat")
                .and_then(|repeat| repeat.get("times"))
                .and_then(Value::as_u64)
                .and_then(|times| u32::try_from(times).ok()),
            catch_up: job.get("catch_up").and_then(Value::as_bool),
            grace_minutes: number("grace_minutes"),
            paused: true,
            ..Draft::default()
        },
        notes,
    ))
}

#[cfg(test)]
mod tests;
