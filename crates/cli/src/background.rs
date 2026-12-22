//! A detached `dc` process that runs what `up` leaves for after `waitFor`.
//!
//! `up` orchestrates: it builds every [`Step`], and sends the ones that should run in the
//! background.
//!
//! The background process has two files, next to the compose override: a log of its output, and a
//! JSON state file. It keeps the state file locked until it exits. The lock is the source of truth
//! for whether it's running, as a process that crashes can't update its status.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, IsTerminal, Read, Seek, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use color_eyre::{Section, SectionExt};
use eyre::WrapErr;
use indexmap::IndexMap;
use rustix::process::{Pid, Signal};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::docker::probe::ProbeData;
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

/// The contents of the state file.
#[derive(Debug, Serialize, Deserialize)]
struct State {
    /// The PID doubles as the process group ID, so that `stop` can kill any children.
    pid: i32,
    status: Status,
}

impl State {
    /// The JSON is padded to this size, so that a single write always replaces the previous one in
    /// full, and nothing can read a partial update.
    const SIZE: usize = 64;

    /// The current process's state.
    fn new(status: Status) -> Self {
        Self {
            pid: rustix::process::getpid().as_raw_nonzero().get(),
            status,
        }
    }

    /// Returns `None` if nothing has been written yet.
    fn read(mut file: &File) -> Option<Self> {
        let mut json = String::new();
        file.rewind().ok()?;
        file.read_to_string(&mut json).ok()?;
        serde_json::from_str(&json).ok()
    }

    fn write(&self, mut file: &File) -> eyre::Result<()> {
        let mut json = serde_json::to_vec(self)?;
        json.resize(Self::SIZE, b' ');
        file.rewind()?;
        file.write_all(&json)?;
        Ok(())
    }
}

/// The paths to the files of a workspace's background process.
#[derive(Clone)]
pub(crate) struct Paths {
    state: PathBuf,
    log: PathBuf,
}

impl Paths {
    pub(crate) fn new(workspace: &Workspace<'_>) -> Self {
        let dir = workspace.state.project_working_dir();
        Self {
            state: dir.join(format!("{}-up.json", workspace.name)),
            log: dir.join(format!("{}-up.log", workspace.name)),
        }
    }

    /// The background process's status, or `None` if the last `up` didn't start one.
    pub(crate) fn status(&self) -> Option<Status> {
        self.open().ok()??.status()
    }

    /// Returns `None` if the last `up` didn't start a background process.
    pub(crate) fn open(&self) -> eyre::Result<Option<Process>> {
        let open = |path: &Path| match File::open(path) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).wrap_err_with(|| format!("failed to open {}", path.display())),
        };
        let (Some(state), Some(log)) = (open(&self.state)?, open(&self.log)?) else {
            return Ok(None);
        };
        Ok(Some(Process { state, log }))
    }
}

/// A handle for observing a background process.
///
/// It holds the files open, so it keeps referring to the same process even if another `up` starts
/// a new one.
pub(crate) struct Process {
    state: File,
    pub(crate) log: File,
}

impl Process {
    pub(crate) fn status(&self) -> Option<Status> {
        let status = State::read(&self.state)?.status;
        // Only check the lock if necessary, as doing so briefly locks the file.
        if status != Status::Running || self.state.try_lock_shared().is_err() {
            return Some(status);
        }
        let _ = self.state.unlock();

        // The process has exited. Read the status again, in case it finished since the first read.
        Some(match State::read(&self.state)?.status {
            Status::Running => Status::Failed,
            status => status,
        })
    }
}

/// The foreground process sends `Message`s to the background process.
///
/// It always sends N `Step`s, with at most one `Probe` among them, followed by a single `Done` so
/// the background process can tell whether the foreground process completed or died.
#[derive(Debug, Serialize, Deserialize)]
enum Message {
    Step(Box<Step>),
    /// Probe the container's environment, and use it for the steps that follow.
    Probe(Box<ProbeData>),
    Done,
}

/// The background process sends this once, when it has detached from the foreground process.
const STARTED: u8 = b'+';

/// What the background process is finishing up.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum Operation {
    Up,
    Destroy,
}

impl Operation {
    /// The message to show once the background process is done.
    pub(crate) fn message(self, workspace_name: &str, succeeded: bool) -> String {
        match (self, succeeded) {
            (Self::Up, true) => format!("Workspace {workspace_name} is fully set up"),
            (Self::Up, false) => format!("Setting up workspace {workspace_name} failed"),
            (Self::Destroy, true) => format!("Workspace {workspace_name} is fully destroyed"),
            (Self::Destroy, false) => format!("Destroying workspace {workspace_name} failed"),
        }
    }
}

/// The foreground process's handle to the background process, which is started when the first step
/// is sent to it.
///
/// The background process runs the steps it is sent in order, stopping if one fails.
pub(crate) struct Background<'a> {
    workspace: &'a Workspace<'a>,
    operation: Operation,
    connection: Option<Connection>,
    /// The names of the steps sent so far.
    sent: Vec<String>,
}

impl<'a> Background<'a> {
    /// Any previous background process must be [`stop`]ped before sending a step.
    pub(crate) fn new(workspace: &'a Workspace<'a>, operation: Operation) -> Self {
        Self {
            workspace,
            operation,
            connection: None,
            sent: Vec::new(),
        }
    }

    pub(crate) fn send(&mut self, step: Step) -> eyre::Result<()> {
        self.sent.push(step.name.clone());
        self.connection()?.send(step)?;
        Ok(())
    }

    /// Have the background process probe the container's environment, for the steps sent after this.
    pub(crate) fn send_probe(&mut self, probe: ProbeData) -> eyre::Result<()> {
        self.connection()?.write(&Message::Probe(Box::new(probe)))?;
        Ok(())
    }

    fn connection(&mut self) -> eyre::Result<&mut Connection> {
        let connection = match self.connection.take() {
            Some(connection) => connection,
            None => Connection::spawn(self.workspace, self.operation)?,
        };
        Ok(self.connection.insert(connection))
    }

    /// Tell the background process, if there is one, that there are no more steps.
    pub(crate) fn finish(self) -> eyre::Result<()> {
        let Some(connection) = self.connection else {
            return Ok(());
        };
        let sent = self.sent.join(", ");
        let name = &self.workspace.name;
        if connection.finish()? {
            tracing::info!(
                "Continuing in the background: {sent}. Follow along with `dc logs -f {name}`"
            );
        } else {
            tracing::warn!("Failed in the background: {sent}. See `dc logs {name}`");
        }
        Ok(())
    }
}

/// A connection to a running background process.
struct Connection {
    // Not a pipe; if the background process died, writing to a pipe would kill `up` with SIGPIPE.
    socket: UnixStream,
}

impl Connection {
    /// Start the workspace's background process.
    ///
    /// It notifies the current terminal, if there is one, when it finishes.
    fn spawn(workspace: &Workspace<'_>, operation: Operation) -> eyre::Result<Self> {
        let paths = Paths::new(workspace);
        let exe = std::env::current_exe().wrap_err("failed to find the current executable")?;
        let mut cmd = Command::new("/bin/sh");
        cmd
            // Close inherited file descriptors; otherwise `dc up` would hang until the background
            // process is done.
            //
            // This must be its own `exec`. With `exec cmd 3>&-`, bash 3.2 (`/bin/sh` on macOS) saves
            // a copy of each descriptor it closes, and `cmd` inherits the copies.
            .args([
                "-c",
                r#"exec 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&-; exec "$0" "$@""#,
            ])
            .arg(exe)
            .args(["run-background", &workspace.name])
            .arg(&paths.state)
            .arg(
                operation
                    .to_possible_value()
                    .expect("it has a value")
                    .get_name(),
            )
            // `destroy` may have removed the current directory.
            .current_dir(&workspace.state.project.path)
            .env_remove(SHELL_FD);

        Self::start(cmd, &paths.log, terminal()?)
    }

    fn start(mut cmd: Command, log: &Path, terminal: Option<OwnedFd>) -> eyre::Result<Self> {
        let file =
            File::create(log).wrap_err_with(|| format!("failed to create {}", log.display()))?;
        // `Running::start` takes the terminal from stdout, and then points stdout at the log.
        let stdout = match terminal {
            Some(terminal) => Stdio::from(terminal),
            None => Stdio::from(file.try_clone()?),
        };
        let (mut socket, background_socket) = UnixStream::pair()?;
        cmd.stdin(OwnedFd::from(background_socket))
            .stdout(stdout)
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
            let output = std::fs::read_to_string(log).unwrap_or_default();
            return Err(eyre::eyre!("the background process failed to start")
                .section(output.trim().to_owned().header("output:")));
        }
        Ok(Self { socket })
    }

    fn send(&mut self, step: Step) -> eyre::Result<bool> {
        self.write(&Message::Step(Box::new(step)))
    }

    /// Tell the background process that there are no more steps.
    fn finish(mut self) -> eyre::Result<bool> {
        self.write(&Message::Done)
    }

    /// Returns whether the background process is still there. If a step has failed, it has already
    /// reported that and exited, which must not make the foreground process fail too.
    fn write(&mut self, message: &Message) -> eyre::Result<bool> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        match self.socket.write_all(&line) {
            Ok(()) => Ok(true),
            Err(e) if matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => {
                Ok(false)
            }
            Err(e) => Err(e).wrap_err("failed to write to the background process"),
        }
    }
}

/// The terminal that any of the standard streams is connected to.
///
/// This clones the file descriptor rather than returning a path, as the path could refer to a
/// different terminal by the time it's used.
fn terminal() -> std::io::Result<Option<OwnedFd>> {
    let (stdin, stdout, stderr) = (std::io::stdin(), std::io::stdout(), std::io::stderr());
    let streams: [BorrowedFd<'_>; 3] = [stderr.as_fd(), stdin.as_fd(), stdout.as_fd()];
    streams
        .into_iter()
        .find(IsTerminal::is_terminal)
        .map(|fd| fd.try_clone_to_owned())
        .transpose()
}

/// The background process's own state, and its connection to the foreground process.
pub(crate) struct Running {
    state: File,
    /// The terminal to notify, if any.
    terminal: Option<File>,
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
        // Likewise for the terminal, if there is one. stderr is always the log.
        let stdout = std::io::stdout();
        let terminal = if stdout.is_terminal() {
            let terminal = stdout.as_fd().try_clone_to_owned()?;
            rustix::stdio::dup2_stdout(std::io::stderr())?;
            Some(File::from(terminal))
        } else {
            None
        };
        rustix::process::setsid().wrap_err("failed to detach from the terminal")?;

        State::new(Status::Running).write(&file)?;
        socket.write_all(&[STARTED])?;
        Ok(Self {
            state: file,
            terminal,
            messages: receive(socket)?,
        })
    }

    pub(crate) async fn run_steps(&mut self) -> eyre::Result<()> {
        let mut probed = IndexMap::new();
        while let Some(message) = self.messages.recv().await {
            match message? {
                Message::Step(mut step) => {
                    step.add_container_env(&probed);
                    step.run().await?;
                }
                Message::Probe(probe) => {
                    probed = probe
                        .run()
                        .await
                        .wrap_err("failed to probe the container's environment")?;
                }
                Message::Done => return Ok(()),
            }
        }
        eyre::bail!("`dc` exited before it had sent everything there is to run")
    }

    /// Record the final status, and send `message` to the terminal, if there is one.
    pub(crate) fn finish(self, status: Status, message: &str) -> eyre::Result<()> {
        State::new(status).write(&self.state)?;
        // Do this last, as it blocks if the terminal's output is paused. Ignore errors, as the
        // terminal may have been closed.
        if let Some(mut terminal) = self.terminal {
            let _ = terminal.write_all(notification(message).as_bytes());
        }
        Ok(())
    }
}

/// The escape codes for a desktop notification (OSC 9), followed by a bell for terminals that don't
/// support them.
///
/// These don't print anything or move the cursor, so they are safe to send while another program is
/// using the terminal.
fn notification(message: &str) -> String {
    let message: String = message.chars().filter(|c| !c.is_control()).collect();
    format!("\x1b]9;{message}\x1b\\\x07")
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

/// Stop the workspace's background process, if there is one, and remove its files.
///
/// Call this before recreating or removing containers; otherwise, the background process could fail
/// because of it, or run hooks for a workspace that no longer exists.
pub(crate) async fn stop(workspace: &Workspace<'_>) -> eyre::Result<()> {
    stop_at(&Paths::new(workspace))
        .await
        .wrap_err("failed to stop the previous background process")
}

async fn stop_at(paths: &Paths) -> eyre::Result<()> {
    let state = match File::open(&paths.state) {
        Ok(state) => state,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).wrap_err_with(|| format!("failed to open {}", paths.state.display()));
        }
    };

    let deadline = Instant::now() + STOP_TIMEOUT;
    let mut attempts = 0;
    let mut signalled = false;
    loop {
        match state.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        attempts += 1;
        // The lock is held, so the process is alive and the PID is current. Only trust that on the
        // second attempt, as `Process::status` may have held the lock on the first.
        if attempts > 1
            && !signalled
            && let Some(State { pid, .. }) = State::read(&state)
            && let Some(pid) = Pid::from_raw(pid)
        {
            tracing::info!("Stopping the previous background process");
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
            Err(e) if e.kind() != ErrorKind::NotFound => {
                tracing::warn!("failed to remove {}: {e}", path.display());
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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
        let paths = paths(dir.path());
        stop_at(&paths).await.unwrap();
        assert_eq!(paths.status(), None);
    }

    #[tokio::test]
    async fn stopping_a_finished_one_removes_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        std::fs::write(&paths.log, "done").unwrap();
        State::new(Status::Succeeded)
            .write(&File::create(&paths.state).unwrap())
            .unwrap();

        stop_at(&paths).await.unwrap();
        assert!(!paths.state.exists() && !paths.log.exists());
    }

    #[test]
    fn a_process_that_does_not_start_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 1"]);
        let err = Connection::start(cmd, &dir.path().join("log"), None)
            .err()
            .expect("it never says that it has");
        assert!(format!("{err:#}").contains("failed to start"), "{err:#}");
    }

    #[test]
    fn a_process_that_died_has_failed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        std::fs::write(&paths.log, "").unwrap();
        let state = File::create(&paths.state).unwrap();
        State::new(Status::Running).write(&state).unwrap();

        state.try_lock().unwrap();
        assert_eq!(paths.status(), Some(Status::Running));
        drop(state);
        assert_eq!(paths.status(), Some(Status::Failed));
    }

    #[test]
    fn a_shorter_status_overwrites_a_longer_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let state = File::create(&path).unwrap();
        for status in [Status::Succeeded, Status::Failed] {
            State::new(status).write(&state).unwrap();
            let read = State::read(&File::open(&path).unwrap()).unwrap();
            assert_eq!(read.status, status);
        }
    }

    #[test]
    fn notifications_cannot_contain_escape_codes() {
        assert_eq!(notification("a\x1b]0;b\x07c"), "\x1b]9;a]0;bc\x1b\\\x07");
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
    fn pair(dir: &Path) -> (Connection, Running) {
        let (socket, background_socket) = UnixStream::pair().unwrap();
        let connection = Connection { socket };
        let running = Running {
            state: File::create(dir.join("state")).unwrap(),
            terminal: None,
            messages: receive(background_socket).unwrap(),
        };
        (connection, running)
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
