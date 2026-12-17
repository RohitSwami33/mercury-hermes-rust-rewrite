//! Optional, explicit lookup for a public pull request. The local board
//! transaction never spans an HTTP request.
use super::evidence::{Observation, Requirement, Review, Source, evaluate};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;

pub(super) fn read_json(response: impl std::io::Read) -> Result<Value> {
    use std::io::Read;
    let mut data = Vec::new();
    const LIMIT: u64 = 2 * 1024 * 1024;
    response.take(LIMIT + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= LIMIT, "Check response too large");
    Ok(serde_json::from_slice(&data)?)
}

#[derive(Deserialize)]
struct CheckPage {
    total_count: usize,
    check_runs: Vec<CheckRun>,
}
#[derive(Deserialize)]
struct App {
    id: u64,
}
#[derive(Deserialize)]
struct CheckRun {
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    app: Option<App>,
    html_url: Option<String>,
    details_url: Option<String>,
}
#[derive(Deserialize)]
struct StatusPage {
    sha: String,
    total_count: usize,
    statuses: Vec<Status>,
}
#[derive(Deserialize)]
struct Status {
    context: String,
    state: String,
    target_url: Option<String>,
    url: Option<String>,
}

fn run_evidence(run: CheckRun) -> Observation {
    let state = if run.status == "completed" {
        run.conclusion.unwrap_or_else(|| "unknown".into())
    } else {
        "pending".into()
    };
    Observation {
        head: run.head_sha,
        context: run.name,
        source: Source::CheckRun,
        app_id: run.app.map(|app| app.id),
        expected_app: None,
        state,
        url: run.html_url.or(run.details_url),
        attributable: false,
    }
}

fn status_evidence(status: Status, head: &str) -> Observation {
    Observation {
        head: head.to_owned(),
        context: status.context,
        source: Source::CommitStatus,
        app_id: None,
        expected_app: None,
        state: status.state,
        url: status.target_url.or(status.url),
        attributable: false,
    }
}

pub(super) fn fetch(
    requirement: &Requirement,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<Review> {
    requirement.validate()?;
    let repo = format!("{}/{}", requirement.owner, requirement.repo);
    let pull = format!("{repo}/pulls/{}", requirement.pull);
    let data = get(&pull)?;
    let head = data["head"]["sha"].as_str().context("Missing PR head")?;
    ensure!(
        head.len() == 40 && head.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid PR head"
    );
    let checks: CheckPage = serde_json::from_value(get(&format!(
        "{repo}/commits/{head}/check-runs?filter=latest&per_page=100"
    ))?)?;
    let statuses: StatusPage =
        serde_json::from_value(get(&format!("{repo}/commits/{head}/status?per_page=100"))?)?;
    ensure!(
        get(&pull)?["head"]["sha"] == head,
        "The PR head changed during verification"
    );
    let complete = checks.total_count == checks.check_runs.len()
        && statuses.total_count == statuses.statuses.len();
    let mut observations: Vec<_> = checks.check_runs.into_iter().map(run_evidence).collect();
    observations.extend(
        statuses
            .statuses
            .into_iter()
            .map(|s| status_evidence(s, &statuses.sha)),
    );
    let mut review = evaluate(requirement, head.to_owned(), observations);
    if !complete || statuses.sha != head {
        review.recovery =
            Some("Check data is incomplete or stale. Refresh the PR and verify again".into());
    }
    ensure!(
        serde_json::to_vec(&review)?.len() <= 16 * 1024,
        "Evidence exceeds the per-card limit"
    );
    Ok(review)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn response_size_is_checked_even_after_a_complete_json_value() {
        let mut data = b"{}".to_vec();
        data.resize(2_097_152, b' ');
        assert_eq!(read_json(data.as_slice()).unwrap(), json!({}));
        data.push(b' ');
        assert!(read_json(data.as_slice()).is_err());
    }

    fn spec() -> Requirement {
        Requirement {
            owner: "acme".into(),
            repo: "app.v2".into(),
            pull: 7,
            context: "build".into(),
            app_id: Some(17),
        }
    }

    fn run() -> Value {
        json!({"name":"build","status":"completed","conclusion":"success","head_sha":HEAD,
            "app":{"id":17},"details_url":"https://example.org/check"})
    }

    fn legacy() -> Value {
        json!({"sha":HEAD,"total_count":1,"statuses":[{"context":"build","state":"success",
            "target_url":"https://example.org/status","creator":{"id":17},"app":{"id":17}}]})
    }

    fn check(
        requirement: &Requirement,
        runs: Value,
        statuses: Value,
        last: &str,
    ) -> Result<Review> {
        let answers = [
            json!({"head":{"sha":HEAD}}),
            runs,
            statuses,
            json!({"head":{"sha":last}}),
        ];
        let paths = [
            "acme/app.v2/pulls/7".to_owned(),
            format!("acme/app.v2/commits/{HEAD}/check-runs?filter=latest&per_page=100"),
            format!("acme/app.v2/commits/{HEAD}/status?per_page=100"),
            "acme/app.v2/pulls/7".to_owned(),
        ];
        let mut calls = paths.into_iter().zip(answers);
        let result = fetch(requirement, |path| {
            let (expected, answer) = calls.next().unwrap();
            assert_eq!(path, expected);
            Ok(answer)
        });
        assert!(calls.next().is_none());
        result
    }

    fn runs(run: Value) -> Value {
        json!({"total_count":1,"check_runs":[run]})
    }

    #[test]
    fn check_runs_must_belong_to_the_required_app_and_current_head() {
        let report = check(&spec(), runs(run()), legacy(), HEAD).unwrap();
        assert!(report.recovery.is_none());
        assert_eq!(report.head, HEAD);
        assert_eq!(report.observations.len(), 2);
        let proof = &report.observations[0];
        assert!(proof.attributable);
        assert_eq!(proof.app_id, Some(17));
        assert_eq!(proof.url.as_deref(), Some("https://example.org/check"));
        for (key, value) in [
            ("name", json!("lint")),
            ("app", json!({"id":16})),
            ("app", Value::Null),
            ("head_sha", json!(OLD)),
            ("status", json!("in_progress")),
            ("conclusion", json!("failure")),
            ("conclusion", Value::Null),
        ] {
            let mut mismatch = run();
            mismatch[key] = value;
            let review = check(&spec(), runs(mismatch), legacy(), HEAD).unwrap();
            assert!(review.recovery.is_some(), "{key}");
        }
        let mut failed = run();
        failed["conclusion"] = json!("failure");
        let conflicting = json!({"total_count":2,"check_runs":[run(),failed]});
        assert!(
            check(&spec(), conflicting, legacy(), HEAD)
                .unwrap()
                .recovery
                .unwrap()
                .contains("Wait for a successful check")
        );
    }

    #[test]
    fn legacy_evidence_retains_context_and_source_without_inferring_an_app() {
        let empty = json!({"total_count":0,"check_runs":[]});
        let report = check(&spec(), empty.clone(), legacy(), HEAD).unwrap();
        assert!(report.recovery.unwrap().contains("unverifiable"));
        let evidence = &report.observations[0];
        assert_eq!(evidence.app_id, None);
        assert!(!evidence.attributable);
        assert_eq!(evidence.context, "build");
        assert_eq!(evidence.state, "success");
        assert_eq!(evidence.head, HEAD);
        assert_eq!(evidence.expected_app, Some(17));
        assert_eq!(evidence.url.as_deref(), Some("https://example.org/status"));
        let unpinned = Requirement {
            app_id: None,
            ..spec()
        };
        assert!(
            check(&unpinned, empty.clone(), legacy(), HEAD)
                .unwrap()
                .recovery
                .is_none()
        );
        let mut old = legacy();
        old["sha"] = json!(OLD);
        assert!(
            check(&unpinned, empty.clone(), old, HEAD)
                .unwrap()
                .recovery
                .is_some()
        );
        let other =
            json!({"sha":HEAD,"total_count":1,"statuses":[{"context":"other","state":"success"}]});
        assert!(
            check(&unpinned, empty, other, HEAD)
                .unwrap()
                .observations
                .is_empty()
        );
    }

    #[test]
    fn truncated_data_or_a_moved_head_never_satisfy_a_requirement() {
        assert!(check(&spec(), runs(run()), legacy(), OLD).is_err());
        let mut partial = runs(run());
        partial["total_count"] = json!(101);
        assert!(
            check(&spec(), partial, legacy(), HEAD)
                .unwrap()
                .recovery
                .is_some()
        );
        let mut statuses = legacy();
        statuses["total_count"] = json!(101);
        assert!(
            check(&spec(), runs(run()), statuses, HEAD)
                .unwrap()
                .recovery
                .is_some()
        );
        let mut stale = legacy();
        stale["sha"] = json!(OLD);
        assert!(
            check(&spec(), runs(run()), stale, HEAD)
                .unwrap()
                .recovery
                .is_some()
        );
        for sha in ["", "ff", "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"] {
            assert!(fetch(&spec(), |_| Ok(json!({"head":{"sha":sha}}))).is_err());
        }
        let mut large = run();
        large["html_url"] = json!("x".repeat(65_536));
        assert!(check(&spec(), runs(large), legacy(), HEAD).is_err());
    }
}
