use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use tokio::sync::Mutex;

/// Which goose session holds each A2A `contextId`, kept on disk so a peer's
/// follow-up continues the same chat after goose restarts.
pub(super) struct ContextSessions {
    path: PathBuf,
    sessions: Mutex<HashMap<String, String>>,
}

impl ContextSessions {
    pub(super) fn load(path: PathBuf) -> Self {
        let sessions = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            sessions: Mutex::new(sessions),
        }
    }

    pub(super) async fn session_for(&self, context_id: &str) -> Option<String> {
        self.sessions.lock().await.get(context_id).cloned()
    }

    pub(super) async fn remember(&self, context_id: &str, session_id: &str) -> Result<()> {
        let mut sessions = self.sessions.lock().await;
        sessions.insert(context_id.to_string(), session_id.to_string());
        let staged = self.path.with_extension("json.tmp");
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&staged, serde_json::to_vec_pretty(&*sessions)?)?;
        std::fs::rename(&staged, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn remembered_sessions_survive_a_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a2a").join("contexts.json");

        let contexts = ContextSessions::load(path.clone());
        assert_eq!(contexts.session_for("ctx-1").await, None);
        contexts.remember("ctx-1", "20261202_1").await.unwrap();

        let reloaded = ContextSessions::load(path);
        assert_eq!(
            reloaded.session_for("ctx-1").await.as_deref(),
            Some("20261202_1")
        );
    }
}
