//! Workspace rules only. Check directories as we descend, so an excluded
//! parent cannot be bypassed by naming an individual child.
use super::{Dir, Source};
use anyhow::{Context, Result, ensure};
use regex::{RegexSet, RegexSetBuilder};
use std::io::ErrorKind;

const BUDGET: u64 = 256 * 1024;

#[derive(Default)]
pub(super) struct Rules {
    levels: Vec<Level>,
    bytes: u64,
    patterns: usize,
}

struct Level {
    depth: usize,
    patterns: RegexSet,
    exclude: Vec<bool>,
    directory_only: Vec<bool>,
}

impl Rules {
    pub(super) fn extend(&mut self, dir: &Dir, depth: usize) -> Result<()> {
        let mut patterns = Vec::new();
        let mut exclude = Vec::new();
        let mut directory_only = Vec::new();
        for name in [".gitignore", ".hermesignore"] {
            match dir.symlink_metadata(name) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                other => {
                    other?;
                }
            }
            let data = Source::open(dir, name)?.read(BUDGET - self.bytes)?;
            self.bytes += data.len() as u64;
            for line in std::str::from_utf8(&data)?
                .trim_start_matches('\u{feff}')
                .lines()
            {
                let line = line.trim_end_matches(' ');
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                self.patterns += 1;
                ensure!(self.patterns <= 2048 && line.len() <= 4096);
                let rule = line.strip_prefix('!').unwrap_or(line);
                if rule.is_empty() || rule == "/" {
                    continue;
                }
                patterns.push(pattern(rule)?);
                exclude.push(rule == line);
                directory_only.push(rule.ends_with('/'));
            }
        }
        if !patterns.is_empty() {
            let patterns = RegexSetBuilder::new(patterns)
                .case_insensitive(cfg!(any(windows, target_os = "macos")))
                .size_limit(2 * 1024 * 1024)
                .build()?;
            self.levels.push(Level {
                depth,
                patterns,
                exclude,
                directory_only,
            });
        }
        Ok(())
    }

    pub(super) fn ignored(&self, parts: &[&str], directory: bool) -> bool {
        for level in self.levels.iter().rev() {
            // A synthetic trailing slash would give a child glob an empty
            // filename to match, potentially reopening an excluded parent.
            let path = parts[level.depth..].join("/");
            if let Some(i) = level
                .patterns
                .matches(&path)
                .into_iter()
                .filter(|&i| directory || !level.directory_only[i])
                .last()
            {
                return level.exclude[i];
            }
        }
        false
    }
}

// Compile bounded wildcard patterns to the linear-time matcher. Fail closed
// on unsupported syntax instead of treating an unreadable policy as empty.
fn pattern(rule: &str) -> Result<String> {
    let rule = rule.strip_suffix('/').unwrap_or(rule);
    let mut re = String::from("^");
    if !rule.contains('/') {
        re.push_str("(?:.*/)?");
    }
    let mut chars = rule.strip_prefix('/').unwrap_or(rule).chars().peekable();
    let mut at_start = true;
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                let mut count = 1;
                while chars.next_if_eq(&'*').is_some() {
                    count += 1;
                }
                if at_start && count == 2 && chars.next_if_eq(&'/').is_some() {
                    re.push_str("(?:.*/)?");
                    continue;
                }
                re.push_str(if at_start && count == 2 && chars.peek().is_none() {
                    ".*"
                } else {
                    "[^/]*"
                });
            }
            '?' => re.push_str("[^/]"),
            '[' => {
                re.push('[');
                if chars.next_if(|c| matches!(c, '!' | '^')).is_some() {
                    re.push_str("^/");
                }
                loop {
                    let next = chars.next().context("Unclosed ignore range")?;
                    if next == ']' {
                        break;
                    }
                    ensure!(next.is_alphanumeric() || matches!(next, '-' | '_' | '.' | ' '));
                    re.push(next);
                }
                re.push(']');
            }
            '\\' => re.push_str(&regex::escape(
                &chars.next().context("Incomplete escape")?.to_string(),
            )),
            _ => re.push_str(&regex::escape(&c.to_string())),
        }
        at_start = c == '/';
    }
    re.push('$');
    Ok(re)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_comments_and_empty_rules_do_not_consume_matchers() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        std::fs::write(root.path().join(".gitignore"), "\n# comment\n!\n/\n").unwrap();
        let mut rules = Rules::default();
        rules.extend(&dir, 0).unwrap();
        assert_eq!(rules.patterns, 2);
        assert!(rules.levels.is_empty());
    }

    #[test]
    fn a_trailing_double_star_descends_but_a_single_star_and_escaped_star_do_not() {
        let matches = |rule| regex::Regex::new(&pattern(rule).unwrap()).unwrap();
        assert!(matches("logs/**").is_match("logs/a/b.txt"));
        assert!(!matches("logs/*").is_match("logs/a/b.txt"));
        assert!(matches(r"\#draft.txt").is_match("#draft.txt"));
        assert!(matches(r"a\*.txt").is_match("a*.txt"));
        assert!(!matches(r"a\*.txt").is_match("abc.txt"));
        assert!(pattern("unfinished\\").is_err());
    }
}
