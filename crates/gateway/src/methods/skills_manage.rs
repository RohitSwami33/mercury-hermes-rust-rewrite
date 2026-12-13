//! `skills.manage`: the Skills Hub backend over the engine skill catalog.
//!
//! The engine genuinely supports every action here against its local
//! catalog substrate: `list` reads the catalog status of the resolved
//! profile (installed minus turned off, plugin-gated skills hidden) plus
//! the profile's active managed skills, grouped category to names;
//! `search` and `browse` scan the published catalog snapshot the desktop
//! catalog uses; `inspect` resolves one snapshot entry and previews its
//! document only when a bundled or installed copy exists locally; and
//! `install` runs the engine install for a catalog entry the engine can
//! fetch itself (bundled documents and plain repository documents).
//! Identifiers that only a publisher hub can supply refuse as invalid
//! params with the engine's own explanation, unknown or ambiguous
//! identifiers refuse instead of guessing, and `inspect` of an
//! identifier that resolves nowhere answers the contract's empty `info`
//! object. Installs name catalog entries only (by full identifier, or a
//! slug that matches exactly one entry); no other identifier spelling
//! reaches the engine fetch.
//!
//! Writes are owner-only: `install` is the sole write action, and the
//! dispatch gate classifies it by the exact `action` string, so this
//! handler matches that string exactly too (arriving spellings the gate
//! does not see as `install` never execute a write here). Read actions
//! follow `plugins.manage` reads: classified for discovery, kept off
//! member profile reads, so members are refused every action. The
//! `profile` param is the routing label the central dispatch fence
//! checks against this authority's own profile (as `plugins.manage`
//! treats it), so every action here serves this profile's root.
use super::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};

const SKILLS_MANAGE_KEYS: &[&str] = &["profile", "action", "query", "page", "page_size"];
const SKILLS_SEARCH_LIMIT: usize = 50;
const SKILLS_BROWSE_DEFAULT_PAGE_SIZE: u64 = 20;
const SKILLS_BROWSE_MAX_PAGE_SIZE: u64 = 1000;
const SKILLS_PREVIEW_CHARS: usize = 1000;

/// A `page` / `page_size` value: a nonnegative integer or absent.
fn skills_manage_page(params: &Value, field: &str) -> std::result::Result<Option<u64>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| RpcError::invalid(format!("{field} must be a nonnegative integer"))),
    }
}

/// The trimmed `query`, when present and non-empty.
fn skills_manage_query(
    params: &Value,
) -> std::result::Result<Option<String>, RpcError> {
    Ok(optional_string(params, "query")?
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(str::to_owned))
}

/// The catalog entry an identifier names: the full entry id wins, then a
/// slug naming exactly one entry. A slug shared by several entries
/// refuses rather than guessing (the `learning.*` resolution rule).
fn skills_manage_entry(
    identifier: &str,
) -> std::result::Result<Option<&'static skill_catalog::Entry>, RpcError> {
    let entries = skill_catalog::entries();
    if let Some(entry) = entries.iter().find(|entry| entry.id == identifier) {
        return Ok(Some(entry));
    }
    let named: Vec<_> = entries.iter().filter(|entry| entry.name == identifier).collect();
    match named.as_slice() {
        [] => Ok(None),
        [entry] => Ok(Some(entry)),
        _ => Err(RpcError::invalid(
            "Skill identifier matches multiple catalog skills; use the full identifier from browse",
        )),
    }
}

fn skills_manage_terms(query: &str) -> Vec<String> {
    query.to_lowercase().split_whitespace().map(str::to_owned).collect()
}

/// Desktop catalog matching: every term appears in the name, description,
/// category, author or identifier (case-insensitive).
fn skills_manage_matches(entry: &skill_catalog::Entry, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let name = entry.name.to_lowercase();
    let description = entry.description.to_lowercase();
    let category = entry.category.to_lowercase();
    let author = entry.author.to_lowercase();
    let id = entry.id.to_lowercase();
    terms.iter().all(|term| {
        name.contains(term.as_str())
            || description.contains(term.as_str())
            || category.contains(term.as_str())
            || author.contains(term.as_str())
            || id.contains(term.as_str())
    })
}

/// Featured entries first (hero order), then official sources, then name:
/// the desktop catalog's featured ranking.
fn skills_manage_rank(entry: &skill_catalog::Entry) -> (bool, usize, bool, String) {
    (
        entry.featured == 0,
        entry.featured,
        !skill_catalog::is_official(&entry.source),
        entry.name.to_lowercase(),
    )
}

/// One frontmatter field of a skill document (the catalog merge's parse).
fn skills_manage_frontmatter(document: &str, field: &str) -> Option<String> {
    let prefix = format!("{field}:");
    document
        .lines()
        .take(18)
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .map(|value| value.trim().trim_matches('"').to_owned())
}

/// One browse row from a snapshot entry. The snapshot carries no trust
/// verdict, so none is reported; category, author and version ride along
/// when the snapshot has them.
fn skills_manage_browse_row(entry: &skill_catalog::Entry) -> Value {
    let mut row = json!({
        "name": entry.name,
        "description": entry.description,
        "source": entry.source,
        "identifier": entry.id,
    });
    if !entry.category.is_empty() {
        row["category"] = json!(entry.category);
    }
    if !entry.author.is_empty() {
        row["author"] = json!(entry.author);
    }
    if !entry.version.is_empty() {
        row["version"] = json!(entry.version);
    }
    row
}

impl Shared {
    pub(super) async fn rpc_skills_manage(&self, params: &Value) -> RpcResult {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        if let Some(key) = object
            .keys()
            .find(|key| !SKILLS_MANAGE_KEYS.contains(&key.as_str()))
        {
            return Err(RpcError::invalid(format!(
                "Unknown skills.manage parameter {key}"
            )));
        }
        // Routing label only: the central dispatch fence already refuses
        // a `profile` naming another authority, as `plugins.manage`.
        let _profile = optional_string(params, "profile")?;
        // Exact spelling only: the dispatch write gate classifies the raw
        // action string, so trimming here could run a write the gate
        // passed as a read.
        let action = optional_string(params, "action")?.unwrap_or("list").to_owned();
        let query = skills_manage_query(params)?;
        let page = skills_manage_page(params, "page")?;
        let page_size = skills_manage_page(params, "page_size")?;
        if page == Some(0) {
            return Err(RpcError::invalid("page must be at least 1"));
        }
        if page_size.is_some_and(|size| size == 0 || size > SKILLS_BROWSE_MAX_PAGE_SIZE) {
            return Err(RpcError::invalid(format!(
                "page_size must be between 1 and {SKILLS_BROWSE_MAX_PAGE_SIZE}"
            )));
        }
        let root = self.library.root().to_path_buf();
        match action.as_str() {
            "list" => {
                let listed = blocking(move || -> anyhow::Result<Value> {
                    let status = skill_catalog::status(&root)?;
                    let by_id: HashMap<&str, &skill_catalog::Entry> =
                        skill_catalog::entries()
                            .iter()
                            .map(|entry| (entry.id.as_str(), entry))
                            .collect();
                    let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                    for id in status.installed.difference(&status.disabled) {
                        let (category, name) = match by_id.get(id.as_str()) {
                            Some(entry) => (
                                if entry.category.is_empty() {
                                    "general".to_owned()
                                } else {
                                    entry.category.clone()
                                },
                                entry.name.clone(),
                            ),
                            None => {
                                let mut parts = id.rsplitn(3, '/');
                                let name = parts.next().unwrap_or(id.as_str()).to_owned();
                                let category = parts
                                    .next()
                                    .unwrap_or("general")
                                    .to_owned();
                                (category, name)
                            }
                        };
                        grouped.entry(category).or_default().insert(name);
                    }
                    let store = mercury_engine::managed_skills::Store::new(&root);
                    for skill in store.list(false)? {
                        let category = store
                            .read(&skill.name, Some("SKILL.md"), false)
                            .ok()
                            .and_then(|file| {
                                skills_manage_frontmatter(&file.content, "category")
                            })
                            .filter(|category| !category.is_empty())
                            .unwrap_or_else(|| "general".to_owned());
                        grouped.entry(category).or_default().insert(skill.name);
                    }
                    Ok(json!({"skills": grouped}))
                })
                .await?;
                Ok(listed)
            }
            "search" => {
                let Some(query) = query else {
                    return Err(RpcError::invalid("query is required for search"));
                };
                let terms = skills_manage_terms(&query);
                let searched = blocking(move || -> anyhow::Result<Value> {
                    let mut hits: Vec<&skill_catalog::Entry> = skill_catalog::entries()
                        .iter()
                        .filter(|entry| skills_manage_matches(entry, &terms))
                        .collect();
                    hits.sort_by_key(|entry| skills_manage_rank(entry));
                    let results: Vec<Value> = hits
                        .into_iter()
                        .take(SKILLS_SEARCH_LIMIT)
                        .map(|entry| {
                            json!({"name": entry.name, "description": entry.description})
                        })
                        .collect();
                    Ok(json!({"results": results}))
                })
                .await?;
                Ok(searched)
            }
            "browse" => {
                let (terms, query_page) = match &query {
                    Some(query) if query.bytes().all(|byte| byte.is_ascii_digit()) => {
                        (Vec::new(), query.parse::<u64>().ok())
                    }
                    Some(query) => (skills_manage_terms(query), None),
                    None => (Vec::new(), None),
                };
                let page = page.or(query_page).unwrap_or(1);
                let page_size = page_size.unwrap_or(SKILLS_BROWSE_DEFAULT_PAGE_SIZE);
                let browsed = blocking(move || -> anyhow::Result<Value> {
                    let rows: Vec<&skill_catalog::Entry> = skill_catalog::entries()
                        .iter()
                        .filter(|entry| skills_manage_matches(entry, &terms))
                        .collect();
                    let total = rows.len();
                    let size = page_size as usize;
                    let total_pages = if total == 0 {
                        0
                    } else {
                        total.div_ceil(size)
                    };
                    let start = (page - 1).checked_mul(page_size).unwrap_or(u64::MAX);
                    let items: Vec<Value> = if start >= total as u64 {
                        Vec::new()
                    } else {
                        rows[start as usize..]
                            .iter()
                            .take(size)
                            .map(|entry| skills_manage_browse_row(entry))
                            .collect()
                    };
                    Ok(json!({
                        "items": items,
                        "page": page,
                        "total_pages": total_pages,
                        "total": total,
                    }))
                })
                .await?;
                Ok(browsed)
            }
            "inspect" => {
                let Some(query) = query else {
                    return Err(RpcError::invalid("query is required for inspect"));
                };
                let Some(entry) = skills_manage_entry(&query)? else {
                    return Ok(json!({"info": {}}));
                };
                let entry_id = entry.id.clone();
                let document = blocking(move || skill_catalog::document(&root, &entry_id)).await?;
                let mut info = json!({
                    "name": entry.name,
                    "description": entry.description,
                    "source": entry.source,
                    "identifier": entry.id,
                });
                if !entry.category.is_empty() {
                    info["category"] = json!(entry.category);
                }
                if !entry.author.is_empty() {
                    info["author"] = json!(entry.author);
                }
                if !entry.version.is_empty() {
                    info["version"] = json!(entry.version);
                }
                if !entry.platforms.is_empty() {
                    info["platforms"] = json!(entry.platforms);
                }
                if let Some(document) = document {
                    info["skill_md_preview"] =
                        json!(document.chars().take(SKILLS_PREVIEW_CHARS).collect::<String>());
                }
                Ok(json!({"info": info}))
            }
            "install" => {
                let Some(query) = query else {
                    return Err(RpcError::invalid("query is required for install"));
                };
                let Some(entry) = skills_manage_entry(&query)? else {
                    return Err(RpcError::invalid(
                        "No catalog skill matches that identifier; browse the catalog for a skill identifier",
                    ));
                };
                if !skill_catalog::can_install(&entry.id) {
                    return Err(RpcError::invalid(
                        "This skill installs from its publisher's hub; open its page to add it",
                    ));
                }
                let entry_id = entry.id.clone();
                let entry_name = entry.name.clone();
                let status = skill_catalog::install(&root, &entry_id)
                    .await
                    .map_err(|error| RpcError::invalid(format!("{error:#}")))?;
                if !status.installed.contains(&entry_id) {
                    return Err(RpcError::internal(
                        "Skill install did not record the skill",
                    ));
                }
                Ok(json!({"installed": true, "name": entry_name}))
            }
            other => Err(RpcError::invalid(format!(
                "Unknown skills.manage action: {other}"
            ))),
        }
    }
}
