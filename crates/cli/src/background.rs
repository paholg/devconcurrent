//! A detached `dc` process that runs what `up` leaves for after `waitFor`.
//!
//! `up` orchestrates: it builds every [`Step`], and sends the ones that should run in the
//! background.
//!
//! The background process has two files, next to the compose override: a log of its output, and a
//! JSON state file. It keeps the state file locked until it exits. The lock is the source of truth
//! for whether it's running, as a process that crashes can't update its status.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use color_eyre::{Section, SectionExt};
use eyre::WrapErr;
use rustix::process::{Pid, Signal};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::helpers::SHELL_FD;
use crate::step::Step;
use crate::workspace::Workspace;

/// How long to wait for the background process to send [`STARTED`].
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the background process to exit once killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Status {
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
struct Contents {
    /// The PID doubles as the process group ID, so that `stop` can kill any children.
    pid: i32,
    status: Status,
}

struct Paths {
    state: PathBuf,
    log: PathBuf,
}

impl Paths {
    fn new(workspace: &Workspace<'_>) -> Self {
        let dir = workspace.state.project_working_dir();
        Self {
            state: dir.join(format!("{}-up.json", workspace.name)),
            log: dir.join(format!("{}-up.log", workspace.name)),
        }
    }
}

/// The foreground process sends `Message`s to the background process.
///
/// It always sends N `Step`s followed by a single `Done` so the background process can tell whether
/// the foreground process completed or died.
#[derive(Debug, Serialize, Deserialize)]
enum Message {
    Step(Box<Step>),
    Done,
}

/// The background process sends this once, when it has detached from the foreground process.
const STARTED: u8 = b'+';

/// The foreground process's handle to the background process.
///
/// The background process runs the steps it is sent in order, stopping if one fails.
pub(crate) struct Background {
    // Not a pipe; if the background process died, writing to a pipe would kill `up` with SIGPIPE.
    socket: UnixStream,
    log: PathBuf,
}

impl Background {
    /// Start the workspace's background process. Any previous one must be [`stop`]ped first.
    pub(crate) fn spawn(workspace: &Workspace<'_>) -> eyre::Result<Self> {
        let paths = Paths::new(workspace);
        let exe = std::env::current_exe().wrap_err("failed to find the current executable")?;
        let mut cmd = Command::new("/bin/sh");
        cmd
            // Close inherited file descriptors; otherwise `dc up` would hang until the background
            // process is done.
            .args(["-c", r#"exec "$0" "$@" 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&-"#])
            .arg(exe)
            .args(["run-background", &workspace.name])
            .arg(&paths.state)
            .env_remove(SHELL_FD);

        Self::start(cmd, paths.log)
    }

    fn start(mut cmd: Command, log: PathBuf) -> eyre::Result<Self> {
        let file =
            File::create(&log).wrap_err_with(|| format!("failed to create {}", log.display()))?;
        let (mut socket, background_socket) = UnixStream::pair()?;
        cmd.stdin(OwnedFd::from(background_socket))
            .stdout(file.try_clone()?)
            .stderr(file)
            .spawn()
            .wrap_err("failed to start the background process")?;
        // `cmd` still holds `background_socket`. Close it, so that reads fail if the background
        // process dies.
        drop(cmd);

        // Block until the background process sends `STARTED`.
        socket.set_read_timeout(Some(START_TIMEOUT))?;
        let mut received = [0];
        let result = socket.read_exact(&mut received);
        if result.is_err() || received != [STARTED] {
            let output = std::fs::read_to_string(&log).unwrap_or_default();
            return Err(eyre::eyre!("the background process failed to start")
                .section(output.trim().to_owned().header("output:")));
        }
        Ok(Self { socket, log })
    }

    pub(crate) fn send(&mut self, step: Step) -> eyre::Result<()> {
        self.write(&Message::Step(Box::new(step)))
    }

    /// Tell the background process that there are no more steps. Returns the path to its log.
    pub(crate) fn finish(mut self) -> eyre::Result<PathBuf> {
        self.write(&Message::Done)?;
        Ok(self.log)
    }

    fn write(&mut self, message: &Message) -> eyre::Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        self.socket
            .write_all(&line)
            .wrap_err("failed to write to the background process")
    }
}

/// The background process's own state, and its connection to the foreground process.
pub(crate) struct Running {
    state: File,
    messages: UnboundedReceiver<eyre::Result<Message>>,
}

impl Running {
    /// Lock the state file, and detach from the foreground process.
    pub(crate) fn start(state: &Path) -> eyre::Result<Self> {
        let context = || format!("failed to lock {}", state.display());
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(state)
            .wrap_err_with(context)?;
        file.try_lock().wrap_err_with(context)?;

        // Steps inherit stdin, so replace it to keep the socket from them.
        let mut socket = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
        rustix::process::setsid().wrap_err("failed to detach from the terminal")?;

        write_state(&file, Status::Running)?;
        socket.write_all(&[STARTED])?;
        Ok(Self {
            state: file,
            messages: receive(socket)?,
        })
    }

    pub(crate) async fn run_steps(&mut self) -> eyre::Result<()> {
        while let Some(message) = self.messages.recv().await {
            match message? {
                Message::Step(step) => step.run().await?,
                Message::Done => return Ok(()),
            }
        }
        eyre::bail!("`dc` exited before it had sent everything there is to run")
    }

    pub(crate) fn finish(self, succeeded: bool) -> eyre::Result<()> {
        let status = if succeeded {
            Status::Succeeded
        } else {
            Status::Failed
        };
        write_state(&self.state, status)
    }
}

/// Queue messages as they arrive, so that the foreground process never has to wait for a step to
/// finish.
fn receive(socket: UnixStream) -> eyre::Result<UnboundedReceiver<eyre::Result<Message>>> {
    socket.set_nonblocking(true)?;
    let mut lines = BufReader::new(tokio::net::UnixStream::from_std(socket)?).lines();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(line) = lines.next_line().await.transpose() {
            let message = line
                .map_err(eyre::Report::from)
                .and_then(|line| Ok(serde_json::from_str(&line)?));
            let failed = message.is_err();
            if tx.send(message).is_err() || failed {
                break;
            }
        }
    });
    Ok(rx)
}

fn write_state(mut state: &File, status: Status) -> eyre::Result<()> {
    let contents = serde_json::to_vec(&Contents {
        pid: rustix::process::getpid().as_raw_nonzero().get(),
        status,
    })?;
    state.set_len(0)?;
    state.rewind()?;
    state.write_all(&contents)?;
    Ok(())
}

/// Stop the workspace's background process, if there is one, and remove its files.
///
/// Call this before recreating or removing containers; otherwise, the background process could fail
/// because of it, or run hooks for a workspace that no longer exists.
pub(crate) async fn stop(workspace: &Workspace<'_>) -> eyre::Result<()> {
    stop_at(&Paths::new(workspace))
        .await
        .wrap_err("failed to stop the previous `up`, still running in the background")
}

async fn stop_at(paths: &Paths) -> eyre::Result<()> {
    let mut state = match File::open(&paths.state) {
        Ok(state) => state,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).wrap_err_with(|| format!("failed to open {}", paths.state.display()));
        }
    };

    let deadline = Instant::now() + STOP_TIMEOUT;
    let mut signalled = false;
    loop {
        match state.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        // The lock is held, so the process is alive and the PID is current.
        if !signalled && let Some(pid) = read_pid(&mut state) {
            tracing::info!("Stopping the previous `up`, still running in the background");
            match rustix::process::kill_process_group(pid, Signal::TERM) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => signalled = true,
                Err(e) => return Err(e.into()),
            }
        }
        if Instant::now() > deadline {
            eyre::bail!("timed out waiting on {}", paths.state.display());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    for path in [&paths.log, &paths.state] {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!("failed to remove {}: {e}", path.display());
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_pid(state: &mut File) -> Option<Pid> {
    let mut contents = String::new();
    state.rewind().ok()?;
    state.read_to_string(&mut contents).ok()?;
    let contents: Contents = serde_json::from_str(&contents).ok()?;
    Pid::from_raw(contents.pid)
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use super::*;
    use crate::devcontainer::lifecycle_command::LifecycleCommand;
    use crate::run::cmd::Cmd;
    use crate::step::Target;

    fn paths(dir: &Path) -> Paths {
        Paths {
            state: dir.join("ws-up.json"),
            log: dir.join("ws-up.log"),
        }
    }

    #[tokio::test]
    async fn nothing_to_stop() {
        let dir = tempfile::tempdir().unwrap();
        stop_at(&paths(dir.path())).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_a_finished_one_removes_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        std::fs::write(&paths.log, "done").unwrap();
        write_state(&File::create(&paths.state).unwrap(), Status::Succeeded).unwrap();

        stop_at(&paths).await.unwrap();
        assert!(!paths.state.exists() && !paths.log.exists());
    }

    #[test]
    fn a_process_that_does_not_start_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 1"]);
        let err = Background::start(cmd, dir.path().join("log"))
            .err()
            .expect("it never says that it has");
        assert!(format!("{err:#}").contains("failed to start"), "{err:#}");
    }

    fn touch(path: &Path) -> Step {
        Step {
            name: "touch".to_owned(),
            command: LifecycleCommand::Single(Cmd::Shell(format!("touch {}", path.display()))),
            target: Target::Host {
                dir: "/".into(),
                env: IndexMap::new(),
            },
        }
    }

    /// Both ends of the connection, without spawning a process.
    fn pair(dir: &Path) -> (Background, Running) {
        let (socket, background_socket) = UnixStream::pair().unwrap();
        let background = Background {
            socket,
            log: dir.join("log"),
        };
        let running = Running {
            state: File::create(dir.join("state")).unwrap(),
            messages: receive(background_socket).unwrap(),
        };
        (background, running)
    }

    #[tokio::test]
    async fn steps_run_until_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (mut background, mut running) = pair(dir.path());
        let [first, missing, last] = ["first", "missing/file", "last"].map(|f| dir.path().join(f));
        for path in [&first, &missing, &last] {
            background.send(touch(path)).unwrap();
        }
        background.finish().unwrap();

        let _ = running.run_steps().await.expect_err("the second one fails");
        assert!(first.exists());
        assert!(!last.exists());
    }

    #[tokio::test]
    async fn a_sender_that_dies_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut background, mut running) = pair(dir.path());
        let path = dir.path().join("file");
        background.send(touch(&path)).unwrap();
        drop(background);

        let _ = running.run_steps().await.expect_err("it never said `Done`");
        assert!(path.exists());
    }
}
