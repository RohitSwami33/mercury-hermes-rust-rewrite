//! One optional row per conversation. The claim survives a failed request or
//! restart. Rewinds, prefix edits and a committed summary retire it atomically.
use crate::db;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::path::Path;

const TABLE: &str = "conversation_prepared_summaries";
const SCHEMA: &str = "
CREATE TABLE conversation_prepared_summaries (
    conversation TEXT PRIMARY KEY NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    ticket BLOB NOT NULL,
    seen INTEGER NOT NULL,
    body TEXT
);
CREATE TRIGGER retire_prepared_on_rewind AFTER DELETE ON turns
BEGIN
    DELETE FROM conversation_prepared_summaries WHERE conversation = OLD.conversation;
END;
CREATE TRIGGER retire_prepared_on_edit AFTER UPDATE OF body ON turns
WHEN OLD.body IS NOT NEW.body
BEGIN
    DELETE FROM conversation_prepared_summaries
    WHERE conversation = OLD.conversation AND OLD.position < seen;
END;
CREATE TRIGGER retire_prepared_on_compaction AFTER UPDATE OF summary ON conversations
WHEN OLD.summary IS NOT NEW.summary
BEGIN
    DELETE FROM conversation_prepared_summaries WHERE conversation = OLD.id;
END;";

pub(super) fn claim(session: &Path, seen: usize) -> Result<Option<Vec<u8>>> {
    let (root, id) = db::place(session);
    let Some(mut conn) = db::open_existing(&root)? else {
        return Ok(None);
    };
    db::ensure_extension(&mut conn, TABLE, SCHEMA)?;
    // A second worker, a second restart, or a later turn with a moving
    // retention boundary cannot start another pass on this same window.
    let ticket = conn
        .query_row(
            "INSERT INTO conversation_prepared_summaries (conversation,ticket,seen)
         SELECT ?1,randomblob(16),?2 WHERE (SELECT count(*) FROM turns WHERE conversation=?1)=?2
         ON CONFLICT(conversation) DO NOTHING RETURNING ticket",
            params![id, i64::try_from(seen)?],
            |r| r.get(0),
        )
        .optional()?;
    Ok(ticket)
}

pub(super) fn publish(session: &Path, ticket: &[u8], candidate: &super::Candidate) -> Result<bool> {
    let (root, id) = db::place(session);
    let Some(conn) = db::open_existing(&root)? else {
        return Ok(false);
    };
    Ok(conn.execute(
        "UPDATE conversation_prepared_summaries SET body=?1
         WHERE conversation=?2 AND ticket=?3 AND body IS NULL",
        params![serde_json::to_string(candidate)?, id, ticket],
    )? == 1)
}

pub(super) fn read(session: &Path) -> Result<Option<super::Candidate>> {
    let (root, id) = db::place(session);
    if !id.starts_with("sessions/") {
        return Ok(None);
    }
    let Some(conn) = db::open_existing(&root)? else {
        return Ok(None);
    };
    if !installed(&conn)? {
        return Ok(None);
    }
    let body: Option<String> = conn
        .query_row(
            "SELECT body FROM conversation_prepared_summaries
         WHERE conversation=?1 AND length(CAST(body AS BLOB)) <= 65536",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(body.and_then(|v| serde_json::from_str(&v).ok()))
}

fn installed(conn: &rusqlite::Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [TABLE],
        |row| row.get(0),
    )?)
}

pub(super) fn invalidate(session: &Path) -> Result<()> {
    let (root, id) = db::place(session);
    if let Some(conn) = db::open_existing(&root)?
        && installed(&conn)?
    {
        conn.execute(
            "DELETE FROM conversation_prepared_summaries WHERE conversation=?1",
            [id],
        )?;
    }
    Ok(())
}
