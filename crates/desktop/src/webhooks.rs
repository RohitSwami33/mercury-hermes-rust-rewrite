//! Webhooks page (app/webhooks): subscriptions the Rust gateway serves at
//! `POST /webhooks/<name>`. Create one (the secret is shown once), switch it
//! on or off, see its recent deliveries, open the chat its runs go to.
use crate::i18n::tr;
use super::{Mercury, Message, ui};
use crate::appearance::text;
use mercury_library::webhooks::{SignatureScheme, Webhook};
use iced::{Alignment, Color, Element, Fill, Task, widget::{Space, button, column, container, row, scrollable, text_input, toggler}};

#[derive(Debug, Clone)]
pub(super) enum Action {
    New, Cancel, Name(String), Description(String), Prompt(String), Events(String), Skills(String), Signature(SignatureScheme), DeliverOnly(bool), Create,
    EditSignature(String), SaveSignature(String, SignatureScheme),
    Enable(String, bool), RotateSecret(String), Delete(String), ConfirmDelete, OpenChat(String), Copy(String), Search(String), Refresh, DismissCreated,
}

#[derive(Default)]
pub(super) struct State {
    editing_signature: Option<String>,
    form: Option<Form>, created: Option<(String, String)>, deleting: Option<String>, error: Option<String>, search: String, list: Vec<Webhook>,
}
#[derive(Default, Clone)]
struct Form { name: String, description: String, prompt: String, events: String, skills: String, signature: SignatureScheme, deliver_only: bool }

fn split(list: &str) -> Vec<String> { list.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect() }

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let Some(library) = app.library.clone() else { return Task::none() };
    let state = &mut app.webhooks;
    match action {
        Action::Refresh => {}
        Action::New => { state.form = Some(Form::default()); state.error = None; }
        Action::Cancel => state.form = None,
        Action::Name(v) => if let Some(f) = &mut state.form { f.name = v },
        Action::Description(v) => if let Some(f) = &mut state.form { f.description = v },
        Action::Prompt(v) => if let Some(f) = &mut state.form { f.prompt = v },
        Action::Events(v) => if let Some(f) = &mut state.form { f.events = v },
        Action::Skills(v) => if let Some(f) = &mut state.form { f.skills = v },
        Action::Signature(v) => if let Some(f) = &mut state.form { f.signature = v },
        Action::DeliverOnly(v) => if let Some(f) = &mut state.form { f.deliver_only = v },
        Action::Create => if let Some(f) = state.form.clone() {
            let hook = Webhook { name: f.name, description: f.description, prompt: f.prompt, events: split(&f.events), skills: split(&f.skills), signature: f.signature, deliver_only: f.deliver_only, ..Default::default() };
            match library.create_webhook(hook) {
                Ok(hook) => { state.form = None; state.created = Some((hook.name, hook.secret)); state.error = None; }
                Err(e) => state.error = Some(format!("{e:#}")),
            }
        },
        Action::EditSignature(name) => {
            state.editing_signature = (state.editing_signature.as_deref() != Some(&name)).then_some(name);
        }
        Action::SaveSignature(name, signature) => match library.set_webhook_signature(&name, signature) {
            Ok(()) => { state.editing_signature = None; state.error = None; }
            Err(error) => state.error = Some(format!("{error:#}")),
        },
        Action::DismissCreated => state.created = None,
        Action::Enable(name, on) => if let Err(e) = library.set_webhook_enabled(&name, on) { state.error = Some(format!("{e:#}")) },
        Action::RotateSecret(name) => match library.rotate_webhook_secret(&name) {
            Ok(hook) => { state.created = Some((hook.name, hook.secret)); state.error = None; }
            Err(e) => state.error = Some(format!("{e:#}")),
        },
        Action::Delete(name) => state.deleting = Some(name),
        Action::ConfirmDelete => if let Some(name) = state.deleting.take() && let Err(e) = library.delete_webhook(&name) { state.error = Some(format!("{e:#}")) },
        Action::OpenChat(id) => { if let Ok(summary) = library.session(&id) { app.open_chat(summary); app.screen = super::Screen::Chat; } return Task::none(); }
        Action::Copy(v) => return iced::clipboard::write(v),
        Action::Search(v) => state.search = v,
    }
    state.list = library.webhooks().unwrap_or_default();
    Task::none()
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let state = &app.webhooks; let p = ui::palette(app.dark);
    let base = app.local_gateway.http_url().map(str::to_owned);
    // Only a running gateway has an address. Without one there is nothing real to copy.
    let url = |name: &str| base.as_ref().map(|b| format!("{b}/webhooks/{name}"));
    let shown_url = |name: &str| url(name).unwrap_or_else(|| crate::tr_format!("/webhooks/{name} · start the local gateway for its address", "/webhooks/{name} · 启动本地网关以获取地址", "/webhooks/{name} · 啟動本機閘道以取得地址"));
    let act = Message::Webhook;
    let mut col = column![
        row![text(crate::tr_format!("{} subscription{}", "{} 个订阅{}", "{} 個訂閱{}", state.list.len(), crate::i18n::plural(state.list.len()))).size(13).color(p.muted), Space::new().width(Fill),
            text_input(tr("Search webhooks…"), &state.search).on_input(move |v| act(Action::Search(v))).size(13).padding([6, 9]).width(240),
            button(row![ui::icon("add", 12, p.background), text(tr("New webhook")).size(12)].spacing(5).align_y(Alignment::Center)).padding([6, 12]).on_press(act(Action::New))].spacing(10).align_y(Alignment::Center),
        text(tr("Each subscription is an HTTPS-style endpoint on the local gateway. Generic routes verify timestamped HMAC-SHA256 V2 (X-Webhook-Signature-V2 + X-Webhook-Timestamp) or Standard Webhooks; provider routes pin GitHub, GitLab, or Linear.")).size(12).color(p.muted),
    ].spacing(12);
    if base.is_none() { col = col.push(text(tr("The local gateway is stopped, so deliveries can't arrive. Start it in Settings › Gateways.")).size(12).color(Color::from_rgb8(0xc2, 0x7c, 0x0e))); }
    if let Some(e) = &state.error { col = col.push(text(e.clone()).size(12).color(Color::from_rgb8(0xd1, 0x43, 0x43))); }
    if let Some((name, secret)) = &state.created {
        col = col.push(container(column![
            text(crate::tr_format!("Created “{name}”", "已创建“{name}”", "已建立「{name}」")).size(14).font(ui::medium()),
            row![text("URL").size(12).width(80), text(shown_url(name)).size(12).width(Fill), button(text(tr("Copy")).size(11)).style(ui::quiet_button).on_press_maybe(url(name).map(|u| act(Action::Copy(u))))].align_y(Alignment::Center),
            row![text(tr("Secret")).size(12).width(80), text(secret.clone()).size(12).font(iced::Font::MONOSPACE).width(Fill), button(text(tr("Copy")).size(11)).style(ui::quiet_button).on_press(act(Action::Copy(secret.clone())))].align_y(Alignment::Center),
            row![text(tr("The secret is shown only now. Store it with the sender.")).size(11).color(p.muted).width(Fill), button(text(tr("Done")).size(12)).padding([5, 12]).on_press(act(Action::DismissCreated))].align_y(Alignment::Center),
        ].spacing(8)).padding(14).style(move |_| ui::panel(p.card, 8.0, Some(Color { a: 0.5, ..p.accent }))));
    }
    if let Some(form) = &state.form {
        let field = |label: &'static str, hint: &'static str, value: &str, f: fn(String) -> Action| row![column![text(label).size(13), text(hint).size(11).color(p.muted)].spacing(2).width(220),
            text_input("", value).on_input(move |v| act(f(v))).size(13).padding([6, 9])].spacing(14).align_y(Alignment::Center);
        col = col.push(container(column![
            text(tr("New webhook")).size(14).font(ui::medium()),
            field(tr("Name"), tr("lowercase, - or _"), &form.name, Action::Name),
            field(tr("Description"), "optional", &form.description, Action::Description),
            field(tr("Prompt"), tr("what the agent should do"), &form.prompt, Action::Prompt),
            field(tr("Events"), tr("comma-separated; empty = all"), &form.events, Action::Events),
            field(tr("Skills"), tr("comma-separated, optional"), &form.skills, Action::Skills),
            row![column![text(tr("Signature")).size(13), text(tr("pinned header scheme for this route")).size(11).color(p.muted)].spacing(2).width(220),
                SignatureScheme::ALL.into_iter().fold(row![].spacing(6), |r, scheme| {
                    let selected = form.signature == scheme;
                    let btn = button(text(scheme.label()).size(11)).padding([4, 10]).on_press(act(Action::Signature(scheme)));
                    r.push(if selected { btn } else { btn.style(ui::quiet_button) })
                })].spacing(14).align_y(Alignment::Center),
            row![column![text(tr("Log only")).size(13), text(tr("record deliveries without running the agent")).size(11).color(p.muted)].spacing(2).width(Fill),
                toggler(form.deliver_only).on_toggle(move |v| act(Action::DeliverOnly(v))).size(16)].align_y(Alignment::Center),
            row![Space::new().width(Fill), button(text(tr("Cancel")).size(12)).padding([6, 12]).style(ui::quiet_button).on_press(act(Action::Cancel)),
                button(text(tr("Create")).size(12)).padding([6, 14]).on_press_maybe((!form.name.trim().is_empty()).then(|| act(Action::Create)))].spacing(8),
        ].spacing(10)).padding(14).style(move |_| ui::panel(p.card, 8.0, Some(p.border))));
    }
    let q = state.search.to_lowercase();
    let shown: Vec<&Webhook> = state.list.iter().filter(|w| q.is_empty() || [&w.name, &w.description].iter().any(|v| v.to_lowercase().contains(&q)) || w.events.iter().any(|e| e.contains(&q))).collect();
    if shown.is_empty() && state.form.is_none() {
        col = col.push(container(column![ui::icon("plug", 22, p.muted), text(tr("No webhooks yet")).size(14), text(tr("Create one to let GitHub, Stripe or any service start the agent.")).size(12).color(p.muted)].spacing(6).align_x(Alignment::Center)).padding(40).center_x(Fill));
    }
    for hook in shown {
        let events = if hook.events.is_empty() { tr("all events").to_owned() } else { hook.events.join(", ") };
        let mut card = column![
            row![text(hook.name.clone()).size(14).font(ui::medium()), text(hook.signature.label()).size(11).color(p.muted), text(if hook.deliver_only { tr("log only") } else { tr("runs agent") }).size(11).color(p.muted), Space::new().width(Fill),
                toggler(hook.enabled).on_toggle({ let n = hook.name.clone(); move |v| act(Action::Enable(n.clone(), v)) }).size(16)].spacing(10).align_y(Alignment::Center),
            text(shown_url(&hook.name)).size(12).font(iced::Font::MONOSPACE).color(p.muted),
            text(crate::tr_format!("Events: {events}{}", "事件：{events}{}", "事件：{events}{}", if hook.skills.is_empty() { String::new() } else { crate::tr_format!(" · Skills: {}", " · 技能：{}", " · 技能：{}", hook.skills.join(", ")) })).size(12).color(p.muted),
        ].spacing(6);
        if state.editing_signature.as_deref() == Some(&hook.name) {
            let schemes = SignatureScheme::ALL.into_iter().fold(row![].spacing(6), |row, scheme| {
                row.push(button(text(scheme.label()).size(11)).style(ui::quiet_button)
                    .on_press(act(Action::SaveSignature(hook.name.clone(), scheme))))
            });
            card = card.push(schemes);
        }
        if !hook.description.is_empty() { card = card.push(text(hook.description.clone()).size(12)); }
        if !hook.prompt.is_empty() { card = card.push(container(text(hook.prompt.clone()).size(12)).padding([6, 9]).width(Fill).style(move |_| ui::panel(p.secondary, 4.0, None))); }
        for d in hook.deliveries.iter().take(3) { card = card.push(text(format!("{} · {} · {}", d.at.get(..19).unwrap_or(&d.at).replace('T', " "), if d.event.is_empty() { "—" } else { &d.event }, d.status)).size(11).color(p.muted)); }
        let mut actions = row![
            button(text(tr("Copy URL")).size(11)).style(ui::quiet_button).on_press_maybe(url(&hook.name).map(|u| act(Action::Copy(u)))),
            button(text(tr("Rotate secret")).size(11)).style(ui::quiet_button).on_press(act(Action::RotateSecret(hook.name.clone()))),
            button(text(tr("Edit signature")).size(11)).style(ui::quiet_button).on_press(act(Action::EditSignature(hook.name.clone()))),
        ].spacing(6).align_y(Alignment::Center);
        if let Some(id) = &hook.session_id { actions = actions.push(button(text(tr("Open chat")).size(11)).style(ui::quiet_button).on_press(act(Action::OpenChat(id.clone())))); }
        actions = actions.push(Space::new().width(Fill));
        actions = if state.deleting.as_deref() == Some(&hook.name) {
            actions.push(text(tr("Delete this webhook?")).size(11).color(p.muted)).push(button(text(tr("Delete")).size(11)).padding([4, 10]).on_press(act(Action::ConfirmDelete)))
        } else { actions.push(button(text(tr("Delete")).size(11)).style(ui::quiet_button).on_press(act(Action::Delete(hook.name.clone())))) };
        card = card.push(actions);
        col = col.push(container(card).padding(14).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(p.border))));
    }
    scrollable(container(col).padding([8, 32]).max_width(920).center_x(Fill)).height(Fill).into()
}
