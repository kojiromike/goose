//! Sessions that asked the user to look at them.
//!
//! An agent raises a session's hand when the user should open that session in
//! particular, for instance because another session told it to get the user's
//! attention. The desktop shows the hand until the user opens the session, so
//! the server only records when it went up; it never needs to hear that the
//! user looked. The record lives in this process: every connection reports it,
//! whichever one holds the session's agent.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaisedHand {
    pub session_id: String,
    /// Unix milliseconds.
    pub raised_at: i64,
    /// Why the session wants the user, in the agent's words.
    pub reason: Option<String>,
}

static RAISED_HANDS: LazyLock<Mutex<HashMap<String, RaisedHand>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn hands() -> std::sync::MutexGuard<'static, HashMap<String, RaisedHand>> {
    RAISED_HANDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Raise the session's hand now. Raising it again moves it to the new time and
/// reason, so a hand the user already answered goes back up.
pub fn raise(session_id: &str, reason: Option<String>) -> RaisedHand {
    let hand = RaisedHand {
        session_id: session_id.to_string(),
        raised_at: chrono::Utc::now().timestamp_millis(),
        reason: reason
            .map(|reason| reason.trim().to_string())
            .filter(|reason| !reason.is_empty()),
    };
    hands().insert(session_id.to_string(), hand.clone());
    hand
}

/// Lower the session's hand. Returns whether it was up.
pub fn lower(session_id: &str) -> bool {
    hands().remove(session_id).is_some()
}

/// Every raised hand, oldest first.
pub fn all() -> Vec<RaisedHand> {
    let mut all: Vec<RaisedHand> = hands().values().cloned().collect();
    all.sort_by_key(|hand| hand.raised_at);
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raise_records_and_lower_removes() {
        let id = "raised-hands-test-raise-lower";
        let hand = raise(id, Some("  look at the plan  ".into()));
        assert_eq!(hand.reason.as_deref(), Some("look at the plan"));
        assert!(all().iter().any(|h| h == &hand));

        assert!(lower(id));
        assert!(!lower(id));
        assert!(all().iter().all(|h| h.session_id != id));
    }

    #[test]
    fn blank_reason_is_dropped_and_raising_again_replaces() {
        let id = "raised-hands-test-replace";
        let first = raise(id, Some("   ".into()));
        assert_eq!(first.reason, None);

        let second = raise(id, Some("again".into()));
        let mine: Vec<_> = all().into_iter().filter(|h| h.session_id == id).collect();
        assert_eq!(mine, vec![second]);
        lower(id);
    }
}
