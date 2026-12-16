//! Prevents commands that create, recreate, or remove a workspace from running concurrently.

use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::Path;

use color_eyre::Section;
use eyre::WrapErr;

use crate::workspace::Workspace;

/// `up` and `destroy` hold this while they work on a workspace. Dropping it releases the lock.
///
/// The OS also releases the lock if the process dies, so it can't go stale. Child processes don't
/// inherit it.
///
/// The lock file is never removed. Otherwise, a process that had already opened it could lock the
/// removed file, while another process creates and locks a new one.
pub(crate) struct WorkspaceLock {
    _file: File,
}

impl WorkspaceLock {
    /// Acquire the lock, or fail immediately if another process holds it.
    pub(crate) fn acquire(workspace: &Workspace<'_>) -> eyre::Result<Self> {
        workspace.state.ensure_project_working_dir()?;
        let path = workspace
            .state
            .project_working_dir()
            .join(format!("{}.lock", workspace.name));
        Self::acquire_at(&path, &workspace.name)
    }

    fn acquire_at(path: &Path, workspace: &str) -> eyre::Result<Self> {
        let context = || format!("failed to lock {}", path.display());
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .wrap_err_with(context)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(held(path, workspace)),
            Err(TryLockError::Error(e)) => return Err(e).wrap_err_with(context),
        }
        // Replace the previous holder's PID.
        file.set_len(0).wrap_err_with(context)?;
        write!(file, "{}", std::process::id()).wrap_err_with(context)?;
        Ok(Self { _file: file })
    }
}

/// The error for when another process holds the lock.
fn held(path: &Path, workspace: &str) -> eyre::Report {
    // The holder may not have written its PID yet.
    let pid = std::fs::read_to_string(path)
        .ok()
        .and_then(|pid| pid.parse::<u32>().ok());
    let suffix = pid.map(|pid| format!(" (PID {pid})")).unwrap_or_default();
    let stop = pid.map_or_else(|| "stop it".into(), |pid| format!("`kill {pid}`"));
    eyre::eyre!("another `up` or `destroy` is already running for workspace '{workspace}'{suffix}")
        .suggestion(format!(
            "if it's stuck, {stop}, or remove {} to go ahead regardless",
            path.display()
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_can_hold_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ws.lock");
        let acquire = || WorkspaceLock::acquire_at(&path, "ws");

        // Longer than a real PID, to check that it is fully overwritten.
        std::fs::write(&path, "99999999999").unwrap();
        let lock = acquire().expect("nobody holds it");
        let err = acquire().err().expect("it's held").to_string();
        let pid = std::process::id();
        assert!(err.ends_with(&format!("'ws' (PID {pid})")), "{err}");

        drop(lock);
        let _lock = acquire().expect("it was released");
    }

    #[test]
    fn removing_the_file_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ws.lock");
        let acquire = || WorkspaceLock::acquire_at(&path, "ws");

        let stuck = acquire().unwrap();
        std::fs::remove_file(&path).unwrap();
        let _lock = acquire().expect("it was cleared");

        drop(stuck);
        assert!(acquire().is_err(), "the new one still holds it");
    }
}
