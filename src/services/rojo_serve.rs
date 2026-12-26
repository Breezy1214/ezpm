use anyhow::Result;
use std::path::Path;

use crate::output;
use crate::services::process_manager::{ForwardedLine, ProcessEvent, ProcessManager};

/// Rojo only logs sync sessions at debug level. An open connection to its port proves nothing:
/// the plugin also asks an idle server for its name, and keeps the connection open.
const LOG_LEVELS: &str = "info,rbx_cookie=off,librojo::web::api=debug";

pub async fn spawn(pm: &mut ProcessManager, port: u16, project: &Path) -> Result<()> {
    let mut command = tokio::process::Command::new("rojo");
    command
        .arg("serve")
        .arg(project)
        .args(["--port", &port.to_string()]);
    if output::is_json() {
        command.env("RUST_LOG", LOG_LEVELS);
    }
    pm.spawn("rojo", command, read_line).await
}

fn read_line(line: &str) -> ForwardedLine {
    ForwardedLine {
        event: sync_session_change(line).map(|open| ProcessEvent::SyncSession { open }),
        show: !line.starts_with("[DEBUG"),
    }
}

fn sync_session_change(line: &str) -> Option<bool> {
    if line.contains("WebSocket subscription established") {
        return Some(true);
    }
    [
        "WebSocket subscription closed by client",
        "closing WebSocket subscription",
        "WebSocket stream ended",
        "WebSocket error",
    ]
    .iter()
    .any(|closed| line.contains(closed))
    .then_some(false)
}

#[cfg(test)]
mod tests {
    use super::sync_session_change;

    #[test]
    fn reads_sync_sessions_from_rojo_logs() {
        let opened = "[DEBUG] WebSocket subscription established for session 5f1c";
        assert_eq!(sync_session_change(opened), Some(true));
        for closed in [
            "[DEBUG] WebSocket subscription closed by client",
            "[DEBUG] Message queue disconnected; closing WebSocket subscription",
            "[DEBUG] WebSocket stream ended",
            "[ERROR] WebSocket error: Connection reset without closing handshake",
        ] {
            assert_eq!(sync_session_change(closed), Some(false), "{closed}");
        }
        assert_eq!(
            sync_session_change("[DEBUG] Sending batch of messages over WebSocket subscription"),
            None
        );
    }
}
