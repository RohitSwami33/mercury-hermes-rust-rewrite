//! Derived full-text index of the visible native transcript.
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use unicode_normalization::char::is_combining_mark;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Tool,
}
impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub text: String,
    pub roles: Vec<Role>,
    pub limit: usize,
    pub offset: usize,
}
impl Query {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.text.len() <= 512, "Search text is too long");
        ensure!(!terms(&self.text).is_empty(), "Enter search text");
        ensure!((1..=100).contains(&self.limit), "Invalid search limit");
        ensure!((1..=3).contains(&self.roles.len()), "Invalid search roles");
        ensure!(self.offset <= 10_000, "Invalid search offset");
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Match {
    pub session_id: String,
    pub turn_index: usize,
    pub message_index: usize,
    pub role: Role,
    pub snippet: String,
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Page {
    pub hits: Vec<Match>,
    pub next_offset: Option<usize>,
}

// JSON is guarded before any JSON function sees it, so one damaged row does not prevent
// opening the profile. The same view feeds migration, triggers and rebuild.
const SCHEMA: &str = r#"
CREATE TABLE search_messages (
  id INTEGER PRIMARY KEY, conversation TEXT NOT NULL, turn_index INTEGER NOT NULL,
  message_index INTEGER NOT NULL, role TEXT NOT NULL, body TEXT NOT NULL,
  FOREIGN KEY (conversation, turn_index) REFERENCES turns(conversation, position) ON DELETE CASCADE,
  UNIQUE(conversation, turn_index, message_index)
);
CREATE VIRTUAL TABLE search_fts USING fts5(body, content='search_messages', content_rowid='id');
INSERT INTO search_fts(search_fts, rank) VALUES ('secure-delete', 1);
CREATE TRIGGER search_messages_insert AFTER INSERT ON search_messages BEGIN
  INSERT INTO search_fts(rowid, body) VALUES (new.id, new.body);
END;
CREATE TRIGGER search_messages_delete AFTER DELETE ON search_messages BEGIN
  INSERT INTO search_fts(search_fts, rowid, body) VALUES ('delete', old.id, old.body);
END;
CREATE VIEW search_projection AS
SELECT conversation, position AS turn_index, 0 AS message_index, 'user' AS role,
       json_extract(CASE WHEN json_valid(body) THEN body ELSE '{}' END, '$.prompt') AS body
FROM turns WHERE json_type(CASE WHEN json_valid(body) THEN body ELSE '{}' END, '$.prompt') = 'text'
UNION ALL
SELECT t.conversation, t.position, CAST(e.key AS INTEGER) + 1,
       json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.role'),
       CASE json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.role') WHEN 'tool' THEN json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.result') ELSE json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.text') END
FROM turns t, json_each(CASE WHEN json_valid(t.body) AND json_type(t.body, '$.entries') = 'array' THEN t.body ELSE '{"entries":[]}' END, '$.entries') e
WHERE e.type = 'object' AND json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.role') IN ('user','assistant','tool')
  AND json_type(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, CASE json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.role') WHEN 'tool' THEN '$.result' ELSE '$.text' END) = 'text';
CREATE TRIGGER search_turn_insert AFTER INSERT ON turns BEGIN
 INSERT INTO search_messages(conversation, turn_index, message_index, role, body)
 SELECT conversation, turn_index, message_index, role, body FROM search_projection
 WHERE conversation = new.conversation AND turn_index = new.position;
END;
CREATE TRIGGER search_turn_update AFTER UPDATE OF body ON turns BEGIN
 DELETE FROM search_messages WHERE conversation = old.conversation AND turn_index = old.position;
 INSERT INTO search_messages(conversation, turn_index, message_index, role, body)
 SELECT conversation, turn_index, message_index, role, body FROM search_projection
 WHERE conversation = new.conversation AND turn_index = new.position;
END;
INSERT INTO search_messages(conversation, turn_index, message_index, role, body)
 SELECT conversation, turn_index, message_index, role, body FROM search_projection;
"#;

pub(crate) fn install(db: &mut Connection) -> Result<()> {
    crate::db::ensure_extension(db, "search_messages", SCHEMA)
}
fn terms(text: &str) -> Vec<&str> {
    // Keep combining sequences intact for the index's tokenizer.
    text.split(|c: char| !c.is_alphanumeric() && !is_combining_mark(c) && c != '_')
        .filter(|s| s.chars().any(|c| c.is_alphanumeric() || c == '_'))
        .collect()
}

fn is_han(c: char) -> bool {
    matches!(c, '〇' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{2fa1f}' | '\u{30000}'..='\u{3347f}')
}

const SNIPPET_LIMIT: usize = 240;

fn bounded_snippet(db: &Connection, rowid: i64, query: &str, snippet: String) -> rusqlite::Result<String> {
    if snippet.chars().count() <= SNIPPET_LIMIT {
        return Ok(snippet);
    }

    // Mark the same excerpt only when it needs trimming. A different closing
    // guard prevents the delimiter from overlapping an adjacent saved run.
    let mut marker = "\u{1f}".to_owned();
    while snippet.contains(&format!("{marker}\u{1e}")) {
        marker = marker.repeat(2);
    }
    marker.push('\u{1e}');
    let marked: String = db.query_row(
        "SELECT snippet(search_fts, 0, ?2, ?2, '…', 16) FROM search_fts WHERE rowid = ?1 AND search_fts MATCH ?3",
        params![rowid, marker, query],
        |row| row.get(0),
    )?;
    drop(snippet);
    let (before, rest) = marked.split_once(&marker).ok_or(rusqlite::Error::InvalidQuery)?;
    let (matched, rest) = rest.split_once(&marker).ok_or(rusqlite::Error::InvalidQuery)?;
    let characters = before.chars().chain(matched.chars()).chain(rest.split(&marker).flat_map(str::chars));
    Ok(excerpt(characters, before.chars().count(), matched.chars().take(SNIPPET_LIMIT).count()))
}

fn excerpt(characters: impl Iterator<Item = char>, match_start: usize, match_len: usize) -> String {
    if match_len > SNIPPET_LIMIT - 2 {
        return characters.skip(match_start).take(match_len.min(SNIPPET_LIMIT)).collect();
    }
    let padding = (SNIPPET_LIMIT - 2 - match_len) / 2;
    let start = match_start.saturating_sub(padding);
    let mut characters = characters.skip(start);
    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    snippet.extend(characters.by_ref().take(SNIPPET_LIMIT - 2));
    if characters.next().is_some() {
        snippet.push('…');
    }
    snippet
}

fn ids(session_ids: &[String]) -> Result<String> {
    for id in session_ids {
        ensure!(
            !id.is_empty()
                && id.len() <= 128
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "Invalid session identity"
        );
    }
    Ok(serde_json::to_string(
        &session_ids
            .iter()
            .map(|s| format!("sessions/{s}"))
            .collect::<Vec<_>>(),
    )?)
}

pub fn search(root: &Path, session_ids: &[String], query: &Query) -> Result<Page> {
    query.validate()?;
    let allowed = ids(session_ids)?;
    crate::history::migrate_search_legacy(root, session_ids)?;
    let Some(db) = crate::db::open_existing(root)? else {
        return Ok(Page {
            hits: vec![],
            next_offset: None,
        });
    };
    let roles = query.roles.clone();
    let roles = serde_json::to_string(&roles.iter().map(|r| r.name()).collect::<Vec<_>>())?;
    let mut words = terms(&query.text);
    // FTS5 indexes unspaced runs such as 我住在北京 and 北京API as one token.
    // Match Han and '_' literally. For other words keep FTS5's Unicode folding
    // when SQLite's ASCII-only lower() misses an accented or non-Latin word.
    let han = words.iter().position(|word| word.chars().any(is_han));
    let (text, columns, source, predicate) = if let Some(anchor) = han {
        words.swap(0, anchor);
        let (literal, folded): (Vec<&str>, Vec<&str>) = words.iter().copied()
            .partition(|word| word.contains('_') || word.chars().any(is_han));
        (
            serde_json::json!({"literal": literal, "folded": folded}).to_string().to_ascii_lowercase(),
            "m.body, instr(lower(m.body), ?1 ->> '$.literal[0]') - 1",
            "search_messages m",
            "NOT EXISTS (SELECT 1 FROM json_each(?1, '$.literal') term WHERE instr(lower(m.body), term.value) = 0)
             AND NOT EXISTS (
                SELECT 1 FROM json_each(?1, '$.folded') term
                WHERE instr(lower(m.body), term.value) = 0 AND NOT EXISTS (
                      SELECT 1 FROM search_fts WHERE rowid = m.id AND search_fts MATCH '\"' || term.value || '\"'
                )
            )",
        )
    } else {
        (
            words.iter().map(|word| format!("\"{word}\"")).collect::<Vec<_>>().join(" AND "),
            "snippet(search_fts, 0, '', '', '…', 16), m.id",
            "search_fts JOIN search_messages m ON m.id = search_fts.rowid",
            "search_fts MATCH ?1",
        )
    };
    let mut statement = db.prepare(&format!(
        "SELECT m.conversation, m.turn_index, m.message_index, m.role, {columns}
         FROM {source} JOIN json_each(?2) allowed ON allowed.value = m.conversation
         WHERE {predicate} AND m.role IN (SELECT value FROM json_each(?3))
         ORDER BY CAST(allowed.key AS INTEGER), m.turn_index DESC, m.message_index ASC
         LIMIT ?4 OFFSET ?5"
    ))?;
    let mut hits = statement
        .query_map(
            params![
                text,
                allowed,
                roles,
                (query.limit + 1) as i64,
                query.offset as i64
            ],
            |r| {
                let id: String = r.get(0)?;
                let role: String = r.get(3)?;
                let index = |column| -> rusqlite::Result<usize> {
                    let value: i64 = r.get(column)?;
                    usize::try_from(value)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
                };
                Ok(Match {
                    session_id: id.strip_prefix("sessions/").unwrap_or(&id).to_owned(),
                    turn_index: index(1)?,
                    message_index: index(2)?,
                    role: match role.as_str() {
                        "user" => Role::User,
                        "assistant" => Role::Assistant,
                        _ => Role::Tool,
                    },
                    snippet: if han.is_some() {
                        let body: String = r.get(4)?;
                        if body.chars().nth(SNIPPET_LIMIT).is_none() {
                            body
                        } else {
                            excerpt(body.chars(), index(5)?, words[0].chars().count())
                        }
                    } else {
                        bounded_snippet(&db, r.get(5)?, &text, r.get(4)?)?
                    },
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_offset = if hits.len() > query.limit {
        hits.pop();
        (query.offset + query.limit <= 10_000).then_some(query.offset + query.limit)
    } else {
        None
    };
    Ok(Page { hits, next_offset })
}

pub fn rebuild(root: &Path, session_ids: &[String]) -> Result<usize> {
    let allowed = ids(session_ids)?;
    crate::history::migrate_search_legacy(root, session_ids)?;
    let mut db = crate::db::open(root)?;
    let tx = crate::db::writing(&mut db)?;
    // A damaged FTS posting cannot safely process ordinary external-content deletes.
    // Suspend the delete trigger while replacing the source, then rebuild the FTS index.
    tx.execute_batch("DROP TRIGGER search_messages_delete; DROP TRIGGER search_messages_insert; DELETE FROM search_messages;")?;
    tx.execute("INSERT INTO search_messages(conversation, turn_index, message_index, role, body) SELECT conversation, turn_index, message_index, role, body FROM search_projection", [])?;
    tx.execute_batch(
        "INSERT INTO search_fts(search_fts) VALUES ('rebuild');
        CREATE TRIGGER search_messages_insert AFTER INSERT ON search_messages BEGIN
          INSERT INTO search_fts(rowid, body) VALUES (new.id, new.body);
        END;
        CREATE TRIGGER search_messages_delete AFTER DELETE ON search_messages BEGIN
          INSERT INTO search_fts(search_fts, rowid, body) VALUES ('delete', old.id, old.body);
        END;",
    )?;
    let count: i64 = tx.query_row("SELECT count(*) FROM search_messages WHERE conversation IN (SELECT value FROM json_each(?1))", [allowed], |r| r.get(0))?;
    tx.commit()?;
    Ok(usize::try_from(count)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entry, History, Status, Turn};

    #[test]
    fn backfills_index_for_a_version_two_profile_without_search() {
        let root = tempfile::tempdir().unwrap();
        let db = crate::db::open(root.path()).unwrap();
        db.execute_batch(
            "DROP TRIGGER search_turn_insert;
             DROP TRIGGER search_turn_update;
             DROP VIEW search_projection;
             DROP TABLE search_fts;
             DROP TABLE search_messages;
             PRAGMA user_version = 2;
             INSERT INTO conversations (id, format) VALUES ('sessions/example', 1);
             INSERT INTO turns VALUES ('sessions/example', 0, '{\"prompt\":\"migration beacon\"}');",
        )
        .unwrap();
        drop(db);

        let ids = vec!["example".to_owned()];
        let expected = search(root.path(), &ids, &query("beacon")).unwrap();
        assert_eq!(expected.hits.len(), 1);
        assert_eq!(search(root.path(), &ids, &query("beacon")).unwrap(), expected);
    }
    fn query(text: &str) -> Query {
        Query {
            text: text.into(),
            roles: vec![Role::User, Role::Assistant],
            limit: 20,
            offset: 0,
        }
    }

    fn save_prompts(root: &Path, prompts: Vec<String>) {
        let dir = root.join("sessions").join("a");
        std::fs::create_dir_all(&dir).unwrap();
        let mut history = History::default();
        history.turns = prompts.into_iter().map(|prompt| Turn { message_times: vec![],
            prompt,
            context: String::new(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![],
            status: Status::Complete,
        }).collect();
        crate::create_conversation(&dir, &history).unwrap();
    }

    #[test]
    fn han_substrings_and_mixed_terms_are_literal() {
        let root = tempfile::tempdir().unwrap();
        save_prompts(root.path(), [
            "我住在北京，开发API_v2工具。",
            "這是臺灣的繁體中文，開發APIxv2工具。",
            "请查看北京API文档。",
        ].map(str::to_owned).to_vec());
        let ids = vec!["a".into()];
        for (text, count) in [
            ("京", 2), ("北京", 2), ("灣", 1), ("繁體", 1), ("臺灣，中文！", 1),
            ("api 北京", 2), ("北京api", 1), ("API_v2，开发", 1), ("API_v2，開發", 0),
            ("北京 OR 臺灣", 0), ("北京，繁體", 0), ("北京 _", 1), ("AP", 0),
        ] {
            let page = search(root.path(), &ids, &query(text)).unwrap();
            assert_eq!(page.hits.len(), count, "{text}");
        }
        assert!(query("，。！？").validate().is_err());
    }

    #[test]
    fn mixed_han_terms_retain_unicode_word_matching_and_literal_underscores() {
        let root = tempfile::tempdir().unwrap();
        save_prompts(root.path(), [
            "北京 CAFÉ API v2", "我住在北京，CAFe\u{301}。", "臺北 café", "北京 臺北CAFÉ",
        ].map(str::to_owned).to_vec());
        let ids = vec!["a".into()];
        for text in ["北京 café", "cafe 北京", "北京 cafe\u{301}"] {
            assert_eq!(search(root.path(), &ids, &query(text)).unwrap().hits.len(), 2);
        }
        for text in ["北京 api_v2", "北京 臺北café", "臺北café 北京"] {
            assert!(search(root.path(), &ids, &query(text)).unwrap().hits.is_empty());
        }
    }

    #[test]
    fn han_snippets_truncate_only_beyond_the_character_limit_and_center_the_han_term() {
        let root = tempfile::tempdir().unwrap();
        let context = format!("{}𠮷{}", "前".repeat(118), "後".repeat(119));
        let full = format!("ID{context}");
        assert_eq!(full.chars().count(), SNIPPET_LIMIT);
        save_prompts(root.path(), vec![full.clone(), format!("{full}！")]);
        let page = search(root.path(), &["a".into()], &query("id 𠮷")).unwrap();
        assert_eq!(page.hits.len(), 2);
        assert_eq!(page.hits[0].snippet, format!("…{context}…"));
        assert_eq!(page.hits[1].snippet, full);
    }

    #[test]
    fn han_search_filters_before_paging_and_centers_unicode_excerpts() {
        let root = tempfile::tempdir().unwrap();
        let db = crate::db::open(root.path()).unwrap();
        db.execute_batch(r#"
            INSERT INTO conversations (id, format) VALUES ('sessions/a', 1), ('sessions/b', 1);
            INSERT INTO turns VALUES ('sessions/b', 0, '{"prompt":"北京"}');
            INSERT INTO turns VALUES ('sessions/a', 0, '{"prompt":"去北京"}');
            INSERT INTO turns VALUES ('sessions/a', 2, '{"prompt":"其他","context":"北京","entries":[{"role":"assistant","text":"在北京"}]}');
        "#).unwrap();
        let prompt = format!("{}🙂\u{1f}北京\u{1e}𠮷{}", "前".repeat(300), "後".repeat(300));
        db.execute(
            "INSERT INTO turns VALUES ('sessions/a', 1, ?1)",
            [serde_json::json!({"prompt": prompt}).to_string()],
        ).unwrap();
        drop(db);
        let ids = vec!["a".into()];
        let mut q = Query { roles: vec![Role::User], limit: 1, ..query("北京") };
        let page = search(root.path(), &ids, &q).unwrap();
        assert_eq!(page.hits.len(), 1);
        let hit = &page.hits[0];
        assert_eq!((hit.session_id.as_str(), hit.turn_index), ("a", 1));
        assert_eq!(hit.snippet, format!("…{}🙂\u{1f}北京\u{1e}𠮷{}…", "前".repeat(116), "後".repeat(116)));
        assert_eq!(page.next_offset, Some(1));
        q.offset = 1;
        let page = search(root.path(), &ids, &q).unwrap();
        assert_eq!(page.hits[0].snippet, "去北京");
        assert_eq!(page.next_offset, None);
        assert!(search(root.path(), &[], &query("北京")).unwrap().hits.is_empty());
    }

    #[test]
    fn combining_marks_match_saved_words_without_changing_literal_and_queries() {
        let root = tempfile::tempdir().unwrap();
        save_prompts(root.path(), [
            "résumé checklist",
            "re\u{301}sume\u{301} checklist",
            "हिन्दी checklist",
            "Ελλα\u{301}δα checklist",
        ].map(str::to_owned).to_vec());
        let ids = vec!["a".into()];
        for (text, count) in [("résumé", 2), ("re\u{301}sume\u{301}", 2), ("हिन्दी", 1), ("Ελλα\u{301}δα", 1)] {
            let page = search(root.path(), &ids, &query(&format!("{text}, checklist!"))).unwrap();
            assert_eq!(page.hits.len(), count, "{text}");
            assert!(search(root.path(), &ids, &query(&format!("{text} absent"))).unwrap().hits.is_empty());
        }
        assert!(query("\u{301}!").validate().is_err());
        assert_eq!(search(root.path(), &ids, &query("résumé \u{301}")).unwrap().hits.len(), 2);
        assert!(search(root.path(), &ids, &query("résumé OR checklist")).unwrap().hits.is_empty());
        let before = search(root.path(), &ids, &query("re\u{301}sume\u{301} checklist")).unwrap();
        rebuild(root.path(), &ids).unwrap();
        assert_eq!(search(root.path(), &ids, &query("checklist re\u{301}sume\u{301}")).unwrap(), before);
    }

    #[test]
    fn long_snippets_keep_a_match_and_preserve_saved_marker_characters() {
        let root = tempfile::tempdir().unwrap();
        let prompts = vec![
            format!("{} hiddenneedle punctuation", "a".repeat(300)),
            format!("{} hiddenneedle punctuation", "🙂".repeat(300)),
            format!("{} hiddenneedle punctuation", "界".repeat(300)),
            format!("{}\u{1f}\u{1f}\u{1f}\u{1f}hiddenneedle punctuation", "b".repeat(300)),
            format!("{}\u{1f}\u{1e}\u{1f}\u{1f}\u{1e}\u{1f}\u{1f}\u{1f}\u{1f}\u{1e}hiddenneedle punctuation", "c".repeat(300)),
            format!("hiddenneedle punctuation {}", "d".repeat(300)),
        ];
        save_prompts(root.path(), prompts);
        let ids = vec!["a".into()];
        let page = search(root.path(), &ids, &query("hiddenneedle punctuation")).unwrap();
        assert_eq!(page.hits.len(), 6);
        for hit in &page.hits {
            assert!(hit.snippet.contains("hiddenneedle"), "{}", hit.snippet);
            assert!(hit.snippet.chars().count() <= 240);
            assert_eq!(hit.snippet.matches('\u{1f}').count(), match hit.turn_index { 3 => 4, 4 => 7, _ => 0 });
            assert_eq!(hit.snippet.matches('\u{1e}').count(), if hit.turn_index == 4 { 3 } else { 0 });
        }
        rebuild(root.path(), &ids).unwrap();
        assert_eq!(search(root.path(), &ids, &query("hiddenneedle punctuation")).unwrap(), page);
    }

    #[test]
    fn long_excerpts_center_the_match_and_mark_only_truncated_edges() {
        let root = tempfile::tempdir().unwrap();
        let word = "z".repeat(238);
        save_prompts(
            root.path(),
            vec![
                format!("{} needle {}", "α".repeat(160), "β".repeat(260)),
                format!("needle {}", "γ".repeat(260)),
                format!("before {word} after"),
            ],
        );
        let page = search(root.path(), &["a".into()], &query("needle")).unwrap();
        assert_eq!(page.hits.len(), 2);
        for hit in page.hits {
            let expected = if hit.turn_index == 0 {
                format!("…{} needle {}…", "α".repeat(115), "β".repeat(115))
            } else {
                format!("needle {}…", "γ".repeat(231))
            };
            assert_eq!(hit.snippet, expected);
        }
        let page = search(root.path(), &["a".into()], &query(&word)).unwrap();
        assert_eq!(page.hits[0].snippet, format!("…{word}…"));
    }

    #[test]
    fn an_excerpt_keeps_a_word_that_uses_the_entire_character_budget() {
        let root = tempfile::tempdir().unwrap();
        let words = ["x".repeat(239), "y".repeat(240)];
        save_prompts(root.path(), words.iter().map(|word| format!("before {word} after")).collect());
        for word in &words {
            let page = search(root.path(), &["a".into()], &query(word)).unwrap();
            assert_eq!(page.hits[0].snippet, *word);
        }
    }

    #[test]
    fn writes_rebuild_rewind_and_delete_keep_the_index_in_step() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions").join("a");
        std::fs::create_dir_all(&dir).unwrap();
        let (store, mut history) = crate::history::Store::open(&dir).unwrap();
        history.turns.push(Turn { message_times: vec![],
            prompt: "alpha beacon".into(),
            context: "secret-context".into(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![
                Entry::Assistant {
                    text: "alpha reply".into(),
                    calls: vec![],
                    continuation: None,
                },
                Entry::Tool {
                    id: "t".into(),
                    name: "tool".into(),
                    approved: true,
                    result: "tool beacon".into(),
                    content: None,
                },
            ],
            status: Status::Complete,
        });
        store.save(&history).unwrap();
        let ids = vec!["a".into()];
        let before = search(root.path(), &ids, &query("alpha")).unwrap();
        assert_eq!(before.hits.len(), 2);
        assert!(
            search(root.path(), &ids, &query("secret-context"))
                .unwrap()
                .hits
                .is_empty()
        );
        let mut tool = query("beacon");
        tool.roles = vec![Role::Tool];
        assert_eq!(
            search(root.path(), &ids, &tool).unwrap().hits[0].message_index,
            2
        );
        rebuild(root.path(), &ids).unwrap();
        assert_eq!(before, search(root.path(), &ids, &query("alpha")).unwrap());
        history.turns.push(Turn { message_times: vec![],
            prompt: "removedmarker".into(),
            context: String::new(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![],
            status: Status::Complete,
        });
        store.save(&history).unwrap();
        assert_eq!(
            search(root.path(), &ids, &query("removedmarker"))
                .unwrap()
                .hits
                .len(),
            1
        );
        history.rewind(1);
        store.save(&history).unwrap();
        assert!(
            search(root.path(), &ids, &query("removedmarker"))
                .unwrap()
                .hits
                .is_empty()
        );
        assert_eq!(
            search(root.path(), &ids, &query("alpha"))
                .unwrap()
                .hits
                .len(),
            2
        );
        drop(store);
        crate::delete_conversation(&dir).unwrap();
        assert!(
            search(root.path(), &ids, &query("alpha"))
                .unwrap()
                .hits
                .is_empty()
        );
    }
    #[test]
    fn malformed_old_turn_does_not_prevent_migration() {
        let root = tempfile::tempdir().unwrap();
        let db = Connection::open(root.path().join(crate::db::FILE)).unwrap();
        db.execute_batch("CREATE TABLE conversations(id TEXT PRIMARY KEY, format INTEGER, summary TEXT, authority TEXT); CREATE TABLE turns(conversation TEXT, position INTEGER, body TEXT, PRIMARY KEY(conversation,position)); CREATE TABLE receipts(conversation TEXT,position INTEGER,body TEXT,PRIMARY KEY(conversation,position)); CREATE TABLE documents(name TEXT PRIMARY KEY,revision INTEGER,body TEXT); CREATE TABLE records(document TEXT,kind TEXT,id TEXT,position INTEGER,body TEXT,PRIMARY KEY(document,kind,id)); INSERT INTO turns VALUES('sessions/a',0,'broken'); PRAGMA user_version=1;").unwrap();
        drop(db);
        assert!(
            search(root.path(), &["a".into()], &query("word"))
                .unwrap()
                .hits
                .is_empty()
        );
    }
    #[test]
    fn snippets_literal_search_legacy_and_repair() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions").join("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let mut history = History::default();
        history.turns.push(Turn { message_times: vec![],
            prompt: format!("{} hiddenneedle punctuation", "prefix ".repeat(100)),
            context: String::new(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![],
            status: Status::Complete,
        });
        std::fs::write(
            dir.join("conversation.json"),
            serde_json::to_vec(&history).unwrap(),
        )
        .unwrap();
        let ids = vec!["legacy".into()];
        let page = search(root.path(), &ids, &query("hiddenneedle, punctuation!")).unwrap();
        assert_eq!(page.hits.len(), 1);
        assert!(page.hits[0].snippet.contains("hiddenneedle"));
        assert!(page.hits[0].snippet.len() <= 240);
        assert!(dir.join("conversation.json.before-sqlite").exists());
        let db = crate::db::open(root.path()).unwrap();
        let (rowid, body): (i64, String) = db
            .query_row("SELECT id, body FROM search_messages", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        db.execute(
            "INSERT INTO search_fts(search_fts, rowid, body) VALUES ('delete', ?1, ?2)",
            params![rowid, body],
        )
        .unwrap();
        drop(db);
        assert!(
            search(root.path(), &ids, &query("hiddenneedle"))
                .unwrap()
                .hits
                .is_empty()
        );
        rebuild(root.path(), &ids).unwrap();
        assert_eq!(
            search(root.path(), &ids, &query("hiddenneedle"))
                .unwrap()
                .hits
                .len(),
            1
        );
    }

    #[test]
    fn valid_v1_turn_is_backfilled() {
        let root = tempfile::tempdir().unwrap();
        let db = Connection::open(root.path().join(crate::db::FILE)).unwrap();
        db.execute_batch("CREATE TABLE conversations(id TEXT PRIMARY KEY, format INTEGER, summary TEXT, authority TEXT); CREATE TABLE turns(conversation TEXT, position INTEGER, body TEXT, PRIMARY KEY(conversation,position)); CREATE TABLE receipts(conversation TEXT,position INTEGER,body TEXT,PRIMARY KEY(conversation,position)); CREATE TABLE documents(name TEXT PRIMARY KEY,revision INTEGER,body TEXT); CREATE TABLE records(document TEXT,kind TEXT,id TEXT,position INTEGER,body TEXT,PRIMARY KEY(document,kind,id)); PRAGMA user_version=1;").unwrap();
        db.execute(
            "INSERT INTO turns VALUES ('sessions/a', 0, ?1)",
            [r#"{"prompt":"vintage comet","entries":["bad",42,null]}"#],
        )
        .unwrap();
        drop(db);
        assert_eq!(
            search(root.path(), &["a".into()], &query("vintage comet"))
                .unwrap()
                .hits
                .len(),
            1
        );
    }
    #[test]
    fn eligible_order_and_positions_determine_order() {
        let root = tempfile::tempdir().unwrap();
        for id in ["first", "second", "excluded"] {
            let dir = root.path().join("sessions").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let mut history = History::default();
            for text in ["common older", "common newer"] {
                history.turns.push(Turn { message_times: vec![],
                    prompt: text.into(),
                    context: String::new(),
                    model: "m".into(),
                    attachments: vec![],
                    entries: vec![],
                    status: Status::Complete,
                });
            }
            crate::create_conversation(&dir, &history).unwrap();
        }
        let ids = vec!["second".into(), "first".into()];
        let page = search(root.path(), &ids, &query("common")).unwrap();
        let positions: Vec<_> = page
            .hits
            .iter()
            .map(|h| (h.session_id.as_str(), h.turn_index))
            .collect();
        assert_eq!(
            positions,
            [("second", 1), ("second", 0), ("first", 1), ("first", 0)]
        );
    }

    #[test]
    fn legacy_search_leaves_running_status_for_owner() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions").join("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let mut history = History::default();
        history.turns.push(Turn { message_times: vec![],
            prompt: "running message".into(),
            context: String::new(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![],
            status: Status::Running,
        });
        std::fs::write(
            dir.join("conversation.json"),
            serde_json::to_vec(&history).unwrap(),
        )
        .unwrap();
        assert_eq!(
            search(root.path(), &["legacy".into()], &query("running"))
                .unwrap()
                .hits
                .len(),
            1
        );
        assert_eq!(
            crate::read_history(&dir).unwrap().turns[0].status,
            Status::Running
        );
    }
}
