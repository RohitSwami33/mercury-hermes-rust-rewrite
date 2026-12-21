//! Acceptance is evaluated locally, using the same rules after restart.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Requirement {
    pub owner: String,
    pub repo: String,
    pub pull: u64,
    pub context: String,
    pub app_id: Option<u64>,
}

impl Requirement {
    pub fn validate(&self) -> Result<()> {
        super::board::validate_name(&self.owner)?;
        ensure!(
            (1..=100).contains(&self.repo.len())
                && !matches!(self.repo.as_str(), "." | "..")
                && self
                    .repo
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')),
            "Invalid repository"
        );
        ensure!(
            self.pull != 0 && self.app_id != Some(0),
            "Use positive pull request and App ids"
        );
        ensure!(
            !self.context.trim().is_empty()
                && self.context.len() <= 256
                && !self.context.chars().any(char::is_control),
            "Invalid check context"
        );
        Ok(())
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "snake_case")]
pub(super) enum Source {
    CheckRun,
    CommitStatus,
}

#[derive(PartialEq, Eq, Serialize, Deserialize, Clone)]
pub(super) struct Observation {
    pub head: String,
    pub context: String,
    pub source: Source,
    pub app_id: Option<u64>,
    pub expected_app: Option<u64>,
    pub state: String,
    pub url: Option<String>,
    pub attributable: bool,
}

#[derive(PartialEq, Eq, Serialize, Deserialize, Clone)]
pub(super) struct Review {
    pub head: String,
    pub observations: Vec<Observation>,
    pub recovery: Option<String>,
}

#[cfg(any(test, feature = "github-checks"))]
pub(super) fn evaluate(
    requirement: &Requirement,
    head: String,
    mut observations: Vec<Observation>,
) -> Review {
    observations.retain(|entry| entry.context == requirement.context);
    let mut found = false;
    let mut missing_attribution = false;
    let mut all_green = true;
    for entry in &mut observations {
        // Status authors, including bot accounts, do not prove App identity.
        if entry.source == Source::CommitStatus {
            entry.app_id = None;
        }
        entry.expected_app = requirement.app_id;
        entry.attributable = requirement.app_id.is_none() || entry.app_id == requirement.app_id;
        if entry.head != head {
            continue;
        }
        if !entry.attributable {
            missing_attribution |= entry.app_id.is_none();
            continue;
        }
        found = true;
        all_green &= entry.state == "success";
    }
    let recovery = match (found, all_green, missing_attribution) {
        (true, true, _) => None,
        (true, false, _) => Some("Wait for a successful check on this PR head and verify again"),
        (false, _, true) => {
            Some("App attribution is unverifiable. Request a check run from the required App")
        }
        _ => Some("Request the required check on the current PR head and verify again"),
    };
    Review {
        head,
        observations,
        recovery: recovery.map(str::to_owned),
    }
}
