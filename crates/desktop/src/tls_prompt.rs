//! Trust-on-first-use dialog for a remote gateway's TLS certificate.
use crate::i18n::tr;
use super::{Mercury, Message, tls_trust, ui};
use crate::appearance::text;
use iced::{Alignment, Color, Element, Fill, Task, widget::{Space, button, column, container, row}};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(super) struct Prompt {
    root: PathBuf,
    origin: String,
    fingerprint: String,
    der: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Action {
    Accept,
    Cancel,
}

/// Reload the certificate captured by a failed connection attempt.
pub(super) fn load(root: &Path, origin: &str) -> Option<Prompt> {
    tls_trust::take_pending(root, origin).map(|pending| Prompt {
        root: root.to_owned(),
        origin: pending.origin,
        fingerprint: pending.fingerprint,
        der: pending.der,
    })
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let Some(prompt) = app.tls_prompt.take() else {
        return Task::none();
    };
    match action {
        Action::Cancel => {
            app.note(tr("Gateway certificate not accepted."));
        }
        Action::Accept => {
            match tls_trust::trust(&prompt.root, &prompt.origin, &prompt.fingerprint, &prompt.der) {
                Ok(()) => {
                    app.note(tr("Gateway certificate accepted."));
                    app.reset_gateway_connection();
                    app.refresh_gateway_route();
                }
                Err(error) => app.error(crate::tr_format!("Could not save the accepted certificate: {error}", "无法保存已接受的证书：{error}", "無法儲存已接受的憑證：{error}")),
            }
        }
    }
    Task::none()
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let Some(prompt) = &app.tls_prompt else {
        return Space::new().into();
    };
    let card = container(column![
        text(tr("Trust this gateway certificate?")).size(18).font(super::ui::medium()),
        text(crate::tr_format!("{} presented a certificate with SHA-256 fingerprint:", "{} 提供的证书具有以下 SHA-256 指纹：", "{} 提供的憑證具有以下 SHA-256 指紋：", prompt.origin)).size(13),
        text(&prompt.fingerprint).size(12),
        text(tr("Accept only if you trust this network and expect this gateway. Your token is not sent until you accept.")).size(12).color(p.muted),
        row![
            button(text(tr("Cancel")).size(13)).padding([7, 12]).style(ui::quiet_button).on_press(Message::Tls(Action::Cancel)),
            button(text(tr("Accept certificate")).size(13)).padding([7, 12]).on_press(Message::Tls(Action::Accept)),
        ].spacing(8).align_y(Alignment::Center),
    ].spacing(12)).padding(22).width(560).style(move |_| container::Style {
        background: Some(p.background.into()),
        border: iced::Border { radius: 8.0.into(), width: 1.0, color: p.border },
        ..Default::default()
    });
    container(card)
        .width(Fill)
        .height(Fill)
        .center_x(Fill)
        .center_y(Fill)
        .style(|_| container::Style {
            background: Some(Color { a: 0.45, ..Color::BLACK }.into()),
            ..Default::default()
        })
        .into()
}
