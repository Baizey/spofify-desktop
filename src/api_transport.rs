//! Identify transient transport failures before mapping to local, sanitized API errors.

use std::{
    error::Error,
    fmt, io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

use reqwest::header::{HeaderMap, RETRY_AFTER};
use ring::rand::{SecureRandom, SystemRandom};
use time::{OffsetDateTime, format_description::well_known::Rfc2822};

// Keep DNS failures distinct from TLS/configuration failures. The system
// resolver may not have a usable route or working name server while offline.
pub(crate) struct SystemResolver;

#[derive(Debug)]
struct LookupFailed;

impl fmt::Display for LookupFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("System name resolution failed")
    }
}
impl Error for LookupFailed {}

impl reqwest::dns::Resolve for SystemResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await
                .map_err(|_| LookupFailed)?
                .collect();
            if addresses.is_empty() {
                return Err(LookupFailed.into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

pub(crate) const BUSY_WAIT_BUDGET: Duration = Duration::from_secs(5);

/// Shared only by reads for one collection and scheduler owner. Store the
/// interval rather than adding an untrusted header to a finite Instant.
#[derive(Clone, Default)]
pub(crate) struct Cooldown(Arc<Mutex<Option<(Instant, Duration)>>>);

impl Cooldown {
    pub(crate) fn extend(&self, now: Instant, delay: Duration) {
        let mut current = self.0.lock().unwrap();
        if current.is_none_or(|(since, wait)| {
            delay > wait.saturating_sub(now.saturating_duration_since(since))
        }) {
            *current = Some((now, delay));
        }
    }

    pub(crate) fn remaining(&self, now: Instant) -> Duration {
        self.0
            .lock()
            .unwrap()
            .map_or(Duration::ZERO, |(since, wait)| {
                wait.saturating_sub(now.saturating_duration_since(since))
            })
    }
}

/// The backoff is a floor. A server hint can extend it, but never beyond the
/// caller's remaining budget. An unusable hint must not trigger an early retry.
pub(crate) fn busy_retry_delay(
    headers: &HeaderMap,
    attempt: usize,
    remaining: Duration,
) -> Option<Duration> {
    let mut jitter = [0];
    let _ = SystemRandom::new().fill(&mut jitter);
    busy_delay(
        headers,
        attempt,
        remaining,
        OffsetDateTime::now_utc(),
        jitter[0],
    )
}

fn busy_delay(
    headers: &HeaderMap,
    attempt: usize,
    remaining: Duration,
    now: OffsetDateTime,
    jitter_ms: u8,
) -> Option<Duration> {
    let backoff = Duration::from_millis(*[300, 750, 1500].get(attempt)?);
    let hint = retry_after(headers, now)?;
    let delay = backoff
        .max(hint)
        .checked_add(Duration::from_millis(jitter_ms.into()))?;
    (delay <= remaining).then_some(delay)
}

/// Parse the server floor independently of any one request's wait budget.
pub(crate) fn retry_after(headers: &HeaderMap, now: OffsetDateTime) -> Option<Duration> {
    let mut hints = headers.get_all(RETRY_AFTER).iter();
    Some(if let Some(value) = hints.next() {
        if hints.next().is_some() {
            return None;
        }
        let value = value.to_str().ok()?.trim_ascii();
        if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
            Duration::from_secs(value.parse().ok()?)
        } else {
            (OffsetDateTime::parse(value, &Rfc2822).ok()? - now)
                .try_into()
                .unwrap_or(Duration::ZERO)
        }
    } else {
        Duration::ZERO
    })
}

pub(crate) fn is_transient_status(status: u16) -> bool {
    // Rate limiting and permanent HTTP failures are not connectivity outages.
    matches!(status, 408 | 500 | 502..=504)
}

pub(crate) fn is_transient_error(error: &reqwest::Error) -> bool {
    if error.is_timeout() {
        return true;
    }
    // Read the typed cause only. TLS validation and malformed HTTP are not
    // transient, while a peer closing before a complete HTTP message can be.
    let mut cause = error.source();
    while let Some(source) = cause {
        if source.is::<LookupFailed>()
            || source
                .downcast_ref::<hyper::Error>()
                .is_some_and(hyper::Error::is_incomplete_message)
            || source.downcast_ref::<io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::NetworkDown
                        | io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::HostUnreachable
                        | io::ErrorKind::NotConnected
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::TimedOut
                )
            })
        {
            return true;
        }
        cause = source.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_retry_respects_server_hint_and_attempt_and_wait_budgets() {
        let now = OffsetDateTime::UNIX_EPOCH;
        let mut headers = HeaderMap::new();
        let delay = |headers: &HeaderMap, attempt, remaining| {
            busy_delay(headers, attempt, remaining, now, 24)
        };
        assert_eq!(
            delay(&headers, 0, BUSY_WAIT_BUDGET),
            Some(Duration::from_millis(324))
        );
        assert_eq!(
            delay(&headers, 1, BUSY_WAIT_BUDGET),
            Some(Duration::from_millis(774))
        );
        assert_eq!(
            delay(&headers, 2, BUSY_WAIT_BUDGET),
            Some(Duration::from_millis(1524))
        );
        assert_eq!(delay(&headers, 3, BUSY_WAIT_BUDGET), None);
        headers.insert(RETRY_AFTER, "1".parse().unwrap());
        assert_eq!(
            delay(&headers, 0, BUSY_WAIT_BUDGET),
            Some(Duration::from_millis(1024))
        );
        assert_eq!(delay(&headers, 0, Duration::from_secs(1)), None);
        headers.insert(
            RETRY_AFTER,
            "Thu, 01 Jan 1970 00:00:02 GMT".parse().unwrap(),
        );
        assert_eq!(
            delay(&headers, 0, BUSY_WAIT_BUDGET),
            Some(Duration::from_millis(2024))
        );
        assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(2)));
        headers.insert(RETRY_AFTER, "3600".parse().unwrap());
        assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(3600)));
        assert_eq!(delay(&headers, 0, BUSY_WAIT_BUDGET), None);
        for hint in ["60", "not-a-date", "1, 2", "18446744073709551616"] {
            headers.insert(RETRY_AFTER, hint.parse().unwrap());
            assert_eq!(delay(&headers, 0, BUSY_WAIT_BUDGET), None);
        }
        headers.insert(RETRY_AFTER, "1".parse().unwrap());
        headers.append(RETRY_AFTER, "2".parse().unwrap());
        assert_eq!(delay(&headers, 0, BUSY_WAIT_BUDGET), None);
    }
}
