//! gitspin CLI library: the handwritten part of the hydra project.
//!
//! `api/operations.yaml` is the single source of truth; the committed
//! artifacts under `generated/` are produced by `cargo run -p
//! gitspin-codegen --bin gitspin-codegen -- write` and gated by `-- check` in
//! CI. Every generated surface funnels into one dispatch:
//! [`execute_operation`].

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use clap::Parser;
use gitspin_core::{
    ContributionProvider, LinesChanged, PageLimit, ProviderConfig, ProviderError, RepoRef,
    TimeWindow,
};
use serde_json::Value;

pub mod generated {
    include!("../generated/http.rs");
}

pub mod generated_cli {
    include!("../generated/cli.rs");
}

/// Constant path to generated MCP tool schemas.
pub const GENERATED_MCP_JSON: &str = include_str!("../generated/mcp.json");

/// Shared application state: the active provider adapter.
#[derive(Clone)]
pub struct AppState {
    provider: Arc<dyn ContributionProvider>,
}

impl AppState {
    /// Build state from a provider configuration.
    ///
    /// # Errors
    /// When the adapter cannot be constructed (e.g. invalid HTTP client).
    pub fn from_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let provider: Arc<dyn ContributionProvider> = match config {
            ProviderConfig::GitHub { token } => {
                Arc::new(gitspin_github::GitHubProvider::new(token.clone())?)
            }
            ProviderConfig::Forgejo { base_url, token } => Arc::new(
                gitspin_forgejo::ForgejoProvider::new(base_url.clone(), token.clone())?,
            ),
            other => {
                return Err(ProviderError::NotImplemented(other.name().to_string()));
            }
        };
        Ok(Self { provider })
    }

    /// Build state from an arbitrary provider (tests, embedding).
    #[must_use]
    pub fn with_provider(provider: Arc<dyn ContributionProvider>) -> Self {
        Self { provider }
    }

    /// Active provider id.
    #[must_use]
    pub fn provider_name(&self) -> &'static str {
        self.provider.name()
    }
}

/// Typed operation error carrying an HTTP status, so every surface reports
/// the same status/message pair.
#[derive(Debug)]
pub struct OperationError {
    /// HTTP status for the HTTP surface.
    pub status: StatusCode,
    /// Human-readable message used on all surfaces.
    pub message: String,
}

impl std::fmt::Display for OperationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for OperationError {}

fn bad_request(message: String) -> OperationError {
    OperationError {
        status: StatusCode::BAD_REQUEST,
        message,
    }
}

fn provider_error(err: ProviderError) -> OperationError {
    let status = match &err {
        ProviderError::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
        _ => StatusCode::BAD_GATEWAY,
    };
    OperationError {
        status,
        message: err.to_string(),
    }
}

fn query_str(
    input: &generated::GeneratedOperationInput,
    key: &str,
) -> Result<String, OperationError> {
    input
        .query
        .get(key)
        .cloned()
        .ok_or_else(|| bad_request(format!("missing query parameter: {key}")))
}

fn query_opt(input: &generated::GeneratedOperationInput, key: &str) -> Option<String> {
    input.query.get(key).cloned()
}

/// Parse the optional `max_pages` bound for the four read operations.
///
/// Omitted means one upstream page. Non-numeric, zero and greater-than-ten
/// values are rejected with the same typed bad-request error the other
/// parameter checks use.
fn page_limit(input: &generated::GeneratedOperationInput) -> Result<PageLimit, OperationError> {
    let Some(raw) = query_opt(input, "max_pages") else {
        return Ok(PageLimit::default());
    };
    let parsed: u32 = raw.trim().parse().map_err(|_| {
        bad_request(format!(
            "max_pages must be an integer between 1 and 10: {raw}"
        ))
    })?;
    PageLimit::new(parsed).map_err(|err| bad_request(err.to_string()))
}

/// Flatten scalar CLI parameters into the generated string-query input.
///
/// Every generated surface funnels through one string-keyed query map, so
/// numeric parameters such as `max_pages` are stringified here and then parsed
/// by the dispatch with its own typed validation.
fn scalar_params(params: &Value) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let Some(object) = params.as_object() else {
        return out;
    };
    for (key, value) in object {
        let scalar = match value {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        };
        if let Some(scalar) = scalar {
            out.insert(key.clone(), scalar);
        }
    }
    out
}

/// The single dispatch every generated surface funnels through.
///
/// # Errors
/// Returns a typed [`OperationError`] for unknown operations, missing
/// parameters, unsupported providers, and provider failures.
pub async fn execute_operation(
    state: &AppState,
    operation: &str,
    input: generated::GeneratedOperationInput,
) -> Result<Value, OperationError> {
    let provider_param = input
        .query
        .get("provider")
        .cloned()
        .unwrap_or_else(|| state.provider_name().to_string());
    if provider_param != state.provider_name() {
        return Err(OperationError {
            status: StatusCode::NOT_IMPLEMENTED,
            message: format!(
                "provider '{provider_param}' is not available (active: {})",
                state.provider_name()
            ),
        });
    }
    if operation == "provider_info" {
        return Ok(serde_json::json!({
            "provider": state.provider_name(),
            "operations": ["list_contributors", "list_commits", "lines_changed", "list_reviews"],
        }));
    }
    let repo = RepoRef::new(query_str(&input, "owner")?, query_str(&input, "repo")?);
    let window = TimeWindow {
        since: query_opt(&input, "since"),
        until: query_opt(&input, "until"),
    };
    let pages = page_limit(&input)?;

    match operation {
        "list_contributors" => {
            let repos = vec![repo];
            let contributors = state
                .provider
                .contributors(&repos, &window, pages)
                .await
                .map_err(provider_error)?;
            serde_json::to_value(contributors)
                .map_err(|e| bad_request(format!("serialize failed: {e}")))
        }
        "list_commits" => {
            let repos = vec![repo];
            let commits = state
                .provider
                .commits(&repos, &window, pages)
                .await
                .map_err(provider_error)?;
            serde_json::to_value(commits).map_err(|e| bad_request(format!("serialize failed: {e}")))
        }
        "lines_changed" => {
            let repos = vec![repo];
            let lines: LinesChanged = state
                .provider
                .lines_changed(&repos, &window, pages)
                .await
                .map_err(provider_error)?;
            serde_json::to_value(lines).map_err(|e| bad_request(format!("serialize failed: {e}")))
        }
        "list_reviews" => {
            let repos = vec![repo];
            let reviews = state
                .provider
                .reviews(&repos, &window, pages)
                .await
                .map_err(provider_error)?;
            serde_json::to_value(reviews).map_err(|e| bad_request(format!("serialize failed: {e}")))
        }
        other => Err(bad_request(format!("unknown operation: {other}"))),
    }
}

/// HTTP adapter: run the operation and map typed errors to status codes.
///
/// # Panics
/// Never.
#[allow(clippy::unused_async)]
pub async fn execute_operation_http(
    state: &AppState,
    operation: &str,
    input: generated::GeneratedOperationInput,
) -> Response {
    match execute_operation(state, operation, input).await {
        Ok(value) => axum::Json(value).into_response(),
        Err(err) => (
            err.status,
            axum::Json(serde_json::json!({ "error": err.message })),
        )
            .into_response(),
    }
}

/// Build the provider configuration from the process environment.
///
/// GitHub credentials are read from `GITSPIN_GITHUB_TOKEN`, falling back to
/// `GITHUB_TOKEN` when the former is unset or empty. With neither variable
/// set, the GitHub provider stays unauthenticated (the default 60
/// requests/hour, public repositories only). The token value is never logged.
#[must_use]
pub fn provider_config_from_env() -> ProviderConfig {
    let token = std::env::var("GITSPIN_GITHUB_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .or_else(|| {
            std::env::var("GITHUB_TOKEN")
                .ok()
                .filter(|token| !token.is_empty())
        });
    ProviderConfig::GitHub { token }
}

/// Build the HTTP router for gitspin: the generated REST routes plus the
/// generated MCP tools mounted at `/mcp`, all on one listener.
///
/// # Errors
/// Returns an error when the generated MCP manifest cannot be served.
pub fn http_router(state: AppState) -> anyhow::Result<axum::Router> {
    let mcp = mcp_http_router(state.clone())?;
    Ok(generated::generated_router().with_state(state).merge(mcp))
}

/// HTTP entry: serve the generated routes and `/mcp` on localhost.
///
/// # Errors
/// Propagates listener/serve failures and MCP configuration errors.
pub async fn run_http() -> anyhow::Result<()> {
    let state = AppState::from_config(&provider_config_from_env())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let app = http_router(state)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8943").await?;
    println!("listening on http://127.0.0.1:8943");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Extract the generated parameter-location table used by the MCP dispatch.
/// The table is emitted by Hydra; no parameter-name inference is performed
/// here.
#[must_use]
pub fn mcp_locations(tools: &Value) -> Value {
    tools
        .get("locations")
        .and_then(|locations| locations.get("tools"))
        .cloned()
        .unwrap_or_else(|| tools.get("locations").cloned().unwrap_or(Value::Null))
}

/// Adapt a generated MCP tool call to the one gitspin operation dispatcher,
/// so MCP and REST share a single parameter-routing implementation.
///
/// # Errors
/// Returns the dispatcher error message when the call cannot be routed.
pub async fn dispatch_mcp_tool(
    state: &AppState,
    locations: &Value,
    name: String,
    args: Value,
) -> Result<Value, String> {
    let Some(args) = args.as_object() else {
        return Err("tool arguments must be an object".to_owned());
    };
    let mut path = std::collections::BTreeMap::new();
    let mut query = std::collections::BTreeMap::new();
    let mut body = Value::Null;
    let op_locations = locations
        .as_object()
        .and_then(|object| object.get(&name))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut body_map = serde_json::Map::new();
    for (key, location) in &op_locations {
        // Absent (or explicitly null) optional arguments stay absent: the
        // generated string-query map must not receive a literal "null", which
        // optional parsers such as `max_pages` and `since`/`until` would
        // otherwise reject as malformed input.
        let Some(value) = args.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        match location.as_str().unwrap_or("body") {
            "path" => {
                path.insert(key.clone(), value.as_str().unwrap_or_default().to_owned());
            }
            "query" => {
                query.insert(key.clone(), value.to_string().trim_matches('"').to_owned());
            }
            _ => {
                body_map.insert(key.clone(), value.clone());
            }
        }
    }
    if !body_map.is_empty() {
        body = Value::Object(body_map);
    }
    let input = generated::GeneratedOperationInput { path, query, body };
    execute_operation(state, &name, input)
        .await
        .map_err(|error| error.message)
}

/// Build the MCP-over-HTTP router for the generated tool manifest without
/// binding a listener.
///
/// # Errors
/// Returns an error when the generated MCP manifest is not a supported tool
/// manifest.
pub fn mcp_http_router(state: AppState) -> anyhow::Result<axum::Router> {
    let tools: Value = serde_json::from_str(GENERATED_MCP_JSON)?;
    let locations = mcp_locations(&tools);
    let config = hydra_mcp_http::ServerConfig::new(
        "gitspin",
        env!("CARGO_PKG_VERSION"),
        tools,
        hydra_mcp_http::OriginPolicy::RejectPresented,
    );
    let runtime = hydra_mcp_http::router(config, move |name, args| {
        let state = state.clone();
        let locations = locations.clone();
        async move { dispatch_mcp_tool(&state, &locations, name, args).await }
    })
    .map_err(|error| anyhow::anyhow!("mcp HTTP configuration error: {error}"))?;
    Ok(axum::Router::new().nest("/mcp", runtime))
}

/// CLI entry: parse args, dispatch through the same operation path.
///
/// # Errors
/// Propagates dispatch failures.
pub async fn run_cli() -> anyhow::Result<()> {
    #[derive(Parser)]
    #[command(name = "gitspin", about = "Contribution tracking across git forges")]
    struct Cli {
        #[command(subcommand)]
        command: generated_cli::GeneratedCommand,
    }

    let cli = Cli::parse();
    let state = AppState::from_config(&provider_config_from_env())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let operation = cli.command.operation_name();
    let params = cli.command.parameters_json();
    let input = generated::GeneratedOperationInput {
        path: std::collections::BTreeMap::new(),
        query: scalar_params(&params),
        body: Value::Null,
    };

    let value = execute_operation(&state, operation, input)
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitspin_core::{CommitSummary, ContributorSummary, ReviewSummary};
    use std::collections::BTreeMap;

    /// In-memory provider for dispatch tests.
    struct FixtureProvider;

    #[async_trait::async_trait]
    impl ContributionProvider for FixtureProvider {
        fn name(&self) -> &'static str {
            "github"
        }
        async fn contributors(
            &self,
            _repos: &[RepoRef],
            _window: &TimeWindow,
            _pages: PageLimit,
        ) -> Result<Vec<ContributorSummary>, ProviderError> {
            Ok(vec![ContributorSummary {
                login: "shiv".into(),
                commit_count: 3,
            }])
        }
        async fn commits(
            &self,
            _repos: &[RepoRef],
            _window: &TimeWindow,
            _pages: PageLimit,
        ) -> Result<Vec<CommitSummary>, ProviderError> {
            Ok(vec![CommitSummary {
                id: "abc".into(),
                author: Some("shiv".into()),
                message: "feat: bootstrap".into(),
                additions: 10,
                deletions: 2,
            }])
        }
        async fn lines_changed(
            &self,
            _repos: &[RepoRef],
            _window: &TimeWindow,
            _pages: PageLimit,
        ) -> Result<LinesChanged, ProviderError> {
            Ok(LinesChanged {
                added: 10,
                removed: 2,
            })
        }
        async fn reviews(
            &self,
            _repos: &[RepoRef],
            _window: &TimeWindow,
            _pages: PageLimit,
        ) -> Result<Vec<ReviewSummary>, ProviderError> {
            Ok(vec![ReviewSummary {
                pr_number: 1,
                reviewer: "alice".into(),
                state: "approved".into(),
                submitted_at: None,
            }])
        }
    }

    fn input(pairs: &[(&str, &str)]) -> generated::GeneratedOperationInput {
        generated::GeneratedOperationInput {
            path: BTreeMap::new(),
            query: pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            body: Value::Null,
        }
    }

    #[tokio::test]
    async fn provider_info_reports_adapter() {
        let state = AppState::with_provider(Arc::new(FixtureProvider));
        let value = execute_operation(&state, "provider_info", input(&[("provider", "github")]))
            .await
            .expect("dispatch");
        assert_eq!(value["provider"], "github");
    }

    #[tokio::test]
    async fn list_contributors_dispatches() {
        let state = AppState::with_provider(Arc::new(FixtureProvider));
        let value = execute_operation(
            &state,
            "list_contributors",
            input(&[
                ("provider", "github"),
                ("owner", "TechGodHQ"),
                ("repo", "gitspin"),
            ]),
        )
        .await
        .expect("dispatch");
        assert_eq!(value[0]["login"], "shiv");
        assert_eq!(value[0]["commit_count"], 3);
    }

    #[tokio::test]
    async fn lines_changed_dispatches() {
        let state = AppState::with_provider(Arc::new(FixtureProvider));
        let value = execute_operation(
            &state,
            "lines_changed",
            input(&[("provider", "github"), ("owner", "o"), ("repo", "r")]),
        )
        .await
        .expect("dispatch");
        assert_eq!(value["added"], 10);
        assert_eq!(value["removed"], 2);
    }

    #[tokio::test]
    async fn list_reviews_dispatches() {
        let state = AppState::with_provider(Arc::new(FixtureProvider));
        let value = execute_operation(
            &state,
            "list_reviews",
            input(&[("provider", "github"), ("owner", "o"), ("repo", "r")]),
        )
        .await
        .expect("dispatch");
        assert_eq!(value[0]["reviewer"], "alice");
    }

    #[tokio::test]
    async fn unknown_provider_is_rejected() {
        let state = AppState::with_provider(Arc::new(FixtureProvider));
        let err = execute_operation(
            &state,
            "list_commits",
            input(&[("provider", "gitlab"), ("owner", "o"), ("repo", "r")]),
        )
        .await
        .expect_err("should reject");
        assert_eq!(err.status, StatusCode::NOT_IMPLEMENTED);
    }

    #[tokio::test]
    async fn missing_params_are_bad_request() {
        let state = AppState::with_provider(Arc::new(FixtureProvider));
        let err = execute_operation(&state, "list_commits", input(&[("provider", "github")]))
            .await
            .expect_err("should reject");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_operation_is_rejected() {
        let state = AppState::with_provider(Arc::new(FixtureProvider));
        let err = execute_operation(&state, "nope", input(&[]))
            .await
            .expect_err("should reject");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn generated_mcp_manifest_is_embedded() {
        assert!(GENERATED_MCP_JSON.contains("list_contributors"));
    }

    #[test]
    fn cli_config_yaml_matches_provider_config() {
        let yaml = "provider:\n  type: github\n  token: null\nrepos: []\n";
        let cfg: gitspin_core::GitspinConfig = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(cfg.provider.name(), "github");
    }

    #[test]
    fn config_selects_forgejo_adapter() {
        let state = AppState::from_config(&ProviderConfig::Forgejo {
            base_url: "http://127.0.0.1:1/api/v1".into(),
            token: None,
        })
        .expect("forgejo adapter");
        assert_eq!(state.provider_name(), "forgejo");
    }

    #[test]
    fn gitlab_remains_not_implemented() {
        match AppState::from_config(&ProviderConfig::GitLab) {
            Err(ProviderError::NotImplemented(name)) => assert_eq!(name, "gitlab"),
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("gitlab must remain NotImplemented"),
        }
    }
    /// Provider that records the exact pagination bound each call receives.
    #[derive(Default)]
    struct RecordingProvider {
        limits: std::sync::Mutex<Vec<u32>>,
    }

    impl RecordingProvider {
        fn limits(&self) -> Vec<u32> {
            self.limits.lock().expect("limit capture lock").clone()
        }

        fn record(&self, pages: PageLimit) {
            self.limits
                .lock()
                .expect("limit capture lock")
                .push(pages.max_pages());
        }
    }

    #[async_trait::async_trait]
    impl ContributionProvider for RecordingProvider {
        fn name(&self) -> &'static str {
            "github"
        }
        async fn contributors(
            &self,
            _repos: &[RepoRef],
            _window: &TimeWindow,
            pages: PageLimit,
        ) -> Result<Vec<ContributorSummary>, ProviderError> {
            self.record(pages);
            Ok(Vec::new())
        }
        async fn commits(
            &self,
            _repos: &[RepoRef],
            _window: &TimeWindow,
            pages: PageLimit,
        ) -> Result<Vec<CommitSummary>, ProviderError> {
            self.record(pages);
            Ok(Vec::new())
        }
        async fn lines_changed(
            &self,
            _repos: &[RepoRef],
            _window: &TimeWindow,
            pages: PageLimit,
        ) -> Result<LinesChanged, ProviderError> {
            self.record(pages);
            Ok(LinesChanged::default())
        }
        async fn reviews(
            &self,
            _repos: &[RepoRef],
            _window: &TimeWindow,
            pages: PageLimit,
        ) -> Result<Vec<ReviewSummary>, ProviderError> {
            self.record(pages);
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn max_pages_defaults_to_one_page() {
        let provider = Arc::new(RecordingProvider::default());
        let state = AppState::with_provider(Arc::clone(&provider) as Arc<dyn ContributionProvider>);
        execute_operation(
            &state,
            "list_commits",
            input(&[("provider", "github"), ("owner", "o"), ("repo", "r")]),
        )
        .await
        .expect("dispatch without max_pages");
        assert_eq!(provider.limits(), vec![PageLimit::DEFAULT_MAX_PAGES]);
    }

    #[tokio::test]
    async fn max_pages_is_forwarded_to_the_provider() {
        let provider = Arc::new(RecordingProvider::default());
        let state = AppState::with_provider(Arc::clone(&provider) as Arc<dyn ContributionProvider>);
        for operation in [
            "list_contributors",
            "list_commits",
            "lines_changed",
            "list_reviews",
        ] {
            execute_operation(
                &state,
                operation,
                input(&[
                    ("provider", "github"),
                    ("owner", "o"),
                    ("repo", "r"),
                    ("max_pages", "10"),
                ]),
            )
            .await
            .expect("dispatch with max_pages=10");
        }
        assert_eq!(provider.limits(), vec![10, 10, 10, 10]);
    }

    #[tokio::test]
    async fn max_pages_rejects_out_of_range_and_non_numeric_values() {
        for raw in ["", "0", "11", "abc", "1.5", "-1", "99999999999"] {
            let provider = Arc::new(RecordingProvider::default());
            let state =
                AppState::with_provider(Arc::clone(&provider) as Arc<dyn ContributionProvider>);
            let err = execute_operation(
                &state,
                "list_reviews",
                input(&[
                    ("provider", "github"),
                    ("owner", "o"),
                    ("repo", "r"),
                    ("max_pages", raw),
                ]),
            )
            .await
            .expect_err("max_pages must be rejected");
            assert_eq!(
                err.status,
                StatusCode::BAD_REQUEST,
                "max_pages={raw:?} must be a typed bad request"
            );
            assert!(
                err.message.contains("max_pages"),
                "max_pages={raw:?} error names the parameter: {}",
                err.message
            );
            assert!(
                provider.limits().is_empty(),
                "rejected max_pages={raw:?} never reaches the provider"
            );
        }
    }

    #[test]
    fn scalar_params_stringifies_numeric_cli_values() {
        let params = serde_json::json!({
            "provider": "github",
            "max_pages": 7,
            "since": serde_json::Value::Null,
        });
        let flattened = scalar_params(&params);
        assert_eq!(
            flattened.get("provider").map(String::as_str),
            Some("github")
        );
        assert_eq!(flattened.get("max_pages").map(String::as_str), Some("7"));
        assert!(!flattened.contains_key("since"));
    }

    /// Serializes tests that read or write the process environment, which is
    /// global to the test binary.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn github_token(config: ProviderConfig) -> Option<String> {
        match config {
            ProviderConfig::GitHub { token } => token,
            other => panic!("expected the GitHub provider config, got {other:?}"),
        }
    }

    /// Serve exactly one HTTP request on a loopback socket, answering `[]`,
    /// and report the `Authorization` header value the client sent, if any.
    fn loopback_server() -> (String, std::thread::JoinHandle<Option<String>>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("loopback address");
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept request");
            let mut buf = [0_u8; 8192];
            let read = socket.read(&mut buf).expect("read request");
            let request = String::from_utf8_lossy(&buf[..read]);
            let authorization = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .map(|line| line["authorization:".len()..].trim().to_string());
            let body = "[]";
            write!(
                socket,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .expect("write response");
            socket.flush().expect("flush response");
            authorization
        });
        (format!("http://{addr}"), server)
    }

    async fn loopback_authorization(token: Option<String>) -> Option<String> {
        let (base, server) = loopback_server();
        let provider =
            gitspin_github::GitHubProvider::with_api_base(token, base).expect("provider");
        let commits = provider
            .commits(
                &[RepoRef::new("owner", "repo")],
                &TimeWindow {
                    since: None,
                    until: None,
                },
                PageLimit::default(),
            )
            .await
            .expect("commits");
        assert!(commits.is_empty());
        server.join().expect("loopback server")
    }

    #[test]
    fn env_precedence_prefers_gitspin_token_then_falls_back() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        std::env::set_var("GITSPIN_GITHUB_TOKEN", "preferred-token");
        std::env::set_var("GITHUB_TOKEN", "fallback-token");
        assert_eq!(
            github_token(provider_config_from_env()).as_deref(),
            Some("preferred-token")
        );

        std::env::set_var("GITSPIN_GITHUB_TOKEN", "");
        assert_eq!(
            github_token(provider_config_from_env()).as_deref(),
            Some("fallback-token")
        );

        std::env::remove_var("GITSPIN_GITHUB_TOKEN");
        std::env::remove_var("GITHUB_TOKEN");
    }

    #[tokio::test]
    async fn env_token_is_sent_as_bearer_authorization() {
        // Read the environment under the lock, then release it before any
        // await: the token is captured into the provider, so the request
        // cannot race with another test's environment edits.
        let token = {
            let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            std::env::set_var("GITSPIN_GITHUB_TOKEN", "loopback-token");
            std::env::remove_var("GITHUB_TOKEN");
            github_token(provider_config_from_env())
        };
        assert_eq!(token.as_deref(), Some("loopback-token"));
        assert_eq!(
            loopback_authorization(token).await,
            Some("Bearer loopback-token".to_string())
        );

        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        std::env::remove_var("GITSPIN_GITHUB_TOKEN");
    }

    #[tokio::test]
    async fn no_env_token_stays_unauthenticated() {
        let token = {
            let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            std::env::remove_var("GITSPIN_GITHUB_TOKEN");
            std::env::remove_var("GITHUB_TOKEN");
            github_token(provider_config_from_env())
        };
        assert!(token.is_none());
        assert_eq!(loopback_authorization(token).await, None);
    }
}
