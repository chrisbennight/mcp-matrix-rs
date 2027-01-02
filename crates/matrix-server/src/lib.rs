//! MCP server for the matrix render engine.
//!
//! Protocol `2026-07-28`, served over Streamable HTTP or, for a spawning client, over
//! stdio. All callers share engine state. HTTP callers are checked once the shared key is
//! configured.

pub mod files;
pub mod identity;
pub mod mcp;
pub mod state;
pub mod tools;

pub use state::{Engine, EngineError};
pub use tools::{FileValue, ToolError};

use mcp::{MatrixHandler, MediaBinaries};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::sync::Arc;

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
    // A large inline setting needs a larger request than the transport's own limit: the
    // media in base64 and 64 KiB for the rest of the call.
    let mut transport = StreamableHttpServerConfig::default();
    let inline = engine.limits.max_inline_bytes as usize / 3 * 4 + 64 * 1024;
    transport.max_request_body_bytes = transport.max_request_body_bytes.max(inline);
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
            transport
                .clone()
                .with_legacy_session_mode(false)
                .with_json_response(true)
                .with_allowed_hosts(allowed_hosts.clone()),
        )
    };

    let mut mcp = axum::Router::new()
        .route_service("/mcp", service_for(None))
        .route_service("/mcp/", service_for(None));
    if let Some(storage) = storage {
        mcp = mcp
            .route_service("/mcp/agw", service_for(Some(storage.clone())))
            .layer(axum::middleware::from_fn_with_state(
                storage,
                identity::authenticate,
            ));
    }
    let mut app = axum::Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .merge(mcp);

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
