//! Profile-level methods of the published gateway contract, over the native library.
//! Most reads need a native session. Changes need the private local client.
use super::*;
use hermes_engine::{bot_desktop, cron, free_tier::{self, FreeTier}, plugins, settings::ProfileSettings, skill_catalog, tools};

pub(super) const METHODS: &[&str] = &[
    "agents.list",
    "bot_delivery.list",
    "bot_relay.cancel",
    "bot_relay.deliver",
    "bot_relay.outbox.drain",
    "bot_relay.reply",
    "bot_relay.roster.sync",
    "bot_relay.settle",
    "command.complete",
    "command.resolve",
    "complete.path",
    "complete.slash",
    "config.get",
    "config.set",
    "config.show",
    "cron.cancel",
    "cron.manage",
    "cron.recover",
    "cron.status",
    "cron.submit",
    "display.install",
    "display.lease.acquire",
    "display.lease.release",
    "display.start",
    "display.status",
    "display.stop",
    "display.thumbnail",
    "free_tier.ack_notice",
    "free_tier.challenge_result",
    "free_tier.provision",
    "free_tier.status",
    "i18n.languages",
    "insights.get",
    "llm.oneshot",
    "mcp.servers.list",
    "model.options",
    "onboarding.state",
    "plugins.list",
    "profiles.configure",
    "profiles.create",
    "profiles.describe",
    "profiles.get_asset",
    "profiles.list",
    "profiles.set_asset",
    "projects.archive",
    "projects.create",
    "projects.delete",
    "projects.for_cwd",
    "projects.get",
    "projects.list",
    "projects.project_sessions",
    "projects.set_active",
    "projects.update",
    "reload.env",
    "reload.mcp",
    "rollback.diff",
    "rollback.list",
    "rollback.session_diff",
    "rollback.restore",
    "session.archive",
    "session.compress",
    "session.context.refresh",
    "session.context_breakdown",
    "session.delete",
    "session.most_recent",
    "session.prune",
    "session.search",
    "session.search.rebuild",
    "session.usage",
    "setup.runtime_check",
    "setup.status",
    "skill.curator.configure",
    "skill.curator.consolidate",
    "skill.curator.pause",
    "skill.curator.pin",
    "skill.curator.restore",
    "skill.curator.resume",
    "skill.curator.status",
    "skill.learning.graph",
    "skill.protect",
    "skill.review.approve",
    "skill.review.get",
    "skill.review.list",
    "skill.review.reject",
    "skills.reload",
    "spawn_tree.list",
    "spawn_tree.load",
    "spawn_tree.save",
    "system.battery",
    "tools.configure",
    "tools.list",
    "tools.show",
    "toolsets.list",
    "usage.bars",
    "verification.status",
];

/// Methods reserved for the private profile client.
const PRIVATE: &[&str] = &[
    "session.search.rebuild",
    "profiles.configure", "profiles.create", "profiles.set_asset", "projects.archive", "projects.create", "projects.delete", "projects.set_active", "projects.update", "rollback.restore", "spawn_tree.save",
    "session.archive", "session.context.refresh", "session.delete", "session.prune", "llm.oneshot", "complete.path", "rollback.diff", "config.set", "tools.configure",
    "skill.curator.configure", "skill.curator.consolidate", "skill.curator.pause", "skill.curator.pin", "skill.curator.restore",
    "skill.curator.resume", "skill.curator.status", "skill.learning.graph",
    "free_tier.provision", "free_tier.ack_notice", "free_tier.challenge_result",
    "display.install", "display.lease.acquire", "display.lease.release", "display.start", "display.stop", "display.thumbnail",
    "skill.protect", "skill.review.approve", "skill.review.get", "skill.review.list", "skill.review.reject",
];

/// Settings keys a member peer may read, mirroring the `config.show` member filter.
const MEMBER_CONFIG_KEYS: &[&str] = &[
    "memory_provider", "checkpoints_enabled", "redact_secrets", "auto_archive", "auto_archive_days",
];

fn config_key(params: &Value) -> std::result::Result<String, RpcError> {
    let key = optional_string(params, "key")?.or(optional_string(params, "path")?);
    let key = key.map(str::trim).filter(|key| !key.is_empty())
        .ok_or_else(|| RpcError::invalid("key is required"))?;
    if key.split('.').any(|segment| segment.trim().is_empty()) {
        return Err(RpcError::invalid(format!("Invalid config key {key}")));
    }
    Ok(key.to_owned())
}

fn config_value<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    let mut current = root;
    for segment in key.split('.') {
        current = match current {
            Value::Object(fields) => fields.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn require_idle_context(view: &View) -> std::result::Result<(), RpcError> {
    if view.running || view.authority.receipts.iter().any(|receipt| receipt.status != "terminal") {
        return Err(RpcError::fenced(
            "session_busy", "Finish or settle outstanding turns before changing the session context", view,
        ));
    }
    Ok(())
}

/// Whether `dir` is a code workspace. Upstream gates verification evidence on
/// `project.facts` for the cwd; Mercury has no project-facts probe, so a
/// version-control directory or a known build manifest is the local signal.
fn is_code_project(dir: &std::path::Path) -> bool {
    const MARKERS: &[&str] = &[
        ".git", "Cargo.toml", "package.json", "pyproject.toml", "setup.py", "go.mod",
        "pom.xml", "build.gradle", "build.gradle.kts", "Gemfile", "composer.json",
        "CMakeLists.txt",
    ];
    if !dir.is_dir() {
        return false;
    }
    if MARKERS.iter().any(|marker| dir.join(marker).exists()) {
        return true;
    }
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            name.ends_with(".csproj") || name.ends_with(".fsproj") || name.ends_with(".sln")
        })
    })
}

/// The verification kind of a terminal command, in upstream's keyword order
/// (`agent/verification_evidence.py`). Upstream only counts commands matching
/// the project's canonical verify commands; Mercury records no canonical list,
/// so kinds match whole tokens (or adjacent token pairs) instead of
/// substrings — `git checkout` must not fabricate a `check` pass. A
/// multi-stage shell command (`&&`, `||`, `;`, `|`) yields no kind: its exit
/// code belongs to the last stage and cannot prove an earlier stage ran.
fn verification_kind(command: &str) -> Option<&'static str> {
    let stages = shell_stages(command);
    if stages.len() != 1 {
        return None;
    }
    let tokens: Vec<String> = stages[0]
        .split_whitespace()
        .map(|token| {
            let token = token.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';'));
            token.rsplit('/').next().unwrap_or(token).to_lowercase()
        })
        .filter(|token| !token.is_empty())
        .collect();
    // Kind words count only in command position: the program, a subcommand
    // of a program that actually executes checks (so `echo build` proves
    // nothing), the module after a python `-m`, or the target of `run` for
    // package runners. A kind word as a mere argument proves nothing ran.
    const SUBCOMMAND_PROGRAMS: &[&str] = &[
        "cargo", "go", "npm", "pnpm", "yarn", "bun", "deno", "make", "mvn", "mvnw",
        "gradle", "gradlew", "buck", "bazel", "dotnet", "poetry", "pipenv", "uv", "pdm",
    ];
    let mut spots = vec![0usize];
    if tokens.first().is_some_and(|token| SUBCOMMAND_PROGRAMS.contains(&token.as_str())) {
        spots.push(1);
    }
    if tokens.first().is_some_and(|token| token.starts_with("python"))
        && let Some(m) = tokens.iter().position(|token| token == "-m")
    {
        spots.push(m + 1);
    }
    if tokens.get(1).is_some_and(|token| token == "run")
        && tokens.first().is_some_and(|token| ["npm", "pnpm", "yarn", "bun", "deno", "poetry", "pipenv", "uv", "pdm"].contains(&token.as_str()))
    {
        spots.push(2);
    }
    let has = |word: &str| {
        spots
            .iter()
            .filter_map(|&index| tokens.get(index))
            .any(|token| token == word)
    };
    const KINDS: &[(&[&str], &str)] = &[
        (&["lint", "eslint", "ruff", "flake8", "clippy"], "lint"),
        (&["typecheck", "tsc", "mypy", "pyright"], "typecheck"),
        (&["build"], "build"),
        (&["fmt", "format"], "format"),
    ];
    for (words, kind) in KINDS {
        if words.iter().any(|word| has(word)) {
            return Some(kind);
        }
    }
    if has("check") && !has("test") {
        return Some("check");
    }
    const RUNNER_TOKENS: &[&str] = &["pytest", "jest", "vitest", "unittest", "ctest", "phpunit", "rspec"];
    if RUNNER_TOKENS.iter().any(|runner| has(runner)) {
        return Some("test");
    }
    const RUNNER_PAIRS: &[&str] = &[
        "cargo", "go", "npm", "pnpm", "yarn", "bun", "mvn", "mvnw", "gradle", "gradlew",
        "make", "buck", "bazel", "dotnet",
    ];
    let paired = tokens
        .windows(2)
        .enumerate()
        .any(|(index, pair)| spots.contains(&index) && RUNNER_PAIRS.contains(&pair[0].as_str()) && pair[1] == "test");
    paired.then_some("test")
}

/// Split a shell command into stages on unquoted `&&`, `||`, `;`, and `|` —
/// but not on the `&` of a redirection such as `2>&1`.
fn shell_stages(command: &str) -> Vec<String> {
    let mut stages = Vec::new();
    let mut current = String::new();
    let mut single = false;
    let mut double = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            ';' if !single && !double => {
                stages.push(std::mem::take(&mut current));
                continue;
            }
            '&' if !single && !double && chars.peek() == Some(&'&') => {
                chars.next();
                stages.push(std::mem::take(&mut current));
                continue;
            }
            '|' if !single && !double && chars.peek() != Some(&'>') => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                stages.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    stages.push(current);
    stages
        .into_iter()
        .map(|stage| stage.trim().to_owned())
        .filter(|stage| !stage.is_empty())
        .collect()
}

fn verification_scope(command: &str) -> &'static str {
    const EXTENSIONS: &[&str] = &[".py", ".js", ".jsx", ".ts", ".tsx", ".rs", ".go", ".java"];
    const PREFIXES: &[&str] = &["test_", "tests", "spec", "__tests__"];
    let targeted = command.split_whitespace().skip(1).any(|arg| {
        let arg = arg.trim_matches(|c| c == '\'' || c == '"' || c == ';');
        !arg.is_empty()
            && !arg.starts_with('-')
            && !arg.contains('=')
            && (arg.contains('/')
                || arg.contains('\\')
                || arg.contains("::")
                || EXTENSIONS.iter().any(|ext| arg.ends_with(ext))
                || PREFIXES.iter().any(|prefix| arg.starts_with(prefix)))
    });
    if targeted { "targeted" } else { "full" }
}

/// The latest verification evidence in a transcript: terminal calls whose own
/// recorded exit code proves a check ran, paired by call id with their result.
/// Returns the contract evidence row and when that entry was recorded.
fn verification_evidence(
    turns: &[hermes_engine::Turn],
    session_id: &str,
    root: &std::path::Path,
) -> Option<(Value, Option<chrono::DateTime<chrono::Utc>>)> {
    let root_path = root;
    let root = root.display().to_string();
    let mut latest = None;
    for turn in turns {
        let results: std::collections::BTreeMap<&str, &str> = turn
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool { id, result, .. } => Some((id.as_str(), result.as_str())),
                _ => None,
            })
            .collect();
        for (index, entry) in turn.entries.iter().enumerate() {
            let Entry::Assistant { calls, .. } = entry else { continue };
            for call in calls {
                if call.name != "terminal" {
                    continue;
                }
                let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else { continue };
                let Some(command) = args["command"].as_str() else { continue };
                let Some(kind) = verification_kind(command) else { continue };
                let Some(raw) = results.get(call.id.as_str()) else { continue };
                let parsed = serde_json::from_str::<Value>(raw).ok();
                let Some(exit_code) = parsed.as_ref().and_then(|value| value["exit_code"].as_i64())
                else {
                    continue;
                };
                // Evidence only counts for the project it ran in: the
                // terminal result records its cwd, and it must be at or
                // under the requested root. Without a recorded cwd the
                // entry cannot be tied to this root and is skipped, so
                // project A's pass is never relabeled as project B's.
                let Some(recorded_cwd) = parsed.as_ref().and_then(|value| value["cwd"].as_str()) else {
                    continue;
                };
                let recorded_path = std::path::Path::new(recorded_cwd);
                let recorded_path = std::fs::canonicalize(recorded_path)
                    .unwrap_or_else(|_| recorded_path.to_path_buf());
                if !recorded_path.starts_with(root_path) {
                    continue;
                }
                let ended = turn
                    .message_times
                    .get(index + 1)
                    .copied()
                    .flatten()
                    .map(chrono::DateTime::from_timestamp_nanos);
                let output = parsed
                    .as_ref()
                    .and_then(|value| value["output"].as_str())
                    .unwrap_or(raw);
                // Keep the tail: failure lines live at the end of long output.
                let output_chars = output.chars().count();
                let output_summary: String = output
                    .chars()
                    .skip(output_chars.saturating_sub(2000))
                    .collect();
                let command = command.trim().to_owned();
                latest = Some((
                    json!({
                        "id": null,
                        "created_at": ended.map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                        "session_id": session_id,
                        "cwd": root,
                        "root": root,
                        "command": command,
                        "canonical_command": command,
                        "kind": kind,
                        "scope": verification_scope(&command),
                        "status": if exit_code == 0 { "passed" } else { "failed" },
                        "exit_code": exit_code,
                        "output_summary": output_summary,
                    }),
                    ended,
                ));
            }
        }
    }
    latest
}

/// The contract `verification` object from the gathered local signals.
fn verification_document(
    root: Option<PathBuf>,
    sid: Option<String>,
    turns: Result<Option<Vec<hermes_engine::Turn>>, anyhow::Error>,
    profile_root: PathBuf,
) -> Value {
    let unknown = || json!({"status": "unknown", "evidence": null});
    // A cwd inside a project verifies against the project root: walk up to
    // the nearest ancestor that is itself a code project.
    let root = root.and_then(|root| {
        root.ancestors()
            .find(|ancestor| is_code_project(ancestor))
            .map(std::path::Path::to_path_buf)
    });
    let Some(root) = root else {
        return json!({"verification": {"status": "not_applicable", "evidence": null}});
    };
    if turns.is_err() {
        return json!({"verification": unknown()});
    }
    let Ok(settings) = ProfileSettings::load(&profile_root) else {
        return json!({"verification": unknown()});
    };
    // Recorded writes from the checkpoint store are Mercury's changed-paths
    // signal; with checkpoints off they are unknown, reported as null. They
    // are only exposed with a viewable session: a member probing a bare cwd
    // must not learn another session's edit paths.
    let mut changed_paths = Value::Null;
    let mut last_edit: Option<chrono::DateTime<chrono::Utc>> = None;
    if sid.is_some()
        && settings.checkpoints_enabled
        && let Ok(store) = hermes_engine::checkpoint::Store::open(&profile_root, settings.checkpoint_max_snapshots)
        && let Ok(summaries) = store.list()
    {
        let mut paths: Vec<String> = Vec::new();
        for summary in summaries.iter().rev().filter(|summary| {
            summary.workspace == root
                || summary.workspace.canonicalize().is_ok_and(|path| path == root)
        }) {
            let path = summary.path.display().to_string();
            if !paths.contains(&path) {
                paths.push(path);
            }
            let edited = chrono::DateTime::parse_from_rfc3339(&summary.created_at)
                .map(|time| time.with_timezone(&chrono::Utc))
                .ok();
            last_edit = last_edit.max(edited);
        }
        changed_paths = json!(paths);
    }
    let evidence = turns
        .ok()
        .flatten()
        .as_deref()
        .and_then(|turns| sid.as_deref().and_then(|sid| verification_evidence(turns, sid, &root)));
    let (status, evidence) = match evidence {
        Some((evidence, ended)) => {
            let stale = last_edit.is_some_and(|edited| ended.is_some_and(|ended| edited > ended));
            let status = if stale { "stale" } else { evidence["status"].as_str().unwrap_or("unknown") };
            (status.to_owned(), evidence)
        }
        None => ("unverified".to_owned(), Value::Null),
    };
    json!({"verification": {
        "status": status,
        "evidence": evidence,
        "root": root.display().to_string(),
        "session_id": sid,
        "changed_paths": changed_paths,
    }})
}

/// Languages with a translation in the desktop app.
const LANGUAGES: &[(&str, &str)] = &[("en", "English")];

impl Shared {
    fn desktop(&self) -> bot_desktop::Desktop { bot_desktop::Desktop::new(self.library.root(), self.profile_name.clone()) }

    /// The profile an asset call names, and whether this authority serves only its own.
    /// A hosted authority answers for its own profile only, as `profiles.describe` does.
    fn profile_asset_scope(&self, params: &Value) -> std::result::Result<(String, bool), RpcError> {
        let requested = profile_asset_name(params)?;
        let hosted = !self.mount.is_empty();
        if hosted && requested != self.profile_name && requested != self.profile_id && requested != "current" {
            return Err(RpcError::new(4403, "permission_denied", "This authority serves only its own profile"));
        }
        Ok((requested, hosted))
    }

    /// What the free tier needs to know about this profile: a Nous sign-in, or another provider.
    fn free_tier_install(&self) -> free_tier::Install {
        let provider = self.provider();
        let portal = hermes_engine::portal::is_portal(&provider.base_url);
        free_tier::Install {
            signed_in: hermes_engine::portal::is_available(),
            provider_configured: !portal || !provider.api_key.is_empty(),
        }
    }
}

fn display_status(desktop: &bot_desktop::Desktop, private: bool) -> Value {
    let mut status = desktop.status();
    if !private {
        status.pid = None;
        status.display = None;
        status.socket = None;
    }
    let mut status = serde_json::to_value(status).unwrap_or_default();
    status["lease"] = bot_desktop::lease::public_view(&bot_desktop::lease::get(desktop.home()));
    status
}

#[cfg(unix)]
fn thumbnail(desktop: &bot_desktop::Desktop) -> Result<Option<Vec<u8>>> { desktop.thumbnail() }
#[cfg(not(unix))]
fn thumbnail(_: &bot_desktop::Desktop) -> Result<Option<Vec<u8>>> { Ok(None) }

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> std::result::Result<T, RpcError> {
    tokio::task::spawn_blocking(work).await.map_err(RpcError::internal)?.map_err(RpcError::internal)
}

/// Re-read the profile `.env` into the process environment, as upstream
/// `reload_env` does, returning how many values changed. Keys removed from
/// `.env` are left in place: Mercury keeps no registry of previously loaded
/// keys to drop them from, and built agents keep their pool until `/new`.
fn reload_dotenv(root: &Path) -> usize {
    let mut updated = 0;
    for (key, value) in hermes_engine::shell::dotenv_values(root) {
        if value.contains('\0') || std::env::var(&key).is_ok_and(|current| current == value) {
            continue;
        }
        // SAFETY: the parser yields valid variable names and this skips NUL-bearing values.
        unsafe { std::env::set_var(&key, &value) };
        updated += 1;
    }
    updated
}

fn plugin_records(root: &Path) -> Result<Vec<(plugins::Installed, plugins::ProvenanceStatus)>> {
    Ok(plugins::installed(root)?.into_iter().map(|plugin| {
        let status = plugins::provenance_status(root, &plugin);
        (plugin, status)
    }).collect())
}

pub(super) async fn model_choices(config: hermes_engine::Config) -> (Vec<String>, Option<String>) {
    match listed_models(config.clone(), false).await {
        Ok(models) => (models.into_iter().filter(|model| !model.group_only).map(|model| model.id).collect(), None),
        Err(error) => (vec![config.model], Some(format!("{error:#}"))),
    }
}

async fn listed_models(config: hermes_engine::Config, refresh: bool) -> Result<Vec<hermes_engine::models::Model>> {
    hermes_engine::models::list_catalog(config, refresh).await
}

fn epoch(stamp: &str) -> f64 {
    chrono::DateTime::parse_from_rfc3339(stamp).map_or(0.0, |at| at.timestamp_millis() as f64 / 1000.0)
}

fn project(value: &hermes_library::Project) -> Value {
    let slug: String = value.name.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    json!({"id":value.id, "slug":slug, "name":value.name, "primary_path":value.path, "archived":value.archived, "created_at":0,
        "folders":[{"path":value.path}]})
}

/// Rough tokens, as the engine counts them.
fn tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

/// Session/message counts in the last `days` days, as `insights.get` reports them.
fn insights_counts(library: &hermes_library::Library, days: u64) -> Result<(usize, usize)> {
    let since = (chrono::Utc::now() - chrono::Duration::days(days as i64)).timestamp() as f64;
    let recent: Vec<_> = library.sessions(None)?.into_iter().filter(|s| epoch(s.recency()) >= since).collect();
    // Only the messages sent in the period count, not every message of a chat that
    // was active in it.
    let messages: usize = recent.iter().filter_map(|s| {
        let (history, authority) = hermes_engine::read_conversation(&s.directory).ok()?;
        let sent = turn_times(authority.as_ref());
        Some(history.turns.iter().enumerate()
            // A turn saved without its time is no older than its chat.
            .filter(|(index, _)| sent.get(index).copied().unwrap_or_else(|| epoch(&s.created_at)) >= since)
            .map(|(_, turn)| 1 + turn.entries.len()).sum::<usize>())
    }).sum();
    Ok((recent.len(), messages))
}

fn grouped_count(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// One contract `UsageBar` over an activity count. Mercury holds no dollar
/// account, so magnitudes are counts labelled as such, spent is zero and the
/// bar renders full (zero counts render empty), mirroring upstream bars.
fn usage_bar(kind: &str, count: usize, singular: &str, plural: &str) -> Value {
    let display = |value: usize| format!("{} {}", grouped_count(value), if value == 1 { singular } else { plural });
    json!({"kind":kind,"remaining_display":display(count),"total_display":display(count),
        "spent_display":display(0),
        "pct_used":(kind == "plan" && count > 0).then_some(0),
        "fill_fraction":if count > 0 { 1.0 } else { 0.0 }})
}

/// Contract `UsageModel` over the `insights.get` window counts: no plan or
/// dollar balance exists locally, so status is `free` and dollar fields are null.
fn usage_bars_model(sessions: usize, messages: usize) -> Value {
    json!({"ok":true,"available":true,"status":"free","plan_name":null,"renews_at":null,"renews_display":null,
        "subscription_remaining_display":null,"topup_remaining_display":null,"total_spendable_display":null,
        "has_topup":false,
        "plan_bar":usage_bar("plan", sessions, "session", "sessions"),
        "topup_bar":usage_bar("topup", messages, "message", "messages")})
}

/// Profile asset extensions and their media types, in upstream lookup order.
/// The declared type is never trusted: uploads are sniffed by magic bytes.
const PROFILE_ASSET_EXTS: &[(&str, &str)] = &[("png", "image/png"), ("jpg", "image/jpeg"), ("webp", "image/webp")];
const PROFILE_ASSET_MAX: usize = 2_000_000;

/// The profile an asset call names. Upstream resolves it from `name` alone;
/// `profile` is the dispatch routing label, already checked against this gateway.
fn profile_asset_name(params: &Value) -> std::result::Result<String, RpcError> {
    let requested = optional_string(params, "name")?;
    let requested = requested.map(str::trim).filter(|name| !name.is_empty())
        .ok_or_else(|| RpcError::invalid("name required"))?;
    Ok(requested.to_owned())
}

/// The only supported asset. Anything else, traversal included, names no file.
fn profile_asset(params: &Value) -> std::result::Result<String, RpcError> {
    let asset = optional_string(params, "asset")?
        .map(|asset| asset.trim().to_lowercase()).filter(|asset| !asset.is_empty())
        .unwrap_or_else(|| "avatar".to_owned());
    if asset != "avatar" {
        return Err(RpcError::invalid(format!("unknown asset '{asset}' (supported: avatar)")));
    }
    Ok(asset)
}

/// Upstream's truthy coercion for `clear`: a boolean, a truthy string, or a nonzero number.
fn profile_asset_clear(params: &Value) -> bool {
    match params.get("clear") {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        Some(Value::Number(value)) => value.as_f64().is_some_and(|number| number != 0.0),
        _ => false,
    }
}

/// The stored extension for image bytes, sniffed the way upstream sniffs them.
fn sniff_profile_asset(blob: &[u8]) -> Option<&'static str> {
    if blob.len() >= 8 && blob[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        Some("png")
    } else if blob.len() >= 3 && blob[..3] == [0xff, 0xd8, 0xff] {
        Some("jpg")
    } else if blob.len() >= 12 && blob[..4] == *b"RIFF" && blob[8..12] == *b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// Decode a `set_asset` payload: a PNG/JPEG/WebP data URL or bare base64, at most 2MB.
fn profile_asset_blob(params: &Value) -> std::result::Result<(Vec<u8>, &'static str), RpcError> {
    let data = optional_string(params, "data")?.filter(|data| !data.is_empty())
        .ok_or_else(|| RpcError::invalid("data required (data URL or base64)"))?;
    let payload = match data.strip_prefix("data:") {
        Some(rest) => match rest.split_once(',') {
            Some((header, payload)) if matches!(header, "image/png;base64" | "image/jpeg;base64" | "image/webp;base64") => payload,
            _ => data,
        },
        None => data,
    };
    let blob = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, payload)
        .map_err(|_| RpcError::invalid("data is not valid base64"))?;
    if blob.len() > PROFILE_ASSET_MAX {
        return Err(RpcError::invalid(format!("asset too large ({} bytes; max 2MB)", blob.len())));
    }
    let ext = sniff_profile_asset(&blob)
        .ok_or_else(|| RpcError::invalid("unsupported image format (PNG/JPEG/WebP only)"))?;
    Ok((blob, ext))
}

/// Spawn-tree snapshot index file, appended one JSON entry per save as upstream does.
const SPAWN_TREE_INDEX: &str = "_index.jsonl";

/// The per-session snapshot directory name: upstream keeps alphanumerics, `-` and
/// `_` and replaces everything else, so a session id can never escape the root.
fn spawn_tree_session_dir(session_id: &str) -> String {
    let effective = if session_id.is_empty() { "default" } else { session_id };
    let sanitized: String = effective
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if sanitized.is_empty() { "unknown".to_owned() } else { sanitized }
}

/// A spawn-tree numeric parameter. Upstream coerces with `float()`, so a numeric
/// string counts; anything else names no number.
fn spawn_tree_number(params: &Value, name: &str) -> std::result::Result<Option<f64>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or_else(|| RpcError::invalid(format!("{name} must be a number"))),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or_else(|| RpcError::invalid(format!("{name} must be a number"))),
        Some(_) => Err(RpcError::invalid(format!("{name} must be a number"))),
    }
}

/// Upstream slices with `int(params.get("limit") or 50)`: missing, null and zero
/// all mean 50, and a fractional limit truncates.
fn spawn_tree_limit(params: &Value) -> std::result::Result<usize, RpcError> {
    match spawn_tree_number(params, "limit")? {
        None => Ok(50),
        Some(value) if value == 0.0 => Ok(50),
        Some(value) if value > 0.0 => Ok(value as usize),
        Some(_) => Err(RpcError::invalid("limit must be a positive integer")),
    }
}

/// Append one index row. The index is only a cache, so upstream never lets a
/// failed append block the save itself.
fn append_spawn_tree_index(dir: &Path, entry: &Value) {
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(SPAWN_TREE_INDEX))
        .and_then(|mut file| writeln!(file, "{entry}"));
}

fn read_spawn_tree_index(dir: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(dir.join(SPAWN_TREE_INDEX)) else {
        return Vec::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            (!line.is_empty())
                .then(|| serde_json::from_str::<Value>(line).ok())
                .flatten()
                .filter(|value| value.is_object())
        })
        .collect()
}

/// One index-shaped row for a snapshot written before indexes existed. A file
/// that is not a JSON object degrades to the stat-based fallback upstream adds.
fn legacy_spawn_tree_entry(path: &Path, session_dir_name: &str) -> Option<Value> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let mtime = modified
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    let raw = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}));
    Some(json!({
        "path": path.display().to_string(),
        "session_id": raw["session_id"].as_str().filter(|id| !id.is_empty()).unwrap_or(session_dir_name),
        "finished_at": raw["finished_at"].as_f64().filter(|value| *value != 0.0).unwrap_or(mtime),
        "started_at": raw["started_at"].as_f64(),
        "label": raw["label"].as_str().unwrap_or_default(),
        "count": raw["subagents"].as_array().map_or(0, Vec::len),
    }))
}

fn legacy_spawn_tree_entries(dir: &Path) -> Vec<Value> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let dir_name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut files: Vec<PathBuf> = read
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path.extension().is_some_and(|ext| ext == "json")
                && path.file_name().is_some_and(|name| name != SPAWN_TREE_INDEX)
        })
        .collect();
    files.sort();
    files
        .iter()
        .filter_map(|path| legacy_spawn_tree_entry(path, &dir_name))
        .collect()
}

/// Index rows whose snapshot still exists, or a legacy scan when no index was
/// ever written for the session, mirroring upstream `spawn_tree.list`.
fn spawn_tree_entries(dir: &Path) -> Vec<Value> {
    let indexed = read_spawn_tree_index(dir);
    if indexed.is_empty() {
        return legacy_spawn_tree_entries(dir);
    }
    indexed
        .into_iter()
        .filter(|entry| {
            entry["path"]
                .as_str()
                .is_some_and(|path| Path::new(path).exists())
        })
        .collect()
}

fn list_spawn_trees(
    root: &Path,
    session_id: &str,
    cross_session: bool,
    limit: usize,
) -> Value {
    let mut dirs = Vec::new();
    if cross_session {
        if let Ok(read) = fs::read_dir(root) {
            dirs.extend(
                read.filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir()),
            );
            dirs.sort();
        }
    } else {
        dirs.push(root.join(spawn_tree_session_dir(session_id)));
    }
    let mut entries: Vec<Value> = dirs.iter().flat_map(|dir| spawn_tree_entries(dir)).collect();
    let finished = |entry: &Value| entry["finished_at"].as_f64().unwrap_or(0.0);
    entries.sort_by(|left, right| {
        finished(right)
            .partial_cmp(&finished(left))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    entries.truncate(limit);
    json!({"entries": entries})
}

fn save_spawn_tree(
    root: &Path,
    session_id: &str,
    subagents: Value,
    started_at: Option<f64>,
    finished_at: f64,
    label: &str,
) -> Result<Value> {
    let attempt = || -> Result<Value> {
        let count = subagents.as_array().map_or(0, Vec::len);
        let dir = root.join(spawn_tree_session_dir(session_id));
        fs::create_dir_all(&dir)?;
        let stamp = chrono::DateTime::from_timestamp(finished_at as i64, 0)
            .ok_or_else(|| anyhow::anyhow!("finished_at out of range"))?
            .format("%Y%m%dT%H%M%S")
            .to_string();
        // Unique filename per save: second-granularity stamps would silently
        // overwrite a snapshot saved in the same second (and its index row
        // would then point at the replacement). Millis from finished_at plus
        // a process-unique counter keep saves distinct; the temp name gets
        // the same unique suffix so concurrent saves never share it.
        static SAVE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let millis = (finished_at.fract().abs() * 1000.0) as u64;
        let unique = format!(
            "{stamp}-{millis:03}-{}-{}",
            std::process::id(),
            SAVE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let path = dir.join(format!("{unique}.json"));
        let snapshot = json!({
            "session_id": session_id,
            "started_at": started_at,
            "finished_at": finished_at,
            "label": label,
            "subagents": subagents,
        });
        let tmp = dir.join(format!("{unique}.json.tmp"));
        fs::write(&tmp, serde_json::to_string(&snapshot)?)?;
        fs::rename(&tmp, &path)?;
        append_spawn_tree_index(
            &dir,
            &json!({
                "path": path.display().to_string(),
                "session_id": session_id,
                "started_at": started_at,
                "finished_at": finished_at,
                "label": label,
                "count": count,
            }),
        );
        Ok(json!({"path": path.display().to_string(), "session_id": session_id}))
    };
    attempt().map_err(|error| anyhow::anyhow!("spawn_tree.save failed: {error:#}"))
}

fn load_spawn_tree(root: &Path, raw_path: &str) -> std::result::Result<Value, RpcError> {
    let failed = |error: String| RpcError::internal(format!("spawn_tree.load failed: {error}"));
    fs::create_dir_all(root).map_err(|error| failed(error.to_string()))?;
    let root = fs::canonicalize(root).map_err(|error| failed(error.to_string()))?;
    let outside = || {
        RpcError::new(
            4030,
            "path_outside_spawn_trees_root",
            format!("path outside spawn-trees root: {raw_path}"),
        )
    };
    let candidate = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        std::env::current_dir()
            .map_err(|error| failed(error.to_string()))?
            .join(raw_path)
    };
    let resolved = match fs::canonicalize(&candidate) {
        Ok(resolved) => {
            if !resolved.starts_with(&root) {
                return Err(outside());
            }
            resolved
        }
        Err(_) => {
            // A missing file cannot leak through a symlink, so the lexical
            // check decides here and the read below reports the miss.
            let absolute = std::path::absolute(&candidate)
                .map_err(|error| failed(error.to_string()))?;
            if !absolute.starts_with(&root) {
                return Err(outside());
            }
            candidate
        }
    };
    let text = fs::read_to_string(&resolved).map_err(|error| failed(error.to_string()))?;
    let payload: Value =
        serde_json::from_str(&text).map_err(|error| failed(error.to_string()))?;
    if !payload.is_object() {
        return Err(failed("snapshot is not a JSON object".to_owned()));
    }
    Ok(payload)
}

/// The home a profile asset lives in. A hosted authority serves only its own profile.
fn profile_asset_home(library: &Library, hosted: bool, requested: &str) -> Result<PathBuf> {
    if hosted {
        return Ok(library.root().to_owned());
    }
    let registry = library.registry()?;
    let home = registry.profile_path(requested)?;
    ensure!(home.is_dir(), "No such profile");
    Ok(home)
}

// --- Bot-relay mailbox doors (upstream `tui_gateway/methods_bot_relay.py`, `bots/relay.py`) ---
// Mercury subset: durable file plumbing only. No target authority is dialled, so
// `bot_relay.deliver` queues an inbox envelope plus a sender receipt and answers
// `queued`; it never claims the target agent ran. `bot_relay.cancel` withdraws
// a queued delivery (claimed receipts only note `cancel_pending`), and
// `bot_relay.settle` finalizes a still-queued receipt as never sent; both run
// through the engine's shared bot_relay store. The relay doors stay off
// PRIVATE (upstream's Desktop calls them over ordinary connections, and
// server.py keeps them off the RPC reader alike) and Teams classification
// keeps members out entirely (`teams/actions.rs`: UnscopedProfile). The
// profile_method canonical gate still applies, as for every profile method.
// Divergences from upstream, kept honest: the roster file is
// `remote_roster.json` (upstream: `roster.json`), roster rows must supply
// handle (upstream derives a missing one), claimed envelopes are not
// replayed, and no sender stamp is re-qualified.

/// Upstream default `bot_mode.envelope_ttl_seconds`; Mercury reads no bot-mode config.
const BOT_ENVELOPE_TTL_SECONDS: f64 = 900.0;
/// How long a failed sender receipt stays listed (upstream `FAILED_VISIBLE_SECONDS`).
const BOT_FAILED_VISIBLE_SECONDS: f64 = 24.0 * 3600.0;

fn bot_handle_valid(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64
        && value.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn bot_delivery_id_valid(value: &str) -> bool {
    (32..=64).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Reply ids name one file under `replies/`; a single safe segment is enough
/// (upstream insists on 32 lowercase hex — Mercury envelope ids from
/// `bot_relay.deliver` already are, and seeded outbox mail may not be).
fn bot_reply_id_valid(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && !value.starts_with('.') && !value.contains("..")
        && !value.chars().any(|c| c == '/' || c == '\\' || c == '\0' || c.is_control())
}

/// Install root shared by every profile: the parent of `profiles/` when this
/// gateway's home is a named profile folder, else the home itself.
fn bot_relay_root(library_root: &Path) -> PathBuf {
    if library_root.parent().is_some_and(|parent| parent.file_name().is_some_and(|name| name == "profiles")) {
        library_root.parent().and_then(|parent| parent.parent()).map(Path::to_path_buf)
            .unwrap_or_else(|| library_root.to_path_buf())
    } else {
        library_root.to_path_buf()
    }
}

fn bot_relay_dirs(relay_root: &Path) -> Result<PathBuf> {
    let base = relay_root.join("bot_relay");
    for sub in ["outbox", "claimed", "replies"] {
        fs::create_dir_all(base.join(sub))?;
    }
    Ok(base)
}

fn bot_atomic_write_json(path: &Path, value: &Value) -> Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(path))?;
    serde_json::to_writer(file.as_file(), value)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn bot_read_json_file(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()
}

fn bot_mtime_epoch(path: &Path) -> f64 {
    path.metadata().and_then(|meta| meta.modified()).ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |dur| dur.as_secs_f64())
}

/// First settled reply stands (upstream `write_reply` idempotency). The file
/// format lives in the engine's shared bot_relay store.
fn bot_write_reply(base: &Path, envelope_id: &str, reply: &str, error: &str, reason: &str) -> Result<()> {
    if !bot_reply_id_valid(envelope_id) {
        anyhow::bail!("invalid envelope id: {envelope_id:?}");
    }
    hermes_engine::bot_relay::write_reply(base, envelope_id, reply, error, reason)
}

fn bot_normalize_roster_row(row: &Value) -> Option<Value> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::trim);
    let profile = text("profile")?;
    let connection_id = text("connection_id")?;
    let handle = text("handle").map(|value| value.trim_start_matches('@')).unwrap_or("");
    if !bot_handle_valid(profile) || !bot_handle_valid(handle) || !bot_handle_valid(connection_id) {
        return None;
    }
    let clipped = |key: &str, max: usize| text(key).unwrap_or("").chars().take(max).collect::<String>();
    let description = text("description").unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ")
        .chars().take(160).collect::<String>();
    let mut out = json!({"profile":profile,"handle":handle,"connection_id":connection_id,
        "connection_label":clipped("connection_label", 80),"title":clipped("title", 120),"description":description});
    if let Some(online) = row.get("online").and_then(Value::as_bool) {
        out["online"] = json!(online);
    }
    Some(out)
}

fn bot_sync_roster(relay_root: &Path, agents: &[Value]) -> Result<usize> {
    let base = bot_relay_dirs(relay_root)?;
    let mut by_key: std::collections::BTreeMap<(String, String), Value> = std::collections::BTreeMap::new();
    for row in agents.iter().filter_map(bot_normalize_roster_row) {
        let key = (row["connection_id"].as_str().unwrap_or_default().to_owned(),
            row["profile"].as_str().unwrap_or_default().to_owned());
        by_key.entry(key).or_insert(row);
    }
    let cleaned: Vec<Value> = by_key.into_values().collect();
    let count = cleaned.len();
    bot_atomic_write_json(&base.join("remote_roster.json"),
        &json!({"updated_at":chrono::Utc::now().timestamp(),"agents":cleaned}))?;
    Ok(count)
}

fn bot_drain_outbox(relay_root: &Path) -> Result<Vec<Value>> {
    let base = bot_relay_dirs(relay_root)?;
    let now = chrono::Utc::now().timestamp() as f64;
    let mut paths: Vec<PathBuf> = fs::read_dir(base.join("outbox"))?.flatten().map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json")).collect();
    paths.sort_by(|a, b| bot_mtime_epoch(a).partial_cmp(&bot_mtime_epoch(b)).unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.file_name().unwrap_or_default().cmp(b.file_name().unwrap_or_default())));
    let mut out = Vec::new();
    for path in paths {
        // TTL expiry mirrors `claim_pending_envelopes`: an unreadable envelope
        // falls through to the claim instead of expiring.
        if let Some(env) = bot_read_json_file(&path).filter(|value| value.is_object()) {
            let created = env["created_at"].as_f64().filter(|value| *value > 0.0)
                .unwrap_or_else(|| bot_mtime_epoch(&path));
            if now - created > BOT_ENVELOPE_TTL_SECONDS {
                let _ = bot_write_reply(&base, env["id"].as_str().unwrap_or(""), "", &format!(
                    "queued message to @{} on {} expired after {}s waiting for the Desktop to drain it — it was NOT delivered. Resend once the Desktop reconnects.",
                    env["target_handle"].as_str().unwrap_or("?"), env["target_connection"].as_str().unwrap_or("?"),
                    BOT_ENVELOPE_TTL_SECONDS as i64), "queued_expired");
                let _ = fs::remove_file(&path);
                continue;
            }
        }
        let Some(file_name) = path.file_name() else { continue };
        let claimed = base.join("claimed").join(file_name);
        // Atomic claim: upstream renames before parsing, so an unparseable
        // file lands in claimed/ and is dropped from this drain, never returned.
        if fs::rename(&path, &claimed).is_err() {
            continue;
        }
        if let Some(env) = bot_read_json_file(&claimed).filter(|value| value.is_object()) {
            out.push(env);
        }
    }
    Ok(out)
}

/// (name, home, is_default) for every local profile, default included.
fn bot_profiles(library: &Library) -> Result<Vec<(String, PathBuf, bool)>> {
    Ok(library.registry()?.profiles()?.into_iter().map(|profile| (profile.name, profile.path, profile.is_default)).collect())
}

fn bot_profile_handle(name: &str, names: &[String]) -> String {
    if name == "default" && !names.iter().any(|candidate| candidate == "hermes") {
        "hermes".to_owned()
    } else {
        name.to_owned()
    }
}

fn bot_resolve_profile<'a>(profiles: &'a [(String, PathBuf, bool)], requested: &str) -> Option<&'a (String, PathBuf, bool)> {
    let wanted = if requested.eq_ignore_ascii_case("hermes") && !profiles.iter().any(|profile| profile.0 == "hermes") {
        "default"
    } else {
        requested
    };
    profiles.iter().find(|profile| profile.0 == wanted)
        .or_else(|| profiles.iter().find(|profile| profile.0.eq_ignore_ascii_case(wanted)))
}

/// The sender stamp stripped and the body collapsed, as upstream `_preview` does.
fn bot_preview(message: &str) -> String {
    let text = match message.split_once("): ") {
        Some((head, body)) if head.starts_with("Message from ") => body,
        _ => message,
    };
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 140 {
        format!("{}…", collapsed.chars().take(139).collect::<String>())
    } else {
        collapsed
    }
}

/// Shape a stored receipt as the contract's `BotRelayDeliverResult` (the
/// `bot_relay.deliver`/`bot_relay.settle` answer): identity plus whatever
/// terminal fields the receipt carries. No admission exists in Mercury.
fn bot_delivery_result(receipt: &Value, home: &Path, id: &str) -> Value {
    let mut out = json!({"status":receipt["status"].as_str().unwrap_or(""),
        "delivery_id":id,"profile_home":home.to_string_lossy(),
        "session_id":receipt["session_id"].as_str().unwrap_or(""),
        "admission_id":receipt["admission_id"].clone(),
        "message":receipt["message"].as_str().unwrap_or("")});
    if receipt["refused"].as_bool() == Some(true) {
        out["refused"] = json!(true);
    }
    for key in ["reply", "error", "reason"] {
        if let Some(value) = receipt.get(key).filter(|value| !value.is_null()) {
            out[key] = value.clone();
        }
    }
    out
}

/// The `bot:<sender>` a cancel caller claims to be: `author_id` verbatim
/// (a bare profile name reads as its bot id), else `from_profile` with the
/// `hermes` default alias resolved as `bot_relay.deliver` resolves it.
fn bot_expected_author(params: &Value, profiles: &[(String, PathBuf, bool)]) -> std::result::Result<Option<String>, RpcError> {
    if let Some(author) = optional_string(params, "author_id")?.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(Some(author.strip_prefix("bot:").map_or_else(
            || format!("bot:{author}"), |sender| format!("bot:{sender}"))));
    }
    let from = optional_string(params, "from_profile")?.map(str::trim).filter(|value| !value.is_empty() && bot_handle_valid(value));
    Ok(from.map(|value| {
        let sender = if value.eq_ignore_ascii_case("hermes") && !profiles.iter().any(|resolved| resolved.0 == "hermes") {
            "default"
        } else {
            value
        };
        format!("bot:{sender}")
    }))
}

/// The delivery id both cancel and settle name (`id`, `delivery_id` alias),
/// validated like `bot_relay.deliver`'s.
fn bot_requested_delivery_id(params: &Value) -> std::result::Result<String, RpcError> {
    let id = [optional_string(params, "id")?, optional_string(params, "delivery_id")?]
        .into_iter().flatten().map(str::trim).find(|value| !value.is_empty())
        .ok_or_else(|| RpcError::new(4090, "invalid_params", "delivery id required"))?
        .to_owned();
    if !bot_delivery_id_valid(&id) {
        return Err(RpcError::new(4090, "invalid_params", "delivery id must be 32 to 64 lowercase hex characters"));
    }
    Ok(id)
}

/// `profile` on cancel/settle names the target home the receipt lives under
/// (upstream's authority selector); absent scopes the search install-wide.
fn bot_relay_scope(params: &Value, profiles: &[(String, PathBuf, bool)]) -> std::result::Result<Option<String>, RpcError> {
    match optional_string(params, "profile")?.map(str::trim).filter(|value| !value.is_empty()) {
        Some(requested) => bot_resolve_profile(profiles, requested)
            .map(|resolved| Some(resolved.0.clone()))
            .ok_or_else(|| RpcError::new(4092, "unknown_profile", format!("no profile '{requested}' on this gateway"))),
        None => Ok(None),
    }
}

fn bot_write_delivery(target_home: &Path, target_name: &str, target_handle: &str,
                      sender: Option<&str>, id: &str, message: &str, params: &Value) -> Result<()> {
    // Forwarded params ride verbatim (from_* stay attribution fields); the
    // profile is re-stamped with the resolved folder id. No author is minted
    // unless params carry one: Mercury derives no authenticated sender
    // identity for relay callers. The envelope+receipt format is shared with
    // the engine's message_agent tool via hermes_engine::bot_relay.
    hermes_engine::bot_relay::write_delivery(target_home, target_name, target_handle, sender, id, message, params)
}

fn bot_list_sender_deliveries(profiles: &[(String, PathBuf, bool)], sender: &str) -> Vec<Value> {
    let now = chrono::Utc::now().timestamp() as f64;
    let author_id = format!("bot:{sender}");
    let names: Vec<String> = profiles.iter().map(|profile| profile.0.clone()).collect();
    let mut rows = Vec::new();
    for (name, home, _) in profiles.iter().filter(|profile| profile.0 != sender) {
        let dir = home.join("runtime").join("bot_live_delivery");
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|ext| ext == "json") {
                continue;
            }
            let Some(record) = bot_read_json_file(&path).filter(|value| value.is_object()) else { continue };
            let status = record["status"].as_str().unwrap_or("");
            let failed = matches!(status, "failed" | "cancelled" | "ambiguous");
            if !failed && !matches!(status, "queued" | "claimed" | "canonical") {
                continue;
            }
            if record["author"].get("id").and_then(Value::as_str) != Some(author_id.as_str()) {
                continue;
            }
            let since = bot_mtime_epoch(&path);
            if failed && now - since > BOT_FAILED_VISIBLE_SECONDS {
                continue;
            }
            // Mercury keeps no admission store to join against, so a pending
            // receipt reads queued/claimed from its own status alone; the
            // upstream `waiting_on_you` state needs the target's live owner.
            let state = if failed { "failed" } else if status == "claimed" { "claimed" } else { "queued" };
            let mut row = json!({"delivery_id":path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default(),
                "target":name,"target_handle":bot_profile_handle(name, &names),"state":state,"since":since,
                "preview":bot_preview(record["message"].as_str().unwrap_or(""))});
            if failed {
                let reason = if status == "ambiguous" {
                    "unknown_outcome".to_owned()
                } else if status == "cancelled" {
                    record["reason"].as_str().filter(|value| !value.is_empty()).unwrap_or("cancelled").to_owned()
                } else {
                    record["reason"].as_str().filter(|value| !value.is_empty()).unwrap_or("unknown").to_owned()
                };
                row["reason"] = json!(reason);
                if let Some(error) = record["error"].as_str().filter(|value| !value.is_empty()) {
                    row["error"] = json!(error.chars().take(500).collect::<String>());
                }
            }
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| b["since"].as_f64().partial_cmp(&a["since"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    rows
}

/// Pin a profile's model where `profiles.list` and `profiles.describe` read it back:
/// the `model` key of its `desktop-preferences.json`, other keys preserved.
fn pin_profile_model(home: &Path, model: &str) -> Result<()> {
    use std::io::Write as _;
    let path = home.join("desktop-preferences.json");
    let mut prefs: Value = fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_else(|| json!({}));
    let fields = prefs.as_object_mut().ok_or_else(|| anyhow::anyhow!("Invalid desktop preferences"))?;
    fields.insert("model".to_owned(), json!(model));
    let mut file = tempfile::NamedTempFile::new_in(home)?;
    serde_json::to_writer_pretty(file.as_file(), &prefs)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// Delete every stored file for an asset; one canonical file per asset. Returns how many existed.
fn unlink_profile_assets(dir: &Path, asset: &str) -> Result<usize> {
    let mut removed = 0;
    for (ext, _) in PROFILE_ASSET_EXTS {
        let target = dir.join(format!("{asset}.{ext}"));
        if target.is_file() {
            fs::remove_file(&target)?;
            removed += 1;
        }
    }
    Ok(removed)
}

impl Shared {
    async fn model_catalog_options(&self, params: &Value, peer: &Peer) -> RpcResult {
        use futures_util::{StreamExt, stream};
        let member = peer.member.is_some();
        let refresh = params["refresh"].as_bool().unwrap_or(false);
        let current = self.profile_model();
        let default_model = current.config.model.clone();
        let current = provider_catalog::Entry { id: "current".into(), name: String::new(), config: current.config };
        let root = self.library.root().to_owned();
        let mut entries = vec![current];
        if peer.local_native && !member {
            entries.extend(blocking(move || provider_catalog::entries(&root)).await?);
        }
        let mut selected_group = None;
        let endpoint_ids: std::collections::HashSet<_> = entries.iter().map(|entry| entry.id.clone()).collect();
        if let Some(selected) = optional_string(params, "provider")? {
            if member && !matches!(selected, "" | "current") {
                return Err(RpcError::unsupported("Only the current provider is available"));
            }
            let route = self.select_model_provider(selected, peer.local_native && !member)?;
            selected_group = route.group;
            let is_current = selected.is_empty() || matches!(selected, "current" | "cpa-current")
                || selected.starts_with("cpa-current-") || selected == provider_label(&entries[0].config);
            let id = route.endpoint.as_ref().filter(|_| !is_current)
                .and_then(|endpoint| endpoint.id.as_deref()).unwrap_or("current");
            entries.retain(|entry| entry.id == id);
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(32);
        let selection = selected_group.as_deref();
        let endpoint_ids = &endpoint_ids;
        let mut providers: Vec<_> = stream::iter(entries.into_iter().enumerate()).map(|(index, entry)| async move {
            let config = entry.config;
            let current = entry.id == "current";
            let discovery = tokio::time::timeout_at(deadline, listed_models(config.clone(), refresh)).await;
            let (catalog, warning, authenticated) = match discovery {
                Ok(Ok(catalog)) => (Some(catalog), None, Some(true)),
                result => {
                    let error = match result {
                        Ok(Err(error)) => format!("{error:#}"),
                        Err(_) => "Model discovery timed out".into(),
                        Ok(Ok(_)) => unreachable!(),
                    };
                    let cached = config.clone();
                    let models = tokio::task::spawn_blocking(move || hermes_engine::models::cached_catalog(&cached)).await.ok().flatten();
                    let refused = ["HTTP 401", "HTTP 403"].iter().any(|status| error.contains(status));
                    (models, Some(error), refused.then_some(false))
                }
            };
            let listed: Vec<_> = catalog.as_ref().map_or_else(
                || (!config.model.is_empty()).then_some(config.model.as_str()).into_iter().collect(),
                |models| models.iter().filter(|model| match selection {
                    Some(group) => model.provider_groups.iter().any(|id| id == group),
                    None => !model.group_only,
                }).map(|model| model.id.as_str()).collect(),
            );
            let name = if member {
                "Current provider".into()
            } else if !entry.name.is_empty() && !config.contains_credential(&entry.name) {
                entry.name
            } else if config.kind == hermes_engine::ProviderKind::CliProxyApi {
                "CLIProxyAPI".into()
            } else {
                config.base_url.clone()
            };
            let mut validation = config.clone();
            if validation.model.is_empty() {
                validation.model = "catalog".into();
            }
            let validation = validation.validate_model_route(selection);
            let warning = warning.or_else(|| validation.as_ref().err().map(ToString::to_string));
            let warning = warning.map(|warning| if member { "Model discovery is unavailable".into() } else { warning });
            let authenticated = if validation.is_ok() { authenticated } else { Some(false) };
            let mut provider = json!({
                "slug":entry.id,"name":name,"total_models":listed.len(),"models":listed,
                "is_current":current,"api_url":(!member).then_some(&config.base_url),"authenticated":authenticated,"warning":warning,
            });
            if !member && config.kind == hermes_engine::ProviderKind::CliProxyApi {
                let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
                for model in catalog.iter().flatten() {
                    for group in &model.provider_groups {
                        groups.entry(group.as_str()).or_default().push(&model.id);
                    }
                }
                let slug = if current { "cpa-current" } else { &entry.id };
                provider["groups"] = json!(groups.into_iter().map(|(group, models)| {
                    let name = config.cliproxyapi.as_ref().map_or_else(
                        || hermes_engine::models::provider_group_label(group),
                        |settings| settings.group_label(group),
                    );
                    let alias = format!("{slug}-{group}");
                    let provider = if current || !endpoint_ids.contains(&alias) {
                        alias
                    } else {
                        format!("endpoint:{}:{group}", entry.id)
                    };
                    json!({"slug":group,"provider":provider,"name":name,"models":models})
                }).collect::<Vec<_>>());
                let details = catalog.into_iter().flatten().filter(|model| {
                    selection.is_none_or(|group| model.provider_groups.iter().any(|id| id == group))
                }).map(|model| model.for_provider_group(selection)).collect::<Vec<_>>();
                provider["model_details"] = json!(details);
            }
            (index, provider)
        }).buffer_unordered(8).collect().await;
        providers.sort_by_key(|(index, _)| *index);
        let mut aliases = std::collections::BTreeMap::<String, usize>::new();
        for (_, provider) in &providers {
            for group in provider["groups"].as_array().into_iter().flatten() {
                if let Some(alias) = group["provider"].as_str() {
                    *aliases.entry(alias.to_owned()).or_default() += 1;
                }
            }
        }
        for (_, provider) in &mut providers {
            let id = provider["slug"].as_str().unwrap_or_default().to_owned();
            if id == "current" {
                continue;
            }
            for group in provider["groups"].as_array_mut().into_iter().flatten() {
                if group["provider"].as_str().is_some_and(|alias| aliases.get(alias).copied().unwrap_or_default() > 1)
                    && let Some(group_id) = group["slug"].as_str()
                {
                    group["provider"] = json!(format!("endpoint:{id}:{group_id}"));
                }
            }
        }
        Ok(json!({"providers":providers.into_iter().map(|(_, provider)| provider).collect::<Vec<_>>(),
            "model":default_model,"provider":"current"}))
    }

    /// Best known verification evidence for a cwd/session (contract
    /// `verification.status`). Read-only: never runs checks. Mercury has no
    /// verification ledger, so evidence is the latest terminal run already
    /// recorded in the session transcript and edits are the checkpoint
    /// store's recorded writes; with checkpoints off, `changed_paths` is
    /// null (not checked) rather than an empty list. Read failures fail open
    /// to `unknown`, as upstream's handler does.
    async fn verification_status(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let sid = optional_string(params, "session_id")?
            .or(optional_string(params, "session_key")?)
            .map(str::trim)
            .filter(|sid| !sid.is_empty())
            .map(str::to_owned);
        let cwd = optional_string(params, "cwd")?
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from);
        // A member only ever sees evidence from sessions it may view.
        let sid = match (&sid, &peer.member) {
            (Some(sid), Some(actor)) => match self.library.session(sid) {
                Ok(summary) if self.member_views_session(actor, &summary) => Some(sid.clone()),
                _ => None,
            },
            _ => sid,
        };
        let mut live_turns: Option<Vec<hermes_engine::Turn>> = None;
        let mut live_cwd = None;
        if let Some(sid) = &sid
            && let Some(session) = self.sessions.lock().await.get(sid).cloned()
        {
            // Settings before view, matching `info`: nested guards in the
            // opposite order deadlock concurrent verification/info calls.
            live_cwd = lock(&session.settings).cwd.clone();
            let view = lock(&session.view);
            live_turns = Some(view.history.turns.clone());
        }
        let turns: Result<Option<Vec<hermes_engine::Turn>>, anyhow::Error> = match live_turns {
            Some(turns) => Ok(Some(turns)),
            None => {
                let library = self.library.clone();
                let history_sid = sid.clone();
                match blocking(move || -> anyhow::Result<Option<Vec<hermes_engine::Turn>>> {
                    let Some(sid) = &history_sid else { return Ok(None) };
                    let Ok(dir) = library.session_dir(sid) else { return Ok(None) };
                    Ok(Some(read_history(&dir)?.turns))
                })
                .await
                {
                    Ok(turns) => Ok(turns),
                    Err(error) => Err(anyhow::anyhow!("{error:?}")),
                }
            }
        };
        let workspace = match &sid {
            Some(sid) => self.library.workspace_for_session(sid).ok().flatten(),
            None => None,
        };
        let candidate = cwd
            .or(live_cwd)
            .or(workspace)
            .or(self.library.selected_project().ok().flatten().map(|project| project.path));
        let root = candidate.map(|path| path.canonicalize().unwrap_or(path));
        let profile_root = self.library.root().to_path_buf();
        blocking(move || Ok(verification_document(root, sid, turns, profile_root))).await
    }

    /// Live sessions prune must never delete: running, referenced, or watched
    /// ones. Detached-idle entries are evicted from the live table first (the
    /// `catalog.archive_inactive` precedent) unless this is a dry run. Returns
    /// the busy ids and how many entries were (or would be) evicted.
    async fn prune_busy_ids(&self, evict_idle: bool) -> (std::collections::HashSet<String>, usize) {
        let mut sessions = self.sessions.lock().await;
        let evictable = sessions.values().filter(|s| Arc::strong_count(s) == 1 && Self::detached_idle(s)).count();
        if evict_idle {
            sessions.retain(|_, s| Arc::strong_count(s) > 1 || !Self::detached_idle(s));
        }
        let busy = sessions.iter().filter(|(_, s)| {
            lock(&s.view).running || Arc::strong_count(s) > 1 || !lock(&s.peers).is_empty()
                || !Self::detached_idle(s)
        }).map(|(id, _)| id.clone()).collect();
        (busy, evictable)
    }

    /// Delete one stored session through the catalog path `session.delete`
    /// uses (archive first: the library deletes archived chats only).
    async fn prune_delete(self: &Arc<Self>, id: &str, peer: &Peer) -> std::result::Result<(), RpcError> {
        if self.library.session(id).is_ok_and(|summary| !summary.archived) {
            self.catalog_edit("catalog.session.set", &json!({"session_id":id,"archived":true}), peer).await?;
        }
        self.catalog_edit("catalog.session.delete", &json!({"session_id":id}), peer).await?;
        Ok(())
    }

    /// `session.prune`: delete stored sessions in exactly one upstream mode
    /// (`filters`, `never_active_days`, `ids`, or `empty`), never a live or
    /// running one. The PRIVATE gate in `profile_method` (the private local
    /// client) is Mercury's analogue of upstream's native-owner +
    /// `session:operator` check. `dry_run` is a Mercury extension upstream
    /// does not carry: it reports the counts without deleting.
    pub(super) async fn prune_sessions(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        fn days(value: Option<&Value>, field: &str) -> std::result::Result<f64, RpcError> {
            value.and_then(Value::as_f64).filter(|days| days.is_finite() && *days >= 0.0 && *days <= 365_000.0)
                .ok_or_else(|| RpcError::invalid(format!("{field} must be a nonnegative number of days")))
        }
        fn stamp(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
            chrono::DateTime::parse_from_rfc3339(value).ok().map(|time| time.with_timezone(&chrono::Utc))
        }
        if params.as_object().is_none_or(|object| object.keys().any(|key| !matches!(key.as_str(), "filters" | "never_active_days" | "ids" | "empty" | "dry_run"))) {
            return Err(RpcError::invalid("session.prune accepts only filters, never_active_days, ids, empty, or dry_run"));
        }
        let dry_run = match params.get("dry_run").filter(|value| !value.is_null()) {
            None => false,
            Some(value) => value.as_bool().ok_or_else(|| RpcError::invalid("dry_run must be a boolean"))?,
        };
        let present = |key: &str| params.get(key).filter(|value| !value.is_null());
        let (filters, never_active, ids, empty) = (present("filters"), present("never_active_days"), present("ids"), present("empty"));
        if empty.is_some_and(|value| value.as_bool().is_none()) {
            return Err(RpcError::invalid("empty must be a boolean"));
        }
        let modes = filters.is_some() as u32 + never_active.is_some() as u32 + ids.is_some() as u32
            + empty.is_some_and(|value| value.as_bool() == Some(true)) as u32;
        let ids_mode = ids.is_some();
        let never_active_mode = never_active.is_some();
        if modes != 1 {
            return Err(RpcError::invalid("session.prune requires exactly one of filters, never_active_days, ids, or empty"));
        }
        let (busy, evicted) = self.prune_busy_ids(!dry_run).await;
        let library = self.library.clone();
        let (summaries, active_id) = blocking(move || {
            // ArchiveFilter::All: the default Active view hides prune's targets.
            let summaries = library.list_sessions(&hermes_library::SessionQuery {
                archive: hermes_library::ArchiveFilter::All,
                ..Default::default()
            })?;
            let active = library.active_session()?.map(|summary| summary.id);
            Ok((summaries, active))
        }).await?;
        let live = |id: &str| busy.contains(id) || active_id.as_deref() == Some(id);
        // (candidates to delete, busy candidates skipped, named ids skipped)
        let (candidates, skipped, skipped_ids): (Vec<String>, usize, Vec<String>) = if let Some(ids) = ids {
            let named = ids.as_array().ok_or_else(|| RpcError::invalid("ids must be an array"))?;
            if named.len() > 500 || named.iter().any(|id| !id.as_str().is_some_and(|id| !id.is_empty())) {
                return Err(RpcError::invalid("ids must hold at most 500 nonempty session ids"));
            }
            let mut candidates = Vec::new();
            let mut skipped_ids = Vec::new();
            for id in named.iter().filter_map(Value::as_str) {
                if candidates.contains(&id.to_owned()) || skipped_ids.contains(&id.to_owned()) { continue; }
                if summaries.iter().any(|summary| summary.id == id) && !live(id) {
                    candidates.push(id.to_owned());
                } else {
                    skipped_ids.push(id.to_owned());
                }
            }
            (candidates, 0, skipped_ids)
        } else if let Some(filters) = filters {
            let filters = filters.as_object().ok_or_else(|| RpcError::invalid("filters must be an object"))?;
            if filters.keys().any(|key| key != "older_than_days") {
                return Err(RpcError::invalid("session.prune filters accepts only older_than_days in the Rust gateway"));
            }
            let cutoff = chrono::Utc::now() - chrono::Duration::seconds((days(filters.get("older_than_days"), "filters.older_than_days")? * 86_400.0) as i64);
            let matches = |summary: &hermes_library::SessionSummary| {
                summary.archived && !summary.pinned && active_id.as_deref() != Some(summary.id.as_str())
                    && stamp(summary.recency()).is_some_and(|time| time < cutoff)
            };
            let skipped = summaries.iter().filter(|summary| matches(summary) && busy.contains(&summary.id)).count();
            (summaries.iter().filter(|summary| matches(summary) && !busy.contains(&summary.id)).map(|summary| summary.id.clone()).collect(), skipped, Vec::new())
        } else if let Some(never_active) = never_active {
            let cutoff = chrono::Utc::now() - chrono::Duration::seconds((days(Some(never_active), "never_active_days")? * 86_400.0) as i64);
            let matches = |summary: &hermes_library::SessionSummary| {
                summary.last_active.is_none() && !summary.pinned && active_id.as_deref() != Some(summary.id.as_str())
                    && stamp(&summary.created_at).is_some_and(|time| time < cutoff)
            };
            let skipped = summaries.iter().filter(|summary| matches(summary) && busy.contains(&summary.id)).count();
            (summaries.iter().filter(|summary| matches(summary) && !busy.contains(&summary.id)).map(|summary| summary.id.clone()).collect(), skipped, Vec::new())
        } else {
            let matches = |summary: &hermes_library::SessionSummary| {
                summary.is_empty_draft() && !summary.pinned && active_id.as_deref() != Some(summary.id.as_str())
            };
            let skipped = summaries.iter().filter(|summary| matches(summary) && busy.contains(&summary.id)).count();
            (summaries.iter().filter(|summary| matches(summary) && !busy.contains(&summary.id)).map(|summary| summary.id.clone()).collect(), skipped, Vec::new())
        };
        if !dry_run {
            for id in &candidates {
                self.prune_delete(id, peer).await?;
            }
        }
        let deleted = candidates.len();
        let mode_result = if ids_mode {
            json!({"deleted":deleted,"skipped_ids":skipped_ids})
        } else if never_active_mode {
            json!({"deleted":deleted,"routing_deleted":evicted,"skipped":skipped})
        } else {
            json!({"deleted":deleted})
        };
        Ok(if dry_run {
            let mut result = mode_result;
            result["dry_run"] = json!(true);
            result
        } else {
            mode_result
        })
    }

    pub(super) async fn profile_method(self: &Arc<Self>, method: &str, params: &Value, peer: &Peer) -> RpcResult {
        let unknown = || RpcError::new(-32601, "method_not_found", format!("Method not implemented by the Rust gateway: {method}"));
        // Clients on any connection read -32601 as a missing method, so the name is checked before access.
        if !METHODS.contains(&method) {
            return Err(unknown());
        }
        // Stock Desktop probes readiness on its legacy connection before opening a chat.
        let startup_read = matches!(method, "onboarding.state" | "setup.runtime_check" | "setup.status");
        if !peer.canonical && !startup_read {
            return Err(RpcError::unsupported("A native session is required"));
        }
        // Writes need the private local client, like `cron.manage` changes. Upstream
        // `cron.status` and the observatory form of `cron.recover` only read admitted
        // work, so they stay open to any canonical peer; the boot scan settles runs.
        let changes = (method == "cron.manage" && params["action"].as_str().is_some_and(|action| action != "list"))
            || matches!(method, "cron.submit" | "cron.cancel")
            || (method == "cron.recover"
                && params.get("job_id").is_none_or(|value| value.is_null())
                && params.get("request_id").is_none_or(|value| value.is_null()));
        if !peer.local_native
            && (changes || PRIVATE.contains(&method))
            && !(peer.member.is_some() && matches!(method, "session.archive" | "session.delete" | "llm.oneshot"))
        {
            return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
        }
        let library = self.library.clone();
        match method {
            "session.search" => {
                use hermes_engine::history_search::{Query, Role};
                let text = required_string(params, "query")?.to_owned();
                let roles = match params.get("roles") {
                    None => vec![Role::User, Role::Assistant],
                    Some(Value::Array(values)) if !(1..=3).contains(&values.len()) => {
                        return Err(RpcError::invalid("roles must contain one to three entries"));
                    }
                    Some(Value::Array(values)) => values.iter().map(|value| match value.as_str() {
                        Some("user") => Ok(Role::User),
                        Some("assistant") => Ok(Role::Assistant),
                        Some("tool") => Ok(Role::Tool),
                        _ => Err(RpcError::invalid("roles must contain user, assistant, or tool")),
                    }).collect::<Result<Vec<_>, _>>()?,
                    Some(_) => return Err(RpcError::invalid("roles must be an array")),
                };
                let number = |name: &str, default: usize| -> Result<usize, RpcError> {
                    match params.get(name) {
                        None => Ok(default),
                        Some(value) => value.as_u64().and_then(|n| usize::try_from(n).ok())
                            .ok_or_else(|| RpcError::invalid(format!("{name} must be a nonnegative integer"))),
                    }
                };
                let query = Query { text, roles, limit: number("limit", 20)?, offset: number("offset", 0)? };
                query.validate().map_err(|error| RpcError::invalid(error.to_string()))?;
                let archive = match optional_string(params, "archive")? {
                    None | Some("active") => hermes_library::ArchiveFilter::Active,
                    Some("archived") => hermes_library::ArchiveFilter::Archived,
                    Some("all") => hermes_library::ArchiveFilter::All,
                    Some(_) => return Err(RpcError::invalid("archive must be active, archived, or all")),
                };
                let filter = hermes_library::SessionQuery {
                    project_id: optional_string(params, "project_id")?.map(str::to_owned),
                    archive,
                    ..Default::default()
                };
                let page = tokio::task::spawn_blocking(move || library.search_history(&filter, &query))
                    .await
                    .map_err(|_| RpcError::internal("History search failed"))?
                    .map_err(|error| {
                        if error.is::<hermes_library::UnknownSearchProject>() {
                            RpcError::invalid("Project is not in this profile")
                        } else {
                            RpcError::internal("History search failed")
                        }
                    })?;
                Ok(json!(page))
            }
            "session.search.rebuild" => {
                if params.as_object().is_none_or(|object| object.keys().any(|key| !matches!(key.as_str(), "profile" | "profile_id" | "ref"))) {
                    return Err(RpcError::invalid("Rebuild accepts only profile scope"));
                }
                let indexed_messages = tokio::task::spawn_blocking(move || library.rebuild_history_search())
                    .await
                    .map_err(|_| RpcError::internal("History search rebuild failed"))?
                    .map_err(|_| RpcError::internal("History search rebuild failed"))?;
                Ok(json!({"indexed_messages":indexed_messages}))
            }
            "session.archive" => {
                let id = optional_string(params, "session_id")?.or(optional_string(params, "session_key")?).ok_or_else(|| RpcError::invalid("session_id is required"))?;
                let archived = params["archived"].as_bool().unwrap_or(true);
                self.catalog_edit("catalog.session.set", &json!({"session_id":id,"archived":archived}), peer).await?;
                Ok(json!({"archived":archived,"session_key":id}))
            }
            "session.delete" => {
                let id = required_string(params, "session_id")?;
                // The library deletes only archived chats, so memory providers see both steps.
                if self.library.session(id).is_ok_and(|summary| !summary.archived) {
                    self.catalog_edit("catalog.session.set", &json!({"session_id":id,"archived":true}), peer).await?;
                }
                self.catalog_edit("catalog.session.delete", &json!({"session_id":id}), peer).await?;
                Ok(json!({"deleted":id}))
            }
            "session.prune" => self.prune_sessions(params, peer).await,
            "session.most_recent" => {
                let sessions = blocking(move || library.sessions(None)).await?;
                let latest = sessions.into_iter().filter(|s| !s.archived && s.bot.is_none() && peer.member.is_none_or(|actor| self.member_views_session(&actor, s))).max_by(|a, b| a.recency().cmp(b.recency()))
                    .ok_or_else(|| RpcError::new(4004, "not_found", "There are no conversations"))?;
                Ok(json!({"session_id":latest.id,"title":latest.title,"started_at":epoch(&latest.created_at),"source":"rust"}))
            }
            "session.compress" => self.compress_session(params, peer).await,
            "session.context.refresh" => self.refresh_session_context(params, peer).await,
            "session.usage" | "session.context_breakdown" => {
                let session = self.resolve(params).await?;
                let config = lock(&session.config).clone();
                let model = &config.model;
                let history = lock(&session.view).history.clone();
                let summarized = history.active_summary().map_or(0, |summary| summary.through);
                let summary = history.active_summary().map_or(0, |summary| tokens(summary.text.len()));
                let (mut messages, mut results) = (0, 0);
                for turn in &history.turns[summarized..] {
                    messages += tokens(turn.prompt.len() + turn.context.len());
                    for entry in &turn.entries {
                        match entry {
                            Entry::User { text } | Entry::Assistant { text, .. } => messages += tokens(text.len()),
                            Entry::Tool { result, .. } => results += tokens(result.len()),
                        }
                    }
                }
                let definitions = tokens(serde_json::to_string(&tools::tool_specs()).unwrap_or_default().len());
                let used = messages + results + summary + definitions;
                let window = hermes_engine::endpoint_window(&config);
                let percent = used * 100 / window.max(1);
                if method == "session.usage" {
                    // Each model response is saved as an assistant entry; a summary counts its compressions.
                    let calls = history.turns.iter().flat_map(|turn| &turn.entries).filter(|entry| matches!(entry, Entry::Assistant { .. })).count();
                    let compressions = history.active_summary().map_or(0, |summary| summary.compressions.max(1));
                    return Ok(json!({"model":model,"calls":calls,"compressions":compressions,
                        "context_used":used,"context_max":window,"context_percent":percent,"context_source":"estimate","context_estimated":true}));
                }
                let category = |id: &str, label: &str, color: &str, tokens: usize| json!({"id":id,"label":label,"color":color,"tokens":tokens});
                Ok(json!({"categories":[category("messages", "Messages", "blue", messages), category("tools", "Tool results", "green", results),
                    category("summary", "Summary", "purple", summary), category("definitions", "Tool definitions", "gray", definitions)],
                    "context_used":used,"context_max":window,"context_percent":percent,"estimated_total":used,"context_estimated":true,"context_source":"estimate","model":model}))
            }
            "profiles.list" => {
                // bot_mode_protocol: true — the engine injects the roster
                // protocol section + message_agent tool into canonical Bot
                // Chat sessions (gateway marks them at open; engine gate).
                let hosted = !self.mount.is_empty();
                let profiles = blocking(move || {
                    if hosted { Ok(vec![library.current_profile()]) } else { library.registry()?.profiles() }
                }).await?;
                Ok(json!({"profiles":profiles.iter().filter(|p| !p.is_bot && (peer.member.is_none() || p.name == self.profile_name)).map(|p| json!({"name":p.name,"path":p.path,"is_default":p.is_default,"model":p.model,"skill_count":p.skill_count})).collect::<Vec<_>>(),"bot_mode_protocol":true}))
            }
            "profiles.create" => {
                let name = required_string(params, "name")?.to_owned();
                let soul = optional_string(params, "soul")?.map(str::to_owned);
                let (profile, wrote) = blocking(move || {
                    let library = library.registry()?;
                    let profile = library.create_profile_with_soul(&name, soul.as_deref())?;
                    Ok((profile, soul.is_some()))
                }).await?;
                Ok(json!({"ok":true,"name":profile.name,"path":profile.path,"soul_written":wrote,"model_set":false,"mirrored":{},"warnings":[]}))
            }
            "profiles.describe" => {
                let requested = optional_string(params, "name")?;
                let hosted = !self.mount.is_empty();
                if hosted && requested.is_some_and(|name| name != self.profile_name && name != self.profile_id && name != "current") {
                    return Err(RpcError::new(4403, "permission_denied", "This authority describes its own profile"));
                }
                let name = if hosted { self.profile_name.clone() } else { requested.unwrap_or(&self.profile_name).to_owned() };
                blocking(move || {
                    let (home, model, soul) = if hosted {
                        let profile = library.current_profile();
                        (profile.path, profile.model, library.profile_soul("default")?)
                    } else {
                        let library = library.registry()?;
                        let home = library.profile_path(&name)?;
                        ensure!(home.is_dir(), "No such profile");
                        let model = library.profiles()?.into_iter().find(|p| p.name == name).map(|p| p.model).unwrap_or_default();
                        (home, model, library.profile_soul(&name)?)
                    };
                    let skills = skill_catalog::status(&home)?;
                    let settings = ProfileSettings::load(&home)?;
                    Ok(json!({"name":name,"soul":soul,"model":{"default":model},
                        "skills":skills.installed.iter().map(|id| json!({"name":id,"enabled":!skills.disabled.contains(id)})).collect::<Vec<_>>(),
                        "toolsets":toolsets(&settings)}))
                }).await
            }
            "profiles.get_asset" => {
                let asset = profile_asset(params)?;
                let (requested, hosted) = self.profile_asset_scope(params)?;
                blocking(move || {
                    let home = profile_asset_home(&library, hosted, &requested)?;
                    for (ext, mime) in PROFILE_ASSET_EXTS {
                        let target = home.join("assets").join(format!("{asset}.{ext}"));
                        if target.is_file() {
                            let blob = fs::read(&target)?;
                            let data = format!("data:{mime};base64,{}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &blob));
                            return Ok(json!({"found":true,"mime":mime,"size":blob.len(),"data":data}));
                        }
                    }
                    Ok(json!({"found":false}))
                }).await
            }
            "profiles.set_asset" => {
                let asset = profile_asset(params)?;
                let (requested, hosted) = self.profile_asset_scope(params)?;
                let stored = if profile_asset_clear(params) { None } else { Some(profile_asset_blob(params)?) };
                blocking(move || {
                    let home = profile_asset_home(&library, hosted, &requested)?;
                    let dir = home.join("assets");
                    let Some((blob, ext)) = stored else {
                        let removed = unlink_profile_assets(&dir, &asset)?;
                        return Ok(json!({"ok":true,"asset":asset,"size":0,"removed":removed}));
                    };
                    fs::create_dir_all(&dir)?;
                    unlink_profile_assets(&dir, &asset)?;
                    let tmp = dir.join(format!("{asset}.{ext}.tmp"));
                    fs::write(&tmp, &blob)?;
                    fs::rename(&tmp, dir.join(format!("{asset}.{ext}")))?;
                    Ok(json!({"ok":true,"asset":asset,"size":blob.len()}))
                }).await
            }
            // Editor save (upstream tui_gateway/methods_profiles.py `profiles.configure`):
            // `name` plus any subset of sections; sections are independent, `applied`
            // reports each one, and `ok` is their conjunction (true when none carried).
            "profiles.configure" => {
                let (requested, hosted) = self.profile_asset_scope(params)?;
                let soul = params.get("soul").and_then(Value::as_str).map(str::to_owned);
                let pin_model = params.get("model").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
                    .filter(|_| params.get("provider").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty()))
                    .map(str::to_owned);
                let cleaned = |key: &str| params.get(key).and_then(Value::as_array)
                    .map(|values| values.iter().filter_map(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
                        .map(str::to_owned).collect::<std::collections::BTreeSet<_>>());
                let (has_ui_meta, has_description) = (params.get("ui_meta").and_then(Value::as_object).is_some(),
                    params.get("description").and_then(Value::as_str).is_some());
                let (disabled_skills, enabled_toolsets, enabled_mcp_servers) =
                    (cleaned("disabled_skills"), cleaned("enabled_toolsets"), cleaned("enabled_mcp_servers"));
                blocking(move || {
                    let home = profile_asset_home(&library, hosted, &requested)?;
                    let mut applied = serde_json::Map::new();
                    // No local ui_meta or description store serves a reader, so those
                    // sections report not applied instead of landing in an unread file.
                    if has_ui_meta { applied.insert("ui_meta".to_owned(), json!(false)); }
                    if let Some(text) = &soul {
                        let saved = if hosted {
                            library.set_profile_soul("default", text, None)
                        } else {
                            library.registry().and_then(|registry| registry.set_profile_soul(&requested, text, None))
                        };
                        applied.insert("soul".to_owned(), json!(saved.is_ok()));
                    }
                    if has_description { applied.insert("description".to_owned(), json!(false)); }
                    if let Some(model) = &pin_model {
                        // No provider-name pin or expensive-model guard exists locally, so a
                        // pin writes the model alone and never asks for confirmation.
                        applied.insert("model".to_owned(), json!(pin_profile_model(&home, model).is_ok()));
                    }
                    if let Some(wanted) = &disabled_skills {
                        let landed = (|| -> Result<bool> {
                            for id in skill_catalog::status(&home)?.installed {
                                skill_catalog::enable(&home, &id, !wanted.contains(&id))?;
                            }
                            let now = skill_catalog::status(&home)?;
                            Ok(now.disabled.iter().filter(|id| now.installed.contains(*id)).collect::<std::collections::BTreeSet<_>>()
                                == wanted.iter().filter(|id| now.installed.contains(*id)).collect::<std::collections::BTreeSet<_>>())
                        })();
                        applied.insert("skills".to_owned(), json!(landed.unwrap_or(false)));
                    }
                    if let Some(wanted) = &enabled_toolsets {
                        let saved = (|| -> Result<()> {
                            let mut keys = std::collections::BTreeSet::new();
                            for name in wanted {
                                keys.insert(tool_setting_key(name)
                                    .ok_or_else(|| anyhow::anyhow!("Unknown toolset: {name}"))?);
                            }
                            let mut changes = serde_json::Map::new();
                            for key in ["file_tools", "terminal_tools", "skill_tools", "memory_tool", "clock_tools"] {
                                changes.insert(key.to_owned(), json!(keys.contains(key)));
                            }
                            ProfileSettings::update(&home, &changes)?;
                            Ok(())
                        })();
                        applied.insert("toolsets".to_owned(), json!(saved.is_ok()));
                    }
                    if let Some(wanted) = &enabled_mcp_servers {
                        let saved = (|| -> Result<()> {
                            // The local granularity is the profile-wide mcp_tools flag, as in
                            // tools.configure; a server this profile does not have applies nothing.
                            let mut known: std::collections::BTreeSet<String> = plugin_records(&home)?.iter()
                                .flat_map(|(plugin, _)| plugin.servers.iter().filter(|kind| *kind != "python").cloned()).collect();
                            if hermes_engine::connector::summary(&home)?.url != "" { known.insert("mcp".to_owned()); }
                            ensure!(wanted.iter().all(|name| known.contains(name)), "Unknown MCP server");
                            let mut changes = serde_json::Map::new();
                            changes.insert("mcp_tools".to_owned(), json!(!wanted.is_empty()));
                            ProfileSettings::update(&home, &changes)?;
                            Ok(())
                        })();
                        applied.insert("mcp_servers".to_owned(), json!(saved.is_ok()));
                    }
                    let ok = applied.values().all(|value| value.as_bool().unwrap_or(false));
                    Ok(json!({"ok":ok,"applied":applied}))
                }).await
            }
            "projects.list" => {
                let (mut projects, mut active) = blocking(move || Ok((library.projects()?, library.selected_project()?))).await?;
                if let Some(actor) = peer.member {
                    projects.retain(|project| self.member_views_project(&actor, &project.id));
                    active = active.filter(|project| projects.iter().any(|shown| shown.id == project.id));
                }
                Ok(json!({"projects":projects.iter().map(project).collect::<Vec<_>>(),"active_id":active.map(|p| p.id)}))
            }
            "projects.get" => {
                let id = required_string(params, "id")?.to_owned();
                let found = blocking(move || library.projects()).await?.into_iter().find(|p| p.id == id);
                found.map(|p| json!({"project":project(&p)})).ok_or_else(|| RpcError::new(4004, "not_found", "Project not found"))
            }
            "projects.create" => {
                let name = optional_string(params, "name")?.map(str::to_owned);
                let path = optional_string(params, "primary_path")?.or(params["folders"][0].as_str())
                    .ok_or_else(|| RpcError::invalid("A project folder is required"))?.to_owned();
                let select = params["use"].as_bool().unwrap_or(false);
                let created = blocking(move || {
                    library.create_project(Path::new(&path), name.as_deref().filter(|name| !name.trim().is_empty()), select)
                }).await?;
                Ok(json!({"project":project(&created)}))
            }
            "projects.update" => {
                let (id, name) = (required_string(params, "id")?.to_owned(), required_string(params, "name")?.to_owned());
                let renamed = blocking(move || library.rename_project(&id, &name)).await?;
                Ok(json!({"project":project(&renamed)}))
            }
            "projects.set_active" => {
                let id = optional_string(params, "id")?.map(str::to_owned);
                let selected = id.clone();
                blocking(move || library.select_project(selected.as_deref())).await?;
                Ok(json!({"active_id":id}))
            }
            "projects.for_cwd" => {
                let cwd = optional_string(params, "cwd")?.unwrap_or_default().to_owned();
                let folder = cwd.clone();
                let found = blocking(move || {
                    let folder = Path::new(&folder).canonicalize().unwrap_or_else(|_| folder.into());
                    Ok(library.projects()?.into_iter().filter(|p| folder.starts_with(&p.path)).max_by_key(|p| p.path.as_os_str().len()))
                }).await?;
                Ok(json!({"project":found.as_ref().map(project),"cwd":cwd}))
            }
            "projects.archive" => {
                let id = required_string(params, "id")?.to_owned();
                let restore = params["restore"].as_bool().unwrap_or(false);
                let known = blocking({ let library = library.clone(); move || library.projects() }).await?.iter().any(|p| p.id == id);
                if !known {
                    return Err(RpcError::new(4004, "not_found", "Project not found"));
                }
                let (mut projects, mut active) = blocking(move || {
                    let listed = library.set_project_archived(&id, !restore)?;
                    Ok((listed, library.selected_project()?))
                }).await?;
                if let Some(actor) = peer.member {
                    projects.retain(|project| self.member_views_project(&actor, &project.id));
                    active = active.filter(|project| projects.iter().any(|shown| shown.id == project.id));
                }
                Ok(json!({"projects":projects.iter().map(project).collect::<Vec<_>>(),"active_id":active.map(|p| p.id)}))
            }
            "projects.delete" => {
                let id = required_string(params, "id")?.to_owned();
                let known = blocking({ let library = library.clone(); move || library.projects() }).await?.iter().any(|p| p.id == id);
                if !known {
                    return Err(RpcError::new(4004, "not_found", "Project not found"));
                }
                let (mut projects, mut active) = blocking(move || {
                    let remaining = library.delete_project(&id)?;
                    Ok((remaining, library.selected_project()?))
                }).await?;
                if let Some(actor) = peer.member {
                    projects.retain(|project| self.member_views_project(&actor, &project.id));
                    active = active.filter(|project| projects.iter().any(|shown| shown.id == project.id));
                }
                Ok(json!({"projects":projects.iter().map(project).collect::<Vec<_>>(),"active_id":active.map(|p| p.id)}))
            }
            "projects.project_sessions" => {
                let project_id = optional_string(params, "project_id")?.or(optional_string(params, "id")?)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| RpcError::invalid("project_id required"))?.to_owned();
                let found = blocking({ let library = library.clone(); let project_id = project_id.clone(); move || Ok(library.projects()?.into_iter().find(|p| p.id == project_id)) }).await?;
                let Some(found) = found else { return Ok(json!({"project":null})); };
                let mut sessions = blocking(move || library.sessions(Some(&project_id))).await?;
                if let Some(actor) = peer.member {
                    sessions.retain(|session| self.member_views_session(&actor, session));
                }
                if let Some(limit) = params["session_limit"].as_u64().and_then(|n| usize::try_from(n).ok()) {
                    sessions.truncate(limit);
                }
                let rows: Vec<Value> = sessions.iter().map(|s| json!({"id":s.id,"title":s.title,"project_id":s.project_id,
                    "started_at":epoch(&s.created_at),"last_active":epoch(s.recency()),"archived":s.archived,"pinned":s.pinned})).collect();
                let session_count = sessions.len();
                let last_active = sessions.iter().map(|s| epoch(s.recency())).fold(0.0f64, f64::max);
                let session_ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
                Ok(json!({"project":{
                    "id":found.id,"label":found.name,"path":found.path,"color":null,"icon":null,
                    "isAuto":false,"isNoProject":false,"sessionCount":session_count,"lastActive":last_active,
                    "totalTokens":0,"totalCostUsd":0.0,
                    "repos":[{"id":found.id,"label":found.name,"path":found.path,"sessionCount":session_count,
                        "groups":[{"id":found.id,"label":found.name,"path":found.path,"isMain":true,"isKanban":false,"isGit":false,
                            "sessions":rows,"sessionCount":session_count}]}],
                    "previewSessions":[],"sessionIds":session_ids,"hasMore":null,"nextCursor":null
                }}))
            }
            "tools.list" | "toolsets.list" => {
                let settings = blocking(move || ProfileSettings::load(library.root())).await?;
                Ok(json!({"toolsets":toolsets(&settings)}))
            }
            "tools.show" => {
                let mut wanted = optional_string(params, "name")?;
                if wanted.is_none() { wanted = optional_string(params, "tool")?; }
                if wanted.is_none() { wanted = optional_string(params, "id")?; }
                let wanted = wanted.map(str::to_owned);
                let settings = blocking(move || ProfileSettings::load(library.root())).await?;
                tool_show(&settings, wanted.as_deref())
            }
            // Upstream tools.configure (tui_gateway/methods_tools.py): persist a
            // toolset / MCP enable-disable change; a live session_id is rebuilt.
            "tools.configure" => {
                let action = optional_string(params, "action")?.unwrap_or_default()
                    .trim().to_lowercase();
                if action != "enable" && action != "disable" {
                    return Err(RpcError::invalid(format!("unknown tools action: {action}")));
                }
                let enable = action == "enable";
                let names: Vec<String> = match params.get("names") {
                    Some(Value::Array(values)) => values.iter()
                        .map(|value| value.as_str()
                            .ok_or_else(|| RpcError::invalid("names must be strings"))
                            .map(|name| name.trim()))
                        .collect::<std::result::Result<Vec<_>, RpcError>>()?
                        .into_iter().filter(|name| !name.is_empty()).map(str::to_owned).collect(),
                    _ => return Err(RpcError::invalid("names must be an array")),
                };
                if names.is_empty() {
                    return Err(RpcError::invalid("names required"));
                }
                // profile is accepted for contract shape; this gateway serves one profile.
                let _ = optional_string(params, "profile")?;
                let session_id = optional_string(params, "session_id")?.map(str::to_owned);
                let live = match &session_id {
                    Some(id) => Some(self.sessions.lock().await.get(id).cloned()
                        .ok_or_else(|| RpcError::new(4004, "not_found", "Session not found"))?),
                    None => None,
                };
                // MCP targets are `server:tool`; the local granularity is the
                // profile-wide mcp_tools flag, with missing servers reported.
                let known_servers: std::collections::BTreeSet<String> =
                    if names.iter().any(|name| name.contains(':')) {
                        let root = library.root().to_owned();
                        let records = blocking(move || plugin_records(&root)).await?;
                        let mut servers: std::collections::BTreeSet<String> = records.iter()
                            .flat_map(|(plugin, _)| plugin.servers.iter().filter(|kind| *kind != "python"))
                            .cloned().collect();
                        let root = library.root().to_owned();
                        if blocking(move || hermes_engine::connector::summary(&root)).await?.url != "" {
                            servers.insert("mcp".to_owned());
                        }
                        servers
                    } else { std::collections::BTreeSet::new() };
                let mut changes = serde_json::Map::new();
                let mut changed: Vec<String> = Vec::new();
                let mut missing_servers: Vec<String> = Vec::new();
                for name in &names {
                    if let Some(server) = name.split(':').next().filter(|_| name.contains(':')) {
                        if known_servers.contains(server) {
                            changes.insert("mcp_tools".to_owned(), json!(enable));
                            changed.push(name.clone());
                        } else if !missing_servers.iter().any(|missing| missing == server) {
                            missing_servers.push(server.to_owned());
                        }
                        continue;
                    }
                    let Some(key) = tool_setting_key(name) else {
                        return Err(RpcError::invalid(format!("Unknown toolset: {name}")));
                    };
                    changes.insert(key.to_owned(), json!(enable));
                    changed.push(name.clone());
                }
                let root = library.root().to_owned();
                let updated = tokio::task::spawn_blocking(move || ProfileSettings::update(&root, &changes))
                    .await.map_err(|_| RpcError::internal("Tools update failed"))?
                    .map_err(|error| RpcError::invalid(error.to_string()))?;
                missing_servers.sort();
                let enabled_toolsets: Vec<Value> = toolsets(&updated).into_iter()
                    .filter(|toolset| toolset["enabled"].as_bool().unwrap_or(false))
                    .map(|toolset| toolset["name"].clone()).collect();
                let (reset, info) = match &live {
                    Some(session) => {
                        // A reset only holds once the saved prompt snapshot is
                        // cleared at an idle boundary; otherwise the engine
                        // would reuse the stale tool list on the next turn.
                        let view = lock(&session.view);
                        require_idle_context(&view)?;
                        drop(view);
                        session.writer.clear_prompt_snapshots().map_err(RpcError::internal)?;
                        (true, self.snapshot(session, peer, true)["info"].clone())
                    }
                    None => (false, Value::Null),
                };
                Ok(json!({"changed":changed,"enabled_toolsets":enabled_toolsets,"info":info,
                    "missing_servers":missing_servers,"reset":reset,"unknown":[]}))
            }
            "plugins.list" => {
                let installed = blocking(move || plugin_records(library.root())).await?;
                let inventory = self.plugins.inventory().await;
                Ok(json!({"plugins":installed.iter().map(|(plugin, provenance)| {
                    let live = inventory.iter().find(|status| status.id == plugin.name);
                    json!({"name":plugin.name,"version":plugin.version,"enabled":plugin.enabled,"key":plugin.name,
                        "commands":if provenance.state == plugins::ProvenanceState::Trusted { live.map_or(0, |status| status.commands.len()) } else { 0 },
                        "contributions":if provenance.state == plugins::ProvenanceState::Trusted {
                            live.map_or_else(Vec::new, |status| status.contribution_catalog())
                        } else { Vec::new() },
                        "error":provenance.reason.clone().or_else(|| live.and_then(|status| status.issue.clone())),
                        "source_pin":plugin.provenance.as_ref().map(|evidence| &evidence.source),
                        "provenance":provenance})
                }).collect::<Vec<_>>(),"toolsets":[],"portable_mcp_servers":installed.iter()
                    .filter(|(plugin, status)| plugin.enabled && status.state == plugins::ProvenanceState::Trusted)
                    .flat_map(|(plugin, _)| plugin.servers.iter()).filter(|kind| *kind != "python").collect::<Vec<_>>()}))
            }
            "mcp.servers.list" => {
                let mut servers = Vec::new();
                let root = library.root().to_owned();
                let summary = blocking(move || hermes_engine::connector::summary(&root)).await?;
                if !summary.url.is_empty() {
                    servers.push(json!({"name":"mcp","transport":"http","url":summary.url,"args":[],"env":[],"auth":if summary.has_token {"bearer"} else {"none"},"enabled":true,"source":"profile"}));
                }
                for (plugin, provenance) in blocking(move || plugin_records(library.root())).await? {
                    for server in plugin.servers.iter().filter(|kind| *kind != "python") {
                        let enabled = plugin.enabled && provenance.state == plugins::ProvenanceState::Trusted;
                        servers.push(json!({"name":server,"transport":"plugin","args":[],"env":[],"enabled":enabled,
                            "source":"plugin","plugin":plugin.name,"provenance":provenance}));
                    }
                }
                Ok(json!({"servers":servers}))
            }
            "model.options" => self.model_catalog_options(params, peer).await,
            // Bot Desktop (tui_gateway/methods_display.py): this profile's own screen.
            "display.status" => {
                let desktop = self.desktop();
                let private = peer.local_native;
                blocking(move || Ok(display_status(&desktop, private))).await
            }
            "display.start" => {
                let desktop = self.desktop();
                blocking(move || desktop.start(std::time::Duration::from_secs(30)).map(|_| display_status(&desktop, true))).await
            }
            "display.stop" => {
                let desktop = self.desktop();
                blocking(move || desktop.stop().map(|_| display_status(&desktop, true))).await
            }
            "display.thumbnail" => {
                let desktop = self.desktop();
                let jpeg = blocking(move || thumbnail(&desktop)).await?;
                Ok(match jpeg {
                    Some(bytes) => json!({"available":true,"mime":"image/jpeg","data":base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)}),
                    None => json!({"available":false}),
                })
            }
            "display.lease.acquire" => {
                let viewer = required_string(params, "viewer_id")?.to_owned();
                let reason = optional_string(params, "reason")?.unwrap_or("take over").to_owned();
                let home = library.root().to_owned();
                let lease = blocking(move || bot_desktop::lease::acquire(&home, &viewer, &reason)).await?;
                Ok(json!({"lease":bot_desktop::lease::public_view(&lease)}))
            }
            "display.lease.release" => {
                let viewer = optional_string(params, "viewer_id")?.unwrap_or_default().to_owned();
                let force = params["force"].as_bool().unwrap_or(false);
                let home = library.root().to_owned();
                let lease = blocking(move || bot_desktop::lease::release(&home, &viewer, force)).await?;
                Ok(json!({"lease":bot_desktop::lease::public_view(&lease)}))
            }
            // Installing needs root on the host, which the person grants there: the command to run.
            "display.install" => Ok(json!({"installed":bot_desktop::missing_binaries().is_empty() && bot_desktop::supported_host(),
                "supported":bot_desktop::supported_host(),"command":bot_desktop::install_command()})),
            // Nous free tier (tui_gateway/methods_free_tier.py): status is a pure local read.
            "free_tier.status" => {
                let install = self.free_tier_install();
                let private = peer.local_native;
                blocking(move || {
                    let mut status = FreeTier::local()?.status(install);
                    // Only the private profile client can complete an active browser challenge.
                    if !private {
                        status.challenge = None;
                    }
                    Ok(status.to_json())
                }).await
            }
            "free_tier.provision" => {
                let install = self.free_tier_install();
                let tier = FreeTier::local().map_err(RpcError::internal)?;
                let mut status = match tier.claim(install, true).await {
                    Ok(status) => status,
                    Err(error) => match error.downcast::<free_tier::Failure>() {
                        Ok(failure) => free_tier::Status { failure: Some(failure), ..tier.status(install) },
                        Err(error) => return Err(RpcError::internal(error)),
                    },
                };
                status.challenge = None;
                let full = status.to_json();
                let mut out = json!({"has_guest":status.has_guest,"enabled":status.enabled});
                for key in ["error", "error_code", "retryable", "retry_after"] {
                    if let Some(value) = full.get(key) { out[key] = value.clone(); }
                }
                Ok(out)
            }
            "free_tier.ack_notice" => Ok(json!({"acked": blocking(|| FreeTier::local()?.ack_notice()).await?})),
            "free_tier.challenge_result" => {
                let url = required_string(params, "url")?;
                let outcome = required_string(params, "outcome")?;
                let attempt = params.get("attempt").and_then(Value::as_u64).unwrap_or(0).min(u64::from(u32::MAX)) as u32;
                Ok(json!({"accepted": free_tier::record_challenge_outcome(url, attempt, outcome)}))
            }
            "onboarding.state" => Ok(json!({"run":false,"eligible":false})),
            "setup.status" => {
                let ready = self.provider().validate().is_ok();
                Ok(json!({"provider_configured":ready,"ready":ready,"profile":self.profile_name,"ok":true}))
            }
            "verification.status" => self.verification_status(params, peer).await,
            "setup.runtime_check" => {
                let provider = self.provider();
                Ok(match provider.validate() {
                    Ok(()) => json!({"ok":true,"model":provider.model,"source":"profile","profile":self.profile_name}),
                    Err(error) => json!({"ok":false,"error":error.to_string(),"error_code":"provider_unconfigured","profile":self.profile_name}),
                })
            },
            "config.get" => {
                let key = config_key(params)?;
                let member = peer.member.is_some();
                if key == "model" {
                    if member {
                        return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
                    }
                    return Ok(json!({"key":key,"value":self.provider().model}));
                }
                let root = library.root().to_owned();
                let settings = blocking(move || ProfileSettings::load(&root)).await?;
                let mut value = serde_json::to_value(settings).map_err(RpcError::internal)?;
                if key == "full" {
                    if member {
                        value = Value::Object(value.as_object().into_iter().flatten()
                            .filter(|(name, _)| MEMBER_CONFIG_KEYS.contains(&name.as_str()))
                            .map(|(name, field)| (name.clone(), field.clone())).collect());
                    }
                    return Ok(json!({"key":key,"value":value.clone(),"config":value}));
                }
                let top = key.split('.').next().unwrap_or_default();
                if member && !MEMBER_CONFIG_KEYS.contains(&top) {
                    return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
                }
                let resolved = match config_value(&value, &key).cloned() {
                    // Supported but unset fields are omitted from the serialized
                    // settings; their value is null, not an unknown key.
                    Some(value) => value,
                    None if !key.contains('.') && matches!(key.as_str(), "fallback_providers" | "delegation_fallback_providers") => Value::Null,
                    None => return Err(RpcError::invalid(format!("Unknown config key {key}"))),
                };
                Ok(json!({"key":key,"value":resolved}))
            }
            "config.set" => {
                let key = config_key(params)?;
                if key == "model" || key == "full" {
                    return Err(RpcError::invalid(format!("{key} cannot be set as a profile setting")));
                }
                let value = params.get("value").cloned()
                    .ok_or_else(|| RpcError::invalid("value is required"))?;
                // Edit inside the settings lock against freshly loaded values:
                // writing back a stale whole-map copy would drop sibling keys
                // another client saved in the meantime.
                let cleared = value.is_null();
                let root = library.root().to_owned();
                let key_for_update = key.clone();
                let updated = tokio::task::spawn_blocking(move || ProfileSettings::update_dotted(&root, &key_for_update, value))
                    .await.map_err(|_| RpcError::internal("Config update failed"))?
                    .map_err(|error| RpcError::invalid(error.to_string()))?;
                let serialized = serde_json::to_value(updated).map_err(RpcError::internal)?;
                let resolved = match config_value(&serialized, &key).cloned() {
                    Some(value) => value,
                    // Clearing a supported field saves while omitting it from
                    // the serialized settings (top-level fallbacks and nested
                    // skip-serialized leaves alike); update_dotted has already
                    // proven support, so acknowledge the clear with null.
                    None if cleared => Value::Null,
                    None => return Err(RpcError::internal("Updated config value is missing")),
                };
                Ok(json!({"key":key,"value":resolved}))
            }
            "config.show" => {
                let settings = blocking(move || ProfileSettings::load(library.root())).await?;
                let value = serde_json::to_value(settings).map_err(RpcError::internal)?;
                let member = peer.member.is_some();
                let rows = value.as_object().into_iter().flatten().filter(|(key, _)| !member || matches!(key.as_str(),
                    "memory_provider" | "checkpoints_enabled" | "redact_secrets" | "auto_archive" | "auto_archive_days"))
                    .map(|(key, value)| json!([key, value.as_str().map_or_else(|| value.to_string(), str::to_owned)])).collect::<Vec<_>>();
                Ok(json!({"sections":[{"title":"Profile","rows":rows}]}))
            }
            "llm.oneshot" => {
                let input = optional_string(params, "input")?.unwrap_or_default().to_owned();
                let instructions = optional_string(params, "instructions")?.unwrap_or("Answer the request.").to_owned();
                if input.is_empty() || input.len() + instructions.len() > 256 * 1024 {
                    return Err(RpcError::invalid("Enter up to 256 KiB of input"));
                }
                let _foreground = self.skill_foreground();
                let selection = self.profile_model();
                let route = hermes_engine::inference::ProviderRoute::new(selection.config, selection.group)
                    .with_native(self.provider_route());
                let (text, route) = hermes_engine::oneshot_on_route(route, &instructions, &input).await.map_err(RpcError::internal)?;
                if peer.member.is_some() {
                    Ok(json!({"text":text}))
                } else {
                    Ok(json!({"text":text,"route":route}))
                }
            }
            "cron.manage" => self.manage_cron(params).await,
            "cron.submit" => self.native_cron_submit(params).await,
            "cron.status" => self.native_cron_status(params).await,
            "cron.cancel" => self.native_cron_cancel(params).await,
            "cron.recover" => self.native_cron_recover(params).await,
            "rollback.list" | "rollback.diff" | "rollback.restore" | "rollback.session_diff" => {
                self.workspace_recovery(method, params, peer).await
            }
            "complete.path" => {
                let word = optional_string(params, "word")?.unwrap_or_default().to_owned();
                let base = match optional_string(params, "cwd")? {
                    Some(cwd) => PathBuf::from(cwd),
                    None => library.selected_project().map_err(RpcError::internal)?.map(|p| p.path).unwrap_or_else(|| library.root().to_owned()),
                };
                let items = blocking(move || Ok(complete_path(&base, &word))).await?;
                Ok(json!({"items":items}))
            }
            "command.complete" => self.command_complete(params, peer).await,
            "complete.slash" => self.complete_slash(params, peer).await,
            "command.resolve" => self.command_resolve(params, peer).await,
            "skill.curator.consolidate" => self.consolidate_skills(params).await,
            "skill.protect" | "skill.review.approve" | "skill.review.get" | "skill.review.list" | "skill.review.reject"
            | "skill.curator.configure" | "skill.curator.pause" | "skill.curator.pin" | "skill.curator.restore"
            | "skill.curator.resume" | "skill.curator.status" | "skill.learning.graph" => {
                self.skill_review(method, params).await
            }
            "skills.reload" => {
                let status = blocking(move || skill_catalog::status(library.root())).await?;
                // Skills are read for every turn, so there is nothing cached to drop.
                Ok(json!({"output":format!("{} skills installed", status.installed.len()),"result":{"added":[],"removed":[],"total":status.installed.len()}}))
            }
            "reload.env" => {
                // Contract ReloadEnvParams: only session_id/profile, both optional.
                // This gateway serves one profile, so both simply scope the call.
                if params.as_object().is_none_or(|object| object.keys().any(|key| !matches!(key.as_str(), "session_id" | "profile"))) {
                    return Err(RpcError::invalid("reload.env accepts only session_id and profile"));
                }
                let _session_id = optional_string(params, "session_id")?;
                let _profile = optional_string(params, "profile")?;
                let root = library.root().to_owned();
                let updated = blocking(move || Ok(reload_dotenv(&root))).await?;
                Ok(json!({"updated":updated}))
            }
            "reload.mcp" => Ok(json!({"status":"reloaded","message":"MCP servers are connected for each turn"})),
            "spawn_tree.save" => {
                // Contract SpawnTreeSaveParams: a nonempty subagents list plus
                // optional session metadata, persisted exactly as upstream writes it.
                let _profile = optional_string(params, "profile")?;
                let session_id = optional_string(params, "session_id")?
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned();
                let subagents = match params.get("subagents") {
                    Some(value @ Value::Array(items)) if !items.is_empty() => value.clone(),
                    _ => return Err(RpcError::invalid("subagents list required")),
                };
                let started_at = spawn_tree_number(params, "started_at")?.filter(|value| *value != 0.0);
                let finished_at = spawn_tree_number(params, "finished_at")?
                    .filter(|value| *value != 0.0)
                    .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
                let label = optional_string(params, "label")?.unwrap_or_default().to_owned();
                let root = library.root().join("spawn-trees");
                blocking(move || {
                    save_spawn_tree(&root, &session_id, subagents, started_at, finished_at, &label)
                })
                .await
            }
            "spawn_tree.list" => {
                let _profile = optional_string(params, "profile")?;
                let session_id = optional_string(params, "session_id")?
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned();
                let cross_session = params["cross_session"].as_bool().unwrap_or(false);
                let limit = spawn_tree_limit(params)?;
                let root = library.root().join("spawn-trees");
                let listed = blocking(move || Ok(list_spawn_trees(&root, &session_id, cross_session, limit))).await?;
                // Members only ever see snapshots of sessions they may view:
                // a cross-session list must not leak other chats' subagent
                // goals through their saved trees.
                if let Some(actor) = &peer.member
                    && let Some(entries) = listed["entries"].as_array()
                {
                    let visible: Vec<Value> = entries
                        .iter()
                        .filter(|entry| {
                            entry["session_id"].as_str().is_some_and(|sid| {
                                self.library
                                    .session(sid)
                                    .is_ok_and(|summary| self.member_views_session(actor, &summary))
                            })
                        })
                        .cloned()
                        .collect();
                    return Ok(json!({"entries": visible}));
                }
                Ok(listed)
            }
            "spawn_tree.load" => {
                let _profile = optional_string(params, "profile")?;
                let path = optional_string(params, "path")?
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| RpcError::invalid("path required"))?
                    .to_owned();
                let root = library.root().join("spawn-trees");
                let payload = tokio::task::spawn_blocking(move || load_spawn_tree(&root, &path))
                    .await
                    .map_err(|_| RpcError::internal("spawn_tree.load failed"))??;
                if let Some(actor) = &peer.member {
                    let viewable = payload["session_id"].as_str().is_some_and(|sid| {
                        self.library
                            .session(sid)
                            .is_ok_and(|summary| self.member_views_session(actor, &summary))
                    });
                    if !viewable {
                        return Err(teams::denied());
                    }
                }
                Ok(payload)
            }
            "agents.list" => {
                let live: Vec<_> = self.sessions.lock().await.values().cloned().collect();
                let mut rows = Vec::new();
                for session in live {
                    for row in session.processes.list().await.map_err(RpcError::internal)? {
                        // A terminal from an earlier start reports no uptime: null, not "just started".
                        rows.push(json!({"session_id":row["session_id"],"command":row["command"],"status":row["status"],"uptime":row["uptime"]}));
                    }
                }
                Ok(json!({"processes":rows}))
            }
            "insights.get" => {
                let days = params["days"].as_u64().unwrap_or(30).clamp(1, 3650);
                blocking(move || insights_counts(&library, days)
                    .map(|(sessions, messages)| json!({"days":days,"sessions":sessions,"messages":messages}))).await
            }
            "usage.bars" => {
                // Contract ProfileParams: this gateway serves its own profile
                // library, as insights.get does. `days` mirrors insights.get.
                let _profile = optional_string(params, "profile")?;
                let days = params["days"].as_u64().unwrap_or(30).clamp(1, 3650);
                match blocking(move || insights_counts(&library, days)).await {
                    Ok((sessions, messages)) => Ok(usage_bars_model(sessions, messages)),
                    // Fail-open to unavailable, like upstream _billing_view.
                    Err(_) => Ok(json!({"ok":true,"available":false})),
                }
            }
            "i18n.languages" => Ok(json!({"languages":LANGUAGES.iter().map(|(id, name)| json!({"id":id,"endonym":name,"rtl":false,"source":"bundled","surfaces":["desktop"]})).collect::<Vec<_>>()})),
            "system.battery" => Ok(blocking(|| Ok(battery())).await?.unwrap_or_else(|| json!({"available":false}))),
            // Bot-relay doors: see the bot_relay helpers above for the subset
            // contract. None is PRIVATE-listed, so a canonical non-local peer
            // (the Desktop socket upstream serves) may call them all.
            "bot_relay.roster.sync" => {
                let agents = match params.get("agents") {
                    Some(Value::Array(rows)) => rows.clone(),
                    _ => Vec::new(),
                };
                let root = bot_relay_root(library.root());
                let count = blocking(move || bot_sync_roster(&root, &agents)).await?;
                Ok(json!({"count":count}))
            }
            "bot_relay.outbox.drain" => {
                let root = bot_relay_root(library.root());
                let envelopes = blocking(move || bot_drain_outbox(&root)).await?;
                Ok(json!({"envelopes":envelopes}))
            }
            "bot_relay.reply" => {
                let id = optional_string(params, "id")?.map(str::trim).filter(|value| !value.is_empty())
                    .ok_or_else(|| RpcError::new(4093, "invalid_params", "id required"))?.to_owned();
                if !bot_reply_id_valid(&id) {
                    return Err(RpcError::new(4094, "invalid_params", format!("invalid envelope id: {id:?}")));
                }
                let reply = optional_string(params, "reply")?.unwrap_or("").to_owned();
                let error = optional_string(params, "error")?.unwrap_or("").to_owned();
                let reason = optional_string(params, "reason")?.unwrap_or("").to_owned();
                let root = bot_relay_root(library.root());
                blocking(move || bot_relay_dirs(&root).and_then(|base| bot_write_reply(&base, &id, &reply, &error, &reason))).await?;
                Ok(json!({"ok":true}))
            }
            "bot_relay.deliver" => {
                let id = optional_string(params, "id")?.unwrap_or("").to_owned();
                if !bot_delivery_id_valid(&id) {
                    return Err(RpcError::new(4090, "invalid_params", "delivery id must be 32 to 64 lowercase hex characters"));
                }
                let profile = optional_string(params, "profile")?.unwrap_or("").to_owned();
                if !bot_handle_valid(&profile) {
                    return Err(RpcError::new(4090, "invalid_params", "invalid profile"));
                }
                let message = params["message"].as_str()
                    .ok_or_else(|| RpcError::new(4090, "invalid_params", "message must be a string"))?.to_owned();
                let from_profile = optional_string(params, "from_profile")?.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned);
                let profiles = blocking(move || bot_profiles(&library)).await?;
                let Some((target_name, target_home, _)) = bot_resolve_profile(&profiles, &profile)
                    .map(|resolved| (resolved.0.clone(), resolved.1.clone(), resolved.2)) else {
                    return Err(RpcError::new(4092, "unknown_profile", format!("no profile '{profile}' on this gateway")));
                };
                let names: Vec<String> = profiles.iter().map(|resolved| resolved.0.clone()).collect();
                let target_handle = bot_profile_handle(&target_name, &names);
                // Sender attribution for the receipt author: a valid from_profile,
                // with "hermes" reading as that connection's default (unless a real
                // local "hermes" profile holds the handle, as upstream).
                let sender = from_profile.as_deref().filter(|value| bot_handle_valid(value)).map(|value| {
                    if value.eq_ignore_ascii_case("hermes") && !profiles.iter().any(|resolved| resolved.0 == "hermes") {
                        "default".to_owned()
                    } else {
                        value.to_owned()
                    }
                });
                let params = params.clone();
                let write_id = id.clone();
                let write_message = message.clone();
                let profile_home = target_home.to_string_lossy().into_owned();
                let receipt_home = target_home.clone();
                blocking(move || bot_write_delivery(&target_home, &target_name, &target_handle,
                    sender.as_deref(), &write_id, &write_message, &params)).await?;
                // Idempotent redelivery: a retry of an existing delivery
                // answers with its current receipt, never a fresh queued one.
                if let Ok(text) = std::fs::read_to_string(
                    receipt_home.join("runtime").join("bot_live_delivery").join(format!("{id}.json")),
                ) && let Ok(receipt) = serde_json::from_str::<Value>(&text)
                    && receipt["status"].as_str() != Some("queued")
                {
                    return Ok(bot_delivery_result(&receipt, &receipt_home, &id));
                }
                // Contract BotRelayDeliverResult.session_id is a required string;
                // "" is upstream's discovered no-Bot-Chat-yet spelling here (no
                // admission exists in Mercury, and none is claimed).
                Ok(json!({"status":"queued","delivery_id":id,"profile_home":profile_home,
                    "session_id":"","admission_id":Value::Null,"message":message}))
            }
            "bot_relay.cancel" => {
                // Own-only (upstream `session_bot_cancel.py`): the caller proves
                // `bot:<sender>` via author_id/from_profile and it must match the
                // receipt author. Queued cancels and withdraws the envelope,
                // claimed notes cancel_pending, terminal answers finished.
                let id = bot_requested_delivery_id(params)?;
                let root = bot_relay_root(library.root());
                let profiles = blocking(move || bot_profiles(&library)).await?;
                let scope = bot_relay_scope(params, &profiles)?;
                let expected = bot_expected_author(params, &profiles)?;
                let write_id = id.clone();
                let outcome = blocking(move || Ok(hermes_engine::bot_relay::cancel_delivery(
                    &root, &write_id, expected.as_deref(), scope.as_deref()))).await?;
                match outcome {
                    Ok(outcome) => {
                        let status = match outcome.verdict {
                            hermes_engine::bot_relay::CancelVerdict::Cancelled => "cancelled",
                            hermes_engine::bot_relay::CancelVerdict::Stopping => "stopping",
                            hermes_engine::bot_relay::CancelVerdict::Finished => "finished",
                        };
                        Ok(json!({"delivery_id":id,"status":status,"receipt_status":outcome.receipt_status}))
                    }
                    Err(hermes_engine::bot_relay::CancelFailure::NotFound) => {
                        Err(RpcError::new(4094, "not_found", format!("no delivery '{id}' on this gateway")))
                    }
                    Err(hermes_engine::bot_relay::CancelFailure::NotOwned) => {
                        Err(RpcError::new(4091, "permission_denied", format!("delivery {id} is not yours to cancel")))
                    }
                    Err(hermes_engine::bot_relay::CancelFailure::Write(error)) => {
                        Err(RpcError::internal(anyhow::anyhow!(error)))
                    }
                }
            }
            "bot_relay.settle" => {
                // Finalize a still-queued delivery as never sent (upstream
                // `session_bot.py:settle` subset): receipt failed with the
                // reason (default runtime_coordination_required), envelope
                // withdrawn, answered in the deliver receipt shape. Any other
                // receipt state answers unchanged; unknown ids refuse.
                let id = bot_requested_delivery_id(params)?;
                let reason = optional_string(params, "reason")?.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned);
                let root = bot_relay_root(library.root());
                let profiles = blocking(move || bot_profiles(&library)).await?;
                let scope = bot_relay_scope(params, &profiles)?;
                let write_id = id.clone();
                let settled = blocking(move || Ok(hermes_engine::bot_relay::settle_delivery(
                    &root, &write_id, reason.as_deref(), scope.as_deref()))).await?;
                match settled {
                    Some(Ok(outcome)) => Ok(bot_delivery_result(&outcome.receipt, &outcome.home, &id)),
                    Some(Err(error)) => Err(RpcError::internal(anyhow::anyhow!(error))),
                    None => Err(RpcError::new(4094, "not_found", format!("no delivery '{id}' on this gateway"))),
                }
            }
            "bot_delivery.list" => {
                let requested = optional_string(params, "profile")?.map(str::trim).filter(|value| !value.is_empty())
                    .unwrap_or("default").to_owned();
                let profiles = blocking(move || bot_profiles(&library)).await?;
                let Some(sender) = bot_resolve_profile(&profiles, &requested).map(|resolved| resolved.0.clone()) else {
                    return Err(RpcError::new(4092, "unknown_profile", format!("no profile '{requested}' on this gateway")));
                };
                let snapshot = profiles.clone();
                let listed_sender = sender.clone();
                let deliveries = blocking(move || Ok(bot_list_sender_deliveries(&snapshot, &listed_sender))).await?;
                Ok(json!({"sender":sender,"deliveries":deliveries}))
            }
            _ => Err(unknown()),
        }
    }

    async fn refresh_session_context(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let _catalog_order = self.catalog_edits.lock().await;
        let _admissions = lock(&self.admissions);
        let summary = lock(&session.summary);
        if summary.archived {
            return Err(RpcError::new(4001, "session_archived", "Restore the conversation before refreshing its context"));
        }
        let view = lock(&session.view);
        require_idle_context(&view)?;
        let cleared = session.writer.clear_prompt_snapshots().map_err(RpcError::internal)?;
        Ok(json!({"status":"refresh_pending","session_id":summary.id,"cleared":cleared}))
    }

    async fn compress_session(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let _foreground = self.skill_foreground();
        let mut engine = session.engine.try_lock().map_err(|_| RpcError::new(4001, "session_busy", "Wait for the current response"))?;
        let (revision, generation) = {
            let view = lock(&session.view);
            view.authority.route.require_unhosted_maintenance()?;
            require_idle_context(&view)?;
            (view.revision, view.generation)
        };
        let config = lock(&session.config).clone();
        let before = engine.history().turns.len();
        let mut history = engine.history().clone();
        // Compaction runs on the chat's own provider route and `x-opencode-session`, not a
        // generic Chat Completions fallback with a new identity. Only the route travels:
        // temperature and output limits stay the summarizer's own.
        let mut options = hermes_engine::models::GenerationOptions::default();
        {
            let settings = lock(&session.settings);
            options.provider_group.clone_from(&settings.generation_options.provider_group);
            options.fill_native_route(&settings.generation_options.native_route());
        }
        options.session_id = engine.opencode_session_id();
        let changed = hermes_engine::compress_history_with_options(
            &mut history, config, self.library.root(), &session.dir, options,
        ).await.map_err(RpcError::internal)?;
        if changed {
            let _catalog_order = self.catalog_edits.lock().await;
            let _admissions = lock(&self.admissions);
            let refresh_prompt = peer.local_native && !lock(&session.summary).archived;
            let mut view = lock(&session.view);
            require_idle_context(&view)?;
            if view.revision != revision || view.generation != generation || view.history.turns != history.turns {
                return Err(RpcError::fenced("session_busy", "The conversation changed while it was being summarized", &view));
            }
            if refresh_prompt {
                let authority = serde_json::to_value(&view.authority).map_err(RpcError::internal)?;
                session.writer.commit_refreshing_prompt(Some(&history), &authority).map_err(RpcError::internal)?;
            } else {
                view.authority.persist(&session.writer, Some(&history)).map_err(RpcError::internal)?;
            }
            engine.accept_committed_history(history.clone());
            view.history = history.clone();
            view.revision += 1;
        }
        let through = history.active_summary().map_or(0, |summary| summary.through);
        Ok(json!({"status":if changed {"compressed"} else {"noop"},"compressed":changed,"removed":0,"before_messages":before,"after_messages":before - through,
            "summary":{"noop":!changed,"headline":if changed {format!("Summarized {through} earlier messages")} else {"Nothing to summarize".into()}}}))
    }

    /// Upstream `cron.submit` admits one firing of a named job under a caller-chosen
    /// `request_id` (idempotent per identity, like `cron.trigger`). Without a
    /// `request_id`, draft fields create a job, validated exactly like a
    /// `cron.manage` create and returned in its row shape.
    async fn native_cron_submit(self: &Arc<Self>, params: &Value) -> RpcResult {
        if let Some(request_id) = optional_string(params, "request_id")? {
            let job_id = optional_string(params, "job_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("job_id is required"))?.to_owned();
            // The store caps trigger identities at 200 bytes; refuse here
            // as invalid_params instead of passing the caller's identity
            // through to fail as an internal error.
            if request_id.is_empty() || request_id.len() > 200 {
                return Err(RpcError::invalid("request_id must be between 1 and 200 bytes"));
            }
            if let Some(extra) = params.get("extra_prompt")
                && !extra.is_null() && extra.as_str().is_none()
            {
                return Err(RpcError::invalid("extra_prompt must be a string"));
            }
            let extra_prompt = params["extra_prompt"].as_str().map(str::to_owned);
            let request_id = request_id.to_owned();
            let claim = {
                let _admissions = lock(&self.admissions);
                self.require_admission()?;
                self.scheduler.claim_gateway_now_with_extra(&job_id, &request_id, chrono::Utc::now(), extra_prompt.as_deref()).map_err(cron_rpc_error)?
            };
            self.scheduler_notify.notify_one();
            let run = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let run = self.scheduler.runs(&job_id)?.into_iter()
                        .find(|run| run.id == claim.run.id).context("Run no longer exists")?;
                    if run.gateway_session.is_some() || !run.status.live() {
                        return Ok::<_, anyhow::Error>(run);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.map_err(|_| RpcError::internal("Scheduler has not bound this run yet; retry with the same request_id"))?
                .map_err(cron_rpc_error)?;
            return Ok(json!({"session_id":run.gateway_session,"admission_id":run.id,"run_id":run.id,
                "job_id":job_id,"request_id":request_id,"status":cron_run_status(&run),"job":cron_job_row(&claim.job)}));
        }
        if params.get("prompt").is_none() && params.get("schedule").is_none() && params.get("name").is_none() {
            return Err(RpcError::invalid("job_id and request_id are required to admit a firing, or prompt/schedule to create a job"));
        }
        let deliver = optional_string(params, "deliver")?.unwrap_or("local").to_owned();
        if let Some(route) = deliver.strip_prefix("channel:")
            && !self.messaging.authorized_route(route).map_err(RpcError::internal)?
        {
            return Err(RpcError::invalid("Choose a route on this profile's messaging gateway"));
        }
        let repeat = match &params["repeat"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("repeat must be a whole number of runs up to 4294967295"))?),
        };
        let grace_minutes = match &params["grace_minutes"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("grace_minutes must be a whole number"))?),
        };
        let flag = |name: &str| -> std::result::Result<Option<bool>, RpcError> {
            match &params[name] {
                Value::Null => Ok(None),
                Value::Bool(value) => Ok(Some(*value)),
                _ => Err(RpcError::invalid(format!("{name} must be a boolean"))),
            }
        };
        let draft = cron::Draft {
            deliver,
            name: optional_string(params, "name")?.unwrap_or_default().to_owned(),
            prompt: optional_string(params, "prompt")?.unwrap_or_default().to_owned(),
            schedule: optional_string(params, "schedule")?.unwrap_or("0 9 * * *").to_owned(),
            timezone: optional_string(params, "timezone")?.unwrap_or("UTC").to_owned(),
            workdir: optional_string(params, "workdir")?.map(PathBuf::from),
            model: optional_string(params, "model")?.map(str::to_owned),
            provider: optional_string(params, "provider")?.map(str::to_owned),
            repeat,
            grace_minutes,
            catch_up: flag("catch_up")?,
            paused: flag("paused")?.unwrap_or(false),
            script: optional_string(params, "script")?.unwrap_or_default().to_owned(),
            no_agent: flag("no_agent")?.unwrap_or(false),
            monitor: optional_string(params, "monitor")?.unwrap_or_default().to_owned(),
        };
        let store = self.scheduler.clone();
        let job = blocking(move || store.create(draft, chrono::Utc::now())).await?;
        self.scheduler_notify.notify_one();
        Ok(json!({"job_id":job.id,"id":job.id,"job":cron_job_row(&job)}))
    }

    /// Upstream `cron.status` observes one admission (`session_id` + `admission_id`,
    /// here the run id); a bare `job_id` observes the job and its recent runs.
    async fn native_cron_status(self: &Arc<Self>, params: &Value) -> RpcResult {
        let admission_id = optional_string(params, "admission_id")?;
        let session_id = optional_string(params, "session_id")?;
        if admission_id.is_some() || session_id.is_some() {
            let admission_id = admission_id.ok_or_else(|| RpcError::invalid("admission_id is required"))?.to_owned();
            let session_id = session_id.ok_or_else(|| RpcError::invalid("session_id is required"))?.to_owned();
            let store = self.scheduler.clone();
            let found = tokio::task::spawn_blocking(move || cron_admission(&store, &admission_id))
                .await.map_err(|_| RpcError::internal("Cron status failed"))?.map_err(cron_rpc_error)?;
            let Some((run, job)) = found else {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            };
            if run.gateway_session.as_deref() != Some(session_id.as_str()) {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            }
            return Ok(cron_status_shape(&run, job.as_ref()));
        }
        let wanted = optional_string(params, "job_id")?
            .ok_or_else(|| RpcError::invalid("job_id, or session_id and admission_id, are required"))?.to_owned();
        let store = self.scheduler.clone();
        let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(cron::Job, Vec<cron::Run>)>> {
            match cron_find_job(&store, &wanted) {
                Ok(job) => {
                    let runs = store.runs(&job.id)?;
                    Ok(Some((job, runs)))
                }
                Err(error) if error.to_string().starts_with("No such job") => Ok(None),
                Err(error) => Err(error),
            }
        }).await.map_err(|_| RpcError::internal("Cron status failed"))?.map_err(cron_rpc_error)?;
        let Some((job, runs)) = found else {
            return Err(RpcError::new(4004, "not_found", "Scheduled job not found"));
        };
        let latest = runs.first();
        Ok(json!({
            "status":latest.map_or("missing", |run| cron_admission_status(&run.status)),
            "result":latest.map_or(Value::Null, cron_upstream_result),
            "job_flags":{}, "progress_at":null,
            "job":cron_job_row(&job), "job_id":job.id, "id":job.id,
            "runs":runs.iter().take(20).map(cron_run_row).collect::<Vec<_>>(),
            "count":runs.len(),
        }))
    }

    /// Upstream `cron.cancel` cancels one queued admission or latches cancellation
    /// on a started one; Mercury's store flag drives both in the scheduler loop.
    /// `run_id`/`admission_id` alone, or a `job_id` cancelling its live runs, are
    /// accepted as the same operation. Terminal runs are unchanged.
    async fn native_cron_cancel(self: &Arc<Self>, params: &Value) -> RpcResult {
        let admission_id = optional_string(params, "admission_id")?;
        let session_id = optional_string(params, "session_id")?;
        if session_id.is_some() {
            let admission_id = admission_id.ok_or_else(|| RpcError::invalid("admission_id is required"))?.to_owned();
            let session_id = session_id.unwrap().to_owned();
            let store = self.scheduler.clone();
            let found = tokio::task::spawn_blocking(move || cron_admission(&store, &admission_id))
                .await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
            let Some((run, _)) = found else {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            };
            if run.gateway_session.as_deref() != Some(session_id.as_str()) {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            }
            let store = self.scheduler.clone();
            let run_id = run.id.clone();
            blocking(move || store.cancel(&run_id)).await?;
            self.scheduler_notify.notify_one();
            return Ok(json!({"ok":true}));
        }
        if let Some(run_id) = optional_string(params, "run_id")?.or(admission_id) {
            let run_id = run_id.to_owned();
            let store = self.scheduler.clone();
            let updated = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<cron::Run>> {
                let Some(run) = store.all_runs()?.into_iter().find(|run| run.id == run_id) else {
                    return Ok(None);
                };
                store.cancel(&run.id)?;
                Ok(store.all_runs()?.into_iter().find(|run| run.id == run_id))
            }).await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
            let Some(run) = updated else {
                return Err(RpcError::new(4004, "not_found", "Run not found"));
            };
            self.scheduler_notify.notify_one();
            return Ok(json!({"ok":true,"run_id":run.id,"job_id":run.job_id,
                "status":cron_admission_status(&run.status),"run_status":cron_run_status(&run)}));
        }
        let wanted = optional_string(params, "job_id")?
            .ok_or_else(|| RpcError::invalid("job_id, run_id, or session_id and admission_id, are required"))?.to_owned();
        let store = self.scheduler.clone();
        let cancelled = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(String, Vec<String>)>> {
            match cron_find_job(&store, &wanted) {
                Ok(job) => {
                    let live: Vec<String> = store.runs(&job.id)?.into_iter()
                        .filter(|run| run.status.live()).map(|run| run.id).collect();
                    for run_id in &live {
                        store.cancel(run_id)?;
                    }
                    Ok(Some((job.id, live)))
                }
                Err(error) if error.to_string().starts_with("No such job") => Ok(None),
                Err(error) => Err(error),
            }
        }).await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
        let Some((job_id, run_ids)) = cancelled else {
            return Err(RpcError::new(4004, "not_found", "Scheduled job not found"));
        };
        self.scheduler_notify.notify_one();
        Ok(json!({"ok":true,"job_id":job_id,"cancelled":run_ids.len(),"run_ids":run_ids}))
    }

    /// Upstream `cron.recover` re-observes one firing by its request identity after
    /// a restart, answering `status: "missing"` for a firing never admitted. With
    /// no identity it scans for stuck Running runs and settles those whose chat is
    /// missing or deleted, skipping uncertain admissions exactly like the scheduler.
    async fn native_cron_recover(self: &Arc<Self>, params: &Value) -> RpcResult {
        if params.get("job_id").is_some_and(|value| !value.is_null())
            || params.get("request_id").is_some_and(|value| !value.is_null())
        {
            let job_id = optional_string(params, "job_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("job_id is required"))?.to_owned();
            let request_id = optional_string(params, "request_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("request_id is required"))?.to_owned();
            if let Some(extra) = params.get("extra_prompt")
                && !extra.is_null() && extra.as_str().is_none()
            {
                return Err(RpcError::invalid("extra_prompt must be a string"));
            }
            let store = self.scheduler.clone();
            let (job_id_for_find, request_for_find) = (job_id.clone(), request_id.clone());
            let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(cron::Run, Option<cron::Job>)>> {
                let Some(run) = store.all_runs()?.into_iter()
                    .find(|run| run.job_id == job_id_for_find && run.gateway_request_id.as_deref() == Some(request_for_find.as_str()))
                else {
                    return Ok(None);
                };
                let job = match run.gateway_job.as_ref().map(|job| (**job).clone()) {
                    Some(job) => Some(job),
                    None => store.jobs()?.into_iter().find(|job| job.id == run.job_id),
                };
                Ok(Some((run, job)))
            }).await.map_err(|_| RpcError::internal("Cron recover failed"))?.map_err(cron_rpc_error)?;
            let Some((run, job)) = found else {
                return Ok(json!({"status":"missing","result":null}));
            };
            // Upstream recover refuses a firing re-presented with a
            // different extra_prompt than the one admitted.
            let admitted_extra = run.gateway_extra_prompt.as_deref().filter(|extra| !extra.trim().is_empty());
            let presented_extra = params["extra_prompt"].as_str().filter(|extra| !extra.trim().is_empty());
            if admitted_extra != presented_extra {
                return Err(RpcError::new(4001, "admission_conflict", "extra_prompt differs from the admitted firing"));
            }
            self.scheduler_notify.notify_one();
            return Ok(cron_status_shape(&run, job.as_ref()));
        }
        let shared = self.clone();
        let store = self.scheduler.clone();
        let recovery = blocking(move || scheduler::recover_stuck_runs(&shared, &store)).await?;
        self.scheduler_notify.notify_one();
        Ok(json!({"status":"ok","scanned":recovery.scanned,"recovered":recovery.settled.len(),
            "skipped_uncertain":recovery.skipped_uncertain.len(),
            "skipped_active":recovery.skipped_active.len(),
            "settled_run_ids":recovery.settled,"skipped_run_ids":recovery.skipped_uncertain,
            "skipped_active_run_ids":recovery.skipped_active}))
    }

    async fn manage_cron(self: &Arc<Self>, params: &Value) -> RpcResult {
        let store = self.scheduler.clone();
        let action = optional_string(params, "action")?.unwrap_or("list").to_owned();
        let name = optional_string(params, "name")?.map(str::to_owned);
        let disabled = params["include_disabled"].as_bool().unwrap_or(true);
        let deliver = optional_string(params, "deliver")?.unwrap_or("local");
        if let Some(route) = deliver.strip_prefix("channel:")
            && !self.messaging.authorized_route(route).map_err(RpcError::internal)?
        {
            return Err(RpcError::invalid("Choose a route on this profile's messaging gateway"));
        }
        // A limit that was given but cannot be one is refused, never read as "no limit".
        let repeat = match &params["repeat"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("repeat must be a whole number of runs up to 4294967295"))?),
        };
        let mut draft = cron::Draft {
            deliver: deliver.to_owned(),
            name: name.clone().unwrap_or_default(),
            prompt: optional_string(params, "prompt")?.unwrap_or_default().into(),
            schedule: optional_string(params, "schedule")?.unwrap_or("0 9 * * *").into(),
            repeat,
            ..Default::default()
        };
        if let Some(timezone) = optional_string(params, "timezone")? {
            draft.timezone = timezone.to_owned();
        }
        let shared = self.clone();
        let result = blocking(move || {
            let find = || -> Result<String> {
                let wanted = name.as_deref().context("name is required")?;
                let jobs = store.jobs()?;
                // An ID names one job. A name shared by several is refused rather than guessed.
                if let Some(job) = jobs.iter().find(|job| job.id == wanted) {
                    return Ok(job.id.clone());
                }
                let named: Vec<_> = jobs.iter().filter(|job| job.name == wanted).map(|job| job.id.as_str()).collect();
                match named.as_slice() {
                    [id] => Ok((*id).to_owned()),
                    [] => anyhow::bail!("No such job"),
                    ids => anyhow::bail!("Several jobs are named {wanted}; use one of their IDs: {}", ids.join(", ")),
                }
            };
            let now = chrono::Utc::now();
            let id = match action.as_str() {
                "list" => None,
                "add" | "create" => Some(store.create(draft, now)?.id),
                "pause" => { let id = find()?; store.pause(&id, now)?; Some(id) }
                "resume" => { let id = find()?; store.resume(&id, now)?; Some(id) }
                "remove" | "delete" => { let id = find()?; store.remove(&id)?; Some(id) }
                "run" => {
                    let id = find()?;
                    let _admissions = lock(&shared.admissions);
                    shared.require_admission().map_err(|error| anyhow::Error::msg(error.message))?;
                    store.claim_gateway_now(&id, &new_id(), now)?;
                    Some(id)
                }
                other => anyhow::bail!("Unknown cron action {other}"),
            };
            let jobs: Vec<_> = store.jobs()?.into_iter().filter(|job| disabled || job.enabled).map(|job| cron_job_row(&job)).collect();
            Ok(json!({"success":true,"count":jobs.len(),"jobs":jobs,"job_id":id,"gateway_running":true}))
        }).await?;
        self.scheduler_notify.notify_one();
        Ok(result)
    }
}

/// One `cron.manage` list row, shared with the native cron methods.
fn cron_job_row(job: &cron::Job) -> Value {
    json!({"job_id":job.id,"name":job.name,"prompt_preview":job.prompt.chars().take(120).collect::<String>(),"model":job.model,"provider":job.provider,
        "schedule":job.draft().schedule,"repeat":job.repeat.times,"deliver":job.deliver,"next_run_at":job.next_run_at,"last_run_at":job.last_run_at,
        "last_status":job.last_status,"last_error":job.last_error,"enabled":job.enabled,"state":job.state,"paused_at":job.paused_at,"workdir":job.workdir,
        "script":job.draft().script})
}

fn cron_run_status(run: &cron::Run) -> Value {
    serde_json::to_value(&run.status).unwrap_or(Value::Null)
}

/// Upstream admission vocabulary for a Mercury run: claimed is queued, running is
/// started, everything else is terminal.
fn cron_admission_status(status: &cron::RunStatus) -> &'static str {
    match status {
        cron::RunStatus::Claimed => "queued",
        cron::RunStatus::Running => "started",
        _ => "terminal",
    }
}

fn cron_run_row(run: &cron::Run) -> Value {
    json!({"run_id":run.id,"id":run.id,"job_id":run.job_id,"status":cron_run_status(run),
        "admission_status":cron_admission_status(&run.status),"claimed_at":run.claimed_at,
        "started_at":run.started_at,"finished_at":run.finished_at,"scheduled_instant":run.scheduled_instant,
        "manual":run.manual,"output":run.output,"error":run.error,"cancel_requested":run.cancel_requested,
        "session_id":run.gateway_session,"routine_session_id":run.gateway_routine_session,
        "request_id":run.gateway_request_id,"delivery":run.delivery})
}

/// The upstream `run_job` tuple once terminal: `[ok, "", text, error]`.
fn cron_upstream_result(run: &cron::Run) -> Value {
    match &run.status {
        cron::RunStatus::Completed => json!([true, "", run.output, ""]),
        cron::RunStatus::Failed => json!([false, "", "", run.error.clone().unwrap_or_default()]),
        cron::RunStatus::Cancelled => json!([false, "", "", "cancelled"]),
        cron::RunStatus::Interrupted => json!([false, "", "", "interrupted"]),
        cron::RunStatus::Skipped => json!([false, "", "", "skipped"]),
        cron::RunStatus::Claimed | cron::RunStatus::Running => Value::Null,
    }
}

/// The upstream `CronStatusResult` shape for one run, with Mercury's job and run
/// rows alongside (the shape allows extra properties).
fn cron_status_shape(run: &cron::Run, job: Option<&cron::Job>) -> Value {
    json!({"status":cron_admission_status(&run.status),"result":cron_upstream_result(run),
        "job_flags":{}, "progress_at":null, "job":job.map(cron_job_row),
        "job_id":run.job_id,"run_id":run.id,"session_id":run.gateway_session,
        "admission_id":run.id,"run":cron_run_row(run)})
}

fn cron_rpc_error(error: anyhow::Error) -> RpcError {
    let message = error.to_string();
    if message.contains("not found") || message.contains("No such job") || message.contains("Run no longer exists") {
        RpcError::new(4004, "not_found", message)
    } else if message.contains("Invalid trigger identity") || message.contains("already has a running occurrence") {
        RpcError::invalid(message)
    } else {
        RpcError::internal(message)
    }
}

/// An ID names one job; a name shared by several is refused rather than guessed,
/// exactly as `cron.manage` resolves `name`.
fn cron_find_job(store: &cron::Store, wanted: &str) -> anyhow::Result<cron::Job> {
    let jobs = store.jobs()?;
    if let Some(job) = jobs.iter().find(|job| job.id == wanted) {
        return Ok(job.clone());
    }
    let named: Vec<_> = jobs.iter().filter(|job| job.name == wanted).collect();
    match named.as_slice() {
        [job] => Ok((*job).clone()),
        [] => anyhow::bail!("No such job"),
        named => anyhow::bail!("Several jobs are named {wanted}; use one of their IDs: {}",
            named.iter().map(|job| job.id.as_str()).collect::<Vec<_>>().join(", ")),
    }
}

fn cron_admission(store: &cron::Store, admission_id: &str) -> anyhow::Result<Option<(cron::Run, Option<cron::Job>)>> {
    let Some(run) = store.all_runs()?.into_iter().find(|run| run.id == admission_id) else {
        return Ok(None);
    };
    let job = match run.gateway_job.as_ref().map(|job| (**job).clone()) {
        Some(job) => Some(job),
        None => store.jobs()?.into_iter().find(|job| job.id == run.job_id),
    };
    Ok(Some((run, job)))
}

/// The profile setting a `tools.configure` name toggles: the local toolsets
/// advertised by `tools.list`, or one registered tool in the same group
/// `ProfileSettings::tool_enabled` gates it with.
fn tool_setting_key(name: &str) -> Option<&'static str> {
    Some(match name {
        "file" | "list_directory" | "read_file" | "write_file" | "search_files"
        | "read_channel_attachment" => "file_tools",
        "terminal" | "process_manage" => "terminal_tools",
        "skills" | "skills_list" | "skill_view" | "skill_manage" => "skill_tools",
        "memory" | "memory_query" | "refine_query" | "traverse_graph" | "archive_search"
        | "archive_read" | "echo_read" | "create_memory" | "memory_context_retrieval"
        | "memory_read" | "memory_traverse" | "list_pins" | "pin_anchor" | "modify_anchor"
        | "delete_anchor" => "memory_tool",
        "get_current_time" => "clock_tools",
        _ => return None,
    })
}

fn toolsets(settings: &ProfileSettings) -> Vec<Value> {
    let groups: [(&str, &str, &[&str]); 4] = [
        ("file", "Read and change files in the project folder", &["list_directory", "read_file", "write_file", "search_files"]),
        ("terminal", "Run commands", &["terminal", "process_manage"]),
        ("skills", "Read skills and propose managed changes", &["skills_list", "skill_view", "skill_manage"]),
        ("memory", "Remember across conversations", &["memory"]),
    ];
    let groups = groups.iter().map(|(name, description, names)| json!({"name":name,"description":description,"tool_count":names.len(),
        "enabled":settings.tool_enabled(names[0]),"tools":names}));
    #[cfg(feature = "warlock")]
    let groups = groups.chain(std::iter::once({
        let names = hermes_engine::warlock_tool_specs()
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        json!({"name":"warlock","description":"Index and investigate the project with Warlock",
            "tool_count":names.len(),"enabled":settings.warlock_available(),"tools":names})
    }));
    groups.collect()
}

/// Upstream `tools.show` shortens each description to its first sentence.
fn shown_description(description: &str) -> String {
    let line = description.lines().next().unwrap_or_default();
    match line.find(". ") {
        Some(end) => line[..=end].to_owned(),
        None => line.to_owned(),
    }
}

/// The `/tools` listing grouped by toolset, with each tool's parameters and
/// profile-enabled flag. A wanted name narrows the listing to that one tool.
fn tool_show(settings: &ProfileSettings, wanted: Option<&str>) -> std::result::Result<Value, RpcError> {
    let mut section_of: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for toolset in toolsets(settings) {
        let section = toolset["name"].as_str().unwrap_or_default().to_owned();
        for name in toolset["tools"].as_array().into_iter().flatten() {
            if let Some(name) = name.as_str() {
                section_of.insert(name.to_owned(), section.clone());
            }
        }
    }
    let row = |function: &Value| {
        let name = function["name"].as_str().unwrap_or_default();
        json!({"name":name,"description":shown_description(function["description"].as_str().unwrap_or_default()),
            "parameters":function["parameters"],"enabled":settings.tool_enabled(name)})
    };
    let section = |name: &str| section_of.get(name).cloned().unwrap_or_else(|| "unknown".to_owned());
    let mut sections: std::collections::BTreeMap<String, Vec<Value>> = std::collections::BTreeMap::new();
    let mut total = 0;
    if let Some(name) = wanted {
        let Some(function) = tools::builtin_tool_spec(name) else {
            return Err(RpcError::new(4004, "not_found", format!("Unknown tool: {name}")));
        };
        sections.entry(section(name)).or_default().push(row(&function));
        total = 1;
    } else {
        for spec in tools::builtin_tool_specs() {
            let function = &spec["function"];
            let name = function["name"].as_str().unwrap_or_default();
            sections.entry(section(name)).or_default().push(row(function));
            total += 1;
        }
        for rows in sections.values_mut() {
            rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        }
    }
    Ok(json!({"sections":sections.into_iter().map(|(name, tools)| json!({"name":name,"tools":tools})).collect::<Vec<_>>(),"total":total}))
}

/// When each turn was sent, in seconds, from the gateway state saved with a conversation.
fn turn_times(authority: Option<&Value>) -> std::collections::HashMap<usize, f64> {
    authority.and_then(|authority| authority["receipts"].as_array()).into_iter().flatten()
        .filter_map(|receipt| Some((receipt["turn_index"].as_u64()? as usize, receipt["admitted_ns"].as_i64().filter(|ns| *ns > 0)?)))
        .map(|(index, ns)| (index, ns as f64 / 1e9)).collect()
}

fn complete_path(base: &Path, word: &str) -> Vec<Value> {
    let word = word.trim_start_matches('@');
    // "/name" lists the root folder: split at its only slash, the folder would read as empty,
    // the working folder.
    let (folder, prefix) = match word.rsplit_once('/') {
        Some(("", prefix)) => ("/", prefix),
        Some(pair) => pair,
        None => ("", word),
    };
    let mut names: Vec<_> = fs::read_dir(base.join(folder)).into_iter().flatten().flatten()
        .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path().is_dir()))
        .filter(|(name, _)| name.to_lowercase().starts_with(&prefix.to_lowercase()) && (prefix.starts_with('.') || !name.starts_with('.')))
        .collect();
    names.sort();
    names.into_iter().take(50).map(|(name, dir)| {
        let path = match folder { "" => name.clone(), "/" => format!("/{name}"), _ => format!("{folder}/{name}") };
        json!({"text":if dir { format!("{path}/") } else { path },"display":name,"kind":if dir {"folder"} else {"file"}})
    }).collect()
}

#[cfg(target_os = "macos")]
fn battery() -> Option<Value> {
    let output = std::process::Command::new("/usr/bin/pmset").args(["-g", "batt"]).output().ok()?;
    battery_report(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(target_os = "macos", test))]
fn battery_report(text: &str) -> Option<Value> {
    let percent = text.split('%').next()?.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse::<u8>().ok()?;
    Some(json!({"available":true,"percent":percent,"plugged":text.contains("AC Power")}))
}

#[cfg(target_os = "linux")]
fn battery() -> Option<Value> {
    let mut plugged = false;
    let mut percent = None;
    for entry in fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        let read = |name: &str| fs::read_to_string(entry.path().join(name)).map(|text| text.trim().to_owned()).unwrap_or_default();
        match read("type").as_str() {
            "Battery" => percent = percent.or_else(|| read("capacity").parse::<u8>().ok()),
            "Mains" | "USB" => plugged |= read("online") == "1",
            _ => {}
        }
    }
    percent.map(|percent| json!({"available":true,"percent":percent,"plugged":plugged}))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn battery() -> Option<Value> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_project_and_usage_responses_match_the_stored_state() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profiles/work");
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(&profile, config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        assert_eq!(shared.profile_name, "work");
        assert_eq!(call("profiles.describe",json!({})).await.unwrap()["name"],"work");
        assert_eq!(call("profiles.list",json!({})).await.unwrap()["profiles"][0]["name"],"default");
        call("profiles.create",json!({"name":"sibling"})).await.unwrap();
        assert!(dir.path().join("profiles/sibling").is_dir());
        assert!(!profile.join("profiles/sibling").exists());
        let folder = dir.path().join("example");
        fs::create_dir(&folder).unwrap();
        assert!(call("projects.create",json!({"primary_path":folder,"name":"x".repeat(201)})).await.is_err());
        assert!(shared.library.projects().unwrap().is_empty());
        let mut history = json!({"version":1,"summary":{"text":"prior","through":1,"compressions":3},"turns":[{"prompt":"old","model":"m","entries":[{"role":"assistant","text":"first tool","calls":[{"id":"a","name":"read_file","arguments":"{}"}]},{"role":"tool","id":"a","name":"read_file","result":"sample","approved":true},{"role":"assistant","text":"second round","calls":[]}],"status":{"state":"complete"}},{"prompt":"new","model":"m","entries":[{"role":"assistant","text":"answer","calls":[]}],"status":{"state":"complete"}}]});
        let stamp=chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let rec = |i: usize, time: i64| json!({"id":format!("review-{i}"),"text":"msg","attachments":[],"model":"m","options":{},"sequence":i+1,"generation":i+1,"status":"terminal","outcome":"complete","turn_index":i,"admitted_ns":time});
        let mut auth=serde_json::to_value(Authority::default()).unwrap();
        auth["receipts"]=json!([rec(0,stamp-40*86400*1000000000),rec(1,stamp)]);
        history["authority"]=auth;
        let s = shared.library.create_session(None,Some("Active chat")).unwrap();
        hermes_engine::restore_conversation(&s.directory,history).unwrap();
        let metrics=call("insights.get",json!({"days":1})).await.unwrap();
        assert_eq!(metrics["messages"],2);
        let usage=call("session.usage",json!({"session_id":s.id})).await.unwrap();
        assert_eq!(usage["calls"],3);
        assert_eq!(usage["compressions"],3);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn verification_kind_matches_whole_tokens_not_substrings() {
        assert_eq!(verification_kind("git checkout -- ."), None);
        assert_eq!(verification_kind("echo latest build"), None);
        assert_eq!(verification_kind("echo build"), None);
        assert_eq!(verification_kind("echo pytest"), None);
        assert_eq!(verification_kind("printf check"), None);
        assert_eq!(verification_kind("git log --oneline"), None);
        assert_eq!(verification_kind("cargo test --lib"), Some("test"));
        assert_eq!(verification_kind("python3 -m unittest discover -q"), Some("test"));
        assert_eq!(verification_kind("cargo clippy --all-targets"), Some("lint"));
        assert_eq!(verification_kind("cargo check"), Some("check"));
        assert_eq!(verification_kind("cargo fmt --check"), Some("format"));
        assert_eq!(verification_kind("cargo test 2>&1"), Some("test"));
        assert_eq!(verification_kind("false && cargo test"), None);
        assert_eq!(verification_kind("cargo test | tee out.txt"), None);
        assert_eq!(verification_kind("cargo build; echo done"), None);
    }

    #[tokio::test]
    async fn verification_status_reports_recorded_evidence_and_stale_edits() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profiles/work");
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(&profile, config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        // A bare probe on a profile with no workspace is not applicable.
        let probe = call("verification.status", json!({})).await.unwrap();
        assert_eq!(probe, json!({"verification": {"status": "not_applicable", "evidence": null}}));

        let folder = dir.path().join("example");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("Cargo.toml"), "[package]\nname = \"example\"\n").unwrap();
        let root = folder.canonicalize().unwrap();
        let unverified = call("verification.status", json!({"cwd": folder})).await.unwrap()["verification"].clone();
        assert_eq!(unverified["status"], "unverified");
        assert_eq!(unverified["evidence"], Value::Null);
        assert_eq!(unverified["root"], json!(root.display().to_string()));
        assert_eq!(unverified["session_id"], Value::Null);
        // Checkpoints are off by default, so edits are not checked, not empty.
        assert_eq!(unverified["changed_paths"], Value::Null);

        // A recorded terminal run in the transcript is the evidence.
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let history = json!({"version":1,"turns":[{
            "prompt":"run the suite","model":"m",
            "entries":[
                {"role":"assistant","text":"","calls":[{"id":"c1","name":"terminal","arguments":json!({"command":"python3 -m unittest discover -q"}).to_string()}],"continuation":null},
                {"role":"tool","id":"c1","name":"terminal","approved":true,"result":json!({"exit_code":0,"output":"OK","cwd":root.display().to_string()}).to_string()}
            ],
            "status":{"state":"complete"},
            "message_times":[now - 60_000_000_000, now - 10_000_000_000, now]
        }]});
        let session = shared.library.create_session(None, Some("Verification chat")).unwrap();
        hermes_engine::restore_conversation(&session.directory, history).unwrap();
        let passed = call("verification.status", json!({"session_id": session.id.clone(), "cwd": folder})).await.unwrap()["verification"].clone();
        assert_eq!(passed["status"], "passed");
        assert_eq!(passed["session_id"], json!(session.id));
        assert_eq!(passed["evidence"]["kind"], "test");
        assert_eq!(passed["evidence"]["scope"], "full");
        assert_eq!(passed["evidence"]["status"], "passed");
        assert_eq!(passed["evidence"]["exit_code"], 0);
        assert_eq!(passed["evidence"]["command"], "python3 -m unittest discover -q");
        assert_eq!(passed["evidence"]["output_summary"], "OK");
        assert_eq!(passed["evidence"]["root"], json!(root.display().to_string()));

        // A recorded edit after that run makes the evidence stale.
        let edits = json!({"checkpoints_enabled":true});
        ProfileSettings::update(&profile, edits.as_object().unwrap()).unwrap();
        let edited = folder.join("src.rs");
        let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let index = json!({"records":[{
            "id":"checkpoint-1","created_at":later,"label":"edit","workspace":root,"path":edited,
            "before":null,"after_hash":null,"after_bytes":3,"mode":null,"root_identity":null,
            "ready":true,"restored_at":null
        }]});
        let checkpoints = profile.join("checkpoints");
        fs::create_dir_all(&checkpoints).unwrap();
        fs::write(checkpoints.join("native-files.json"), serde_json::to_vec(&index).unwrap()).unwrap();
        let stale = call("verification.status", json!({"session_id": session.id.clone(), "cwd": folder})).await.unwrap()["verification"].clone();
        assert_eq!(stale["status"], "stale");
        assert_eq!(stale["evidence"]["exit_code"], 0);
        assert_eq!(stale["changed_paths"], json!([edited.display().to_string()]));
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn usage_bars_returns_contract_shaped_bars_from_insights_data() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        // Empty profile: contract-shaped model, empty bars, no dollar fields.
        let empty = call("usage.bars", json!({})).await.unwrap();
        assert_eq!(empty["ok"], true);
        assert_eq!(empty["available"], true);
        assert_eq!(empty["status"], "free");
        assert_eq!(empty["has_topup"], false);
        assert!(empty["subscription_remaining_display"].is_null());
        assert!(empty["plan_name"].is_null());
        assert_eq!(empty["plan_bar"], json!({"kind":"plan","remaining_display":"0 sessions","total_display":"0 sessions","spent_display":"0 sessions","pct_used":null,"fill_fraction":0.0}));
        assert_eq!(empty["topup_bar"]["remaining_display"], "0 messages");

        // One recent session with one recent turn (prompt + one entry = 2 messages),
        // mirroring the insights.get fixture above.
        let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let mut history = json!({"version":1,"summary":{"text":"prior","through":1,"compressions":3},"turns":[{"prompt":"old","model":"m","entries":[{"role":"assistant","text":"first","calls":[]}],"status":{"state":"complete"}},{"prompt":"new","model":"m","entries":[{"role":"assistant","text":"answer","calls":[]}],"status":{"state":"complete"}}]});
        let rec = |i: usize, time: i64| json!({"id":format!("review-{i}"),"text":"msg","attachments":[],"model":"m","options":{},"sequence":i+1,"generation":i+1,"status":"terminal","outcome":"complete","turn_index":i,"admitted_ns":time});
        let mut auth = serde_json::to_value(Authority::default()).unwrap();
        auth["receipts"] = json!([rec(0, stamp - 40 * 86400 * 1000000000), rec(1, stamp)]);
        history["authority"] = auth;
        let s = shared.library.create_session(None, Some("Active chat")).unwrap();
        hermes_engine::restore_conversation(&s.directory, history).unwrap();

        let bars = call("usage.bars", json!({"days":1})).await.unwrap();
        assert_eq!(bars["available"], true);
        assert_eq!(bars["plan_bar"], json!({"kind":"plan","remaining_display":"1 session","total_display":"1 session","spent_display":"0 sessions","pct_used":0,"fill_fraction":1.0}));
        assert_eq!(bars["topup_bar"], json!({"kind":"topup","remaining_display":"2 messages","total_display":"2 messages","spent_display":"0 messages","pct_used":null,"fill_fraction":1.0}));

        // Params mirror insights.get: a non-string profile is invalid, while a
        // non-numeric days falls back to the default window like insights.get.
        assert!(call("usage.bars", json!({"profile":5})).await.is_err());
        let defaulted = call("usage.bars", json!({"days":"x","profile":shared.profile_name.clone()})).await.unwrap();
        assert_eq!(defaulted["plan_bar"]["total_display"], "1 session");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn profile_assets_roundtrip_clear_and_reject_bad_input() {
        use base64::Engine;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        call("profiles.create", json!({"name":"work","soul":"Be brief."})).await.unwrap();
        let home = dir.path().join("profiles/work");

        // Absent is found:false, not an error.
        assert_eq!(call("profiles.get_asset", json!({"name":"work"})).await.unwrap(), json!({"found":false}));

        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(b"fixture-png");
        let png_url = format!("data:image/png;base64,{}", encode(&png));
        let stored = call("profiles.set_asset", json!({"name":"work","data":png_url.as_str()})).await.unwrap();
        assert_eq!(stored, json!({"ok":true,"asset":"avatar","size":png.len()}));
        assert_eq!(fs::read(home.join("assets/avatar.png")).unwrap(), png);
        let read = call("profiles.get_asset", json!({"name":"work"})).await.unwrap();
        assert_eq!(read, json!({"found":true,"mime":"image/png","size":png.len(),"data":png_url.as_str()}));
        // The contract's `profile` routing label may name this gateway itself.
        let routed = call("profiles.get_asset", json!({"profile":"default","name":"work"})).await.unwrap();
        assert_eq!(routed["found"], true);

        // Bare base64 is sniffed too, and one canonical file replaces the last format.
        let mut jpg = vec![0xff, 0xd8, 0xff];
        jpg.extend_from_slice(b"fixture-jpg");
        call("profiles.set_asset", json!({"name":"work","data":encode(&jpg)})).await.unwrap();
        assert_eq!(fs::read(home.join("assets/avatar.jpg")).unwrap(), jpg);
        assert!(!home.join("assets/avatar.png").exists());
        let read = call("profiles.get_asset", json!({"name":"work"})).await.unwrap();
        assert_eq!(read["mime"], "image/jpeg");
        assert_eq!(read["data"], format!("data:image/jpeg;base64,{}", encode(&jpg)));

        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(b"WEBPfixture-webp");
        let webp_url = format!("data:image/webp;base64,{}", encode(&webp));
        call("profiles.set_asset", json!({"name":"work","asset":"avatar","data":webp_url})).await.unwrap();
        assert_eq!(fs::read(home.join("assets/avatar.webp")).unwrap(), webp);
        assert!(!home.join("assets/avatar.jpg").exists());
        assert_eq!(call("profiles.get_asset", json!({"name":"work"})).await.unwrap()["mime"], "image/webp");

        // The write needs the private client, exactly as profiles.create does; the read does not.
        let other = peer(false);
        assert!(shared.dispatch("profiles.create", &json!({"name":"x"}), &other).await.is_err());
        assert!(shared.dispatch("profiles.set_asset", &json!({"name":"work","data":png_url.as_str()}), &other).await.is_err());
        assert_eq!(shared.dispatch("profiles.get_asset", &json!({"name":"work"}), &other).await.unwrap()["found"], true);
        assert_eq!(fs::read(home.join("assets/avatar.webp")).unwrap(), webp);

        let cleared = call("profiles.set_asset", json!({"name":"work","clear":true})).await.unwrap();
        assert_eq!(cleared, json!({"ok":true,"asset":"avatar","size":0,"removed":1}));
        assert_eq!(call("profiles.get_asset", json!({"name":"work"})).await.unwrap(), json!({"found":false}));
        call("profiles.set_asset", json!({"name":"work","data":png_url.as_str()})).await.unwrap();
        let cleared = call("profiles.set_asset", json!({"name":"work","clear":"yes"})).await.unwrap();
        assert_eq!(cleared["removed"], 1);

        for (method, params) in [
            ("profiles.set_asset", json!({"name":"work","asset":"banner","data":png_url.as_str()})),
            ("profiles.get_asset", json!({"name":"work","asset":"banner"})),
            ("profiles.set_asset", json!({"name":"work","asset":"../SOUL","data":png_url.as_str()})),
            ("profiles.get_asset", json!({"name":"work","asset":"../../SOUL"})),
            ("profiles.set_asset", json!({"name":"work","asset":"avatar/../SOUL","data":png_url.as_str()})),
            ("profiles.set_asset", json!({"name":"work","data":encode(b"not an image at all")})),
            ("profiles.set_asset", json!({"name":"work","data":"!!not-base64!!"})),
            ("profiles.set_asset", json!({"name":"work"})),
            ("profiles.set_asset", json!({"name":"work","clear":false})),
            ("profiles.get_asset", json!({})),
            ("profiles.set_asset", json!({"data":png_url.as_str()})),
            ("profiles.get_asset", json!({"name":"ghost"})),
            ("profiles.set_asset", json!({"name":"ghost","data":png_url.as_str()})),
        ] {
            assert!(call(method, params.clone()).await.is_err(), "{method} {params}");
        }
        let mut oversized = png.clone();
        oversized.resize(2_000_001, 0);
        assert!(call("profiles.set_asset", json!({"name":"work","data":encode(&oversized)})).await.is_err());
        // No rejected call touched the profile's own files.
        assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "Be brief.");
        assert!(!home.join("assets/avatar.png").exists());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn profiles_configure_applies_sections_and_gates_writes() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        call("profiles.create", json!({"name":"work","soul":"Be brief."})).await.unwrap();
        let home = dir.path().join("profiles/work");

        // No sections carried: upstream answers ok with an empty applied map.
        assert_eq!(call("profiles.configure", json!({"name":"work"})).await.unwrap(), json!({"ok":true,"applied":{}}));

        let saved = call("profiles.configure", json!({"name":"work","soul":"Be terse.","model":"other-model","provider":"nous",
            "disabled_skills":[],"enabled_toolsets":["file","terminal"],"enabled_mcp_servers":[]})).await.unwrap();
        assert_eq!(saved, json!({"ok":true,"applied":{"soul":true,"model":true,"skills":true,"toolsets":true,"mcp_servers":true}}));
        // The editor snapshot reads the save back: soul, model pin, skills and toolsets.
        let described = call("profiles.describe", json!({"name":"work"})).await.unwrap();
        assert_eq!(described["soul"], "Be terse.");
        assert_eq!(described["model"]["default"], "other-model");
        assert!(described["skills"].as_array().unwrap().iter().all(|skill| skill["enabled"] == true));
        let enabled: Vec<_> = described["toolsets"].as_array().unwrap().iter()
            .filter(|toolset| toolset["enabled"] == true).map(|toolset| toolset["name"].as_str().unwrap()).collect();
        assert_eq!(enabled, ["file", "terminal"]);
        assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "Be terse.");

        // Sections are independent: an unknown toolset fails its section, not the save.
        let partial = call("profiles.configure", json!({"name":"work","soul":"Be short.","enabled_toolsets":["web"],
            "enabled_mcp_servers":["no_such_server"],"description":"hi","ui_meta":{"a":1}})).await.unwrap();
        assert_eq!(partial, json!({"ok":false,"applied":{"ui_meta":false,"soul":true,"description":false,"toolsets":false,"mcp_servers":false}}));
        assert_eq!(call("profiles.describe", json!({"name":"work"})).await.unwrap()["soul"], "Be short.");

        // Model without a provider pins nothing, as upstream.
        let unpinned = call("profiles.configure", json!({"name":"work","model":"sneaky"})).await.unwrap();
        assert_eq!(unpinned, json!({"ok":true,"applied":{}}));
        assert_eq!(call("profiles.describe", json!({"name":"work"})).await.unwrap()["model"]["default"], "other-model");

        for params in [json!({"soul":"x"}), json!({"name":"ghost","soul":"x"}), json!({"name":"../SOUL","soul":"x"})] {
            assert!(call("profiles.configure", params.clone()).await.is_err(), "{params}");
        }
        // The write needs the private client, exactly as profiles.create does.
        let other = peer(false);
        assert!(shared.dispatch("profiles.configure", &json!({"name":"work","soul":"x"}), &other).await.is_err());
        assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "Be short.");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn spawn_tree_snapshots_roundtrip_list_load_and_reject_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        let root = fs::canonicalize(dir.path()).unwrap().join("spawn-trees");

        // Nothing saved yet is an empty list for the default and a named session alike.
        assert_eq!(call("spawn_tree.list", json!({})).await.unwrap(), json!({"entries": []}));
        assert_eq!(
            call("spawn_tree.list", json!({"session_id": "sess-x"})).await.unwrap(),
            json!({"entries": []})
        );

        let subagents = json!([{"id": "a", "goal": "one"}, {"id": "b", "goal": "two", "extra": {"x": 1}}]);
        let saved = call("spawn_tree.save", json!({
            "session_id": "sess-x",
            "started_at": 1700000000.5,
            "finished_at": 1700000100.25,
            "label": "evening run",
            "subagents": subagents,
        })).await.unwrap();
        let first_path = saved["path"].as_str().unwrap().to_owned();
        assert_eq!(saved["session_id"], "sess-x");
        assert!(first_path.contains("20231114T221500-250-") && first_path.ends_with(".json"), "{first_path}");
        let snapshot = json!({
            "session_id": "sess-x",
            "started_at": 1700000000.5,
            "finished_at": 1700000100.25,
            "label": "evening run",
            "subagents": subagents,
        });
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&first_path).unwrap()).unwrap(),
            snapshot.clone()
        );

        let later = call("spawn_tree.save", json!({
            "session_id": "sess-x",
            "finished_at": 1700000200.0,
            "label": "later run",
            "subagents": [{"id": "c"}],
        })).await.unwrap();
        let listed = call("spawn_tree.list", json!({"session_id": "sess-x"})).await.unwrap();
        let entries = listed["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["path"], later["path"]);
        assert_eq!(entries[0]["label"], "later run");
        assert_eq!(entries[0]["count"], 1);
        assert_eq!(entries[1]["path"], first_path.as_str());
        assert_eq!(entries[1]["label"], "evening run");
        assert_eq!(entries[1]["count"], 2);
        assert_eq!(entries[1]["started_at"], 1700000000.5);

        // Load returns the snapshot file exactly as saved; a newer save in another
        // session is visible cross-session, newest first, and limit truncates.
        assert_eq!(call("spawn_tree.load", json!({"path": first_path.clone()})).await.unwrap(), snapshot.clone());
        call("spawn_tree.save", json!({
            "session_id": "sess-other",
            "finished_at": 1700000300.0,
            "label": "other run",
            "subagents": [{"id": "d"}],
        })).await.unwrap();
        let cross = call("spawn_tree.list", json!({"cross_session": true})).await.unwrap();
        assert_eq!(cross["entries"].as_array().unwrap().len(), 3);
        assert_eq!(cross["entries"][0]["label"], "other run");
        let limited = call("spawn_tree.list", json!({"session_id": "sess-x", "limit": 1})).await.unwrap();
        assert_eq!(limited["entries"].as_array().unwrap().len(), 1);
        assert_eq!(limited["entries"][0]["label"], "later run");
        // A zero limit means the upstream default of 50, not an empty page.
        let zero = call("spawn_tree.list", json!({"session_id": "sess-x", "limit": 0})).await.unwrap();
        assert_eq!(zero["entries"].as_array().unwrap().len(), 2);

        // No session id saves under `default` and reports the empty id upstream
        // returns; a started_at of zero is no start time, as upstream treats it.
        let defaulted = call("spawn_tree.save", json!({
            "started_at": 0,
            "finished_at": 1700000400.0,
            "subagents": [{"id": "e"}],
        })).await.unwrap();
        assert_eq!(defaulted["session_id"], "");
        let default_path = Path::new(defaulted["path"].as_str().unwrap());
        assert_eq!(default_path.parent().unwrap(), root.join("default").as_path());
        let loaded_default = call("spawn_tree.load", json!({"path": defaulted["path"]})).await.unwrap();
        assert_eq!(loaded_default["started_at"], json!(null));
        assert_eq!(loaded_default["label"], "");

        // A finished_at of zero means now, again as upstream treats it.
        let now_saved = call("spawn_tree.save", json!({
            "session_id": "sess-now",
            "finished_at": 0,
            "subagents": [{"id": "f"}],
        })).await.unwrap();
        let loaded_now = call("spawn_tree.load", json!({"path": now_saved["path"]})).await.unwrap();
        assert!(loaded_now["finished_at"].as_f64().unwrap() > 1_700_000_000.0);

        // A session id cannot traverse out of the root: separators sanitize away.
        let escaped = call("spawn_tree.save", json!({
            "session_id": "../../evil",
            "finished_at": 1700000500.0,
            "subagents": [{"id": "g"}],
        })).await.unwrap();
        let escaped_path = Path::new(escaped["path"].as_str().unwrap());
        assert_eq!(escaped_path.parent().unwrap().parent().unwrap(), root.as_path());

        // The write needs the private client, exactly as profiles.set_asset does;
        // the reads do not.
        let other = peer(false);
        assert!(shared.dispatch("spawn_tree.save", &json!({"subagents": [{"id": "h"}]}), &other).await.is_err());
        assert!(shared.dispatch("spawn_tree.list", &json!({"session_id": "sess-x"}), &other).await.is_ok());
        assert_eq!(
            shared.dispatch("spawn_tree.load", &json!({"path": first_path.clone()}), &other).await.unwrap(),
            snapshot.clone()
        );

        // The contract's `profile` routing label may name this gateway itself,
        // and no other profile.
        assert!(call("spawn_tree.list", json!({"profile": shared.profile_name.clone()})).await.is_ok());
        assert!(call("spawn_tree.list", json!({"profile": "someone-else"})).await.is_err());

        // Index rows whose snapshot was deleted drop out of the list.
        fs::remove_file(&first_path).unwrap();
        let after_delete = call("spawn_tree.list", json!({"session_id": "sess-x"})).await.unwrap();
        assert_eq!(after_delete["entries"].as_array().unwrap().len(), 1);
        assert!(call("spawn_tree.load", json!({"path": first_path.clone()})).await.is_err());

        // Unknown trees error instead of inventing empty snapshots, and a path
        // outside the root is refused whether it exists or not.
        let outside_file = dir.path().join("outside.json");
        fs::write(&outside_file, "{}").unwrap();
        for params in [
            json!({"path": root.join("sess-x/nope.json")}),
            json!({"path": outside_file.clone()}),
            json!({"path": root.join("sess-missing/nope.json")}),
            json!({"path": "../../outside.json"}),
            json!({"path": root.join("sess-x/../../outside.json")}),
        ] {
            assert!(call("spawn_tree.load", params.clone()).await.is_err(), "{params}");
        }
        let outside_error = call("spawn_tree.load", json!({"path": outside_file.clone()})).await.unwrap_err();
        assert_eq!(outside_error.code, 4030, "{}", outside_error.message);
        #[cfg(unix)]
        {
            let link = root.join("sess-x/link.json");
            std::os::unix::fs::symlink(&outside_file, &link).unwrap();
            assert!(call("spawn_tree.load", json!({"path": link})).await.is_err());
        }

        // A non-object snapshot cannot satisfy the load contract, and a legacy
        // directory without an index still lists, degrading the bad file to a
        // fallback row, as upstream's records tests require.
        let legacy = root.join("sess-y");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("bad.json"), "\"not a snapshot\"").unwrap();
        fs::write(
            legacy.join("good.json"),
            serde_json::to_string(&json!({"session_id": "sess-y", "label": "ok", "subagents": [{}]})).unwrap(),
        ).unwrap();
        let bad_path = legacy.join("bad.json");
        let bad_error = call("spawn_tree.load", json!({"path": bad_path})).await.unwrap_err();
        assert!(bad_error.message.contains("not a JSON object"), "{}", bad_error.message);
        let legacy_listed = call("spawn_tree.list", json!({"session_id": "sess-y"})).await.unwrap();
        let legacy_entries = legacy_listed["entries"].as_array().unwrap();
        assert_eq!(legacy_entries.len(), 2);
        assert!(legacy_entries.iter().any(|entry| entry["label"] == "ok"));
        assert!(legacy_entries.iter().any(|entry| entry["label"] == "" && entry["count"] == 0));

        // Invalid saves and loads are rejected and touch nothing.
        for params in [
            json!({}),
            json!({"subagents": []}),
            json!({"subagents": {}}),
            json!({"subagents": null}),
            json!({"session_id": 5, "subagents": [{"id": "a"}]}),
            json!({"session_id": "sess-x", "subagents": [{"id": "a"}], "started_at": "abc"}),
            json!({"session_id": "sess-x", "subagents": [{"id": "a"}], "finished_at": true}),
            json!({"session_id": "sess-x", "subagents": [{"id": "a"}], "label": 5}),
            json!({"profile": 5, "subagents": [{"id": "a"}]}),
        ] {
            assert!(call("spawn_tree.save", params.clone()).await.is_err(), "{params}");
        }
        for params in [
            json!({}),
            json!({"path": ""}),
            json!({"path": "   "}),
            json!({"path": 5}),
            json!({"path": null}),
            json!({"profile": 5, "path": first_path.clone()}),
        ] {
            assert!(call("spawn_tree.load", params.clone()).await.is_err(), "{params}");
        }
        assert!(call("spawn_tree.list", json!({"limit": "abc"})).await.is_err());
        assert!(call("spawn_tree.list", json!({"limit": true})).await.is_err());
        let listed_after = call("spawn_tree.list", json!({"session_id": "sess-x"})).await.unwrap();
        assert_eq!(listed_after["entries"].as_array().unwrap().len(), 1);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reload_env_rereads_the_profile_dotenv_into_the_environment() {
        const FIRST: &str = "MERCURY_RELOAD_ENV_FIXTURE_FIRST";
        const SECOND: &str = "MERCURY_RELOAD_ENV_FIXTURE_SECOND";
        // SAFETY: the fixture keys are unique to this test and removed below.
        unsafe { std::env::remove_var(FIRST) };
        unsafe { std::env::remove_var(SECOND) };
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value, peer: &Peer| shared.dispatch(method, &params, peer).await;

        // A missing .env reloads nothing, and an unknown param is rejected.
        assert_eq!(call("reload.env", json!({}), &local).await.unwrap(), json!({"updated":0}));
        let error = call("reload.env", json!({"bogus":true}), &local).await.unwrap_err();
        assert!(error.message.contains("session_id"), "{}", error.message);
        assert!(call("reload.env", json!({"session_id":5}), &local).await.is_err());

        fs::write(dir.path().join(".env"), format!("{FIRST}=first-value\n")).unwrap();
        assert_eq!(call("reload.env", json!({"session_id":null,"profile":null}), &local).await.unwrap(), json!({"updated":1}));
        // The per-turn accessor (the process environment) sees the new value.
        assert_eq!(std::env::var(FIRST).unwrap(), "first-value");

        fs::write(dir.path().join(".env"), format!("{FIRST}='second value'\n{SECOND}=added\n")).unwrap();
        // Not PRIVATE-gated, like its sibling reload.mcp: a non-local peer may call it.
        assert_eq!(call("reload.env", json!({}), &peer(false)).await.unwrap(), json!({"updated":2}));
        assert_eq!(std::env::var(FIRST).unwrap(), "second value");
        assert_eq!(std::env::var(SECOND).unwrap(), "added");

        // Unchanged values are not counted again, and no value leaks in the result.
        let again = call("reload.env", json!({"profile":shared.profile_name.clone()}), &local).await.unwrap();
        assert_eq!(again, json!({"updated":0}));
        assert!(!again.to_string().contains("second"));

        // SAFETY: see above; the keys are unique to this test.
        unsafe { std::env::remove_var(FIRST) };
        unsafe { std::env::remove_var(SECOND) };
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn projects_delete_and_project_sessions_match_the_stored_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        let folder = dir.path().join("Design");
        fs::create_dir(&folder).unwrap();
        let made = call("projects.create", json!({"name":"Design work","folders":[folder],"use":true})).await.unwrap();
        let id = made["project"]["id"].as_str().unwrap().to_owned();
        let chat = shared.library.create_session(Some(&id), Some("Project chat")).unwrap();

        let node = call("projects.project_sessions", json!({"project_id":id})).await.unwrap()["project"].clone();
        assert_eq!(node["id"], id);
        assert_eq!(node["label"], "Design work");
        assert_eq!(node["sessionCount"].as_u64(), Some(1));
        assert_eq!(node["sessionIds"][0], chat.id);
        assert_eq!(node["repos"][0]["groups"][0]["sessions"][0]["id"], chat.id);
        assert_eq!(node["repos"][0]["groups"][0]["sessions"][0]["title"], "Project chat");
        assert_eq!(call("projects.project_sessions", json!({"project_id":"project-missing"})).await.unwrap()["project"], json!(null));
        assert!(call("projects.project_sessions", json!({})).await.is_err());

        let deleted = call("projects.delete", json!({"id":id})).await.unwrap();
        assert_eq!(deleted["projects"], json!([]));
        assert_eq!(deleted["active_id"], json!(null));
        assert!(call("projects.get", json!({"id":id})).await.is_err());
        assert!(call("projects.delete", json!({"id":id})).await.is_err());
        // The chat survives, detached from the deleted project.
        assert_eq!(shared.library.session(&chat.id).unwrap().project_id, None);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn projects_archive_and_restore_match_the_stored_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        let folder = dir.path().join("Design");
        fs::create_dir(&folder).unwrap();
        let made = call("projects.create", json!({"name":"Design work","folders":[folder],"use":true})).await.unwrap();
        let id = made["project"]["id"].as_str().unwrap().to_owned();
        assert_eq!(made["project"]["archived"], json!(false));
        let chat = shared.library.create_session(Some(&id), Some("Project chat")).unwrap();

        let archived = call("projects.archive", json!({"id":id})).await.unwrap();
        assert_eq!(archived["projects"].as_array().unwrap().len(), 1);
        assert_eq!(archived["projects"][0]["id"], id);
        assert_eq!(archived["projects"][0]["archived"], json!(true));
        assert_eq!(archived["active_id"], id);
        assert_eq!(call("projects.get", json!({"id":id})).await.unwrap()["project"]["archived"], json!(true));
        // The chat stays linked to the archived project, unlike a deletion.
        assert_eq!(shared.library.session(&chat.id).unwrap().project_id, Some(id.clone()));
        assert_eq!(call("projects.project_sessions", json!({"project_id":id})).await.unwrap()["project"]["sessionCount"], json!(1));

        let restored = call("projects.archive", json!({"id":id,"restore":true})).await.unwrap();
        assert_eq!(restored["projects"][0]["archived"], json!(false));
        assert_eq!(call("projects.get", json!({"id":id})).await.unwrap()["project"]["archived"], json!(false));

        let missing = call("projects.archive", json!({"id":"project-missing"})).await.unwrap_err();
        assert_eq!(missing.code, 4004);
        assert!(call("projects.archive", json!({})).await.is_err());
        // A non-local peer may look, and may not archive.
        let other = peer(false);
        assert!(shared.dispatch("projects.archive", &json!({"id":id}), &other).await.is_err());
        assert!(shared.dispatch("projects.list", &json!({}), &other).await.is_ok());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn config_get_and_set_roundtrip_settings_keys() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        // Existing keys, including the provider model and a dotted path.
        assert_eq!(call("config.get", json!({"key":"model"})).await.unwrap(), json!({"key":"model","value":"fixture"}));
        assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "smart");
        assert_eq!(call("config.get", json!({"key":"delegation.default_role"})).await.unwrap()["value"], "default");
        assert_eq!(call("config.get", json!({"path":"personality"})).await.unwrap()["value"], "default");
        // Missing and malformed keys are invalid, never a guessed default.
        assert!(call("config.get", json!({"key":"terminal.backend"})).await.is_err());
        assert!(call("config.get", json!({"key":"nope"})).await.is_err());
        assert!(call("config.get", json!({})).await.is_err());

        // Set persists through the settings update and reads back, flat and dotted.
        assert_eq!(call("config.set", json!({"key":"approval_mode","value":"off"})).await.unwrap(),
            json!({"key":"approval_mode","value":"off"}));
        assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "off");
        assert_eq!(call("config.set", json!({"key":"memory_shared_project_rels.ws1","value":"/tmp/ws"})).await.unwrap()["value"], "/tmp/ws");
        assert_eq!(call("config.get", json!({"key":"memory_shared_project_rels.ws1"})).await.unwrap()["value"], "/tmp/ws");

        // Sibling keys in the same map survive concurrent writes: the edit
        // happens against settings re-read inside the settings lock.
        for round in 0..10 {
            let params_a = json!({"key":format!("memory_shared_project_rels.race_a{round}"),"value":"a"});
            let params_b = json!({"key":format!("memory_shared_project_rels.race_b{round}"),"value":"b"});
            let a = shared.dispatch("config.set", &params_a, &local);
            let b = shared.dispatch("config.set", &params_b, &local);
            let (a, b) = tokio::join!(a, b);
            a.unwrap();
            b.unwrap();
            assert_eq!(call("config.get", json!({"key":format!("memory_shared_project_rels.race_a{round}")})).await.unwrap()["value"], "a");
            assert_eq!(call("config.get", json!({"key":format!("memory_shared_project_rels.race_b{round}")})).await.unwrap()["value"], "b");
        }
        assert_eq!(call("config.get", json!({"key":"memory_shared_project_rels.ws1"})).await.unwrap()["value"], "/tmp/ws");

        // A supported field omitted while unset can still be saved first.
        let fallbacks = json!([{"provider":"chat","model":"fixture-model"}]);
        assert_eq!(call("config.set", json!({"key":"fallback_providers","value":fallbacks})).await.unwrap()["value"], fallbacks);
        assert_eq!(call("config.get", json!({"key":"fallback_providers"})).await.unwrap()["value"], fallbacks);
        let delegation = json!([{"provider":"chat","model":"fixture-model-2"}]);
        assert_eq!(call("config.set", json!({"key":"delegation_fallback_providers","value":delegation})).await.unwrap()["value"], delegation);
        // Clearing an unknown nested key is an error, never a silent success:
        // serde drops unknown fields, so the ack must not generalize.
        assert_eq!(call("config.set", json!({"key":"memory_embedding","value":{"endpoint_id":"fixture","dimensions":1536}})).await.unwrap()["key"], "memory_embedding");
        assert!(call("config.set", json!({"key":"memory_embedding.typo","value":null})).await.is_err());
        assert!(call("config.set", json!({"key":"memory_embedding.typo","value":"x"})).await.is_err());
        assert!(call("config.set", json!({"key":"memory_embedding","value":{"endpoint_id":"fixture","dimensions":1536,"typo":1}})).await.is_err());
        // Clearing a supported field saves and is acknowledged with null,
        // and reading the cleared field back is null rather than unknown.
        assert_eq!(call("config.set", json!({"key":"fallback_providers","value":null})).await.unwrap(),
            json!({"key":"fallback_providers","value":null}));
        assert_eq!(call("config.get", json!({"key":"fallback_providers"})).await.unwrap()["value"], Value::Null);
        assert_eq!(call("config.get", json!({"key":"delegation_fallback_providers"})).await.unwrap()["value"], json!([{"provider":"chat","model":"fixture-model-2"}]));

        // Unknown, reserved, read-only, and invalid values are rejected unchanged.
        assert!(call("config.set", json!({"key":"terminal.backend","value":"docker"})).await.is_err());
        assert!(call("config.set", json!({"key":"settings_version","value":9})).await.is_err());
        assert!(call("config.set", json!({"key":"model","value":"other"})).await.is_err());
        assert!(call("config.set", json!({"key":"approval_mode","value":"bogus"})).await.is_err());
        assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "off");

        // Writes need the private local client; reads do not.
        let remote = peer(false);
        assert!(shared.dispatch("config.set", &json!({"key":"approval_mode","value":"smart"}), &remote).await.is_err());
        assert!(shared.dispatch("config.get", &json!({"key":"approval_mode"}), &remote).await.is_ok());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tools_show_lists_registered_tools_with_their_settings_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        let shown = call("tools.show", json!({})).await.unwrap();
        assert_eq!(shown["total"], 13);
        for advertised in ["terminal", "process_manage", "memory", "delegate_task", "read_channel_attachment"] {
            assert!(shown["sections"].as_array().unwrap().iter()
                .flat_map(|s| s["tools"].as_array().into_iter().flatten())
                .any(|t| t["name"] == advertised), "{advertised} missing from tools.show listing");
            let one = call("tools.show", json!({"name": advertised})).await.unwrap();
            assert_eq!(one["total"], 1, "{advertised}");
            assert_eq!(one["sections"][0]["tools"][0]["name"], advertised);
            assert_eq!(one["sections"][0]["tools"][0]["parameters"]["type"], "object", "{advertised}");
            assert_eq!(one["sections"][0]["tools"][0]["enabled"], true, "{advertised}");
        }
        let file = shown["sections"].as_array().unwrap().iter().find(|s| s["name"] == "file").unwrap();
        let read = file["tools"].as_array().unwrap().iter().find(|t| t["name"] == "read_file").unwrap();
        assert_eq!(read["description"], "Read a UTF-8 text file inside the workspace with line numbers and pagination.");
        assert_eq!(read["parameters"]["type"], "object");
        assert_eq!(read["enabled"], true);
        let one = call("tools.show", json!({"name": "read_file"})).await.unwrap();
        assert_eq!(one["total"], 1);
        assert_eq!(one["sections"][0]["name"], "file");
        assert_eq!(one["sections"][0]["tools"][0]["name"], "read_file");
        let error = call("tools.show", json!({"id": "no_such_tool"})).await.unwrap_err();
        assert_eq!(error.code, 4004);
        assert_eq!(error.data["reason"], "not_found");
        fs::write(shared.library.root().join("agent-settings.json"), json!({"file_tools": false}).to_string()).unwrap();
        let one = call("tools.show", json!({"tool": "read_file"})).await.unwrap();
        assert_eq!(one["sections"][0]["tools"][0]["enabled"], false);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tools_configure_persists_toolset_changes_tools_show_reflects() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        // Disabling a toolset persists and tools.show reads it back disabled.
        let configured = call("tools.configure", json!({"action":"disable","names":["file"]})).await.unwrap();
        assert_eq!(configured["changed"], json!(["file"]));
        assert_eq!(configured["reset"], false);
        assert_eq!(configured["info"], Value::Null);
        assert_eq!(configured["missing_servers"], json!([]));
        assert_eq!(configured["unknown"], json!([]));
        assert!(!configured["enabled_toolsets"].as_array().unwrap().iter().any(|name| name == "file"));
        let one = call("tools.show", json!({"name": "read_file"})).await.unwrap();
        assert_eq!(one["sections"][0]["tools"][0]["enabled"], false);
        let listed = call("tools.list", json!({})).await.unwrap();
        let file = listed["toolsets"].as_array().unwrap().iter().find(|ts| ts["name"] == "file").unwrap();
        assert_eq!(file["enabled"], false);

        // Enabling by tool name re-enables its toolset.
        let configured = call("tools.configure", json!({"action":"enable","names":["read_file"]})).await.unwrap();
        assert_eq!(configured["changed"], json!(["read_file"]));
        assert!(configured["enabled_toolsets"].as_array().unwrap().iter().any(|name| name == "file"));
        let one = call("tools.show", json!({"name": "read_file"})).await.unwrap();
        assert_eq!(one["sections"][0]["tools"][0]["enabled"], true);

        // Unknown names, bad actions, and empty targets are rejected unchanged.
        assert!(call("tools.configure", json!({"action":"disable","names":["web"]})).await.is_err());
        assert!(call("tools.configure", json!({"action":"toggle","names":["file"]})).await.is_err());
        assert!(call("tools.configure", json!({"action":"disable","names":[]})).await.is_err());
        assert!(call("tools.configure", json!({"action":"disable","names":["terminal","web"]})).await.is_err());
        let listed = call("tools.list", json!({})).await.unwrap();
        let terminal = listed["toolsets"].as_array().unwrap().iter().find(|ts| ts["name"] == "terminal").unwrap();
        assert_eq!(terminal["enabled"], true);

        // Unknown MCP servers are reported, not applied; writes need the private client.
        let configured = call("tools.configure", json!({"action":"disable","names":["no_such_server:some_tool"]})).await.unwrap();
        assert_eq!(configured["changed"], json!([]));
        assert_eq!(configured["missing_servers"], json!(["no_such_server"]));
        let remote = peer(false);
        let denied = shared.dispatch("tools.configure", &json!({"action":"disable","names":["file"]}), &remote).await.unwrap_err();
        assert_eq!(denied.code, 4403);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn absolute_completions_ignore_names_in_the_current_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("only-in-review-directory"),"").unwrap();
        let rows = complete_path(dir.path(),"/only-in-review-directory");
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn streamed_snapshot_and_replay_cover_every_delta_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let id = shared.library.create_session(None, None).unwrap().id;
        let session = shared.session(&id).await.unwrap();
        let client = peer(true);
        let mut stream = TurnStream {
            first_tool_feedback: None, unattended: false, approval_context: None, id: "turn".into(),
            segment: 0, offset: 0, sealed: Default::default(), tools: Default::default(), results: Default::default(),
        };
        let cancel = CancellationToken::new();
        let history = |text: &str| serde_json::from_value(json!({"version":1,"turns":[{
            "prompt":"hello","model":"fixture","entries":[{"role":"assistant","text":text,"calls":[]}],
            "status":{"state":"running"}}]})).unwrap();
        shared.handle_event(&session, Event::Snapshot(history("")), &mut stream, &cancel);
        shared.handle_event(&session, Event::Text("🌱".into()), &mut stream, &cancel);
        let first = shared.snapshot(&session, &client, false);
        assert_eq!(first["messages"][1]["text"], "🌱");
        assert_eq!(first["native_history"]["turns"][0]["entries"][0]["text"], "🌱");
        shared.handle_event(&session, Event::Snapshot(history("🌱")), &mut stream, &cancel);
        shared.handle_event(&session, Event::Text(" grows".into()), &mut stream, &cancel);
        let replay = shared.replay(&json!({
            "session_id":id,"last_sequence":first["last_sequence"],"replay_epoch":first["replay_epoch"]
        }), &client).await.unwrap();
        assert_eq!(replay["count"], 1);
        let unqualified = shared.replay(&json!({"session_id":id,"last_sequence":first["last_sequence"]}), &client).await.unwrap();
        assert_eq!(unqualified["snapshot_required"], true);
        assert_eq!(unqualified["events"], json!([]));
        let final_snapshot = shared.snapshot(&session, &client, false);
        assert_eq!(final_snapshot["messages"][1]["text"], "🌱 grows");
        assert_eq!(final_snapshot["last_sequence"], replay["last_sequence"]);
        assert_eq!(stream.offset, 8);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn snapshot_info_and_revision_describe_the_same_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let id = gateway.shared.library.create_session(None, None).unwrap().id;
        let session = gateway.shared.session(&id).await.unwrap();
        let revision = lock(&session.view).revision;
        lock(&session.config).model = revision.to_string();
        let stop = CancellationToken::new();
        let writer = std::thread::spawn({
            let stop = stop.clone();
            let session = session.clone();
            move || while !stop.is_cancelled() {
                let mut config = lock(&session.config);
                let mut view = lock(&session.view);
                view.revision += 1;
                config.model = view.revision.to_string();
            }
        });
        let client = peer(true);
        let consistent = (0..500).all(|_| {
            let snapshot = gateway.shared.snapshot(&session, &client, false);
            snapshot["info"]["model"] == snapshot["revision"].to_string()
        });
        stop.cancel();
        writer.join().unwrap();
        assert!(consistent, "snapshot returned the model from a different revision");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn model_options_report_the_catalog_authentication_outcome() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/accepted/models", get(|| async { axum::Json(json!({"data":[{"id":"fixture"}]})) }))
            .route("/refused/models", get(|| async { StatusCode::UNAUTHORIZED }))
            .route("/unavailable/models", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        for (route, authenticated) in [("accepted", Some(true)), ("refused", Some(false)), ("unavailable", None)] {
            let config = Config { base_url: format!("http://{address}/{route}"), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() };
            let profile = tempfile::tempdir().unwrap();
            let gateway = Gateway::start(GatewayConfig::new(profile.path(), config)).await.unwrap();
            let options = gateway.shared.dispatch("model.options", &json!({}), &peer(true)).await.unwrap();
            assert_eq!(options["providers"][0]["authenticated"], json!(authenticated), "{route}");
            gateway.shutdown().await.unwrap();
        }
        server.abort();
    }

    #[tokio::test]
    async fn bot_relay_doors_move_mail_between_the_mailbox_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        call("profiles.create", json!({"name":"work"})).await.unwrap();
        call("profiles.create", json!({"name":"other"})).await.unwrap();
        let root = dir.path().to_path_buf();
        let relay = root.join("bot_relay");

        // roster.sync drops invalid rows, dedupes first-wins, and replaces the file.
        let synced = call("bot_relay.roster.sync", json!({"agents":[
            {"profile":"default","handle":"hermes","connection_id":"conn-a","title":"First"},
            {"profile":"work","handle":"@workbot","connection_id":"conn-b","title":"Work bot"},
            {"profile":"default","handle":"hermes","connection_id":"conn-a","title":"Duplicate"},
            {"profile":"nohandle","connection_id":"conn-c"},
            {"profile":5,"handle":"numeric","connection_id":"conn-d"},
            {"profile":"../escape","handle":"escape","connection_id":"conn-e"},
            {"handle":"orphan","connection_id":"conn-f"},
            "not-a-row",
        ]})).await.unwrap();
        assert_eq!(synced, json!({"count":2}));
        let roster: Value = serde_json::from_str(&fs::read_to_string(relay.join("remote_roster.json")).unwrap()).unwrap();
        assert_eq!(roster["agents"].as_array().unwrap().len(), 2);
        assert_eq!(roster["agents"][0]["title"], "First");
        assert_eq!(roster["agents"][1]["handle"], "workbot");
        assert!(roster["updated_at"].as_i64().unwrap() > 0);
        assert_eq!(call("bot_relay.roster.sync", json!({"agents":[]})).await.unwrap(), json!({"count":0}));

        // outbox.drain claims parseable envelopes once; the unparseable file is
        // claimed too (upstream renames before parsing) but never returned.
        fs::create_dir_all(relay.join("outbox")).unwrap();
        let env = json!({"id":"env-1","from_profile":"work","from_handle":"work","target_connection":"conn-a","target_profile":"default","target_handle":"hermes","message":"hi there"});
        fs::write(relay.join("outbox/env-1.json"), env.to_string()).unwrap();
        fs::write(relay.join("outbox/broken.json"), "{not json").unwrap();
        let drained = call("bot_relay.outbox.drain", json!({})).await.unwrap();
        assert_eq!(drained["envelopes"].as_array().unwrap().len(), 1);
        assert_eq!(drained["envelopes"][0]["id"], "env-1");
        assert!(relay.join("claimed/env-1.json").is_file());
        assert!(relay.join("claimed/broken.json").is_file());
        assert_eq!(call("bot_relay.outbox.drain", json!({})).await.unwrap()["envelopes"].as_array().unwrap().len(), 0);

        // deliver queues an inbox envelope in the target home plus a sender
        // receipt; "hermes" is the default alias. No agent is claimed to run.
        let first = "0123456789abcdef0123456789abcdef";
        let receipt = call("bot_relay.deliver", json!({"id":first,"profile":"hermes","message":"Message from 🤖 Work (@work): first hello","from_profile":"work","from_handle":"work","from_connection":"conn-b"})).await.unwrap();
        assert_eq!(receipt["status"], "queued");
        assert_eq!(receipt["delivery_id"], first);
        assert!(Path::new(receipt["profile_home"].as_str().unwrap()).join(format!("bot_relay/inbox/{first}.json")).is_file());
        assert_eq!(receipt["session_id"], "");
        assert_eq!(receipt["admission_id"], Value::Null);
        assert_eq!(receipt["message"], "Message from 🤖 Work (@work): first hello");
        let inbox: Value = serde_json::from_str(&fs::read_to_string(relay.join(format!("inbox/{first}.json"))).unwrap()).unwrap();
        assert_eq!(inbox["profile"], "default");
        assert_eq!(inbox["from_handle"], "work");
        assert_eq!(inbox["from_connection"], "conn-b");
        let ledger: Value = serde_json::from_str(&fs::read_to_string(root.join(format!("runtime/bot_live_delivery/{first}.json"))).unwrap()).unwrap();
        assert_eq!(ledger["author"]["id"], "bot:work");
        assert_eq!(ledger["status"], "queued");

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let second = "fedcba9876543210fedcba9876543210";
        call("bot_relay.deliver", json!({"id":second,"profile":"other","message":"second hello","from_profile":"work"})).await.unwrap();
        assert!(root.join(format!("profiles/other/bot_relay/inbox/{second}.json")).is_file());

        // bot_delivery.list reads the sender's receipts newest first.
        let listed = call("bot_delivery.list", json!({"profile":"work"})).await.unwrap();
        assert_eq!(listed["sender"], "work");
        let rows = listed["deliveries"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["delivery_id"], second);
        assert_eq!(rows[0]["target"], "other");
        assert_eq!(rows[0]["target_handle"], "other");
        assert_eq!(rows[0]["state"], "queued");
        assert_eq!(rows[0]["preview"], "second hello");
        assert!(rows[0]["since"].as_f64().unwrap() > 0.0);
        assert_eq!(rows[1]["delivery_id"], first);
        assert_eq!(rows[1]["target"], "default");
        assert_eq!(rows[1]["target_handle"], "hermes");
        assert_eq!(rows[1]["preview"], "first hello");
        assert_eq!(call("bot_delivery.list", json!({})).await.unwrap()["deliveries"].as_array().unwrap().len(), 0);
        let listed_default = call("bot_delivery.list", json!({})).await.unwrap();
        assert_eq!(listed_default["sender"], "default");
        // Canonical non-local peers keep the doors (upstream's Desktop socket); none is PRIVATE-gated.
        assert!(shared.dispatch("bot_delivery.list", &json!({"profile":"work"}), &peer(false)).await.is_ok());

        let unknown = call("bot_delivery.list", json!({"profile":"ghost"})).await.unwrap_err();
        assert_eq!(unknown.code, 4092);
        assert_eq!(unknown.data["reason"], "unknown_profile");
        let unknown = call("bot_relay.deliver", json!({"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","profile":"ghost","message":"boo"})).await.unwrap_err();
        assert_eq!(unknown.code, 4092);
        assert_eq!(unknown.data["reason"], "unknown_profile");
        assert_eq!(call("bot_relay.deliver", json!({"id":"xyz","profile":"work","message":"boo"})).await.unwrap_err().code, 4090);
        assert_eq!(call("bot_relay.deliver", json!({"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","profile":"work"})).await.unwrap_err().code, 4090);

        // reply writes once (the first settled reply stands) and rejects unsafe ids.
        let reply_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        assert_eq!(call("bot_relay.reply", json!({"id":reply_id,"reply":"back at you"})).await.unwrap(), json!({"ok":true}));
        let reply: Value = serde_json::from_str(&fs::read_to_string(relay.join(format!("replies/{reply_id}.json"))).unwrap()).unwrap();
        assert_eq!(reply["reply"], "back at you");
        assert!(reply["updated_at"].as_i64().unwrap() > 0);
        call("bot_relay.reply", json!({"id":reply_id,"reply":"changed"})).await.unwrap();
        let again: Value = serde_json::from_str(&fs::read_to_string(relay.join(format!("replies/{reply_id}.json"))).unwrap()).unwrap();
        assert_eq!(again["reply"], "back at you");
        assert_eq!(call("bot_relay.reply", json!({"id":"../escape"})).await.unwrap_err().code, 4094);
        assert_eq!(call("bot_relay.reply", json!({})).await.unwrap_err().code, 4093);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn message_agent_dm_lands_in_bot_delivery_list_and_protocol_is_advertised() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        shared.dispatch("profiles.create", &json!({"name":"work"}), &local).await.unwrap();
        shared.dispatch("profiles.create", &json!({"name":"other"}), &local).await.unwrap();

        let listed = shared.dispatch("profiles.list", &json!({}), &local).await.unwrap();
        assert_eq!(listed["bot_mode_protocol"], true, "{listed}");

        // A DM sent through the engine's shared store (the message_agent tool
        // path) is visible to the existing gateway sender listing.
        let root = dir.path().to_path_buf();
        let sender_home = root.join("profiles/work");
        let mut chain = hermes_engine::bot_relay::DmChain::default();
        let ack = hermes_engine::bot_relay::send_dm(&sender_home, &mut chain, "other", "gateway-visible hello", "", "", true);
        assert_eq!(ack["status"], "queued", "{ack}");
        let deliveries_list = shared.dispatch("bot_delivery.list", &json!({"profile":"work"}), &local).await.unwrap();
        let rows = deliveries_list["deliveries"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{deliveries_list}");
        assert_eq!(rows[0]["delivery_id"], ack["delivery_id"]);
        assert_eq!(rows[0]["target"], "other");
        assert_eq!(rows[0]["state"], "queued");
        assert_eq!(rows[0]["preview"], "gateway-visible hello");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn bot_relay_cancel_and_settle_withdraw_queued_mail() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        call("profiles.create", json!({"name":"work"})).await.unwrap();
        call("profiles.create", json!({"name":"other"})).await.unwrap();
        let root = dir.path().to_path_buf();
        let other_home = root.join("profiles/other");
        let receipt_of = |id: &str| -> Value {
            serde_json::from_str(&fs::read_to_string(other_home.join(format!("runtime/bot_live_delivery/{id}.json"))).unwrap()).unwrap()
        };

        // Cancel withdraws only the sender's own queued delivery: the inbox
        // envelope goes, the receipt reads cancelled, and the sender listing
        // shows it as failed/cancelled. Re-cancelling answers finished.
        let first = "a".repeat(32);
        call("bot_relay.deliver", json!({"id":first,"profile":"other","message":"first hello","from_profile":"work"})).await.unwrap();
        assert!(other_home.join(format!("bot_relay/inbox/{first}.json")).is_file());
        let foreign = call("bot_relay.cancel", json!({"id":first,"author_id":"bot:other"})).await.unwrap_err();
        assert_eq!(foreign.code, 4091);
        assert_eq!(foreign.data["reason"], "permission_denied");
        let unproven = call("bot_relay.cancel", json!({"id":first})).await.unwrap_err();
        assert_eq!(unproven.code, 4091);
        let cancelled = call("bot_relay.cancel", json!({"id":first,"author_id":"bot:work"})).await.unwrap();
        assert_eq!(cancelled, json!({"delivery_id":first,"status":"cancelled","receipt_status":"cancelled"}));
        assert!(!other_home.join(format!("bot_relay/inbox/{first}.json")).exists());
        assert_eq!(receipt_of(&first)["status"], "cancelled");
        let listed = call("bot_delivery.list", json!({"profile":"work"})).await.unwrap();
        let rows = listed["deliveries"].as_array().unwrap();
        let row = rows.iter().find(|row| row["delivery_id"] == first).unwrap();
        assert_eq!(row["state"], "failed");
        assert_eq!(row["reason"], "cancelled");
        let again = call("bot_relay.cancel", json!({"id":first,"author_id":"work"})).await.unwrap();
        assert_eq!(again["status"], "finished");
        assert_eq!(again["receipt_status"], "cancelled");

        // A claimed envelope can no longer be withdrawn: stopping is noted
        // on the receipt and the claimed file stays put.
        let second = "b".repeat(32);
        call("bot_relay.deliver", json!({"id":second,"profile":"other","message":"second hello","from_profile":"work"})).await.unwrap();
        assert_eq!(hermes_engine::bot_relay::claim_inbox(&other_home).len(), 1);
        let stopping = call("bot_relay.cancel", json!({"id":second,"from_profile":"work"})).await.unwrap();
        assert_eq!(stopping["status"], "stopping");
        assert_eq!(stopping["receipt_status"], "claimed");
        assert_eq!(receipt_of(&second)["cancel_pending"], true);
        assert!(other_home.join(format!("bot_relay/inbox/claimed/{second}.json")).is_file());

        // Unknown and malformed ids refuse distinctly; an unknown target
        // profile scope answers like the sibling doors.
        let unknown_id = "e".repeat(64);
        let unknown = call("bot_relay.cancel", json!({"id":unknown_id,"author_id":"bot:work"})).await.unwrap_err();
        assert_eq!(unknown.code, 4094);
        assert_eq!(unknown.data["reason"], "not_found");
        assert_eq!(call("bot_relay.cancel", json!({"id":"xyz","author_id":"bot:work"})).await.unwrap_err().code, 4090);
        assert_eq!(call("bot_relay.cancel", json!({"profile":"ghost","id":second,"author_id":"bot:work"})).await.unwrap_err().code, 4092);

        // Settle finalizes a queued delivery as never sent, in the deliver
        // receipt shape; settling the terminal receipt again is a no-op read.
        let third = "c".repeat(32);
        call("bot_relay.deliver", json!({"id":third,"profile":"other","message":"third hello","from_profile":"work"})).await.unwrap();
        let settled = call("bot_relay.settle", json!({"id":third})).await.unwrap();
        assert_eq!(settled["status"], "failed");
        assert_eq!(settled["delivery_id"], third);
        assert_eq!(settled["reason"], "runtime_coordination_required");
        assert_eq!(settled["refused"], true);
        assert_eq!(settled["message"], "third hello");
        assert!(settled["profile_home"].as_str().unwrap().ends_with("profiles/other"), "{settled}");
        assert_eq!(settled["session_id"], "");
        assert_eq!(settled["admission_id"], Value::Null);
        assert!(!other_home.join(format!("bot_relay/inbox/{third}.json")).exists());
        assert_eq!(receipt_of(&third)["status"], "failed");
        let again = call("bot_relay.settle", json!({"id":third,"reason":"cancelled"})).await.unwrap();
        assert_eq!(again["status"], "failed");
        assert_eq!(again["reason"], "runtime_coordination_required");
        let listed = call("bot_delivery.list", json!({"profile":"work"})).await.unwrap();
        let row = listed["deliveries"].as_array().unwrap().iter().find(|row| row["delivery_id"] == third).unwrap().clone();
        assert_eq!(row["state"], "failed");
        assert_eq!(row["reason"], "runtime_coordination_required");

        // The delivery_id alias and an explicit reason ride along; unknown
        // ids and missing ids refuse like cancel's.
        let fourth = "d".repeat(32);
        call("bot_relay.deliver", json!({"id":fourth,"profile":"other","message":"fourth hello","from_profile":"work"})).await.unwrap();
        let settled = call("bot_relay.settle", json!({"delivery_id":fourth,"reason":"coordination_unavailable"})).await.unwrap();
        assert_eq!(settled["reason"], "coordination_unavailable");
        assert_eq!(call("bot_relay.settle", json!({"id":unknown_id})).await.unwrap_err().code, 4094);
        assert_eq!(call("bot_relay.settle", json!({})).await.unwrap_err().code, 4090);
        gateway.shutdown().await.unwrap();
    }

    fn peer(local_native: bool) -> Peer {
        Peer { id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native, provider_admin: local_native, verified_identity: None, member: None, principal: None, allow_unattached: false }
    }

    #[tokio::test]
    async fn session_control_reads_idle_and_drives_the_live_loop_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let local = peer(true);
        let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
        let sid = call("session.create", json!({"title":"Chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.resume", json!({"session_id":sid})).await.unwrap();

        // Idle read returns the upstream snapshot shape with empty state.
        let idle = call("session.control.read", json!({"session_id":sid})).await.unwrap();
        assert_eq!(idle["control"]["goal"], Value::Null);
        assert_eq!(idle["control"]["heartbeat"], Value::Null);
        assert_eq!(idle["control"]["loop"], Value::Null);
        assert_eq!(idle["control"]["revision"], "");
        assert_eq!(idle["control"]["updated_at"].as_f64(), Some(0.0));

        // Shape probes with {} fail on missing parameters, never -32601.
        let probe = call("session.control", json!({})).await.unwrap_err();
        assert_eq!(probe.code, 4004);
        assert!(probe.message.contains("action is required"), "{}", probe.message);
        let probe = call("session.control.read", json!({})).await.unwrap_err();
        assert_ne!(probe.code, -32601);
        assert!(probe.message.contains("session_id"), "{}", probe.message);

        // Unknown sessions error like prompt.receipt siblings (4004 not_found).
        let missing = call("session.control.read", json!({"session_id":"missing-session"})).await.unwrap_err();
        assert_eq!(missing.code, 4004);
        assert_eq!(missing.data["reason"], "not_found");
        let missing = call("session.control", json!({"session_id":"missing-session","action":"loop.pause"})).await.unwrap_err();
        assert_eq!(missing.code, 4004);
        assert_eq!(missing.data["reason"], "not_found");

        // Set a loop through the same slash path real clients use.
        let started = call("slash.exec", json!({"session_id":sid,"command":"/loop every 1h fixture loop --later --forever"})).await.unwrap();
        assert_eq!(started["result"]["loop"]["status"], "running");
        let active = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
        assert_eq!(active["loop"]["status"], "active");
        assert_eq!(active["loop"]["prompt"], "fixture loop");
        assert_eq!(active["loop"]["mode"], "interval");
        assert_eq!(active["loop"]["interval_seconds"].as_f64(), Some(3600.0));
        assert!(active["loop"]["next_due_at"].as_f64().is_some_and(|due| due > 0.0));
        assert!(!active["revision"].as_str().unwrap().is_empty());
        let reread = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
        assert_eq!(reread["revision"], active["revision"]);

        // loop.pause mutates the live loop state: the slash accessor real
        // clients (and the scheduler's due check) read now reports paused.
        let paused = call("session.control", json!({"session_id":sid,"action":"loop.pause"})).await.unwrap();
        assert_eq!(paused["control"]["loop"]["status"], "paused");
        assert_eq!(paused["control"]["loop"]["paused_reason"], "Paused by the operator");
        assert_eq!(paused["dispatch"]["type"], "exec");
        assert!(paused["dispatch"]["output"].as_str().unwrap().contains("paused"));
        assert_eq!(paused["dispatch"]["notice"], Value::Null);
        assert_eq!(paused["dispatch"]["message"], Value::Null);
        assert_eq!(paused["dispatch"]["display"], Value::Null);
        let slash = call("slash.exec", json!({"session_id":sid,"command":"/loop status"})).await.unwrap();
        assert_eq!(slash["result"]["loop"]["status"], "paused");
        let read_back = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
        assert_eq!(read_back["loop"]["status"], "paused");
        assert_ne!(read_back["revision"], active["revision"]);

        let resumed = call("session.control", json!({"session_id":sid,"action":"loop.resume"})).await.unwrap();
        assert_eq!(resumed["control"]["loop"]["status"], "active");

        // Goal actions drive the local goal state; over a plain loop they
        // leave it alone. Heartbeat has no local equivalent: refuse, never fake.
        for action in ["goal.pause", "goal.resume", "goal.clear", "goal.unwait"] {
            let acted = call("session.control", json!({"session_id":sid,"action":action})).await.unwrap();
            assert_eq!(acted["control"]["goal"], Value::Null, "{action}");
            assert_eq!(acted["control"]["loop"]["status"], "active", "{action}");
        }
        let subgoal = call("session.control", json!({"session_id":sid,"action":"subgoal.clear"})).await.unwrap_err();
        assert_eq!(subgoal.data["reason"], "goal_inactive");
        for action in ["heartbeat.pause", "heartbeat.resume", "heartbeat.clear"] {
            let refused = call("session.control", json!({"session_id":sid,"action":action})).await.unwrap_err();
            assert_eq!(refused.code, 4001, "{action}");
            assert_eq!(refused.data["reason"], "unsupported_control", "{action}");
        }
        let unknown = call("session.control", json!({"session_id":sid,"action":"loop.explode"})).await.unwrap_err();
        assert_eq!(unknown.code, 4004);
        assert!(unknown.message.contains("unknown action"), "{}", unknown.message);
        let gate = call("session.control", json!({"session_id":sid,"action":"goal.gate.add"})).await.unwrap_err();
        assert_eq!(gate.code, 4004);

        // Stop hides the loop from the snapshot, as upstream cleared state does.
        let stopped = call("session.control", json!({"session_id":sid,"action":"loop.stop"})).await.unwrap();
        assert_eq!(stopped["control"]["loop"], Value::Null);
        assert_eq!(stopped["control"]["revision"], "");
        let slash = call("slash.exec", json!({"session_id":sid,"command":"/loop status"})).await.unwrap();
        assert_eq!(slash["result"]["loop"]["status"], "stopped");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_control_drives_the_goal_lifecycle_and_it_survives_a_restart() {
        use crate::session_loop::{LoopCommand, LoopSpec};

        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let local = peer(true);
        let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
        let sid = call("session.create", json!({"title":"Goal control"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.resume", json!({"session_id":sid})).await.unwrap();

        // A goal through the same start path /goal uses; due in an hour so
        // the scheduler cannot fire a wakeup into this test.
        let session = gateway.shared.session(&sid).await.unwrap();
        let mut spec = LoopSpec::goal("Ship the fixture".into());
        spec.later = true;
        spec.interval_ms = Some(3_600_000);
        let started = gateway
            .shared
            .control_session_loop(session.clone(), LoopCommand::Start(spec), None)
            .await
            .unwrap();
        assert!(started["output"].as_str().unwrap().starts_with("Goal running"), "{}", started["output"]);
        drop(session);

        let active = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
        assert_eq!(active["goal"]["title"], "Ship the fixture");
        assert_eq!(active["goal"]["status"], "active");
        assert_eq!(active["goal"]["turns_used"], 0);
        assert_eq!(active["goal"]["max_turns"], 20);
        assert_eq!(active["goal"]["subgoals"], json!([]));
        assert_eq!(active["goal"]["gates"], json!([]));
        assert_eq!(active["goal"]["contract"]["outcome"], "");
        assert_eq!(active["goal"]["criteria"].as_array().unwrap().len(), 1);
        assert_eq!(active["goal"]["criteria"][0]["text"], "Ship the fixture");
        assert_eq!(active["goal"]["criteria"][0]["evidence"], Value::Null);
        assert_eq!(active["goal"]["revision"], 1);
        assert_eq!(active["goal"]["parked"], Value::Null);
        assert!(active["goal"].get("wait_barrier").is_none());
        assert!(!active["revision"].as_str().unwrap().is_empty());
        assert!(active["updated_at"].as_f64().is_some_and(|updated| updated > 0.0));
        let reread = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
        assert_eq!(reread["revision"], active["revision"]);

        // Subgoal edits append criteria; the snapshot revision moves with them.
        let added = call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"  Tests pass  "}})).await.unwrap();
        assert_eq!(added["dispatch"]["type"], "exec");
        assert_eq!(added["control"]["goal"]["subgoals"], json!(["Tests pass"]));
        assert_eq!(added["control"]["goal"]["criteria"].as_array().unwrap().len(), 2);
        assert_eq!(added["control"]["goal"]["criteria"][1]["text"], "Tests pass");
        assert_eq!(added["control"]["goal"]["revision"], 2);
        assert_ne!(added["control"]["revision"], active["revision"]);

        // Kept validation: blank text and a zero index never reach the state.
        let blank = call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"  "}})).await.unwrap_err();
        assert_eq!(blank.code, 4004);
        let zero = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":0}})).await.unwrap_err();
        assert_eq!(zero.code, 4004);
        let bounds = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":99}})).await.unwrap_err();
        assert_eq!(bounds.data["reason"], "invalid_params");
        assert!(bounds.message.contains("Choose a criterion"), "{}", bounds.message);

        // Pause suspends the goal and drops any barrier; resume reactivates it.
        let paused = call("session.control", json!({"session_id":sid,"action":"goal.pause"})).await.unwrap();
        assert_eq!(paused["control"]["goal"]["status"], "paused");
        assert_eq!(paused["control"]["goal"]["paused_reason"], "Paused by the operator");
        assert_eq!(paused["control"]["goal"]["parked"], Value::Null);
        assert_eq!(paused["control"]["loop"]["status"], "paused");
        let unwaited = call("session.control", json!({"session_id":sid,"action":"goal.unwait"})).await.unwrap();
        assert_eq!(unwaited["control"]["goal"]["status"], "paused");

        let resumed = call("session.control", json!({"session_id":sid,"action":"goal.resume"})).await.unwrap();
        assert_eq!(resumed["control"]["goal"]["status"], "active");
        assert_eq!(resumed["control"]["goal"]["parked"], Value::Null);
        // Re-pause at once so no wakeup can fire into the rest of the test.
        call("session.control", json!({"session_id":sid,"action":"goal.pause"})).await.unwrap();

        // Subgoal indexes count added criteria: 1 is the first added one.
        let removed = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":1}})).await.unwrap();
        assert_eq!(removed["control"]["goal"]["subgoals"], json!([]));
        assert_eq!(removed["control"]["goal"]["criteria"].as_array().unwrap().len(), 1);
        call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"Announce it"}})).await.unwrap();
        let cleared = call("session.control", json!({"session_id":sid,"action":"subgoal.clear"})).await.unwrap();
        assert_eq!(cleared["control"]["goal"]["criteria"].as_array().unwrap().len(), 1);
        let bounds = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":1}})).await.unwrap_err();
        assert_eq!(bounds.data["reason"], "invalid_params");

        // The goal persists inside the loop state across a gateway restart.
        gateway.shutdown().await.unwrap();
        let config2 = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway2 = Gateway::start(GatewayConfig::new(dir.path(), config2)).await.unwrap();
        let local2 = peer(true);
        gateway2.shared.dispatch("session.resume", &json!({"session_id":sid}), &local2).await.unwrap();
        let restored = gateway2.shared.dispatch("session.control.read", &json!({"session_id":sid}), &local2).await.unwrap()["control"].clone();
        assert_eq!(restored["goal"]["title"], "Ship the fixture");
        assert_eq!(restored["goal"]["status"], "paused");
        assert_eq!(restored["goal"]["criteria"].as_array().unwrap().len(), 1);
        assert_eq!(restored["goal"]["criteria"][0]["text"], "Ship the fixture");

        // Clear removes the goal; a later resume has nothing to resume.
        let cleared = gateway2.shared.dispatch("session.control", &json!({"session_id":sid,"action":"goal.clear"}), &local2).await.unwrap();
        assert_eq!(cleared["control"]["goal"], Value::Null);
        assert_eq!(cleared["control"]["loop"], Value::Null);
        assert_eq!(cleared["control"]["revision"], "");
        let resumed = gateway2.shared.dispatch("session.control", &json!({"session_id":sid,"action":"goal.resume"}), &local2).await.unwrap();
        assert_eq!(resumed["control"]["goal"], Value::Null);
        gateway2.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cron_manage_keeps_the_limit_and_zone_it_is_given_and_never_guesses_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let call = |params: Value| { let shared = gateway.shared.clone(); async move { shared.dispatch("cron.manage", &params, &peer(true)).await } };
        let error = call(json!({"action":"create","name":"finite","prompt":"sample","repeat":4_294_967_296_u64})).await.unwrap_err();
        assert!(error.message.contains("repeat"), "{}", error.message);
        assert!(call(json!({"action":"create","name":"finite","prompt":"sample","repeat":"three"})).await.is_err());
        assert!(gateway.shared.scheduler.jobs().unwrap().is_empty());
        call(json!({"action":"create","name":"daily","prompt":"sample","repeat":3,"timezone":"Australia/Sydney"})).await.unwrap();
        let job = gateway.shared.scheduler.jobs().unwrap().pop().unwrap();
        assert_eq!((job.timezone(), job.repeat.times), ("Australia/Sydney", Some(3)));
        assert!(call(json!({"action":"create","name":"bad zone","prompt":"sample","timezone":"Mars/Base"})).await.is_err());
        call(json!({"action":"create","name":"daily","prompt":"another"})).await.unwrap();
        let error = call(json!({"action":"pause","name":"daily"})).await.unwrap_err();
        assert!(error.message.contains("Several jobs"), "{}", error.message);
        assert!(gateway.shared.scheduler.jobs().unwrap().iter().all(|job| job.enabled), "neither was paused");
        call(json!({"action":"pause","name":job.id})).await.unwrap();
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cron_manage_refuses_a_new_run_after_the_owner_starts_draining() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let job = gateway.shared.scheduler.create(cron::Draft {
            prompt: "report".into(), paused: true, ..Default::default()
        }, chrono::Utc::now()).unwrap();
        {
            let _admissions = lock(&gateway.shared.admissions);
            gateway.shared.shutdown.cancel();
        }
        let error = gateway.shared.dispatch("cron.manage", &json!({"action":"run","name":job.id}), &peer(true)).await.unwrap_err();
        assert!(error.message.contains("shutting down"));
        assert!(gateway.shared.scheduler.runs(&job.id).unwrap().is_empty());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn native_cron_submit_status_and_cancel_match_the_admission_contract() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let local = peer(true);
        let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

        // Draft form: creates the job a `cron.manage` list then shows.
        let created = call("cron.submit", json!({"name":"daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
        let job_id = created["job_id"].as_str().unwrap().to_owned();
        assert_eq!(created["id"], job_id);
        assert_eq!(created["job"]["name"], "daily");
        let listed = call("cron.manage", json!({"action":"list"})).await.unwrap();
        assert!(listed["jobs"].as_array().unwrap().iter().any(|job| job["job_id"] == job_id));

        let empty = call("cron.status", json!({"job_id":job_id})).await.unwrap();
        assert_eq!(empty["status"], "missing");
        assert_eq!(empty["runs"].as_array().unwrap().len(), 0);
        assert_eq!(empty["job"]["job_id"], job_id);

        let missing = call("cron.status", json!({"job_id":"no-such-job"})).await.unwrap_err();
        assert_eq!(missing.code, 4004, "{}", missing.message);

        // Admission form: one firing under the caller's request identity.
        let admitted = call("cron.submit", json!({"job_id":job_id,"request_id":"req-1","extra_prompt":null})).await.unwrap();
        let admission_id = admitted["admission_id"].as_str().unwrap().to_owned();
        let session_id = admitted["session_id"].as_str().unwrap().to_owned();
        assert_eq!(admitted["run_id"], admission_id);
        let again = call("cron.submit", json!({"job_id":job_id,"request_id":"req-1","extra_prompt":null})).await.unwrap();
        assert_eq!(again["admission_id"], admission_id, "the same request identity admits once");

        let observed = call("cron.status", json!({"session_id":session_id,"admission_id":admission_id})).await.unwrap();
        assert!(matches!(observed["status"].as_str().unwrap(), "queued" | "started" | "terminal"));
        assert_eq!(observed["job"]["job_id"], job_id);
        // Nothing listens at the fixture address, so the run settles terminal.
        let terminal = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let status = call("cron.status", json!({"job_id":job_id})).await.unwrap();
                if status["status"] == "terminal" { break status; }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.unwrap();
        assert!(terminal["result"].is_array());

        // Cancelling a terminal admission leaves it terminal, in upstream shape.
        assert_eq!(call("cron.cancel", json!({"session_id":session_id,"admission_id":admission_id})).await.unwrap(), json!({"ok":true}));
        assert_eq!(call("cron.status", json!({"job_id":job_id})).await.unwrap()["status"], "terminal");
        // A mismatched session or unknown admission is permission_denied, as upstream.
        assert_eq!(call("cron.status", json!({"session_id":"other","admission_id":admission_id})).await.unwrap_err().code, 4403);
        assert_eq!(call("cron.cancel", json!({"session_id":session_id,"admission_id":"unknown"})).await.unwrap_err().code, 4403);

        // Wrong peer: reads pass, writes need the private local client, like cron.manage.
        let other = peer(false);
        assert!(gateway.shared.dispatch("cron.status", &json!({"job_id":job_id}), &other).await.is_ok());
        for (method, params) in [
            ("cron.submit", json!({"name":"x","prompt":"y","schedule":"0 9 * * *"})),
            ("cron.cancel", json!({"run_id":admission_id})),
            ("cron.recover", json!({})),
        ] {
            assert_eq!(gateway.shared.dispatch(method, &params, &other).await.unwrap_err().code, 4403, "{method}");
        }
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn native_cron_submit_applies_extra_prompt_once_and_recover_refuses_a_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let local = peer(true);
        let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

        let created = call("cron.submit", json!({"name":"extra-daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
        let job_id = created["job_id"].as_str().unwrap().to_owned();

        // The store caps trigger identities at 200 bytes, so a 201-byte
        // request_id is invalid_params here, not an internal error later.
        let too_long = call("cron.submit", json!({"job_id":job_id,"request_id":"x".repeat(201),"extra_prompt":null})).await.unwrap_err();
        assert_eq!(too_long.code, -32602, "{}", too_long.message);

        let admitted = call("cron.submit", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_ONE"})).await.unwrap();
        let admission_id = admitted["admission_id"].as_str().unwrap().to_owned();
        let session_id = admitted["session_id"].as_str().unwrap().to_owned();
        assert_eq!(admitted["job"]["prompt_preview"], "report\n\nEXTRA_ONE");
        let again = call("cron.submit", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_TWO"})).await.unwrap();
        assert_eq!(again["admission_id"], admission_id, "the same request identity admits once, first extra included");

        // The firing's own turn carries the job prompt plus the extra.
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let status = call("cron.status", json!({"job_id":job_id})).await.unwrap();
                if status["status"] == "terminal" { break status; }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.unwrap();
        let history_dir = gateway.shared.library.session_dir(&session_id).unwrap();
        let history = read_history(&history_dir).unwrap();
        assert!(history.turns.iter().any(|turn| turn.prompt == "report\n\nEXTRA_ONE"), "turn prompts: {:?}", history.turns.iter().map(|turn| turn.prompt.as_str()).collect::<Vec<_>>());

        // Identity recover with the admitted extra observes the firing;
        // a different (or missing) extra is an admission conflict.
        let recovered = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_ONE"})).await.unwrap();
        assert_eq!(recovered["status"], "terminal");
        let conflict = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_TWO"})).await.unwrap_err();
        assert_eq!(conflict.code, 4001, "{}", conflict.message);
        assert_eq!(conflict.data["reason"], "admission_conflict");
        let missing_extra = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req"})).await.unwrap_err();
        assert_eq!(missing_extra.data["reason"], "admission_conflict");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn native_cron_cancel_settles_a_queued_run_and_leaves_terminal_runs() {
        use hermes_engine::cron::{Outcome, RunStatus};
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        // Hold the scheduler itself so the queued claim cannot start before the cancel lands.
        let original = gateway.scheduler_task.take().unwrap();
        original.abort();
        let _ = original.await;
        let local = peer(true);
        let store = &gateway.shared.scheduler;
        let job = store.create(cron::Draft { prompt: "queued".into(), paused: true, ..Default::default() }, chrono::Utc::now()).unwrap();
        let claim = store.claim_gateway_now(&job.id, "cancel-queued", chrono::Utc::now()).unwrap();
        let cancelled = gateway.shared.dispatch("cron.cancel", &json!({"run_id":claim.run.id}), &local).await.unwrap();
        assert_eq!(cancelled["ok"], true);
        assert!(store.runs(&job.id).unwrap()[0].cancel_requested);
        // Restart the loop: it observes the latch and settles the queued run cancelled.
        let restarted = scheduler::start(gateway.shared.clone(), store.clone());
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if store.runs(&job.id).unwrap()[0].status == RunStatus::Cancelled { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap();

        let done = store.create(cron::Draft { prompt: "done".into(), paused: true, ..Default::default() }, chrono::Utc::now()).unwrap();
        let finished = store.claim_gateway_now(&done.id, "already-done", chrono::Utc::now()).unwrap();
        store.finish(&finished, Outcome::Completed { output: "done".into() }, chrono::Utc::now()).unwrap();
        let after = gateway.shared.dispatch("cron.cancel", &json!({"run_id":finished.run.id}), &local).await.unwrap();
        assert_eq!(after["status"], "terminal");
        assert_eq!(store.runs(&done.id).unwrap()[0].status, RunStatus::Completed);

        assert_eq!(gateway.shared.dispatch("cron.cancel", &json!({"run_id":"unknown-run"}), &local).await.unwrap_err().code, 4004);
        restarted.abort();
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn native_cron_recover_settles_stuck_runs_and_skips_uncertain_admissions() {
        use axum::{Json, Router, routing::post};
        use hermes_engine::cron::RunStatus;
        use tokio::net::TcpListener;

        async fn model(Json(_request): Json<Value>) -> Json<Value> {
            Json(json!({"choices":[{"message":{"content":"done"}}]}))
        }

        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/v1/chat/completions", post(model))).await.unwrap();
        });
        let config = Config { base_url: base, model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        // The scan must not race the live loop; drive the store directly, as scheduler tests do.
        let scheduler_task = gateway.scheduler_task.take().unwrap();
        scheduler_task.abort();
        let _ = scheduler_task.await;
        let local = peer(true);
        let store = &gateway.shared.scheduler;
        let now = chrono::Utc::now();

        // Stuck: chat bound, then deleted.
        let deleted_job = store.create(cron::Draft { prompt: "deleted".into(), paused: true, ..Default::default() }, now).unwrap();
        let deleted = store.claim_gateway_now(&deleted_job.id, "recover-deleted", now).unwrap();
        let deleted_chat = gateway.shared.library.create_background_session("Run chat", "recover-deleted", |_| Ok(())).unwrap();
        store.bind_gateway_session(&deleted.run.id, &deleted_chat.id).unwrap();
        store.begin(&deleted, now).unwrap();
        gateway.shared.library.set_session_flags(&deleted_chat.id, Some(true), None).unwrap();
        gateway.shared.library.delete_archived(&deleted_chat.id).unwrap();

        // Stuck: running with no chat ever bound.
        let unbound_job = store.create(cron::Draft { prompt: "unbound".into(), paused: true, ..Default::default() }, now).unwrap();
        let unbound = store.claim_gateway_now(&unbound_job.id, "recover-unbound", now).unwrap();
        store.begin(&unbound, now).unwrap();

        // Uncertain: a saved admission still started, mirroring the scheduler fixture.
        let uncertain_job = store.create(cron::Draft { prompt: "scheduled".into(), paused: true, ..Default::default() }, now).unwrap();
        let uncertain = store.claim_gateway_now(&uncertain_job.id, "recover-uncertain", now).unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let chat = gateway.shared.library.create_background_session(
            "Run · scheduled", &format!("scheduled-run:{}", uncertain.run.id),
            |summary| Settings { source: "scheduled".into(), cwd: Some(workspace.clone()), model: Some("fixture".into()), ..Default::default() }.save(&summary.directory)).unwrap();
        store.bind_gateway_session(&uncertain.run.id, &chat.id).unwrap();
        let session = gateway.shared.session(&chat.id).await.unwrap();
        store.begin(&uncertain, now).unwrap();
        let submission = format!("cron:{}", uncertain.run.id);
        gateway.shared.submit_background(session.clone(), "scheduled".into(), submission.clone(), false, false).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while gateway.shared.submission_receipt(&session, &submission).is_none_or(|receipt| receipt["status"] != "terminal") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let workers = std::mem::take(&mut *lock(&gateway.shared.turns));
        for worker in workers { worker.await.unwrap(); }
        let path = session.dir.clone();
        gateway.shared.sessions.lock().await.remove(&chat.id);
        drop(session);
        let mut record = hermes_engine::conversation_json(&path).unwrap().unwrap();
        record["authority"]["receipts"][0]["status"] = json!("started");
        record["authority"]["receipts"][0]["outcome"] = Value::Null;
        record["authority"]["receipts"][0]["result"] = Value::Null;
        record["turns"][0]["status"] = json!({"state":"running"});
        hermes_engine::restore_conversation(&path, record.clone()).unwrap();

        let recovered = gateway.shared.dispatch("cron.recover", &json!({}), &local).await.unwrap();
        assert_eq!(recovered["recovered"], 2, "{recovered}");
        assert_eq!(recovered["skipped_uncertain"], 1, "{recovered}");
        let settled: Vec<&str> = recovered["settled_run_ids"].as_array().unwrap().iter().map(|id| id.as_str().unwrap()).collect();
        assert!(settled.contains(&deleted.run.id.as_str()) && settled.contains(&unbound.run.id.as_str()));
        let deleted_run = store.runs(&deleted_job.id).unwrap().into_iter().next().unwrap();
        assert_eq!(deleted_run.status, RunStatus::Failed);
        assert!(deleted_run.error.unwrap().contains("chat was deleted"));
        let unbound_run = store.runs(&unbound_job.id).unwrap().into_iter().next().unwrap();
        assert_eq!(unbound_run.status, RunStatus::Failed);
        assert!(unbound_run.error.unwrap().contains("before this run's chat was bound"));
        assert_eq!(store.runs(&uncertain_job.id).unwrap()[0].status, RunStatus::Running, "uncertain admission untouched");
        assert_eq!(hermes_engine::conversation_json(&path).unwrap().unwrap(), record);

        // Upstream form: re-observe by request identity, or answer missing.
        let observed = gateway.shared.dispatch("cron.recover",
            &json!({"job_id":uncertain_job.id,"request_id":"recover-uncertain","extra_prompt":null}), &local).await.unwrap();
        assert_eq!(observed["status"], "started");
        assert_eq!(observed["admission_id"], uncertain.run.id);
        assert_eq!(observed["job"]["job_id"], uncertain_job.id);
        let missing = gateway.shared.dispatch("cron.recover",
            &json!({"job_id":deleted_job.id,"request_id":"never-admitted","extra_prompt":null}), &local).await.unwrap();
        assert_eq!(missing, json!({"status":"missing","result":null}));

        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_chat_reopens_after_its_profile_folder_moves() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let (before, after) = (dir.path().join("work"), dir.path().join("office"));
        let gateway = Gateway::start(GatewayConfig::new(&before, config.clone())).await.unwrap();
        let local = peer(true);
        let session = gateway.shared.dispatch("session.create", &json!({"title":"Chat"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        // Renaming saves the chat's settings, with its workspace's absolute path.
        gateway.shared.dispatch("session.title", &json!({"session_id":session,"title":"Renamed"}), &local).await.unwrap();
        gateway.shared.dispatch("session.close", &json!({"session_id":session}), &local).await.unwrap();
        gateway.shutdown().await.unwrap();
        // As a profile rename does.
        fs::rename(&before, &after).unwrap();
        let gateway = Gateway::start(GatewayConfig::new(&after, config)).await.unwrap();
        gateway.shared.dispatch("session.resume", &json!({"session_id":session}), &local).await.unwrap();
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reopening_keeps_an_existing_workspace_with_a_matching_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
        let root = dir.path().join("profile");
        let gateway = Gateway::start(GatewayConfig::new(&root, config.clone())).await.unwrap();
        let peer = peer(true);
        let created = gateway.shared.dispatch("session.create", &json!({}), &peer).await.unwrap();
        let id = created["session_id"].as_str().unwrap();
        gateway.shared.dispatch("session.close", &json!({"session_id":id}), &peer).await.unwrap();
        gateway.shutdown().await.unwrap();

        let workspace = dir.path().join("custom").join("sessions").join(id).join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let session = Library::open(&root).unwrap().session(id).unwrap();
        let mut settings = Settings::read(&session.directory).unwrap();
        settings.cwd = Some(workspace.clone());
        settings.save(&session.directory).unwrap();

        let reopened = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
        let snapshot = reopened.shared.dispatch("session.resume", &json!({"session_id":id}), &peer).await.unwrap();
        assert_eq!(Path::new(snapshot["info"]["cwd"].as_str().unwrap()), workspace);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn the_chat_list_says_which_chats_are_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let local = peer(true);
        let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await.unwrap();
        let pinned = call("session.create", json!({"title":"Pinned"})).await["session_id"].as_str().unwrap().to_owned();
        call("session.create", json!({"title":"Loose"})).await;
        call("catalog.session.set", json!({"session_id":pinned,"pinned":true})).await;
        let rows = call("session.list", json!({"scope":"stored"})).await;
        let pin = |title: &str| rows["sessions"].as_array().unwrap().iter().find(|row| row["title"] == title).unwrap()["pinned"].clone();
        assert_eq!((pin("Pinned"), pin("Loose")), (json!(true), json!(false)));
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn every_advertised_method_answers_in_its_published_shape() {
        use hermes_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Design");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("notes.md"), "x").unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        let made = call("projects.create", json!({"name":"Design work","folders":[folder],"use":true})).await.unwrap();
        let id = made["project"]["id"].as_str().unwrap().to_owned();
        assert_eq!(call("projects.list", json!({})).await.unwrap()["active_id"], id);
        assert_eq!(call("projects.update", json!({"id":id,"name":"Renamed"})).await.unwrap()["project"]["name"], "Renamed");
        assert_eq!(call("projects.get", json!({"id":id})).await.unwrap()["project"]["name"], "Renamed");
        assert_eq!(call("projects.for_cwd", json!({"cwd":folder})).await.unwrap()["project"]["id"], id);
        assert_eq!(call("complete.path", json!({"cwd":folder,"word":"@no"})).await.unwrap()["items"][0]["text"], "notes.md");
        call("projects.set_active", json!({"id":null})).await.unwrap();
        let node = call("projects.project_sessions", json!({"project_id":id})).await.unwrap()["project"].clone();
        assert_eq!(node["id"], id);
        assert_eq!(node["sessionCount"].as_u64(), Some(0));
        let deleted = call("projects.delete", json!({"id":id})).await.unwrap();
        assert_eq!(deleted["projects"], json!([]));
        assert_eq!(deleted["active_id"], json!(null));

        assert!(call("profiles.create", json!({"name":"work","soul":"Be brief."})).await.unwrap()["soul_written"] == true);
        assert_eq!(call("profiles.describe", json!({"name":"work"})).await.unwrap()["soul"], "Be brief.");
        assert!(call("profiles.list", json!({})).await.unwrap()["profiles"].as_array().unwrap().iter().any(|p| p["name"] == "work"));
        assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "smart");
        assert_eq!(call("config.set", json!({"key":"approval_mode","value":"smart"})).await.unwrap()["value"], "smart");

        // Spawn-tree snapshots: list answers {} in the loop below, but save and
        // load need their arguments exercised here.
        let tree = call("spawn_tree.save", json!({"session_id":"shape","finished_at":1700000100.0,"label":"shape run","subagents":[{"id":"a"}]})).await.unwrap();
        assert_eq!(call("spawn_tree.load", json!({"path":tree["path"].clone()})).await.unwrap()["label"], "shape run");
        let trees = call("spawn_tree.list", json!({"session_id":"shape"})).await.unwrap();
        assert_eq!(trees["entries"].as_array().unwrap().len(), 1);
        assert_eq!(trees["entries"][0]["path"], tree["path"]);

        let job = call("cron.manage", json!({"action":"create","name":"daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
        assert_eq!(job["jobs"][0]["name"], "daily");
        assert_eq!(call("cron.manage", json!({"action":"pause","name":"daily"})).await.unwrap()["jobs"][0]["enabled"], false);
        assert_eq!(call("cron.manage", json!({"action":"remove","name":"daily"})).await.unwrap()["count"], 0);

        let session = call("session.create", json!({"title":"Chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.resume", json!({"session_id":session})).await.unwrap();
        let of = || json!({"session_id":session});
        assert_eq!(call("session.most_recent", json!({})).await.unwrap()["session_id"], session);
        assert_eq!(call("session.usage", of()).await.unwrap()["context_estimated"], true);
        assert_eq!(call("session.context_breakdown", of()).await.unwrap()["categories"].as_array().unwrap().len(), 4);
        assert_eq!(call("session.compress", of()).await.unwrap()["status"], "noop");
        assert_eq!(call("rollback.list", of()).await.unwrap()["enabled"], false);
        call("session.close", of()).await.unwrap();
        assert_eq!(call("session.archive", of()).await.unwrap()["archived"], true);
        assert_eq!(call("session.delete", of()).await.unwrap()["deleted"], session);

        // Its url and outcome are required, as upstream's FreeTierChallengeResultParams.
        assert!(call("free_tier.challenge_result", json!({"url":"https://challenge.example/a","outcome":"closed"})).await.unwrap()["accepted"].is_boolean());
        // The screen's lease: one viewer takes over, and the public view never carries its id.
        let taken = call("display.lease.acquire", json!({"viewer_id":"viewer-a"})).await.unwrap();
        assert_eq!(taken["lease"]["holder"], "human");
        assert!(taken["lease"]["viewer_id"].is_null());
        assert_eq!(call("display.status", json!({})).await.unwrap()["lease"]["holder"], "human");
        assert_eq!(call("display.thumbnail", json!({})).await.unwrap()["available"], false);
        assert_eq!(call("display.lease.release", json!({"viewer_id":"viewer-a"})).await.unwrap()["lease"]["holder"], "agent");
        // Starting needs a Linux host with Xvnc and Xfce, which this test does not assume.
        let store = Store::new(shared.library.root());
        let propose = |name: &str| {
            store
                .propose(vec![Operation {
                    name: name.into(),
                    action: SkillAction::Create,
                    expected_revision: None,
                    files: vec![FileEdit::Put {
                        path: "SKILL.md".into(),
                        content: format!(
                            "---\nname: {name}\ndescription: Method fixture\n---\nReview this procedure.\n"
                        ),
                    }],
                }])
                .unwrap()
        };
        let review = propose("method-fixture");
        assert_eq!(
            call("skill.review.list", json!({})).await.unwrap()["reviews"][0]["id"],
            review.id
        );
        assert_eq!(
            call("skill.review.get", json!({"proposal_id":review.id})).await.unwrap()["revision"],
            review.revision
        );
        let decision = json!({"proposal_id":review.id,"expected_revision":review.revision});
        assert_eq!(call("skill.review.approve", decision).await.unwrap()["status"], "approved");
        let protection = json!({"name":"method-fixture","expected_revision":1,"protected":true});
        assert_eq!(call("skill.protect", protection).await.unwrap()["protected"], true);
        let pinned = json!({"name":"method-fixture","expected_revision":2,"pinned":true});
        assert_eq!(call("skill.curator.pin", pinned).await.unwrap()["pinned"], true);
        let policy = json!({"idle_seconds":30,"interval_seconds":60,"stale_days":14,"archive_days":30});
        assert_eq!(call("skill.curator.configure", json!({"policy":policy})).await.unwrap()["policy"], policy);
        let graph = call("skill.learning.graph", json!({"name":"method-fixture"})).await.unwrap();
        assert_eq!(graph["skills"][0]["id"], "method-fixture");
        assert_eq!(graph["skills"][0]["pinned"], true);
        let restorable = propose("restore-fixture");
        store.resolve(&restorable.id, &restorable.revision, true).unwrap();
        let archive = store.propose(vec![Operation {
            name: "restore-fixture".into(),
            action: SkillAction::Archive,
            expected_revision: Some(1),
            files: vec![],
        }]).unwrap();
        store.resolve(&archive.id, &archive.revision, true).unwrap();
        assert_eq!(call("skill.curator.restore", json!({"name":"restore-fixture","expected_revision":2})).await.unwrap()["archived"], false);
        let review = propose("rejection-fixture");
        let decision = json!({"proposal_id":review.id,"expected_revision":review.revision});
        assert_eq!(call("skill.review.reject", decision).await.unwrap()["status"], "rejected");

        // Bot-relay deliver/reply need their envelope arguments exercised here;
        // roster.sync, outbox.drain, and bot_delivery.list answer {} in the loop.
        let relay_id = "0123456789abcdef0123456789abcdef";
        let delivered = call("bot_relay.deliver", json!({"id":relay_id,"profile":"work","message":"shape check"})).await.unwrap();
        assert_eq!(delivered["status"], "queued");
        assert_eq!(delivered["delivery_id"], relay_id);
        assert_eq!(call("bot_relay.reply", json!({"id":relay_id,"reply":"shape reply"})).await.unwrap(), json!({"ok":true}));
        let cancel_id = "c".repeat(32);
        call("bot_relay.deliver", json!({"id":cancel_id,"profile":"work","message":"shape cancel","from_profile":"work"})).await.unwrap();
        assert_eq!(call("bot_relay.cancel", json!({"id":cancel_id,"author_id":"bot:work"})).await.unwrap()["status"], "cancelled");
        let settle_id = "d".repeat(32);
        call("bot_relay.deliver", json!({"id":settle_id,"profile":"work","message":"shape settle","from_profile":"work"})).await.unwrap();
        assert_eq!(call("bot_relay.settle", json!({"id":settle_id})).await.unwrap()["reason"], "runtime_coordination_required");

        let unanswered = [
            "llm.oneshot", "command.resolve", "skill.curator.consolidate",
            "free_tier.challenge_result", "display.start", "display.lease.acquire",
        ];
        let exercised_with_arguments = [
            "cron.cancel", "cron.recover", "cron.status", "cron.submit",
            "bot_relay.cancel", "bot_relay.deliver", "bot_relay.reply", "bot_relay.settle",
            "config.get", "config.set", "tools.configure",
            "profiles.configure", "profiles.create", "profiles.get_asset", "profiles.set_asset", "projects.archive", "projects.create", "projects.delete", "projects.project_sessions", "projects.update", "projects.get",
            "skill.curator.configure", "skill.curator.pin", "skill.curator.restore",
            "skill.protect", "skill.review.get", "skill.review.approve", "skill.review.reject",
            "spawn_tree.load", "spawn_tree.save",
        ];
        for method in METHODS.iter().filter(|name| !name.starts_with("session.") && !name.starts_with("rollback.") && !unanswered.contains(name)
            && !exercised_with_arguments.contains(name))
        {
            call(method, json!({})).await.unwrap_or_else(|error| panic!("{method}: {}", error.message));
        }

        // Another authenticated client may look, and may not change the profile.
        let other = peer(false);
        for (method, params) in [("projects.create", json!({"folders":[folder]})), ("profiles.create", json!({"name":"x"})), ("cron.manage", json!({"action":"run","name":"a"})), ("session.delete", of())] {
            assert!(shared.dispatch(method, &params, &other).await.is_err(), "{method}");
        }
        assert!(shared.dispatch("projects.list", &json!({}), &other).await.is_ok());
        assert!(shared.dispatch("skill.learning.graph", &json!({}), &other).await.is_err());
        assert!(shared.dispatch("skill.curator.status", &json!({}), &other).await.is_err());
        assert_eq!(METHODS.len(), METHODS.iter().collect::<std::collections::BTreeSet<_>>().len());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn events_stats_counts_replay_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        let empty = call("session.events.stats", json!({})).await.unwrap();
        assert_eq!(empty["sessions"], 0);
        assert_eq!(empty["events"], 0);
        assert_eq!(empty["bytes"], 0);
        assert_eq!(empty["max_per_session"], 512);
        assert_eq!(empty["max_bytes_per_session"], 524_288);
        assert_eq!(empty["max_bytes_process"], 33_554_432);

        let id = call("session.create", json!({"title":"Stats"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        let session = shared.session(&id).await.unwrap();
        shared.emit(&session, "message.delta", json!({"text":"hi"}));
        shared.emit(&session, "message.done", json!({"text":"done"}));

        let stats = call("session.events.stats", json!({"profile":null})).await.unwrap();
        let replayed = call("session.events.since", json!({"session_id":id})).await.unwrap();
        assert_eq!(stats["sessions"], 1);
        assert_eq!(stats["events"], replayed["count"]);
        assert!(stats["bytes"].as_u64().unwrap() > 0);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_detach_hands_back_without_closing() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let viewer = peer(true);
        let id = shared.dispatch("session.create", &json!({"title":"Detach"}), &viewer).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &viewer).await.unwrap();
        let subscription = snapshot["subscription_id"].as_str().unwrap().to_owned();
        // A subscription this peer does not hold answers detached:false, changing nothing.
        let refused = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":"nope"}), &viewer).await.unwrap();
        assert_eq!(refused, json!({"session_id":id,"subscription_id":"nope","detached":false}));
        let live = shared.session(&id).await.unwrap();
        assert!(lock(&live.peers).contains_key(&viewer.id));
        // Detaching mid-turn ends only this viewer's hold: the session stays live.
        lock(&live.view).running = true;
        let detached = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":subscription}), &viewer).await.unwrap();
        assert_eq!(detached["detached"], true);
        assert!(lock(&live.peers).is_empty());
        assert!(shared.dispatch("prompt.submit", &json!({"session_id":id,"request_id":"after-detach","text":"hi"}), &viewer).await.is_err(), "a detached peer can no longer submit");
        lock(&live.view).running = false;
        drop(live);
        // The stored row stays listed and resumable by a new peer.
        let next = peer(true);
        let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &next).await.unwrap();
        assert_eq!(snapshot["subscription_id"], json!(format!("{}:{id}", next.id)));
        assert!(shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":snapshot["subscription_id"].clone(),"end_reason":"Not Snake"}), &next).await.is_err());
        // A closing detach evicts the idle live session; its row stays resumable.
        let closing = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":snapshot["subscription_id"].clone(),"end_reason":"cli_close"}), &next).await.unwrap();
        assert_eq!(closing["detached"], true);
        assert!(!shared.sessions.lock().await.contains_key(&id));
        assert!(shared.library.session(&id).is_ok());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_detach_eviction_never_removes_a_concurrently_resumed_viewer() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = gateway.shared.clone();
        // Race the closing detach against a second peer's resume many
        // times. Whichever runs first, the resumed viewer must end up
        // subscribed to the live session in the table: the detach holds
        // the session-table lock across its idle check and removal (as
        // `session.close` does), so it can never evict a session another
        // client resumed in between.
        for iteration in 0..25 {
            let viewer = peer(true);
            let other = peer(true);
            let id = shared.dispatch("session.create", &json!({"title":format!("Detach race {iteration}")}), &viewer).await.unwrap()["session_id"].as_str().unwrap().to_owned();
            let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &viewer).await.unwrap();
            let subscription = snapshot["subscription_id"].as_str().unwrap().to_owned();
            let detach_shared = shared.clone();
            let detach_id = id.clone();
            let detach_sub = subscription.clone();
            let detach_peer = viewer.clone();
            let detach = tokio::spawn(async move {
                detach_shared.dispatch("session.detach", &json!({"session_id":detach_id,"subscription_id":detach_sub,"end_reason":"cli_close"}), &detach_peer).await
            });
            let resume_shared = shared.clone();
            let resume_id = id.clone();
            let resume_peer = other.clone();
            let resume = tokio::spawn(async move {
                resume_shared.dispatch("session.resume", &json!({"session_id":resume_id}), &resume_peer).await
            });
            let detached = detach.await.unwrap().unwrap();
            assert_eq!(detached["detached"], true, "iteration {iteration}");
            resume.await.unwrap().unwrap();
            let live = shared.session(&id).await.unwrap();
            let peers = lock(&live.peers);
            assert!(peers.contains_key(&other.id), "iteration {iteration}: resumed viewer lost its live session");
            assert!(!peers.contains_key(&viewer.id), "iteration {iteration}: detaching viewer still subscribed");
            drop(peers);
            drop(live);
        }
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn account_usage_answers_contract_shape_and_rejects_unknown_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let id = shared.dispatch("session.create", &json!({"title":"Usage"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        // The fixture route is neither OpenCode Go nor Nous: no lines are
        // sourced, so the account blocks stay honestly empty/null.
        let usage = shared.dispatch("session.account_usage", &json!({"session_id":id}), &local).await.unwrap();
        assert_eq!(usage["lines"], json!([]));
        assert_eq!(usage["nous_lines"], json!([]));
        assert_eq!(usage["nous_route"], false);
        assert_eq!(usage["nous_usage"], Value::Null);
        assert!(shared.dispatch("session.account_usage", &json!({"session_id":"missing"}), &local).await.is_err());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_prune_modes_never_delete_live_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        // An ended (archived, closed) chat and a running live one.
        let old = call("session.create", json!({"title":"Old"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":old})).await.unwrap();
        call("catalog.session.set", json!({"session_id":old,"archived":true})).await.unwrap();
        let running = call("session.create", json!({"title":"Running"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        let live = shared.session(&running).await.unwrap();
        lock(&live.view).running = true;
        call("catalog.session.set", json!({"session_id":running,"archived":true})).await.unwrap();
        // Dry run counts the ended chat without deleting anything.
        let dry = call("session.prune", json!({"filters":{"older_than_days":0},"dry_run":true})).await.unwrap();
        assert_eq!(dry["deleted"], 1, "{dry}");
        assert_eq!(dry["dry_run"], true);
        assert!(shared.library.session(&old).is_ok());
        // The real prune deletes only the ended chat; the running one survives.
        let pruned = call("session.prune", json!({"filters":{"older_than_days":0}})).await.unwrap();
        assert_eq!(pruned["deleted"], 1, "{pruned}");
        assert!(shared.library.session(&old).is_err());
        assert!(shared.library.session(&running).is_ok());
        lock(&live.view).running = false;
        // Named ids: the live and the unknown session are skipped, in order.
        let named = call("session.prune", json!({"ids":[running,"missing"]})).await.unwrap();
        assert_eq!(named["deleted"], 0, "{named}");
        assert_eq!(named["skipped_ids"], json!([running,"missing"]));
        // Exactly one mode is required.
        assert!(call("session.prune", json!({})).await.is_err());
        assert!(call("session.prune", json!({"ids":[],"empty":true})).await.is_err());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_prune_empty_and_never_active_sweeps() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        let draft = call("session.create", json!({"title":"Draft"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":draft})).await.unwrap();
        // Creating the next chat moves the catalog's active marker off the draft
        // (the library never deletes its active session).
        call("session.create", json!({"title":"Next"})).await.unwrap();
        let swept = call("session.prune", json!({"empty":true})).await.unwrap();
        assert_eq!(swept["deleted"], 1, "{swept}");
        assert!(shared.library.session(&draft).is_err());
        let idle = call("session.create", json!({"title":"Idle"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":idle})).await.unwrap();
        call("session.create", json!({"title":"Keeper"})).await.unwrap();
        let swept = call("session.prune", json!({"never_active_days":0})).await.unwrap();
        assert_eq!(swept["deleted"], 1, "{swept}");
        assert!(swept["routing_deleted"].is_number());
        assert!(swept["skipped"].is_number());
        assert!(shared.library.session(&idle).is_err());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_branch_forks_a_live_session() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let root = dir.path().join("data");
        // Seed a stored parent with two turns before the gateway opens it.
        let library = Library::open(&root).unwrap();
        let parent = library.create_session(None, Some("Parent chat")).unwrap();
        let mut history = hermes_engine::History::default();
        for prompt in ["first question", "second question"] {
            history.turns.push(hermes_engine::Turn {
                message_times: vec![],
                context: String::new(),
                attachments: vec![],
                prompt: prompt.to_owned(),
                model: "fixture".to_owned(),
                entries: vec![hermes_engine::Entry::Assistant {
                    text: "answer".to_owned(),
                    calls: vec![],
                    continuation: None,
                }],
                status: hermes_engine::Status::Complete,
            });
        }
        hermes_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
        drop(library);

        let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        // Shape probe: no session_id is invalid params, not a crash.
        let probe = call("session.branch", json!({})).await.unwrap_err();
        assert_eq!(probe.code, -32602);

        call("session.resume", json!({"session_id": parent.id})).await.unwrap();
        let branched = call("session.branch", json!({"session_id": parent.id})).await.unwrap();
        let child = branched["session_id"].as_str().unwrap().to_owned();
        assert_ne!(child, parent.id);
        assert_eq!(branched["stored_session_id"], child);
        assert_eq!(branched["parent"], parent.id);
        assert_eq!(branched["title"], "Parent chat #2");
        assert_eq!(branched["info"]["title"], "Parent chat #2");
        assert!(branched["message_count"].as_u64().unwrap() >= 2);
        assert!(branched["messages"].to_string().contains("first question"));

        // Unknown source is 4004; a source with no turns is 4008.
        let missing = call("session.branch", json!({"session_id": "missing-session"})).await.unwrap_err();
        assert_eq!(missing.code, 4004);
        let empty = call("session.create", json!({"title": "Empty"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        let nothing = call("session.branch", json!({"session_id": empty})).await.unwrap_err();
        assert_eq!(nothing.code, 4008);

        // name + count + idempotency_key mirror the upstream contract.
        let fork = json!({"session_id": parent.id, "name": "Fork", "count": 1, "idempotency_key": "retry-1"});
        let first = call("session.branch", fork.clone()).await.unwrap();
        let retry = call("session.branch", fork).await.unwrap();
        assert_eq!(first["title"], "Fork");
        assert_eq!(first["session_id"], retry["session_id"]);
        assert!(first["message_count"].as_u64().unwrap() < branched["message_count"].as_u64().unwrap());
        assert!(!first["messages"].to_string().contains("second question"));

        // branch_whole is the same fork without the echoed transcript.
        let whole = call("session.branch_whole", json!({"session_id": parent.id})).await.unwrap();
        assert_eq!(whole["parent"], parent.id);
        assert_eq!(whole["messages"], json!([]));
        assert_eq!(whole["messages_omitted"], true);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn reads_the_battery_report() {
        let text = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t87%; charging; 0:40 remaining";
        assert_eq!(battery_report(text).unwrap(), json!({"available":true,"percent":87,"plugged":true}));
        assert!(battery_report("Now drawing from 'AC Power'").is_none());
    }
    #[tokio::test]
    async fn an_unreadable_conversation_is_left_out_of_the_session_list() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        };
        let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
            .await
            .unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call =
            async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        let good = call("session.create", json!({"title":"Good"}))
            .await
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let bad = call("session.create", json!({"title":"Bad"}))
            .await
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        call("session.close", json!({"session_id":good}))
            .await
            .unwrap();
        call("session.close", json!({"session_id":bad}))
            .await
            .unwrap();
        fs::write(
            shared
                .library
                .session_dir(&bad)
                .unwrap()
                .join("gateway.json"),
            "{not json",
        )
        .unwrap();

        let listed = call("session.list", json!({"scope":"stored"}))
            .await
            .unwrap();
        let ids: Vec<_> = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(good)]);
        // A keyed create still succeeds while another conversation is damaged.
        call(
            "session.create",
            json!({"title":"Keyed","request_id":"fixture-key"}),
        )
        .await
        .unwrap();
        gateway.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn probe19_control_live_evidence() {
        fn wall() -> f64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs_f64()
        }
        fn show(tag: &str, wall_before: f64, v: &serde_json::Value) {
            eprintln!(
                "PROBE19 {tag} wall_before={wall_before:.3} wall_after={:.3} value={v}",
                wall()
            );
        }
        fn show_err(tag: &str, e: &RpcError) {
            eprintln!(
                "PROBE19 {tag} ERROR code={} message={} data={}",
                e.code, e.message, e.data
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let local = peer(true);
        macro_rules! call {
            ($m:expr, $p:expr) => {
                (gateway.shared.dispatch($m, &$p, &local))
            };
        }
        macro_rules! callp {
            ($peer:expr, $m:expr, $p:expr) => {
                (gateway.shared.dispatch($m, &$p, $peer))
            };
        }
        let sid = call!("session.create", json!({"title":"Probe19"}))
            .await
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        call!("session.resume", json!({"session_id":sid})).await.unwrap();
        eprintln!("PROBE19 SID={sid}");

        // Claim 1: fresh defaults via actual read method; also literal objective names.
        let w = wall();
        match call!("session.control.read", json!({"session_id":sid})).await {
            Ok(v) => show("1_FRESH_READ", w, &v),
            Err(e) => show_err("1_FRESH_READ", &e),
        }
        match call!("session.control.get", json!({"session_id":sid})).await {
            Ok(v) => show("1_LITERAL_control.get", w, &v),
            Err(e) => show_err("1_LITERAL_control.get", &e),
        }
        match call!(
            "session.control.update",
            json!({"session_id":sid,"budget_tokens":5000,"updated_by":"alice-probe"})
        )
        .await
        {
            Ok(v) => show("1_LITERAL_control.update_budget", w, &v),
            Err(e) => show_err("1_LITERAL_control.update_budget", &e),
        }
        match call!("session.info", json!({"session_id":sid})).await {
            Ok(v) => show("1_INFO", w, &v),
            Err(e) => show_err("1_INFO", &e),
        }
        match call!("session.list", json!({"scope":"stored"})).await {
            Ok(v) => show("1_LIST_STORED", w, &v),
            Err(e) => show_err("1_LIST_STORED", &e),
        }

        // Start a loop (the local state session.control actually drives).
        let started = call!(
            "slash.exec",
            json!({"session_id":sid,"command":"/loop every 1h fixture loop --later --forever"})
        )
        .await
        .unwrap();
        show("2_LOOP_STARTED", wall(), &started);
        let w = wall();
        let active = call!("session.control.read", json!({"session_id":sid}))
            .await
            .unwrap();
        show("2_ACTIVE_READ", w, &active);
        eprintln!(
            "PROBE19 4KEY_ACTIVE updated_at={} next_due_at={} equal={} wall_now={:.3} updated_minus_wall={:?}",
            active["control"]["updated_at"],
            active["control"]["loop"]["next_due_at"],
            active["control"]["updated_at"] == active["control"]["loop"]["next_due_at"],
            wall(),
            active["control"]["updated_at"].as_f64().map(|u| u - w)
        );

        // Claim 2+3: pause (the update action) with extra objective-style fields.
        let w = wall();
        match call!(
            "session.control",
            json!({"session_id":sid,"action":"loop.pause","updated_by":"alice-probe","budget_tokens":true,"bogus_unknown":123})
        )
        .await
        {
            Ok(v) => show("3_PAUSE_WITH_EXTRAS", w, &v),
            Err(e) => show_err("3_PAUSE_WITH_EXTRAS", &e),
        }
        let w = wall();
        let paused_read = call!("session.control.read", json!({"session_id":sid}))
            .await
            .unwrap();
        show("3_PAUSED_READBACK", w, &paused_read);
        eprintln!(
            "PROBE19 4KEY_PAUSED updated_at={} next_due_at={} equal={} wall_now={:.3} updated_minus_wall={:?} active_loop={} paused_loop={}",
            paused_read["control"]["updated_at"],
            paused_read["control"]["loop"]["next_due_at"],
            paused_read["control"]["updated_at"] == paused_read["control"]["loop"]["next_due_at"],
            wall(),
            paused_read["control"]["updated_at"].as_f64().map(|u| u - w),
            active["control"]["loop"],
            paused_read["control"]["loop"]
        );

        // Claim 5: second update after delay + an unrelated session mutation (title).
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let w = wall();
        match call!("session.control", json!({"session_id":sid,"action":"loop.resume"})).await {
            Ok(v) => show("5_RESUME_AFTER_1.1s", w, &v),
            Err(e) => show_err("5_RESUME_AFTER_1.1s", &e),
        }
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let w = wall();
        match call!("session.title", json!({"session_id":sid,"title":"Probe19 renamed"})).await {
            Ok(v) => show("5_TITLE_MUTATION", w, &v),
            Err(e) => show_err("5_TITLE_MUTATION", &e),
        }
        let w = wall();
        let after_title = call!("session.control.read", json!({"session_id":sid}))
            .await
            .unwrap();
        show("5_READ_AFTER_TITLE", w, &after_title);
        match call!("session.list", json!({"scope":"stored"})).await {
            Ok(v) => show("5_LIST_AFTER_TITLE", w, &v),
            Err(e) => show_err("5_LIST_AFTER_TITLE", &e),
        }
        let w = wall();
        match call!("session.control", json!({"session_id":sid,"action":"loop.pause"})).await {
            Ok(v) => show("5_PAUSE2", w, &v),
            Err(e) => show_err("5_PAUSE2", &e),
        }

        // Claim 6: invalid types / unknown / huge / negative (adapted to actual params).
        let bad: Vec<(&str, Value)> = vec![
            ("6_action_bool_true", json!({"session_id":sid,"action":true})),
            ("6_action_bool_budget_style", json!({"session_id":sid,"action":"loop.pause","budget_tokens":false})),
            ("6_action_number", json!({"session_id":sid,"action":123})),
            ("6_action_null", json!({"session_id":sid,"action":null})),
            ("6_action_empty", json!({"session_id":sid,"action":""})),
            ("6_action_spaces", json!({"session_id":sid,"action":"   "})),
            ("6_args_string", json!({"session_id":sid,"action":"loop.pause","args":"nope"})),
            ("6_args_array", json!({"session_id":sid,"action":"loop.pause","args":[1,2]})),
            ("6_subgoal_remove_neg", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":-5}})),
            ("6_subgoal_remove_zero", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":0}})),
            ("6_subgoal_remove_bool", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":true}})),
            ("6_subgoal_remove_huge_u64", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":u64::MAX}})),
            ("6_subgoal_remove_float", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":1.5}})),
            ("6_unknown_action", json!({"session_id":sid,"action":"loop.explode"})),
            ("6_budget_negative_unknown_field", json!({"session_id":sid,"action":"loop.pause","budget_tokens":-999})),
            ("6_budget_huge_unknown_field", json!({"session_id":sid,"action":"loop.pause","budget_tokens":u64::MAX})),
        ];
        for (tag, params) in &bad {
            match call!("session.control", params.clone()).await {
                Ok(v) => show(tag, wall(), &v),
                Err(e) => show_err(tag, &e),
            }
        }
        let huge_action = "x".repeat(10000);
        match call!(
            "session.control",
            json!({"session_id":sid,"action":huge_action})
        )
        .await
        {
            Ok(v) => show("6_action_huge_string", wall(), &v),
            Err(e) => show_err("6_action_huge_string", &e),
        }
        // Invalid session_id types on read.
        for (tag, params) in [
            ("6_read_sid_bool", json!({"session_id":true})),
            ("6_read_sid_number", json!({"session_id":123})),
            ("6_read_sid_empty", json!({"session_id":""})),
            ("6_read_sid_missing", json!({})),
        ] {
            match call!("session.control.read", params).await {
                Ok(v) => show(tag, wall(), &v),
                Err(e) => show_err(tag, &e),
            }
        }

        // Claim 7: wrong-user / unattached / non-canonical callers.
        let other = peer(true);
        match callp!(&other, "session.control.read", json!({"session_id":sid})).await {
            Ok(v) => show("7_OTHER_PEER_READ", wall(), &v),
            Err(e) => show_err("7_OTHER_PEER_READ", &e),
        }
        match callp!(
            &other,
            "session.control",
            json!({"session_id":sid,"action":"loop.resume"})
        )
        .await
        {
            Ok(v) => show("7_OTHER_PEER_PAUSE_RESUME", wall(), &v),
            Err(e) => show_err("7_OTHER_PEER_PAUSE_RESUME", &e),
        }
        let noncanon = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: false,
            local_native: false,
            provider_admin: false,
            verified_identity: None,
            member: None,
            principal: None,
            allow_unattached: false,
        };
        match callp!(&noncanon, "session.control.read", json!({"session_id":sid})).await {
            Ok(v) => show("7_NONCANON_READ", wall(), &v),
            Err(e) => show_err("7_NONCANON_READ", &e),
        }
        match callp!(
            &noncanon,
            "session.control",
            json!({"session_id":sid,"action":"loop.resume"})
        )
        .await
        {
            Ok(v) => show("7_NONCANON_RESUME", wall(), &v),
            Err(e) => show_err("7_NONCANON_RESUME", &e),
        }

        // Claim 8: persistence across gateway restart + resume from disk.
        let pre = call!("session.control.read", json!({"session_id":sid}))
            .await
            .unwrap();
        show("8_PRE_SHUTDOWN_READ", wall(), &pre);
        let sid2 = sid.clone();
        gateway.shutdown().await.unwrap();
        let config2 = Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let gateway2 = Gateway::start(GatewayConfig::new(dir.path(), config2)).await.unwrap();
        let local2 = peer(true);
        let resumed = gateway2
            .shared
            .dispatch("session.resume", &json!({"session_id":sid2}), &local2)
            .await;
        match resumed {
            Ok(v) => show("8_RESTART_RESUME", wall(), &v),
            Err(e) => show_err("8_RESTART_RESUME", &e),
        }
        let w = wall();
        match gateway2
            .shared
            .dispatch("session.control.read", &json!({"session_id":sid2}), &local2)
            .await
        {
            Ok(v) => show("8_AFTER_RESTART_READ", w, &v),
            Err(e) => show_err("8_AFTER_RESTART_READ", &e),
        }
        match gateway2
            .shared
            .dispatch(
                "slash.exec",
                &json!({"session_id":sid2,"command":"/loop status"}),
                &local2,
            )
            .await
        {
            Ok(v) => show("8_AFTER_RESTART_SLASH_STATUS", wall(), &v),
            Err(e) => show_err("8_AFTER_RESTART_SLASH_STATUS", &e),
        }
        match gateway2
            .shared
            .dispatch("session.list", &json!({"scope":"stored"}), &local2)
            .await
        {
            Ok(v) => show("8_AFTER_RESTART_LIST", wall(), &v),
            Err(e) => show_err("8_AFTER_RESTART_LIST", &e),
        }
        gateway2.shutdown().await.unwrap();
    }

}
