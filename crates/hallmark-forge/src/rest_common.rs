//! Shared REST helpers for the GitLab, Forgejo and Gitea providers (M4, #51–#53).
//!
//! This module contains only transport- and payload-level utilities: authentication
//! header construction, remote URL parsing, ISO-8601 timestamps, HTTP error mapping
//! and unified-diff parsing. Provider-specific API mappings live in [`crate::gitlab`],
//! [`crate::forgejo`] and [`crate::gitea`] (with the shared Gitea-family implementation
//! in `gitea_family`).
//!
//! Tokens are accepted as [`SecretToken`] and inserted directly into request headers,
//! which [`ForgeHttpClient`] redacts in `Debug` output and error diagnostics.

use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use serde::Deserialize;

use hallmark_core::{
    Author, BinaryDiff, CheckStatus, CoreError, Diff, DiffSide, FileDiff, FileMode, FileStatus,
    Hunk, LineKind, Remote, Rename, Result,
};

use crate::accounts::AccountId;
use crate::credentials::SecretToken;
use crate::http::{CacheMode, ForgeHttpClient, HttpError, HttpResponse, Request};

/// How a forge authenticates API requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AuthScheme {
    /// `Authorization: Bearer <token>` (OAuth tokens, GitHub-compatible APIs).
    Bearer,
    /// `Authorization: token <token>` (Forgejo, Gitea and Codeberg PATs).
    #[default]
    Token,
    /// `PRIVATE-TOKEN: <token>` (GitLab personal access tokens).
    PrivateToken,
}

/// Construct a cache-partitioned authenticated request. No token is placed in the URL,
/// cache key or domain model.
pub(crate) fn authenticated_request(
    method: reqwest::Method,
    url: String,
    token: &SecretToken,
    scheme: AuthScheme,
    account: &AccountId,
    cache: CacheMode,
) -> Request {
    let mut request = Request::new(method, url)
        .cache_mode(cache)
        .scope(account.as_str());
    let header_value = match scheme {
        AuthScheme::Bearer => format!("Bearer {}", token.expose()),
        AuthScheme::Token => format!("token {}", token.expose()),
        AuthScheme::PrivateToken => token.expose().to_owned(),
    };
    if let Ok(value) = HeaderValue::from_str(&header_value) {
        let name = match scheme {
            AuthScheme::PrivateToken => HeaderName::from_static("private-token"),
            AuthScheme::Bearer | AuthScheme::Token => AUTHORIZATION,
        };
        request = request.header(name, value);
    }
    request
}

/// Map shared HTTP errors to `CoreError` without ever including credentials.
pub(crate) fn map_http_error(provider: &'static str, error: HttpError) -> CoreError {
    match error {
        HttpError::Status {
            status: 404,
            body_excerpt: _,
        } => CoreError::NotFound {
            kind: "forge resource",
            id: "requested path".to_owned(),
        },
        other => CoreError::Backend(format!("{provider} API error: {other}")),
    }
}

/// Resolve the token for `account` from the OS keyring (off the UI thread).
pub(crate) async fn resolve_token(
    provider: &'static str,
    credentials: &crate::credentials::ForgeCredentials,
    account: &AccountId,
) -> Result<SecretToken> {
    credentials
        .async_store()
        .get_token(account.as_str().to_owned())
        .await
        .map_err(|error| CoreError::Backend(format!("{provider} credential store error: {error}")))?
        .ok_or_else(|| {
            CoreError::Backend(format!(
                "{provider}: no token available for account {account}"
            ))
        })
}

/// Perform a JSON `GET` through the shared client, with conditional caching.
pub(crate) async fn get_json<T: serde::de::DeserializeOwned>(
    provider: &'static str,
    http: &ForgeHttpClient,
    url: String,
    token: &SecretToken,
    scheme: AuthScheme,
    account: &AccountId,
    cache: CacheMode,
) -> Result<HttpResponse<T>> {
    let request = authenticated_request(reqwest::Method::GET, url, token, scheme, account, cache);
    http.send(request)
        .await
        .map_err(|e| map_http_error(provider, e))
}

/// Perform a JSON mutation through the shared client, bypassing the conditional cache.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
    provider: &'static str,
    http: &ForgeHttpClient,
    method: reqwest::Method,
    url: String,
    token: &SecretToken,
    scheme: AuthScheme,
    account: &AccountId,
    body: Option<&B>,
) -> Result<HttpResponse<T>> {
    let mut request = authenticated_request(method, url, token, scheme, account, CacheMode::Bypass);
    if let Some(body) = body {
        request = request
            .json(body)
            .map_err(|e| map_http_error(provider, e))?;
    }
    http.send(request)
        .await
        .map_err(|e| map_http_error(provider, e))
}

/// Perform a mutation with an empty body (e.g. GitLab's `/approve`).
pub(crate) async fn post_empty<T: serde::de::DeserializeOwned>(
    provider: &'static str,
    http: &ForgeHttpClient,
    url: String,
    token: &SecretToken,
    scheme: AuthScheme,
    account: &AccountId,
) -> Result<HttpResponse<T>> {
    send_json::<serde_json::Value, T>(
        provider,
        http,
        reqwest::Method::POST,
        url,
        token,
        scheme,
        account,
        None,
    )
    .await
}

/// Perform a `GET` returning raw text (e.g. a GitLab job trace or a `.diff` payload).
pub(crate) async fn get_text(
    provider: &'static str,
    http: &ForgeHttpClient,
    url: String,
    token: &SecretToken,
    scheme: AuthScheme,
    account: &AccountId,
    cache: CacheMode,
) -> Result<HttpResponse<String>> {
    let request = authenticated_request(reqwest::Method::GET, url, token, scheme, account, cache);
    let response = http
        .send_bytes(request)
        .await
        .map_err(|e| map_http_error(provider, e))?;
    Ok(HttpResponse {
        status: response.status,
        etag: response.etag,
        last_modified: response.last_modified,
        rate_limit: response.rate_limit,
        source: response.source,
        attempts: response.attempts,
        body: String::from_utf8_lossy(&response.body).into_owned(),
    })
}

/// Normalize a base URL (strip trailing slashes).
pub(crate) fn trim_base(base: &str) -> String {
    base.trim().trim_end_matches('/').to_owned()
}

/// Join an API base and a relative path.
pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!("{}/{}", trim_base(base), path.trim_start_matches('/'))
}

/// Parse an ISO-8601 / RFC 3339 timestamp into Unix seconds.
///
/// Returns `None` for absent or malformed values so partial fixture payloads remain
/// usable. No `chrono` dependency is needed: forge APIs emit `Z` or a numeric offset.
pub(crate) fn parse_timestamp(value: &str) -> Option<i64> {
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
    let mut secs =
        days * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second);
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
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days_to_civil(days)? == (year, month, day)).then_some(days)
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
    Some((y + i64::from(m <= 2), m as u32, d as u32))
}

/// A Git remote parsed into a host and path segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedRemote {
    pub host: String,
    /// Percent-decoded path segments with a trailing `.git` removed.
    pub segments: Vec<String>,
}

/// Parse HTTPS, HTTP, SSH, `git://` and scp-like remotes into host + path segments.
///
/// Unlike `RemoteIdentity`, all path segments are preserved so GitLab's nested groups
/// (`group/subgroup/project`) resolve to the full project path.
pub(crate) fn parse_remote(remote: &Remote) -> Result<ParsedRemote> {
    let trimmed = remote.url.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Backend("empty forge remote URL".to_owned()));
    }
    let (host, path) = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return Err(CoreError::Backend(format!(
                "unsupported forge remote scheme: {scheme}"
            )));
        }
        let (authority, path) = rest.split_once('/').ok_or_else(|| {
            CoreError::Backend("forge remote URL has no repository path".to_owned())
        })?;
        let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
        (hostport, path)
    } else {
        let (prefix, path) = trimmed
            .split_once(':')
            .ok_or_else(|| CoreError::Backend("could not parse forge remote URL".to_owned()))?;
        if prefix.contains('/') || prefix.contains('\\') {
            return Err(CoreError::Backend(
                "could not parse forge remote URL".to_owned(),
            ));
        }
        let host = prefix.rsplit_once('@').map_or(prefix, |(_, h)| h);
        (host, path)
    };

    let host = host.trim().to_ascii_lowercase();
    if host.is_empty()
        || host.contains(char::is_whitespace)
        || host.contains(['/', '\\', '\0', '@'])
    {
        return Err(CoreError::Backend("invalid forge remote host".to_owned()));
    }

    let mut segments: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .collect();
    if let Some(last) = segments.last_mut()
        && let Some(stripped) = last
            .strip_suffix(".git")
            .or_else(|| last.strip_suffix(".GIT"))
    {
        *last = stripped.to_owned();
    }
    let segments: Vec<String> = segments
        .into_iter()
        .filter(|s| !s.is_empty() && s != "." && s != "..")
        .collect();
    if segments.len() < 2 {
        return Err(CoreError::Backend(
            "forge remote URL must contain owner and repository".to_owned(),
        ));
    }
    Ok(ParsedRemote { host, segments })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(byte) = hex_pair(bytes[i + 1], bytes[i + 2])
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_pair(hi: u8, lo: u8) -> Option<u8> {
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    Some(hex(hi)? * 16 + hex(lo)?)
}

/// Percent-encode one GitLab API path segment (including `/` as `%2F`).
pub(crate) fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Normalize a forge status/state string into a [`CheckStatus`].
pub(crate) fn parse_check_status(state: &str) -> CheckStatus {
    match state.trim().to_ascii_lowercase().as_str() {
        "success" | "passed" => CheckStatus::Success,
        "failed" | "failure" | "error" | "warning" => CheckStatus::Failure,
        "running" | "in_progress" => CheckStatus::Running,
        "canceled" | "cancelled" => CheckStatus::Cancelled,
        "skipped" => CheckStatus::Skipped,
        "timed_out" | "timeout" => CheckStatus::TimedOut,
        _ => CheckStatus::Pending,
    }
}

/// Minimal user wire payload shared by Forgejo and Gitea.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct GiteaFamilyUserWire {
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub full_name: String,
}

impl GiteaFamilyUserWire {
    pub(crate) fn author(&self) -> Author {
        Author {
            name: if self.full_name.is_empty() {
                self.login.clone()
            } else {
                self.full_name.clone()
            },
            email: String::new(),
        }
    }
}

/// Map a Gitea-family review comment's line fields onto the normalized diff side.
pub(crate) fn review_comment_line(
    line_num: Option<u64>,
    old_line_num: Option<u64>,
) -> (Option<u64>, Option<DiffSide>) {
    if let Some(line) = old_line_num.filter(|n| *n > 0) {
        (Some(line), Some(DiffSide::Old))
    } else if let Some(line) = line_num.filter(|n| *n > 0) {
        (Some(line), Some(DiffSide::New))
    } else {
        (None, None)
    }
}

/// Parse a unified diff (GitLab MR diffs, Forgejo/Gitea `.diff` responses) into
/// the normalized [`Diff`] model.
///
/// Malformed or binary hunks are skipped defensively so an unusual forge payload
/// never panics the UI; every returned `FileDiff` passes [`FileDiff::validate`].
pub(crate) fn parse_unified_diff(text: &str) -> Diff {
    #[derive(Default)]
    struct Builder {
        old_path: Option<String>,
        new_path: Option<String>,
        status: Option<FileStatus>,
        old_mode: Option<FileMode>,
        new_mode: Option<FileMode>,
        rename: Option<Rename>,
        binary: bool,
        hunks: Vec<Hunk>,
        current: Option<HunkBuilder>,
    }

    struct HunkBuilder {
        header: String,
        old_start: u64,
        new_start: u64,
        raw: Vec<(LineKind, String)>,
    }

    impl Builder {
        fn finish_hunk(&mut self) {
            if let Some(hunk) = self.current.take()
                && !hunk.raw.is_empty()
            {
                let pairs: Vec<(LineKind, &str)> = hunk
                    .raw
                    .iter()
                    .map(|(kind, text)| (*kind, text.as_str()))
                    .collect();
                let built =
                    Hunk::from_parts(hunk.old_start, hunk.new_start, Some(hunk.header), &pairs);
                if built.validate().is_ok() {
                    self.hunks.push(built);
                }
            }
        }

        fn finish(self, out: &mut Vec<FileDiff>) {
            let mut builder = self;
            builder.finish_hunk();
            let path = builder
                .new_path
                .clone()
                .or_else(|| builder.rename.as_ref().map(|r| r.to.clone()))
                .or_else(|| builder.old_path.clone());
            let Some(path) = path else { return };
            let status = builder.status.unwrap_or_else(|| {
                if builder.old_path.is_none() {
                    FileStatus::Added
                } else if builder.new_path.is_none() {
                    FileStatus::Deleted
                } else if builder.rename.is_some() {
                    FileStatus::Renamed
                } else {
                    FileStatus::Modified
                }
            });
            let rename = builder.rename.map(|mut rename| {
                rename.to = path.clone();
                rename
            });
            let mut hunks = builder.hunks;
            let binary = builder.binary.then_some(BinaryDiff {
                old_size: None,
                new_size: None,
                content_differs: true,
            });
            if binary.is_some() {
                hunks.clear();
            }
            let mode_change_only = !builder.binary && hunks.is_empty();
            let file = FileDiff {
                path,
                status,
                old_mode: builder.old_mode,
                new_mode: builder.new_mode,
                rename,
                binary,
                hunks,
                mode_change_only,
            };
            if file.validate().is_ok() {
                out.push(file);
            }
        }
    }

    let mut files: Vec<FileDiff> = Vec::new();
    let mut builder = Builder::default();
    let mut saw_header = false;

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("diff --git ") {
            builder.finish(&mut files);
            builder = Builder::default();
            saw_header = true;
            // Common case: `a/path b/path`. Precise paths come from `---`/`+++`
            // or `rename from`/`rename to` below.
            let (old, new) = split_git_header(rest);
            builder.old_path = old;
            builder.new_path = new;
            continue;
        }
        if !saw_header && (line.starts_with("--- ") || line.starts_with("+++ ")) {
            saw_header = true;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            builder.old_path = strip_diff_prefix(rest.trim());
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            builder.new_path = strip_diff_prefix(rest.trim());
            continue;
        }
        if let Some(rest) = line.strip_prefix("new file mode ") {
            builder.status = Some(FileStatus::Added);
            builder.new_mode = parse_file_mode(rest);
            builder.old_path = None;
        } else if let Some(rest) = line.strip_prefix("deleted file mode ") {
            builder.status = Some(FileStatus::Deleted);
            builder.old_mode = parse_file_mode(rest);
            builder.new_path = None;
        } else if let Some(rest) = line.strip_prefix("old mode ") {
            builder.old_mode = parse_file_mode(rest);
        } else if let Some(rest) = line.strip_prefix("new mode ") {
            builder.new_mode = parse_file_mode(rest);
        } else if let Some(rest) = line.strip_prefix("similarity index ") {
            let similarity = rest
                .trim_end_matches('%')
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|n| *n <= 100);
            builder
                .rename
                .get_or_insert_with(|| Rename {
                    from: String::new(),
                    to: String::new(),
                    similarity,
                })
                .similarity = similarity;
        } else if let Some(rest) = line.strip_prefix("rename from ") {
            let from = rest.trim().to_owned();
            let rename = builder.rename.get_or_insert_with(|| Rename {
                from: from.clone(),
                to: String::new(),
                similarity: None,
            });
            rename.from = from;
            builder.status = Some(FileStatus::Renamed);
            builder.old_path = Some(rename.from.clone());
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            let to = rest.trim().to_owned();
            let rename = builder.rename.get_or_insert_with(|| Rename {
                from: String::new(),
                to: to.clone(),
                similarity: None,
            });
            rename.to = to.clone();
            builder.status = Some(FileStatus::Renamed);
            builder.new_path = Some(to);
        } else if let Some(rest) = line.strip_prefix("copy from ") {
            builder.status = Some(FileStatus::Copied);
            builder.rename = Some(Rename {
                from: rest.trim().to_owned(),
                to: String::new(),
                similarity: None,
            });
        } else if let Some(rest) = line.strip_prefix("copy to ") {
            let to = rest.trim().to_owned();
            builder.new_path = Some(to.clone());
            if let Some(rename) = builder.rename.as_mut() {
                rename.to = to;
            }
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            builder.binary = true;
            builder.finish_hunk();
        } else if let Some((old_start, new_start, header)) = parse_hunk_header(line) {
            builder.finish_hunk();
            builder.current = Some(HunkBuilder {
                header,
                old_start,
                new_start,
                raw: Vec::new(),
            });
        } else if let Some(hunk) = builder.current.as_mut() {
            if let Some(rest) = line.strip_prefix(' ') {
                hunk.raw.push((LineKind::Context, rest.to_owned()));
            } else if let Some(rest) = line.strip_prefix('+') {
                hunk.raw.push((LineKind::Added, rest.to_owned()));
            } else if let Some(rest) = line.strip_prefix('-') {
                hunk.raw.push((LineKind::Removed, rest.to_owned()));
            }
            // Ignore `\ No newline at end of file` and other metadata lines.
        }
    }
    builder.finish(&mut files);

    // Unique paths are a Diff invariant; keep the last entry for any duplicate path.
    let mut deduped: Vec<FileDiff> = Vec::with_capacity(files.len());
    for file in files {
        deduped.retain(|existing| existing.path != file.path);
        deduped.push(file);
    }
    Diff {
        files: deduped,
        truncated: false,
    }
}

fn split_git_header(rest: &str) -> (Option<String>, Option<String>) {
    // `diff --git a/foo b/foo`; find the ` b/` boundary that follows ` a/`.
    let Some(after_a) = rest.strip_prefix("a/") else {
        return (None, None);
    };
    let mut split_at = None;
    for (idx, _) in after_a.match_indices(" b/") {
        split_at = Some(idx);
    }
    match split_at {
        Some(idx) => (
            Some(after_a[..idx].to_owned()),
            Some(after_a[idx + 3..].to_owned()),
        ),
        None => (None, Some(after_a.to_owned())),
    }
}

fn strip_diff_prefix(path: &str) -> Option<String> {
    let path = path.trim();
    if path == "/dev/null" || path.is_empty() {
        return None;
    }
    Some(
        path.strip_prefix("a/")
            .or_else(|| path.strip_prefix("b/"))
            .unwrap_or(path)
            .to_owned(),
    )
}

fn parse_file_mode(raw: &str) -> Option<FileMode> {
    match raw.trim() {
        "100644" | "100664" => Some(FileMode::Regular),
        "100755" => Some(FileMode::Executable),
        "120000" => Some(FileMode::Symlink),
        "160000" => Some(FileMode::Submodule),
        _ => None,
    }
}

fn parse_hunk_header(line: &str) -> Option<(u64, u64, String)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(' ')?;
    let new = rest.strip_prefix('+')?;
    let new_range = new.split(' ').next()?;
    let parse_range = |spec: &str| -> Option<u64> { spec.split(',').next()?.parse::<u64>().ok() };
    Some((parse_range(old)?, parse_range(new_range)?, line.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hallmark_core::{ForgeKind, Remote};

    fn remote(url: &str) -> Remote {
        Remote {
            name: "origin".to_owned(),
            url: url.to_owned(),
            forge: None,
        }
    }

    #[test]
    fn parses_nested_and_percent_encoded_remotes() {
        let parsed = parse_remote(&remote(
            "https://gitlab.example.com:8443/grp/sub%20grp/proj.git",
        ))
        .expect("parse");
        assert_eq!(parsed.host, "gitlab.example.com:8443");
        assert_eq!(parsed.segments, ["grp", "sub grp", "proj"]);
        assert_eq!(
            percent_encode_segment(&parsed.segments.join("/")),
            "grp%2Fsub%20grp%2Fproj"
        );

        let ssh = parse_remote(&remote("git@codeberg.org:acme/widget.git")).expect("parse");
        assert_eq!(ssh.host, "codeberg.org");
        assert_eq!(ssh.segments, ["acme", "widget"]);
    }

    #[test]
    fn timestamps_and_statuses_normalize() {
        assert_eq!(parse_timestamp("2026-12-21T14:03:11Z"), Some(1797861791));
        assert_eq!(
            parse_timestamp("2026-12-21T15:03:11+01:00"),
            Some(1797861791)
        );
        assert_eq!(parse_timestamp("not-a-date"), None);
        assert_eq!(parse_check_status("canceled"), CheckStatus::Cancelled);
        assert_eq!(parse_check_status("ERROR"), CheckStatus::Failure);
        assert_eq!(parse_check_status("created"), CheckStatus::Pending);
    }

    #[test]
    fn parses_unified_diff_with_hunks_and_metadata() {
        let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 fn main() {
-    let x = 1;
+    let x = 2;
+    println!(\"{x}\");
 }
diff --git a/old.txt b/new.txt
similarity index 100%
rename from old.txt
rename to new.txt
diff --git a/logo.png b/logo.png
index 1111111..2222222 100644
Binary files a/logo.png and b/logo.png differ
";
        let diff = parse_unified_diff(patch);
        diff.validate().expect("valid diff");
        assert_eq!(diff.files.len(), 3);
        assert_eq!(diff.stats().additions, 2);
        assert_eq!(diff.stats().deletions, 1);
        assert_eq!(diff.files[1].status, FileStatus::Renamed);
        assert_eq!(diff.files[1].rename.as_ref().unwrap().from, "old.txt");
        assert!(diff.files[2].binary.is_some());
        assert!(diff.files[2].hunks.is_empty());
    }

    #[test]
    fn auth_schemes_never_place_tokens_in_urls() {
        let account = AccountId::new(ForgeKind::GitLab, "gitlab.com", Some("alice"));
        let token = SecretToken::new("super-secret-value");
        for scheme in [
            AuthScheme::Bearer,
            AuthScheme::Token,
            AuthScheme::PrivateToken,
        ] {
            let req = authenticated_request(
                reqwest::Method::GET,
                "https://gitlab.com/api/v4/user".to_owned(),
                &token,
                scheme,
                &account,
                CacheMode::Conditional,
            );
            assert!(!req.url.contains("super-secret-value"));
            assert!(!format!("{req:?}").contains("super-secret-value"));
            assert_eq!(req.scope.as_deref(), Some(account.as_str()));
        }
    }
}
