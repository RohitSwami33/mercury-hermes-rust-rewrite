//! A channel's selected skill is an instruction the turn acts on: the whole
//! document is delivered, or the turn refuses before inference.
//!
//! Ordinary tool callers keep their bounded paging (`skill_page`); this path only
//! follows the cursor a source returns and never changes the page a source serves.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::Path;

/// Skills are delivered whole up to this size; a larger one is refused instead of
/// being truncated into an instruction with its rules missing.
const LIMIT_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Document {
    text: String,
    delivered: usize,
    total: Option<usize>,
    identity: Option<(String, String)>,
    receipt: Option<Value>,
    open: bool,
}

impl Document {
    /// Append one page and return the line to request next.
    ///
    /// The cursor must follow the lines the source actually returned (#207), and
    /// every page must belong to the same unchanged document: a source can revoke
    /// or rewrite a skill between two reads.
    pub(super) fn push(&mut self, page: &Value) -> Result<Option<usize>> {
        // Workspace and managed pages echo their starting offset. Catalog pages omit it.
        if let Some(start) = page.get("offset") {
            ensure!(start.as_u64() == Some(self.delivered as u64 + 1), "Skill page cursor repeated or skipped lines");
        }
        let content = page["content"].as_str().context("Skill document has no text")?;
        let returned = page["lines_returned"].as_u64().context("Skill document has no line count")? as usize;
        let lines = page["total_lines"].as_u64().context("Skill document has no total line count")? as usize;
        ensure!(self.total.is_none_or(|total| total == lines), "Skill document changed while it was read");
        self.total = Some(lines);
        let id = page["_skill_id"].as_str().or_else(|| page["id"].as_str()).unwrap_or_default();
        ensure!(!id.is_empty(), "Skill document has no identity");
        let revision = page["_skill_revision"].as_str().map(str::to_owned)
            .or_else(|| page["revision"].as_u64().map(|revision| revision.to_string()))
            .context("Skill document has no revision")?;
        match &self.identity {
            Some((seen, current)) => ensure!(seen == id && *current == revision, "Skill document changed while it was read"),
            None => self.identity = Some((id.to_owned(), revision)),
        }
        ensure!(returned > 0 || lines == 0, "Skill document ended before its last line");
        if self.open {
            self.text.push('\n');
        }
        self.text.push_str(content);
        // A page whose last line is empty still ends with a newline; count the joined lines
        // instead of reading that newline as a terminator.
        self.open = !(content.ends_with('\n') && content.split('\n').count() > returned);
        ensure!(self.text.len() <= LIMIT_BYTES, "Skill document exceeds the channel turn limit");
        self.delivered += returned;
        ensure!(self.delivered <= lines, "Skill document returned more lines than it has");
        if self.receipt.is_none() {
            self.receipt = Some(page.clone());
        }
        let Some(next) = page["next_offset"].as_u64() else {
            ensure!(self.delivered == lines, "Skill document ended before its last line");
            return Ok(None);
        };
        let next = next as usize;
        ensure!(self.delivered < lines && next == self.delivered + 1, "Skill page cursor skipped the returned lines");
        Ok(Some(next))
    }

    /// Record the read only after the whole document was delivered.
    pub(super) fn record(mut self, profile: &Path) -> Result<String> {
        if let Some(mut receipt) = self.receipt.take() {
            crate::record_skill_read(profile, &mut receipt)?;
        }
        Ok(self.text)
    }
}

/// Read the selected skill to its final line, or refuse the turn.
pub(super) fn read(profile: &Path, context: &crate::tools::Context, name: &str) -> Result<String> {
    let mut document = Document::default();
    let mut offset = 1;
    loop {
        let arguments = json!({"name":name,"offset":offset});
        let local = crate::tools::invoke("skill_view", &arguments, context);
        let page = crate::merge_skills(profile, "skill_view", &arguments, local)?;
        match document.push(&page)? {
            Some(next) => {
                ensure!(next > offset, "Skill page cursor did not advance");
                offset = next;
            }
            None => return document.record(profile),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        managed_skills::{FileEdit, Operation, SkillAction, Store},
        tools,
    };

    fn page(content: &str, offset: usize, returned: usize, total: usize, next: Option<usize>) -> Value {
        json!({"id":"demo","content":content,"offset":offset,"lines_returned":returned,
            "total_lines":total,"next_offset":next,"_skill_revision":"r1"})
    }

    #[test]
    fn pages_join_without_losing_or_duplicating_a_line() {
        let profile = tempfile::tempdir().unwrap();
        let mut document = Document::default();
        assert_eq!(document.push(&page("a\nb", 1, 2, 4, Some(3))).unwrap(), Some(3));
        assert_eq!(document.push(&page("c\nd", 3, 2, 4, None)).unwrap(), None);
        assert_eq!(document.record(profile.path()).unwrap(), "a\nb\nc\nd");
        let mut numbered = Document::default();
        numbered.push(&page("1|a\n2|b\n", 1, 2, 3, Some(3))).unwrap();
        numbered.push(&page("3|c\n", 3, 1, 3, None)).unwrap();
        let mut boundary = Document::default();
        boundary.push(&page("a\n", 1, 2, 3, Some(3))).unwrap();
        boundary.push(&page("b", 3, 1, 3, None)).unwrap();
        assert_eq!(boundary.record(profile.path()).unwrap(), "a\n\nb");
        assert_eq!(numbered.record(profile.path()).unwrap(), "1|a\n2|b\n3|c\n");
        let mut empty = Document::default();
        assert_eq!(empty.push(&page("", 1, 0, 0, None)).unwrap(), None);
        assert_eq!(empty.record(profile.path()).unwrap(), "");
    }

    #[test]
    fn a_cursor_must_follow_the_lines_actually_returned() {
        let mut document = Document::default();
        document.push(&page("a\n", 1, 1, 4, Some(2))).unwrap();
        assert!(document.push(&page("a\n", 1, 1, 4, Some(3))).is_err());
        assert!(document.push(&page("c\n", 3, 1, 4, Some(3))).is_err());
        let error = document.push(&page("b\n", 2, 1, 4, Some(4))).unwrap_err();
        assert!(error.to_string().contains("cursor"), "{error}");
        assert!(Document::default().push(&page("", 1, 0, 0, Some(1))).is_err());
        assert!(Document::default().push(&page("a", 1, 1, 1, Some(2))).is_err());
        assert!(Document::default().push(&page("a", 1, 1, 2, None)).is_err());
    }

    #[test]
    fn a_document_that_changes_mid_read_is_refused() {
        let mut revision = Document::default();
        revision.push(&page("a\n", 1, 1, 2, Some(2))).unwrap();
        let mut changed = page("b\n", 2, 1, 2, None);
        changed["_skill_revision"] = json!("r2");
        assert!(revision.push(&changed).unwrap_err().to_string().contains("changed"));

        let mut identity = Document::default();
        identity.push(&page("a\n", 1, 1, 2, Some(2))).unwrap();
        let mut renamed = page("b\n", 2, 1, 2, None);
        renamed["id"] = json!("other");
        assert!(identity.push(&renamed).unwrap_err().to_string().contains("changed"));

        let mut total = Document::default();
        total.push(&page("a\n", 1, 1, 2, Some(2))).unwrap();
        assert!(total.push(&page("b\n", 2, 1, 1, None)).unwrap_err().to_string().contains("changed"));

        let mut missing = Document::default();
        let mut anonymous = page("a\n", 1, 1, 1, None);
        anonymous.as_object_mut().unwrap().remove("id");
        assert!(missing.push(&anonymous).unwrap_err().to_string().contains("identity"));
        let mut unversioned = page("a\n", 1, 1, 1, None);
        unversioned.as_object_mut().unwrap().remove("_skill_revision");
        assert!(Document::default().push(&unversioned).unwrap_err().to_string().contains("revision"));
    }

    #[test]
    fn an_empty_page_before_the_end_is_refused() {
        let error = Document::default().push(&page("", 1, 0, 2, None)).unwrap_err();
        assert!(error.to_string().contains("last line"), "{error}");
        let error = Document::default().push(&page("a\nb\nc\n", 1, 3, 2, Some(4))).unwrap_err();
        assert!(error.to_string().contains("more lines"), "{error}");
    }

    #[test]
    fn the_size_limit_applies_to_the_whole_assembled_document() {
        let exact = "x".repeat(LIMIT_BYTES);
        assert_eq!(Document::default().push(&page(&exact, 1, 1, 1, None)).unwrap(), None);
        let error = Document::default().push(&page(&"x".repeat(LIMIT_BYTES + 1), 1, 1, 1, None)).unwrap_err();
        assert!(error.to_string().contains("channel turn limit"), "{error}");
    }

    fn reads(profile: &Path) -> i64 {
        let db = crate::db::open(profile).unwrap();
        db.query_row("SELECT count(*) FROM skill_usage", [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn every_source_delivers_its_last_line_through_the_channel_read() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let skill = workspace.path().join("skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        let sentinel = "FINAL-SENTINEL-DO-NOT-DROP";
        let lines: Vec<_> = (1..=300).map(|line| format!("line {line}")).collect();
        let body = format!("---\nname: demo\ndescription: Fixture\n---\n{}\n{sentinel}\n", lines.join("\n"));
        std::fs::write(skill.join("SKILL.md"), &body).unwrap();
        let store = Store::new(profile.path());
        let proposal = store.propose(vec![Operation {
            name: "demo".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![FileEdit::Put { path: "SKILL.md".into(), content: body.clone() }],
        }]).unwrap();
        store.resolve(&proposal.id, &proposal.revision, true).unwrap();
        crate::skill_catalog::put_documents(profile.path(), "custom/", vec![("custom/demo".into(), body.clone())]).unwrap();
        let context = tools::Context::new(workspace.path()).unwrap();
        for name in ["demo", "managed:demo", "catalog:custom/demo"] {
            let text = read(profile.path(), &context, name).unwrap();
            assert_eq!(text.matches(sentinel).count(), 1, "{name}: {text}");
            assert!(text.contains("line 300"), "{name}");
        }
        assert_eq!(reads(profile.path()), 3, "each delivered document records one read");
    }

    #[test]
    fn an_oversized_document_is_refused_before_its_read_is_recorded() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let content = (0..1_100).map(|_| "x".repeat(60)).collect::<Vec<_>>().join("\n");
        crate::skill_catalog::put_documents(profile.path(), "custom/", vec![("custom/long".into(), content)]).unwrap();
        let context = tools::Context::new(workspace.path()).unwrap();
        let error = read(profile.path(), &context, "catalog:custom/long").unwrap_err();
        assert!(error.to_string().contains("channel turn limit"), "{error}");
        assert_eq!(reads(profile.path()), 0, "a refused document is not a successful read");
    }

    #[test]
    fn a_revoked_document_is_refused_before_its_read_is_recorded() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let id = "custom/demo";
        crate::skill_catalog::put_documents(profile.path(), "custom/", vec![(id.into(), "---\nname: demo\n---\nInstruction\n".into())]).unwrap();
        crate::skill_catalog::enable(profile.path(), id, false).unwrap();
        let context = tools::Context::new(workspace.path()).unwrap();
        let error = read(profile.path(), &context, "catalog:custom/demo").unwrap_err();
        assert!(error.to_string().contains("disabled or missing"), "{error}");
        assert_eq!(reads(profile.path()), 0);
    }

    #[test]
    fn loading_a_long_skill_does_not_displace_an_unrelated_page() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let long = (0..400).map(|line| format!("long {line}")).collect::<Vec<_>>().join("\n");
        crate::skill_catalog::put_documents(profile.path(), "custom/", vec![
            ("custom/long".into(), long),
            ("custom/short".into(), "one\ntwo\nthree\nfour\nfive\nsix\n".into()),
        ]).unwrap();
        let context = tools::Context::new(workspace.path()).unwrap();
        let arguments = json!({"name":"catalog:custom/short","limit":5});
        let before = crate::merge_skills(profile.path(), "skill_view", &arguments, Err(anyhow::anyhow!("no workspace skill"))).unwrap();
        assert_eq!(before["lines_returned"], 5);
        assert_eq!(before["next_offset"], 6);
        read(profile.path(), &context, "catalog:custom/long").unwrap();
        let after = crate::merge_skills(profile.path(), "skill_view", &arguments, Err(anyhow::anyhow!("no workspace skill"))).unwrap();
        assert_eq!(before, after, "an ordinary caller's bounded page is unchanged");
    }

    #[test]
    fn bundled_document_matches_one_full_page() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let context = tools::Context::new(workspace.path()).unwrap();
        let id = "NousResearch/hermes-agent/skills/software-development/test-driven-development";
        let name = format!("catalog:{id}");
        let full = crate::merge_skills(profile.path(), "skill_view", &json!({"name":name,"offset":1,"limit":1000}), Err(anyhow::anyhow!("x"))).unwrap();
        let got = read(profile.path(), &context, &name).unwrap();
        assert_eq!(got, full["content"].as_str().unwrap());
    }
}
