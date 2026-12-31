# gitspin

Contribution tracking across git forges — GitHub and Forgejo today, both
read-only; GitLab planned. gitspin reports per-contributor commits, lines
added/removed, and PR reviews over a set of repos and a time window,
aggregatable across providers.

## Architecture

Provider-agnostic by construction:

```
crates/gitspin-core     Domain model: types, TimeWindow, config, and the
                        ContributionProvider trait. No forge knowledge, no I/O.
crates/gitspin-github   GitHub adapter: read-only REST implementation of the
                        trait. Pure response parsers are unit-tested offline.
crates/gitspin-forgejo  Forgejo adapter: read-only REST (API v1)
                        implementation of the trait, same offline parser tests.
crates/gitspin-cli      CLI + HTTP + MCP surfaces, projected by Hydra from
                        api/operations.yaml (single source of truth).
crates/gitspin-codegen  Thin shim over the pinned hydra-codegen library; writes
                        and checks the committed generated artifacts.
```

### Hydra is the sole projection mechanism

CLI, HTTP, and MCP surfaces are generated, never hand-written:

1. Declare operations in `crates/gitspin-cli/api/operations.yaml`.
2. Regenerate from `crates/gitspin-cli`:
   `cargo run --locked -p gitspin-codegen --bin gitspin-codegen -- write`.
   (Thin shim over the pinned `hydra-codegen` library — `cargo run -p`
   cannot select git-dependency packages directly.)
3. Commit the four generated artifacts under `crates/gitspin-cli/generated/`.
4. CI gates staleness: the same command with `check`.

`hydra-core`, `hydra-codegen`, and `hydra-mcp-http` are pinned as git
dependencies at the immutable `v0.4.0` tag. Tools are LLM-native but never
require an LLM: every surface is ordinary Rust with one dispatch function
(`gitspin_cli::execute_operation`).

## Provider status

| Provider | Status |
|----------|--------|
| GitHub   | Implemented (read-only: commits, contributors, lines changed, PR reviews) |
| GitLab   | Not implemented; requests return `NotImplemented` (HTTP 501) |
| Forgejo  | Implemented (read-only: commits, contributors, lines changed, PR reviews) |

## Usage

```bash
cargo run -p gitspin-cli --bin gitspin -- provider-info
cargo run -p gitspin-cli --bin gitspin -- list-contributors --provider github --owner TechGodHQ --repo gitspin
cargo run -p gitspin-cli --bin gitspin -- list-commits --provider github --owner TechGodHQ --repo gitspin \
  --since 2026-01-01T00:00:00Z
```

HTTP surface: `cargo run -p gitspin-cli --bin gitspin-http` (serves
`127.0.0.1:8943`).

MCP surface: the same process serves the generated tools over the stateless
MCP Streamable HTTP transport at `http://127.0.0.1:8943/mcp` (protocol
`2026-07-28`); any MCP client can use it. The runtime is
`hydra-mcp-http` and the tool schemas ship in
`crates/gitspin-cli/generated/mcp.json`. Requests that present an `Origin`
header are rejected (`OriginPolicy::RejectPresented`); the endpoint is bound
to loopback only.

## Authentication

GitHub requests are unauthenticated by default: the REST API allows 60
requests per hour and only public repositories. Set a personal access token
to lift those limits and read private repositories:

- `GITSPIN_GITHUB_TOKEN` — preferred.
- `GITHUB_TOKEN` — fallback, used when `GITSPIN_GITHUB_TOKEN` is unset or
  empty.

The token is read once at CLI/HTTP startup and sent as a bearer token; it is
never logged.

## Development

```bash
cargo build --locked --all-targets
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all -- --check
cd crates/gitspin-cli && cargo run --locked -p gitspin-codegen --bin gitspin-codegen -- check
```

## Roadmap

- GitLab adapter.
