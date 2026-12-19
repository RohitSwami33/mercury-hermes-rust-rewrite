//! Optional, read-only learning timeline. The host supplies bounded pages
//! from one private client. No profile path, editor or credentials enter here.
use serde::Deserialize;
use serde_json::{Value, json};
use std::cmp::Reverse;

#[derive(Deserialize)]
pub struct Notes {
    target: String,
    active: bool,
    revision: Option<String>,
    modified_ms: Option<i64>,
    entries: Vec<Note>,
    next_offset: Option<usize>,
}

#[derive(Deserialize)]
struct Note {
    id: String,
    text: String,
    editable: bool,
}

#[derive(Deserialize)]
pub struct Skills {
    skills: Vec<Skill>,
    next_offset: Option<usize>,
}

#[derive(Deserialize)]
struct Skill {
    source: String,
    id: String,
    name: String,
    revision: String,
    protected: Option<bool>,
    archived: Option<bool>,
    revisions: Vec<Revision>,
    usage: Vec<Usage>,
    next_history_offset: Option<usize>,
}

#[derive(Deserialize)]
struct Revision {
    revision: String,
    action: String,
    origin: String,
    changed_ms: Option<i64>,
}

#[derive(Deserialize)]
struct Usage {
    revision: String,
    read_count: u64,
    first_used_ms: i64,
    last_used_ms: i64,
}

fn note_frames(page: Notes, frames: &mut Vec<Value>) -> Value {
    if !page.active {
        return json!({"target":page.target,"active":false});
    }
    for note in page.entries {
        // Markdown has no creation time for each note. This timestamp
        // identifies the observed version of the store as a whole.
        frames.push(json!({
            "kind":"note_snapshot","source":page.target,"id":note.id,"revision":page.revision,
            "at_ms":page.modified_ms,"text":note.text,"editable":note.editable
        }));
    }
    json!({"target":page.target,"active":true,"next_offset":page.next_offset})
}

fn skill_frames(skill: Skill, frames: &mut Vec<Value>) {
    let start = frames.len();
    for change in skill.revisions {
        frames.push(json!({
            "kind":"skill_revision","source":skill.source,"id":skill.id,"name":skill.name,
            "revision":change.revision,"at_ms":change.changed_ms,
            "action":change.action,"origin":change.origin
        }));
    }
    for summary in skill.usage {
        frames.push(json!({
            "kind":"skill_usage","source":skill.source,"id":skill.id,"name":skill.name,
            "revision":summary.revision,"at_ms":summary.last_used_ms,
            "first_used_ms":summary.first_used_ms,"read_count":summary.read_count
        }));
    }
    if frames.len() == start {
        frames.push(json!({
            "kind":"skill_snapshot","source":skill.source,"id":skill.id,
            "name":skill.name,"revision":skill.revision,"at_ms":null
        }));
    }
    for frame in &mut frames[start..] {
        frame["current_revision"] = json!(skill.revision);
        frame["protected"] = json!(skill.protected);
        frame["archived"] = json!(skill.archived);
    }
}

/// Assemble one page. Preserve source order for ties and put undated
/// snapshots last. The next positions belong to each independent source.
pub fn timeline(skills: Skills, notes: [Notes; 2]) -> Value {
    let mut frames = Vec::new();
    let stores = notes.map(|page| note_frames(page, &mut frames));
    let mut history = Vec::new();
    for skill in skills.skills {
        if let Some(offset) = skill.next_history_offset {
            history.push(json!({"source":skill.source,"id":skill.id,"name":skill.name,"next_history_offset":offset}));
        }
        skill_frames(skill, &mut frames);
    }
    frames.sort_by_key(|frame| Reverse(frame["at_ms"].as_i64()));
    json!({"frames":frames,"note_stores":stores,"next_skill_offset":skills.next_offset,"history":history})
}

#[cfg(test)]
mod tests;
