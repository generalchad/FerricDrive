//! Shared retry and throttling policy for Graph requests and upload chunks.

use crate::error::GraphError;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use std::time::Duration;

/// Maximum number of retries after the initial request.
pub(crate) const MAX_RETRIES: u32 = 3;
/// Base delay for exponential backoff (doubles each retry).
pub(crate) const RETRY_BASE_DELAY_SECS: u64 = 2;
/// Upper bound for any server-requested Retry-After delay.
pub(crate) const MAX_RETRY_AFTER_SECS: u64 = 3600;
/// Total server-requested wait one request (one chunk) may do in-process.
pub(crate) const MAX_THROTTLE_WAIT_SECS: u64 = 120;
/// Delay used for a 429 whose Retry-After is absent or invalid.
pub(crate) const DEFAULT_THROTTLE_DELAY_SECS: u64 = 30;

/// Parse a `Retry-After` header value into a bounded delay.
///
/// Supports delay-seconds and RFC 2822 HTTP dates. Fractional seconds are
/// rounded up so a retry is never sent earlier than the server asked.
pub(crate) fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        let secs = value
            .parse::<u64>()
            .unwrap_or(MAX_RETRY_AFTER_SECS)
            .min(MAX_RETRY_AFTER_SECS);
        return Some(Duration::from_secs(secs));
    }
    let target = DateTime::parse_from_rfc2822(value)
        .ok()?
        .with_timezone(&Utc);
    let delta = target - now;
    if delta <= ChronoDuration::zero() {
        return Some(Duration::ZERO);
    }
    let mut secs = delta.num_seconds();
    if delta > ChronoDuration::seconds(secs) {
        secs += 1;
    }
    let secs = (secs.max(0) as u64).min(MAX_RETRY_AFTER_SECS);
    Some(Duration::from_secs(secs))
}

/// Read a valid `Retry-After` header, if present.
pub(crate) fn retry_after_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_retry_after(v, Utc::now()))
}

/// Delay for a 429 response, falling back to the default when the header is
/// absent or invalid.
pub(crate) fn throttled_delay_from_headers(headers: &reqwest::header::HeaderMap) -> Duration {
    retry_after_from_headers(headers).unwrap_or(Duration::from_secs(DEFAULT_THROTTLE_DELAY_SECS))
}

/// Retry accounting shared by throttled and transient failures.
#[derive(Debug, Default)]
pub(crate) struct RetryBudget {
    failures: u32,
    throttle_wait: Duration,
}

impl RetryBudget {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Account for a throttled response.
    ///
    /// Returns the delay to sleep, or `RateLimited` immediately when retries
    /// are used up or the requested delay would exceed the total wait budget.
    /// A shortened delay is never substituted, because that would retry early.
    pub(crate) fn throttled(&mut self, delay: Duration) -> Result<Duration, GraphError> {
        let max_wait = Duration::from_secs(MAX_THROTTLE_WAIT_SECS);
        if self.failures >= MAX_RETRIES || self.throttle_wait.saturating_add(delay) > max_wait {
            return Err(GraphError::RateLimited {
                retry_after_secs: delay.as_secs(),
            });
        }
        self.failures += 1;
        self.throttle_wait = self.throttle_wait.saturating_add(delay);
        Ok(delay)
    }

    /// Account for a transient server or network failure using exponential
    /// backoff. Returns `None` once the shared retry count is exhausted.
    pub(crate) fn transient(&mut self) -> Option<Duration> {
        if self.failures >= MAX_RETRIES {
            return None;
        }
        self.failures += 1;
        let delay = RETRY_BASE_DELAY_SECS * 2u64.pow(self.failures - 1);
        Some(Duration::from_secs(delay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }

    #[test]
    fn parses_delay_seconds() {
        assert_eq!(parse_retry_after("0", at(0)), Some(Duration::ZERO));
        assert_eq!(
            parse_retry_after("120", at(0)),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_retry_after("3600", at(0)),
            Some(Duration::from_secs(3600))
        );
    }

    #[test]
    fn parses_future_and_past_http_dates() {
        let now = at(1_700_000_000);
        let future = (now + ChronoDuration::seconds(90)).to_rfc2822();
        assert_eq!(
            parse_retry_after(&future, now),
            Some(Duration::from_secs(90))
        );
        let past = (now - ChronoDuration::seconds(60)).to_rfc2822();
        assert_eq!(parse_retry_after(&past, now), Some(Duration::ZERO));
        let now = Utc.with_ymd_and_hms(1994, 11, 6, 8, 47, 37).unwrap();
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now),
            Some(Duration::from_secs(120))
        );
    }

    #[test]
    fn http_date_rounds_fractional_remainders_up() {
        let now = at(1_700_000_000).with_nanosecond(500_000_000).unwrap();
        let target = (now + ChronoDuration::milliseconds(500)).to_rfc2822();
        assert_eq!(
            parse_retry_after(&target, now),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse_retry_after("", at(0)), None);
        assert_eq!(parse_retry_after("soon", at(0)), None);
        assert_eq!(parse_retry_after("-5", at(0)), None);
        assert_eq!(parse_retry_after("1.5", at(0)), None);
    }

    #[test]
    fn clamps_oversized_delays() {
        assert_eq!(
            parse_retry_after("3601", at(0)),
            Some(Duration::from_secs(MAX_RETRY_AFTER_SECS))
        );
        assert_eq!(
            parse_retry_after("999999999999999999999999999999", at(0)),
            Some(Duration::from_secs(MAX_RETRY_AFTER_SECS))
        );
    }

    #[test]
    fn budget_exhausts_by_retry_count() {
        let mut budget = RetryBudget::new();
        assert_eq!(budget.throttled(Duration::ZERO).unwrap(), Duration::ZERO);
        assert_eq!(budget.throttled(Duration::ZERO).unwrap(), Duration::ZERO);
        assert_eq!(budget.throttled(Duration::ZERO).unwrap(), Duration::ZERO);
        assert!(matches!(
            budget.throttled(Duration::ZERO),
            Err(GraphError::RateLimited {
                retry_after_secs: 0
            })
        ));

        let mut transient = RetryBudget::new();
        assert_eq!(transient.transient(), Some(Duration::from_secs(2)));
        assert_eq!(transient.transient(), Some(Duration::from_secs(4)));
        assert_eq!(transient.transient(), Some(Duration::from_secs(8)));
        assert_eq!(transient.transient(), None);
    }

    #[test]
    fn budget_exhausts_by_total_throttle_wait() {
        let mut budget = RetryBudget::new();
        assert_eq!(
            budget.throttled(Duration::from_secs(60)).unwrap(),
            Duration::from_secs(60)
        );
        assert_eq!(
            budget.throttled(Duration::from_secs(60)).unwrap(),
            Duration::from_secs(60)
        );
        assert!(matches!(
            budget.throttled(Duration::from_secs(1)),
            Err(GraphError::RateLimited {
                retry_after_secs: 1
            })
        ));

        let mut immediate = RetryBudget::new();
        assert!(matches!(
            immediate.throttled(Duration::from_secs(3600)),
            Err(GraphError::RateLimited {
                retry_after_secs: 3600
            })
        ));
    }
}
