//! Resolve deadlines from one response. Only the resulting monotonic deadline
//! travels with the failure to the route cooldown.
use super::{FailureKind, ProviderFailure, Value};
use chrono::{DateTime, Utc};
use reqwest::header::HeaderMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default)]
pub(super) struct Hints {
    retry: Option<Instant>,
    reset: Option<Instant>,
}

#[derive(Clone, Copy)]
struct Clock {
    wall: DateTime<Utc>,
    now: Instant,
}

impl Clock {
    fn read() -> Self {
        Self {
            wall: Utc::now(),
            now: Instant::now(),
        }
    }

    fn after(self, delay: Duration) -> Option<Instant> {
        self.now
            .checked_add(delay)
            .filter(|deadline| *deadline > self.now)
    }

    fn relative(self, value: &str) -> Option<Instant> {
        let seconds = value.trim().parse::<f64>().ok()?;
        // Never turn a contemporary Unix timestamp into decades of cooldown.
        if seconds >= 1_000_000_000.0 {
            return None;
        }
        self.after(Duration::try_from_secs_f64(seconds).ok()?)
    }

    fn absolute(self, value: &str) -> Option<Instant> {
        let value = value.trim();
        let at = if let Ok(epoch) = value.parse::<i64>() {
            match value.len() {
                10 => DateTime::from_timestamp(epoch, 0)?,
                13 => DateTime::from_timestamp_millis(epoch)?,
                _ => return None,
            }
        } else {
            DateTime::parse_from_rfc3339(value).ok()?.to_utc()
        };
        self.after((at - self.wall).to_std().ok()?)
    }

    fn retry(self, value: &str) -> Option<Instant> {
        self.relative(value).or_else(|| {
            let at = DateTime::parse_from_rfc2822(value.trim()).ok()?.to_utc();
            self.after((at - self.wall).to_std().ok()?)
        })
    }

    fn headers(self, headers: &HeaderMap) -> Hints {
        let get = |key: &str| headers.get(key)?.to_str().ok();
        let retry = get("retry-after").and_then(|value| self.retry(value));
        let reset = get("x-ratelimit-reset")
            .and_then(|value| self.absolute(value))
            .or_else(|| get("ratelimit-reset").and_then(|value| self.relative(value)))
            .or_else(|| get("x-ratelimit-reset-after").and_then(|value| self.relative(value)));
        Hints { retry, reset }
    }

    fn body(self, value: &Value) -> Option<Instant> {
        [&value["error"], value].into_iter().find_map(|part| {
            let field = |key: &str| match &part[key] {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            };
            ["resets_at", "reset_at"]
                .into_iter()
                .find_map(|name| self.absolute(&field(name)?))
                .or_else(|| {
                    ["resets_in_seconds", "reset_after", "retry_after"]
                        .into_iter()
                        .find_map(|name| self.relative(&field(name)?))
                })
        })
    }
}

impl Hints {
    pub(super) fn from_headers(headers: &HeaderMap) -> Self {
        Clock::read().headers(headers)
    }

    pub(super) fn with_body(self, value: &Value) -> Self {
        self.with_body_at(value, Clock::read())
    }

    fn with_body_at(mut self, value: &Value, clock: Clock) -> Self {
        self.reset = self
            .reset
            .filter(|deadline| *deadline > clock.now)
            .or_else(|| clock.body(value));
        self
    }
}

impl ProviderFailure {
    pub(super) fn set_retry_after(&mut self, hints: Hints) {
        self.set_retry_after_at(hints, Instant::now());
    }

    fn set_retry_after_at(&mut self, hints: Hints, now: Instant) {
        let live = |deadline: &Instant| *deadline > now;
        self.retry_until = match self.kind {
            FailureKind::RateLimit | FailureKind::Quota => hints
                .retry
                .filter(live)
                .or_else(|| self.retry_until.filter(live))
                .or_else(|| hints.reset.filter(live)),
            FailureKind::Transient => hints.retry.filter(live),
            _ => None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn clock() -> Clock {
        Clock {
            wall: DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
            now: Instant::now(),
        }
    }

    #[test]
    fn absolute_and_relative_resets_use_the_response_clock() {
        let time = clock();
        let expected = Some(time.now + Duration::from_secs(42));
        for absolute in ["1800000042", "1800000042000", "2027-01-15T08:00:42Z"] {
            assert_eq!(time.absolute(absolute), expected);
            assert_eq!(time.relative(absolute), None);
        }
        assert_eq!(time.retry("Fri, 15 Jan 2027 08:00:42 GMT"), expected);
        assert_eq!(time.retry("42"), expected);
        assert_eq!(
            time.relative("0.125"),
            Some(time.now + Duration::from_millis(125))
        );
        for invalid in [
            "0",
            "-1",
            "NaN",
            "inf",
            "no",
            "1000000000",
            "1800000000",
            "1800000000000",
        ] {
            assert_eq!(time.relative(invalid), None);
        }
        for stale in ["0", "42", "1800000000", "1799999999", "1799999999999", "no"] {
            assert_eq!(time.absolute(stale), None);
        }
        for value in [
            json!({"error":{"resets_at":1800000042}}),
            json!({"reset_at":"1800000042000"}),
            json!({"error":{"resets_at":1800000000,"resets_in_seconds":42}}),
            json!({"reset_after":"42"}),
            json!({"error":{"retry_after":42}}),
        ] {
            assert_eq!(time.body(&value), expected);
        }
        assert_eq!(
            time.body(&json!({"reset_after":1800000042,"reset_at":42})),
            None
        );
    }

    #[test]
    fn stale_or_malformed_retry_after_yields_to_a_reset_on_the_same_response() {
        let time = clock();
        for (key, value) in [
            ("x-ratelimit-reset", "1800000042"),
            ("ratelimit-reset", "42"),
            ("x-ratelimit-reset-after", "42"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(key, value.parse().unwrap());
            for retry in ["0", "bad", "Fri, 15 Jan 2027 07:59:59 GMT", "15"] {
                headers.insert("retry-after", retry.parse().unwrap());
                let mut failure = ProviderFailure::new(FailureKind::RateLimit, "limit");
                failure.set_retry_after(time.headers(&headers));
                let delay = if retry == "15" { 15 } else { 42 };
                assert_eq!(
                    failure.retry_until,
                    Some(time.now + Duration::from_secs(delay))
                );
            }
        }
        let mut fresh = ProviderFailure::new(FailureKind::RateLimit, "next");
        fresh.set_retry_after(time.headers(&HeaderMap::new()));
        assert_eq!(fresh.retry_until, None);
        let mut transient = ProviderFailure::new(FailureKind::Transient, "interrupted");
        transient.set_retry_after(Hints::default().with_body(&json!({"reset_after":60})));
        assert_eq!(transient.retry_until, None);
    }

    #[test]
    fn header_resets_win_only_while_their_deadline_is_in_the_future() {
        let time = clock();
        let body = json!({"reset_after":42});
        let next = time.now + Duration::from_secs(42);
        for deadline in [time.now - Duration::from_nanos(1), time.now] {
            let hints = Hints { reset: Some(deadline), ..Default::default() };
            assert_eq!(hints.with_body_at(&body, time).reset, Some(next));
            assert_eq!(hints.with_body_at(&json!({}), time).reset, None);
        }
        let future = time.now + Duration::from_nanos(1);
        let hints = Hints { reset: Some(future), ..Default::default() };
        assert_eq!(hints.with_body_at(&body, time).reset, Some(future));
    }

    #[test]
    fn expired_deadlines_never_hide_a_later_rate_limit_reset() {
        let now = Instant::now();
        let future = now + Duration::from_secs(42);
        for stale in [now - Duration::from_nanos(1), now] {
            let hints = Hints { retry: Some(stale), reset: Some(future) };
            let mut limited = ProviderFailure::new(FailureKind::RateLimit, "limit");
            limited.retry_until = Some(stale);
            limited.set_retry_after_at(hints, now);
            assert_eq!(limited.retry_until, Some(future));
            limited.set_retry_after_at(Hints { retry: Some(stale), reset: Some(stale) }, now);
            assert_eq!(limited.retry_until, Some(future));

            let mut transient = ProviderFailure::new(FailureKind::Transient, "retry");
            transient.set_retry_after_at(hints, now);
            assert_eq!(transient.retry_until, None);
            let mut quota = ProviderFailure::new(FailureKind::Quota, "quota");
            quota.set_retry_after_at(Hints { retry: None, reset: Some(stale) }, now);
            assert_eq!(quota.retry_until, None);
        }
    }

    #[test]
    fn a_stream_deadline_survives_missing_headers_but_yields_to_retry_after() {
        let now = Instant::now();
        let mut failure = ProviderFailure::new(FailureKind::Quota, "exhausted");
        let stale = Hints {
            retry: Some(now),
            reset: Some(now),
        };
        failure.set_retry_after(stale.with_body(&json!({"error":{"resets_in_seconds":60}})));
        let body = failure.retry_until.unwrap();
        assert!(body >= now + Duration::from_secs(60));
        failure.set_retry_after(Hints::default());
        assert_eq!(failure.retry_until, Some(body));
        let short = now + Duration::from_secs(20);
        failure.set_retry_after(Hints {
            retry: Some(short),
            reset: None,
        });
        assert_eq!(failure.retry_until, Some(short));
        let mut other = ProviderFailure::new(FailureKind::Rejection, "invalid");
        other.set_retry_after(Hints {
            retry: Some(short),
            reset: Some(body),
        });
        assert_eq!(other.retry_until, None);
    }
}
