//! Published v0.23.3 Command Center session list / Agents panel projected onto
//! the native runtime's real local catalog and single interactive session.
//! Sources: app/command-center/index.tsx, app/agents/index.tsx, overlay primitives.
use crate::i18n::tr;
use crate::appearance::text;
use super::{Mercury, Message, Screen, ui};
use mercury_engine::{Entry, Status};
use mercury_library::{SessionSource, SessionSummary};
use iced::{
    Alignment, Border, Color, Element, Fill, Font, Padding,
    widget::{Space, button, column, container, row, scrollable, text_input},
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Source {
    #[default]
    All,
    Native,
    Imported,
    Archived,
}
impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::All => tr("All sources"),
            Self::Native => tr("Local"),
            Self::Imported => tr("Imported"),
            Self::Archived => tr("Archived"),
        }
    }
    fn matches(self, session: &SessionSummary) -> bool {
        match self {
            Self::All => true,
            Self::Native => !matches!(session.source, SessionSource::Upstream { .. }),
            Self::Imported => matches!(session.source, SessionSource::Upstream { .. }),
            Self::Archived => session.archived,
        }
    }
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let query = app.command_search.trim().to_lowercase();
    let mut matches = app
        .command_sessions
        .iter()
        .filter(|session| {
            if !app.command_source.matches(session) {
                return false;
            }
            let project = session
                .project_id
                .as_ref()
                .and_then(|id| app.projects.iter().find(|project| &project.id == id))
                .map(|project| project.name.as_str())
                .unwrap_or("");
            let haystack = format!(
                "{} {} {} {}",
                session.title,
                session.id,
                source_label(&session.source),
                project
            )
            .to_lowercase();
            query.is_empty() || haystack.contains(&query)
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    let total = matches.len();
    let mut filters = row![].spacing(4);
    for source in [
        Source::All,
        Source::Native,
        Source::Imported,
        Source::Archived,
    ] {
        let selected = source == app.command_source;
        filters = filters.push(
            button(text(source.label()).size(11))
                .on_press(Message::CommandSource(source))
                .padding([5, 9])
                .style(move |_, status| choice_style(p, selected, status)),
        );
    }
    let mut content = column![filters, Space::new().height(12)].spacing(2);
    if let Some(error) = &app.command_error {
        content = content.push(text(error).size(12).color(p.muted));
    }
    if total == 0 {
        content = content.push(
            container(
                text(if query.is_empty() && app.command_source == Source::All {
                    tr("No sessions yet.")
                } else {
                    tr("No matching results found.")
                })
                .size(13)
                .color(p.muted),
            )
            .width(Fill)
            .height(180)
            .center_x(Fill)
            .center_y(180),
        );
    } else {
        for session in matches.into_iter().take(250) {
            content = content.push(session_row(app, session));
        }
        if total > 250 {
            content=content.push(container(text(crate::tr_format!("Showing 250 of {total} matching sessions. Search by title, session ID, project, or source to narrow the list.", "共 {total} 个匹配的会话，显示其中 250 个。按标题、会话 ID、项目或来源搜索以缩小范围。", "共 {total} 個匹配的工作階段，顯示其中 250 個。按標題、工作階段 ID、專案或來源搜尋以縮小範圍。")).size(11).color(p.muted)).padding([16,0]));
        }
    }
    let search = text_input(tr("Search sessions"), &app.command_search)
        .on_input(Message::CommandSearch)
        .size(12)
        .padding([6, 8])
        .width(280)
        .style(move |theme, status| {
            let mut style = text_input::default(theme, status);
            style.background = Color::TRANSPARENT.into();
            style.border.width = 0.0;
            style.value = p.foreground;
            style.placeholder = p.muted;
            style
        });
    let body = column![
        container(
            row![
                search,
                Space::new().width(Fill),
                text(crate::tr_format!("{total} sessions", "{total} 个会话", "{total} 個工作階段")).size(11).color(p.muted)
            ]
            .align_y(Alignment::Center)
        )
        .padding(Padding {
            top: 0.0,
            right: 32.0,
            bottom: 12.0,
            left: 24.0
        }),
        scrollable(container(content).padding([0, 32]).width(Fill)).height(Fill)
    ]
    .height(Fill);
    shell(app, tr("Sessions"), body.into(), false)
}

pub(super) fn agents(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let state = if app.stopping {
        tr("Stop requested")
    } else if !app.approvals.is_empty() {
        tr("Awaiting approval")
    } else if app.running {
        tr("Running")
    } else {
        tr("Idle")
    };
    let mut content = column![
        text(tr("Local")).size(18).font(medium()),
        text(state)
            .size(12)
            .color(if app.running { p.accent } else { p.muted }),
        Space::new().height(12),
        metadata(tr("Profile"), "default".to_owned(), p),
        metadata(tr("Provider"), provider_label(app).to_owned(), p),
        metadata(
            tr("Model"),
            app.history
                .turns
                .last()
                .map(|turn| turn.model.clone())
                .filter(|model| !model.is_empty())
                .unwrap_or_else(|| app.config.model.clone()),
            p
        ),
    ]
    .spacing(9);
    if let Some(session) = &app.current {
        content = content
            .push(Space::new().height(16))
            .push(text(&session.title).size(14).font(medium()))
            .push(metadata(tr("Session"), session.id.clone(), p))
            .push(metadata(
                tr("Source"),
                source_label(&session.source).to_owned(),
                p,
            ));
        if let Some(project) = app.chat_project() {
            content = content.push(metadata(tr("Project"), project.name.clone(), p));
        }
        if let Some(turn) = app.history.turns.last() {
            content = content.push(text(short(super::group_prompt(&turn.prompt).0, 900)).size(12).color(p.muted));
            if let Status::Failed(reason) = &turn.status {
                content = content.push(text(reason).size(12).color(p.muted));
            }
        }
        let mut actions = row![
            button(text(tr("Open session")).size(12))
                .on_press(Message::Navigate(Screen::Chat))
                .padding([6, 10])
                .style(button::secondary)
        ]
        .spacing(8);
        if app.running {
            let mut stop = button(
                text(if app.stopping {
                    tr("Stop requested")
                } else {
                    tr("Stop")
                })
                .size(12),
            )
            .padding([6, 10])
            .style(button::danger);
            if !app.stopping {
                stop = stop.on_press(Message::Stop);
            }
            actions = actions.push(stop);
        }
        content = content.push(actions);
    } else {
        content = content.push(text(tr("No session selected.")).size(12).color(p.muted));
    }
    if let Some(approval) = app.approvals.first() {
        let arguments = serde_json::from_str::<serde_json::Value>(&approval.call.arguments)
            .and_then(|value| serde_json::to_string_pretty(&value))
            .unwrap_or_else(|_| approval.call.arguments.clone());
        content = content
            .push(Space::new().height(18))
            .push(text(tr("Approval required")).size(14).font(medium()))
            .push(text(&approval.call.name).size(12).font(Font::MONOSPACE))
            .push(
                scrollable(
                    container(
                        text(arguments)
                            .size(11)
                            .font(Font::MONOSPACE)
                            .color(p.muted),
                    )
                    .padding(10),
                )
                .height(150),
            )
            .push(
                row![
                    button(text(tr("Deny")).size(12))
                        .on_press(Message::Approve(approval.call.id.clone(), approval.generation, false))
                        .padding([6, 10])
                        .style(button::secondary),
                    button(text(tr("Allow once")).size(12))
                        .on_press(Message::Approve(approval.call.id.clone(), approval.generation, true))
                        .padding([6, 10])
                        .style(button::primary)
                ]
                .spacing(8),
            );
    }
    content = content.push(Space::new().height(18)).push(spawn_tree(app));
    let records = app
        .history
        .turns
        .iter()
        .flat_map(|turn| &turn.entries)
        .filter(|entry| matches!(entry, Entry::Tool { .. }))
        .count();
    if records > 0 {
        content = content.push(Space::new().height(12)).push(
            text(crate::tr_format!("{records} tool results recorded in this session", "本次会话已记录 {records} 条工具结果", "本次工作階段已記錄 {records} 條工具結果"))
                .size(11)
                .color(p.muted),
        );
    }
    shell(
        app,
        tr("Agents"),
        scrollable(container(content).padding([12, 32]).width(Fill))
            .height(Fill)
            .into(),
        true,
    )
}

fn session_row<'a>(app: &'a Mercury, session: &'a SessionSummary) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    let current = app
        .current
        .as_ref()
        .is_some_and(|active| active.id == session.id);
    let live = current && app.running;
    let state = if live {
        if !app.approvals.is_empty() {
            tr("Awaiting approval")
        } else if app.stopping {
            tr("Stop requested")
        } else {
            tr("Running")
        }
    } else if session.archived {
        tr("Archived")
    } else if current && app.fresh_draft {
        tr("Draft")
    } else {
        tr("Saved")
    };
    let mut details = format!("{} · {}", source_label(&session.source), session.updated_at);
    if let Some(project) = session
        .project_id
        .as_ref()
        .and_then(|id| app.projects.iter().find(|project| &project.id == id))
    {
        details.push_str(&format!(" · {}", project.name));
    }
    let mut open = button(
        column![
            text(short(&session.title, 100)).size(14).font(medium()),
            text(details).size(11).color(p.muted),
            text(&session.id)
                .size(10)
                .font(Font::MONOSPACE)
                .color(p.muted)
        ]
        .spacing(5),
    )
    .padding([9, 0])
    .width(Fill)
    .style(button::text);
    if current {
        open = open.on_press(Message::Navigate(Screen::Chat));
    } else if !app.running {
        open = open.on_press(Message::CommandOpenSession(session.id.clone()));
    }
    let mut controls = row![
        text(state)
            .size(11)
            .color(if live { p.accent } else { p.muted })
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    if live && !app.stopping {
        controls = controls.push(
            button(text(tr("Stop")).size(11))
                .on_press(Message::Stop)
                .padding([4, 8])
                .style(button::text),
        );
    }
    if session.pinned {
        controls = controls.push(glyph('\u{eb2b}', 12, p.accent));
    }
    container(row![open, controls].spacing(12).align_y(Alignment::Center))
        .width(Fill)
        .into()
}

fn shell<'a>(
    app: &'a Mercury,
    section: &'static str,
    body: Element<'a, Message>,
    agents: bool,
) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    let rail = container(
        column![
            button(row![glyph('\u{ea6b}', 14, p.muted), text(tr("Sessions")).size(12)].spacing(8))
                .on_press(Message::Navigate(Screen::CommandCenter))
                .padding([8, 10])
                .width(Fill)
                .style(move |_, status| choice_style(p, !agents, status)),
            button(row![glyph('\u{eb08}', 14, p.muted), text(tr("Agents")).size(12)].spacing(8))
                .on_press(Message::Navigate(Screen::Agents))
                .padding([8, 10])
                .width(Fill)
                .style(move |_, status| choice_style(p, agents, status)),
            Space::new().height(Fill),
            text(tr("Local")).size(11).color(p.muted),
        ]
        .spacing(5),
    )
    .padding([16, 10])
    .width(208)
    .height(Fill)
    .style(move |_| container::Style {
        background: Some(p.sidebar.into()),
        ..Default::default()
    });
    let header = row![
        text(tr("Command Center")).size(12).color(p.muted),
        glyph('\u{eab6}', 12, p.muted),
        text(section).size(12),
        Space::new().width(Fill),
        button(glyph('\u{eb37}', 14, p.muted))
            .on_press(Message::CommandRefresh)
            .padding(6)
            .style(button::text),
        button(glyph('\u{ea76}', 16, p.muted))
            .on_press(Message::Navigate(Screen::Chat))
            .padding(6)
            .style(button::text),
    ]
    .spacing(7)
    .align_y(Alignment::Center);
    container(row![
        rail,
        column![
            container(header).padding(Padding {
                top: 8.0,
                right: 12.0,
                bottom: 14.0,
                left: 32.0
            }),
            body
        ]
        .width(Fill)
        .height(Fill)
    ])
    .width(Fill)
    .height(Fill)
    .style(move |_| container::Style {
        background: Some(p.background.into()),
        text_color: Some(p.foreground),
        border: Border {
            color: p.border,
            width: 1.0,
            radius: 12.0.into(),
        },
        ..Default::default()
    })
    .into()
}

fn metadata(label: &'static str, value: String, p: ui::Palette) -> Element<'static, Message> {
    row![
        text(label).size(12).color(p.muted).width(90),
        text(value).size(12).color(p.foreground)
    ]
    .spacing(12)
    .into()
}
fn source_label(source: &SessionSource) -> &'static str {
    match source {
        SessionSource::Native => tr("Local"),
        SessionSource::LegacyRust => tr("Legacy Rust"),
        SessionSource::Upstream { .. } => tr("Imported"),
    }
}
fn provider_label(app: &Mercury) -> &'static str {
    if app.config.kind == mercury_engine::ProviderKind::CliProxyApi {
        "CLIProxyAPI"
    } else if app.config.kind.is_commandcode() {
        "Command Code"
    } else if app.is_portal() {
        "Nous"
    } else if app.config.base_url.contains("api.anthropic.com") {
        "Anthropic"
    } else if app.config.base_url.contains("openrouter.ai") {
        "OpenRouter"
    } else if app.config.base_url.contains("api.openai.com") {
        "OpenAI"
    } else {
        tr("Custom endpoint")
    }
}
fn medium() -> Font {
    Font {
        weight: iced::font::Weight::Medium,
        ..Font::DEFAULT
    }
}
fn glyph(value: char, size: u16, color: Color) -> iced::widget::Text<'static> {
    text(value.to_string())
        .font(Font::with_name("codicon"))
        .size(u32::from(size))
        .color(color)
}
fn short(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let result = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{result}…")
    } else {
        result
    }
}
fn choice_style(p: ui::Palette, selected: bool, status: button::Status) -> button::Style {
    button::Style {
        background: (selected || status == button::Status::Hovered)
            .then_some(if selected { p.secondary } else { p.card }.into()),
        text_color: if selected { p.accent } else { p.foreground },
        border: Border {
            radius: 4.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Agents › Spawn tree (app/agents): live subagent activity for the current turn,
/// grouped by delegation, with each child's state, tool use and answer.
fn spawn_tree(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let list = &app.subagents;
    let mut col = column![text(tr("Spawn tree")).size(14).font(medium()), text(tr("Live subagent activity for the current turn.")).size(12).color(p.muted)].spacing(6);
    if list.is_empty() {
        return col.push(container(column![ui::icon("hubot", 20, p.muted), text(tr("No live subagents")).size(13), text(tr("When a turn delegates work, child agents stream their progress here.")).size(12).color(p.muted)]
            .spacing(5).align_x(Alignment::Center)).padding(24).center_x(Fill)).into();
    }
    let active = list.iter().filter(|s| s.status == "running" || s.status == "queued").count();
    let failed = list.iter().filter(|s| s.status == "failed").count();
    col = col.push(text(crate::tr_format!("{} agents{}{}", "{} 个智能体{}{}", "{} 個代理程式{}{}", list.len(), if active > 0 { crate::tr_format!(" · {active} active", " · {active} 个活跃", " · {active} 個活躍") } else { String::new() }, if failed > 0 { crate::tr_format!(" · {failed} failed", " · {failed} 个失败", " · {failed} 個失敗") } else { String::new() })).size(11).color(p.muted));
    let mut seen = std::collections::HashSet::new();
    let groups = list.iter().map(|s| s.delegation_id.as_str()).filter(|id| seen.insert(*id));
    let now = chrono::Utc::now().timestamp();
    for (n, group) in groups.enumerate() {
        col = col.push(text(crate::tr_format!("DELEGATION {}", "委派 {}", "委派 {}", n + 1)).size(10).font(medium()).color(p.muted));
        for agent in list.iter().filter(|s| s.delegation_id == group) {
            let (glyph, color) = match agent.status.as_str() {
                "completed" => ("check", Color::from_rgb8(0x1f, 0x8a, 0x65)),
                "failed" => ("error", Color::from_rgb8(0xd1, 0x43, 0x43)),
                "interrupted" => ("debug-pause", p.muted),
                "queued" => ("watch", p.muted),
                _ => ("loading", p.accent),
            };
            let elapsed = (if matches!(agent.status.as_str(), "running" | "queued") { now } else { agent.updated_at }) - agent.started_at;
            let mut meta = vec![crate::tr_format!("{}s", "{} 秒", "{} 秒", elapsed.max(0))];
            if agent.tool_count > 0 { meta.push(crate::tr_format!("{} tool call{}", "{} 次工具调用{}", "{} 次工具呼叫{}", agent.tool_count, crate::i18n::plural(agent.tool_count))); }
            if let Some(tool) = &agent.current_tool { meta.push(crate::tr_format!("running {tool}", "正在运行 {tool}", "正在執行 {tool}")); }
            let open = app.subagent_open.as_deref() == Some(agent.id.as_str());
            let mut card = column![
                row![ui::icon(glyph, 13, color), text(short(&agent.goal, 140)).size(13).width(Fill),
                    text(format!("{}/{}", agent.task_index + 1, agent.task_count)).size(11).color(p.muted),
                    button(text(if open { tr("Hide") } else { tr("Details") }).size(11)).padding([2, 6]).style(button::text)
                        .on_press(Message::SubagentOpen(if open { None } else { Some(agent.id.clone()) }))].spacing(8).align_y(Alignment::Center),
                text(meta.join(" · ")).size(11).color(p.muted),
            ].spacing(4);
            if !agent.preview.is_empty() && agent.status == "running" { card = card.push(text(short(&agent.preview, 220)).size(11).color(p.muted)); }
            if open {
                if let Some(summary) = &agent.summary { card = card.push(container(text(summary.clone()).size(12)).padding(8).width(Fill).style(move |_| ui::panel(p.secondary, 4.0, None))); }
                if !app.chat.is_remote() && !agent.session_dir.as_os_str().is_empty()
                    && let Ok(history) = mercury_engine::read_history(&agent.session_dir)
                {
                    for entry in history.turns.iter().flat_map(|t| &t.entries) {
                        let line = match entry {
                            Entry::Assistant { calls, .. } if !calls.is_empty() => calls.iter().map(|c| format!("→ {}", c.name)).collect::<Vec<_>>().join("  "),
                            Entry::Tool { name, approved, .. } => format!("← {name}{}", if *approved { "" } else { tr(" (denied)") }),
                            _ => continue,
                        };
                        card = card.push(text(line).size(11).font(Font::MONOSPACE).color(p.muted));
                    }
                }
            }
            col = col.push(container(card).padding([8, 10]).width(Fill).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
        }
    }
    col.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mercury_engine::ProviderKind;

    #[test]
    fn source_filters_distinguish_imported_chats_from_local_and_legacy_chats() {
        let mut chat: SessionSummary = serde_json::from_value(serde_json::json!({
            "id":"chat", "title":"Draft", "directory":".", "created_at":"", "updated_at":"",
            "source":{"kind":"upstream","database":"state.db","session_id":"original","imported_at":""}
        })).unwrap();
        assert_eq!(source_label(&chat.source), "Imported");
        assert!(Source::All.matches(&chat) && Source::Imported.matches(&chat));
        assert!(!Source::Native.matches(&chat));
        assert!(!Source::Archived.matches(&chat));
        chat.archived = true;
        assert!(Source::Archived.matches(&chat));
        for (source, label) in [(SessionSource::Native, "Local"), (SessionSource::LegacyRust, "Legacy Rust")] {
            chat.source = source;
            assert_eq!(source_label(&chat.source), label);
            assert!(Source::Native.matches(&chat));
            assert!(!Source::Imported.matches(&chat));
        }
    }

    #[test]
    fn provider_label_names_every_endpoint_the_panel_can_show() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.models.selected_endpoint = None;
            app.portal_connected = false;

            app.config.kind = ProviderKind::CliProxyApi;
            assert_eq!(provider_label(&app), "CLIProxyAPI");
            app.config.kind = ProviderKind::CommandCode;
            assert_eq!(provider_label(&app), "Command Code");

            app.config.kind = ProviderKind::Auto;
            for (base, label) in [
                ("https://api.anthropic.com/v1", "Anthropic"),
                ("https://openrouter.ai/api/v1", "OpenRouter"),
                ("https://api.openai.com/v1", "OpenAI"),
                ("https://example.test/v1", "Custom endpoint"),
            ] {
                app.config.base_url = base.into();
                assert_eq!(provider_label(&app), label, "{base}");
            }
        });
    }
}

#[test]
fn the_spawn_tree_groups_interleaved_delegations_and_reads_only_local_child_history() {
    use crate::interaction_tests::{element_texts, isolated_ui_test};
    use mercury_engine::{ConversationWriter, History, Status, Turn, subagents::Progress};

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let profile = tempfile::tempdir().unwrap();
        let (writer, _) = ConversationWriter::open(profile.path()).unwrap();
        let mut history = History::default();
        history.turns.push(Turn {
            attachments: vec![], prompt: "Local task".into(), context: String::new(),
            message_times: vec![],
            model: "fixture".into(), status: Status::Complete,
            entries: vec![Entry::Tool {
                id: "step".into(), name: "local-fixture-tool".into(), approved: true,
                result: "done".into(), content: None,
            }],
        });
        writer.save(&history).unwrap();
        drop(writer);
        let row = |batch: &str, id: &str| Progress {
            delegation_id: batch.into(), id: id.into(), goal: id.into(),
            task_count: 1, status: "completed".into(), ..Default::default()
        };
        let mut first = row("a", "First task");
        first.session_dir = profile.path().into();
        first.tool_count = 2;
        let rows = vec![first, row("b", "Separate task"), row("a", "Later-started task")];
        app.subagents = rows.clone();
        app.subagent_open = Some("First task".into());
        let visible = element_texts(spawn_tree(&app));
        assert_eq!(visible.iter().filter(|line| line.starts_with("DELEGATION ")).count(), 2);
        assert_eq!(visible.iter().filter(|line| line.as_str() == "First task").count(), 1);
        let position = |text: &str| visible.iter().position(|line| line == text).unwrap();
        assert!(position("First task") < position("Later-started task"));
        assert!(position("Later-started task") < position("DELEGATION 2"));
        assert!(position("DELEGATION 2") < position("Separate task"));
        assert!(visible.iter().any(|line| line.contains("local-fixture-tool")));
        assert!(visible.iter().any(|line| line.contains("2 tool calls")));
        crate::i18n::activate(Some(crate::i18n::Language::Traditional));
        let localized = element_texts(spawn_tree(&app));
        assert!(localized.iter().any(|line| line.contains("2 次工具呼叫")));
        assert!(localized.iter().all(|line| !line.contains("0 次工具呼叫")));
        crate::i18n::activate(None);

        let origin = "https://untrusted.example";
        use crate::connections::{Action, Mode};
        let _ = app.update(Message::Connection(Action::Mode(Mode::Remote)));
        let _ = app.update(Message::Connection(Action::Url(origin.into())));
        let _ = app.update(Message::Connection(Action::Token("fixture-token".into())));
        let _ = app.update(Message::Connection(Action::Save));
        assert!(app.chat.is_remote());
        app.subagents = rows;
        app.subagent_open = Some("First task".into());
        let visible = element_texts(spawn_tree(&app));
        assert!(visible.iter().all(|line| !line.contains("local-fixture-tool")));
    });
}
