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
            let id = source_id(job, index);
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
    let (draft, notes) = match routine_draft(job, true) {
        Ok(found) => found,
        Err(reason) => return pending(reason),
    };
    if let Some(existing) = store.jobs()?.into_iter().find(|existing| {
        let saved = existing.draft();
        // Mercury names an unnamed routine itself, so only a name the job carried must match.
        (draft.name.is_empty() || saved.name == draft.name)
            && saved.prompt == draft.prompt
            && saved.schedule == draft.schedule
            && saved.timezone == draft.timezone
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
    let reason = review_reason(&draft, &notes);
    match store.stage_import(draft, chrono::Utc::now()) {
        Ok(created) => Ok(Staged::Routine(
            PreviewItem {
                reason,
                ..(*item).clone()
            },
            created.id,
        )),
        Err(_) => {
            pending("Not imported. Check the prompt, schedule, folder and profile capacity".into())
        }
    }
}

pub(super) fn source_id(job: &Value, index: usize) -> String {
    job.get("id")
        .and_then(Value::as_str)
        .and_then(super::settings::route_label)
        .map_or_else(|| format!("#{index}"), str::to_owned)
}

pub(super) fn display_name(name: &str) -> bool {
    !name.contains("://")
        && !name.chars().any(char::is_control)
        && !["sk-", "bearer ", "token=", "api_key=", "ghp_"]
            .iter()
            .any(|key| name.to_ascii_lowercase().contains(key))
}

pub(super) fn preview_reason(job: &Value) -> std::result::Result<String, String> {
    let (draft, notes) = routine_draft(job, false)?;
    Ok(review_reason(&draft, &notes))
}

fn review_reason(draft: &Draft, notes: &[String]) -> String {
    let mut reason = format!(
        "Imported paused with local delivery. Review the schedule ({}, {}) and choose a signed-in model and destination before activation",
        draft.schedule, draft.timezone
    );
    for note in notes {
        reason.push_str(". ");
        reason.push_str(note);
    }
    reason
}

fn destination_note(target: &str) -> String {
    // Only show a known platform and numeric chat identifier. A raw binding
    // might contain a webhook, an access token or an entire account URL.
    if let Some((platform, id)) = target.split_once(':')
        && matches!(platform, "telegram" | "discord")
        && (1..=20).contains(&id.len())
        && id.parse::<i64>().is_ok()
    {
        return format!(
            "It delivered to {platform}:{id} upstream. Select an approved channel to reconnect it"
        );
    }
    "Its upstream destination is inactive. Select an approved channel to reconnect it".into()
}

/// The paused Mercury routine for one upstream job, and what changed on the way. A job Mercury
/// cannot hold as it is gives the reason instead.
fn routine_draft(job: &Value, applied: bool) -> std::result::Result<(Draft, Vec<String>), String> {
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
    let timezone = text("timezone").unwrap_or("UTC");
    mercury_engine::cron::Schedule::parse(&schedule, chrono::Utc::now(), timezone)
        .map_err(|_| "Check the schedule and timezone before importing".to_owned())?;
    if prompt.len() > 65_536 || text("name").is_some_and(|name| name.len() > 240) {
        return Err("Shorten the prompt or name before importing".into());
    }
    let mut notes = vec![];
    // Channel routes do not move, so every routine starts with the default local delivery.
    if let Some(target) = text("deliver").filter(|target| *target != "local") {
        notes.push(destination_note(target));
    }
    let workdir = text("workdir").map(PathBuf::from).filter(|folder| {
        let present = folder.is_dir();
        if !present {
            let path = folder.to_string_lossy();
            // Only the local report identifies the missing working folder.
            let shown = super::settings::route_label(&path)
                .filter(|_| applied)
                .map(|p| format!(" {p}"))
                .unwrap_or_default();
            notes.push(format!("Its working folder{shown} is not on this computer"));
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
            timezone: timezone.to_owned(),
            workdir,
            model: text("model")
                .and_then(super::settings::route_label)
                .map(str::to_owned),
            provider: text("provider")
                .and_then(super::settings::route_label)
                .map(str::to_owned),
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
