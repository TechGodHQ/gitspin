//! GitHub adapter: read-only REST implementation of `ContributionProvider`.
//!
//! Minimal by design — three read surfaces (commits, contributors, PR
//! reviews) plus pure response parsers that are unit-tested without network.
//! PR reviews are assembled by enumerating the repository's pull requests and
//! reading each numbered `/pulls/{n}/reviews` collection; GitHub has no
//! repository-wide reviews route.

use std::time::Duration;

use async_trait::async_trait;
use gitspin_core::{
    CommitSummary, ContributionProvider, ContributorSummary, LinesChanged, PageLimit,
    ProviderError, RepoRef, ReviewSummary, TimeWindow,
};
use serde_json::Value;

/// Default GitHub REST API base.
pub const DEFAULT_API_BASE: &str = "https://api.github.com";

/// Upstream page size requested from GitHub.
const PER_PAGE: u32 = 100;

/// Add the optional time-window bounds to a query.
fn push_window_query(query: &mut Vec<(&'static str, String)>, window: &TimeWindow) {
    if let Some(since) = &window.since {
        query.push(("since", since.clone()));
    }
    if let Some(until) = &window.until {
        query.push(("until", until.clone()));
    }
}

/// GitHub provider adapter.
#[derive(Debug, Clone)]
pub struct GitHubProvider {
    http: reqwest::Client,
    api_base: String,
    token: Option<String>,
}

impl GitHubProvider {
    /// Build a provider with an optional personal access token.
    ///
    /// # Errors
    /// When the HTTP client cannot be constructed.
    pub fn new(token: Option<String>) -> Result<Self, ProviderError> {
        Self::with_api_base(token, DEFAULT_API_BASE.to_string())
    }

    /// Build a provider against a custom API base (tests, GHES).
    ///
    /// # Errors
    /// When the HTTP client cannot be constructed.
    pub fn with_api_base(token: Option<String>, api_base: String) -> Result<Self, ProviderError> {
        let http = reqwest::Client::builder()
            .user_agent("gitspin")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| ProviderError::Request(e.to_string()))?;
        Ok(Self {
            http,
            api_base: api_base.trim_end_matches('/').to_string(),
            token,
        })
    }

    fn get(&self, path: &str, query: &[(&str, String)]) -> reqwest::RequestBuilder {
        let mut req = self
            .http
            .get(format!("{}{path}", self.api_base))
            .query(query);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        req
    }

    /// Fetch one JSON array collection, mapping non-success and bad JSON to
    /// typed provider errors.
    async fn fetch_page(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Vec<Value>, ProviderError> {
        let response = self
            .get(path, query)
            .send()
            .await
            .map_err(|e| ProviderError::Request(e.to_string()))?;
        if !response.status().is_success() {
            return Err(ProviderError::Request(format!(
                "GET {path} -> {}",
                response.status()
            )));
        }
        response
            .json::<Vec<Value>>()
            .await
            .map_err(|e| ProviderError::Response(e.to_string()))
    }

    /// Fetch commit-list pages up to the explicit bound.
    ///
    /// The first page carries the same query as before (`per_page`, `since`,
    /// `until`); later pages add `page=N`. Traversal stops early when a page is
    /// empty or shorter than the requested `per_page`.
    async fn fetch_commits_pages(
        &self,
        repo: &RepoRef,
        window: &TimeWindow,
        pages: PageLimit,
    ) -> Result<Vec<Value>, ProviderError> {
        let path = format!("/repos/{}/commits", repo.full_name());
        let mut out = Vec::new();
        for page in 1..=pages.max_pages() {
            let mut query: Vec<(&str, String)> = vec![("per_page", PER_PAGE.to_string())];
            push_window_query(&mut query, window);
            if page > 1 {
                query.push(("page", page.to_string()));
            }
            let values = self.fetch_page(&path, &query).await?;
            let received = values.len();
            out.extend(values);
            if received < PER_PAGE as usize {
                break;
            }
        }
        Ok(out)
    }

    async fn fetch_commit_stats(
        &self,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<(u64, u64), ProviderError> {
        let path = format!("/repos/{}/commits/{sha}", repo.full_name());
        let response = self
            .get(&path, &[])
            .send()
            .await
            .map_err(|e| ProviderError::Request(e.to_string()))?;
        if !response.status().is_success() {
            return Err(ProviderError::Request(format!(
                "GET {path} -> {}",
                response.status()
            )));
        }
        let value = response
            .json::<Value>()
            .await
            .map_err(|e| ProviderError::Response(e.to_string()))?;
        parse_commit_stats(&value, sha)
    }

    /// Enumerate the repository's pull requests (all states) up to the bound.
    async fn fetch_pull_numbers(
        &self,
        repo: &RepoRef,
        pages: PageLimit,
    ) -> Result<Vec<u64>, ProviderError> {
        let path = format!("/repos/{}/pulls", repo.full_name());
        let mut numbers = Vec::new();
        for page in 1..=pages.max_pages() {
            let mut query: Vec<(&str, String)> = vec![
                ("state", "all".to_string()),
                ("per_page", PER_PAGE.to_string()),
            ];
            if page > 1 {
                query.push(("page", page.to_string()));
            }
            let values = self.fetch_page(&path, &query).await?;
            let received = values.len();
            numbers.extend(
                values
                    .iter()
                    .filter_map(|v| v.get("number").and_then(Value::as_u64)),
            );
            if received < PER_PAGE as usize {
                break;
            }
        }
        Ok(numbers)
    }

    /// Fetch the review collection of one numbered pull request, up to the
    /// bound and stopping early on a short page.
    async fn fetch_pr_reviews(
        &self,
        repo: &RepoRef,
        pull_number: u64,
        pages: PageLimit,
    ) -> Result<Vec<Value>, ProviderError> {
        let path = format!("/repos/{}/pulls/{pull_number}/reviews", repo.full_name());
        let mut out = Vec::new();
        for page in 1..=pages.max_pages() {
            let mut query: Vec<(&str, String)> = vec![("per_page", PER_PAGE.to_string())];
            if page > 1 {
                query.push(("page", page.to_string()));
            }
            let values = self.fetch_page(&path, &query).await?;
            let received = values.len();
            out.extend(values);
            if received < PER_PAGE as usize {
                break;
            }
        }
        Ok(out)
    }
}

/// Map GitHub commit JSON to the neutral [`CommitSummary`].
///
/// The author is the forge login from the top-level `author` GitHub user;
/// `commit.author.name` is a free-form git display name and never a login,
/// so commits whose top-level author is null stay unattributed.
#[must_use]
pub fn parse_commit(value: &Value) -> Option<CommitSummary> {
    let id = value.get("sha")?.as_str()?.to_string();
    let commit = value.get("commit")?;
    let message = commit
        .get("message")?
        .as_str()?
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let author = value
        .get("author")
        .and_then(|a| a.get("login"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(CommitSummary {
        id,
        author,
        message,
        // The list-commits response has no stats; aggregate stats are fetched
        // separately only by `lines_changed`.
        additions: 0,
        deletions: 0,
    })
}

fn parse_commit_sha(value: &Value) -> Result<&str, ProviderError> {
    let sha = value
        .get("sha")
        .and_then(Value::as_str)
        .ok_or_else(|| ProviderError::Response("commit entry is missing a string SHA".into()))?;
    if sha.len() != 40 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ProviderError::Response(
            "commit entry has a malformed SHA".into(),
        ));
    }
    Ok(sha)
}

fn parse_commit_stats(value: &Value, sha: &str) -> Result<(u64, u64), ProviderError> {
    let stats = value
        .get("stats")
        .ok_or_else(|| ProviderError::Response(format!("commit {sha} is missing stats")))?;
    let additions = stats
        .get("additions")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            ProviderError::Response(format!(
                "commit {sha} has missing or invalid stats.additions"
            ))
        })?;
    let deletions = stats
        .get("deletions")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            ProviderError::Response(format!(
                "commit {sha} has missing or invalid stats.deletions"
            ))
        })?;
    Ok((additions, deletions))
}

/// Map a GitHub PR review JSON object to the neutral [`ReviewSummary`].
///
/// `pr_number` is carried from retrieval: review rows identify their pull
/// request only by URL, so the numbered collection they were fetched from
/// supplies the number.
#[must_use]
pub fn parse_review(value: &Value, pr_number: u64) -> Option<ReviewSummary> {
    let reviewer = value
        .pointer("/user/login")
        .and_then(Value::as_str)?
        .to_string();
    Some(ReviewSummary {
        pr_number,
        reviewer,
        state: normalize_review_state(value.get("state")?.as_str()?),
        submitted_at: value
            .get("submitted_at")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Normalize GitHub review state to the forge-neutral vocabulary.
#[must_use]
pub fn normalize_review_state(state: &str) -> String {
    match state {
        "APPROVED" => "approved".into(),
        "CHANGES_REQUESTED" => "changes_requested".into(),
        "COMMENTED" => "commented".into(),
        other => other.to_ascii_lowercase(),
    }
}

/// A [`TimeWindow`] resolved to nanoseconds since the Unix epoch.
struct WindowBounds {
    since: Option<i128>,
    until: Option<i128>,
}

impl WindowBounds {
    fn resolve(window: &TimeWindow) -> Result<Self, ProviderError> {
        let since = match window.since.as_deref() {
            Some(raw) => Some(parse_rfc3339_nanos(raw).ok_or_else(|| {
                ProviderError::Response(format!("invalid since timestamp: {raw}"))
            })?),
            None => None,
        };
        let until = match window.until.as_deref() {
            Some(raw) => Some(parse_rfc3339_nanos(raw).ok_or_else(|| {
                ProviderError::Response(format!("invalid until timestamp: {raw}"))
            })?),
            None => None,
        };
        Ok(Self { since, until })
    }

    /// Inclusive `since`, exclusive `until`. A review without a parseable
    /// `submitted_at` (pending) is outside any bounded window.
    fn contains(&self, submitted_at: Option<&str>) -> bool {
        if self.since.is_none() && self.until.is_none() {
            return true;
        }
        let Some(stamp) = submitted_at.and_then(parse_rfc3339_nanos) else {
            return false;
        };
        self.since.is_none_or(|since| stamp >= since)
            && self.until.is_none_or(|until| stamp < until)
    }
}

/// Parse an RFC 3339 timestamp into nanoseconds since the Unix epoch.
///
/// UTC (`Z`/`z`) and numeric `±HH:MM` offsets are accepted, with optional
/// fractional seconds up to nanosecond precision. Returns `None` for anything
/// that is not a valid timestamp.
fn parse_rfc3339_nanos(value: &str) -> Option<i128> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || (bytes.get(10) != Some(&b'T') && bytes.get(10) != Some(&b't'))
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let year = i32::try_from(parse_digits(bytes, 0, 4)?).ok()?;
    let month = parse_digits(bytes, 5, 2)?;
    let day = parse_digits(bytes, 8, 2)?;
    let hour = parse_digits(bytes, 11, 2)?;
    let minute = parse_digits(bytes, 14, 2)?;
    let second = parse_digits(bytes, 17, 2)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut index = 19;
    let mut fraction_nanos: i128 = 0;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        let digits = index - start;
        if digits == 0 || digits > 9 {
            return None;
        }
        let mut fraction: i128 = 0;
        for &digit in &bytes[start..index] {
            fraction = fraction * 10 + i128::from(digit - b'0');
        }
        fraction_nanos = fraction * 10_i128.pow(u32::try_from(9 - digits).ok()?);
    }

    let offset_seconds = match bytes.get(index)? {
        b'Z' | b'z' => {
            index += 1;
            0
        }
        b'+' | b'-' => {
            if bytes.get(index + 3) != Some(&b':') {
                return None;
            }
            let sign = if bytes[index] == b'-' { -1 } else { 1 };
            let offset_hour = i32::try_from(parse_digits(bytes, index + 1, 2)?).ok()?;
            let offset_minute = i32::try_from(parse_digits(bytes, index + 4, 2)?).ok()?;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            index += 6;
            sign * (offset_hour * 3_600 + offset_minute * 60)
        }
        _ => return None,
    };
    if index != bytes.len() {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let seconds = i128::from(days) * 86_400
        + i128::from(hour) * 3_600
        + i128::from(minute) * 60
        + i128::from(second)
        - i128::from(offset_seconds);
    Some(seconds * 1_000_000_000 + fraction_nanos)
}

fn parse_digits(bytes: &[u8], start: usize, len: usize) -> Option<u32> {
    let mut value = 0_u32;
    for &byte in bytes.get(start..start + len)? {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
    }
    Some(value)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year);
    let month = i64::from(month);
    let day = i64::from(day);
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[async_trait]
impl ContributionProvider for GitHubProvider {
    fn name(&self) -> &'static str {
        "github"
    }

    async fn contributors(
        &self,
        repos: &[RepoRef],
        window: &TimeWindow,
        pages: PageLimit,
    ) -> Result<Vec<ContributorSummary>, ProviderError> {
        let commits = self.commits(repos, window, pages).await?;
        let mut counts: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        for commit in commits {
            if let Some(login) = commit.author {
                *counts.entry(login).or_default() += 1;
            }
        }
        Ok(counts
            .into_iter()
            .map(|(login, commit_count)| ContributorSummary {
                login,
                commit_count,
            })
            .collect())
    }

    async fn commits(
        &self,
        repos: &[RepoRef],
        window: &TimeWindow,
        pages: PageLimit,
    ) -> Result<Vec<CommitSummary>, ProviderError> {
        let mut out = Vec::new();
        for repo in repos {
            for value in self.fetch_commits_pages(repo, window, pages).await? {
                if let Some(commit) = parse_commit(&value) {
                    out.push(commit);
                }
            }
        }
        Ok(out)
    }

    async fn lines_changed(
        &self,
        repos: &[RepoRef],
        window: &TimeWindow,
        pages: PageLimit,
    ) -> Result<LinesChanged, ProviderError> {
        let mut totals = LinesChanged::default();
        for repo in repos {
            for commit in self.fetch_commits_pages(repo, window, pages).await? {
                let sha = parse_commit_sha(&commit)?;
                let (added, removed) = self.fetch_commit_stats(repo, sha).await?;
                totals.added = totals.added.checked_add(added).ok_or_else(|| {
                    ProviderError::Response("aggregate additions overflow u64".into())
                })?;
                totals.removed = totals.removed.checked_add(removed).ok_or_else(|| {
                    ProviderError::Response("aggregate deletions overflow u64".into())
                })?;
            }
        }
        Ok(totals)
    }

    async fn reviews(
        &self,
        repos: &[RepoRef],
        window: &TimeWindow,
        pages: PageLimit,
    ) -> Result<Vec<ReviewSummary>, ProviderError> {
        let bounds = WindowBounds::resolve(window)?;
        let mut out = Vec::new();
        for repo in repos {
            for pull_number in self.fetch_pull_numbers(repo, pages).await? {
                for value in self.fetch_pr_reviews(repo, pull_number, pages).await? {
                    if let Some(review) = parse_review(&value, pull_number) {
                        if bounds.contains(review.submitted_at.as_deref()) {
                            out.push(review);
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_commit_extracts_fields() {
        let raw = json!({
            "sha": "abc123",
            "author": { "login": "shiv" },
            "commit": {
                "message": "fix: parser\n\nbody",
                "author": { "name": "Shiv Rossi" }
            }
        });
        let commit = parse_commit(&raw).expect("commit");
        assert_eq!(commit.id, "abc123");
        // Author is the forge login, not the git display name.
        assert_eq!(commit.author.as_deref(), Some("shiv"));
        assert_eq!(commit.message, "fix: parser");
    }

    #[test]
    fn parse_commit_unattributed_author_stays_none() {
        // Null top-level GitHub author: the free-form git name is NOT a login
        // and must not be attributed.
        let raw = json!({
            "sha": "def456",
            "author": serde_json::Value::Null,
            "commit": {
                "message": "docs: tweak",
                "author": { "name": "Ghost Writer" }
            }
        });
        let commit = parse_commit(&raw).expect("commit");
        assert_eq!(commit.author, None);
    }

    #[test]
    fn parse_commit_rejects_malformed() {
        assert!(parse_commit(&json!({ "nope": 1 })).is_none());
    }

    #[test]
    fn parse_review_extracts_native_shape() {
        // Native /pulls/{n}/reviews row: the pull request appears only as a
        // URL — there is no nested `pull_request.number` object.
        let raw = json!({
            "state": "APPROVED",
            "user": { "login": "alice" },
            "submitted_at": "2026-11-01T00:00:00Z",
            "pull_request_url": "https://api.github.com/repos/acme/widget/pulls/7"
        });
        let review = parse_review(&raw, 7).expect("review");
        assert_eq!(review.pr_number, 7);
        assert_eq!(review.reviewer, "alice");
        assert_eq!(review.state, "approved");
    }

    #[test]
    fn parse_review_needs_no_invented_field() {
        // A native row with no pull-request reference at all still parses
        // when the retrieval context carries the number.
        let raw = json!({
            "state": "CHANGES_REQUESTED",
            "user": { "login": "bob" },
            "submitted_at": "2026-11-02T00:00:00Z"
        });
        let review = parse_review(&raw, 12).expect("review");
        assert_eq!(review.pr_number, 12);
        assert_eq!(review.state, "changes_requested");
    }

    #[test]
    fn review_state_normalization() {
        assert_eq!(
            normalize_review_state("CHANGES_REQUESTED"),
            "changes_requested"
        );
        assert_eq!(normalize_review_state("UNKNOWN"), "unknown");
    }

    #[test]
    fn rfc3339_parser_normalizes_offsets_and_fractions() {
        assert_eq!(parse_rfc3339_nanos("1970-01-01T00:00:00Z"), Some(0));
        let utc = parse_rfc3339_nanos("2026-01-01T00:00:00Z").expect("utc timestamp");
        assert_eq!(utc, 1_767_225_600 * 1_000_000_000);
        assert_eq!(
            parse_rfc3339_nanos("2026-01-01T05:30:00+05:30").expect("positive offset"),
            utc
        );
        assert_eq!(
            parse_rfc3339_nanos("2025-12-31T19:00:00-05:00").expect("negative offset"),
            utc
        );
        let half = parse_rfc3339_nanos("2026-01-01T00:00:00.5Z").expect("fractional timestamp");
        assert_eq!(half - utc, 500_000_000);
        assert!(parse_rfc3339_nanos("2026-01-01").is_none());
        assert!(parse_rfc3339_nanos("2026-13-01T00:00:00Z").is_none());
        assert!(parse_rfc3339_nanos("2026-01-01T00:00:00").is_none());
        assert!(parse_rfc3339_nanos("not-a-timestamp").is_none());
    }

    #[test]
    fn provider_name_is_stable() {
        let provider = GitHubProvider::new(None).expect("provider");
        assert_eq!(provider.name(), "github");
    }

    /// Minimal loopback HTTP server serving canned JSON by path (query
    /// stripped). Lives until process exit; fine for a test binary.
    fn spawn_loopback(routes: Vec<(String, String)>) -> String {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let addr = listener.local_addr().expect("loopback addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Ok(reader) = stream.try_clone() else {
                    continue;
                };
                let mut reader = BufReader::new(reader);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .split('?')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                let (status, reason, body) = routes
                    .iter()
                    .find(|(route, _)| route == &path)
                    .map(|(_, body)| (200u16, "OK", body.clone()))
                    .unwrap_or((404, "Not Found", "{\"message\":\"Not Found\"}".to_string()));
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    /// Loopback fixture server that records the complete request target and
    /// can return explicit status codes for each path.
    fn spawn_loopback_with_responses(
        routes: Vec<(String, u16, String)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let addr = listener.local_addr().expect("loopback addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Ok(reader) = stream.try_clone() else {
                    continue;
                };
                let mut reader = BufReader::new(reader);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let target = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let path = target.split('?').next().unwrap_or_default();
                captured
                    .lock()
                    .expect("request capture lock")
                    .push(target.clone());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                let (status, body) = routes
                    .iter()
                    .find(|(route, _, _)| route == path)
                    .map(|(_, status, body)| (*status, body.clone()))
                    .unwrap_or((404, r#"{"message":"Not Found"}"#.to_string()));
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    500 => "Internal Server Error",
                    502 => "Bad Gateway",
                    _ => "Fixture Response",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn commit_entry(sha: &str) -> Value {
        json!({ "sha": sha })
    }

    fn commit_detail(added: u64, removed: u64) -> String {
        json!({ "stats": { "additions": added, "deletions": removed } }).to_string()
    }

    #[test]
    fn lines_changed_parsers_reject_malformed_sha_and_stats() {
        let valid_sha = "a".repeat(40);
        assert_eq!(
            parse_commit_sha(&json!({ "sha": valid_sha }))
                .unwrap()
                .len(),
            40
        );
        for value in [
            json!({}),
            json!({ "sha": null }),
            json!({ "sha": 7 }),
            json!({ "sha": "abc" }),
            json!({ "sha": "../012345678901234567890123456789012345" }),
            json!({ "sha": "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz" }),
        ] {
            assert!(matches!(
                parse_commit_sha(&value),
                Err(ProviderError::Response(_))
            ));
        }

        let invalid_stats = [
            r#"{}"#,
            r#"{"stats":{"deletions":0}}"#,
            r#"{"stats":{"additions":0}}"#,
            r#"{"stats":{"additions":-1,"deletions":0}}"#,
            r#"{"stats":{"additions":1.5,"deletions":0}}"#,
            r#"{"stats":{"additions":"1","deletions":0}}"#,
            r#"{"stats":{"additions":null,"deletions":0}}"#,
            r#"{"stats":{"additions":18446744073709551616,"deletions":0}}"#,
            r#"{"stats":{"additions":0,"deletions":-1}}"#,
            r#"{"stats":{"additions":0,"deletions":1.5}}"#,
            r#"{"stats":{"additions":0,"deletions":"1"}}"#,
            r#"{"stats":{"additions":0,"deletions":null}}"#,
            r#"{"stats":{"additions":0,"deletions":18446744073709551616}}"#,
        ];
        for raw in invalid_stats {
            let value: Value = serde_json::from_str(raw).expect("valid JSON fixture");
            assert!(matches!(
                parse_commit_stats(&value, &valid_sha),
                Err(ProviderError::Response(_))
            ));
        }
        let valid: Value = serde_json::from_str(r#"{"stats":{"additions":12,"deletions":34}}"#)
            .expect("valid stats JSON");
        assert_eq!(parse_commit_stats(&valid, &valid_sha).unwrap(), (12, 34));
    }

    #[tokio::test]
    async fn lines_changed_empty_inputs_and_empty_pages_return_zero() {
        let empty_page = vec![(
            "/repos/acme/widget/commits".to_string(),
            200,
            "[]".to_string(),
        )];
        let (base, requests) = spawn_loopback_with_responses(empty_page);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");

        assert_eq!(
            provider
                .lines_changed(&[], &TimeWindow::unbounded(), PageLimit::default())
                .await
                .expect("empty repository set"),
            LinesChanged::default()
        );
        assert!(requests.lock().expect("request capture lock").is_empty());

        assert_eq!(
            provider
                .lines_changed(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default()
                )
                .await
                .expect("empty commit page"),
            LinesChanged::default()
        );
        let captured = requests.lock().expect("request capture lock");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0], "/repos/acme/widget/commits?per_page=100");
    }

    #[tokio::test]
    async fn lines_changed_aggregates_repositories_and_forwards_window_queries() {
        let sha_a = "a".repeat(40);
        let sha_b = "b".repeat(40);
        let sha_c = "c".repeat(40);
        let routes = vec![
            (
                "/repos/acme/widget/commits".to_string(),
                200,
                json!([commit_entry(&sha_a), commit_entry(&sha_b)]).to_string(),
            ),
            (
                format!("/repos/acme/widget/commits/{sha_a}"),
                200,
                commit_detail(3, 1),
            ),
            (
                format!("/repos/acme/widget/commits/{sha_b}"),
                200,
                commit_detail(2, 4),
            ),
            (
                "/repos/acme/other/commits".to_string(),
                200,
                json!([commit_entry(&sha_c)]).to_string(),
            ),
            (
                format!("/repos/acme/other/commits/{sha_c}"),
                200,
                commit_detail(7, 5),
            ),
        ];
        let (base, requests) = spawn_loopback_with_responses(routes);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let window = TimeWindow {
            since: Some("2026-01-01T00:00:00Z".into()),
            until: Some("2026-02-01T00:00:00Z".into()),
        };

        assert_eq!(
            provider
                .lines_changed(
                    &[
                        RepoRef::new("acme", "widget"),
                        RepoRef::new("acme", "other")
                    ],
                    &window,
                    PageLimit::default(),
                )
                .await
                .expect("aggregate stats"),
            LinesChanged {
                added: 12,
                removed: 10,
            }
        );

        let captured = requests.lock().expect("request capture lock").clone();
        assert_eq!(captured.len(), 5);
        for repo in ["widget", "other"] {
            let target = captured
                .iter()
                .find(|target| target.starts_with(&format!("/repos/acme/{repo}/commits?")))
                .expect("captured commit-list request");
            let url = reqwest::Url::parse(&format!("http://fixture{target}"))
                .expect("captured request URL");
            let query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
            assert_eq!(
                query,
                vec![
                    ("per_page".into(), "100".into()),
                    ("since".into(), "2026-01-01T00:00:00Z".into()),
                    ("until".into(), "2026-02-01T00:00:00Z".into()),
                ]
            );
        }
    }

    #[tokio::test]
    async fn lines_changed_rejects_malformed_commit_shas_from_api() {
        let malformed_pages = [
            r#"[{}]"#,
            r#"[{"sha":null}]"#,
            r#"[{"sha":7}]"#,
            r#"[{"sha":"abc"}]"#,
            r#"[{"sha":"../../012345678901234567890123456789012345"}]"#,
        ];
        for page in malformed_pages {
            let (base, _) = spawn_loopback_with_responses(vec![(
                "/repos/acme/widget/commits".to_string(),
                200,
                page.to_string(),
            )]);
            let provider = GitHubProvider::with_api_base(None, base).expect("provider");
            assert!(matches!(
                provider
                    .lines_changed(
                        &[RepoRef::new("acme", "widget")],
                        &TimeWindow::unbounded(),
                        PageLimit::default()
                    )
                    .await,
                Err(ProviderError::Response(_))
            ));
        }
    }

    #[tokio::test]
    async fn lines_changed_maps_http_and_json_failures_to_typed_errors() {
        let (base, _) = spawn_loopback_with_responses(vec![(
            "/repos/acme/widget/commits".to_string(),
            500,
            "{}".to_string(),
        )]);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        assert!(matches!(
            provider
                .lines_changed(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default()
                )
                .await,
            Err(ProviderError::Request(_))
        ));

        let sha = "d".repeat(40);
        let list = json!([commit_entry(&sha)]).to_string();
        let (base, _) = spawn_loopback_with_responses(vec![
            ("/repos/acme/widget/commits".to_string(), 200, list),
            (
                format!("/repos/acme/widget/commits/{sha}"),
                502,
                "{}".to_string(),
            ),
        ]);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        assert!(matches!(
            provider
                .lines_changed(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default()
                )
                .await,
            Err(ProviderError::Request(_))
        ));

        let (base, _) = spawn_loopback_with_responses(vec![(
            "/repos/acme/widget/commits".to_string(),
            200,
            "not-json".to_string(),
        )]);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        assert!(matches!(
            provider
                .lines_changed(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default()
                )
                .await,
            Err(ProviderError::Response(_))
        ));

        let list = json!([commit_entry(&sha)]).to_string();
        let (base, _) = spawn_loopback_with_responses(vec![
            ("/repos/acme/widget/commits".to_string(), 200, list),
            (
                format!("/repos/acme/widget/commits/{sha}"),
                200,
                "not-json".to_string(),
            ),
        ]);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        assert!(matches!(
            provider
                .lines_changed(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default()
                )
                .await,
            Err(ProviderError::Response(_))
        ));
    }

    #[tokio::test]
    async fn lines_changed_rejects_addition_and_deletion_overflow() {
        for (first, second) in [((u64::MAX, 0), (1, 0)), ((0, u64::MAX), (0, 1))] {
            let sha_a = "e".repeat(40);
            let sha_b = "f".repeat(40);
            let routes = vec![
                (
                    "/repos/acme/widget/commits".to_string(),
                    200,
                    json!([commit_entry(&sha_a), commit_entry(&sha_b)]).to_string(),
                ),
                (
                    format!("/repos/acme/widget/commits/{sha_a}"),
                    200,
                    commit_detail(first.0, first.1),
                ),
                (
                    format!("/repos/acme/widget/commits/{sha_b}"),
                    200,
                    commit_detail(second.0, second.1),
                ),
            ];
            let (base, _) = spawn_loopback_with_responses(routes);
            let provider = GitHubProvider::with_api_base(None, base).expect("provider");
            match provider
                .lines_changed(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default(),
                )
                .await
            {
                Err(ProviderError::Response(message)) => {
                    assert!(
                        message.contains("overflow"),
                        "unexpected response error: {message}"
                    );
                }
                Err(error) => panic!("expected response overflow error, got {error:?}"),
                Ok(value) => panic!("expected overflow, got {value:?}"),
            }
        }
    }

    #[tokio::test]
    async fn reviews_read_numbered_pull_request_routes() {
        let routes = vec![
            (
                "/repos/acme/widget/pulls".to_string(),
                r#"[{"number": 1}, {"number": 7}]"#.to_string(),
            ),
            (
                "/repos/acme/widget/pulls/1/reviews".to_string(),
                r#"[{"state": "APPROVED", "user": {"login": "alice"}, "submitted_at": "2026-11-01T00:00:00Z", "pull_request_url": "https://api.github.com/repos/acme/widget/pulls/1"}]"#.to_string(),
            ),
            (
                "/repos/acme/widget/pulls/7/reviews".to_string(),
                r#"[{"state": "CHANGES_REQUESTED", "user": {"login": "bob"}}]"#.to_string(),
            ),
        ];
        let base = spawn_loopback(routes);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let reviews = provider
            .reviews(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::default(),
            )
            .await
            .expect("reviews");
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[0].pr_number, 1);
        assert_eq!(reviews[0].reviewer, "alice");
        assert_eq!(reviews[0].state, "approved");
        assert_eq!(reviews[1].pr_number, 7);
        assert_eq!(reviews[1].reviewer, "bob");
        assert_eq!(reviews[1].state, "changes_requested");
    }

    #[tokio::test]
    async fn reviews_filter_to_window_inclusive_since_exclusive_until() {
        let routes = vec![
            (
                "/repos/acme/widget/pulls".to_string(),
                r#"[{"number": 1}]"#.to_string(),
            ),
            (
                "/repos/acme/widget/pulls/1/reviews".to_string(),
                json!([
                    {"state": "APPROVED", "user": {"login": "before"}, "submitted_at": "2025-12-31T23:59:59Z"},
                    {"state": "APPROVED", "user": {"login": "at-since"}, "submitted_at": "2026-01-01T00:00:00Z"},
                    {"state": "COMMENTED", "user": {"login": "inside"}, "submitted_at": "2026-01-15T12:00:00Z"},
                    {"state": "APPROVED", "user": {"login": "at-until"}, "submitted_at": "2026-02-01T00:00:00Z"},
                    {"state": "CHANGES_REQUESTED", "user": {"login": "after"}, "submitted_at": "2026-02-01T00:00:01Z"},
                    {"state": "PENDING", "user": {"login": "pending"}}
                ])
                .to_string(),
            ),
        ];
        let base = spawn_loopback(routes);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let window = TimeWindow {
            since: Some("2026-01-01T00:00:00Z".into()),
            until: Some("2026-02-01T00:00:00Z".into()),
        };
        let reviews = provider
            .reviews(
                &[RepoRef::new("acme", "widget")],
                &window,
                PageLimit::default(),
            )
            .await
            .expect("reviews");
        let reviewers: Vec<&str> = reviews
            .iter()
            .map(|review| review.reviewer.as_str())
            .collect();
        assert_eq!(reviewers, vec!["at-since", "inside"]);
    }

    #[tokio::test]
    async fn reviews_reject_invalid_window_timestamp_without_network() {
        let provider = GitHubProvider::with_api_base(None, "http://127.0.0.1:9".to_string())
            .expect("provider");
        let window = TimeWindow {
            since: Some("not-a-timestamp".into()),
            until: None,
        };
        match provider.reviews(&[], &window, PageLimit::default()).await {
            Err(ProviderError::Response(message)) => assert!(message.contains("since")),
            other => panic!("expected invalid since error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn contributors_key_by_login_not_display_name() {
        let commit = |sha: &str, login: serde_json::Value, git_name: &str| {
            json!({
                "sha": sha,
                "author": login,
                "commit": { "message": "feat: work", "author": { "name": git_name } }
            })
            .to_string()
        };
        let routes = vec![(
            "/repos/acme/widget/commits".to_string(),
            format!(
                "[{}, {}, {}, {}]",
                // Rename under one login: must stay one contributor.
                commit("a", json!({ "login": "shiv" }), "Shiv Rossi"),
                commit("b", json!({ "login": "shiv" }), "S. Rossi"),
                // Display-name collision across logins: must stay distinct.
                commit("c", json!({ "login": "alice" }), "Shiv Rossi"),
                // Unattributed: counts toward no login.
                commit("d", serde_json::Value::Null, "Ghost Writer")
            ),
        )];
        let base = spawn_loopback(routes);
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let contributors = provider
            .contributors(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::default(),
            )
            .await
            .expect("contributors");
        assert_eq!(
            contributors,
            vec![
                ContributorSummary {
                    login: "alice".into(),
                    commit_count: 1,
                },
                ContributorSummary {
                    login: "shiv".into(),
                    commit_count: 2,
                },
            ]
        );
        let commits = provider
            .commits(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::default(),
            )
            .await
            .expect("commits");
        assert_eq!(commits.len(), 4);
        assert_eq!(
            commits[3].author, None,
            "unattributed commit stays unattributed"
        );
    }

    /// Loopback fixture server whose response is decided by a closure over the
    /// complete request target (path and query string). Records every target.
    fn spawn_loopback_handler<F>(
        handler: F,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&str) -> (u16, String) + Send + 'static,
    {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let addr = listener.local_addr().expect("loopback addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let Ok(reader) = stream.try_clone() else {
                    continue;
                };
                let mut reader = BufReader::new(reader);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let target = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                captured
                    .lock()
                    .expect("request capture lock")
                    .push(target.clone());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                let (status, body) = handler(&target);
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    500 => "Internal Server Error",
                    _ => "Fixture Response",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{addr}"), requests)
    }

    /// The `page` query value a captured request carries (1 when absent).
    fn query_page(target: &str) -> u32 {
        reqwest::Url::parse(&format!("http://fixture{target}"))
            .expect("captured request target")
            .query_pairs()
            .find(|(key, _)| key == "page")
            .and_then(|(_, value)| value.parse().ok())
            .unwrap_or(1)
    }

    /// A commit-list page body with `count` entries sharing one login.
    fn commit_page(count: usize, prefix: &str, login: &str) -> String {
        let entries: Vec<Value> = (0..count)
            .map(|index| {
                json!({
                    "sha": format!("{prefix}{index:03}"),
                    "author": { "login": login },
                    "commit": { "message": "feat: paged work" }
                })
            })
            .collect();
        json!(entries).to_string()
    }

    /// A commit-list page body with `count` synthetic 40-hex SHAs.
    fn sha_page(count: usize, offset: usize) -> String {
        let entries: Vec<Value> = (offset..offset + count)
            .map(|index| json!({ "sha": format!("{index:040x}") }))
            .collect();
        json!(entries).to_string()
    }

    #[tokio::test]
    async fn commits_default_bound_keeps_a_single_page_request() {
        let full_first_page = commit_page(100, "a", "shiv");
        let (base, requests) = spawn_loopback_handler(move |_| (200, full_first_page.clone()));
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let commits = provider
            .commits(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::default(),
            )
            .await
            .expect("commits");
        assert_eq!(commits.len(), 100, "default bound stays at one page");
        let captured = requests.lock().expect("request capture lock").clone();
        assert_eq!(captured.len(), 1);
        assert_eq!(query_page(&captured[0]), 1);
        assert!(captured[0].starts_with("/repos/acme/widget/commits?per_page=100"));
    }

    #[tokio::test]
    async fn commits_traverse_pages_up_to_bound_and_stop_early() {
        let (base, requests) = spawn_loopback_handler(move |target| match query_page(target) {
            1 => (200, commit_page(100, "a", "shiv")),
            2 => (200, commit_page(2, "b", "alice")),
            _ => (404, r#"{"message":"Not Found"}"#.to_string()),
        });
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let commits = provider
            .commits(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::new(5).expect("bound"),
            )
            .await
            .expect("commits");
        assert_eq!(commits.len(), 102);
        let captured = requests.lock().expect("request capture lock").clone();
        assert_eq!(captured.len(), 2, "short second page stops traversal");
        assert_eq!(query_page(&captured[0]), 1);
        assert_eq!(query_page(&captured[1]), 2);
        assert!(captured[1].contains("per_page=100"));
    }

    #[tokio::test]
    async fn commits_stop_on_an_empty_final_page() {
        let (base, requests) = spawn_loopback_handler(move |target| match query_page(target) {
            1 => (200, commit_page(100, "a", "shiv")),
            _ => (200, "[]".to_string()),
        });
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let commits = provider
            .commits(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::new(4).expect("bound"),
            )
            .await
            .expect("commits");
        assert_eq!(commits.len(), 100);
        let captured = requests.lock().expect("request capture lock").clone();
        assert_eq!(captured.len(), 2, "empty page 2 ends traversal");
        assert_eq!(query_page(&captured[1]), 2);
    }

    #[tokio::test]
    async fn contributors_aggregate_across_pages() {
        let (base, _requests) = spawn_loopback_handler(move |target| match query_page(target) {
            1 => (200, commit_page(100, "a", "shiv")),
            2 => (200, commit_page(1, "b", "alice")),
            _ => (404, r#"{"message":"Not Found"}"#.to_string()),
        });
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let contributors = provider
            .contributors(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::new(2).expect("bound"),
            )
            .await
            .expect("contributors");
        assert_eq!(
            contributors,
            vec![
                ContributorSummary {
                    login: "alice".into(),
                    commit_count: 1,
                },
                ContributorSummary {
                    login: "shiv".into(),
                    commit_count: 100,
                },
            ]
        );
    }

    #[tokio::test]
    async fn lines_changed_aggregates_across_commit_pages() {
        let (base, requests) = spawn_loopback_handler(move |target| {
            if let Some(rest) = target.strip_prefix("/repos/acme/widget/commits/") {
                let sha = rest.split('?').next().unwrap_or_default();
                assert_eq!(sha.len(), 40, "fixture detail routes only carry SHAs");
                return (200, commit_detail(1, 2));
            }
            match query_page(target) {
                1 => (200, sha_page(100, 0)),
                2 => (200, sha_page(1, 100)),
                _ => (404, r#"{"message":"Not Found"}"#.to_string()),
            }
        });
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let totals = provider
            .lines_changed(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::new(2).expect("bound"),
            )
            .await
            .expect("aggregate stats across pages");
        assert_eq!(
            totals,
            LinesChanged {
                added: 101,
                removed: 202,
            }
        );
        let captured = requests.lock().expect("request capture lock").clone();
        assert_eq!(captured.len(), 2 + 101);
    }

    #[tokio::test]
    async fn reviews_traverse_review_pages_and_stop_early() {
        let first_review_page: Vec<Value> = (0..100)
            .map(|index| {
                json!({
                    "state": "APPROVED",
                    "user": { "login": format!("reviewer{index}") },
                })
            })
            .collect();
        let first_review_page = json!(first_review_page).to_string();
        let second_review_page = json!([{
            "state": "COMMENTED",
            "user": { "login": "late" },
        }])
        .to_string();
        let (base, requests) = spawn_loopback_handler(move |target| {
            if target.starts_with("/repos/acme/widget/pulls/1/reviews") {
                return match query_page(target) {
                    1 => (200, first_review_page.clone()),
                    2 => (200, second_review_page.clone()),
                    _ => (404, r#"{"message":"Not Found"}"#.to_string()),
                };
            }
            (200, r#"[{"number": 1}]"#.to_string())
        });
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let reviews = provider
            .reviews(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::new(3).expect("bound"),
            )
            .await
            .expect("reviews");
        assert_eq!(reviews.len(), 101);
        assert_eq!(reviews[100].reviewer, "late");
        let captured = requests.lock().expect("request capture lock").clone();
        assert_eq!(captured.len(), 3, "pull page plus two review pages");
        let review_targets: Vec<&String> = captured
            .iter()
            .filter(|target| target.contains("/pulls/1/reviews"))
            .collect();
        assert_eq!(review_targets.len(), 2);
        assert_eq!(query_page(review_targets[0]), 1);
        assert_eq!(query_page(review_targets[1]), 2);
    }

    #[tokio::test]
    async fn pull_number_pagination_traverses_pull_pages() {
        let (base, requests) = spawn_loopback_handler(move |target| match query_page(target) {
            1 => (
                200,
                json!((1..=100)
                    .map(|n| json!({ "number": n }))
                    .collect::<Vec<_>>())
                .to_string(),
            ),
            2 => (200, r#"[{"number": 101}]"#.to_string()),
            _ => (404, r#"{"message":"Not Found"}"#.to_string()),
        });
        let provider = GitHubProvider::with_api_base(None, base).expect("provider");
        let numbers = provider
            .fetch_pull_numbers(
                &RepoRef::new("acme", "widget"),
                PageLimit::new(2).expect("bound"),
            )
            .await
            .expect("pull numbers");
        assert_eq!(numbers.len(), 101);
        assert_eq!(numbers[100], 101);
        assert_eq!(requests.lock().expect("request capture lock").len(), 2);
    }

    #[tokio::test]
    async fn later_page_failures_surface_typed_provider_errors() {
        for (status, body) in [(500u16, "{}".to_string()), (200u16, "not-json".to_string())] {
            let (base, _requests) =
                spawn_loopback_handler(move |target| match query_page(target) {
                    1 => (200, commit_page(100, "a", "shiv")),
                    _ => (status, body.clone()),
                });
            let provider = GitHubProvider::with_api_base(None, base).expect("provider");
            let result = provider
                .commits(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::new(2).expect("bound"),
                )
                .await;
            match result {
                Err(ProviderError::Request(_)) if status == 500 => {}
                Err(ProviderError::Response(_)) if status == 200 => {}
                other => panic!("expected typed provider error for status {status}, got {other:?}"),
            }
        }
    }
}
