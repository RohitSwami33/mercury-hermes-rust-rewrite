//! Routines (app/routines): the redesigned Scheduled jobs page. The curated
//! templates are based on the upstream routine catalog (stored in
//! assets/routine-templates.json); a template's blanks fill its cron schedule
//! and prompt. Jobs group "problems first": Needs attention, Running,
//! Scheduled, Paused, Finished.
use crate::i18n::tr;
use iced::{Color, Padding, widget::button};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::LazyLock};

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Slot { pub name: String, #[serde(rename = "type")] pub kind: String, pub label: String, pub default: String, pub options: Vec<String>, pub help: String }
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Template {
    #[cfg_attr(not(test), allow(dead_code))]
    pub key: String,
    pub title: String,
    pub description: String,
    pub category: String,
    pub schedule: String,
    pub prompt: String,
    pub slots: Vec<Slot>,
    pub skills: Vec<String>,
    #[serde(default)]
    pub required_skills: Vec<String>,
}

pub(super) static TEMPLATES: LazyLock<Vec<Template>> = LazyLock::new(|| {
    serde_json::from_slice(include_bytes!("../assets/routine-templates.json")).unwrap_or_default()
});

pub(super) fn check_setup(profile: Option<&std::path::Path>, required: &[String]) -> Result<(), String> {
    use mercury_engine::skill_catalog::{canonical_id, status};
    if required.is_empty() {
        return Ok(());
    }
    let root = profile.ok_or(tr("Select a profile to check required skills."))?;
    let skills = status(root).map_err(|_| tr("Could not check the skills in this profile."))?;
    for skill in required {
        let id = canonical_id(skill);
        if !skills.installed.contains(id) {
            return Err(crate::tr_format!("Install {id} in Skills before scheduling this routine.", "请先在技能中安装 {id}，再安排此例行任务。", "請先在技能中安裝 {id}，再排定此例行工作。"));
        }
        if skills.disabled.contains(id) {
            return Err(crate::tr_format!("{id} is disabled. Review and enable it in Skills before scheduling this routine.", "{id} 已停用。请先在技能中查看并启用它，再安排此例行任务。", "{id} 已停用。請先在技能中檢視並啟用它，再排定此例行工作。"));
        }
    }
    Ok(())
}

/// The catalog's own categories first, in this order; any other follows by name.
const CATEGORY_ORDER: [&str; 4] = ["daily", "weekly", "email", "general"];

/// A category's heading: the catalog's own by name, any other capitalised as it is named.
pub(super) fn category_label(category: &str) -> String {
    let mut chars = category.chars();
    let label: String = chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default();
    tr(&label).to_owned()
}

/// Template indexes by category (routine-templates.tsx templateGroups), each matching every word of
/// the search in its title, description or category.
pub(super) fn groups(templates: &[Template], query: &str) -> Vec<(String, Vec<usize>)> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, template) in templates.iter().enumerate() {
        let haystack = format!("{} {} {} {} {} {}", template.title, template.description, template.category,
            tr(&template.title), tr(&template.description), category_label(&template.category)).to_lowercase();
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

fn slot_default(slot: &Slot) -> &str {
    if slot.kind == "text" { tr(&slot.default) } else { &slot.default }
}

pub(super) fn defaults(t: &Template) -> BTreeMap<String, String> {
    t.slots.iter().map(|s| (s.name.clone(), slot_default(s).to_owned())).collect()
}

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
        let value = values.get(&slot.name).map(|v| v.trim()).filter(|v| !v.is_empty())
            .unwrap_or_else(|| slot_default(slot)).to_owned();
        match slot.kind.as_str() {
            "time" => {
                let (h, m) = value.split_once(':').ok_or(crate::tr_format!("{}: use HH:MM", "{}：请使用 HH:MM 格式", "{}：請使用 HH:MM 格式", tr(&slot.label)))?;
                let (h, m): (u32, u32) = (h.trim().parse().map_err(|_| crate::tr_format!("{}: use HH:MM", "{}：请使用 HH:MM 格式", "{}：請使用 HH:MM 格式", tr(&slot.label)))?, m.trim().parse().map_err(|_| crate::tr_format!("{}: use HH:MM", "{}：请使用 HH:MM 格式", "{}：請使用 HH:MM 格式", tr(&slot.label)))?);
                if h > 23 || m > 59 { return Err(crate::tr_format!("{}: use a 24-hour time", "{}：请使用 24 小时制", "{}：請使用 24 小時制", tr(&slot.label))); }
                schedule = schedule.replace("{hour}", &h.to_string()).replace("{minute}", &m.to_string());
            }
            "weekdays" => { let d = dow(&value).ok_or(crate::tr_format!("{}: pick days like weekdays or mon,wed", "{}：请选择日期，如 weekdays 或 mon,wed", "{}：請選擇日期，如 weekdays 或 mon,wed", tr(&slot.label)))?; schedule = schedule.replace("{dow}", &d); }
            _ => {
                if slot.name == "day" && let Some(d) = day_number(&value) { schedule = schedule.replace("{dow}", d); }
                if slot.kind == "enum" && schedule.contains(&format!("{{{}}}", slot.name)) && !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(crate::tr_format!("{}: choose a number", "{}：请选择数字", "{}：請選擇數字", tr(&slot.label)));
                }
                schedule = schedule.replace(&format!("{{{}}}", slot.name), &value);
            }
        }
        answers.push((format!("{{{}}}", slot.name), value));
    }
    // One pass over the template, so text a person typed is never read as another slot's blank.
    prompt = fill_blanks(&prompt, &answers);
    if schedule.contains('{') { return Err(tr("This template has a blank that isn't filled").into()); }
    if !t.skills.is_empty() { prompt.push_str(&format!("\n\nUse these skills if available: {}.", t.skills.join(", "))); }
    Ok((t.title.clone(), schedule, prompt))
}

/// The page's groups, problems first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Group { Attention, Running, Scheduled, Paused, Finished }
impl Group {
    pub fn label(self) -> &'static str { match self { Self::Attention => tr("NEEDS ATTENTION"), Self::Running => tr("RUNNING"), Self::Scheduled => tr("SCHEDULED"), Self::Paused => tr("PAUSED"), Self::Finished => tr("FINISHED") } }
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

/// The Inbox page's tab bar sits a fixed distance under its header.
pub(super) fn inbox_tabs_padding() -> Padding { Padding { bottom: 16.0, ..Padding::ZERO } }

/// The Inbox row that names `id` among the profile's results, if it is the open one.
pub(super) fn inbox_row_selected(selected: Option<&str>, id: &str) -> bool { selected == Some(id) }

/// An Inbox row's unread dot: unread items carry the online colour, read ones stay blank.
pub(super) fn inbox_dot(unread: bool, dark: bool) -> Color {
    use super::portal_shell::roles;
    if unread { roles::online(dark) } else { roles::sidebar(dark) }
}

/// The ink an Inbox row carries: the selected row is full-strength, the others dimmed.
pub(super) fn inbox_row_ink(selected: bool, dark: bool) -> Color {
    use super::portal_shell::roles;
    if selected { roles::ink(dark, 1.0) } else { roles::ink(dark, 0.78) }
}

/// The Load-older-results row: a plain text control with no button face.
pub(super) fn inbox_more_style(dark: bool) -> button::Style {
    use super::portal_shell::roles;
    button::Style { text_color: roles::ink(dark, 0.6), ..Default::default() }
}

/// An Inbox row's hover and selection tint, and its ink, as the routines list colours a row.
pub(super) fn inbox_row_style(dark: bool, status: button::Status, selected: bool) -> button::Style {
    use super::portal_shell::roles;
    let hovered = matches!(status, button::Status::Hovered);
    button::Style {
        background: (selected || hovered).then(|| roles::ink(dark, if selected { 0.05 } else { 0.03 }).into()),
        text_color: inbox_row_ink(selected, dark),
        border: iced::Border { radius: 3.0.into(), ..Default::default() },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn inbox_row_tone_distinguishes_unread_selected_and_read_rows() {
        use super::super::portal_shell::roles;
        use super::*;
        assert!(inbox_row_selected(Some("a"), "a"));
        assert!(!inbox_row_selected(Some("a"), "b"));
        assert!(!inbox_row_selected(None, "a"));
        assert_eq!(inbox_tabs_padding().bottom, 16.0);
        for dark in [false, true] {
            assert_eq!(inbox_dot(true, dark), roles::online(dark));
            assert_eq!(inbox_dot(false, dark), roles::sidebar(dark), "a read row has no dot");
            assert_eq!(inbox_row_ink(true, dark), roles::ink(dark, 1.0));
            assert_eq!(inbox_row_ink(false, dark), roles::ink(dark, 0.78));
            let rest = inbox_row_style(dark, button::Status::Active, false);
            assert!(rest.background.is_none());
            assert_eq!(rest.text_color, roles::ink(dark, 0.78));
            let hovered = inbox_row_style(dark, button::Status::Hovered, false);
            assert_eq!(hovered.background, Some(roles::ink(dark, 0.03).into()));
            let selected = inbox_row_style(dark, button::Status::Active, true);
            assert_eq!(selected.background, Some(roles::ink(dark, 0.05).into()));
            assert_eq!(selected.text_color, roles::ink(dark, 1.0));
            assert_eq!(selected.border.radius, 3.0.into());
            assert_eq!(inbox_row_style(dark, button::Status::Hovered, true).background, Some(roles::ink(dark, 0.05).into()), "selection outweighs hover");
            assert_eq!(inbox_more_style(dark).text_color, roles::ink(dark, 0.6), "the load-more control keeps readable ink in both modes");
        }
    }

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
    fn chinese_template_search_keeps_schedule_tokens_and_typed_text_intact() {
        use crate::i18n::{Language, activate};
        let template = TEMPLATES.iter().find(|t| t.key == "weekly-review").unwrap();
        let reminder = TEMPLATES.iter().find(|t| t.key == "custom-reminder").unwrap();
        for (language, query, text) in [
            (Language::Simplified, "早间简报", "休息一下，伸展身体"),
            (Language::Traditional, "早間簡報", "休息一下，伸展身體"),
        ] {
            activate(Some(language));
            assert_eq!(groups(&TEMPLATES, query), groups(&TEMPLATES, "morning briefing"));
            assert!(!groups(&TEMPLATES, query).is_empty());
            let brief = TEMPLATES.iter().find(|t| t.key == "morning-brief").unwrap();
            assert_ne!(tr(&brief.description), brief.description);
            assert!(tr(&brief.description).contains("Google Workspace"));
            assert_eq!(fill(template, &defaults(template)).unwrap().1, "0 18 * * 0");
            let mut values = defaults(reminder);
            assert_eq!(values["what"], text);
            assert_eq!(values["recurrence"], "everyday");
            assert!(fill(reminder, &values).unwrap().2.contains(text));
            values.insert("what".into(), "　".into());
            assert!(fill(reminder, &values).unwrap().2.contains(text));
            values.insert("what".into(), "Save {time} 週五见".into());
            assert!(fill(reminder, &values).unwrap().2.contains("Save {time} 週五见"));
        }
        activate(None);
    }

    #[test]
    fn localized_time_validation_accepts_the_last_minute_and_rejects_each_overflow() {
        use crate::i18n::{Language, activate};
        let template = TEMPLATES.iter().find(|t| t.key == "news-digest").unwrap();
        let mut values = defaults(template);
        values.insert("time".into(), "23:59".into());
        activate(Some(Language::Traditional));
        assert_eq!(fill(template, &values).unwrap().1, "59 23 * * 1-5");
        for time in ["24:00", "00:60"] {
            values.insert("time".into(), time.into());
            assert_eq!(fill(template, &values).unwrap_err(), "幾點？：請使用 24 小時制");
        }
        activate(None);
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
