//! An edit addresses original rows by number. Context is only a guard and
//! never supplies replacement bytes, even when a caller omits trailing spaces.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_FILES: usize = 8;
const MAX_HUNKS: usize = 64;

pub(super) fn properties() -> Value {
    let rows = json!({"type":"array","items":{"type":"string","pattern":r"^[^\r\n\u0000]*$"}});
    let hunk = json!({
        "type":"object","additionalProperties":false,
        "required":["line","remove","insert"],
        "properties":{
            "line":{"type":"integer","minimum":1,"description":"First replaced line in the original file, counting from 1"},
            "remove":{"type":"array","minItems":1,"items":rows["items"],"description":"Exact original rows without line endings"},
            "insert":rows,
            "before":rows,
            "after":rows
        }
    });
    json!({"files":{
        "type":"array","minItems":1,"maxItems":MAX_FILES,
        "items":{"type":"object","additionalProperties":false,"required":["path","hunks"],
            "properties":{
                "path":{"type":"string","minLength":1},
                "hunks":{"type":"array","minItems":1,"maxItems":MAX_HUNKS,"items":hunk}
            }
        }
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub files: Vec<File>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct File {
    pub path: String,
    hunks: Vec<Hunk>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hunk {
    line: std::num::NonZeroUsize,
    remove: Vec<String>,
    insert: Vec<String>,
    #[serde(default)]
    before: Vec<String>,
    #[serde(default)]
    after: Vec<String>,
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_FILES).contains(&self.files.len()),
            "Select 1 to {MAX_FILES} patch files"
        );
        for file in &self.files {
            ensure!(
                (1..=MAX_HUNKS).contains(&file.hunks.len()),
                "Select 1 to {MAX_HUNKS} hunks per file"
            );
            for hunk in &file.hunks {
                ensure!(!hunk.remove.is_empty(), "Every hunk needs original rows");
                let rows = [&hunk.before, &hunk.remove, &hunk.insert, &hunk.after];
                ensure!(
                    rows.into_iter()
                        .flatten()
                        .all(|row| !row.contains(['\r', '\n', '\0'])),
                    "Supply patch rows without line endings or NUL bytes"
                );
            }
        }
        Ok(())
    }
}

fn split(row: &str) -> (&str, &str) {
    if let Some(body) = row.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = row.strip_suffix('\n') {
        (body, "\n")
    } else {
        (row, "")
    }
}

fn context_matches(actual: &[&str], expected: &[String]) -> bool {
    actual
        .iter()
        .map(|row| split(row).0.trim_end_matches([' ', '\t']))
        .eq(expected.iter().map(|row| row.trim_end_matches([' ', '\t'])))
}

impl Hunk {
    fn range(&self, rows: &[&str], cursor: usize) -> Result<std::ops::Range<usize>> {
        let start = self.line.get() - 1;
        ensure!(start >= cursor, "Hunks must be ordered and cannot overlap");
        let rest = rows
            .get(start..)
            .context("Patch starts past the end of the file")?;
        let (removed, tail) = rest
            .split_at_checked(self.remove.len())
            .context("Patch extends past EOF")?;
        ensure!(
            removed
                .iter()
                .map(|row| split(row).0)
                .eq(self.remove.iter().map(String::as_str)),
            "Original rows differ at line {}",
            self.line
        );
        let before = start
            .checked_sub(self.before.len())
            .context("Context starts before the file")?;
        let after = tail
            .get(..self.after.len())
            .context("Context extends past EOF")?;
        ensure!(
            context_matches(&rows[before..start], &self.before)
                && context_matches(after, &self.after),
            "Patch context differs at line {}",
            self.line
        );
        Ok(start..start + removed.len())
    }

    fn replace(&self, output: &mut String, rows: &[&str], range: std::ops::Range<usize>) {
        let removed = &rows[range.clone()];
        let last = split(removed.last().expect("validated nonempty removal")).1;
        let fallback = rows[..range.end]
            .iter()
            .rev()
            .map(|row| split(row).1)
            .find(|ending| !ending.is_empty())
            .unwrap_or("\n");
        for (index, content) in self.insert.iter().enumerate() {
            output.push_str(content);
            // Only the final replacement row can inherit an unterminated EOF.
            if last.is_empty() && index + 1 == self.insert.len() {
                break;
            }
            let ending = removed
                .get(index)
                .map(|row| split(row).1)
                .filter(|ending| !ending.is_empty())
                .unwrap_or(fallback);
            output.push_str(ending);
        }
    }
}

impl File {
    pub fn apply(&self, source: &str) -> Result<String> {
        let rows: Vec<_> = source.split_inclusive('\n').collect();
        let mut result = String::with_capacity(source.len());
        let mut cursor = 0;
        for hunk in &self.hunks {
            let range = hunk.range(&rows, cursor)?;
            result.extend(rows[cursor..range.start].iter().copied());
            cursor = range.end;
            hunk.replace(&mut result, &rows, range);
        }
        result.extend(rows[cursor..].iter().copied());
        ensure!(result != source, "Patch does not change the file");
        Ok(result)
    }
}
