//! Model Context Protocol over Streamable HTTP (`/mcp`).
//!
//! The stdio server (`rustxng mcp`) serves one client per process. This module
//! mounts the same tools at `/mcp` on the HTTP listener so a remote agent can
//! reach them, with the session handling the protocol requires.
//!
//! Exposure is opt-in: `mcp.http = true` in the settings, because an MCP
//! endpoint hands an agent the same fetch capability as `read_page` and a
//! public instance should decide that deliberately. The endpoint still
//! validates destinations and honours robots.txt, and it is mounted on the
//! same listener as the rest of the API.

use std::sync::Arc;

use axum::Router;
use axum::response::IntoResponse;
use rmcp::transport::StreamableHttpService;
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;

use crate::aggregator::Searcher;
use crate::mcp::McpServer;

/// Path the MCP endpoint is mounted at.
pub const PATH: &str = "/mcp";

/// Build the router that serves MCP over Streamable HTTP.
///
/// `allowed_hosts` is the deployment's own authority list: the transport
/// refuses a `Host` header it was not told about, which is what keeps a
/// locally bound instance safe from DNS rebinding. An empty list keeps the
/// transport default (loopback only). `auth_token`, when set, additionally
/// requires `Authorization: Bearer <token>` on every request — the
/// endpoint hands a remote agent the same fetch capability as `read_page`,
/// so a public deployment must not answer anonymously.
pub fn router(searcher: Arc<Searcher>, allowed_hosts: Vec<String>, auth_token: String) -> Router {
    let mut config = StreamableHttpServerConfig::default();
    if !allowed_hosts.is_empty() {
        config = config.with_allowed_hosts(allowed_hosts);
    }
    let service = StreamableHttpService::new(
        move || McpServer::new(searcher.clone()).map_err(std::io::Error::other),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let router = Router::new().nest_service(PATH, service);
    if auth_token.is_empty() {
        router
    } else {
        router.layer(axum::middleware::from_fn(move |request, next| {
            bearer_gate(auth_token.clone(), request, next)
        }))
    }
}

/// Constant-time check so a wrong key's prefix leaks nothing through
/// response timing.
fn token_matches(header: &str, expected: &str) -> bool {
    let given = header.as_bytes();
    let want = format!("Bearer {expected}").into_bytes();
    given.len() == want.len()
        && given
            .iter()
            .zip(want.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

async fn bearer_gate(
    token: String,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let authorised = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| token_matches(value, &token));
    if authorised {
        next.run(request).await
    } else {
        (
            axum::http::StatusCode::UNAUTHORIZED,
            "Authorization: Bearer <token> is required",
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_endpoint_path_is_stable() {
        assert_eq!(PATH, "/mcp");
    }

    #[test]
    fn the_bearer_check_accepts_only_the_exact_token() {
        assert!(token_matches("Bearer s3cret", "s3cret"));
        assert!(!token_matches("Bearer s3cre", "s3cret"));
        assert!(!token_matches("Bearer s3cret ", "s3cret"));
        assert!(!token_matches("bearer s3cret", "s3cret"));
        assert!(!token_matches("s3cret", "s3cret"));
    }
}
