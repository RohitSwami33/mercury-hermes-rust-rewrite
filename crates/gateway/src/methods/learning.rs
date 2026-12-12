//! Learning-node verbs over the profile-local substrate: a node is a
//! managed or installed skill (by name) or one memory entry
//! (`memory:<source>:<index>[:<digest>]`, source `memory` or `profile`
//! for the two memory files). The handler only ever opens this profile's
//! own roots, so an id can never name another profile's record.
//! Memory entries are rewritten through the engine memory store's
//! prepare/apply path (same scan, limits, lock, and drift refusal as a
//! memory-tool write); skill edits and archives go through the managed
//! library's proposal flow and are settled immediately as operator acts.
use super::*;
use mercury_engine::{
    managed_skills::{FileEdit, Operation, SkillAction, Store},
    memory::{MemoryStore, error_result},
    skill_catalog,
};
use std::path::Path;

const MEMORY_SOURCES: [(&str, &str, &str); 2] = [
    ("memory", "memory", "MEMORY.md"),
    ("profile", "user", "USER.md"),
];

impl Shared {
    pub(super) async fn learning(&self, method: &str, params: &Value) -> RpcResult {
        let root = self.library.root().to_owned();
        let method = method.to_owned();
        let params = params.clone();
        tokio::task::spawn_blocking(move || learning_inner(&root, &method, &params))
            .await
            .map_err(|error| RpcError::internal(error.to_string()))?
    }
}

fn learning_inner(root: &Path, method: &str, params: &Value) -> RpcResult {
    match method {
        "learning.detail" => learning_detail(root, params),
        "learning.delete" => learning_delete(root, params),
        "learning.edit" => learning_edit(root, params),
        "learning.frames" => learning_frames(root, params),
        _ => Err(RpcError::new(
            -32601,
            "method_not_found",
            "Unknown learning method",
        )),
    }
}

fn check_keys(params: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    for key in object.keys() {
        if !allowed.contains(&key.as_str())
            && !matches!(key.as_str(), "profile" | "profile_id" | "ref")
        {
            return Err(RpcError::invalid(format!("Unknown parameter {key}")));
        }
    }
    Ok(())
}

fn node_id(params: &Value) -> Result<String, RpcError> {
    let id = required_string(params, "id")?.trim();
    if id.is_empty() {
        return Err(RpcError::invalid("id is required"));
    }
    Ok(id.to_owned())
}

/// Stable short digest of an entry's text, carried in fingerprinted ids so
/// the clicked entry still resolves after earlier entries are removed.
fn fingerprint(entry: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in entry.trim().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    format!("{hash:016x}")[..12].to_owned()
}

fn open_memory(root: &Path) -> Result<MemoryStore, RpcError> {
    MemoryStore::open(&root.join("memories"))
        .map_err(|error| RpcError::invalid(format!("{error:#}")))
}

fn memory_entries(store: &MemoryStore, target: &str) -> Result<Vec<String>, RpcError> {
    store
        .entries(target)
        .map_err(|error| RpcError::invalid(error_result(&error)["error"].as_str().unwrap_or("Could not read memory entries").to_owned()))
}

struct MemoryNode {
    target: &'static str,
    file: &'static str,
    entry: String,
}

fn parse_memory_id(
    id: &str,
) -> Result<(&'static str, &'static str, &'static str, usize, Option<String>), RpcError> {
    let bad = || RpcError::invalid(format!("Bad memory node id: {id}"));
    let parts: Vec<&str> = id.split(':').collect();
    if !(3..=4).contains(&parts.len()) || parts[0] != "memory" {
        return Err(bad());
    }
    let (source, target, file) = MEMORY_SOURCES
        .iter()
        .find(|(name, _, _)| *name == parts[1])
        .ok_or_else(bad)?;
    let index: usize = parts[2].parse().map_err(|_| bad())?;
    let digest = match parts.get(3) {
        Some(value) if !value.is_empty() && value.len() <= 32 => Some((*value).to_owned()),
        Some(_) => return Err(bad()),
        None => None,
    };
    Ok((source, target, file, index, digest))
}

fn resolve_memory(root: &Path, id: &str) -> Result<MemoryNode, RpcError> {
    let (source, target, file, index, digest) = parse_memory_id(id)?;
    let store = open_memory(root)?;
    let stale = || {
        RpcError::new(
            4004,
            "not_found",
            "Memory node id is stale; refresh the graph",
        )
    };
    if let Some(digest) = digest {
        let entries = memory_entries(&store, target)?;
        return match entries
            .iter()
            .find(|entry| fingerprint(entry) == digest)
        {
            Some(entry) => Ok(MemoryNode {
                target,
                file,
                entry: entry.clone(),
            }),
            None => Err(stale()),
        };
    }
    // Legacy position-only ids: the index spans both files, memory first.
    let by_source: Vec<Vec<String>> = MEMORY_SOURCES
        .iter()
        .map(|(_, target, _)| memory_entries(&store, target))
        .collect::<Result<_, _>>()?;
    let memory_count = by_source[0].len();
    let (local, expected) = if source == "memory" {
        (index, "memory")
    } else {
        (index.checked_sub(memory_count).ok_or_else(stale)?, "profile")
    };
    let slot = usize::from(expected == "profile");
    if index >= by_source.iter().map(Vec::len).sum::<usize>() {
        return Err(RpcError::new(
            4004,
            "not_found",
            format!("Memory index {index} out of range"),
        ));
    }
    let (_, expected_target, expected_file) = MEMORY_SOURCES[slot];
    if expected_target != target {
        return Err(stale());
    }
    by_source[slot]
        .get(local)
        .map(|entry| MemoryNode {
            target,
            file: expected_file,
            entry: entry.clone(),
        })
        .ok_or_else(stale)
}

fn memory_mutate(
    root: &Path,
    node: &MemoryNode,
    replacement: Option<&str>,
) -> Result<String, RpcError> {
    let mut store = open_memory(root)?;
    let args = match replacement {
        Some(content) => json!({
            "target": node.target, "action": "patch",
            "old_text": node.entry, "content": content,
        }),
        None => json!({
            "target": node.target, "action": "remove", "old_text": node.entry,
        }),
    };
    let prepared = store
        .prepare(&args)
        .map_err(|error| RpcError::invalid(error_text(&error)))?;
    let result = store
        .apply_approved(prepared)
        .map_err(|error| RpcError::invalid(error_text(&error)))?;
    if result["success"] != true {
        return Err(RpcError::invalid(
            result["error"]
                .as_str()
                .unwrap_or("Memory write was refused")
                .to_owned(),
        ));
    }
    Ok(match replacement {
        Some(_) => format!("updated memory in {}", node.file),
        None => format!("deleted memory from {}", node.file),
    })
}

fn error_text(error: &anyhow::Error) -> String {
    error_result(error)["error"]
        .as_str()
        .unwrap_or("Memory write was refused")
        .to_owned()
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_owned()
}

fn skill_not_found(name: &str) -> RpcError {
    RpcError::new(4004, "not_found", format!("Skill '{name}' not found"))
}

fn installed_skill(root: &Path, name: &str) -> Option<String> {
    let uses = skill_catalog::installed_skills(root).ok()?;
    let used = uses.iter().find(|used| used.id == name || used.name == name)?;
    skill_catalog::document(root, &used.id).ok().flatten()
}

fn managed_skill(
    root: &Path,
    name: &str,
) -> Result<mercury_engine::managed_skills::SkillFile, RpcError> {
    let store = Store::new(root);
    match store.read(name, Some("SKILL.md"), false) {
        Ok(file) => Ok(file),
        Err(_) if installed_skill(root, name).is_some() => Err(RpcError::unsupported(
            "Only managed skills can be changed here",
        )),
        Err(_) => Err(skill_not_found(name)),
    }
}

fn settle_skill(
    root: &Path,
    name: &str,
    revision: u64,
    action: SkillAction,
    files: Vec<FileEdit>,
) -> Result<(), RpcError> {
    let store = Store::new(root);
    let proposal = store
        .propose(vec![Operation {
            name: name.to_owned(),
            action,
            expected_revision: Some(revision),
            files,
        }])
        .map_err(crate::skill_reviews::review_error)?;
    store
        .resolve(&proposal.id, &proposal.revision, true)
        .map_err(crate::skill_reviews::review_error)?;
    Ok(())
}

fn learning_detail(root: &Path, params: &Value) -> RpcResult {
    check_keys(params, &["id"])?;
    let id = node_id(params)?;
    if id.starts_with("memory:") {
        let node = resolve_memory(root, &id)?;
        let body = node.entry.trim().to_owned();
        let label: String = first_line(&body).chars().take(80).collect();
        return Ok(json!({
            "ok": true, "kind": "memory", "id": id,
            "label": label, "content": body,
        }));
    }
    let store = Store::new(root);
    if let Ok(file) = store.read(&id, Some("SKILL.md"), false) {
        return Ok(json!({
            "ok": true, "kind": "skill", "id": id,
            "label": id, "content": file.content,
        }));
    }
    match installed_skill(root, &id) {
        Some(content) => Ok(json!({
            "ok": true, "kind": "skill", "id": id,
            "label": id, "content": content,
        })),
        None => Err(skill_not_found(&id)),
    }
}

fn learning_delete(root: &Path, params: &Value) -> RpcResult {
    check_keys(params, &["id"])?;
    let id = node_id(params)?;
    if id.starts_with("memory:") {
        let node = resolve_memory(root, &id)?;
        let message = memory_mutate(root, &node, None)?;
        return Ok(json!({"ok": true, "message": message}));
    }
    let file = managed_skill(root, &id)?;
    if file.skill.pinned {
        return Err(RpcError::invalid(format!(
            "'{id}' is pinned; unpin it first"
        )));
    }
    if file.skill.protected {
        return Err(RpcError::new(
            4001,
            "protected_skill",
            format!("'{id}' is protected"),
        ));
    }
    settle_skill(root, &id, file.skill.revision, SkillAction::Archive, vec![])?;
    Ok(json!({"ok": true, "message": format!("archived '{id}'")}))
}

fn learning_edit(root: &Path, params: &Value) -> RpcResult {
    check_keys(params, &["id", "content"])?;
    let id = node_id(params)?;
    let content = required_string(params, "content")?.to_owned();
    if id.starts_with("memory:") {
        let (_, _, _, _, _) = parse_memory_id(&id)?;
        let body = content.trim();
        if body.is_empty() {
            return Err(RpcError::invalid(
                "empty memory; use delete to remove it",
            ));
        }
        let node = resolve_memory(root, &id)?;
        let body = body.to_owned();
        let message = memory_mutate(root, &node, Some(&body))?;
        return Ok(json!({"ok": true, "message": message}));
    }
    if content.trim().is_empty() {
        return Err(RpcError::invalid("empty skill content"));
    }
    let file = managed_skill(root, &id)?;
    settle_skill(
        root,
        &id,
        file.skill.revision,
        SkillAction::Edit,
        vec![FileEdit::Put {
            path: "SKILL.md".into(),
            content,
        }],
    )?;
    Ok(json!({"ok": true, "message": format!("updated '{id}'")}))
}

struct FrameNode {
    id: String,
    kind: &'static str,
    label: String,
    body: String,
    meta: String,
    ts: Option<i64>,
}

fn frame_nodes(root: &Path) -> Vec<FrameNode> {
    let mut nodes = Vec::new();
    let store = Store::new(root);
    if let Ok(skills) = store.list(false) {
        for skill in skills {
            nodes.push(FrameNode {
                id: skill.name.clone(),
                kind: "skill",
                label: skill.name.clone(),
                body: skill.description.chars().take(1200).collect(),
                meta: format!("revision {}", skill.revision),
                ts: None,
            });
        }
    }
    if let Ok(store) = open_memory(root) {
        let mut global = 0usize;
        for (source, target, file) in MEMORY_SOURCES {
            let entries = memory_entries(&store, target).unwrap_or_default();
            let file_ts = std::fs::metadata(root.join("memories").join(file))
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|span| i64::try_from(span.as_secs()).unwrap_or(i64::MAX));
            for (chunk, entry) in entries.iter().enumerate() {
                let first = first_line(entry);
                let label = first.trim_start_matches('#').trim().to_owned();
                let label: String = if label.chars().count() > 80 {
                    label.chars().take(79).collect::<String>() + "…"
                } else {
                    label
                };
                nodes.push(FrameNode {
                    id: format!(
                        "memory:{source}:{global}:{}",
                        fingerprint(entry)
                    ),
                    kind: "memory",
                    label,
                    body: entry.chars().take(1200).collect(),
                    meta: file.to_owned(),
                    ts: file_ts.map(|ts| ts + chunk as i64),
                });
                global += 1;
            }
        }
    }
    nodes
}

fn month_label(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|time| time.format("%b %Y").to_string())
        .unwrap_or_default()
}

fn day_label(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|time| time.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn frame_argument(params: &Value, name: &str, default: usize) -> Result<usize, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| RpcError::invalid(format!("{name} must be a nonnegative integer"))),
    }
}

struct Bucket {
    label: String,
    date: String,
    skills: usize,
    memories: usize,
    nodes: Vec<usize>,
}

fn learning_frames(root: &Path, params: &Value) -> RpcResult {
    check_keys(params, &["cols", "rows", "frames"])?;
    let cols = frame_argument(params, "cols", 80)?.clamp(44, 240);
    let rows = frame_argument(params, "rows", 24)?.clamp(14, 60);
    let frame_count = frame_argument(params, "frames", 48)?.clamp(2, 240);
    let nodes = frame_nodes(root);
    let count = nodes.len();

    let known: Vec<i64> = nodes.iter().filter_map(|node| node.ts).collect();
    let (min_ts, max_ts) = match (known.iter().min(), known.iter().max()) {
        (Some(min), Some(max)) => (Some(*min), Some(*max)),
        _ => (None, None),
    };
    let timed = min_ts.is_some_and(|min| max_ts.is_some_and(|max| max > min));
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by(|&a, &b| {
        (nodes[a].ts.unwrap_or(i64::MAX), &nodes[a].id)
            .cmp(&(nodes[b].ts.unwrap_or(i64::MAX), &nodes[b].id))
    });
    let mut recency = vec![0.0f64; count];
    for (position, &index) in order.iter().enumerate() {
        let ratio = match (timed, nodes[index].ts) {
            (true, Some(ts)) => {
                let span = (max_ts.unwrap() - min_ts.unwrap()) as f64;
                ((ts - min_ts.unwrap()) as f64 / span).clamp(0.0, 1.0)
            }
            _ => {
                if count > 1 {
                    position as f64 / (count - 1) as f64
                } else {
                    0.0
                }
            }
        };
        recency[index] = 0.06 + 0.94 * ratio;
    }

    let bucket_count = if count == 0 {
        0
    } else {
        (rows - 3).max(4)
    };
    let mut buckets: Vec<Bucket> = (0..bucket_count)
        .map(|index| {
            let (label, date) = if timed {
                let span = max_ts.unwrap() - min_ts.unwrap();
                let at = min_ts.unwrap() + span * index as i64 / bucket_count.max(1) as i64;
                (month_label(at), day_label(at))
            } else {
                (String::new(), String::new())
            };
            Bucket {
                label,
                date,
                skills: 0,
                memories: 0,
                nodes: Vec::new(),
            }
        })
        .collect();
    for (index, node) in nodes.iter().enumerate() {
        if bucket_count == 0 {
            break;
        }
        let slot = ((recency[index] * bucket_count as f64) as usize).min(bucket_count - 1);
        if node.kind == "memory" {
            buckets[slot].memories += 1;
        } else {
            buckets[slot].skills += 1;
        }
        buckets[slot].nodes.push(index);
    }

    let label_width = buckets
        .iter()
        .map(|bucket| bucket.label.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(1, 9);
    let bar_width = (cols - label_width - 16).max(14);
    let max_total = buckets
        .iter()
        .map(|bucket| bucket.skills + bucket.memories)
        .max()
        .unwrap_or(1)
        .max(1);
    let glyphs = ["●", "◆"];

    let render = |reveal: f64| -> Value {
        let visible_buckets = if bucket_count == 0 {
            0
        } else {
            ((reveal * bucket_count as f64).ceil() as usize).clamp(0, bucket_count)
        };
        let mut grid: Vec<Value> = Vec::new();
        let mut labels: Vec<Value> = Vec::new();
        let mut visible = 0usize;
        for (slot, bucket) in buckets.iter().enumerate() {
            if slot >= visible_buckets {
                grid.push(json!([]));
                continue;
            }
            visible += bucket.skills + bucket.memories;
            let ink = 0.42 + 0.53 * recency[bucket.nodes.first().copied().unwrap_or(0)];
            let total = bucket.skills + bucket.memories;
            let bar_len = if total == 0 {
                0
            } else {
                ((total as f64 / max_total as f64) * bar_width as f64)
                    .round()
                    .max(1.0) as usize
            };
            let ink = if bucket.nodes.is_empty() { 0.55 } else { ink };
            let mut row: Vec<Value> = vec![
                json!([format!("{:>label_width$} ", bucket.label), "label", ink]),
                json!(["│ ", "dim", 0.55]),
            ];
            if let Some(&node_index) = bucket.nodes.last()
                && labels.len() < 6
            {
                let node = &nodes[node_index];
                let key = ["1", "2", "3", "4", "5", "6"][labels.len()];
                labels.push(json!({
                    "key": key, "id": node.id, "label": node.label,
                    "kind": node.kind, "alpha": ink,
                }));
                row.push(json!([key, "label", 0.95]));
            } else if total > 0 {
                let (glyph, style) = if bucket.skills > 0 {
                    (glyphs[0], "skill")
                } else {
                    (glyphs[1], "memory")
                };
                row.push(json!([glyph, style, ink]));
            }
            let skill_len = if bucket.memories == 0 {
                bar_len
            } else {
                ((bucket.skills as f64 / total.max(1) as f64) * bar_len as f64).round() as usize
            };
            if skill_len > 0 {
                row.push(json!(["━".repeat(skill_len), "skill", ink]));
            }
            let memory_len = bar_len.saturating_sub(skill_len);
            if memory_len > 0 {
                row.push(json!(["◆".repeat(memory_len), "memory", ink.max(0.65)]));
            }
            if bar_len < bar_width {
                row.push(json!([" ".repeat(bar_width - bar_len), "bg", 1.0]));
            }
            row.push(json!(["  ", "bg", 1.0]));
            row.push(json!([bucket.skills.to_string(), "skill", ink.max(0.72)]));
            if bucket.memories > 0 {
                row.push(json!(["+", "dim", 0.6]));
                row.push(json!([bucket.memories.to_string(), "memory", ink.max(0.72)]));
            }
            grid.push(json!(row));
        }
        if bucket_count == 0 {
            grid.push(json!([["no learning yet", "dim", 0.7]]));
        } else {
            let spark_width = (cols - label_width - 13).max(12);
            let mut cells = vec![' '; spark_width];
            let grand = buckets
                .iter()
                .map(|bucket| bucket.skills + bucket.memories)
                .sum::<usize>()
                .max(1);
            let mut acc = 0usize;
            let mut last = 0usize;
            for bucket in buckets.iter().take(visible_buckets) {
                acc += bucket.skills + bucket.memories;
                let point = ((acc as f64 / grand as f64) * (spark_width - 1) as f64).round() as usize;
                for cell in cells.iter_mut().take(point.min(spark_width - 1) + 1).skip(last.min(point)) {
                    if *cell == ' ' {
                        *cell = '·';
                    }
                }
                if point < spark_width {
                    cells[point] = '✦';
                }
                last = point;
            }
            grid.push(json!([
                [" ".repeat(label_width + 2), "bg", 1.0],
                ["trajectory ", "label", 0.55],
                [cells.into_iter().collect::<String>(), "skill", 0.48],
            ]));
        }
        let date = if timed && visible_buckets > 0 {
            let span = max_ts.unwrap() - min_ts.unwrap();
            let at = min_ts.unwrap()
                + (span as f64 * reveal).round() as i64;
            month_label(at)
        } else {
            String::new()
        };
        json!({"reveal": reveal, "date": date, "visible": visible, "grid": grid, "labels": labels})
    };

    let frames: Vec<Value> = (0..frame_count)
        .map(|index| render(index as f64 / (frame_count - 1) as f64))
        .collect();
    let skills_total = nodes.iter().filter(|node| node.kind == "skill").count();
    let memories_total = count - skills_total;
    let bucket_rows: Vec<Value> = buckets
        .iter()
        .enumerate()
        .map(|(index, bucket)| {
            let category = if bucket.skills == 0 && bucket.memories == 0 {
                Value::Null
            } else if bucket.skills >= bucket.memories {
                json!("skill")
            } else {
                json!("memory")
            };
            json!({
                "index": index, "label": bucket.label, "date": bucket.date,
                "skills": bucket.skills, "memories": bucket.memories,
                "total": bucket.skills + bucket.memories,
                "category": category, "color": Value::Null,
                "nodes": bucket.nodes.iter().map(|&node_index| {
                    let node = &nodes[node_index];
                    json!({
                        "id": node.id,
                        "glyph": if node.kind == "memory" { glyphs[1] } else { glyphs[0] },
                        "label": node.label, "fullLabel": node.label,
                        "meta": node.meta, "body": node.body,
                        "style": node.kind,
                    })
                }).collect::<Vec<_>>(),
            })
        })
        .collect();
    let mut categories: Vec<Value> = vec![
        json!({"glyph": glyphs[0], "color": "", "label": format!("skill ({skills_total})")}),
        json!({"glyph": glyphs[1], "color": "", "label": format!("memory ({memories_total})")}),
    ]
    .into_iter()
    .filter(|row| {
        let label = row["label"].as_str().unwrap_or_default();
        !label.ends_with("(0)")
    })
    .collect();
    if categories.is_empty() {
        categories.push(json!({"glyph": "·", "color": "", "label": "+0"}));
    }
    let axis = if timed {
        json!({
            "start": month_label(min_ts.unwrap()),
            "end": month_label(max_ts.unwrap()),
        })
    } else {
        json!({"start": "oldest", "end": "now"})
    };
    let result = json!({
        "frames": frames,
        "legend": [
            {"glyph": glyphs[0], "style": "skill", "label": format!("skills ({skills_total})")},
            {"glyph": glyphs[1], "style": "memory", "label": format!("memories ({memories_total})")},
        ],
        "categories": categories,
        "buckets": bucket_rows,
        "summary": [format!("{skills_total} learned skills · {memories_total} memories")],
        "axis": axis,
        "count": count,
        "cols": cols,
        "rows": rows,
    });
    Ok(result)
}

