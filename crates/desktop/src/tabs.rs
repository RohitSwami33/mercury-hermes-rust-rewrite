//! Local session tabs. Geometry and verbs follow stock PaneTab/PaneTabStrip
//! and tree/renderer/tree-group.tsx at 0284ce17. Closing a tab does not delete
//! its session, draft, queued messages, or attachments.
use super::Message;
use iced::{Rectangle, Task, advanced::widget::{self, Id, Operation, operation::Outcome}};
use mercury_library::{ArchiveFilter, Library, SessionQuery, SessionSource, SessionSummary};
use serde::{Deserialize, Serialize};
use std::{collections::{HashMap, HashSet}, fs, io::Write, path::Path};
use tempfile::NamedTempFile;

#[derive(Clone)]
pub(super) struct Tab { pub id: String, pub title: String, pub draft: bool }
#[derive(Clone, Default)]
pub(super) struct State {
    pub entries: Vec<Tab>, pub active: Option<String>, pub hover: Option<String>,
    pub menu: Option<String>, pub dragging: Option<String>, pub scroll_x: f32,
    pub portal_scroll_x: f32, pub portal_menu_offset: Option<f32>, closed: Vec<String>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved { order: Vec<String>, active: Option<String>, closed: Vec<String> }

#[derive(Clone, Debug)]
pub(super) enum Action {
    Press(String), Select(String), Close(String), CloseOthers(String), CloseToRight(String), CloseAll,
    Reopen, Next(bool), Menu(String), Hover(Option<String>), Scroll(f32), Release, Dismiss,
    PortalScroll(f32), PortalMenuMeasured(String, Option<f32>),
}

impl State {
    pub fn load(catalog:&mercury_library::CatalogSnapshot)->Self {
        let saved:Saved=fs::read(catalog.root().join("desktop-tabs.json")).ok().and_then(|bytes|serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        if saved.order.is_empty() && saved.closed.is_empty() { return Self::default(); }
        let summaries=catalog.list_sessions(&SessionQuery{archive:ArchiveFilter::All,..Default::default()}).unwrap_or_default();
        let summaries:HashMap<_,_>=summaries.into_iter().map(|summary|(summary.id.clone(),summary)).collect();
        let mut state=Self::default();let mut seen=HashSet::new();
        for id in saved.order {
            if !seen.insert(id.clone()){continue}
            if let Some(summary)=summaries.get(&id) && !summary.archived {
                state.entries.push(Tab {id,title:summary.title.clone(),draft:empty_native(summary)});
            }
        }
        state.active=saved.active.filter(|id|state.entries.iter().any(|tab|&tab.id==id));
        state.closed=saved.closed.into_iter().filter(|id|summaries.contains_key(id)&&!state.entries.iter().any(|tab|&tab.id==id)).take(30).collect();
        state
    }
    pub fn save(&self,root:&Path)->Result<(),String> {
        let saved=Saved{order:self.entries.iter().map(|tab|tab.id.clone()).collect(),active:self.active.clone(),closed:self.closed.clone()};
        let mut file=NamedTempFile::new_in(root).map_err(|e|e.to_string())?;
        serde_json::to_writer(&mut file,&saved).map_err(|e|e.to_string())?;
        file.flush().and_then(|_|file.as_file().sync_all()).map_err(|e|e.to_string())?;
        file.persist(root.join("desktop-tabs.json")).map_err(|e|e.to_string())?;Ok(())
    }
    pub fn activate(&mut self,summary:&SessionSummary,draft:bool) {
        if let Some(tab)=self.entries.iter_mut().find(|tab|tab.id==summary.id){tab.title=summary.title.clone();tab.draft=draft;}
        else{self.entries.push(Tab{id:summary.id.clone(),title:summary.title.clone(),draft});}
        self.active=Some(summary.id.clone());self.menu=None;
        self.closed.retain(|id|id!=&summary.id);
    }
    pub fn summary(&mut self,summary:&SessionSummary) {
        if let Some(tab)=self.entries.iter_mut().find(|tab|tab.id==summary.id){tab.title=summary.title.clone();if summary.title!="New chat"||!matches!(summary.source,SessionSource::Native|SessionSource::LegacyRust){tab.draft=false;}}
    }
    pub fn committed(&mut self,id:&str) {if let Some(tab)=self.entries.iter_mut().find(|tab|tab.id==id){tab.draft=false;}}
    pub fn close(&mut self,id:&str)->Option<String> {
        let index=self.entries.iter().position(|tab|tab.id==id)?;
        let tab=self.entries.remove(index);self.closed.retain(|closed|closed!=&tab.id);self.closed.push(tab.id);if self.closed.len()>30{self.closed.remove(0);}
        self.menu=None;self.dragging=None;
        if self.active.as_deref()==Some(id){self.active=self.entries.get(index.saturating_sub(1)).or_else(||self.entries.first()).map(|tab|tab.id.clone());}
        self.active.clone()
    }
    pub fn next(&self,forward:bool)->Option<String> {
        if self.entries.is_empty(){return None}
        let index=self.active.as_ref().and_then(|id|self.entries.iter().position(|tab|&tab.id==id)).unwrap_or(0);
        let next=if forward{(index+1)%self.entries.len()}else{(index+self.entries.len()-1)%self.entries.len()};Some(self.entries[next].id.clone())
    }
    pub fn reopen(&mut self)->Option<String> {while let Some(id)=self.closed.pop(){if !self.entries.iter().any(|tab|tab.id==id){return Some(id)}}None}
    pub fn move_to(&mut self,id:&str,target:&str)->bool {
        let Some(from)=self.entries.iter().position(|tab|tab.id==id)else{return false};let Some(to)=self.entries.iter().position(|tab|tab.id==target)else{return false};if from==to{return false}
        let tab=self.entries.remove(from);self.entries.insert(to.min(self.entries.len()),tab);true
    }
    pub fn reusable(&self,library:&Library,project:Option<&str>)->Option<SessionSummary> {
        self.entries.iter().filter(|tab|tab.draft).find_map(|tab|library.session(&tab.id).ok().filter(|summary|summary.project_id.as_deref()==project&&pristine(summary)))
    }
}

fn draft_metadata(summary:&SessionSummary)->bool {
    !summary.archived && summary.title=="New chat"
        && matches!(summary.source,SessionSource::Native|SessionSource::LegacyRust)
}
pub(super) fn draft_surface(summary:&SessionSummary,history:&mercury_engine::History)->bool {
    draft_metadata(summary) && history.turns.is_empty()
}
pub(super) fn empty_native(summary:&SessionSummary)->bool {
    if !draft_metadata(summary){return false}
    mercury_engine::saved_conversation(&summary.directory).ok().flatten().is_some_and(|(history,_)|history.turns.is_empty())
}
pub(super) fn pristine(summary:&SessionSummary)->bool {
    empty_native(summary)
        && fs::read_to_string(summary.directory.join("draft.txt")).map(|draft|draft.trim().is_empty()).unwrap_or(true)
        && fs::read(summary.directory.join("draft-attachments.json")).ok().and_then(|bytes|serde_json::from_slice::<Vec<serde_json::Value>>(&bytes).ok()).is_none_or(|files|files.is_empty())
        && !summary.directory.join("queued-prompts.json").exists()
}

pub(super) const MENU_WIDTH: f32 = 180.0;
pub(super) const HEADER_PADDING_X: f32 = 12.0;
pub(super) const PORTAL_HEADER_PADDING_X: f32 = 14.0;
pub(super) const PORTAL_HEADER_ID: &str = "mercury-portal-chat-header";

pub(super) fn portal_tab_id(id: &str) -> Id {
    Id::from(format!("mercury-portal-session-tab-{id}"))
}

struct PortalMenuAnchor {
    tab_id: Id,
    tab: Option<Rectangle>,
    header: Option<Rectangle>,
}

impl Operation<Option<f32>> for PortalMenuAnchor {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Option<f32>>)) {
        operate(self)
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if id == Some(&self.tab_id) {
            self.tab = Some(bounds);
        } else if id == Some(&Id::new(PORTAL_HEADER_ID)) {
            self.header = Some(bounds);
        }
    }

    fn finish(&self) -> Outcome<Option<f32>> {
        // Scrollable's widget operation visits the unshifted content layout.
        Outcome::Some(self.tab.zip(self.header).map(|(tab, header)| {
            tab.x - header.x - PORTAL_HEADER_PADDING_X
        }))
    }
}

pub(super) fn measure_portal_menu(id: String) -> Task<Message> {
    let anchor = PortalMenuAnchor { tab_id: portal_tab_id(&id), tab: None, header: None };
    widget::operate(anchor).map(move |x| Message::Tab(Action::PortalMenuMeasured(id.clone(), x)))
}

/// Uppercase 11px labels use about 7.6px per column, plus the status dot, close button and padding.
pub(super) fn tab_width(tab:&Tab)->f32 {
    use unicode_width::UnicodeWidthStr;
    let label = if tab.draft { crate::i18n::tr("NEW SESSION") } else { tab.title.as_str() };
    (label.width().min(19) as f32 * 7.6 + 64.).clamp(112., 210.)
}

/// Horizontal start position of tab `index` inside the tab strip.
pub(super) fn tab_offset(entries: &[Tab], index: usize) -> f32 {
    entries.iter().take(index).map(tab_width).sum()
}

/// Computes `(left_padding, menu_width)` so the context menu opens directly under the
/// right-clicked tab while staying within `available_width` even on narrow windows or
/// horizontally scrolled tab strips.
pub(super) fn menu_layout(tab_offset: f32, scroll_x: f32, available_width: f32, inset: f32) -> (f32, f32) {
    let inner = (available_width - inset * 2.0).max(0.0);
    let width = MENU_WIDTH.min(inner);
    let visible_x = (tab_offset - scroll_x).max(0.0);
    let max_offset = (inner - width).max(0.0);
    (inset + visible_x.min(max_offset), width)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_active_native_empty_chats_are_drafts() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let mut chat = library.create_session(None, Some("New chat")).unwrap();
        let (writer, history) = mercury_engine::ConversationWriter::open(&chat.directory).unwrap();
        writer.save(&history).unwrap();
        drop(writer);
        for (source, native) in [
            (SessionSource::Native, true),
            (SessionSource::LegacyRust, true),
            (SessionSource::Upstream {
                database: root.path().join("import.db"), session_id: "import".into(), imported_at: String::new(),
            }, false),
        ] {
            chat.source = source;
            assert_eq!(draft_surface(&chat, &history), native);
            assert_eq!(empty_native(&chat), native);
            chat.archived = true;
            assert!(!draft_surface(&chat, &history));
            assert!(!empty_native(&chat));
            chat.archived = false;
        }
        chat.source = SessionSource::Native;
        chat.title = "Saved chat".into();
        assert!(!draft_surface(&chat, &history));
        assert!(!empty_native(&chat));
    }

    #[test]
    fn wide_tab_titles_and_truncation_preserve_whole_graphemes() {
        use crate::ui::short;
        let width = |title: &str| tab_width(&Tab { id: String::new(), title: title.into(), draft: false });
        assert_eq!(width("中"), 112.);
        assert!(width("中文標題") > width("中"));
        assert_eq!(width("中文標題"), width("12345678"));
        assert_eq!(width("abcdef👩‍💻"), width("12345678"));
        assert_eq!(short("中文標題", 8), "中文標題");
        assert_eq!(short("简体中文", 5), "简体…");
        assert_eq!(short("e\u{301}👩‍💻中文", 4), "e\u{301}👩‍💻…");
        assert_eq!(short("x中文", 3), "x…");
        assert_eq!(short("中文", 0), "");
        assert_eq!(short("Hello", 4), "Hel…");
    }

    #[test]
    fn draft_tabs_measure_the_localized_label() {
        use crate::i18n::{Language, activate};
        let draft = Tab { id: String::new(), title: String::new(), draft: true };
        for (language, label) in [(Language::Simplified, "新建会话"), (Language::Traditional, "新增工作階段")] {
            activate(Some(language));
            let named = Tab { id: String::new(), title: label.into(), draft: false };
            assert_eq!(tab_width(&draft), tab_width(&named));
        }
    }

    #[test]
    fn restore_keeps_the_active_tab_after_128_saved_entries() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let active = library.create_session(None, Some("Last")).unwrap();
        let mut order: Vec<_> = (0..128).map(|i| format!("closed-{i}")).collect();
        order.push(active.id.clone());
        fs::write(root.path().join("desktop-tabs.json"), serde_json::to_vec(&Saved {
            order, active:Some(active.id.clone()), closed:vec![],
        }).unwrap()).unwrap();
        let restored = State::load(&library.catalog_snapshot().unwrap());
        assert_eq!(restored.active.as_deref(), Some(active.id.as_str()));
        assert_eq!(restored.entries[0].id, active.id);
    }

    #[test]
    fn menu_layout_aligns_under_tab_and_clamps_in_narrow_windows() {
        let entries = vec![
            Tab { id: "a".into(), title: "First".into(), draft: false },
            Tab { id: "b".into(), title: "Second session".into(), draft: false },
            Tab { id: "c".into(), title: "Third session".into(), draft: false },
        ];
        // First tab aligns at the header's left inset.
        assert_eq!(menu_layout(tab_offset(&entries, 0), 0.0, 900.0, HEADER_PADDING_X), (12.0, 180.0));

        // Third tab aligns directly under tab 2 in a wide window.
        let third_x = tab_offset(&entries, 2);
        let (left, width) = menu_layout(third_x, 0.0, 900.0, HEADER_PADDING_X);
        assert_eq!((left, width), (12.0 + third_x, 180.0));

        // Horizontal tab scroll shifts the menu back under the tab's visible position.
        let (scrolled_left, scrolled_width) = menu_layout(third_x, 120.0, 900.0, HEADER_PADDING_X);
        assert_eq!((scrolled_left, scrolled_width), (12.0 + third_x - 120.0, 180.0));

        // Narrow window clamps the left offset so the 180px menu never overflows the right edge.
        let (narrow_left, narrow_width) = menu_layout(third_x, 0.0, 300.0, HEADER_PADDING_X);
        assert_eq!(narrow_width, 180.0);
        assert_eq!(narrow_left, 300.0 - 12.0 - 180.0);
        assert!(narrow_left + narrow_width <= 300.0 - 12.0);

        // Ultra-narrow window shrinks the menu width to fit within the header insets.
        let (tiny_left, tiny_width) = menu_layout(third_x, 0.0, 160.0, HEADER_PADDING_X);
        assert_eq!((tiny_left, tiny_width), (12.0, 136.0));
        assert_eq!(menu_layout(third_x, third_x + 20.0, 900.0, PORTAL_HEADER_PADDING_X), (14.0, 180.0));
    }
}
