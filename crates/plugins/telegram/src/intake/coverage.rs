//! Telegram retains a bounded suffix of inbound updates. Keep evidence of a
//! successful poll separate from the message cursor: an idle bot still polls.
use mercury_gateway_core::messaging::{Advance, GatewayError, Ingress, runtime::now};
use serde::{Deserialize, Serialize};

const STREAM: &str = "telegram-poll-coverage";
const RETENTION_MS: i64 = 24 * 60 * 60 * 1_000;
const SAVE_INTERVAL_MS: i64 = 60_000;

#[derive(Serialize, Deserialize)]
struct Evidence {
    // A confirmed switch to webhooks ends the polling interval.
    polled_at_ms: Option<i64>,
}

pub(super) struct Coverage {
    previous: Option<String>,
    saved: Option<i64>,
}

impl Coverage {
    pub(super) async fn load(ingress: &Ingress) -> Result<Self, GatewayError> {
        let previous = ingress.checkpoint(STREAM.into()).await?;
        let saved = previous
            .as_deref()
            .map(serde_json::from_str::<Evidence>)
            .transpose()
            .map_err(|_| GatewayError::Invalid)?
            .and_then(|record| record.polled_at_ms);
        let coverage = Self { previous, saved };
        // Report the unverified interval before the transport becomes ready.
        coverage.check(ingress, now())?;
        Ok(coverage)
    }

    fn expired(&self, at: i64) -> bool {
        self.saved
            .is_some_and(|last| at.saturating_sub(last) >= RETENTION_MS)
    }

    fn check(&self, ingress: &Ingress, at: i64) -> Result<(), GatewayError> {
        if self.expired(at) {
            ingress.report_gap()?;
        }
        Ok(())
    }

    fn needs_save(&self, polled_at_ms: Option<i64>) -> bool {
        match (self.saved, polled_at_ms) {
            (Some(last), Some(at)) => !(0..SAVE_INTERVAL_MS).contains(&at.saturating_sub(last)),
            _ => self.saved != polled_at_ms,
        }
    }

    pub(super) async fn commit(
        &mut self,
        ingress: &Ingress,
        polled_at_ms: Option<i64>,
    ) -> Result<(), GatewayError> {
        if !self.needs_save(polled_at_ms) {
            return Ok(());
        }
        // A long backoff can outlast retention without a process restart.
        self.check(ingress, polled_at_ms.unwrap_or_else(now))?;
        let checkpoint =
            serde_json::to_string(&Evidence { polled_at_ms }).map_err(|_| GatewayError::Invalid)?;
        let advance = Advance {
            stream: STREAM.into(),
            previous: self.previous.clone(),
            checkpoint: checkpoint.clone(),
        };
        ingress.submit(Vec::new(), Some(advance)).await?;
        self.previous = Some(checkpoint);
        self.saved = polled_at_ms;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_verified_poll_interval_can_expire() {
        let fresh = Coverage {
            previous: None,
            saved: None,
        };
        assert!(!fresh.expired(i64::MAX));
        assert!(!fresh.needs_save(None));
        assert!(fresh.needs_save(Some(42)));
        let polling = Coverage {
            previous: None,
            saved: Some(42),
        };
        assert!(polling.needs_save(None));
        assert!(polling.needs_save(Some(41)));
        assert!(!polling.needs_save(Some(42)));
        assert!(!polling.needs_save(Some(60_041)));
        assert!(polling.needs_save(Some(60_042)));
        assert!(!polling.expired(42 + 86_399_999));
        assert!(polling.expired(42 + 86_400_000));
        assert!(polling.expired(42 + 86_400_001));
    }
}
