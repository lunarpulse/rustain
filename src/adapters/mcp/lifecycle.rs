//! MCP lifecycle helpers — connect, disconnect, shutdown.

use crate::adapters::mcp::client::McpClientAdapter;
use crate::adapters::mcp::error::McpError;
use futures::future::join_all;
use std::sync::Arc;
use tokio::time::{Duration, timeout};

/// Gracefully shut down one MCP client.
pub async fn shutdown_client(client: &McpClientAdapter) -> Result<(), McpError> {
    client.disconnect().await
}

/// Shutdown all MCP clients concurrently, with a five-second graceful budget
/// followed by a shared one-second forced reap budget.
pub async fn shutdown_all_clients(clients: &[Arc<McpClientAdapter>]) {
    if clients.is_empty() {
        return;
    }

    for client in clients {
        client.begin_shutdown();
    }
    join_all(clients.iter().map(|client| async move {
        match timeout(Duration::from_secs(5), shutdown_client(client)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(server = %client.server_id(), %error, "MCP shutdown failed");
                client.signal_shutdown();
            }
            Err(_) => {
                tracing::warn!(server = %client.server_id(), "MCP shutdown timed out; signalling remaining children");
                client.signal_shutdown();
            }
        }
        client.begin_shutdown();
        let outcome = client.force_stop_children(Duration::from_secs(1)).await;
        match outcome {
            super::client::ChildReap::Gone => tracing::debug!(server = %client.server_id(), "MCP children already gone"),
            super::client::ChildReap::Killed => tracing::info!(server = %client.server_id(), "MCP children killed"),
            super::client::ChildReap::Stuck => tracing::error!(server = %client.server_id(), "MCP child did not exit within the shutdown bound"),
            super::client::ChildReap::Unstopped => tracing::error!(server = %client.server_id(), "MCP child could not be stopped and may still be running"),
        }
    })).await;
}
