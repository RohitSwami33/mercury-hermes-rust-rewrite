//! The card a messaging room shows for a tool approval. The command appears in
//! a code fence sized to the adapter's prompt limit. When the card cannot hold
//! the whole command, the whole command goes out first as its own message, and
//! Approve counts only once that message was delivered whole. A command that
//! cannot be shown whole can only be denied, so nobody approves what they could
//! not read.
use super::{
    DeliveryBody, DeliveryIntent, InboundEvent, Message, Prompt, PromptText, Response,
    store::{self, Route},
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

pub(super) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS messaging_approval_cards (
    action TEXT PRIMARY KEY REFERENCES messaging_actions(id), command TEXT, deny_only TEXT NOT NULL
);
";

const CUT: &str = "...";

/// The parts of a card that did not hold the whole command.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct Shortened {
    /// The whole command, fenced for a message ahead of the card, when it can be shown verbatim.
    command: Option<String>,
    /// The card offered when the whole command was not delivered.
    deny_only: String,
}

/// The approval prompt for `command`, and what the card needs when it is shortened.
pub(super) fn card(
    command: &str,
    allow_session: bool,
    allow_persistent: bool,
    limit: PromptText,
) -> (Prompt, Option<Shortened>) {
    let total = command.chars().count();
    let (text, shortened) = render(command, limit, &full_command_above(total));
    if !shortened {
        return (Prompt::Approval { text, allow_session, allow_persistent, deny_only: false }, None);
    }
    let deny_only = render(command, limit, &deny_only_notice(total)).0;
    // A ``` inside the command would close the fence early and the rest would render as markup.
    if command.contains("```") {
        return (denied(deny_only.clone()), Some(Shortened { command: None, deny_only }));
    }
    let shortened = Shortened { command: Some(format!("```\n{command}\n```")), deny_only };
    (Prompt::Approval { text, allow_session, allow_persistent, deny_only: false }, Some(shortened))
}

fn denied(text: String) -> Prompt {
    Prompt::Approval { text, allow_session: false, allow_persistent: false, deny_only: true }
}

fn full_command_above(total: usize) -> String {
    format!("Preview shortened: the full command ({total} characters) is in the message above.")
}

fn deny_only_notice(total: usize) -> String {
    format!(
        "Preview shortened ({total} characters) and the full command could not be shown here, \
         so only Deny is offered. Review it in the CLI or Desktop app."
    )
}

/// `(card text, shortened)`: the whole command when its fenced form fits `limit`,
/// otherwise the longest preview that fits beside `notice`.
fn render(command: &str, limit: PromptText, notice: &str) -> (String, bool) {
    let whole = fenced(command, fence_width(command));
    if units(&whole, limit) <= limit.limit {
        return (whole, false);
    }
    let notice = format!("\n\n{notice}");
    let reserved = units(&notice, limit) + units(CUT, limit);
    let preview = |width: usize| {
        let room = limit.limit.saturating_sub(reserved + 2 * width + 2);
        format!("{}{CUT}", prefix(command, room, limit))
    };
    // A wider fence only shortens the preview, so find the narrowest one its own preview cannot close.
    let (mut low, mut high) = (3, fence_width(command));
    while low < high {
        let middle = (low + high) / 2;
        if fence_width(&preview(middle)) <= middle {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    let shown = preview(low);
    (format!("{}{notice}", fenced(&shown, fence_width(&shown))), true)
}

fn fenced(text: &str, width: usize) -> String {
    let fence = "`".repeat(width);
    format!("{fence}\n{text}\n{fence}")
}

/// A backtick fence longer than any backtick run in `text`, so `text` cannot close it.
fn fence_width(text: &str) -> usize {
    let (mut run, mut longest) = (0, 0);
    for character in text.chars() {
        run = if character == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    (longest + 1).max(3)
}

fn units(text: &str, limit: PromptText) -> usize {
    text.chars().map(|character| unit(character, limit)).sum()
}

fn unit(character: char, limit: PromptText) -> usize {
    match character {
        '&' if limit.escaped => "&amp;".len(),
        '<' | '>' if limit.escaped => "&lt;".len(),
        _ => character.len_utf16(),
    }
}

fn prefix(text: &str, room: usize, limit: PromptText) -> &str {
    let mut used = 0;
    for (index, character) in text.char_indices() {
        used += unit(character, limit);
        if used > room {
            return &text[..index];
        }
    }
    text
}

/// Queue the whole command ahead of the card and keep the deny-only card for the
/// case where that message does not arrive whole. Runs in the prompt's transaction,
/// before the prompt is queued, so the outbox sends the command first.
pub(super) fn record(
    tx: &Transaction<'_>,
    route: &Route,
    event: &InboundEvent,
    action: &str,
    shortened: &Shortened,
) -> Result<()> {
    let delivery = match &shortened.command {
        Some(command) => {
            let intent = DeliveryIntent {
                id: store::key("approval-command", &action)?,
                room: route.room.clone(),
                reply_anchor: event.reply_anchor.clone(),
                edit_target: None,
                body: DeliveryBody::Reply(Message::text(command)),
            };
            // No effect source: a spoken-reply room would otherwise read the command aloud instead of showing it.
            store::enqueue(tx, route, Some(&event.sender), &intent)?;
            super::profile::link_resource_delivery(tx, &route.connection, &event.id, &intent.id)?;
            Some(intent.id)
        }
        None => None,
    };
    tx.execute(
        "INSERT INTO messaging_approval_cards (action,command,deny_only) VALUES (?1,?2,?3)",
        params![action, delivery, shortened.deny_only],
    )?;
    Ok(())
}

/// The whole command was shown: on the card itself, or in a message delivered whole ahead of it.
fn shown_whole(db: &Connection, action: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM messaging_deliveries d WHERE d.id = c.command AND d.stage = 'sent')
             FROM messaging_approval_cards c WHERE c.action = ?1",
            [action],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(true))
}

/// Only Deny answers an approval whose command was not shown whole.
pub(super) fn permits(db: &Connection, action: &str, response: &Response) -> Result<bool> {
    let approves = matches!(
        response,
        Response::Approve | Response::ApproveForSession | Response::ApprovePersistently
    );
    Ok(!approves || shown_whole(db, action)?)
}

/// Before an approval card is prepared, offer Deny alone when the whole command was not delivered.
pub(super) fn settle(db: &Connection, intent: &mut DeliveryIntent) -> Result<()> {
    let DeliveryBody::Prompt { action_id, prompt: prompt @ Prompt::Approval { deny_only: false, .. } } =
        &mut intent.body
    else {
        return Ok(());
    };
    if shown_whole(db, action_id)? {
        return Ok(());
    }
    let text: String = db.query_row(
        "SELECT deny_only FROM messaging_approval_cards WHERE action = ?1",
        [action_id.as_str()],
        |row| row.get(0),
    )?;
    *prompt = denied(text);
    Ok(())
}

#[cfg(test)]
#[path = "approval_card_tests.rs"]
mod tests;
