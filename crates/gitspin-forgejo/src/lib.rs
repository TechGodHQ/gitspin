//! Forgejo (Gitea-compatible) adapter: read-only REST implementation of
//! `ContributionProvider`.
//!
//! One adapter over a configurable Forgejo/Gitea API v1 base URL. Reads
//! commits, contributor totals, PR reviews and line statistics; every parser
//! is exercised offline against native response shapes, and the transport
//! paths are exercised against a loopback fixture server.
//!
//! Native shapes follow the Forgejo API v1 (`/api/v1`): commit list entries
//! carry `sha`, `author.login`, `commit.message` and (by default) `stats`;
//! review rows carry `user.login`, `state` and `submitted_at`; pull list rows
//! carry `number`. Single-commit reads use `/git/commits/{sha}`, the only
//! Forgejo route that returns the same `Commit` shape outside the list.

use std::time::Duration;

use async_trait::async_trait;
use gitspin_core::{
    CommitSummary, ContributionProvider, ContributorSummary, LinesChanged, PageLimit,
    ProviderError, RepoRef, ReviewSummary, TimeWindow,
};
use serde_json::Value;

/// Page size requested from the Forgejo API.
const PAGE_LIMIT: usize = 50;

/// Forgejo provider adapter.
#[derive(Debug, Clone)]
pub struct ForgejoProvider {
    http: reqwest::Client,
    api_base: String,
    token: Option<String>,
}

impl ForgejoProvider {
    /// Build a provider for the Forgejo (or Gitea) REST API v1 root at
    /// `api_base` with an optional caller-supplied access token.
    ///
    /// `api_base` is the API root and must include the `/api/v1` prefix
    /// (for example `https://git.example.org/api/v1`); a trailing slash is
    /// ignored.
    ///
    /// # Errors
    /// When the HTTP client cannot be constructed.
    pub fn new(api_base: impl Into<String>, token: Option<String>) -> Result<Self, ProviderError> {
        let http = reqwest::Client::builder()
            .user_agent("gitspin")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| ProviderError::Request(e.to_string()))?;
        Ok(Self {
            http,
            api_base: api_base.into().trim_end_matches('/').to_string(),
            token,
        })
    }

    fn get(&self, path: &str, query: &[(String, String)]) -> reqwest::RequestBuilder {
        let mut req = self
            .http
            .get(format!("{}{path}", self.api_base))
            .query(query);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        req
    }

    /// GET a JSON array; transport and non-success statuses map to
    /// [`ProviderError::Request`], undecodable bodies to
    /// [`ProviderError::Response`].
    async fn get_array(
        &self,
        path: &str,
        query: &[(String, String)],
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

    /// GET a single JSON object with the same error mapping as [`Self::get_array`].
    async fn get_object(
        &self,
        path: &str,
        query: &[(String, String)],
    ) -> Result<Value, ProviderError> {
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
            .json::<Value>()
            .await
            .map_err(|e| ProviderError::Response(e.to_string()))
    }

    /// Fetch every page of a paged collection up to the explicit `pages`
    /// bound, `limit`/`page` appended to the caller's base query. Stops on the
    /// first short page.
    async fn get_all_pages(
        &self,
        path: &str,
        base: &[(String, String)],
        pages: PageLimit,
    ) -> Result<Vec<Value>, ProviderError> {
        let mut out = Vec::new();
        for page in 1..=pages.max_pages() {
            let mut query = base.to_vec();
            query.push(("limit".to_string(), PAGE_LIMIT.to_string()));
            query.push(("page".to_string(), page.to_string()));
            let batch = self.get_array(path, &query).await?;
            let short = batch.len() < PAGE_LIMIT;
            out.extend(batch);
            if short {
                break;
            }
        }
        Ok(out)
    }

    /// Fetch the commit list for one repository within the window, bounded by
    /// the explicit `pages` argument.
    async fn fetch_commits(
        &self,
        repo: &RepoRef,
        window: &TimeWindow,
        pages: PageLimit,
    ) -> Result<Vec<Value>, ProviderError> {
        let path = format!("/repos/{}/commits", repo.full_name());
        self.get_all_pages(&path, &window_query(window), pages)
            .await
    }
}

/// Base query for commit reads: `since`/`until` forwarded when set.
fn window_query(window: &TimeWindow) -> Vec<(String, String)> {
    let mut query = Vec::new();
    if let Some(since) = &window.since {
        query.push(("since".to_string(), since.clone()));
    }
    if let Some(until) = &window.until {
        query.push(("until".to_string(), until.clone()));
    }
    query
}

/// Map a Forgejo commit JSON object to the neutral [`CommitSummary`].
///
/// `author` is the forge login from the top-level user object; commit
/// `author.name` is a free-form git identity and never a login. Inline
/// `stats`, when a list page supplies them, are carried through; a missing
/// stats object leaves the counters at zero (line aggregation reads them
/// separately via `lines_changed`).
#[must_use]
pub fn parse_commit(value: &Value) -> Option<CommitSummary> {
    let id = value.get("sha")?.as_str()?.to_string();
    let message = value
        .get("commit")?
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
    let (additions, deletions) = match value.get("stats") {
        Some(stats) => (
            stats.get("additions").and_then(Value::as_u64).unwrap_or(0),
            stats.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        ),
        None => (0, 0),
    };
    Some(CommitSummary {
        id,
        author,
        message,
        additions,
        deletions,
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

/// Inline stats from a list entry when present; `None` means the caller must
/// fetch the single-commit detail. A present-but-malformed stats object is a
/// parse failure rather than a silent refetch.
fn parse_inline_stats(value: &Value) -> Result<Option<(u64, u64)>, ProviderError> {
    match value.get("stats") {
        None | Some(Value::Null) => Ok(None),
        Some(_) => {
            let sha = value
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>");
            parse_commit_stats(value, sha).map(Some)
        }
    }
}

/// Map a Forgejo pull review JSON object to the neutral [`ReviewSummary`].
///
/// `pr_number` is carried from retrieval (the numbered review collection).
#[must_use]
pub fn parse_review(value: &Value, pr_number: u64) -> Option<ReviewSummary> {
    let reviewer = value
        .get("user")
        .and_then(|u| u.get("login"))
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

/// Normalize a Forgejo review state to the forge-neutral vocabulary.
#[must_use]
pub fn normalize_review_state(state: &str) -> String {
    match state {
        "APPROVED" => "approved".into(),
        "REQUEST_CHANGES" | "CHANGES_REQUESTED" => "changes_requested".into(),
        "COMMENT" | "COMMENTED" => "commented".into(),
        other => other.to_ascii_lowercase(),
    }
}

#[async_trait]
impl ContributionProvider for ForgejoProvider {
    fn name(&self) -> &'static str {
        "forgejo"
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
            for value in self.fetch_commits(repo, window, pages).await? {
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
            for value in self.fetch_commits(repo, window, pages).await? {
                let (added, removed) = match parse_inline_stats(&value)? {
                    Some(stats) => stats,
                    None => {
                        let sha = parse_commit_sha(&value)?;
                        let path = format!("/repos/{}/git/commits/{sha}", repo.full_name());
                        let detail = self.get_object(&path, &[]).await?;
                        parse_commit_stats(&detail, sha)?
                    }
                };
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
        _window: &TimeWindow,
        pages: PageLimit,
    ) -> Result<Vec<ReviewSummary>, ProviderError> {
        let mut out = Vec::new();
        let pull_query = vec![("state".to_string(), "all".to_string())];
        for repo in repos {
            let pulls_path = format!("/repos/{}/pulls", repo.full_name());
            for pull in self.get_all_pages(&pulls_path, &pull_query, pages).await? {
                let Some(number) = pull.get("number").and_then(Value::as_u64) else {
                    continue;
                };
                let reviews_path = format!("/repos/{}/pulls/{number}/reviews", repo.full_name());
                for value in self.get_all_pages(&reviews_path, &[], pages).await? {
                    if let Some(review) = parse_review(&value, number) {
                        out.push(review);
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
    use std::sync::{Arc, Mutex};

    fn sha(index: u64) -> String {
        format!("{index:040x}")
    }

    fn commit_entry(sha: &str, login: &str, stats: Option<(u64, u64)>) -> Value {
        let mut value = json!({
            "sha": sha,
            "author": { "login": login },
            "commit": { "message": format!("feat: work {sha}\n\nbody") }
        });
        if let Some((additions, deletions)) = stats {
            value["stats"] = json!({
                "additions": additions,
                "deletions": deletions,
                "total": additions + deletions
            });
        }
        value
    }

    fn commit_page(prefix: u64, count: u64, login: &str) -> String {
        let entries: Vec<Value> = (0..count)
            .map(|i| commit_entry(&sha(prefix + i), login, None))
            .collect();
        serde_json::to_string(&entries).expect("fixture json")
    }

    /// One canned route. `page: None` matches any page query.
    struct Route {
        path: String,
        page: Option<u64>,
        status: u16,
        body: String,
    }

    fn route(path: &str, status: u16, body: String) -> Route {
        Route {
            path: path.to_string(),
            page: None,
            status,
            body,
        }
    }

    fn paged(path: &str, page: u64, body: String) -> Route {
        Route {
            path: path.to_string(),
            page: Some(page),
            status: 200,
            body,
        }
    }

    /// Loopback HTTP fixture server. Routes match on path plus optional page
    /// query; every request target is recorded for later assertions.
    fn spawn_loopback(routes: Vec<Route>) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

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
                let url = reqwest::Url::parse(&format!("http://fixture{target}"))
                    .expect("request target is a valid URL");
                let path = url.path().to_string();
                let page = url
                    .query_pairs()
                    .find(|(key, _)| key == "page")
                    .and_then(|(_, value)| value.parse::<u64>().ok());
                let matched = routes.iter().find(|candidate| {
                    candidate.path == path && (candidate.page.is_none() || candidate.page == page)
                });
                let (status, body) = matched
                    .map(|candidate| (candidate.status, candidate.body.clone()))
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

    fn query_pairs(target: &str) -> Vec<(String, String)> {
        reqwest::Url::parse(&format!("http://fixture{target}"))
            .expect("captured target")
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    #[test]
    fn parse_commit_extracts_native_fields() {
        let raw = json!({
            "sha": "a".repeat(40),
            "author": { "login": "shiv", "full_name": "Shiv Rossi" },
            "commit": {
                "message": "feat: adapter\n\nbody text",
                "author": { "name": "Shiv Rossi" }
            },
            "stats": { "additions": 12, "deletions": 3, "total": 15 }
        });
        let commit = parse_commit(&raw).expect("commit");
        assert_eq!(commit.id, "a".repeat(40));
        // Author is the forge login, not the git display name.
        assert_eq!(commit.author.as_deref(), Some("shiv"));
        assert_eq!(commit.message, "feat: adapter");
        assert_eq!((commit.additions, commit.deletions), (12, 3));
    }

    #[test]
    fn parse_commit_without_stats_leaves_counters_zero() {
        let raw = commit_entry(&sha(1), "alice", None);
        let commit = parse_commit(&raw).expect("commit");
        assert_eq!((commit.additions, commit.deletions), (0, 0));
    }

    #[test]
    fn parse_commit_unattributed_author_stays_none() {
        let raw = json!({
            "sha": "b".repeat(40),
            "author": serde_json::Value::Null,
            "comment": {},
            "commit": { "message": "docs: tweak", "author": { "name": "Ghost Writer" } }
        });
        let commit = parse_commit(&raw).expect("commit");
        assert_eq!(commit.author, None);
    }

    #[test]
    fn parse_commit_rejects_malformed() {
        assert!(parse_commit(&json!({ "nope": 1 })).is_none());
    }

    #[test]
    fn parse_commit_stats_rejects_malformed_shapes() {
        let valid_sha = sha(7);
        assert_eq!(
            parse_commit_stats(
                &json!({ "stats": { "additions": 12, "deletions": 34 } }),
                &valid_sha
            )
            .unwrap(),
            (12, 34)
        );
        for raw in [
            r#"{}"#,
            r#"{"stats":null}"#,
            r#"{"stats":{"deletions":0}}"#,
            r#"{"stats":{"additions":"1","deletions":0}}"#,
            r#"{"stats":{"additions":1.5,"deletions":0}}"#,
            r#"{"stats":{"additions":-1,"deletions":0}}"#,
            r#"{"stats":{"additions":null,"deletions":0}}"#,
            r#"{"stats":{"additions":18446744073709551616,"deletions":0}}"#,
        ] {
            let value: Value = serde_json::from_str(raw).expect("valid JSON fixture");
            assert!(matches!(
                parse_commit_stats(&value, &valid_sha),
                Err(ProviderError::Response(_))
            ));
        }
    }

    #[test]
    fn parse_commit_sha_rejects_malformed_values() {
        assert_eq!(parse_commit_sha(&json!({ "sha": sha(3) })).unwrap(), sha(3));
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
    }

    #[test]
    fn parse_review_extracts_native_shape() {
        let raw = json!({
            "id": 1,
            "state": "APPROVED",
            "user": { "login": "alice" },
            "submitted_at": "2026-11-01T00:00:00Z",
            "body": ""
        });
        let review = parse_review(&raw, 7).expect("review");
        assert_eq!(review.pr_number, 7);
        assert_eq!(review.reviewer, "alice");
        assert_eq!(review.state, "approved");
        assert_eq!(review.submitted_at.as_deref(), Some("2026-11-01T00:00:00Z"));
    }

    #[test]
    fn review_states_normalize_to_neutral_vocabulary() {
        assert_eq!(
            normalize_review_state("REQUEST_CHANGES"),
            "changes_requested"
        );
        assert_eq!(normalize_review_state("COMMENT"), "commented");
        assert_eq!(normalize_review_state("PENDING"), "pending");
        assert_eq!(normalize_review_state("UNKNOWN"), "unknown");
    }

    #[test]
    fn parse_review_requires_a_user_login() {
        assert!(parse_review(&json!({ "state": "APPROVED" }), 1).is_none());
    }

    #[tokio::test]
    async fn contributors_aggregate_across_repositories_and_pages() {
        let commits_path = "/repos/acme/widget/commits";
        let other_path = "/repos/acme/other/commits";
        let routes = vec![
            paged(commits_path, 1, commit_page(0, 50, "alice")),
            paged(commits_path, 2, commit_page(50, 1, "bob")),
            paged(other_path, 1, commit_page(100, 1, "alice")),
        ];
        let (base, requests) = spawn_loopback(routes);
        let provider = ForgejoProvider::new(base, None).expect("provider");
        let window = TimeWindow {
            since: Some("2026-01-01T00:00:00Z".into()),
            until: Some("2026-02-01T00:00:00Z".into()),
        };
        let contributors = provider
            .contributors(
                &[
                    RepoRef::new("acme", "widget"),
                    RepoRef::new("acme", "other"),
                ],
                &window,
                PageLimit::new(2).expect("limit"),
            )
            .await
            .expect("contributors");
        assert_eq!(
            contributors,
            vec![
                ContributorSummary {
                    login: "alice".into(),
                    commit_count: 51,
                },
                ContributorSummary {
                    login: "bob".into(),
                    commit_count: 1,
                },
            ]
        );

        let captured = requests.lock().expect("request capture lock").clone();
        let widget_requests: Vec<&String> = captured
            .iter()
            .filter(|target| target.starts_with(commits_path))
            .collect();
        assert_eq!(widget_requests.len(), 2);
        for (index, target) in widget_requests.iter().enumerate() {
            let pairs = query_pairs(target);
            assert!(pairs.contains(&("limit".to_string(), "50".to_string())));
            assert!(pairs.contains(&("page".to_string(), (index + 1).to_string())));
            // since/until are forwarded into every commits query.
            assert!(pairs.contains(&("since".to_string(), "2026-01-01T00:00:00Z".to_string())));
            assert!(pairs.contains(&("until".to_string(), "2026-02-01T00:00:00Z".to_string())));
        }
    }

    #[tokio::test]
    async fn reviews_are_extracted_across_multiple_pull_requests() {
        let pulls_path = "/repos/acme/widget/pulls";
        let routes = vec![
            route(
                pulls_path,
                200,
                json!([{ "number": 1 }, { "number": 7 }]).to_string(),
            ),
            route(
                "/repos/acme/widget/pulls/1/reviews",
                200,
                json!([{
                    "state": "APPROVED",
                    "user": { "login": "alice" },
                    "submitted_at": "2026-11-01T00:00:00Z"
                }])
                .to_string(),
            ),
            route(
                "/repos/acme/widget/pulls/7/reviews",
                200,
                json!([
                    { "state": "REQUEST_CHANGES", "user": { "login": "bob" } },
                    { "state": "COMMENT", "user": { "login": "carol" } }
                ])
                .to_string(),
            ),
        ];
        let (base, requests) = spawn_loopback(routes);
        let provider = ForgejoProvider::new(base, None).expect("provider");
        let reviews = provider
            .reviews(
                &[RepoRef::new("acme", "widget")],
                &TimeWindow::unbounded(),
                PageLimit::default(),
            )
            .await
            .expect("reviews");
        assert_eq!(reviews.len(), 3);
        assert_eq!(reviews[0].pr_number, 1);
        assert_eq!(reviews[0].reviewer, "alice");
        assert_eq!(reviews[0].state, "approved");
        assert_eq!(reviews[1].pr_number, 7);
        assert_eq!(reviews[1].reviewer, "bob");
        assert_eq!(reviews[1].state, "changes_requested");
        assert_eq!(reviews[2].state, "commented");

        let captured = requests.lock().expect("request capture lock").clone();
        let pulls_target = captured
            .iter()
            .find(|target| target.starts_with(pulls_path))
            .expect("captured pull-list request");
        assert!(query_pairs(pulls_target).contains(&("state".to_string(), "all".to_string())));
    }

    #[tokio::test]
    async fn lines_changed_uses_inline_stats_and_single_commit_fallback() {
        let detail_sha = sha(41);
        let commits_path = "/repos/acme/widget/commits";
        let routes = vec![
            route(
                commits_path,
                200,
                json!([
                    commit_entry(&sha(40), "alice", Some((3, 1))),
                    commit_entry(&detail_sha, "bob", None)
                ])
                .to_string(),
            ),
            route(
                &format!("/repos/acme/widget/git/commits/{detail_sha}"),
                200,
                json!({
                    "sha": detail_sha,
                    "stats": { "additions": 7, "deletions": 2, "total": 9 }
                })
                .to_string(),
            ),
        ];
        let (base, requests) = spawn_loopback(routes);
        let provider = ForgejoProvider::new(base, None).expect("provider");
        assert_eq!(
            provider
                .lines_changed(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default(),
                )
                .await
                .expect("lines"),
            LinesChanged {
                added: 10,
                removed: 3,
            }
        );
        let captured = requests.lock().expect("request capture lock").clone();
        assert!(captured
            .iter()
            .any(|target| target.contains(&format!("/git/commits/{detail_sha}"))));
    }

    #[tokio::test]
    async fn lines_changed_rejects_aggregate_overflow() {
        let commits_path = "/repos/acme/widget/commits";
        let routes = vec![route(
            commits_path,
            200,
            json!([
                commit_entry(&sha(1), "alice", Some((u64::MAX, 0))),
                commit_entry(&sha(2), "bob", Some((1, 0)))
            ])
            .to_string(),
        )];
        let (base, _) = spawn_loopback(routes);
        let provider = ForgejoProvider::new(base, None).expect("provider");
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
            other => panic!("expected response overflow error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_success_status_maps_to_request_error() {
        let routes = vec![route("/repos/acme/widget/commits", 500, "{}".to_string())];
        let (base, _) = spawn_loopback(routes);
        let provider = ForgejoProvider::new(base, None).expect("provider");
        assert!(matches!(
            provider
                .commits(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default(),
                )
                .await,
            Err(ProviderError::Request(_))
        ));
    }

    #[tokio::test]
    async fn invalid_json_maps_to_response_error() {
        let routes = vec![route(
            "/repos/acme/widget/commits",
            200,
            "not-json".to_string(),
        )];
        let (base, _) = spawn_loopback(routes);
        let provider = ForgejoProvider::new(base, None).expect("provider");
        assert!(matches!(
            provider
                .commits(
                    &[RepoRef::new("acme", "widget")],
                    &TimeWindow::unbounded(),
                    PageLimit::default(),
                )
                .await,
            Err(ProviderError::Response(_))
        ));
    }

    #[tokio::test]
    async fn empty_inputs_make_no_requests_and_return_defaults() {
        let (base, requests) = spawn_loopback(Vec::new());
        let provider = ForgejoProvider::new(format!("{base}/"), None).expect("provider");
        assert_eq!(
            provider
                .lines_changed(&[], &TimeWindow::unbounded(), PageLimit::default())
                .await
                .expect("empty"),
            LinesChanged::default()
        );
        assert!(provider
            .contributors(&[], &TimeWindow::unbounded(), PageLimit::default())
            .await
            .expect("empty")
            .is_empty());
        assert!(requests.lock().expect("request capture lock").is_empty());
    }

    #[test]
    fn documented_api_root_yields_exact_api_v1_request_path() {
        // Pin the documented config shape: `base_url` is the API v1 root,
        // including the `/api/v1` prefix, so request paths resolve under it.
        let provider =
            ForgejoProvider::new("https://git.example.org/api/v1", None).expect("provider");
        let request = provider
            .get("/repos/acme/widget/commits", &[])
            .build()
            .expect("request");
        assert_eq!(
            request.url().as_str(),
            "https://git.example.org/api/v1/repos/acme/widget/commits"
        );
    }

    #[test]
    fn provider_name_is_stable() {
        let provider = ForgejoProvider::new("http://127.0.0.1:1", None).expect("provider");
        assert_eq!(provider.name(), "forgejo");
    }
}
