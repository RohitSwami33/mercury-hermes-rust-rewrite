//! Slash commands (lib/desktop-slash-commands.ts, composer/trigger-popover.tsx).
//! Typing "/" opens a completion list above the composer: desktop commands and
//! installed skills, filtered as you type. Sending a command runs it here;
//! "/<skill> …" sends the prompt with that skill loaded.
use super::{Mercury, Message, Screen, models, reasoning, settings, ui};
use crate::appearance::text;
use iced::{Alignment, Element, Fill, Task, widget::{Space, button, column, container, row, scrollable, text_editor}};
use std::sync::Arc;

/// (name, aliases, description, takes an argument)
/// The desktop-visible commands of desktop-slash-registry.json with the upstream descriptions.
const COMMANDS: &[(&str, &[&str], &str, bool)] = &[
    ("/agents", &["/tasks"], "Show active agents and running tasks", false),
    ("/approvals", &[], "Show or set the persistent dangerous-command approval mode", true),
    ("/archive", &[], "Search the current REL's Archive", true),
    ("/archive-tree", &[], "Search the Archive across authorized parent and child RELs", true),
    ("/battery", &[], "Toggle a color-coded battery indicator in the status bar", false),
    ("/bg", &["/background"], "Run a prompt in a separate background session", true),
    ("/blueprint", &["/bp"], "Set up an automation from a blueprint template", false),
    ("/branch", &["/fork"], "Branch the latest message into a new chat", false),
    ("/browser", &[], "Manage the agent browser [connect|disconnect|status]", false),
    ("/btw", &[], "Ask a side question about this conversation without interrupting it", true),
    ("/bundles", &[], "List skill bundles (aliases /<name> for multiple skills)", false),
    ("/codex-runtime", &["/codex_runtime"], "Toggle codex app-server runtime for OpenAI/Codex models", false),
    ("/compress", &["/compact"], "Compress this conversation context", false),
    ("/config", &[], "Show current configuration", false),
    ("/context", &["/ctx"], "Show detailed context window view with usage gauge, category breakdown, compression stats, and throughput", false),
    ("/debug", &[], "Debug report (versions, config keys, error counts; no log text): shows the privacy notice; /debug upload shares links", false),
    ("/diff", &[], "Show git changes in the working directory", false),
    ("/egress", &[], "Show Docker egress proxy status", false),
    ("/export", &[], "Export a profile (config, skills, theme) to a shareable archive", false),
    ("/focus", &[], "Toggle focus view — show only your prompt and the final response", false),
    ("/goal", &[], "Set a standing goal Mercury works on across turns until achieved", true),
    ("/handoff", &[], "Hand off this session to a messaging platform", true),
    ("/hatch", &["/generate-pet"], "Generate a new pet (opens the pet generator)", false),
    ("/heartbeat", &["/hb"], "Set a recurring prompt that re-enters this session when idle", true),
    ("/help", &["/commands"], "Show desktop slash commands", false),
    ("/import", &[], "Import a shared profile archive as a new profile", false),
    ("/init", &[], "Generate or update AGENTS.md project instructions from a repo scan", false),
    ("/journey", &["/learning", "/memory-graph"], "Open the memory graph — skills + memories over time", false),
    ("/learn", &[], "Draft a reusable skill from supplied text or selected references", true),
    ("/loop", &[], "Re-run a prompt on a recurring interval in this session", true),
    ("/memory", &[], "Review pending memory writes / toggle the approval gate", false),
    ("/moa", &[], "Run one prompt through the default Mixture of Agents preset, then restore your model", false),
    ("/new", &["/reset"], "Start a new desktop chat", false),
    ("/palette", &[], "Open the fuzzy command palette (also Ctrl+P)", false),
    ("/pause", &[], "Pause new work globally (emergency stop); '/pause off' resumes", false),
    ("/personality", &[], "Set a predefined personality", true),
    ("/pet", &[], "Toggle or adopt a petdex mascot (/pet, /pet list, /pet boba)", false),
    ("/plan", &[], "Write a markdown implementation plan to .mercury/plans/ without executing anything", true),
    ("/platform", &[], "Pause, resume, or list a failing gateway platform", false),
    ("/profile", &[], "Switch the active Mercury profile", true),
    ("/prompt", &[], "Compose your next prompt in $EDITOR (markdown), then send it", false),
    ("/queue", &["/q"], "Queue a prompt for the next turn, or list/edit/rm/move/clear queued prompts", true),
    ("/reasoning", &[], "Reasoning effort or display [<level> [--global]|show|hide|full|clamp]", true),
    ("/refine", &[], "Draft a reusable lesson from recent completed work", true),
    ("/resume", &["/sessions", "/switch"], "Resume a saved session", false),
    ("/retry", &[], "Retry the last message (resend to agent)", false),
    ("/review", &[], "Spawn an independent subagent to review the work just discussed (PR, code, docs)", false),
    ("/rollback", &[], "List or restore filesystem checkpoints (restores keep your hand-edits; --all overrides)", false),
    ("/save", &[], "Save the current transcript to JSON", true),
    ("/skills", &[], "Review staged skill writes and approval mode", false),
    ("/skin", &[], "Switch desktop theme or cycle to the next one", true),
    ("/start", &[], "Acknowledge platform start pings without a reply", false),
    ("/status", &[], "Show current session status", false),
    ("/steer", &["/s"], "Inject a message after the next tool call without interrupting", true),
    ("/stop", &[], "Stop the active turn and background processes", false),
    ("/subgoal", &[], "Add or manage extra criteria on the active goal", true),
    ("/subscription", &[], "View your Nous plan and change it in the browser", false),
    ("/suggestions", &[], "Review suggested automations (accept/dismiss)", false),
    ("/timestamps", &["/ts"], "Toggle [HH:MM] timestamps on messages and /history", false),
    ("/title", &[], "Rename the current session", true),
    ("/tools", &[], "Manage tools: /tools [list|disable|enable] [name...]", true),
    ("/topic", &[], "Enable or inspect Telegram DM topic sessions", false),
    ("/topup", &[], "Show your Nous balance and manage billing on the portal", false),
    ("/undo", &[], "Back up N user turns and re-prompt (default 1)", true),
    ("/usage", &[], "Show token usage and rate limits; `reset` redeems a banked Codex limit reset", false),
    ("/version", &["/v"], "Show Mercury version", false),
    ("/wake", &[], "Control the desktop wake-word listener [on|off|status]", true),
    ("/whoami", &[], "Show your slash command access (admin / user)", false),
    ("/yolo", &[], "Toggle YOLO — auto-approve dangerous commands", false),
    ("/model", &[], "Switch the model for this session", false),
];
/// Registry entries marked "terminal": they belong to the upstream CLI.
const TERMINAL_ONLY: &[&str] = &["/busy", "/clear", "/copy", "/cron", "/exit", "/footer", "/gateway", "/image", "/indicator", "/paste", "/platforms", "/plugins", "/quit", "/redraw", "/reload", "/restart", "/rewind", "/sb", "/set-home", "/sethome", "/snap", "/snapshot", "/statusbar", "/toolsets", "/update", "/verbose", "/worktree"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Item { pub name: String, pub description: String, pub group: &'static str }

#[derive(Default)]
pub(super) struct State { pub index: usize, pub dismissed_for: Option<String>, catalog: Vec<Item>, catalog_profile: Option<String>, plugin_no_args: std::collections::HashSet<String>, skill_request: Option<SkillRequest> }
#[derive(Clone)]
struct SkillRequest {
    connection: Arc<super::remote::Connection>,
    session_id: Option<String>,
    command: String,
    request_id: String,
    from_composer: bool,
    in_flight: bool,
}
impl State {
    pub fn reset_picker(&mut self) { self.index=0; self.dismissed_for=None; }
    pub fn invalidate(&mut self) { self.catalog.clear(); self.catalog_profile = None; self.plugin_no_args.clear(); self.skill_request = None; self.reset_picker(); }

    pub(super) fn begin_skill_request(&mut self, connection: Arc<super::remote::Connection>, session_id: Option<String>, command: String, from_composer: bool) -> Result<String, &'static str> {
        if let Some(request) = self.skill_request.as_mut()
            && Arc::ptr_eq(&request.connection, &connection) && request.session_id == session_id
        {
            if request.in_flight { return Err("A skill draft is already in progress."); }
            if request.command == command && request.from_composer == from_composer {
                request.in_flight = true;
                return Ok(request.request_id.clone());
            }
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        self.skill_request = Some(SkillRequest { connection, session_id, command, request_id: request_id.clone(), from_composer, in_flight: true });
        Ok(request_id)
    }

    pub(super) fn attach_skill_request(&mut self, request_id: &str, session_id: &str) {
        if let Some(request) = self.skill_request.as_mut().filter(|request| request.request_id == request_id) {
            request.session_id = Some(session_id.to_owned());
        }
    }

    pub(super) fn fail_skill_request(&mut self, request_id: &str) {
        if let Some(request) = self.skill_request.as_mut().filter(|request| request.request_id == request_id) {
            request.in_flight = false;
        }
    }
}

pub(super) fn refresh(app: &mut Mercury) -> Task<Message> {
    let Ok(conn) = app.chat_connection() else { return Task::none() };
    let root=app.library.as_ref().map(|l|l.root().to_string_lossy().into_owned()).unwrap_or_default();
    let profile=match &conn.route { super::remote::Route::Local=>format!("{root}:local"), route=>format!("{root}:{}", route.view_key().unwrap_or_default()) };
    if app.slash.catalog_profile.as_deref()!=Some(profile.as_str()){app.slash.catalog.clear();app.slash.catalog_profile=Some(profile.clone());}
    Task::perform(async move { conn.request("commands.catalog", serde_json::json!({})).await },
        move |result| Message::Slash(Action::CatalogLoaded(profile,result)))
}

/// The completion list for the composer's text, or empty when no popup should show.
pub(super) fn items(app: &Mercury) -> Vec<Item> {
    let text = app.composer.text();
    let line = text.trim_end_matches('\n');
    if app.slash.dismissed_for.as_deref() != Some(line) && let Some(refs) = reference_items(app, line) { return refs; }
    if !line.starts_with('/') || line.contains(char::is_whitespace) || app.slash.dismissed_for.as_deref() == Some(line) { return vec![]; }
    let query = line[1..].to_lowercase();
    let mut out: Vec<Item> = COMMANDS.iter().filter(|(name, _, _, _)| *name != "/model").filter(|(name, aliases, _, _)| name[1..].starts_with(&query) || aliases.iter().any(|a| a[1..].starts_with(&query)))
        .map(|(name, _, description, _)| Item { name: (*name).into(), description: (*description).into(), group: "Commands" }).collect();
    out.extend(app.slash.catalog.iter().filter(|item| item.name[1..].to_lowercase().starts_with(&query)).cloned());
    if let Some(library) = &app.library && let Ok(status) = mercury_engine::skill_catalog::status(library.root()) {
        let mut skills: Vec<Item> = status.installed.iter().filter(|id| !status.disabled.contains(*id))
            .filter_map(|id| { let slug = id.rsplit('/').next()?; slug.to_lowercase().contains(&query).then(|| Item { name: format!("/{slug}"), description: "Skill".into(), group: "Skills" }) })
            .collect();
        skills.sort_by(|a, b| a.name.cmp(&b.name)); skills.truncate(20);
        out.extend(skills);
    }
    out
}

/// The `@` token being typed at the end of the composer, if any.
fn reference_token(line: &str) -> Option<&str> {
    line.char_indices().filter(|(index, ch)| *ch == '@' && line[..*index].chars().next_back().is_none_or(char::is_whitespace))
        .find_map(|(index, _)| {
            let token = &line[index..];
            if let Some(value) = token.strip_prefix("@file:").or_else(|| token.strip_prefix("@folder:"))
                && let Some(quote) = value.chars().next().filter(|quote| matches!(*quote, '"' | '\'' | '`'))
            {
                let rest = &value[quote.len_utf8()..];
                return rest.find(quote).is_none_or(|end| end + quote.len_utf8() == rest.len()).then_some(token);
            }
            (!token.contains(char::is_whitespace)).then_some(token)
        })
}

fn reference_path_partial(partial: &str) -> &str {
    match partial.chars().next().filter(|quote| matches!(*quote, '"' | '\'' | '`')) {
        Some(quote) => {
            let rest = &partial[quote.len_utf8()..];
            rest.strip_suffix(quote).unwrap_or(rest)
        }
        None => partial,
    }
}

/// Use a delimiter the reference parser already accepts, without changing any path bytes.
fn reference_path_value(path: &str) -> Option<(String, bool)> {
    let range_suffix = path.rsplit_once(':').is_some_and(|(_, range)| !range.is_empty()
        && range.split('-').all(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())));
    let quoted = path.contains(char::is_whitespace) || path.starts_with(['"', '\'', '`'])
        || path.ends_with([',', '.', ';', '!', '?', ')', ']', '}']) || range_suffix;
    if !quoted { return Some((path.to_owned(), false)); }
    if path.contains('\n') { return None; }
    let quote = ['"', '\'', '`'].into_iter().find(|quote| !path.contains(*quote))?;
    Some((format!("{quote}{path}{quote}"), true))
}

const UNSUPPORTED_REFERENCE_NAME: &str = "This name cannot be used in a reference. Rename it to remove newlines or one of its quote styles.";

/// `@` completions (app/chat/composer: kinds, then workspace paths for @file:/@folder:).
fn reference_items(app: &Mercury, line: &str) -> Option<Vec<Item>> {
    let token = reference_token(line)?;
    let item = |name: String, description: &str| Item { name, description: description.into(), group: "References" };
    let Some((kind, partial)) = token[1..].split_once(':') else {
        let query = token[1..].to_lowercase();
        let kinds = [("@file:", "Attach a file's contents"), ("@folder:", "Attach a folder listing"), ("@diff", "Unstaged git changes"), ("@staged", "Staged git changes"),
            ("@git:1", "Recent commits with patches (1–10)"), ("@url:", "Fetch a web page's text")];
        return Some(kinds.iter().filter(|(k, _)| k[1..].starts_with(&query)).map(|(k, d)| item((*k).into(), d)).collect());
    };
    if !matches!(kind, "file" | "folder") { return None; }
    let root = app.workspace()?;
    let partial = reference_path_partial(partial);
    let (dir_part, name_part) = match partial.rfind('/') { Some(i) => (&partial[..=i], &partial[i + 1..]), None => ("", partial) };
    if dir_part.split('/').any(|seg| seg == "..") { return Some(vec![]); }
    let dir = root.join(dir_part);
    let mut entries: Vec<(String, bool)> = std::fs::read_dir(&dir).ok()?.flatten().filter_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        let is_dir = e.file_type().ok()?.is_dir();
        (!name.starts_with('.') && name.to_lowercase().starts_with(&name_part.to_lowercase()) && (is_dir || kind == "file")).then_some((name, is_dir))
    }).collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    entries.truncate(30);
    Some(entries.into_iter().map(|(name, is_dir)| {
        let path = format!("{dir_part}{name}{}", if is_dir { "/" } else { "" });
        let description = if reference_path_value(&path).is_none() { UNSUPPORTED_REFERENCE_NAME } else if is_dir { "Folder" } else { "File" };
        item(format!("@{kind}:{path}"), description)
    }).collect())
}

/// Keys the composer hands to the popup while it is open.
#[derive(Clone)]
pub(super) enum Action { Up, Down, Pick(usize), Accept, Dismiss, CatalogLoaded(String,Result<serde_json::Value,String>), PluginFinished(std::sync::Arc<super::remote::Connection>,String,u64,Result<serde_json::Value,String>), SkillFinished(Arc<super::remote::Connection>,String,u64,String,Result<serde_json::Value,String>) }

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let action = match action {
    Action::CatalogLoaded(profile,result) => {
        if app.slash.catalog_profile.as_deref()==Some(profile.as_str()) && let Ok(value) = result {
            let commands = value["commands"].as_object();
            let plugin_map = value["plugin_commands"].as_object();
            app.slash.plugin_no_args.clear();
            app.slash.catalog = plugin_map.into_iter().flat_map(|map|map.iter()).filter_map(|(name,description)| {
                let command=format!("/{name}");
                let meta=commands.and_then(|map|map.get(&command));
                if meta.and_then(|meta|meta["argument_mode"].as_str())==Some("none"){app.slash.plugin_no_args.insert(command.clone());}
                let description=meta.and_then(|meta|meta["description"].as_str()).or_else(||description.as_str()).unwrap_or("Plugin command");
                (!name.is_empty()).then(||Item {name:command,description:description.to_owned(),group:"Plugins"})
            }).collect();
            app.slash.catalog.sort_by(|a,b|a.name.cmp(&b.name));
        }
        return Task::none();
    },
    Action::PluginFinished(connection,session_id,epoch,result) => {
        if app.plugin_target_is_current(&connection,&session_id,epoch) {match result { Ok(value) => app.note(value["output"].as_str().unwrap_or_default().to_owned()), Err(error) => app.error(error) }}
        return Task::none();
    },
    Action::SkillFinished(connection,session_id,epoch,request_id,result) => {
        let Some(request) = app.slash.skill_request.as_mut().filter(|request| request.request_id == request_id).map(|request| {
            request.in_flight = false;
            request.clone()
        }) else { return Task::none(); };
        let current = app.plugin_target_is_current(&connection,&session_id,epoch);
        match result {
            Ok(value) => {
                if current {
                    app.slash.skill_request = None;
                    if request.from_composer && app.composer.text().trim() == request.command {
                        app.composer = text_editor::Content::new();
                        let _ = app.save_draft();
                        app.slash.reset_picker();
                    }
                    app.note(skill_result_text(&value));
                }
            }
            Err(error) if current => {
                if request.from_composer && app.composer.text().trim().is_empty() {
                    app.composer = text_editor::Content::with_text(&request.command);
                }
                app.error(error);
            }
            Err(_) => {}
        }
        return Task::none();
    },
    action => action,
    };
    let list = items(app);
    if list.is_empty() { return Task::none(); }
    match action {
        Action::Up => app.slash.index = (app.slash.index + list.len() - 1) % list.len(),
        Action::Down => app.slash.index = (app.slash.index + 1) % list.len(),
        Action::Dismiss => app.slash.dismissed_for = Some(app.composer.text().trim_end().to_owned()),
        Action::Pick(i) => { app.slash.index = i; return update(app, Action::Accept); }
        Action::Accept => {
            let item = &list[app.slash.index.min(list.len() - 1)];
            if item.group == "References" {
                let text = app.composer.text();
                let line = text.trim_end_matches('\n');
                let token = reference_token(line).unwrap_or_default();
                let open = item.name.ends_with('/') || item.name.split_once(':').is_some_and(|(_, path)| path.is_empty());
                let (name, quoted) = if let Some((kind @ ("@file" | "@folder"), path)) = item.name.split_once(':') {
                    let Some((value, quoted)) = reference_path_value(path) else {
                        app.error(UNSUPPORTED_REFERENCE_NAME);
                        return Task::none();
                    };
                    (format!("{kind}:{value}"), quoted)
                } else { (item.name.clone(), false) };
                let replaced = format!("{}{}{}", &line[..line.len() - token.len()], name, if open { "" } else { " " });
                app.composer = text_editor::Content::with_text(&replaced);
                app.composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
                if open && quoted {
                    app.composer.perform(text_editor::Action::Move(text_editor::Motion::Left));
                }
                app.slash.index = 0;
                return iced::widget::operation::focus(super::COMPOSER_ID);
            }
            // A complete command that takes no argument runs on Enter.
            let typed = app.composer.text().trim().to_lowercase();
            let takes_arg = COMMANDS.iter().find(|c| c.0 == item.name).map(|c|c.3).unwrap_or_else(||!app.slash.plugin_no_args.contains(&item.name));
            if typed == item.name && !takes_arg { return app.update(Message::Send); }
            app.composer = text_editor::Content::with_text(&format!("{} ", item.name));
            app.composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            app.slash.index = 0;
            return iced::widget::operation::focus(super::COMPOSER_ID);
        }
        Action::CatalogLoaded(..) | Action::PluginFinished(..) | Action::SkillFinished(..) => unreachable!(),
    }
    Task::none()
}

fn skill_result_text(value: &serde_json::Value) -> String {
    let result = value.get("result").unwrap_or(value);
    if let (Some(id), Some(revision)) = (result["review"]["id"].as_str(), result["review"]["revision"].as_str()) {
        let status = result["review"]["status"].as_str().unwrap_or("pending");
        let bot = result["bot"].as_str().map(|bot| format!(" · Bot: {bot}")).unwrap_or_default();
        return format!("Skill review {id} is {status}. Revision: {revision}{bot}");
    }
    result["output"].as_str().or_else(|| value["output"].as_str()).unwrap_or("No reusable skill change was proposed").to_owned()
}

#[cfg(test)]
#[path = "slash_skill_tests.rs"]
mod skill_tests;

/// Runs a "/command args" line. Returns None when the text is not a slash command.
pub(super) fn run(app: &mut Mercury, line: &str) -> Option<Task<Message>> {
    run_with_origin(app, line, true)
}

#[test]
fn native_commands_show_the_installed_version_and_save_a_mercury_transcript() {
    let home = tempfile::tempdir().unwrap();
    let downloads = home.path().join("Downloads");
    std::fs::create_dir(&downloads).unwrap();
    if !super::interaction_tests::in_profile_with(&[("HOME", home.path().to_str().unwrap())]) { return; }
    let (mut app, _) = Mercury::new();
    app.current = None;
    for (command, prefix) in [
        ("/version", format!("Mercury {} · native Rust build", crate::updates::current())),
        ("/debug", "Debug report copied".into()),
        ("/pause", "No active gateway turn".into()),
        ("/save", "Saved the transcript to".into()),
    ] {
        let _ = run_with_origin(&mut app, command, false).unwrap();
        let note = app.banner.take().unwrap();
        assert!(!note.error && note.text.starts_with(&prefix), "{command}: {}", note.text);
    }
    let file = std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join("Downloads/mercury-chat.json");
    assert_eq!(std::fs::read(file).unwrap(), serde_json::to_vec_pretty(&app.history).unwrap());
    let _ = run_with_origin(&mut app, "/bg", false).unwrap();
    assert!(app.screen == Screen::Cron);
}

pub(super) fn run_with_origin(app: &mut Mercury, line: &str, from_composer: bool) -> Option<Task<Message>> {
    let line = line.trim();
    if !line.starts_with('/') || line.starts_with("//") { return None; }
    let (word, arg) = line.split_once(char::is_whitespace).map_or((line, ""), |(w, a)| (w, a.trim()));
    let word = word.to_lowercase();
    let canonical = COMMANDS.iter().find(|(name, aliases, _, _)| *name == word || aliases.contains(&word.as_str())).map(|c| c.0);
    let clear = |app: &mut Mercury| {
        if from_composer {
            app.composer = text_editor::Content::new(); let _ = app.save_draft(); app.slash.reset_picker();
        }
    };
    if canonical.is_none() && (app.slash.catalog.iter().any(|item| item.name == word)
        || word == "/cpa" || word == "/identity" && app.profile_settings.saved.memory_ego_enabled) {
        clear(app);
        return Some(app.run_plugin_command(word[1..].to_owned(),arg.to_owned()));
    }
    let task = match canonical {
        Some("/archive" | "/archive-tree") => {
            if arg.is_empty() {
                app.note("Enter an Archive search query after the command.");
                return Some(Task::none());
            }
            let Some(scope) = app.archive_scope() else {
                app.note("Open a chat before searching this gateway's Archive.");
                return Some(Task::none());
            };
            let params = serde_json::json!({
                "session_id":scope.session_id, "project_id":scope.project_id,
                "query":arg, "include_related":canonical == Some("/archive-tree")
            });
            clear(app);
            app.archive_results = None;
            let remote = scope.gateway.as_ref().and_then(|_| app.chat.connection());
            let root = scope.profile_root.clone();
            let provider = app.config.clone();
            Task::perform(
                async move {
                    const SEARCH: &str = "plugins.memory.archive_search";
                    if let Some(connection) = remote {
                        connection.request(SEARCH, params).await
                    } else {
                        super::local_gateway::catalog_request(root, provider, SEARCH, params).await
                    }
                },
                move |result| Message::ArchiveResults(scope.clone(), result),
            )
        }
        Some("/new") => { clear(app); app.update(Message::NewChat) }
        Some("/stop") => { clear(app); app.update(Message::Stop) }
        Some("/retry") => {
            let Some(last) = app.history.turns.last().map(|t| t.prompt.clone()) else { app.note("Nothing to retry yet."); return Some(Task::none()); };
            send_command_prompt(app, last, from_composer, false)
        }
        Some("/title") => {
            clear(app);
            if arg.is_empty() { app.update(Message::RenameStart) } else { app.rename = Some(arg.to_owned()); app.update(Message::RenameSave) }
        }
        Some("/model") => { clear(app); app.update(Message::Models(models::Action::Open)) }
        Some("/wake") => {
            clear(app);
            match arg.to_lowercase().as_str() {
                "on" => app.voice_update(super::voice::Action::Wake(true)),
                "off" => app.voice_update(super::voice::Action::Wake(false)),
                _ => {
                    let phrase = app.voice.preferences.active_wake_phrase();
                    let status = if app.voice.preferences.wake_word {
                        if app.voice.wake_listening { format!("Wake word on · listening for “{phrase}”") }
                        else { "Wake word on · not listening right now".into() }
                    } else { format!("Wake word off · /wake on to listen for “{phrase}”") };
                    app.note(status);
                    Task::none()
                }
            }
        }
        Some("/reasoning") => {
            clear(app);
            let level = arg.to_lowercase();
            if level.is_empty() { app.note(format!("Reasoning effort: {}", reasoning::effective(app))); return Some(Task::none()); }
            if !["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"].contains(&level.as_str()) { app.error("Use /reasoning minimal|low|medium|high|xhigh|max|none."); return Some(Task::none()); }
            app.models.options.reasoning_effort = Some(level.clone());
            match app.models.save_options(&app.config) { Ok(()) => app.note(format!("Reasoning effort set to {level}.")), Err(e) => app.error(e) }
            Task::none()
        }
        Some("/approvals") | Some("/yolo") => {
            clear(app);
            let mode = if word == "/yolo" { if app.profile_settings.saved.approval_mode == "off" { "smart".to_owned() } else { "off".to_owned() } } else { arg.to_lowercase() };
            if mode.is_empty() { app.note(format!("Approval mode: {}", app.profile_settings.saved.approval_mode)); return Some(Task::none()); }
            let Some(value) = super::statusbar::APPROVAL_MODES.iter().find(|(v, _, _)| *v == mode).map(|(v, _, _)| *v) else { app.error("Use /approvals manual|smart|off."); return Some(Task::none()); };
            let task = app.update(Message::Statusbar(super::statusbar::Action::SetApproval(value)));
            app.note(format!("Approval mode: {value}")); task
        }
        Some("/personality") => {
            clear(app);
            let name = if arg.is_empty() { "default" } else { arg };
            if name != "default" && !mercury_engine::settings::PERSONALITIES.contains_key(name) {
                app.error(format!("Unknown personality. Try: {}", mercury_engine::settings::PERSONALITIES.keys().cloned().collect::<Vec<_>>().join(", "))); return Some(Task::none());
            }
            app.update(Message::ProfileSetting(super::profile_settings::Action::Set("personality", name.into(), settings::View::Chat)))
        }
        Some("/skin") => {
            clear(app);
            let skins = super::appearance::Skin::ALL;
            let current = skins.iter().position(|s| *s == app.appearance.preferences.skin).unwrap_or(0);
            let next = if arg.is_empty() { skins[(current + 1) % skins.len()] } else {
                match skins.iter().find(|s| s.label().eq_ignore_ascii_case(arg)) { Some(s) => *s, None => { app.error("Unknown theme."); return Some(Task::none()); } } };
            app.update(Message::Appearance(super::appearance::Action::Skin(next)))
        }
        Some("/queue") => {
            if arg.is_empty() { clear(app); app.note("Use /queue <prompt>."); return Some(Task::none()); }
            send_command_prompt(app, arg.to_owned(), from_composer, true)
        }
        Some("/steer") => {
            if arg.is_empty() { clear(app); app.note("Use /steer <message>."); return Some(Task::none()); }
            send_command_prompt(app, arg.to_owned(), from_composer, false)
        }
        Some("/resume") => { clear(app); app.update(Message::OpenCommands) }
        Some("/palette") => { clear(app); app.update(Message::OpenCommands) }
        Some("/status") => {
            clear(app);
            let title = app.current.as_ref().map_or("New chat".to_owned(), |c| c.title.clone());
            app.note(format!("{title} · {} turns · model {} · approvals {}", app.history.turns.len(), app.models.model_label(&app.config), app.profile_settings.saved.approval_mode));
            Task::none()
        }
        Some("/config") => { clear(app); app.update(Message::SettingsView(settings::View::Models)) }
        Some("/agents") => { clear(app); app.update(Message::Navigate(Screen::Agents)) }
        Some("/skills") => { clear(app); super::capabilities::open_skills(app) }
        Some("/tools") => { clear(app); app.update(Message::Navigate(Screen::Tools)) }
        Some(name @ ("/learn" | "/refine")) => app.run_skill_command(name[1..].to_owned(),arg.to_owned(),from_composer),
        Some("/plan") | Some("/init") | Some("/review") | Some("/btw") | Some("/goal") | Some("/subgoal") => {
            let instruction = match canonical.unwrap() {
                "/plan" => format!("Write a markdown implementation plan for the following and save it under .mercury/plans/. Do not execute anything else.\n\n{arg}"),
                "/init" => "Scan this project and generate or update AGENTS.md with concise project instructions for agents.".to_owned(),
                "/review" => format!("Independently review the work just discussed (code, docs or PR). Report concrete issues, most severe first.{}", if arg.is_empty() { String::new() } else { format!("\n\nFocus: {arg}") }),
                "/btw" => format!("Side question — answer it without changing the current task:\n\n{arg}"),
                "/goal" => format!("Standing goal for this session — keep working on it across turns until it is achieved:\n\n{arg}"),
                _ => format!("Add this criterion to the active goal:\n\n{arg}"),
            };
            if matches!(canonical, Some("/plan") | Some("/btw") | Some("/goal") | Some("/subgoal")) && arg.is_empty() {
                clear(app); app.note(format!("Use {} <text>.", canonical.unwrap())); return Some(Task::none());
            }
            send_command_prompt(app, instruction, from_composer, false)
        }
        Some("/diff") => { clear(app); app.update(Message::Navigate(Screen::Git)) }
        Some("/context") => {
            clear(app);
            if !app.statusbar.shows("context-usage") { let _ = app.update(Message::Statusbar(super::statusbar::Action::ToggleItem("context-usage"))); }
            app.note("Context usage is shown in the status bar."); Task::none()
        }
        Some("/debug") => {
            clear(app);
            let report = format!("Mercury {} (native Rust)\n{} / {}\nmodel {}\napprovals {}\nturns {}", crate::updates::current(), std::env::consts::OS, std::env::consts::ARCH,
                app.config.model, app.profile_settings.saved.approval_mode, app.history.turns.len());
            app.note("Debug report copied. It has versions and settings only — no message text.");
            iced::clipboard::write(report)
        }
        Some("/export") | Some("/import") => { clear(app); app.update(Message::SettingsView(settings::View::Backup)) }
        Some("/handoff") => { clear(app); app.update(Message::Navigate(Screen::Messaging)) }
        Some("/journey") | Some("/memory") => { clear(app); app.update(Message::SettingsView(settings::View::Memory)) }
        Some("/rollback") => { clear(app); app.update(Message::SettingsView(settings::View::Safety)) }
        Some("/subscription") | Some("/topup") | Some("/usage") => { clear(app); app.update(Message::SettingsView(settings::View::Billing)) }
        Some("/profile") => { clear(app); app.update(Message::Bot(super::bots::Action::Roster(true))) }
        Some("/pause") => {
            clear(app);
            if arg.eq_ignore_ascii_case("off") {
                app.update(Message::QueueResume)
            } else {
                app.update(Message::QueuePause)
            }
        }
        Some("/version") => { clear(app); app.note(format!("Mercury {} · native Rust build", crate::updates::current())); Task::none() }
        Some("/whoami") => { clear(app); app.note("You are the local owner of this desktop: all commands are available."); Task::none() }
        Some("/save") => {
            clear(app);
            let title = app.current.as_ref().map_or("chat".to_owned(), |c| c.title.clone());
            let safe: String = title.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
            let dir = std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join("Downloads")).unwrap_or_else(std::env::temp_dir);
            let path = dir.join(format!("mercury-{safe}.json"));
            match serde_json::to_vec_pretty(&app.history).map_err(|e| e.to_string()).and_then(|b| std::fs::write(&path, b).map_err(|e| e.to_string())) {
                Ok(()) => app.note(format!("Saved the transcript to {}", path.display())), Err(e) => app.error(format!("Could not save: {e}")),
            }
            Task::none()
        }
        Some(name @ ("/bg" | "/loop" | "/heartbeat")) => { clear(app); app.note(format!("Use Scheduled jobs in Mercury for recurring or background prompts like {name}.")); app.update(Message::Navigate(Screen::Cron)) }
        Some(name) if !matches!(name, "/help") => {
            clear(app);
            app.note(format!("{name} is unavailable in this build of Mercury."));
            Task::none()
        }
        Some("/help") => {
            if from_composer { app.composer = text_editor::Content::with_text("/"); app.slash.reset_picker(); }
            app.note("Slash commands: type / to browse them.");
            Task::batch([refresh(app), iced::widget::operation::focus(super::COMPOSER_ID)])
        }
        _ => {
            // "/<skill> …": send the request with that skill loaded.
            let slug = &word[1..];
            let installed = app.library.as_ref().and_then(|l| mercury_engine::skill_catalog::status(l.root()).ok())
                .and_then(|s| s.installed.iter().find(|id| id.rsplit('/').next() == Some(slug) && !s.disabled.contains(*id)).cloned());
            if TERMINAL_ONLY.contains(&word.as_str()) { app.note(format!("{word} is available only in the upstream CLI.")); return Some(Task::none()); }
            match installed {
                Some(id) => {
                    let request = if arg.is_empty() { "Follow this skill's instructions.".to_owned() } else { arg.to_owned() };
                    send_command_prompt(app, format!("Use the \"{slug}\" skill (call skill_view with name \"catalog:{id}\" first), then: {request}"), from_composer, false)
                }
                None => { app.error(format!("Unknown command {word}. Type / to see what's available.")); Task::none() }
            }
        }
    };
    Some(task)
}

fn send_command_prompt(app: &mut Mercury, prompt: String, from_composer: bool, queued: bool) -> Task<Message> {
    if from_composer {
        app.composer = text_editor::Content::with_text(&prompt);
        app.slash.reset_picker();
        app.update(if queued { Message::QueueCurrent } else { Message::Send })
    } else if queued && app.running {
        app.submit_gateway_prompt(prompt, false)
    } else {
        app.send_prompt(prompt, false)
    }
}

/// The popup above the composer (ComposerTriggerPopover): grouped rows,
/// the command in medium weight, its description muted, the active row tinted.
pub(super) fn popup(app: &Mercury) -> Option<Element<'_, Message>> {
    let list = items(app);
    if list.is_empty() { return None; }
    let p = ui::palette(app.dark);
    let active = app.slash.index.min(list.len() - 1);
    let mut rows = column![].spacing(1);
    let mut last_group = "";
    for (index, item) in list.into_iter().enumerate() {
        if item.group != last_group {
            rows = rows.push(container(text(item.group.to_uppercase()).size(10).font(ui::medium()).color(p.ink(0.55))).padding([6, 8]));
            last_group = item.group;
        }
        let selected = index == active;
        rows = rows.push(button(row![text(item.name.clone()).size(13).font(ui::medium()), Space::new().width(12),
                text(item.description.clone()).size(12).color(p.muted), Space::new().width(Fill)].align_y(Alignment::Center))
            .padding([5, 8]).width(Fill).on_press(Message::Slash(Action::Pick(index)))
            .style(move |_, status| button::Style {
                background: (selected || status == button::Status::Hovered).then(|| p.ink(if selected { 0.08 } else { 0.05 }).into()),
                text_color: p.foreground, border: iced::Border { radius: 4.0.into(), ..Default::default() }, ..Default::default() }));
    }
    Some(container(scrollable(rows).height(iced::Length::Shrink)).max_height(280).padding(4).width(Fill)
        .style(move |_| ui::panel(p.card, 6.0, Some(p.ink(0.1)))).into())
}

#[cfg(test)]
#[path = "slash_reference_tests.rs"]
mod reference_tests;
