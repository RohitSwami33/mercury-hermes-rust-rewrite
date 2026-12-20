use super::{
    Connection,
    address::{Destination, Topic},
    intake,
    updates::Tap,
};
use mercury_gateway_core::messaging::{
    ActorKind, Advance, Command, Control, DeliveryBody, DeliveryIntent, DeliveryPart,
    DeliveryResult, Disposition, Effect, EffectOperation, GatewayError, InboundBody, InboundEvent,
    Ingress, InvocationOutcome, Message, ModelMenuButton, PreparationFailure, Prompt, PromptText,
    Response, RetryScope, Room, RoomKind, SendAttempt, Sender, SpokenReplyMode,
    runtime::{blocking, db, now},
    storage, voice_codec,
};
use mercury_telegram::{Error, ErrorKind, Method, telegram::Upload};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use unicode_segmentation::UnicodeSegmentation;

pub(super) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS messaging_telegram_prompts (
    connection TEXT NOT NULL, delivery TEXT NOT NULL, ordinal INTEGER NOT NULL,
    room TEXT NOT NULL, action TEXT NOT NULL, actor TEXT NOT NULL, kind TEXT NOT NULL,
    expires INTEGER NOT NULL, message INTEGER,
    PRIMARY KEY(connection,delivery,ordinal)
);
CREATE TABLE IF NOT EXISTS messaging_telegram_callbacks (
    connection TEXT NOT NULL, token TEXT NOT NULL, response TEXT NOT NULL,
    delivery TEXT NOT NULL, ordinal INTEGER NOT NULL,
    PRIMARY KEY(connection,token),
    FOREIGN KEY(connection,delivery,ordinal) REFERENCES messaging_telegram_prompts(connection,delivery,ordinal)
        ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS messaging_telegram_prompt_message
    ON messaging_telegram_prompts(connection,room,message,actor);
";

const MAX_TEXT: usize = 4_000;
/// A prompt's plain text is sent in one message of at most `MAX_TEXT` units.
pub(super) const PROMPT_TEXT: PromptText = PromptText {
    limit: MAX_TEXT,
    escaped: false,
};
const MAX_PARTS: usize = 128;
const RETIRED_PROMPT_MS: i64 = 24 * 60 * 60 * 1_000;
const VOICE_PART: &str = "telegram-voice-";

pub(super) fn prepare(intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    Destination::from_room(&intent.room).ok_or(PreparationFailure::Rejected)?;
    let make = |body, effect, edit_target| DeliveryPart {
        room: intent.room.clone(),
        body,
        effect,
        edit_target,
    };
    match &intent.body {
        DeliveryBody::Retire { marker } => Ok(vec![make(
            intent.body.clone(),
            Effect {
                operation: EffectOperation::Retire {
                    marker: marker.clone(),
                },
                ..Effect::default()
            },
            None,
        )]),
        DeliveryBody::Reply(message) => {
            let mut parts = Vec::new();
            for text in split(&message.text) {
                let first = parts.is_empty();
                let edit = if first {
                    intent.edit_target.clone()
                } else {
                    None
                };
                parts.push(make(
                    DeliveryBody::Reply(Message::text(text)),
                    Effect {
                        publish_after_definite_edit_refusal: edit.is_some(),
                        ..Effect::default()
                    },
                    edit,
                ));
            }
            for file in &message.attachments {
                parts.push(make(
                    DeliveryBody::Reply(Message {
                        text: String::new(),
                        attachments: vec![file.clone()],
                    }),
                    Effect::default(),
                    None,
                ));
            }
            if parts.is_empty() || parts.len() > MAX_PARTS {
                return Err(PreparationFailure::Rejected);
            }
            Ok(parts)
        }
        _ => Ok(vec![make(intent.body.clone(), Effect::default(), None)]),
    }
}

pub(super) fn prepare_with_ingress(
    intent: &DeliveryIntent,
    ingress: &Ingress,
) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    let mut plan = prepare(intent)?;
    let DeliveryBody::Reply(message) = &intent.body else {
        return Ok(plan);
    };
    if !message.text.trim().is_empty()
        && plan.len() < MAX_PARTS
        && voice_for(ingress, intent).unwrap_or(false)
    {
        let voice = DeliveryPart {
            room: intent.room.clone(),
            body: DeliveryBody::Reply(Message::text(&message.text)),
            effect: Effect {
                operation_key: Some(
                    storage::key("telegram-voice", &intent.id)
                        .map_err(|_| PreparationFailure::Rejected)?,
                ),
                ..Effect::default()
            },
            edit_target: None,
        };
        if plan.len() == 1 && plan[0].edit_target.is_none() && message.attachments.is_empty() {
            plan[0].effect.attachment_fallback_for = Some(0);
            plan.insert(0, voice);
        } else {
            plan.push(voice);
        }
    } else if plan[0].edit_target.is_none() {
        let notifications = ingress
            .checked(true, |state| {
                Ok(state.policy.delivery_policy(&intent.room).notifications)
            })
            .unwrap_or(false);
        plan[0].effect.visibility.notify = notifications;
    }
    Ok(plan)
}

fn voice_for(ingress: &Ingress, intent: &DeliveryIntent) -> Result<bool, GatewayError> {
    let mode = ingress.spoken_reply_mode(&intent.room)?;
    if mode == SpokenReplyMode::Off {
        return Ok(false);
    }
    let voice_note = mode == SpokenReplyMode::VoiceNotes;
    ingress.checked(true, |_| {
        db(ingress.storage().read(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM messaging_deliveries d
              JOIN messaging_effect_sources s ON s.delivery=d.id
              LEFT JOIN messaging_telegram_voice v ON v.connection=d.connection AND v.event=s.event
              WHERE d.connection=?1 AND d.id=?2 AND d.sender IS NOT NULL
                AND json_extract(d.intent,'$.room')=json(?3)
                AND (?4=0 OR (v.room=?3 AND v.actor=json_extract(d.sender,'$.id'))))",
                params![
                    ingress.connection_name(),
                    intent.id,
                    serde_json::to_string(&intent.room)?,
                    voice_note
                ],
                |row| row.get(0),
            )?)
        }))
    })
}

/// Split on Unicode boundaries and keep code fenced in independently rendered messages.
fn split(text: &str) -> Vec<String> {
    let mut pieces = Pieces::default();
    let mut lines = text.split_inclusive('\n');
    while let Some(line) = lines.next() {
        if pieces.fence.is_none()
            && let Some(table) =
                mercury_gateway_core::messaging::tables::take(line, &mut lines, MAX_TEXT)
        {
            // More than MAX_PARTS nonempty blocks will reject the whole plan.
            for (index, block) in table.take(MAX_PARTS + 1).enumerate() {
                if !pieces.part.is_empty()
                    && (index != 0 || pieces.size + block.encode_utf16().count() > MAX_TEXT)
                {
                    pieces.break_piece();
                }
                pieces.add_text(&block);
            }
        } else {
            pieces.add_line(line);
        }
    }
    pieces.finish()
}

#[derive(Clone, Copy)]
struct Fence<'a> {
    opening: &'a str,
    marker: &'a str,
    reopening_units: usize,
}

impl<'a> Fence<'a> {
    fn open(line: &'a str, marker: &'a str) -> Option<Self> {
        let opening = line.trim_end();
        let info = &opening.trim_start_matches(' ')[marker.len()..];
        if marker.starts_with('`') && info.contains('`') {
            return None;
        }
        let fence = Self { opening, marker, reopening_units: opening.encode_utf16().count() + 1 };
        // A reopened block must have room for a Unicode scalar and the closing fence.
        (fence.reopening_units + fence.closing_units() + 2 <= MAX_TEXT).then_some(fence)
    }

    fn closes(self, line: &str, marker: &str) -> bool {
        marker.starts_with(self.marker) && line.trim_matches([' ', '\t']) == marker
    }

    fn closing_units(self) -> usize {
        self.marker.len() + 1
    }
}

#[derive(Default)]
struct Pieces<'a> {
    out: Vec<String>,
    part: String,
    size: usize,
    fence: Option<Fence<'a>>,
}

impl<'a> Pieces<'a> {
    fn add_line(&mut self, line: &'a str) {
        let syntax = line.trim_end_matches(['\r', '\n']);
        let marker = fence(syntax);
        if let Some(open) = self.fence {
            if marker.is_some_and(|marker| open.closes(syntax, marker)) {
                let units = line.encode_utf16().count();
                if self.size + units <= MAX_TEXT {
                    self.append(line, units);
                } else if open.reopening_units + units <= MAX_TEXT {
                    self.break_piece();
                    self.append(line, units);
                } else {
                    // An oversized closing line is split as ordinary input.
                    self.fence = None;
                    self.add_text(line);
                }
                self.fence = None;
                return;
            }
        } else if let Some(open) = marker.and_then(|marker| Fence::open(syntax, marker)) {
            let units = line.encode_utf16().count();
            if units + open.closing_units() <= MAX_TEXT {
                if self.size + units + open.closing_units() > MAX_TEXT {
                    self.break_piece();
                }
                self.append(line, units);
                self.fence = Some(open);
                return;
            }
        }
        self.add_text(line);
    }

    fn add_text(&mut self, text: &str) {
        let reserve = self.fence.map_or(0, Fence::closing_units);
        let reopening = self.fence.map_or(0, |open| open.reopening_units);
        let available = MAX_TEXT - reopening - reserve;
        for grapheme in text.graphemes(true) {
            let units = grapheme.encode_utf16().count();
            if units <= available {
                self.add(grapheme, units, reserve);
            } else {
                for character in grapheme.chars() {
                    self.add(
                        character.encode_utf8(&mut [0; 4]),
                        character.len_utf16(),
                        reserve,
                    );
                }
            }
        }
    }

    fn add(&mut self, text: &str, units: usize, reserve: usize) {
        if self.size + units + reserve > MAX_TEXT {
            self.break_piece();
        }
        self.append(text, units);
    }

    fn append(&mut self, text: &str, units: usize) {
        self.part.push_str(text);
        self.size += units;
    }

    fn break_piece(&mut self) {
        if let Some(open) = self.fence {
            if !self.part.ends_with('\n') {
                self.part.push('\n');
            }
            self.part.push_str(open.marker);
        }
        self.out.push(std::mem::take(&mut self.part));
        self.size = 0;
        if let Some(open) = self.fence {
            self.part.push_str(open.opening);
            self.part.push('\n');
            self.size = open.reopening_units;
        }
    }

    fn finish(mut self) -> Vec<String> {
        if !self.part.is_empty() {
            self.out.push(self.part);
        }
        self.out
    }
}

/// The run of three or more backticks or tildes that opens or closes a CommonMark fenced block.
fn fence(line: &str) -> Option<&str> {
    if line.starts_with("    ") {
        return None;
    }
    let text = line.trim_start_matches(' ');
    let mark = text.chars().next().filter(|mark| matches!(mark, '`' | '~'))?;
    let length = text.chars().take_while(|character| *character == mark).count();
    (length >= 3).then(|| &text[..length])
}

fn bounded(text: &str, units: usize) -> &str {
    let mut length = 0;
    for (index, character) in text.char_indices() {
        length += character.len_utf16();
        if length > units {
            return &text[..index];
        }
    }
    text
}

fn positive_id(value: &str) -> Option<i64> {
    let id = value.parse::<i64>().ok()?;
    (id > 0 && id.to_string() == value).then_some(id)
}

// A rich-text downgrade cannot repair a deleted topic or reply target.
// Preserve the destination and let the outbox settle this exact part.
fn missing_target(error: &Error) -> bool {
    if error.kind != ErrorKind::Rejected { return false; }
    let message = error.message.to_ascii_lowercase();
    ["message thread not found", "message to be replied not found", "message to reply not found",
        "reply_message_not_found", "topic_closed", "topic_deleted", "topic_id_invalid"]
        .iter().any(|reason| message.contains(reason))
}

fn can_downgrade(method: &Method, error: &Error) -> bool {
    error.kind == ErrorKind::Rejected && !missing_target(error)
        && (matches!(method, Method::SendRichMessage) || error.message.contains("parse entities"))
}

fn failure(error: Error, editing: bool, uploading: bool) -> DeliveryResult {
    match error.kind {
        ErrorKind::RateLimited => DeliveryResult::Retryable {
            after: Duration::from_secs(error.retry_after.unwrap_or(3)),
            scope: RetryScope::Account,
        },
        ErrorKind::Rejected if missing_target(&error) => DeliveryResult::Rejected,
        ErrorKind::Rejected if editing && error.message.contains("message is not modified") => {
            DeliveryResult::Uncertain
        }
        ErrorKind::Rejected if editing => DeliveryResult::EditNotPublished,
        ErrorKind::Rejected if uploading => DeliveryResult::AttachmentNotPublished,
        ErrorKind::Rejected | ErrorKind::Credentials | ErrorKind::Conflict => {
            DeliveryResult::Rejected
        }
        ErrorKind::Invalid | ErrorKind::Retryable | ErrorKind::Cancelled => {
            DeliveryResult::Uncertain
        }
    }
}

fn confirmed(destination: Destination, result: &Value) -> Option<i64> {
    destination
        .matches_message(result)
        .then(|| result["message_id"].as_i64().filter(|id| *id > 0))
        .flatten()
}

fn publication(id: i64, editable: bool) -> DeliveryResult {
    let receipt = id.to_string();
    DeliveryResult::Confirmed {
        editable_message: editable.then(|| receipt.clone()),
        receipt,
    }
}

fn healthy(connection: &Connection) {
    super::lock(&connection.verification)["send_health"] = json!("ready");
}

fn reply_fields(fields: &mut Map<String, Value>, text: &str, rich: bool) -> Option<Value> {
    let formatted = super::format::html(text, rich);
    fields.insert("text".into(), json!(text));
    fields.insert("link_preview_options".into(), json!({"is_disabled":true}));
    let formatted = formatted.filter(|html| html != text)?;
    let plain = Value::Object(fields.clone());
    if rich {
        fields.remove("text");
        fields.remove("link_preview_options");
        fields.insert(
            "rich_message".into(),
            json!({"html":formatted,"skip_entity_detection":true}),
        );
    } else {
        fields.insert("text".into(), json!(formatted));
        fields.insert("parse_mode".into(), json!("HTML"));
    }
    Some(plain)
}

pub(super) async fn send(
    connection: &Connection,
    attempt: SendAttempt,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> DeliveryResult {
    let room = &attempt.payload.room;
    let Some(destination) = Destination::from_room(room) else {
        return DeliveryResult::Rejected;
    };
    let mut fields = destination.send_fields();
    let mut method = Method::SendMessage;
    let mut upload = None;
    let mut retired = None;
    let mut presentation = None;
    let mut prompt_delivery = false;
    let mut plain_fallback = None;
    let editing = attempt.payload.edit_target.is_some();
    let initial = attempt.part == 0 || attempt.payload.effect.attachment_fallback_for == Some(0);
    let anchored = initial
        && !editing
        && matches!(
            attempt.payload.body,
            DeliveryBody::Reply(_) | DeliveryBody::Prompt { .. } | DeliveryBody::ModelMenu { .. }
        );
    if anchored && let Some(anchor) = &attempt.reply_anchor {
        let Some(message) = positive_id(anchor) else {
            return DeliveryResult::Rejected;
        };
        fields.insert(
            "reply_parameters".into(),
            json!({"message_id":message,"allow_sending_without_reply":false}),
        );
    }
    fields.insert(
        "disable_notification".into(),
        json!(!attempt.payload.effect.visibility.notify),
    );
    match &attempt.payload.body {
        DeliveryBody::Reply(message) => {
            if attempt
                .payload
                .effect
                .operation_key
                .as_deref()
                .is_some_and(|key| key.starts_with(VOICE_PART))
            {
                let Ok(file) = voice_upload(ingress, &attempt).await else {
                    return DeliveryResult::AttachmentNotPublished;
                };
                method = Method::SendVoice;
                upload = Some(file);
            } else if let Some(target) = &attempt.payload.edit_target {
                let Some(id) = positive_id(target) else {
                    return DeliveryResult::Rejected;
                };
                method = Method::EditMessageText;
                fields = Map::from_iter([
                    ("chat_id".into(), json!(destination.chat)),
                    ("message_id".into(), json!(id)),
                ]);
                plain_fallback = reply_fields(&mut fields, &message.text, false);
            } else if let Some(file) = message.attachments.first() {
                let Ok(bytes) = ingress.reply_artifact(&attempt, file).await else {
                    return DeliveryResult::AttachmentNotPublished;
                };
                method = Method::SendDocument;
                upload = Some(Upload {
                    field: "document",
                    filename: file.name().into(),
                    content_type: None,
                    bytes,
                });
            } else {
                plain_fallback = reply_fields(
                    &mut fields,
                    &message.text,
                    connection.settings.rich_messages,
                );
                if fields.contains_key("rich_message") {
                    method = Method::SendRichMessage;
                }
            }
        }
        DeliveryBody::Progress { text, reply_id } => {
            if connection.settings.drafts
                && connection.bot.topic_mode
                && room.kind == RoomKind::Direct
            {
                method = Method::SendMessageDraft;
                fields.remove("disable_notification");
                let digest = ring::digest::digest(&ring::digest::SHA256, reply_id.as_bytes());
                let id =
                    i32::from_be_bytes(digest.as_ref()[..4].try_into().expect("four digest bytes"))
                        & i32::MAX;
                let id = id.max(1);
                fields.insert("draft_id".into(), json!(id));
                presentation = Some(format!("draft:{id}"));
                fields.insert("text".into(), json!(bounded(text, MAX_TEXT)));
            } else if connection.settings.progress_messages {
                fields.insert("text".into(), json!(bounded(text, MAX_TEXT)));
            } else {
                if matches!(destination.topic, Some(Topic::ChannelDirect(_))) {
                    return DeliveryResult::Rejected;
                }
                method = Method::SendChatAction;
                fields.remove("disable_notification");
                fields.insert("action".into(), json!("typing"));
                presentation = Some("typing".into());
            }
        }
        DeliveryBody::ModelMenu { text, buttons } => {
            fields.insert("text".into(), json!(bounded(text, MAX_TEXT)));
            if !buttons.is_empty() {
                let keyboard = match stage_model_buttons(ingress, &attempt, buttons) {
                    Ok(keyboard) => keyboard,
                    Err(GatewayError::TemporarilyUnavailable) => {
                        return DeliveryResult::Retryable {
                            after: Duration::from_secs(1),
                            scope: RetryScope::Part,
                        };
                    }
                    Err(_) => return DeliveryResult::Rejected,
                };
                fields.insert("reply_markup".into(), json!({"inline_keyboard":keyboard}));
                prompt_delivery = true;
            }
        }
        DeliveryBody::Prompt { action_id, prompt } => {
            let (text, choices) = prompt_options(prompt);
            let keyboard = match stage_buttons(ingress, &attempt, action_id, &choices) {
                Ok(keyboard) => keyboard,
                Err(GatewayError::TemporarilyUnavailable) => {
                    return DeliveryResult::Retryable {
                        after: Duration::from_secs(1),
                        scope: RetryScope::Part,
                    };
                }
                Err(_) => return DeliveryResult::Rejected,
            };
            fields.insert("text".into(), json!(bounded(text, MAX_TEXT)));
            if !keyboard.is_empty() {
                fields.insert("reply_markup".into(), json!({"inline_keyboard":keyboard}));
            }
            prompt_delivery = true;
        }
        DeliveryBody::Retire { .. } => {
            let Some(id) = attempt
                .effect
                .marker
                .as_ref()
                .and_then(|marker| positive_id(&marker.id))
            else {
                return DeliveryResult::Rejected;
            };
            method = Method::EditMessageReplyMarkup;
            fields = Map::from_iter([
                ("chat_id".into(), json!(destination.chat)),
                ("message_id".into(), json!(id)),
                ("reply_markup".into(), json!({"inline_keyboard":[]})),
            ]);
            retired = Some(id);
        }
    }
    if ingress.recheck_send(&attempt).await.is_err() {
        return DeliveryResult::Rejected;
    }
    let uploading = upload.is_some();
    let mut result = if let Some(upload) = upload {
        connection
            .client
            .upload(method, Value::Object(fields), upload, cancel)
            .await
    } else {
        connection
            .client
            .request(method, Value::Object(fields), cancel)
            .await
    };
    if let Some(plain) = plain_fallback
        && result.as_ref().is_err_and(|error| can_downgrade(&method, error))
        && ingress.recheck_send(&attempt).await.is_ok()
    {
        let plain_method = if editing {
            Method::EditMessageText
        } else {
            Method::SendMessage
        };
        result = connection.client.request(plain_method, plain, cancel).await;
    }
    let outcome = match result {
        Err(error) => failure(error, editing, uploading),
        Ok(result) => {
            if let Some(receipt) = presentation {
                if result.as_bool() == Some(true) {
                    healthy(connection);
                    return DeliveryResult::Confirmed {
                        receipt,
                        editable_message: None,
                    };
                }
            } else if let Some(id) = retired {
                if confirmed(destination, &result) == Some(id) {
                    healthy(connection);
                    return publication(id, false);
                }
            } else if let Some(id) = confirmed(destination, &result)
                && attempt
                    .payload
                    .edit_target
                    .as_deref()
                    .is_none_or(|expected| positive_id(expected) == Some(id))
            {
                if prompt_delivery && confirm_prompt(ingress, &attempt, id).is_err() {
                    return DeliveryResult::Uncertain;
                }
                healthy(connection);
                return publication(id, !uploading);
            }
            DeliveryResult::Uncertain
        }
    };
    super::lock(&connection.verification)["send_health"] = json!(match outcome {
        DeliveryResult::Retryable { .. } => "cooldown",
        DeliveryResult::Uncertain => "uncertain",
        _ => "rejected",
    });
    outcome
}

async fn voice_upload(ingress: &Ingress, attempt: &SendAttempt) -> Result<Upload, GatewayError> {
    let artifact = ingress.synthesize_reply(attempt).await?;
    let wav = ingress.reply_artifact(attempt, &artifact).await?;
    let voice = blocking(move || voice_codec::encode_voice_note(&wav)).await?;
    Ok(Upload {
        field: "voice",
        filename: "reply.ogg".into(),
        content_type: Some("audio/ogg"),
        bytes: voice.bytes,
    })
}

fn prompt_options(prompt: &Prompt) -> (&str, Vec<(&str, Response)>) {
    match prompt {
        Prompt::Approval {
            text,
            allow_session,
            allow_persistent,
            deny_only,
        } => {
            let mut choices = Vec::new();
            if !*deny_only {
                choices.push(("Approve once", Response::Approve));
            }
            if *allow_session {
                choices.push(("Approve for this session", Response::ApproveForSession));
            }
            if *allow_persistent {
                choices.push(("Always approve", Response::ApprovePersistently));
            }
            choices.push(("Deny", Response::Deny));
            (text, choices)
        }
        Prompt::Clarification { question, choices } => (
            question,
            choices
                .iter()
                .take(50)
                .map(|choice| (choice.as_str(), Response::Clarify(choice.clone())))
                .collect(),
        ),
    }
}

fn stage_buttons(
    ingress: &Ingress,
    attempt: &SendAttempt,
    action: &str,
    choices: &[(&str, Response)],
) -> Result<Vec<Vec<Value>>, GatewayError> {
    ingress.checked(false, |_| {
        db(ingress.storage().write(|tx| {
            let observed = now();
            let connection = ingress.connection_name();
            tx.execute(
                "DELETE FROM messaging_telegram_prompts WHERE connection=?1 AND expires<=?2",
                params![connection, observed.saturating_sub(RETIRED_PROMPT_MS)],
            )?;
            let Some((actor, kind, expires)) = tx
                .query_row(
                    "SELECT a.recipient,a.type,p.expires FROM messaging_actions a
             JOIN messaging_action_authority p USING(id)
             JOIN messaging_deliveries d ON d.route=a.route AND d.connection=a.connection
             WHERE a.connection=?1 AND d.id=?2 AND a.id=?3 AND a.resolved IS NULL AND p.expires>?4",
                    params![connection, attempt.delivery_id, action, observed],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
                .optional()?
            else {
                return Ok(Err(GatewayError::Forbidden));
            };
            let room = serde_json::to_string(&attempt.payload.room)?;
            tx.execute(
                "INSERT OR IGNORE INTO messaging_telegram_prompts
            (connection,delivery,ordinal,room,action,actor,kind,expires)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    connection,
                    attempt.delivery_id,
                    attempt.part,
                    room,
                    action,
                    actor,
                    kind,
                    expires
                ],
            )?;
            Ok(Ok(store_buttons(
                tx,
                connection,
                attempt,
                action,
                choices.iter().map(|(label, response)| (*label, response)),
            )?))
        }))?
    })
}

fn stage_model_buttons(
    ingress: &Ingress,
    attempt: &SendAttempt,
    buttons: &[ModelMenuButton],
) -> Result<Vec<Vec<Value>>, GatewayError> {
    const ACTION: &str = "model-menu";
    ingress.checked(false, |_| {
        db(ingress.storage().write(|tx| {
            let connection = ingress.connection_name();
            let observed = now();
            tx.execute(
                "DELETE FROM messaging_telegram_prompts WHERE connection=?1 AND expires<=?2",
                params![connection, observed.saturating_sub(RETIRED_PROMPT_MS)],
            )?;
            let actor: Option<String> = tx.query_row(
                "SELECT json_extract(sender,'$.id') FROM messaging_deliveries WHERE connection=?1 AND id=?2",
                params![connection, attempt.delivery_id], |row| row.get(0),
            )?;
            let Some(actor) = actor else { return Ok(Err(GatewayError::Forbidden)); };
            tx.execute(
                "INSERT OR IGNORE INTO messaging_telegram_prompts
                 (connection,delivery,ordinal,room,action,actor,kind,expires)
                 VALUES (?1,?2,?3,?4,?5,?6,?5,?7)",
                params![connection, attempt.delivery_id, attempt.part, serde_json::to_string(&attempt.payload.room)?,
                    ACTION, actor, observed + 5 * 60 * 1_000],
            )?;
            Ok(Ok(store_buttons(tx, connection, attempt, ACTION,
                buttons.iter().map(|button| (button.label.as_str(), &button.args)))?))
        }))?
    })
}

fn store_buttons<'a, T: Serialize + 'a>(
    tx: &Transaction<'_>,
    connection: &str,
    attempt: &SendAttempt,
    action: &str,
    choices: impl Iterator<Item = (&'a str, &'a T)>,
) -> anyhow::Result<Vec<Vec<Value>>> {
    let mut keyboard = Vec::new();
    for (index, (label, response)) in choices.enumerate() {
        let key = storage::key(
            "telegram-control",
            &(
                connection,
                &attempt.delivery_id,
                attempt.part,
                action,
                index,
            ),
        )?;
        let token = key
            .strip_prefix("telegram-control-")
            .expect("stable callback namespace");
        tx.execute(
            "INSERT OR IGNORE INTO messaging_telegram_callbacks VALUES(?1,?2,?3,?4,?5)",
            params![
                connection,
                token,
                serde_json::to_string(response)?,
                attempt.delivery_id,
                attempt.part
            ],
        )?;
        keyboard.push(vec![
            json!({"text":bounded(label, 64),"callback_data":token}),
        ]);
    }
    Ok(keyboard)
}

fn confirm_prompt(
    ingress: &Ingress,
    attempt: &SendAttempt,
    message: i64,
) -> Result<(), GatewayError> {
    ingress.checked(false, |_| {
        db(ingress.storage().write(|tx| {
            tx.execute(
                "UPDATE messaging_telegram_prompts SET message=?4
            WHERE connection=?1 AND delivery=?2 AND ordinal=?3",
                params![
                    ingress.connection_name(),
                    attempt.delivery_id,
                    attempt.part,
                    message
                ],
            )?;
            Ok(())
        }))
    })
}

pub(super) fn clarification(
    ingress: &Ingress,
    room: &Room,
    sender: &Sender,
    replying_to: i64,
) -> Result<Option<String>, GatewayError> {
    ingress.checked(true, |_| {
        db(ingress.storage().read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT action FROM messaging_telegram_prompts
            WHERE connection=?1 AND room=?2 AND message=?3 AND actor=?4 AND kind='clarification'",
                    params![
                        ingress.connection_name(),
                        serde_json::to_string(room)?,
                        replying_to,
                        sender.id
                    ],
                    |row| row.get(0),
                )
                .optional()?)
        }))
    })
}

pub(super) async fn callback(
    connection: &Connection,
    ingress: &Ingress,
    tap: Tap<'_>,
    id: String,
    advance: Advance,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    let room = tap.room;
    let user = tap.user.to_string();
    let prompt = ingress.checked(true, |_| {
        db(ingress.storage().read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT p.action,b.response,p.expires,p.kind FROM messaging_telegram_callbacks b
            JOIN messaging_telegram_prompts p USING(connection,delivery,ordinal)
            WHERE b.connection=?1 AND b.token=?2 AND p.message=?3 AND p.room=?4 AND p.actor=?5",
                    params![
                        ingress.connection_name(),
                        tap.data,
                        tap.message,
                        serde_json::to_string(&room)?,
                        user
                    ],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()?)
        }))
    })?;
    let mut outcome = None;
    if let Some((action_id, response, expires, kind)) = prompt
        && (kind != "model-menu" || expires > now())
    {
        let roles =
            intake::observe_actor(connection, ingress, &room, &user, ActorKind::Person, cancel)
                .await?;
        let body = if kind == "model-menu" {
            let args = serde_json::from_str(&response).map_err(|_| GatewayError::Invalid)?;
            InboundBody::Command(Command::ChannelModel { args })
        } else {
            let response = serde_json::from_str(&response).map_err(|_| GatewayError::Invalid)?;
            InboundBody::Control(Control::Respond {
                action_id,
                response,
            })
        };
        let sender = Sender { id: user, roles };
        let event = InboundEvent {
            id: id.clone(),
            room: room.clone(),
            sender: sender.clone(),
            reply_anchor: Some(tap.message.to_string()),
            mentioned: true,
            body,
        };
        let result = ingress.submit(vec![event], Some(advance)).await?;
        if result
            .receipts
            .first()
            .is_some_and(|receipt| receipt.disposition == Disposition::Accepted)
        {
            outcome = Some((id, room, sender, expires));
        }
    } else {
        intake::ignore(
            ingress,
            id,
            &json!({"callback":tap.id,"room":room,"user":user}),
            advance,
        )
        .await?;
    }
    let ingress = ingress.clone();
    let client = connection.client.clone();
    let cancel = cancel.clone();
    let callback_id = tap.id.to_owned();
    tokio::spawn(async move {
        let answer = if let Some((id, room, sender, expires)) = outcome {
            let invoked = tokio::time::timeout(Duration::from_millis(400), async {
                loop {
                    let outcome = ingress
                        .callback_outcome(id.clone(), room.clone(), sender.clone(), expires)
                        .await;
                    if outcome != Ok(None) {
                        break outcome;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await;
            match invoked {
                Ok(Ok(Some(InvocationOutcome::Applied))) => "Response recorded",
                Ok(Ok(Some(_)) | Err(_)) => "This action is unavailable",
                Err(_) => "Response received",
                Ok(Ok(None)) => "Response received",
            }
        } else {
            "This action is unavailable"
        };
        let fields = json!({"callback_query_id":callback_id,"text":answer});
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            client.request(Method::AnswerCallbackQuery, fields, &cancel),
        )
        .await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_targets_do_not_use_format_or_edit_fallbacks() {
        let rejected = |message: &str| Error {
            kind: ErrorKind::Rejected,
            message: message.into(),
            retry_after: None,
        };
        let unsupported = rejected("Bad Request: rich messages unsupported");
        assert!(can_downgrade(&Method::SendRichMessage, &unsupported));
        assert!(!can_downgrade(&Method::EditMessageText, &unsupported));
        assert!(can_downgrade(&Method::EditMessageText, &rejected("can't parse entities")));
        assert_eq!(failure(unsupported, true, false), DeliveryResult::EditNotPublished);

        let lost = rejected("Bad Request: message thread not found");
        assert!(!can_downgrade(&Method::SendRichMessage, &lost));
        assert_eq!(failure(lost, true, false), DeliveryResult::Rejected);
    }

    #[test]
    fn a_deny_only_card_offers_deny_alone() {
        let responses = |prompt: &Prompt| -> Vec<Response> {
            prompt_options(prompt).1.into_iter().map(|(_, response)| response).collect()
        };
        let approval = |deny_only| Prompt::Approval {
            text: "card".into(),
            allow_session: false,
            allow_persistent: false,
            deny_only,
        };
        assert_eq!(responses(&approval(false)), [Response::Approve, Response::Deny]);
        assert_eq!(responses(&approval(true)), [Response::Deny]);
        let text = "x".repeat(PROMPT_TEXT.limit);
        assert_eq!(bounded(&text, MAX_TEXT), text);
    }

    #[test]
    fn the_adapter_declares_the_prompt_limit_its_delivery_keeps() {
        let adapter = crate::settings::configure(std::path::Path::new(""), json!({"bot_id":42})).unwrap().factory;
        let declared = adapter.descriptor().capabilities.prompt_text;
        assert_eq!((declared.limit, declared.escaped), (4_000, false));
    }

    #[test]
    fn table_segments_preserve_cells_and_retry_identity() {
        mercury_gateway_core::messaging::test_support::check_table_delivery(
            MAX_TEXT,
            Room {
                kind: RoomKind::Group,
                chat: "-301".into(),
                thread: Some("thread:302".into()),
            },
            prepare,
        );
    }

    #[test]
    fn a_code_block_split_across_pieces_stays_code_in_each() {
        let text = format!("```python\n{}pattern = \"*src*\"\nprint(pattern)\n```\nDone *now*.", "# comment\n".repeat(399));
        let pieces = split(&text);
        assert_eq!(pieces.len(), 2);
        assert!(pieces.iter().all(|part| part.encode_utf16().count() <= MAX_TEXT));
        assert!(pieces[0].ends_with("\n```"), "the first piece closes its block");
        assert!(pieces[1].starts_with("```python\n"), "the second reopens it: {:?}", &pieces[1][..40]);
        let second = crate::format::html(&pieces[1], false).unwrap();
        assert!(second.contains("pattern = &quot;*src*&quot;"), "{second}");
        assert!(second.contains("<i>now</i>"), "text after the block is still Markdown: {second}");
        // Text with no code block is cut exactly as before.
        let plain = "word ".repeat(1_000);
        assert_eq!(split(&plain).concat(), plain);
    }

    #[test]
    fn long_fence_openers_cannot_leave_oversized_messages() {
        let ticks = "```";
        let text = format!("{ticks}{}\n{}\n{ticks}\n", "x".repeat(MAX_TEXT), "body ".repeat(MAX_TEXT));
        let pieces = split(&text);
        assert!(pieces.iter().all(|part| part.encode_utf16().count() <= MAX_TEXT));
        assert_eq!(pieces.concat(), text);
    }

    #[test]
    fn a_fence_opening_line_is_not_cut_between_messages() {
        let prefix = "x".repeat(MAX_TEXT - 3) + "\n";
        let ticks = "```";
        let fenced = format!("{ticks}text\nhello _literal_\n{ticks}");
        let pieces = split(&format!("{prefix}{fenced}"));
        assert_eq!(pieces, [prefix, fenced]);
    }

    #[test]
    fn boundaries_leave_room_for_each_fence_and_keep_the_closing_line_whole() {
        let opening = "```rust\n";
        let closing = "```";
        let prefix = "p".repeat(MAX_TEXT - opening.len() - closing.len() - 2) + "\n";
        assert_eq!(
            split(&format!("{prefix}{opening}code\n{closing}")),
            [format!("{prefix}{opening}{closing}"), format!("{opening}code\n{closing}")],
        );
        let almost_fits = format!("p{prefix}");
        let fenced = format!("{opening}code\n{closing}");
        assert_eq!(split(&format!("{almost_fits}{fenced}")), [almost_fits, fenced]);

        let body = "x".repeat(MAX_TEXT - opening.len() - closing.len() - 2) + "\n";
        let exact = format!("{opening}{body}````");
        assert_eq!(split(&exact), [exact]);
        assert_eq!(
            split(&format!("{opening}{body}````\nAfter")),
            [format!("{opening}{body}{closing}"), format!("{opening}````\nAfter")],
        );
        let padded = format!("{closing}{}\n", " ".repeat(MAX_TEXT / 2));
        assert_eq!(
            split(&format!("{opening}{body}{padded}")),
            [format!("{opening}{body}{closing}"), format!("{opening}{padded}")],
        );
        let padded_close = format!("{opening}{body}{closing}{}\nAfter", " ".repeat(MAX_TEXT));
        let pieces = split(&padded_close);
        assert_eq!(pieces.concat(), padded_close);
        assert!(pieces.iter().all(|piece| piece.encode_utf16().count() <= MAX_TEXT));
    }

    #[test]
    fn the_longest_reopened_fence_has_room_for_a_two_unit_scalar() {
        let marker = "```";
        let info = "x".repeat(MAX_TEXT - 2 * (marker.len() + 1) - '😀'.len_utf16());
        let opening = format!("{marker}{info}\n");
        assert_eq!(
            split(&format!("{opening}😀😀")),
            [format!("{opening}😀\n{marker}"), format!("{opening}😀")],
        );
        let oversized = format!("{marker}{info}x\n😀😀");
        assert_eq!(split(&oversized), [oversized]);
    }

    #[test]
    fn mismatched_and_indented_fences_keep_their_markdown_meaning() {
        let opening = "   ````text\n";
        let content = "x".repeat(MAX_TEXT);
        for literal in ["~~~", "```", "```` more", "    ````", "````\u{a0}"] {
            let text = format!("{opening}{literal}\n{content}\n````");
            let pieces = split(&text);
            assert_eq!(pieces.len(), 2, "{literal:?}");
            assert!(pieces[0].ends_with("\n````"), "{literal:?}");
            assert!(pieces[1].starts_with(opening), "{literal:?}");
        }
        let indented = format!("    ~~~text\n{content}");
        assert_eq!(split(&indented).concat(), indented);

        let opening = format!("~~~{}\n", "m".repeat(MAX_TEXT / 2));
        let text = format!("{opening}{content}\n~~~~");
        assert!(split(&text).iter().all(|piece| piece.starts_with(&opening)));
        let padded_open = format!("~~~{}\n{content}", " ".repeat(MAX_TEXT));
        let pieces = split(&padded_open);
        assert_eq!(pieces.concat(), padded_open);
        assert!(pieces.iter().all(|piece| piece.encode_utf16().count() <= MAX_TEXT));
    }

    #[test]
    fn a_grapheme_that_cannot_fit_between_the_fences_splits_on_scalar_boundaries() {
        let opening = "~~~text\n";
        let grapheme = format!("a{}", "\u{301}".repeat(MAX_TEXT - opening.len() - 4));
        let pieces = split(&format!("{opening}{grapheme}\n~~~"));
        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces[0].encode_utf16().count(), MAX_TEXT);
        assert!(pieces[0].starts_with(&format!("{opening}a")));
        assert_eq!(pieces[1], format!("{opening}\u{301}\n~~~"));
    }

    #[test]
    fn splits_at_unicode_boundaries_and_preserves_content() {
        let exact = "x".repeat(MAX_TEXT);
        assert_eq!(split(&format!("{exact}b")), [exact, "b".into()]);
        for unit in ["x", "🧑🏿‍🚀", "e\u{301}"] {
            let text = unit.repeat(4_353);
            let pieces = split(&text);
            assert!(pieces.len() > 1);
            assert!(
                pieces
                    .iter()
                    .all(|part| part.encode_utf16().count() <= MAX_TEXT)
            );
            assert!(pieces.iter().all(|part| part.len() % unit.len() == 0));
            assert_eq!(pieces.concat(), text);
        }
        let unusual = format!("a{}", "\u{301}".repeat(MAX_TEXT * 2));
        let pieces = split(&unusual);
        assert_eq!(pieces.concat(), unusual);
        assert!(
            pieces
                .iter()
                .all(|part| part.encode_utf16().count() <= MAX_TEXT)
        );
    }
}
