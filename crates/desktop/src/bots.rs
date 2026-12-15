//! Bot Mode screens: port of plugins/mercury-bots roster pane, create dialog
//! and edit-profile dialog; the open bot's Screen card heads the roster (`bot_screen`). A bot row always opens that bot's
//! canonical "Bot Chat" (resolved by name in the library, every time).
use crate::i18n::tr;
use super::{Mercury, Message, Screen, ui};
use crate::appearance::text;
use mercury_library::Bot;
use iced::{Alignment, Border, Color, Element, Fill, Task,
    widget::{Space, button, column, container, row, rule, scrollable, text_editor, text_input}};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub(super) enum Action {
    Roster(bool), Open(String), New, Edit(String), Cancel,
    Name(String), Description(String), Emoji(String), Soul(text_editor::Action),
    Save, SaveAndRefresh, Delete(String), ConfirmDelete, DeleteDone(String, std::path::PathBuf, Result<serde_json::Value, String>), Menu, Toasts,
    // Roster sections (user-sections.ts)
    NewSection(Option<String>), RenameSection(String), SectionName(String), SaveSection, DeleteSection(String),
    MoveSection(String, i32), RowMenu(String), MoveTo(String, Option<String>), SectionMenu(String),
    // Group chats
    NewGroup, GroupName(String), GroupMember(String, bool), SaveGroup, OpenGroup(String), DeleteGroup(String),
    EditGroup(String), RemoteRefresh, RemoteLoaded(String, u64, u64, bool, Result<Value,String>),
    RemoteOpened(String, u64, u64, bool, String, Result<Value,String>), RemoteSaved(String, u64, u64, bool, String, Result<Value,String>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RemoteBot { id:String, name:String, display_name:String, #[serde(default)] emoji:String, #[serde(default)] description:String }
#[derive(Clone, Debug, Deserialize, Serialize)]
struct RemoteMember { id:String, display_name:String }
#[derive(Clone, Debug, Deserialize, Serialize)]
struct RemoteGroup { id:String, name:String, #[serde(default)] members:Vec<RemoteMember> }

/// A user-made roster section; bots are assigned by name.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Section { pub id: String, pub name: String }

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Preferences { activity_toasts: Option<bool>, sections: Vec<Section>, assigned: std::collections::BTreeMap<String, String> }

/// The New / Rename section dialog: (section being renamed, name, bot to file into it).
struct SectionDialog { renaming: Option<String>, name: String, bot: Option<String> }

#[derive(Default)]
pub(super) struct State {
    /// The sidebar shows the bot roster instead of sessions.
    pub roster: bool,
    pub bots: Vec<Bot>,
    form: Option<Form>,
    deleting: Option<String>,
    error: Option<String>,
    /// The "+" dropdown in the roster header.
    menu: bool,
    /// Bot activity notifications (the bell toggle). Persisted per library.
    pub toasts: bool,
    sections: Vec<Section>,
    assigned: std::collections::BTreeMap<String, String>,
    dialog: Option<SectionDialog>,
    row_menu: Option<String>,
    section_menu: Option<String>,
    pub groups: Vec<mercury_library::Group>,
    group_form: Option<(String, std::collections::BTreeSet<String>)>,
    remote_key: String, remote_revision:u64, remote_open:u64, remote_write:u64,
    remote_bots:Vec<RemoteBot>, remote_groups:Vec<RemoteGroup>, remote_editing:Option<String>, remote_busy:bool,
}

struct Form { editing: Option<String>, name: String, description: String, emoji: String, soul: text_editor::Content }

impl Form {
    fn refresh_profile(&self, app: &Mercury) -> Option<std::path::PathBuf> {
        if self.name.trim().is_empty() {
            return None;
        }
        let profile = app
            .library
            .as_ref()?
            .bot_profile(self.editing.as_deref()?)
            .ok()?;
        super::profiles::can_refresh_instructions(app, &profile).then_some(profile)
    }
}

impl State {
    pub fn clear_remote(&mut self) {
        self.remote_key.clear(); self.remote_revision=self.remote_revision.wrapping_add(1); self.remote_open=self.remote_open.wrapping_add(1); self.remote_write=self.remote_write.wrapping_add(1);
        self.remote_bots.clear(); self.remote_groups.clear(); self.remote_editing=None; self.remote_busy=false; self.group_form=None; self.deleting=None; self.error=None;
    }
    pub fn refresh(&mut self, library: Option<&mercury_library::Library>) {
        if let Some(library) = library {
            let prefs: Preferences = std::fs::read(library.root().join("bots-preferences.json")).ok()
                .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            self.toasts = prefs.activity_toasts.unwrap_or(true);
            self.sections = prefs.sections; self.assigned = prefs.assigned;
            match library.bots() { Ok(bots) => self.bots = bots, Err(e) => self.error = Some(crate::tr_format!("Could not read your bots: {e:#}", "无法读取机器人列表。{e:#}", "無法讀取機器人清單。{e:#}")) }
            match library.groups() { Ok(groups) => self.groups = groups, Err(e) => self.error = Some(crate::tr_format!("Could not read your group chats: {e:#}", "无法读取群聊列表。{e:#}", "無法讀取群組聊天清單。{e:#}")) }
        }
    }
    fn save(&self, library: &mercury_library::Library) -> Result<(), String> {
        let prefs = Preferences { activity_toasts: Some(self.toasts), sections: self.sections.clone(), assigned: self.assigned.clone() };
        std::fs::write(library.root().join("bots-preferences.json"), serde_json::to_vec_pretty(&prefs).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }
    /// The bot whose canonical chat is open, if any.
    pub fn active<'a>(&'a self, app: &'a Mercury) -> Option<&'a Bot> {
        let name = app.current.as_ref()?.bot.as_deref()?;
        self.bots.iter().find(|bot| bot.name == name)
    }
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let library = app.library.clone();
    let refresh_profile = if matches!(action, Action::SaveAndRefresh) {
        let Some(profile) = app.bots.form.as_ref().and_then(|form| form.refresh_profile(app)) else { return Task::none() };
        Some(profile)
    } else { None };
    let state = &mut app.bots;
    match action {
        Action::Roster(on) => {
            state.roster = on; state.menu = false; state.refresh(library.as_ref());
            if app.screen == Screen::Bots { app.screen = Screen::Chat; }
            if !on && app.current.as_ref().is_some_and(|c| c.bot.is_some()) { return app.update(Message::NewChat); }
        }
        Action::Open(name) => {
            let Some(library) = library else { return Task::none() };
            if app.running { state.error = Some(tr("Stop the current response before switching chats.").into()); return Task::none(); }
            match library.bot_chat(&name) {
                Ok(summary) => { state.error = None; app.banner = None; app.open_chat(summary); app.screen = Screen::Chat;
                    return iced::widget::operation::focus(super::COMPOSER_ID); }
                Err(e) => state.error = Some(crate::tr_format!("Could not open this bot's chat: {e:#}", "无法打开此机器人的聊天。{e:#}", "無法開啟此機器人的聊天。{e:#}")),
            }
        }
        Action::Menu => state.menu = !state.menu,
        Action::Toasts => {
            state.toasts = !state.toasts;
            if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(crate::tr_format!("Could not save the notification setting: {e}", "无法保存通知设置。{e}", "無法儲存通知設定。{e}")); }
        }
        Action::NewSection(bot) => { state.menu = false; state.row_menu = None; state.dialog = Some(SectionDialog { renaming: None, name: String::new(), bot }); }
        Action::RenameSection(id) => {
            state.section_menu = None;
            let name = state.sections.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_default();
            state.dialog = Some(SectionDialog { renaming: Some(id), name, bot: None });
        }
        Action::SectionName(v) => if let Some(d) = &mut state.dialog { d.name = v.chars().take(40).collect() },
        Action::SaveSection => {
            let Some(dialog) = state.dialog.take() else { return Task::none() };
            let name = dialog.name.trim().to_owned();
            if name.is_empty() { state.dialog = Some(dialog); return Task::none(); }
            match dialog.renaming {
                Some(id) => if let Some(section) = state.sections.iter_mut().find(|s| s.id == id) { section.name = name; },
                None => {
                    let id = format!("sec-{}", chrono::Utc::now().timestamp_millis());
                    if let Some(bot) = dialog.bot { state.assigned.insert(bot, id.clone()); }
                    state.sections.push(Section { id, name });
                }
            }
            if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(e); }
        }
        Action::DeleteSection(id) => {
            state.section_menu = None;
            state.sections.retain(|s| s.id != id); state.assigned.retain(|_, s| *s != id);
            if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(e); }
        }
        Action::MoveSection(id, step) => {
            state.section_menu = None;
            if let Some(i) = state.sections.iter().position(|s| s.id == id) {
                let j = (i as i32 + step).clamp(0, state.sections.len() as i32 - 1) as usize;
                state.sections.swap(i, j);
                if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(e); }
            }
        }
        Action::RowMenu(name) => { state.section_menu = None; state.row_menu = if state.row_menu.as_deref() == Some(name.as_str()) { None } else { Some(name) }; }
        Action::SectionMenu(id) => { state.row_menu = None; state.section_menu = if state.section_menu.as_deref() == Some(id.as_str()) { None } else { Some(id) }; }
        Action::MoveTo(bot, section) => {
            state.row_menu = None;
            match section { Some(id) => { state.assigned.insert(bot, id); } None => { state.assigned.remove(&bot); } }
            if let Some(library) = &library && let Err(e) = state.save(library) { state.error = Some(e); }
        }
        Action::NewGroup => { state.menu = false; state.form = None; state.deleting = None; state.error = None; state.group_form = Some((String::new(), Default::default())); app.screen = Screen::Bots; }
        Action::GroupName(v) => if let Some(f) = &mut state.group_form { f.0 = v.chars().take(60).collect() },
        Action::GroupMember(name, on) => if let Some(f) = &mut state.group_form { if on { f.1.insert(name); } else { f.1.remove(&name); } },
        Action::SaveGroup => {
            let (Some(library), Some((name, members))) = (library.clone(), state.group_form.clone()) else { return Task::none() };
            match library.create_group(&name, &members.into_iter().collect::<Vec<_>>()) {
                Ok(group) => { state.group_form = None; state.refresh(Some(&library)); return update(app, Action::OpenGroup(group.id)); }
                Err(e) => state.error = Some(format!("{e:#}")),
            }
        }
        Action::OpenGroup(id) => {
            let Some(library) = library else { return Task::none() };
            if app.running { state.error = Some(tr("Stop the current response before switching chats.").into()); return Task::none(); }
            match library.group_chat(&id) {
                Ok(summary) => { state.error = None; app.banner = None; app.open_chat(summary); app.screen = Screen::Chat; return iced::widget::operation::focus(super::COMPOSER_ID); }
                Err(e) => state.error = Some(crate::tr_format!("Could not open this group chat: {e:#}", "无法打开该群聊。{e:#}", "無法開啟該群組聊天。{e:#}")),
            }
        }
        Action::DeleteGroup(id) => { state.deleting = Some(format!("group:{id}")); state.form = None; app.screen = Screen::Bots; }
        Action::New => {
            app.screen = Screen::Bots; state.menu = false; state.deleting = None; state.error = None;
            state.form = Some(Form { editing: None, name: String::new(), description: String::new(), emoji: "🤖".into(), soul: text_editor::Content::new() });
        }
        Action::Edit(name) => {
            app.screen = Screen::Bots; state.error = None;
            let Some(bot) = state.bots.iter().find(|b| b.name == name).cloned() else { return Task::none() };
            let soul = library.as_ref().and_then(|l| l.bot_soul(&name).ok()).unwrap_or_default();
            state.form = Some(Form { editing: Some(name), name: bot.display_name, description: bot.description, emoji: bot.emoji, soul: text_editor::Content::with_text(&soul) });
        }
        Action::Cancel => {
            if state.dialog.take().is_some() { return Task::none(); }
            state.group_form = None;
            state.form = None; state.deleting = None; state.error = None; state.menu = false; app.screen = Screen::Chat;
        }
        Action::Name(v) => if let Some(f) = &mut state.form { f.name = v },
        Action::Description(v) => if let Some(f) = &mut state.form { f.description = v },
        Action::Emoji(v) => if let Some(f) = &mut state.form { f.emoji = v.chars().take(4).collect() },
        Action::Soul(a) => if let Some(f) = &mut state.form { f.soul.perform(a) },
        Action::Save | Action::SaveAndRefresh => {
            let (Some(library), Some(form)) = (library, &state.form) else { return Task::none() };
            let soul = form.soul.text();
            let result = match &form.editing {
                Some(name) => library.update_bot(name, &form.name, &form.description, &form.emoji)
                    .and_then(|bot| library.set_bot_soul(&bot.name, &soul).map(|_| bot)),
                None => library.create_bot(&form.name, &form.description, &soul, &form.emoji),
            };
            match result {
                Ok(bot) => { let created = form.editing.is_none(); state.form = None; state.error = None; state.refresh(Some(&library));
                    if created { return update(app, Action::Open(bot.name)); } app.screen = Screen::Chat;
                    app.note(tr(super::profiles::INSTRUCTION_SAVE_NOTICE));
                    if let Some(profile) = refresh_profile { return super::profiles::refresh_instructions(app, profile); }
                }
                Err(e) => state.error = Some(format!("{e:#}")),
            }
        }
        Action::Delete(name) => { state.deleting = Some(name); state.form = None; app.screen = Screen::Bots; }
        Action::ConfirmDelete => {
            let (Some(library), Some(name)) = (library, state.deleting.take()) else { return Task::none() };
            let open = app.current.as_ref().is_some_and(|c| c.bot.as_deref() == Some(name.as_str())
                || name.strip_prefix("group:").is_some_and(|group| c.bot.as_deref() == Some(&format!("group:{group}"))));
            if open && app.running { state.error = Some(tr("Stop the current response before deleting this bot.").into()); return Task::none(); }
            if let Some(id) = name.strip_prefix("group:") {
                match library.delete_group(id) {
                    Ok(()) => {
                        state.refresh(Some(&library));
                        if open { app.screen = Screen::Bots; let _ = app.update(Message::NewChat); app.screen = Screen::Bots; }
                    }
                    Err(e) => state.error = Some(format!("{e:#}")),
                }
            } else {
                let root = library.root().to_owned();
                let provider = app.config.clone();
                let request_name = name.clone();
                let result_root = root.clone();
                return Task::perform(
                    super::local_gateway::catalog_request(root, provider, "catalog.bot.delete", serde_json::json!({"name":request_name})),
                    move |result| Message::Bot(Action::DeleteDone(name, result_root, result)),
                );
            }
        }
        Action::DeleteDone(name, root, result) => {
            let Some(library) = library else { return Task::none() };
            if library.root() != root { return Task::none(); }
            match result {
                Ok(outcome) => {
                    state.error = None;
                    state.refresh(Some(&library));
                    if app.current.as_ref().is_some_and(|current| current.bot.as_deref() == Some(name.as_str())) {
                        app.create_chat();
                        app.screen = Screen::Bots;
                    }
                    if outcome["retained_profile"].is_string() {
                        app.note(crate::tr_format!("Bot removed. Its files are available under {name} in Profiles.", "已移除机器人。文件保留在个人资料中的 {name} 下。", "已移除機器人。檔案保留在設定檔中的 {name} 下。"));
                    }
                }
                Err(error) => {
                    state.deleting = Some(name);
                    state.error = Some(crate::tr_format!("Could not delete bot: {error}", "无法删除机器人。{error}", "無法刪除機器人。{error}"));
                }
            }
        }
        Action::EditGroup(_) | Action::RemoteRefresh | Action::RemoteLoaded(..) | Action::RemoteOpened(..) | Action::RemoteSaved(..) => {}
    }
    Task::none()
}

fn remote_current(app:&Mercury,key:&str,epoch:u64)->bool {
    app.chat.connected() && remote_view_matches(key,epoch,app.chat.route_key().as_deref(),app.run_id,&app.bots.remote_key)
}
fn remote_view_matches(key:&str,epoch:u64,current_key:Option<&str>,current_epoch:u64,roster_key:&str)->bool {
    current_epoch==epoch && current_key==Some(key) && roster_key==key
}
#[cfg(test)]
mod remote_tests {
    use super::*;
    #[test]
    fn roster_responses_are_bound_to_gateway_generation_and_entry() {
        assert!(remote_view_matches("gateway-a",7,Some("gateway-a"),7,"gateway-a"));
        assert!(!remote_view_matches("gateway-a",7,Some("gateway-b"),7,"gateway-a"));
        assert!(!remote_view_matches("gateway-a",7,Some("gateway-a"),8,"gateway-a"));
        let root=tempfile::tempdir().unwrap();
        let response=json!({"session_id":"s1","bot":{"id":"b1","name":"ada","display_name":"Ada"}});
        let summary=roster_summary(root.path(),"gateway-a",true,"b1",&response).unwrap();
        assert_eq!(summary.roster_audience,Some(mercury_library::RosterAudience::Bot{registration_id:"b1".into(),profile_name:"ada".into()}));
        assert!(roster_summary(root.path(),"gateway-a",true,"b2",&response).is_err());
        assert_ne!(summary.directory,roster_summary(root.path(),"gateway-b",true,"b1",&response).unwrap().directory);
    }
}
fn roster_summary(root:&std::path::Path,key:&str,bot:bool,id:&str,value:&Value)->Result<mercury_library::SessionSummary,String> {
    let session=value["session_id"].as_str().filter(|s|!s.is_empty()&&s.len()<=256).ok_or(tr("The gateway returned no chat."))?;
    let entry=if bot {&value["bot"]} else {&value["group"]};
    if entry["id"].as_str()!=Some(id) {return Err(tr("The gateway returned a different roster entry.").into());}
    let audience=if bot {
        let name=entry["name"].as_str().filter(|s|!s.is_empty()).ok_or(tr("The gateway returned an invalid bot."))?;
        mercury_library::RosterAudience::Bot {registration_id:id.into(),profile_name:name.into()}
    } else {mercury_library::RosterAudience::Group {group_id:id.into()}};
    let title=entry["display_name"].as_str().or_else(||entry["name"].as_str()).unwrap_or("Chat");
    super::remote::remote_summary(root,key,&json!({"id":session,"title":title,"project_id":null,"roster_audience":audience})).ok_or_else(||tr("The gateway returned an invalid chat.").into())
}
fn remote_refresh(app:&mut Mercury)->Task<Message> {
    let (Some(key),Some(conn))=(app.chat.route_key(),app.chat.connection()) else { app.bots.error=Some(tr("Select a signed-in gateway first.").into()); return Task::none() };
    if app.bots.remote_key!=key { app.bots.clear_remote(); app.bots.remote_key=key.clone(); }
    app.bots.error=None;
    app.bots.remote_revision=app.bots.remote_revision.wrapping_add(1);
    let revision=app.bots.remote_revision; let epoch=app.run_id;
    let bots=conn.clone(); let bot_key=key.clone();
    Task::batch([
        Task::perform(async move {bots.request("bots.list",json!({})).await},move |result|Message::Bot(Action::RemoteLoaded(bot_key.clone(),epoch,revision,true,result))),
        Task::perform(async move {conn.request("groups.list",json!({})).await},move |result|Message::Bot(Action::RemoteLoaded(key.clone(),epoch,revision,false,result))),
    ])
}
fn remote_open(app:&mut Mercury,id:String,bot:bool)->Task<Message> {
    if app.running || app.bots.remote_busy { app.bots.error=Some(tr("Wait for the current work before switching chats.").into()); return Task::none(); }
    let (Some(key),Some(conn))=(app.chat.route_key(),app.chat.connection()) else { return Task::none() };
    if app.bots.remote_key!=key { return Task::none(); }
    app.bots.remote_open=app.bots.remote_open.wrapping_add(1); let serial=app.bots.remote_open; let epoch=app.run_id;
    let params=if bot {json!({"bot_id":id})} else {json!({"group_id":id})};
    Task::perform(async move {conn.request(if bot {"bots.open"} else {"groups.open"},params).await},move |result|Message::Bot(Action::RemoteOpened(key.clone(),epoch,serial,bot,id.clone(),result)))
}
fn remote_write(app:&mut Mercury,method:&'static str,params:Value,deleted:bool,id:String)->Task<Message> {
    if app.bots.remote_busy || app.running { return Task::none(); }
    let (Some(key),Some(conn))=(app.chat.route_key(),app.chat.connection()) else {return Task::none()};
    if app.bots.remote_key!=key { return Task::none(); }
    app.bots.remote_busy=true; app.bots.remote_write=app.bots.remote_write.wrapping_add(1);
    let serial=app.bots.remote_write; let epoch=app.run_id;
    Task::perform(async move {conn.request(method,params).await},move |result|Message::Bot(Action::RemoteSaved(key.clone(),epoch,serial,deleted,id.clone(),result)))
}
pub(super) fn update_remote(app:&mut Mercury,action:Action)->Task<Message> {
    match action {
        Action::Roster(on)=>{
            if !on && app.chat.roster_audience.is_some() && app.running {app.note(tr("Wait for the current turn before changing scope."));return Task::none();}
            app.bots.roster=on; app.bots.menu=false;
            if on { return remote_refresh(app); }
            app.bots.remote_open=app.bots.remote_open.wrapping_add(1);
            app.bots.remote_write=app.bots.remote_write.wrapping_add(1); app.bots.remote_busy=false;
            app.bots.group_form=None; app.bots.remote_editing=None; app.bots.deleting=None;
            if app.screen==Screen::Bots {app.screen=Screen::Chat;}
            if app.chat.roster_audience.is_some() { return app.select_gateway_scope(None); }
        }
        Action::RemoteRefresh=>return remote_refresh(app),
        Action::RemoteLoaded(key,epoch,revision,bot,result) if remote_current(app,&key,epoch) && app.bots.remote_revision==revision=>match result {
            Ok(value) if bot=>match serde_json::from_value::<Vec<RemoteBot>>(value["bots"].clone()) {Ok(rows)=>app.bots.remote_bots=rows,Err(_)=>app.bots.error=Some(tr("The gateway returned an invalid bot list.").into())},
            Ok(value)=>match serde_json::from_value::<Vec<RemoteGroup>>(value["groups"].clone()) {Ok(rows)=>app.bots.remote_groups=rows,Err(_)=>app.bots.error=Some(tr("The gateway returned an invalid group list.").into())},
            Err(error)=>{if bot {app.bots.remote_bots.clear()} else {app.bots.remote_groups.clear()} app.bots.error=Some(error);}
        },
        Action::Open(id)=>return remote_open(app,id,true),
        Action::OpenGroup(id)=>return remote_open(app,id,false),
        Action::RemoteOpened(key,epoch,serial,bot,id,result) if remote_current(app,&key,epoch) && app.bots.remote_open==serial=>match result {
            Ok(value)=>{
                let Some(root)=app.library.as_ref().map(|l|l.root().to_owned()) else{return Task::none()};
                match roster_summary(&root,&key,bot,&id,&value) {
                    Ok(summary)=>{app.bots.error=None;app.open_remote_roster(summary);return remote_refresh(app);}
                    Err(error)=>app.bots.error=Some(error),
                }
            }
            Err(error)=>app.bots.error=Some(error),
        },
        Action::NewGroup=>{app.bots.remote_open=app.bots.remote_open.wrapping_add(1);app.bots.group_form=Some((String::new(),Default::default())); app.bots.remote_editing=None; app.bots.error=None; app.screen=Screen::Bots;}
        Action::EditGroup(id)=>if let Some(group)=app.bots.remote_groups.iter().find(|g|g.id==id) {
            app.bots.remote_open=app.bots.remote_open.wrapping_add(1);
            app.bots.group_form=Some((group.name.clone(),group.members.iter().map(|m|m.id.clone()).collect())); app.bots.remote_editing=Some(id); app.bots.error=None; app.screen=Screen::Bots;
        },
        Action::GroupName(value)=>if let Some(form)=&mut app.bots.group_form {form.0=value.chars().take(120).collect()},
        Action::GroupMember(id,on)=>if let Some(form)=&mut app.bots.group_form {if on {form.1.insert(id);} else {form.1.remove(&id);}},
        Action::SaveGroup=>if let Some((name,members))=&app.bots.group_form {
            let params=if let Some(id)=&app.bots.remote_editing {json!({"group_id":id,"name":name,"members":members})} else {json!({"name":name,"members":members})};
            return remote_write(app,if app.bots.remote_editing.is_some(){"groups.update"}else{"groups.create"},params,false,String::new());
        },
        Action::DeleteGroup(id)=>{app.bots.remote_open=app.bots.remote_open.wrapping_add(1);app.bots.deleting=Some(id);app.bots.error=None;app.screen=Screen::Bots;}
        Action::ConfirmDelete=>if let Some(id)=app.bots.deleting.clone() {return remote_write(app,"groups.delete",json!({"group_id":id}),true,id);},
        Action::RemoteSaved(key,epoch,serial,deleted,id,result) if remote_current(app,&key,epoch) && app.bots.remote_write==serial=>{
            app.bots.remote_busy=false;
            match result {
                Ok(value)=>{
                    let created=!deleted && app.bots.remote_editing.is_none();
                    app.bots.group_form=None;app.bots.remote_editing=None;app.bots.deleting=None;app.bots.error=None;app.screen=Screen::Chat;
                    if created && value["group"]["scope_id"].is_string() {app.note(tr("Group created. An administrator must register its scope and grant access in Teams."));}
                    if deleted && matches!(&app.chat.roster_audience,Some(mercury_library::RosterAudience::Group{group_id}) if *group_id==id) {app.close_deleted_roster();}
                    return remote_refresh(app);
                }
                Err(error)=>app.bots.error=Some(error),
            }
        }
        Action::RemoteSaved(key,_,serial,_,_,_) if app.chat.route_key().as_deref()==Some(key.as_str()) && app.bots.remote_write==serial=>{app.bots.remote_busy=false;return remote_refresh(app);}
        Action::Cancel=>{app.bots.remote_write=app.bots.remote_write.wrapping_add(1);app.bots.remote_busy=false;app.bots.group_form=None;app.bots.remote_editing=None;app.bots.deleting=None;app.bots.error=None;app.screen=Screen::Chat;}
        _=>{}
    }
    Task::none()
}

fn remote_sidebar(app:&Mercury)->Element<'_,Message> {
    let state=&app.bots; let p=ui::palette(app.dark);
    let mut content=column![row![text(tr("GATEWAY BOTS")).size(11).font(ui::medium()).color(p.muted),Space::new().width(Fill),
        button(text(tr("Refresh")).size(11)).padding([4,6]).style(ui::quiet_button).on_press(Message::Bot(Action::RemoteRefresh)),
        button(text(tr("New group")).size(11)).padding([4,6]).style(ui::quiet_button).on_press(Message::Bot(Action::NewGroup))].align_y(Alignment::Center)].spacing(6);
    if let Some(error)=&state.error {content=content.push(text(error).size(12).color(Color::from_rgb8(220,80,80)));}
    for bot in &state.remote_bots {
        let label=if bot.emoji.is_empty() {bot.display_name.clone()} else {format!("{} {}",bot.emoji,bot.display_name)};
        let selected=matches!(&app.chat.roster_audience,Some(mercury_library::RosterAudience::Bot{registration_id,..}) if registration_id==&bot.id);
        content=content.push(button(text(label).size(13)).padding([6,8]).width(Fill).style(move |theme,status|{let mut style=ui::quiet_button(theme,status);if selected {style.background=Some(Color{a:0.08,..p.accent}.into());}style}).on_press(Message::Bot(Action::Open(bot.id.clone()))));
    }
    if !state.remote_groups.is_empty(){content=content.push(text(tr("GROUP CHATS")).size(11).font(ui::medium()).color(p.muted));}
    for group in &state.remote_groups {
        let selected=matches!(&app.chat.roster_audience,Some(mercury_library::RosterAudience::Group{group_id}) if group_id==&group.id);
        content=content.push(row![button(text(&group.name).size(13)).padding([6,8]).width(Fill).style(move |theme,status|{let mut style=ui::quiet_button(theme,status);if selected {style.background=Some(Color{a:0.08,..p.accent}.into());}style}).on_press(Message::Bot(Action::OpenGroup(group.id.clone()))),
            button(text(tr("Edit")).size(11)).padding([4,6]).style(ui::quiet_button).on_press(Message::Bot(Action::EditGroup(group.id.clone()))),
            button(text(tr("Delete")).size(11)).padding([4,6]).style(ui::quiet_button).on_press(Message::Bot(Action::DeleteGroup(group.id.clone())))].align_y(Alignment::Center));
    }
    if state.remote_bots.is_empty() && state.remote_groups.is_empty() && state.error.is_none() {content=content.push(text(tr("No accessible bots or groups.")).size(12).color(p.muted));}
    scrollable(container(content).padding([8,10])).height(Fill).into()
}

fn remote_view(app:&Mercury)->Element<'_,Message> {
    let state=&app.bots; let p=ui::palette(app.dark);
    let mut body=column![].spacing(14).max_width(720);
    if let Some(error)=&state.error {body=body.push(text(error).size(12).color(Color::from_rgb8(220,80,80)));}
    if let Some((name,members))=&state.group_form {
        body=body.push(text(if state.remote_editing.is_some(){tr("Edit group")}else{tr("New group")}).size(20).font(ui::medium()))
            .push(text_input(tr("Group name"),name).size(13).padding(8).on_input(|v|Message::Bot(Action::GroupName(v))))
            .push(text(tr("Bot members")).size(12).font(ui::medium()));
        for bot in &state.remote_bots {let id=bot.id.clone();body=body.push(iced::widget::checkbox(members.contains(&id)).label(bot.display_name.clone()).on_toggle(move |on|Message::Bot(Action::GroupMember(id.clone(),on))).text_size(13));}
        body=body.push(row![button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
            button(text(if state.remote_busy {tr("Saving…")}else{tr("Save group")}).size(12)).padding([6,12]).on_press_maybe((!state.remote_busy&&!name.trim().is_empty()&&(2..=32).contains(&members.len())).then_some(Message::Bot(Action::SaveGroup)))].spacing(8));
    } else if let Some(id)=&state.deleting {
        let name=state.remote_groups.iter().find(|g|&g.id==id).map(|g|g.name.as_str()).unwrap_or(tr("group"));
        body=body.push(text(crate::tr_format!("Delete {name}?", "确定删除{name}吗？", "確定刪除{name}嗎？")).size(20).font(ui::medium()))
            .push(row![button(text(tr("Cancel")).size(12)).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
                button(text(tr("Delete group")).size(12)).padding([6,12]).on_press_maybe((!state.remote_busy).then_some(Message::Bot(Action::ConfirmDelete)))].spacing(8));
    } else {body=body.push(text(tr("Select a gateway bot or group from the roster.")).size(13).color(p.muted));}
    scrollable(container(body).padding([28,40]).center_x(Fill)).height(Fill).into()
}

fn avatar(bot: &Bot, size: u16, p: ui::Palette) -> Element<'static, Message> {
    let glyph_size = f32::from(size) * 0.55;
    let glyph: Element<'static, Message> = if bot.emoji.is_empty() {
        let initial = bot.display_name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
        text(initial).size(glyph_size).into()
    } else if bot.emoji.chars().all(char::is_alphanumeric) {
        text(bot.emoji.clone()).size(glyph_size).into()
    } else if let Some(face) = super::appearance::emoji_font(&bot.emoji) {
        iced::widget::text(bot.emoji.clone())
            .font(face)
            .shaping(iced::widget::text::Shaping::Advanced)
            .size(glyph_size)
            .into()
    } else {
        ui::icon("robot", glyph_size.round() as u16, p.foreground).into()
    };
    let size = f32::from(size);
    container(glyph).center_x(size).center_y(size)
        .style(move |_| ui::panel(Color { a: 0.12, ..p.accent }, size / 2.0, None))
        .into()
}

/// The roster that replaces the session list while the BOTS tab is active
/// (roster-pane-toolbar.tsx + roster-pane-content.tsx).
pub(super) fn sidebar(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark); let state = &app.bots;
    if app.chat.is_remote() || app.connections.config.mode != super::connections::Mode::Local { return remote_sidebar(app); }
    let active = state.active(app).map(|b| b.name.clone());
    let tool = |glyph: &'static str, message: Message| button(ui::icon(glyph, 14, p.muted)).padding(4).style(ui::quiet_button).on_press(message);
    let header = row![
        text(tr("BOTS")).size(11).font(ui::medium()).color(p.ink(0.55)),
        Space::new().width(Fill),
        iced::widget::tooltip(tool(if state.toasts { "bell" } else { "bell-slash" }, Message::Bot(Action::Toasts)),
            text(if state.toasts { tr("Bot activity notifications on") } else { tr("Bot activity notifications off") }).size(11), iced::widget::tooltip::Position::Bottom),
        iced::widget::tooltip(tool("add", Message::Bot(Action::Menu)), text(tr("New bot or group chat")).size(11), iced::widget::tooltip::Position::Bottom),
    ].spacing(2).align_y(Alignment::Center).padding(iced::Padding { top: 10.0, right: 10.0, bottom: 6.0, left: 10.0 });
    let mut col = column![header];
    if let Some(bot) = state.active(app) && let Some(home) = app.library.as_ref().and_then(|l| l.bot_profile(&bot.name).ok()) {
        col = col.push(container(super::bot_screen::hero(app, &bot.name, &home)).padding([4, 10]));
    }
    if state.menu {
        let item = |glyph: &'static str, label: &'static str, message: Option<Message>| button(row![ui::icon(glyph, 13, p.muted), text(label).size(12)].spacing(8).align_y(Alignment::Center))
            .padding([6, 8]).width(Fill).style(ui::quiet_button).on_press_maybe(message);
        col = col.push(container(column![
            item("hubot", tr("New bot"), Some(Message::Bot(Action::New))),
            item("organization", tr("New group chat"), (state.bots.len() >= 2).then_some(Message::Bot(Action::NewGroup))),
            rule::horizontal(1),
            item("new-folder", tr("New section"), Some(Message::Bot(Action::NewSection(None)))),
        ].spacing(1)).padding(4).width(Fill).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
    }
    if state.bots.is_empty() && state.groups.is_empty() {
        col = col.push(container(column![ui::icon("hubot", 22, p.ink(0.4)), text(tr("No bots yet")).size(13).font(ui::medium()),
            text(tr("Create your first bot.")).size(12).color(p.muted)].spacing(6).align_x(Alignment::Center)).center_x(Fill).center_y(Fill).height(Fill));
        return col.into();
    }
    if let Some(dialog) = &state.dialog {
        col = col.push(container(column![
            text(if dialog.renaming.is_some() { tr("Rename section") } else { tr("New section") }).size(12).font(ui::medium()),
            text_input(tr("e.g. Clients"), &dialog.name).size(13).padding([6, 8]).on_input(|v| Message::Bot(Action::SectionName(v))).on_submit(Message::Bot(Action::SaveSection)),
            row![Space::new().width(Fill), button(text(tr("Cancel")).size(12)).padding([4, 10]).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
                button(text(if dialog.renaming.is_some() { tr("Rename") } else { tr("Create") }).size(12)).padding([4, 10]).on_press_maybe((!dialog.name.trim().is_empty()).then_some(Message::Bot(Action::SaveSection)))].spacing(6),
        ].spacing(8)).padding(8).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
    }
    let section_of = |bot: &Bot| state.assigned.get(&bot.name).filter(|id| state.sections.iter().any(|s| &s.id == *id)).cloned();
    let mut groups: Vec<(Option<&Section>, Vec<&Bot>)> = state.sections.iter().map(|s| (Some(s), state.bots.iter().filter(|b| section_of(b).as_deref() == Some(s.id.as_str())).collect())).collect();
    groups.push((None, state.bots.iter().filter(|b| section_of(b).is_none()).collect()));
    let mut list = column![].spacing(1);
    for (section, bots) in groups {
        if !state.sections.is_empty() {
            let label = section.map_or(tr("Unassigned").to_owned(), |s| s.name.clone());
            let mut head = row![text(label.to_uppercase()).size(11).font(ui::medium()).color(p.ink(0.55)), Space::new().width(Fill)].align_y(Alignment::Center);
            if let Some(section) = section { head = head.push(button(ui::icon("ellipsis", 12, p.muted)).padding(2).style(ui::quiet_button).on_press(Message::Bot(Action::SectionMenu(section.id.clone())))); }
            list = list.push(container(head).padding(iced::Padding { top: 10.0, right: 4.0, bottom: 4.0, left: 8.0 }));
            if let Some(section) = section && state.section_menu.as_deref() == Some(section.id.as_str()) {
                let id = section.id.clone();
                let item = |label: &'static str, message: Message| button(text(label).size(12)).padding([5, 8]).width(Fill).style(ui::quiet_button).on_press(message);
                list = list.push(container(column![item(tr("Rename…"), Message::Bot(Action::RenameSection(id.clone()))), item(tr("Move up"), Message::Bot(Action::MoveSection(id.clone(), -1))),
                    item(tr("Move down"), Message::Bot(Action::MoveSection(id.clone(), 1))), item(tr("Delete section"), Message::Bot(Action::DeleteSection(id)))].spacing(1))
                    .padding(4).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
            }
            if section.is_some() && bots.is_empty() { list = list.push(container(text(tr("Right-click a bot to move it here")).size(11).color(p.muted)).padding([2, 8])); }
        }
        for bot in bots {
        let selected = active.as_deref() == Some(bot.name.as_str()) && app.screen == Screen::Chat;
        let subtitle = if bot.description.is_empty() { format!("@{}", bot.name) } else { bot.description.clone() };
        let row_content = row![avatar(bot, 24, p), column![text(bot.display_name.clone()).size(13), text(clip(&subtitle, 30)).size(11).color(p.muted)].spacing(1)]
            .spacing(9).align_y(Alignment::Center);
        let bot_row = button(row_content).padding([5, 8]).width(Fill).on_press(Message::Bot(Action::Open(bot.name.clone())))
            .style(move |t, s| { let mut style = ui::quiet_button(t, s); if selected { style.background = Some(Color { a: 0.08, ..p.accent }.into()); } style });
        list = list.push(iced::widget::mouse_area(bot_row).on_right_press(Message::Bot(Action::RowMenu(bot.name.clone()))));
        if state.row_menu.as_deref() == Some(bot.name.as_str()) {
            let name = bot.name.clone();
            let item = |label: String, message: Message| button(text(label).size(12)).padding([5, 8]).width(Fill).style(ui::quiet_button).on_press(message);
            let mut menu = column![item(tr("Edit…").into(), Message::Bot(Action::Edit(name.clone())))].spacing(1);
            menu = menu.push(container(text(tr("Move to section")).size(11).color(p.muted)).padding([4, 8]));
            for section in &state.sections { menu = menu.push(item(format!("  {}", section.name), Message::Bot(Action::MoveTo(name.clone(), Some(section.id.clone()))))); }
            menu = menu.push(item(tr("  New section…").into(), Message::Bot(Action::NewSection(Some(name.clone())))));
            if section_of(bot).is_some() { menu = menu.push(item(tr("Remove from section").into(), Message::Bot(Action::MoveTo(name.clone(), None)))); }
            menu = menu.push(rule::horizontal(1)).push(item(tr("Delete…").into(), Message::Bot(Action::Delete(name))));
            list = list.push(container(menu).padding(4).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
        }
        }
    }
    if !state.groups.is_empty() {
        list = list.push(container(text(tr("GROUP CHATS")).size(11).font(ui::medium()).color(p.ink(0.55))).padding(iced::Padding { top: 12.0, right: 4.0, bottom: 4.0, left: 8.0 }));
        let open = app.current.as_ref().and_then(|c| c.bot.clone());
        for group in &state.groups {
            let selected = open.as_deref() == Some(format!("group:{}", group.id).as_str()) && app.screen == Screen::Chat;
            let names: Vec<String> = group.members.iter().map(|m| state.bots.iter().find(|b| &b.name == m).map_or(m.clone(), |b| b.display_name.clone())).collect();
            let row_content = row![ui::icon("organization", 14, p.muted), column![text(group.name.clone()).size(13), text(clip(&names.join(", "), 30)).size(11).color(p.muted)].spacing(1)].spacing(9).align_y(Alignment::Center);
            let button = button(row_content).padding([5, 8]).width(Fill).on_press(Message::Bot(Action::OpenGroup(group.id.clone())))
                .style(move |t, s| { let mut style = ui::quiet_button(t, s); if selected { style.background = Some(Color { a: 0.08, ..p.accent }.into()); } style });
            list = list.push(iced::widget::mouse_area(button).on_right_press(Message::Bot(Action::DeleteGroup(group.id.clone()))));
        }
    }
    col.push(scrollable(container(list).padding([0, 6])).height(Fill)).into()
}

fn clip(value: &str, max: usize) -> String {
    if value.chars().count() <= max { value.into() } else { format!("{}…", value.chars().take(max - 1).collect::<String>()) }
}

/// Main area for the BOTS tab: hero, roster cards, and the create/edit/delete dialogs.
pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark); let state = &app.bots;
    if app.chat.is_remote() || app.connections.config.mode != super::connections::Mode::Local { return remote_view(app); }
    let mut body = column![].spacing(18).max_width(820);
    if let Some(error) = &state.error {
        body = body.push(container(text(error.as_str()).size(12)).padding([8, 12]).width(Fill).style(move |_| ui::panel(Color { a: 0.08, ..p.accent }, 6.0, Some(p.border))));
    } else if let Some(banner) = &app.banner {
        body = body.push(app.banner_view(banner));
    }
    if let Some((name, members)) = &state.group_form {
        body = body.push(text(tr("New group chat")).size(22).font(ui::medium()))
            .push(column![text(tr("Name")).size(12).font(ui::medium()), text_input(tr("Research team"), name).on_input(|v| Message::Bot(Action::GroupName(v))).size(13).padding(8)].spacing(6))
            .push(text(tr("Members · each one replies in turn, in its own voice")).size(12).font(ui::medium()));
        for bot in &state.bots {
            let on = members.contains(&bot.name); let id = bot.name.clone();
            body = body.push(iced::widget::checkbox(on).label(bot.display_name.clone()).on_toggle(move |v| Message::Bot(Action::GroupMember(id.clone(), v))).text_size(13));
        }
        body = body.push(row![Space::new().width(Fill), button(text(tr("Cancel")).size(13)).padding([7, 14]).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
            button(text(tr("Create group chat")).size(13)).padding([7, 14]).on_press_maybe((!name.trim().is_empty() && members.len() >= 2).then_some(Message::Bot(Action::SaveGroup)))].spacing(8));
        return scrollable(container(body).padding([28, 40]).center_x(Fill)).height(Fill).into();
    }
    if let Some(form) = &state.form {
        let title = if form.editing.is_some() { tr("Edit bot") } else { tr("New bot") };
        let field = |label: &'static str, hint: &'static str| column![text(label).size(12).font(ui::medium()), text(hint).size(11).color(p.muted)].spacing(2);
        let can_save = !form.name.trim().is_empty();
        let mut actions = row![Space::new().width(Fill), button(text(tr("Cancel")).size(13)).padding([7, 14]).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel))].spacing(8);
        if form.editing.is_some() {
            actions = actions.push(button(text(tr("Save and refresh current chat")).size(13)).padding([7, 14]).style(ui::quiet_button)
                .on_press_maybe(form.refresh_profile(app).map(|_| Message::Bot(Action::SaveAndRefresh))));
        }
        actions = actions.push(button(text(if form.editing.is_some() { tr("Save") } else { tr("Create bot") }).size(13)).padding([7, 14]).on_press_maybe(can_save.then_some(Message::Bot(Action::Save))));
        body = body.push(text(title).size(22).font(ui::medium()))
            .push(row![
                column![field(tr("Icon"), tr("An emoji.")), text_input("🤖", &form.emoji).on_input(|v| Message::Bot(Action::Emoji(v))).size(16).padding(8).width(70)].spacing(6),
                column![field(tr("Name"), tr("How you and other agents address it.")), text_input(tr("Research Helper"), &form.name).on_input(|v| Message::Bot(Action::Name(v))).size(13).padding(8)].spacing(6).width(Fill),
            ].spacing(14))
            .push(column![field(tr("Description"), tr("One line shown in the roster.")), text_input(tr("Finds and summarizes papers"), &form.description).on_input(|v| Message::Bot(Action::Description(v))).size(13).padding(8)].spacing(6))
            .push(column![field(if form.editing.is_some() { "SOUL.md" } else { tr("Instructions") }, tr("Its personality and how it should work. Saved to the bot's SOUL.md.")),
                text_editor(&form.soul).on_action(|a| Message::Bot(Action::Soul(a))).height(200).size(13).padding(10)].spacing(6))
            .push(text(tr(super::profiles::INSTRUCTION_SAVE_HINT)).size(12).color(p.muted))
            .push(actions);
        return scrollable(container(body).padding([28, 40]).center_x(Fill)).height(Fill).into();
    }
    if let Some(name) = &state.deleting {
        let label = state.bots.iter().find(|b| &b.name == name).map_or(name.clone(), |b| b.display_name.clone());
        let (description, action) = if name.starts_with("group:") {
            (tr("Its conversation moves to Archived sessions."), tr("Delete group"))
        } else {
            (tr("Its chat moves to Archived sessions. Mercury deletes the profile files only when it can verify this bot owns them."), tr("Delete bot"))
        };
        body = body.push(text(crate::tr_format!("Delete {label}?", "确定删除{label}吗？", "確定刪除{label}嗎？")).size(20).font(ui::medium()))
            .push(text(description).size(13).color(p.muted))
            .push(row![button(text(tr("Cancel")).size(13)).padding([7, 14]).style(ui::quiet_button).on_press(Message::Bot(Action::Cancel)),
                button(text(action).size(13)).padding([7, 14]).on_press(Message::Bot(Action::ConfirmDelete))].spacing(8));
        return container(body).padding([28, 40]).center_x(Fill).into();
    }
    body = body.push(row![column![text(tr("Bots")).size(40).font(crate::appearance::DISPLAY_FONT).line_height(1.1),
            text(tr("Named agents with their own personality, memory and settings. Each bot keeps one ongoing chat.")).size(13).color(p.muted)].spacing(4).width(Fill),
        button(row![ui::icon("add", 13, Color::WHITE), text(tr("New bot")).size(13).color(Color::WHITE)].spacing(6).align_y(Alignment::Center)).padding([7, 14])
            .on_press(Message::Bot(Action::New)).style(move |_, s| button::Style { background: Some(Color { a: if s == button::Status::Hovered { 0.85 } else { 1.0 }, ..p.accent }.into()),
                text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() })].align_y(Alignment::Center));
    if state.bots.is_empty() {
        body = body.push(container(column![ui::icon("robot", 28, p.muted), text(tr("No bots yet")).size(15).font(ui::medium()),
            text(tr("Create a bot to give an agent a name, a personality and a chat of its own.")).size(13).color(p.muted)].spacing(8).align_x(Alignment::Center))
            .padding(40).center_x(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
    }
    for chunk in state.bots.chunks(2) {
        let mut line = row![].spacing(12);
        for bot in chunk {
            let card = column![
                row![avatar(bot, 36, p), column![text(bot.display_name.clone()).size(15).font(ui::medium()), text(format!("@{}", bot.name)).size(11).color(p.muted)].spacing(2)].spacing(10).align_y(Alignment::Center),
                text(if bot.description.is_empty() { tr("No description").to_owned() } else { bot.description.clone() }).size(12).color(p.muted),
                rule::horizontal(1),
                row![button(text(tr("Chat")).size(12)).padding([4, 12]).on_press(Message::Bot(Action::Open(bot.name.clone()))), Space::new().width(Fill),
                    button(text(tr("Edit")).size(12)).padding([4, 10]).style(ui::quiet_button).on_press(Message::Bot(Action::Edit(bot.name.clone()))),
                    button(text(tr("Delete")).size(12)).padding([4, 10]).style(ui::quiet_button).on_press(Message::Bot(Action::Delete(bot.name.clone())))].spacing(4).align_y(Alignment::Center),
            ].spacing(10);
            line = line.push(container(card).padding(14).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
        }
        if chunk.len() == 1 { line = line.push(Space::new().width(Fill)); }
        body = body.push(line);
    }
    scrollable(container(body).padding([28, 40]).center_x(Fill)).height(Fill).into()
}

#[cfg(test)]
mod lifecycle_tests;
