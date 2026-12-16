use super::*;
use mercury_engine::{
    Session,
    history_search::{Query, Role},
};

const TABLES: &str = "
    CREATE TABLE sessions (
        id TEXT PRIMARY KEY, source TEXT, created_source TEXT, title TEXT, model_config TEXT,
        parent_session_id TEXT, end_reason TEXT, started_at REAL, last_activity_at REAL
    );
    CREATE TABLE messages (
        id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, timestamp REAL
    );";

fn fixture(rows: &str) -> TempDir {
    let root = tempfile::tempdir().unwrap();
    let db = Connection::open(root.path().join("state.db")).unwrap();
    db.execute_batch(TABLES).unwrap();
    db.execute_batch(rows).unwrap();
    root
}

fn segments(source: &UpstreamHistory, id: &str) -> Vec<String> {
    source
        .read_session(id)
        .unwrap()
        .sessions
        .into_iter()
        .map(|s| s.id)
        .collect()
}

#[test]
fn a_relabelled_worker_cannot_take_the_chats_transcript_search_or_recency() {
    let stock = fixture(
        "
        INSERT INTO sessions VALUES
            ('chat','telegram','telegram','A chat',NULL,NULL,'compression',10,11),
            ('tip','telegram','telegram','Human continuation',NULL,'chat',NULL,12,20),
            ('other','cli','cli','Another chat',NULL,NULL,NULL,15,30),
            ('worker','telegram','subagent','Private worker',NULL,'chat',NULL,40,50);
        INSERT INTO messages VALUES
            (1,'chat','user','Root question',10),
            (2,'tip','assistant','Visibleanswer',20),
            (3,'other','user','Unrelated question',30),
            (4,'worker','user','Workeronlytext',50);",
    );
    let db = stock.path().join("state.db");
    let original = fs::read(&db).unwrap();
    let source = UpstreamHistory::open(&db).unwrap();
    let raw = source.sessions().unwrap();
    assert_eq!(raw.len(), 4);
    assert_eq!(raw[0].id, "worker");
    assert!(raw.iter().all(|row| !row.raw.contains_key("model_config")));
    assert_eq!(segments(&source, "chat"), ["chat", "tip"]);
    assert_eq!(segments(&source, "tip"), ["chat", "tip"]);
    assert_eq!(segments(&source, "worker"), ["worker"]);
    let preview = preview_upstream_profile(stock.path()).unwrap();
    let item = |id: &str| {
        preview
            .items
            .iter()
            .find(|row| row.origin == format!("upstream:session:{id}"))
            .unwrap()
    };
    assert_eq!(item("chat").disposition, Disposition::Transform);
    assert_eq!(item("tip").kind, PreviewKind::Continuation);
    assert_eq!(
        item("tip").destination.as_deref(),
        Some("upstream:session:chat")
    );
    assert_eq!(item("worker").disposition, Disposition::Skip);
    assert!(item("worker").reason.contains("subagent"));
    assert!(item("worker").destination.is_none());

    let native = tempfile::tempdir().unwrap();
    let library = Library::open(native.path()).unwrap();
    let report = library
        .import_upstream_profile(stock.path(), &preview)
        .unwrap();
    assert_eq!(report.conversations.len(), 2);
    let chat = report
        .conversations
        .iter()
        .find(|copy| copy.session.title == "Human continuation")
        .unwrap();
    assert_eq!(chat.imported_messages, 2);
    let saved = fs::read_to_string(&chat.archive_path).unwrap();
    assert!(!saved.contains("Workeronlytext"));
    let id = chat.session.id.clone();
    drop(library);
    let reopened = Library::open(native.path()).unwrap();
    let rows = reopened.list_sessions(&SessionQuery::default()).unwrap();
    assert_eq!(rows[0].title, "Another chat");
    assert_eq!(rows[1].id, id);
    assert_eq!(rows[1].recency(), "1970-01-01T00:00:20.000000000Z");
    let find = |text: &str| {
        reopened
            .search_history(
                &SessionQuery::default(),
                &Query {
                    text: text.into(),
                    roles: vec![Role::User, Role::Assistant],
                    limit: 10,
                    offset: 0,
                },
            )
            .unwrap()
            .hits
    };
    assert!(find("Workeronlytext").is_empty());
    let hits = find("Visibleanswer");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].matched.session_id, id);
    let session = Session::open(&rows[1].directory).unwrap();
    assert_eq!(session.history().turns.len(), 1);
    assert_eq!(session.history().turns[0].prompt, "Root question");
    assert!(
        reopened
            .import_upstream(&source, "tip", None)
            .unwrap()
            .already_imported
    );
    assert_eq!(fs::read(&db).unwrap(), original);
    assert!(!stock.path().join("state.db-wal").exists());
    assert!(!stock.path().join("state.db-shm").exists());
}

#[test]
fn adoption_allows_a_chat_to_continue_but_does_not_adopt_the_next_worker() {
    let stock = fixture(
        r#"
        INSERT INTO sessions VALUES
            ('root','cli','cli','Root',NULL,NULL,'compression',1,1),
            ('adopted','subagent','subagent','Adopted','{"_chat_adopted":true}','root','compression',2,2),
            ('tail','cli','subagent','Adopted tail','{"_chat_adopted":true}','adopted',NULL,3,3),
            ('worker','cli','subagent','Worker',NULL,'adopted','compression',4,90),
            ('step','cli','subagent','Worker continuation',NULL,'worker',NULL,5,95),
            ('branch','cli','cli','Branch','{"_branched_from":"root"}','root',NULL,6,10),
            ('reset','cli','subagent','Reset','{"_reset_from":"root"}','root',NULL,7,15),
            ('tool','tool',NULL,'Tool',NULL,'root',NULL,8,99);
    "#,
    );
    let source = UpstreamHistory::open(&stock.path().join("state.db")).unwrap();
    for id in ["root", "adopted", "tail"] {
        assert_eq!(segments(&source, id), ["root", "adopted", "tail"]);
    }
    for id in ["worker", "step"] {
        assert_eq!(segments(&source, id), ["worker", "step"]);
    }
    for id in ["branch", "reset", "tool"] {
        assert_eq!(segments(&source, id), [id]);
    }
    let picker = source.conversations().unwrap();
    assert_eq!(
        picker
            .iter()
            .map(|chain| chain.last().unwrap().id.as_str())
            .collect::<Vec<_>>(),
        ["reset", "branch", "tail"]
    );
    assert_eq!(picker[2].len(), 3);
    assert!(
        picker
            .iter()
            .flatten()
            .all(|session| !session.raw.contains_key("model_config"))
    );
    let preview = preview_upstream_profile(stock.path()).unwrap();
    for id in ["worker", "step", "tool"] {
        let row = preview
            .items
            .iter()
            .find(|row| row.origin == format!("upstream:session:{id}"))
            .unwrap();
        assert_eq!(row.disposition, Disposition::Skip);
        assert!(row.destination.is_none());
    }
}

#[test]
fn legacy_markers_work_without_created_source_and_only_a_compressed_parent_can_continue() {
    let stock = fixture(
        r#"
        ALTER TABLE sessions DROP COLUMN created_source;
        INSERT INTO sessions VALUES
            ('chat','cli','Root',NULL,NULL,'compression',1,1),
            ('tip','cli','Tip','{"_delegate_from":null}','chat',NULL,2,2),
            ('open-child','cli','Open child',NULL,'tip',NULL,3,3),
            ('delegate','cli','Delegate','{"_delegate_from":"chat"}','chat','compression',4,4),
            ('worker','subagent','Worker',NULL,'delegate',NULL,5,5),
            ('legacy','subagent','Older worker','invalid','chat',NULL,6,7);
    "#,
    );
    let source = UpstreamHistory::open(&stock.path().join("state.db")).unwrap();
    assert_eq!(segments(&source, "tip"), ["chat", "tip"]);
    assert_eq!(segments(&source, "worker"), ["delegate", "worker"]);
    assert_eq!(segments(&source, "open-child"), ["open-child"]);
    assert_eq!(segments(&source, "legacy"), ["legacy"]);
    let picker = source.conversations().unwrap();
    assert_eq!(picker.len(), 2);
    assert_eq!(picker[0][0].id, "open-child");
    assert_eq!(picker[1][1].id, "tip");
    let source_db = Connection::open(stock.path().join("state.db")).unwrap();
    source_db
        .execute_batch("ALTER TABLE sessions DROP COLUMN model_config;")
        .unwrap();
    drop(source_db);
    let source = UpstreamHistory::open(&stock.path().join("state.db")).unwrap();
    assert!(!source.conversations().unwrap().is_empty());
}

#[test]
fn picker_and_import_prefer_the_same_child_and_use_only_its_activity() {
    let stock = fixture(
        "
        INSERT INTO sessions VALUES
            ('chat','cli','cli','Root',NULL,NULL,'compression',1,1),
            ('first','cli','cli','Closed path',NULL,'chat','compression',2,3),
            ('tip','cli','cli','Tip',NULL,'first',NULL,3,4),
            ('other','cli','cli','Other',NULL,NULL,NULL,4,5),
            ('open','cli','cli','Open path',NULL,'chat',NULL,6,60),
            ('worker','cli','subagent','Private task',NULL,'chat',NULL,10,80);
    ",
    );
    let source = UpstreamHistory::open(&stock.path().join("state.db")).unwrap();
    let picker = source.conversations().unwrap();
    assert_eq!(picker.len(), 2);
    assert_eq!(picker[0][0].id, "other");
    assert_eq!(
        picker[1].iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["chat", "first", "tip"]
    );
    assert_eq!(segments(&source, "chat"), ["chat", "first", "tip"]);
}

#[test]
fn a_missing_start_time_keeps_the_native_import_time() {
    let stock =
        fixture("INSERT INTO sessions VALUES ('chat','cli',NULL,'Undated',NULL,NULL,NULL,0,0);");
    let source = UpstreamHistory::open(&stock.path().join("state.db")).unwrap();
    let native = tempfile::tempdir().unwrap();
    let library = Library::open(native.path()).unwrap();
    let imported = library.import_upstream(&source, "chat", None).unwrap();
    assert_eq!(
        imported.session.last_active.as_deref(),
        Some(imported.session.created_at.as_str())
    );
    assert!(!imported.session.created_at.starts_with("1970"));
}
