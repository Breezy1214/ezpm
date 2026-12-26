use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::output;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeState {
    pub pid: u32,
    pub port: u16,
    pub project: PathBuf,
    pub ready: bool,
    /// `None` when serve runs in a terminal, where Rojo's output isn't read.
    pub studio_connected: Option<bool>,
    /// Set for a serve in the background.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<PathBuf>,
}

fn dir(project_dir: &Path) -> PathBuf {
    project_dir.join(".ezpm")
}

fn lock_path(project_dir: &Path) -> PathBuf {
    dir(project_dir).join("serve.lock")
}

fn state_path(project_dir: &Path) -> PathBuf {
    dir(project_dir).join("serve.json")
}

pub fn log_path(project_dir: &Path) -> PathBuf {
    dir(project_dir).join("serve.log")
}

pub fn create_dir(project_dir: &Path) -> io::Result<()> {
    let dir = dir(project_dir);
    std::fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(ignore, "*\n")?;
    }
    Ok(())
}

/// Unlike a PID file, the OS releases it even after a crash.
pub struct ServeLock {
    _file: File,
    state_path: PathBuf,
}

impl ServeLock {
    pub fn acquire(project_dir: &Path) -> io::Result<Option<Self>> {
        create_dir(project_dir)?;
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(project_dir))?;
        // `running` holds the lock for an instant while it looks, so one refusal proves nothing.
        for _ in 0..5 {
            match file.try_lock() {
                Ok(()) => {
                    let state_path = state_path(project_dir);
                    let _ = std::fs::remove_file(&state_path);
                    return Ok(Some(Self {
                        _file: file,
                        state_path,
                    }));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        Ok(None)
    }

    /// In place, because Windows can refuse to replace a file that is being read.
    fn publish(&self, state: &ServeState) -> io::Result<()> {
        std::fs::write(&self.state_path, serde_json::to_vec(state)?)
    }
}

impl Drop for ServeLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.state_path);
    }
}

pub struct Reporter {
    lock: Option<ServeLock>,
    state: ServeState,
    sync_sessions: u32,
}

impl Reporter {
    pub fn new(project_dir: &Path, state: ServeState) -> anyhow::Result<Self> {
        let lock = match ServeLock::acquire(project_dir) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) if state.log.is_some() => {
                anyhow::bail!("another ezpm serve is already running for this project")
            }
            Ok(None) => {
                output::warn("Another ezpm serve is already running for this project");
                None
            }
            Err(error) => {
                output::warn(&format!("Could not write .ezpm/: {error}"));
                None
            }
        };
        let reporter = Self {
            lock,
            state,
            sync_sessions: 0,
        };
        reporter.publish();
        Ok(reporter)
    }

    pub fn ready(&mut self) {
        self.state.ready = true;
        self.publish();
    }

    pub fn sync_session(&mut self, open: bool) {
        self.set_sync_sessions(if open {
            self.sync_sessions + 1
        } else {
            self.sync_sessions.saturating_sub(1)
        });
    }

    pub fn sync_sessions_ended(&mut self) {
        self.set_sync_sessions(0);
    }

    fn set_sync_sessions(&mut self, sessions: u32) {
        self.sync_sessions = sessions;
        let connected = sessions > 0;
        if self.state.studio_connected != Some(!connected) {
            return;
        }
        self.state.studio_connected = Some(connected);
        self.publish();
        let event = if connected {
            "studioConnected"
        } else {
            "studioDisconnected"
        };
        output::event(event, serde_json::json!({}));
    }

    fn publish(&self) {
        let Some(lock) = &self.lock else {
            return;
        };
        if let Err(error) = lock.publish(&self.state) {
            output::warn(&format!("Could not write .ezpm/serve.json: {error}"));
        }
    }
}

fn is_locked(project_dir: &Path) -> bool {
    File::open(lock_path(project_dir)).is_ok_and(|file| {
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    })
}

pub fn running(project_dir: &Path) -> Option<ServeState> {
    // A locked but unreadable state is being written right now.
    for _ in 0..5 {
        if !is_locked(project_dir) {
            return None;
        }
        let state = std::fs::read(state_path(project_dir))
            .ok()
            .and_then(|contents| serde_json::from_slice(&contents).ok());
        if state.is_some() {
            return state;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> ServeState {
        ServeState {
            pid: 7,
            port: 34872,
            project: "default.project.json".into(),
            ready: true,
            studio_connected: Some(false),
            log: None,
        }
    }

    #[test]
    fn state_is_visible_only_while_the_lock_is_held() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(running(dir.path()), None);

        let lock = ServeLock::acquire(dir.path()).unwrap().unwrap();
        lock.publish(&state()).unwrap();
        assert_eq!(running(dir.path()), Some(state()));
        assert!(ServeLock::acquire(dir.path()).unwrap().is_none());

        drop(lock);
        assert_eq!(running(dir.path()), None);
    }

    #[test]
    fn studio_stays_connected_until_its_last_session_ends() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut reporter = Reporter::new(dir.path(), state()).unwrap();
        let connected = || running(dir.path()).unwrap().studio_connected;

        reporter.sync_session(true);
        reporter.sync_session(true);
        reporter.sync_session(false);
        assert_eq!(connected(), Some(true));
        reporter.sync_session(false);
        assert_eq!(connected(), Some(false));

        reporter.sync_session(true);
        reporter.sync_sessions_ended();
        assert_eq!(connected(), Some(false));
    }

    #[test]
    fn a_serve_in_a_terminal_never_claims_to_know_about_studio() {
        let dir = tempfile::TempDir::new().unwrap();
        let unknown = ServeState {
            studio_connected: None,
            ..state()
        };
        let mut reporter = Reporter::new(dir.path(), unknown).unwrap();

        reporter.sync_sessions_ended();
        assert_eq!(running(dir.path()).unwrap().studio_connected, None);
    }

    #[test]
    fn state_left_by_a_crash_is_not_a_running_serve() {
        let dir = tempfile::TempDir::new().unwrap();
        create_dir(dir.path()).unwrap();
        std::fs::write(lock_path(dir.path()), "").unwrap();
        std::fs::write(
            state_path(dir.path()),
            serde_json::to_vec(&state()).unwrap(),
        )
        .unwrap();

        assert_eq!(running(dir.path()), None);

        let _lock = ServeLock::acquire(dir.path()).unwrap().unwrap();
        assert_eq!(
            running(dir.path()),
            None,
            "the old state must not come back"
        );
    }
}
