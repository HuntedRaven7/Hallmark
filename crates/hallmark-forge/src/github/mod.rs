//! GitHub REST (+ GraphQL-capable) provider, PR inbox and detail/timeline (issues #42 and #43).
//!
//! This module owns the GitHub-specific API mapping onto `hallmark-core` types. It builds on
//! [`crate::http`] for conditional requests, rate-limit tracking and retries, and on
//! [`crate::credentials`] / [`crate::accounts`] for authentication: a [`GitHubProvider`] holds
//! an [`AccountId`] and resolves its token from the keyring through
//! [`AsyncCredentialStore`] on each operation, so no token is ever stored on the provider,
//! in a domain type, in a fixture or in a log.
//!
//! - [`inbox`]: "waiting on you" classification, priority score, conditional refresh and
//!   keyboard triage state.
//! - [`timeline`]: normalized [`PrDetail`], [`TimelineEvent`] list and "what changed since
//!   my last review" anchors.
//! - [`provider`]: [`ForgeProvider`] implementation for GitHub.
//!
//! GraphQL is part of [`ForgeCapabilities::github`] for later issues (#45 review threads);
//! M3 inbox and detail use REST endpoints with ETag validation through [`ForgeHttpClient`].

use std::time::{SystemTime, UNIX_EPOCH};

use hallmark_core::{CoreError, Remote, Result};

use crate::accounts::AccountId;
use crate::http::HttpError;

pub mod checks;
pub mod inbox;
pub mod provider;
pub mod rest;
pub mod review;
pub mod since_last_review;
pub mod stacked;
pub mod suggestions;
pub mod timeline;

pub use inbox::{
    InboxCandidate, InboxFilter, InboxItem, InboxOptions, InboxReason, InboxSnapshot, InboxSort,
    InboxTriage, TriageAction, TriageIntent, TriageKey,
};
pub use provider::{GitHubConfig, GitHubProvider, GitHubRepo};
pub use stacked::{
    BranchRef, CreateStackedPr, StackApproval, StackCiState, StackError, StackPrNode,
    StackPrStatus, StackView, detect_stacks,
};
pub use timeline::{
    ChangedFile, PrCommit, PrDetail, ReviewAnchor, TimelineAnchorKind, TimelineEvent,
    TimelineEventKind,
};

/// Default REST API base for github.com.
pub const GITHUB_COM_API: &str = "https://api.github.com";

/// Current Unix time in seconds, or 0 when the system clock predates the epoch.
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse a GitHub ISO-8601 / RFC 3339 timestamp into Unix seconds.
///
/// Returns `None` for absent or malformed values so fixtures stay tolerant of partial
/// GitHub payloads. No chrono dependency is needed: GitHub always emits `Z` or `+00:00`.
pub(crate) fn parse_timestamp(value: &str) -> Option<i64> {
    // `2026-12-21T14:03:11Z` or `2026-12-21T14:03:11+00:00` or fractional seconds.
    let bytes = value.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let num = |start: usize, end: usize| -> Option<u32> {
        std::str::from_utf8(&bytes[start..end])
            .ok()?
            .parse::<u32>()
            .ok()
    };
    let year = std::str::from_utf8(&bytes[0..4])
        .ok()?
        .parse::<i64>()
        .ok()?;
    let (month, day, hour, minute, second) = (
        num(5, 7)?,
        num(8, 10)?,
        num(11, 13)?,
        num(14, 16)?,
        num(17, 19)?,
    );
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let mut secs = days * 86_400 + hour as i64 * 3_600 + minute as i64 * 60 + second as i64;
    let mut tail = &value[19..];
    if let Some(rest) = tail.strip_prefix('.') {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        tail = &rest[digits..];
    }
    let offset = tail.strip_suffix('Z').unwrap_or(tail);
    if !offset.is_empty() {
        if offset.len() != 6 || !matches!(offset.as_bytes()[0], b'+' | b'-') {
            return None;
        }
        let oh = offset[1..3].parse::<i64>().ok()?;
        let om = offset[4..6].parse::<i64>().ok()?;
        if oh > 23 || om > 59 {
            return None;
        }
        let delta = oh * 3_600 + om * 60;
        if offset.as_bytes()[0] == b'+' {
            secs -= delta;
        } else {
            secs += delta;
        }
    }
    Some(secs)
}

/// Howard Hinnant's civil-to-days algorithm (proleptic Gregorian calendar).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = month as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    // Reject impossible dates such as February 30.
    let check = days_to_civil(days)?;
    (check == (year, month, day)).then_some(days)
}

fn days_to_civil(days: i64) -> Option<(i64, u32, u32)> {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp as i64 + if mp < 10 { 3 } else { -9 };
    let y = y + i64::from(m <= 2);
    Some((y, m as u32, d as u32))
}

/// Convert shared HTTP errors into `CoreError` without ever including credentials.
pub(crate) fn map_http_error(error: HttpError) -> CoreError {
    match error {
        HttpError::Status {
            status: 404,
            body_excerpt: _,
        } => CoreError::NotFound {
            kind: "GitHub resource",
            id: "requested path".to_owned(),
        },
        other => CoreError::Backend(format!("GitHub API error: {other}")),
    }
}

/// Build an authenticated, cache-partitioned request for `account`.
pub(crate) fn authenticated_request(
    method: reqwest::Method,
    url: String,
    token: &crate::credentials::SecretToken,
    account: &AccountId,
    cache: crate::http::CacheMode,
) -> crate::http::Request {
    crate::http::Request::new(method, url)
        .bearer_token(token.expose())
        .cache_mode(cache)
        .scope(account.as_str())
}

/// Extract an `owner/name` pair from a Git remote (HTTPS, SSH, scp-like or `git://`).
pub(crate) fn parse_repo(remote: &Remote) -> Result<GitHubRepo> {
    GitHubRepo::parse_remote(remote)
}

#[cfg(test)]
mod tests;
