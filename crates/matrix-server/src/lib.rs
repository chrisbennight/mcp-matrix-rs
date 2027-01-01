//! MCP server for the matrix render engine.
//!
//! Protocol `2026-07-28`, served over Streamable HTTP or, for a spawning client, over
//! stdio. All callers share engine state. Only the optional S3 route verifies a gateway.

pub mod files;
pub mod identity;
pub mod mcp;
pub mod state;
pub mod tools;

pub use state::{Engine, EngineError};
pub use tools::{FileValue, ToolError};

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use mcp::{MatrixHandler, MediaBinaries};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::sync::Arc;

/// Reserve memory for a request body before it is read, until the call has its answer.
async fn reserve_memory(
    State(engine): State<Arc<Engine>>,
    request: Request,
    next: Next,
) -> Response {
    let length = request.headers().get(header::CONTENT_LENGTH);
    let bytes = match length.and_then(|value| value.to_str().ok()?.parse().ok()) {
        Some(bytes) => bytes,
        None if request.method() == Method::POST => max_request_bytes(&engine),
        None => 0,
    };
    let Some(_reserved) = engine.reserve_request(bytes).await else {
        let reason = format!("a {bytes}-byte request is larger than MATRIX_ASSET_MEMORY_MB");
        return (StatusCode::PAYLOAD_TOO_LARGE, reason).into_response();
    };
    next.run(request).await
}

/// Room for the largest source as base64 and the rest of the request, within the memory
/// that requests can reserve.
fn max_request_bytes(engine: &Engine) -> u64 {
    let source = engine.media_limits.max_source_bytes.saturating_mul(4) / 3;
    (source + state::MIB).min(engine.asset_memory_bytes)
}

/// The HTTP application: `/healthz` and the MCP transport at `/mcp`.
///
/// One constructor for the binary and wire-level tests, so both use the same assembly.
///
/// `allowed_hosts` is the complete `Host`-header allowlist for the MCP transport's
/// DNS-rebinding guard and must include each authority a client or proxy uses.
/// `/healthz` sits outside the guard.
pub fn router(
    engine: Arc<Engine>,
    binaries: MediaBinaries,
    allowed_hosts: Vec<String>,
    files: Option<Arc<files::FilePlane>>,
    storage: Option<Arc<files::s3::Storage>>,
) -> axum::Router {
    let service_for = |storage: Option<Arc<files::s3::Storage>>| {
        let mut handler =
            MatrixHandler::new(engine.clone(), binaries.clone()).with_files(files.clone());
        handler.storage = storage;
        StreamableHttpService::new(
            move || Ok(handler.clone()),
            LocalSessionManager::default().into(),
            // Stateless for every protocol version, not only for clients negotiating
            // 2026-07-28: this server keeps nothing per connection, so a session would be a
            // fiction the transport had to maintain.
            StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true)
                .with_allowed_hosts(allowed_hosts.clone())
                .with_max_request_body_bytes(
                    usize::try_from(max_request_bytes(&engine)).unwrap_or(usize::MAX),
                ),
        )
    };

    let reserve = axum::middleware::from_fn_with_state(engine.clone(), reserve_memory);
    let mut app = axum::Router::new()
        .route_service("/mcp", service_for(None))
        .route_service("/mcp/", service_for(None))
        .layer(reserve.clone())
        .route("/healthz", axum::routing::get(|| async { "ok" }));
    if let Some(storage) = storage {
        app = app.merge(
            axum::Router::new()
                .route_service("/mcp/agw", service_for(Some(storage.clone())))
                .layer(reserve)
                .layer(axum::middleware::from_fn_with_state(
                    storage,
                    identity::authenticate,
                )),
        );
    }

    // The ingest route rides the same listener as `/mcp` deliberately. A trusted
    // intermediary reuses the addresses it pinned for the MCP endpoint only when the
    // transfer descriptor names that same host, so one shared origin is both the
    // simplest arrangement and the best-supported one: the operator's existing TLS
    // boundary and `Host` allowlist already cover it.
    if let Some(plane) = files {
        app = app.merge(files::ingest_router(plane));
    }
    app
}
