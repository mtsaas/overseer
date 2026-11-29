use std::sync::Arc;

use rmcp::ServiceExt;
use rmcp::transport::stdio;

use crate::auth::AuthProvider;
use crate::mcp::OverseerMcpServer;
use crate::service::OverseerService;

/// Runs Overseer as a stdio MCP server using the official `rmcp` stdio transport.
/// Authenticates once at startup using the supplied bearer token via `AuthProvider`.
pub async fn run_stdio_server(
    service: OverseerService,
    auth: Arc<dyn AuthProvider>,
    bearer_token: &str,
) -> anyhow::Result<()> {
    let principal = auth.authenticate(bearer_token).await?;
    tracing::info!(
        user = %principal.display_name,
        authority = ?principal.authority,
        provider = auth.name(),
        "Overseer rmcp stdio MCP server authenticated and ready"
    );

    let server = OverseerMcpServer::with_principal(service, principal);
    let running = server.serve(stdio()).await?;
    running.waiting().await?;
    Ok(())
}
