//! Cross-process ownership of a session's live agent.
//!
//! The run lock covers a turn while it runs. A session's ACP agent (a Claude
//! Code process, say) outlives its turns: it stays up between them and can
//! keep background work going after one ends. A second goose server on the
//! same session store that loaded the session would start a second agent on
//! the same conversation. So while a server holds an agent for a session it
//! also holds an exclusive advisory lock on a file per session, and writes who
//! it is into that file so other servers can name the instance. The OS drops
//! the lock when the holder exits, so a crash leaves nothing stale behind.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const LOCK_DIR: &str = "agent-locks";

/// Set by the desktop app on the `goose serve` it starts: the launch time
/// (epoch milliseconds) that also picks the instance's window tint.
pub(crate) const LAUNCHED_AT_ENV: &str = "GOOSE_INSTANCE_LAUNCHED_AT";

// `holder` probes with a shared lock for an instant; an agent starting in that
// instant would otherwise be refused, so acquisition retries briefly.
const ACQUIRE_ATTEMPTS: u32 = 5;
const ACQUIRE_RETRY_DELAY: Duration = Duration::from_millis(5);

/// The goose server holding a session's agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentOwner {
    pub pid: u32,
    /// When the desktop app that started the server launched, in epoch
    /// milliseconds; absent for a server the app did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_at: Option<u64>,
}

impl AgentOwner {
    /// A holder that left no record: an older goose that only takes the run
    /// lock, or one still writing its record.
    pub(crate) fn unknown() -> Self {
        Self {
            pid: 0,
            launched_at: None,
        }
    }

    pub(crate) fn this_process() -> Self {
        Self {
            pid: std::process::id(),
            launched_at: std::env::var(LAUNCHED_AT_ENV)
                .ok()
                .and_then(|value| value.trim().parse().ok()),
        }
    }
}

pub(crate) fn lock_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(LOCK_DIR)
}

fn lock_path(dir: &Path, session_id: &str) -> PathBuf {
    let name: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join(format!("{name}.lock"))
}

fn open_lock_file(dir: &Path, session_id: &str) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    // The file is never deleted: unlinking a lock file while another process
    // has it open lets two processes each lock a different inode.
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path(dir, session_id))
}

/// Held for as long as this server has an agent for the session; dropping it
/// releases the lock.
#[derive(Debug)]
pub(crate) struct AgentLock {
    _file: File,
}

impl AgentLock {
    /// `Err(owner)` inside `Ok` when another process holds the session's agent.
    pub(crate) async fn try_acquire(
        dir: &Path,
        session_id: &str,
        owner: &AgentOwner,
    ) -> io::Result<Result<Self, AgentOwner>> {
        let mut file = open_lock_file(dir, session_id)?;
        for attempt in 1..=ACQUIRE_ATTEMPTS {
            match file.try_lock() {
                Ok(()) => {
                    write_owner(&mut file, owner)?;
                    return Ok(Ok(Self { _file: file }));
                }
                Err(TryLockError::WouldBlock) if attempt < ACQUIRE_ATTEMPTS => {
                    tokio::time::sleep(ACQUIRE_RETRY_DELAY).await;
                }
                Err(TryLockError::WouldBlock) => break,
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        Ok(Err(read_owner(&mut file)))
    }
}

fn write_owner(file: &mut File, owner: &AgentOwner) -> io::Result<()> {
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(&serde_json::to_vec(owner)?)?;
    file.flush()
}

/// The holder's own record; a file it has not finished writing reads as an
/// unknown process.
fn read_owner(file: &mut File) -> AgentOwner {
    let mut contents = String::new();
    let parsed = file
        .rewind()
        .and_then(|()| file.read_to_string(&mut contents))
        .ok()
        .and_then(|_| serde_json::from_str(&contents).ok());
    parsed.unwrap_or_else(AgentOwner::unknown)
}

/// The other process holding the session's agent, if one does. This process's
/// own agents are left out. An unreadable lock directory counts as free: the
/// probe only informs the UI, and acquisition still enforces exclusivity.
pub(crate) fn holder_elsewhere(dir: &Path, session_id: &str) -> Option<AgentOwner> {
    let mut file = File::open(lock_path(dir, session_id)).ok()?;
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            None
        }
        Err(TryLockError::WouldBlock) => {
            Some(read_owner(&mut file)).filter(|owner| owner.pid != std::process::id())
        }
        Err(TryLockError::Error(_)) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(pid: u32) -> AgentOwner {
        AgentOwner {
            pid,
            launched_at: Some(1_764_000_000_000),
        }
    }

    #[tokio::test]
    async fn a_second_holder_is_refused_and_told_who_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = AgentLock::try_acquire(dir.path(), "session-1", &owner(4242))
            .await
            .unwrap()
            .expect("the first holder gets the lock");

        let refused = AgentLock::try_acquire(dir.path(), "session-1", &owner(1))
            .await
            .unwrap()
            .expect_err("a second holder must be refused");
        assert_eq!(refused, owner(4242));

        drop(first);
        assert!(AgentLock::try_acquire(dir.path(), "session-1", &owner(1))
            .await
            .unwrap()
            .is_ok());
    }

    #[tokio::test]
    async fn holder_elsewhere_names_another_process_but_not_this_one() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(holder_elsewhere(dir.path(), "session-1"), None);

        let other = AgentLock::try_acquire(dir.path(), "session-1", &owner(4242))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(holder_elsewhere(dir.path(), "session-1"), Some(owner(4242)));
        drop(other);
        assert_eq!(holder_elsewhere(dir.path(), "session-1"), None);

        let _mine = AgentLock::try_acquire(dir.path(), "session-1", &AgentOwner::this_process())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(holder_elsewhere(dir.path(), "session-1"), None);
    }

    #[tokio::test]
    async fn sessions_lock_independently() {
        let dir = tempfile::tempdir().unwrap();
        let _first = AgentLock::try_acquire(dir.path(), "session-1", &owner(4242))
            .await
            .unwrap()
            .unwrap();
        assert!(
            AgentLock::try_acquire(dir.path(), "session-2", &owner(4242))
                .await
                .unwrap()
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_shorter_owner_record_replaces_a_longer_one() {
        let dir = tempfile::tempdir().unwrap();
        let long = AgentOwner {
            pid: 4_000_000_000,
            launched_at: Some(1_764_000_000_000),
        };
        drop(
            AgentLock::try_acquire(dir.path(), "session-1", &long)
                .await
                .unwrap()
                .unwrap(),
        );
        let short = AgentOwner {
            pid: 7,
            launched_at: None,
        };
        let _held = AgentLock::try_acquire(dir.path(), "session-1", &short)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(holder_elsewhere(dir.path(), "session-1"), Some(short));
    }
}
