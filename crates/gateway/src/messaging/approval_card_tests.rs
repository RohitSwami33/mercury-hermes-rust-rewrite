use super::*;

const PLAIN: PromptText = PromptText {
    limit: 0,
    escaped: false,
};

fn limit(units: usize) -> PromptText {
    PromptText {
        limit: units,
        ..PLAIN
    }
}

fn text(prompt: &Prompt) -> &str {
    let Prompt::Approval { text, .. } = prompt else {
        panic!("not an approval")
    };
    text
}

fn allows(prompt: &Prompt) -> (bool, bool, bool) {
    let Prompt::Approval { allow_session, allow_persistent, deny_only, .. } = prompt else {
        panic!("not an approval")
    };
    (*allow_session, *allow_persistent, *deny_only)
}

#[test]
fn a_fence_outlasts_every_backtick_run() {
    assert_eq!(fence_width("ls -la"), 3);
    assert_eq!(fence_width("a `b` c"), 3);
    assert_eq!(fence_width("a ``` b"), 4);
    assert_eq!(fence_width("`````"), 6);
    assert_eq!(fence_width("`` x ````"), 5);
}

#[test]
fn escaped_units_count_html_entities() {
    let escaped = PromptText { escaped: true, ..PLAIN };
    assert_eq!(units("a&<>é😀", PLAIN), 7);
    assert_eq!(units("&", escaped), 5);
    assert_eq!(units("<", escaped), 4);
    assert_eq!(units(">", escaped), 4);
    assert_eq!(units("a😀", escaped), 3);
}

#[test]
fn a_prefix_keeps_whole_characters_within_its_room() {
    assert_eq!(prefix("abc", 3, PLAIN), "abc");
    assert_eq!(prefix("abc", 2, PLAIN), "ab");
    assert_eq!(prefix("a😀b", 2, PLAIN), "a");
    assert_eq!(prefix("a😀b", 3, PLAIN), "a😀");
    assert_eq!(prefix("a&b", 5, PromptText { escaped: true, ..PLAIN }), "a");
}

#[test]
fn a_command_that_exactly_fits_is_shown_whole_and_can_be_approved() {
    let command = "terminal({\"command\":\"ls\"})";
    let whole = format!("```\n{command}\n```");
    let (prompt, shortened) = card(command, true, true, limit(units(&whole, PLAIN)));
    assert_eq!(text(&prompt), whole);
    assert_eq!(allows(&prompt), (true, true, false));
    assert_eq!(shortened, None);
}

#[test]
fn one_unit_over_sends_the_command_first_and_points_to_it() {
    let command = "x".repeat(300);
    let room = units(&format!("```\n{command}\n```"), PLAIN) - 1;
    let (prompt, shortened) = card(&command, true, false, limit(room));
    let card = text(&prompt);
    assert!(card.starts_with("```\nxxx"));
    assert!(card.ends_with(
        "...\n```\n\nPreview shortened: the full command (300 characters) is in the message above."
    ));
    assert_eq!(units(card, PLAIN), room);
    assert_eq!(allows(&prompt), (true, false, false));
    let shortened = shortened.unwrap();
    assert_eq!(shortened.command.as_deref(), Some(format!("```\n{command}\n```").as_str()));
    assert!(shortened.deny_only.ends_with(
        "...\n```\n\nPreview shortened (300 characters) and the full command could not be shown here, \
         so only Deny is offered. Review it in the CLI or Desktop app."
    ));
    assert_eq!(units(&shortened.deny_only, PLAIN), room);
}

#[test]
fn escaping_decides_whether_a_command_fits() {
    let command = "a && b";
    let fenced = format!("```\n{command}\n```");
    let escaped = PromptText { limit: units(&fenced, PLAIN), escaped: true };
    assert_eq!(card(command, false, false, limit(escaped.limit)).1, None);
    assert!(card(command, false, false, escaped).1.is_some());
    let exact = PromptText { limit: units(&fenced, escaped), ..escaped };
    assert_eq!(card(command, false, false, exact).1, None);
}

#[test]
fn a_fence_in_a_shortened_command_makes_it_deny_only() {
    let command = format!("write_file({{\"content\":\"```{}\"}})", "y".repeat(400));
    let (prompt, shortened) = card(&command, true, true, limit(200));
    assert_eq!(allows(&prompt), (false, false, true));
    let shortened = shortened.unwrap();
    assert_eq!(shortened.command, None);
    assert_eq!(text(&prompt), shortened.deny_only);
    assert!(text(&prompt).contains("so only Deny is offered"));
    assert!(units(text(&prompt), PLAIN) <= 200);
}

#[test]
fn a_fence_in_a_command_that_fits_widens_the_card_fence() {
    let command = "echo ```";
    let (prompt, shortened) = card(command, true, true, limit(100));
    assert_eq!(text(&prompt), "````\necho ```\n````");
    assert_eq!(allows(&prompt), (true, true, false));
    assert_eq!(shortened, None);
}

#[test]
fn the_preview_fence_is_sized_from_the_text_shown() {
    let late = format!("{}`````", "z".repeat(400));
    let (prompt, _) = card(&late, false, false, limit(200));
    assert!(text(&prompt).starts_with("```\nzzz"));
    assert_eq!(units(text(&prompt), PLAIN), 200);

    let early = format!("`````{}", "z".repeat(400));
    let (prompt, _) = card(&early, false, false, limit(200));
    assert!(text(&prompt).starts_with("``````\n`````zzz"));
    assert!(text(&prompt).contains("zzz...\n``````\n\n"));
    assert_eq!(units(text(&prompt), PLAIN), 200);
}

#[test]
fn the_notice_counts_characters_not_units() {
    let command = "é😀".repeat(200);
    let (prompt, _) = card(&command, false, false, limit(300));
    assert!(text(&prompt).contains("the full command (400 characters)"));
    assert!(units(text(&prompt), PLAIN) <= 300);
}

fn database() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE messaging_actions (id TEXT PRIMARY KEY);
         CREATE TABLE messaging_deliveries (id TEXT PRIMARY KEY, stage TEXT NOT NULL);",
    )
    .unwrap();
    db.execute_batch(TABLES).unwrap();
    db
}

fn guard(db: &Connection, action: &str, command: Option<(&str, &str)>) {
    if let Some((id, stage)) = command {
        db.execute("INSERT INTO messaging_deliveries VALUES (?1,?2)", params![id, stage]).unwrap();
    }
    db.execute("INSERT INTO messaging_actions VALUES (?1)", [action]).unwrap();
    db.execute(
        "INSERT INTO messaging_approval_cards VALUES (?1,?2,'deny-only card')",
        params![action, command.map(|(id, _)| id)],
    )
    .unwrap();
}

const APPROVALS: [Response; 3] =
    [Response::Approve, Response::ApproveForSession, Response::ApprovePersistently];

#[test]
fn approvals_need_the_whole_command_shown() {
    let db = database();
    guard(&db, "denied", None);
    guard(&db, "sent", Some(("command-sent", "sent")));
    for stage in ["pending", "planned", "partial", "rejected", "discarded", "submitted"] {
        guard(&db, stage, Some((&format!("command-{stage}"), stage)));
    }
    for response in &APPROVALS {
        assert!(permits(&db, "whole-card", response).unwrap());
        assert!(permits(&db, "sent", response).unwrap());
        assert!(!permits(&db, "denied", response).unwrap());
        for stage in ["pending", "planned", "partial", "rejected", "discarded", "submitted"] {
            assert!(!permits(&db, stage, response).unwrap(), "{stage}");
        }
    }
    assert!(permits(&db, "denied", &Response::Deny).unwrap());
    assert!(permits(&db, "rejected", &Response::Deny).unwrap());
}

fn approval(action: &str, deny_only: bool) -> DeliveryIntent {
    DeliveryIntent {
        id: action.into(),
        room: super::super::Room {
            kind: super::super::RoomKind::Direct,
            chat: "chat".into(),
            thread: None,
        },
        reply_anchor: None,
        edit_target: None,
        body: DeliveryBody::Prompt {
            action_id: action.into(),
            prompt: Prompt::Approval {
                text: "preview".into(),
                allow_session: true,
                allow_persistent: true,
                deny_only,
            },
        },
    }
}

#[test]
fn a_card_whose_command_was_not_delivered_offers_deny_alone() {
    let db = database();
    guard(&db, "sent", Some(("command-sent", "sent")));
    guard(&db, "rejected", Some(("command-rejected", "rejected")));
    for action in ["whole-card", "sent"] {
        let mut intent = approval(action, false);
        settle(&db, &mut intent).unwrap();
        assert_eq!(intent, approval(action, false));
    }
    let mut intent = approval("rejected", false);
    settle(&db, &mut intent).unwrap();
    let DeliveryBody::Prompt { prompt, .. } = &intent.body else { panic!("not a prompt") };
    assert_eq!(prompt, &denied("deny-only card".into()));

    let mut published = approval("rejected", true);
    settle(&db, &mut published).unwrap();
    assert_eq!(published, approval("rejected", true));
}
