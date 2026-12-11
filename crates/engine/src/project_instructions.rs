//! Project instruction files for a conversation's workspace.
//!
//! They are read once, when the conversation pins its system prompt, so a
//! running conversation keeps a stable prompt. A new conversation, or a
//! context refresh, reads them again.
//!
//! One kind of file is used per conversation, first match wins:
//!
//! 1. `.hermes.md` or `HERMES.md`, the nearest one from the workspace up to the
//!    git root.
//! 2. `AGENTS.md`, every one from the git root down to the workspace, root
//!    first. An `AGENTS.override.md` replaces the `AGENTS.md` beside it.
//! 3. `CLAUDE.md` in the workspace.
//! 4. `.cursorrules` and `.cursor/rules/*.mdc` in the workspace.
//!
//! Outside a git repository only the workspace itself is read, so a file in a
//! parent folder never reaches an unrelated conversation. A file, or a link,
//! that resolves outside the project is ignored.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// The most of one file that reaches the prompt.
const MAX_FILE_CHARS: usize = 20_000;
/// How much of an instruction file is read before truncation.
const MAX_READ_BYTES: u64 = 1024 * 1024;
const MAX_CURSOR_RULES: usize = 32;

/// The project context section for `workspace`, if it has instruction files.
pub(crate) fn load(workspace: &Path) -> Option<String> {
    let workspace = workspace.canonicalize().ok()?;
    let git_root = workspace
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf);
    let project = git_root.clone().unwrap_or_else(|| workspace.clone());
    // Folders from the project root down to the workspace.
    let mut chain: Vec<PathBuf> = workspace
        .ancestors()
        .take_while(|dir| dir.starts_with(&project))
        .map(Path::to_path_buf)
        .collect();
    chain.reverse();

    let files = hermes(&chain)
        .or_else(|| agents(&chain))
        .or_else(|| existing(vec![workspace.join("CLAUDE.md")]))
        .or_else(|| existing(cursor(&workspace)))?;
    let sections: Vec<String> = files
        .iter()
        .filter_map(|path| {
            let text = read_inside(path, &project)?;
            let text = text.trim();
            // Labels use `/` on every platform so the prompt reads the same everywhere.
            let label = path
                .strip_prefix(&project)
                .unwrap_or(path)
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            (!text.is_empty()).then(|| format!("## {label}\n\n{}", truncate(text)))
        })
        .collect();
    (!sections.is_empty()).then(|| {
        format!(
            "# Project Context\n\nThese project instruction files apply to the workspace. Later files are more specific.\n\n{}",
            sections.join("\n\n")
        )
    })
}

fn hermes(chain: &[PathBuf]) -> Option<Vec<PathBuf>> {
    chain.iter().rev().find_map(|dir| {
        [".hermes.md", "HERMES.md"]
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())
            .map(|path| vec![path])
    })
}

fn agents(chain: &[PathBuf]) -> Option<Vec<PathBuf>> {
    existing(
        chain
            .iter()
            .map(|dir| {
                let personal = dir.join("AGENTS.override.md");
                if personal.is_file() {
                    personal
                } else {
                    dir.join("AGENTS.md")
                }
            })
            .collect(),
    )
}

fn cursor(workspace: &Path) -> Vec<PathBuf> {
    let mut files = vec![workspace.join(".cursorrules")];
    if let Ok(entries) = fs::read_dir(workspace.join(".cursor/rules")) {
        let mut rules: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|extension| extension == "mdc"))
            .collect();
        rules.sort();
        rules.truncate(MAX_CURSOR_RULES);
        files.extend(rules);
    }
    files
}

fn existing(paths: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
    let files: Vec<PathBuf> = paths.into_iter().filter(|path| path.is_file()).collect();
    (!files.is_empty()).then_some(files)
}

/// The file's text when it resolves inside `project`.
fn read_inside(path: &Path, project: &Path) -> Option<String> {
    let resolved = path.canonicalize().ok()?;
    if !resolved.starts_with(project) {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(&resolved)
        .ok()?
        .take(MAX_READ_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Keeps 70% from the start and 20% from the end of a long file.
fn truncate(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_FILE_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(MAX_FILE_CHARS * 7 / 10).collect();
    let tail: String = text.chars().skip(count - MAX_FILE_CHARS / 5).collect();
    format!(
        "{head}\n\n[… {} characters omitted …]\n\n{tail}",
        count - head.chars().count() - tail.chars().count()
    )
}

#[cfg(test)]
mod tests;
