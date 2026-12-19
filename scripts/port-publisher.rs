//! Validate one complete port group on the trusted base. Never load the proposed code.
use std::{
    collections::BTreeSet,
    env, fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

fn check(ok: bool, why: &str) {
    if !ok {
        eprintln!("Invalid port group: {why}");
        std::process::exit(1)
    }
}
fn field(name: &str) -> String {
    env::var(name).expect("missing publisher field")
}
fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
fn allowed(path: &str) -> bool {
    let permitted =
        (path.starts_with("crates/") && path.ends_with(".rs") && !path.ends_with("/build.rs"))
            || (path.starts_with("docs/") && path.ends_with(".md"))
            || matches!(
                path,
                "crates/desktop/assets/zh.json" | "tools/pitlord/complexity-ratchet.json"
            );
    permitted
        && path.len() <= 220
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}
fn subject_ok(s: &str) -> bool {
    (8..=100).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" -_.,()".contains(&b))
}
fn group(s: &str, issues: bool) -> bool {
    let mut seen = BTreeSet::new();
    s.split(',').all(|v| {
        seen.insert(v)
            && seen.len() <= 100
            && if issues {
                v.len() <= 9
                    && !v.starts_with('0')
                    && !v.is_empty()
                    && v.bytes().all(|b| b.is_ascii_digit())
            } else {
                hex(v, 40)
            }
    })
}
fn run(command: &mut Command, data: &[u8]) -> Vec<u8> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start validator tool");
    let mut input = child.stdin.take().unwrap();
    let out = std::thread::scope(|scope| {
        scope.spawn(move || input.write_all(data).expect("write validator input"));
        child.wait_with_output().expect("wait for validator")
    });
    check(out.status.success(), "tool failed or patch did not apply");
    out.stdout
}
fn git(args: &[&str]) -> String {
    String::from_utf8(run(Command::new("git").args(args), &[]))
        .expect("non-UTF8 Git output")
        .trim_end_matches('\n')
        .to_owned()
}
fn safe_diff(raw: &str) -> bool {
    let mut any_rust = false;
    let mut rows = raw.split_terminator('\0');
    let mut count = 0;
    while let Some(row) = rows.next() {
        let Some(path) = rows.next() else {
            return false;
        };
        let cols: Vec<_> = row.split_whitespace().collect();
        if !matches!(
            cols.as_slice(),
            [":000000", "100644", _, _, "A"] | [":100644", "100644", _, _, "M"]
        ) || !allowed(path)
        {
            return false;
        }
        any_rust |= path.ends_with(".rs");
        count += 1;
    }
    any_rust && count <= 80
}
fn make_commit(tree: &str, base: &str, subject: &str) -> String {
    // The parent timestamp makes a retry after a successful push reproducible.
    let date = git(&["show", "-s", "--format=%cI", "HEAD"]);
    let mut cmd = Command::new("git");
    for role in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{role}_NAME"), "github-actions[bot]")
            .env(
                format!("GIT_{role}_EMAIL"),
                "41898282+github-actions[bot]@users.noreply.github.com",
            )
            .env(format!("GIT_{role}_DATE"), &date);
    }
    let sha = run(
        cmd.args(["commit-tree", tree, "-p", base, "-m", subject]),
        &[],
    );
    String::from_utf8(sha).unwrap().trim().to_owned()
}
fn provenance(upstream: &str, issues: &str, digest: &str) -> String {
    let repo = include_str!("upstream-brief.sh")
        .lines()
        .find_map(|line| line.strip_prefix("repo=https://github.com/"))
        .expect("upstream repository");
    let mut body = String::from("## Upstream changes\n\n");
    for sha in upstream.split(',').collect::<BTreeSet<_>>() {
        body.push_str(&format!("- https://github.com/{repo}/commit/{sha}\n"))
    }
    for issue in issues
        .split(',')
        .filter(|v| !v.is_empty())
        .collect::<BTreeSet<_>>()
    {
        body.push_str(&format!("\nRefs #{issue}\n"))
    }
    body.push_str(&format!("\n## Verification\n\nThe publisher checked the paths, modes, patch digest and resulting Git tree. It does not run submitted code.\n\nPatch SHA-256 `{digest}`\n"));
    body
}

fn matches_receipt(expected: &str, actual: &str) -> bool {
    // GitHub may normalize line endings. Never edit a PR to make a retry match.
    expected.lines().eq(actual.lines())
}

fn main() {
    if env::args().nth(1).as_deref() == Some("verify-receipt") {
        let dir = PathBuf::from(field("RUNNER_TEMP"));
        let expected = fs::read_to_string(dir.join("port-body")).expect("missing expected body");
        let actual = fs::read_to_string(dir.join("port-receipt")).expect("missing PR body");
        check(matches_receipt(&expected, &actual),
            "PR provenance mismatch (upstream commits, issue references, digest or body). Existing PR left unchanged");
        return;
    }
    let base = field("BASE");
    let tree = field("TREE");
    let digest = field("DIGEST");
    let title = field("SUBJECT");
    let upstream = field("UPSTREAM");
    let issues = field("ISSUES");
    check(
        hex(&base, 40) && base == git(&["rev-parse", "HEAD"]) && hex(&tree, 40),
        "base or tree",
    );
    check(hex(&digest, 64) && subject_ok(&title), "digest or subject");
    check(
        group(&upstream, false) && (issues.is_empty() || group(&issues, true)),
        "upstream IDs or issue references",
    );
    let encoded = field("PATCH_B64");
    check(encoded.len() <= 54616, "encoded patch too large");
    let patch = run(Command::new("base64").arg("--decode"), encoded.as_bytes());
    check(
        !patch.is_empty()
            && patch.len() <= 40960
            && std::str::from_utf8(&patch)
                .is_ok_and(|s| !s.lines().any(|line| line == "GIT binary patch"))
            && !patch.contains(&0),
        "patch size or encoding",
    );
    let hash = run(&mut Command::new("sha256sum"), &patch);
    check(hash.starts_with(digest.as_bytes()), "patch digest mismatch");
    run(
        Command::new("git").args(["apply", "--cached", "--whitespace=error-all", "-"]),
        &patch,
    );
    check(
        safe_diff(&git(&[
            "diff",
            "--cached",
            "--raw",
            "-z",
            "--no-renames",
            "HEAD",
        ])),
        "paths or modes",
    );
    check(git(&["write-tree"]) == tree, "tree mismatch");
    let body = provenance(&upstream, &issues, &digest);
    let commit = make_commit(&tree, &base, &title);
    check(hex(&commit, 40), "commit ID");
    let dir = PathBuf::from(field("RUNNER_TEMP"));
    for (file, data) in [
        ("port-title", title),
        ("port-body", body),
        ("port-commit", commit),
    ] {
        fs::write(dir.join(file), data).expect("write validated output")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching_retry_accepts_the_same_group_in_any_order() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let digest = "c".repeat(64);
        let actual = provenance(&format!("{a},{b}"), "657,658", &digest);
        let repeat = provenance(&format!("{b},{a}"), "658,657", &digest);
        assert!(matches_receipt(&actual, &actual));
        assert!(matches_receipt(&repeat, &actual.replace('\n', "\r\n")));
    }
    #[test]
    fn same_patch_cannot_claim_other_commits_or_issues() {
        let sha = "a".repeat(40);
        let digest = "c".repeat(64);
        let existing = provenance(&sha, "657", &digest);
        for requested in [
            provenance(&"b".repeat(40), "657", &digest),
            provenance(&sha, "658", &digest),
            provenance(&sha, "", &digest),
            provenance(&sha, "657", &"d".repeat(64)),
        ] {
            assert!(!matches_receipt(&requested, &existing));
        }
    }
    #[test]
    fn batches_keep_multiple_upstream_commits() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        assert!(group(&format!("{a},{b}"), false));
        assert!(!group(&format!("{a},{a}"), false));
        assert!(group("657,659", true));
        assert!(!group("1,0", true));
        assert!(!group("1,2\n3", true));
        assert!(!group("", false));
    }
    #[test]
    fn only_regular_files_and_a_rust_change() {
        let row = ":100644 100644 1111111 2222222 M\0crates/desktop/src/ui.rs\0";
        assert!(safe_diff(&format!(
            "{row}:000000 100644 0000000 1111111 A\0docs/chat.md\0"
        )));
        for mode in ["100755", "120000", "160000", "000000"] {
            assert!(!safe_diff(&row.replace("100644", mode)))
        }
        assert!(!safe_diff(&row.replace(" M", " D")));
        assert!(!safe_diff(
            &row.replace("crates/desktop/src/ui.rs", "docs/chat.md")
        ));
    }
    #[test]
    fn reject_out_of_scope_paths() {
        for path in [
            ".github/workflows/build.yml",
            "crates/../outside.rs",
            "crates/a/build.rs",
            "crates/.git/config.rs",
            "crates/x\n.rs",
            "crates/lib/Cargo.toml",
            "scripts/port-publisher.rs",
            "crates/x//bad.rs",
        ] {
            assert!(!allowed(path))
        }
    }
    #[test]
    fn reject_markup_and_command_lines() {
        assert!(subject_ok("Fix desktop scrolling and reply focus"));
        for title in [
            "Fix @everyone",
            "Fix\ncommand",
            "Fix `run`",
            "Fix $(whoami)",
            "-option flag",
        ] {
            assert!(!subject_ok(title))
        }
    }
}
