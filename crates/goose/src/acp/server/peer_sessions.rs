use super::*;
use crate::agents::platform_extensions::SessionDriver;

impl AcpConnection {
    pub(crate) fn has_client(&self) -> bool {
        self.client_cx.get().is_some()
    }

    /// Runs turns through this connection's client, so the user watches them
    /// in the window the way they watch the orchestrator's sessions.
    pub(crate) fn session_driver(&self) -> Option<Arc<dyn SessionDriver>> {
        let connection = self.self_ref.get()?.clone();
        Some(Arc::new(session_driver::AcpSessionDriver::new(connection)))
    }

    pub(crate) async fn session_exists(&self, session_id: &str) -> bool {
        self.services
            .session_manager
            .get_session(session_id, false)
            .await
            .is_ok()
    }

    /// Opens a chat for a peer agent the way the client's New Chat does, so it
    /// gets the user's default provider, model, and extensions.
    pub(crate) async fn open_peer_session(
        &self,
        cwd: PathBuf,
        title: &str,
        client: &str,
    ) -> Result<String> {
        let cx = self
            .client_cx
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no client is connected"))?;
        let meta: Meta = [
            ("client".to_string(), serde_json::json!(client)),
            ("sessionTitle".to_string(), serde_json::json!(title)),
        ]
        .into_iter()
        .collect();
        let response = self
            .on_new_session(&cx, NewSessionRequest::new(cwd).meta(meta))
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(response.session_id.0.to_string())
    }
}
