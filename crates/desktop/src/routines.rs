//! Routines (app/routines): the redesigned Scheduled jobs page. The curated
//! templates are cron/blueprint_catalog.py's CATALOG (exported verbatim to
//! assets/routine-templates.json); a template's blanks fill its cron schedule
//! and prompt. Jobs group "problems first": Needs attention, Running,
//! Scheduled, Paused, Finished.
use serde::Deserialize;
use std::{collections::BTreeMap, sync::LazyLock};

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Slot { pub name: String, #[serde(rename = "type")] pub kind: String, pub label: String, pub default: String, pub options: Vec<String>, pub help: String }
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Template { #[cfg_attr(not(test), allow(dead_code))] pub key: String, pub title: String, pub description: String, pub category: String, pub schedule: String, pub prompt: String, pub slots: Vec<Slot>, pub skills: Vec<String> }

pub(super) static TEMPLATES: LazyLock<Vec<Template>> = LazyLock::new(|| {
    let mut templates: Vec<Template> = serde_json::from_slice(include_bytes!("../assets/routine-templates.json")).unwrap_or_default();
    // Keep the pinned schedule and slots. A catalog install provides a reviewed
    // document, so the prompt must not depend on a missing reference file.
    if let Some(brief) = templates.iter_mut().find(|t| t.key == "morning-brief") {
        brief.description = "A daily summary of your calendar, weather and urgent items. Requires the optional Google Workspace skill.".into();
        brief.prompt = format!(
            "Prepare a short morning briefing using catalog:{} and only the data sources already connected for this user. Check today's calendar in local time, flag conflicts and meeting preparation, and link relevant mail. Include local weather if available. If a source is unavailable, say which information is missing. Do not change mail or calendar entries.",
            mercury_engine::skill_catalog::WORKSPACE_ID
        );
        brief.skills.retain(|skill| skill != "google-workspace");
    }
    templates
});

pub(super) fn needs_workspace(prompt: &str) -> bool {
    mercury_engine::skill_catalog::workspace_ids()
        .iter()
        .any(|id| prompt.contains(&format!("catalog:{id}")))
        || prompt.contains("google-workspace skill's references/daily-brief.md")
}

pub(super) fn check_setup(profile: Option<&std::path::Path>, prompt: &str) -> Result<(), String> {
    use mercury_engine::skill_catalog::{WORKSPACE_ID, status};
    if !needs_workspace(prompt) {
        return Ok(());
    }
    let root = profile.ok_or("Select a profile to check Google Workspace.")?;
    let skills = status(root).map_err(|_| "Could not check the Google Workspace skill in this profile.")?;
    if !skills.installed.contains(WORKSPACE_ID) {
        return Err("Install Google Workspace in Skills before scheduling this briefing, or remove its dependency from the prompt.".into());
    }
    if skills.disabled.contains(WORKSPACE_ID) {
        return Err("Google Workspace is disabled. Review and enable it in Skills before scheduling this briefing.".into());
    }
    Ok(())
}

/// The values a template starts with.
/// The catalog's own categories first, in this order; any other follows by name.
const CATEGORY_ORDER: [&str; 4] = ["daily", "weekly", "email", "general"];

/// A category's heading: the catalog's own by name, any other capitalised as it is named.
pub(super) fn category_label(category: &str) -> String {
    let mut chars = category.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// Template indexes by category (routine-templates.tsx templateGroups), each matching every word of
/// the search in its title, description or category.
pub(super) fn groups(templates: &[Template], query: &str) -> Vec<(String, Vec<usize>)> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, template) in templates.iter().enumerate() {
        let haystack = format!("{} {} {}", template.title, template.description, template.category).to_lowercase();
        if !words.iter().all(|word| haystack.contains(word.as_str())) { continue; }
        match groups.iter_mut().find(|(category, _)| *category == template.category) {
            Some((_, items)) => items.push(index),
            None => groups.push((template.category.clone(), vec![index])),
        }
    }
    let rank = |category: &str| CATEGORY_ORDER.iter().position(|known| *known == category).unwrap_or(CATEGORY_ORDER.len());
    groups.sort_by(|(a, _), (b, _)| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    groups
}

pub(super) fn defaults(t: &Template) -> BTreeMap<String, String> { t.slots.iter().map(|s| (s.name.clone(), s.default.clone())).collect() }

fn day_number(day: &str) -> Option<&'static str> {
    Some(match day.trim().to_lowercase().get(..3)? { "sun" => "0", "mon" => "1", "tue" => "2", "wed" => "3", "thu" => "4", "fri" => "5", "sat" => "6", _ => return None })
}
fn dow(value: &str) -> Option<String> {
    match value.trim().to_lowercase().as_str() {
        "everyday" | "every day" | "daily" => Some("*".into()),
        "weekdays" => Some("1-5".into()),
        "weekends" => Some("0,6".into()),
        other => other.split([',', ' ']).filter(|d| !d.is_empty()).map(day_number).collect::<Option<Vec<_>>>().map(|d| d.join(",")).filter(|d| !d.is_empty()),
    }
}

fn fill_blanks(template: &str, answers: &[(String, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while !rest.is_empty() {
        match answers.iter().find(|(blank, _)| rest.starts_with(blank.as_str())) {
            Some((blank, value)) => { out.push_str(value); rest = &rest[blank.len()..]; }
            None => { let next = rest.chars().next().map_or(1, char::len_utf8); out.push_str(&rest[..next]); rest = &rest[next..]; }
        }
    }
    out
}

/// (name, cron schedule, prompt) for `t` filled with `values`, or why it can't be.
pub(super) fn fill(t: &Template, values: &BTreeMap<String, String>) -> Result<(String, String, String), String> {
    let mut schedule = t.schedule.clone();
    let mut prompt = t.prompt.clone();
    let mut answers = Vec::new();
    for slot in &t.slots {
        let value = values.get(&slot.name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()).unwrap_or_else(|| slot.default.clone());
        match slot.kind.as_str() {
            "time" => {
                let (h, m) = value.split_once(':').ok_or(format!("{}: use HH:MM", slot.label))?;
                let (h, m): (u32, u32) = (h.trim().parse().map_err(|_| format!("{}: use HH:MM", slot.label))?, m.trim().parse().map_err(|_| format!("{}: use HH:MM", slot.label))?);
                if h > 23 || m > 59 { return Err(format!("{}: use a 24-hour time", slot.label)); }
                schedule = schedule.replace("{hour}", &h.to_string()).replace("{minute}", &m.to_string());
            }
            "weekdays" => { let d = dow(&value).ok_or(format!("{}: pick days like weekdays or mon,wed", slot.label))?; schedule = schedule.replace("{dow}", &d); }
            _ => {
                if slot.name == "day" && let Some(d) = day_number(&value) { schedule = schedule.replace("{dow}", d); }
                if slot.kind == "enum" && schedule.contains(&format!("{{{}}}", slot.name)) && !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!("{}: choose a number", slot.label));
                }
                schedule = schedule.replace(&format!("{{{}}}", slot.name), &value);
            }
        }
        answers.push((format!("{{{}}}", slot.name), value));
    }
    // One pass over the template, so text a person typed is never read as another slot's blank.
    prompt = fill_blanks(&prompt, &answers);
    if schedule.contains('{') { return Err("This template has a blank that isn't filled".into()); }
    if !t.skills.is_empty() { prompt.push_str(&format!("\n\nUse these skills if available: {}.", t.skills.join(", "))); }
    Ok((t.title.clone(), schedule, prompt))
}

/// The page's groups, problems first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Group { Attention, Running, Scheduled, Paused, Finished }
impl Group {
    pub fn label(self) -> &'static str { match self { Self::Attention => "NEEDS ATTENTION", Self::Running => "RUNNING", Self::Scheduled => "SCHEDULED", Self::Paused => "PAUSED", Self::Finished => "FINISHED" } }
}
/// (group, status chip) for a job.
pub(super) fn classify(job: &mercury_engine::cron::Job, running: bool, now: chrono::DateTime<chrono::Utc>) -> (Group, &'static str) {
    if running { return (Group::Running, "Running"); }
    let failed = job.last_status.as_deref().is_some_and(|s| matches!(s, "error" | "failed")) || job.state == "error";
    if failed { return (Group::Attention, "Failed"); }
    if job.state == "completed" { return (Group::Finished, "Finished"); }
    if job.state == "paused" || !job.enabled { return (Group::Paused, "Paused"); }
    let overdue = job.next_run_at.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| now.signed_duration_since(t) > chrono::Duration::minutes(job.grace_minutes.unwrap_or(10) as i64));
    if overdue { return (Group::Attention, "Overdue"); }
    (Group::Scheduled, "On")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_typed_value_is_never_read_as_another_slot() {
        assert_eq!(super::fill_blanks("Track {topic} at {time}", &[("{topic}".into(), "rates {time}".into()), ("{time}".into(), "08:00".into())]),
            "Track rates {time} at 08:00");
    }

    use super::*;
    #[test]
    fn templates_group_in_catalog_order_and_a_search_must_match_every_word() {
        let order: Vec<String> = groups(&TEMPLATES, "").into_iter().map(|(category, _)| category).collect();
        assert_eq!(order, ["daily", "weekly", "email", "general"]);
        let brief = groups(&TEMPLATES, "  MORNING brief ");
        assert_eq!(brief.len(), 1);
        assert!(brief[0].1.iter().all(|i| TEMPLATES[*i].title.to_lowercase().contains("brief") || TEMPLATES[*i].description.to_lowercase().contains("brief")));
        assert!(groups(&TEMPLATES, "weekly").iter().any(|(category, _)| category == "weekly"));
        assert!(groups(&TEMPLATES, "zzzz nothing").is_empty());
        assert_eq!(category_label("general"), "General");
    }

    #[test]
    fn morning_brief_requests_workspace_only_through_the_catalog() {
        let brief = TEMPLATES.iter().find(|t| t.key == "morning-brief").unwrap();
        let (_, _, prompt) = fill(brief, &defaults(brief)).unwrap();
        let reference = format!("catalog:{}", mercury_engine::skill_catalog::WORKSPACE_ID);
        assert!(prompt.contains(&reference));
        assert_eq!(prompt.matches("google-workspace").count(), 1);
        assert!(!brief.skills.iter().any(|skill| skill == "google-workspace"));
    }

    #[test]
    fn every_template_fills_with_its_defaults_into_a_valid_schedule() {
        assert_eq!(TEMPLATES.len(), 16);
        for t in TEMPLATES.iter() {
            let (_, schedule, prompt) = fill(t, &defaults(t)).unwrap_or_else(|e| panic!("{}: {e}", t.key));
            assert!(mercury_engine::cron::Schedule::parse(&schedule, chrono::Utc::now(), "UTC").is_ok(), "{}: {schedule}", t.key);
            assert!(!prompt.contains('{'), "{}", t.key);
        }
        let brief = TEMPLATES.iter().find(|t| t.key == "morning-brief").unwrap();
        let mut v = defaults(brief); v.insert("time".into(), "07:15".into());
        assert_eq!(fill(brief, &v).unwrap().1, "15 7 * * *");
        let review = TEMPLATES.iter().find(|t| t.key == "weekly-review").unwrap();
        assert_eq!(fill(review, &defaults(review)).unwrap().1, "0 18 * * 0");
        let news = TEMPLATES.iter().find(|t| t.key == "news-digest").unwrap();
        let mut v = defaults(news); v.insert("recurrence".into(), "mon,thu".into());
        assert_eq!(fill(news, &v).unwrap().1, "0 18 * * 1,4");
        v.insert("time".into(), "25:00".into());
        assert!(fill(news, &v).is_err());
    }
}
