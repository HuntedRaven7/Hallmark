//! Retry policy with exponential backoff and random jitter.

use std::time::Duration;

use super::rate_limit::BackoffReason;

/// Classification of a transient failure eligible for retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryKind {
    /// HTTP 429 (or a secondary rate limit reported with 403 by some forges).
    RateLimited,
    /// HTTP 5xx.
    ServerError,
    /// Timeout, connection reset or DNS error.
    TransientTransport,
}

impl From<RetryKind> for BackoffReason {
    fn from(kind: RetryKind) -> Self {
        match kind {
            RetryKind::RateLimited => Self::RateLimited,
            RetryKind::ServerError => Self::ServerError,
            RetryKind::TransientTransport => Self::TransientTransport,
        }
    }
}

/// Retry configuration shared by all forge providers.
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    /// Maximum retries after the initial attempt.
    pub max_retries: u32,
    /// Delay for the first retry (before exponential growth and jitter).
    pub base_delay: Duration,
    /// Upper bound for backoff computed from `base_delay`.
    pub max_delay: Duration,
    /// Fraction of the computed delay added as random jitter, in `0.0..=1.0`.
    pub jitter: f64,
    /// Honour a server-provided `Retry-After` header instead of jittered exponential backoff.
    pub respect_retry_after: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(30),
            jitter: 0.25,
            respect_retry_after: true,
        }
    }
}

impl RetryPolicy {
    /// Whether another attempt is allowed after `failed_attempt` (1-based).
    pub fn should_retry(&self, failed_attempt: u32, _kind: RetryKind) -> bool {
        failed_attempt <= self.max_retries
    }

    /// Delay before the next attempt after `failed_attempt` (1-based).
    ///
    /// A server-supplied `Retry-After` is honoured verbatim when
    /// [`Self::respect_retry_after`] is set (no jitter is added to an explicit server
    /// deadline). Otherwise the delay is exponential with `+[0, jitter]` random jitter,
    /// capped at `max_delay`.
    pub fn delay(&self, failed_attempt: u32, retry_after: Option<Duration>) -> Duration {
        if self.respect_retry_after {
            if let Some(explicit) = retry_after {
                return explicit;
            }
        }
        let shift = failed_attempt.saturating_sub(1).min(16);
        let exp = self
            .base_delay
            .saturating_mul(2u32.saturating_pow(shift))
            .min(self.max_delay);
        let fraction = self.jitter.clamp(0.0, 1.0);
        let extra = exp.mul_f64(rand::random::<f64>() * fraction);
        exp.saturating_add(extra).min(self.max_delay)
    }
}
