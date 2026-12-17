use std::io::IsTerminal;
use std::os::unix::process::CommandExt;

use clap::Args;
use docker::ContainerStatus;
use eyre::eyre;
use indexmap::IndexMap;

use crate::background::{self, Status};
use crate::cli::State;
use crate::config::Config;
use crate::devcontainer::substitution;
use crate::docker::probe::{self, ProbeData};
use crate::state::DevcontainerState;

/// Exec into a running devcontainer
#[derive(Debug, Args)]
pub(crate) struct Exec {
    /// command to run [default: the container user's shell]
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    cmd: Vec<String>,
}

impl Exec {
    pub(crate) async fn run(
        self,
        project: Option<String>,
        workspace: Option<String>,
    ) -> eyre::Result<()> {
        let config = Config::load()?;
        let state = State::new(project, &config).await?;
        let workspace = state.resolve_workspace(workspace).await?;
        let devcontainer = state.devcontainer_for(&workspace.path)?;
        let devcontainer = &devcontainer;
        let workspace_full = workspace.devcontainer(devcontainer).await?;
        if workspace_full.status() != Some(ContainerStatus::Running) {
            return Err(eyre!(
                "workspace is not running: {}",
                workspace.path.display()
            ));
        }
        match background::Paths::new(&workspace).status() {
            Some(Status::Running) => tracing::warn!(
                "This workspace is still being set up; see `dc logs -f {}`",
                workspace.name
            ),
            Some(Status::Failed) => tracing::warn!(
                "Setting up this workspace failed; see `dc logs {}`",
                workspace.name
            ),
            Some(Status::Succeeded) | None => {}
        }
        let container_id = workspace_full.service_container_id()?;
        let container =
            probe::ContainerData::inspect(&devcontainer.docker().await?.client, container_id)
                .await?;
        let context = devcontainer
            .context(&workspace.path)
            .with_container_env(&container.env);
        let user = devcontainer
            .config
            .remote_user
            .as_ref()
            .map(|user| context.render_field("remoteUser", user))
            .transpose()?;
        let probed = ProbeData {
            container_id: container_id.to_owned(),
            user: user.clone(),
            container_env: container.env.clone(),
            kind: devcontainer.config.user_env_probe,
        }
        .run()
        .await?;
        let remote_env = remote_env(devcontainer, &context, probed)?;

        exec_interactive(
            container_id,
            devcontainer,
            &remote_env,
            &self.cmd,
            user.as_deref(),
        )
        .await
    }
}

/// Overlay devcontainer.json `remoteEnv` on the probed env, per the spec's merge
/// order. A `None` (spec `null`) emits `-e KEY=` (empty) downstream.
pub(crate) fn remote_env(
    devcontainer: &DevcontainerState,
    context: &substitution::Context<'_>,
    probed: IndexMap<String, String>,
) -> eyre::Result<IndexMap<String, Option<String>>> {
    let mut env: IndexMap<String, Option<String>> =
        probed.into_iter().map(|(k, v)| (k, Some(v))).collect();
    for (key, template) in &devcontainer.config.remote_env {
        let value = template
            .as_ref()
            .map(|t| context.render_field(&format!("remoteEnv.{key}"), t))
            .transpose()?;
        env.insert(key.clone(), value);
    }
    Ok(env)
}

/// True when stdin is a terminal and we are its foreground process group.
/// A backgrounded run (`dc x cmd &`) still has a terminal on stdin, but
/// attaching it with `-it` makes docker read the tty and set raw mode from
/// the background, stopping the job with SIGTTIN/SIGTTOU.
fn stdin_is_foreground_terminal() -> bool {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return false;
    }
    rustix::termios::tcgetpgrp(&stdin).is_ok_and(|fg| fg == rustix::process::getpgrp())
}

/// `user` is the rendered `remoteUser`. With no command on the CLI, we run the
/// container user's shell.
pub(crate) async fn exec_interactive(
    container_id: &str,
    devcontainer: &DevcontainerState,
    remote_env: &IndexMap<String, Option<String>>,
    cmd_args: &[String],
    user: Option<&str>,
) -> eyre::Result<()> {
    let mut cmd = std::process::Command::new("docker");
    cmd.arg("exec");
    if stdin_is_foreground_terminal() {
        cmd.arg("-it");
    }

    if let Some(u) = user {
        cmd.args(["-u", u]);
    }
    cmd.arg("-w").arg(&devcontainer.workspace_folder);

    for (k, v) in remote_env {
        // null in remoteEnv means "unset" per spec; we can't truly unset PID-1-inherited vars via
        // `docker exec`, so set to empty string — closer to intent than the reference's literal
        // "null" stringification.
        cmd.arg("-e")
            .arg(format!("{k}={}", v.as_deref().unwrap_or("")));
    }

    cmd.arg(container_id);

    if cmd_args.is_empty() {
        // The probe usually hands us `SHELL` already; only ask the container when it doesn't.
        let default_shell = match remote_env.get("SHELL").and_then(Option::as_deref) {
            Some(shell) if !shell.is_empty() => shell.to_string(),
            _ => probe::resolve_user_shell(container_id, user).await?,
        };
        cmd.arg(default_shell);
    } else {
        cmd.args(cmd_args);
    }

    // Restore cursor visibility — indicatif hides it for spinners and exec()
    // replaces the process before indicatif's cleanup can run.
    let _ = crossterm::execute!(std::io::stderr(), crossterm::cursor::Show);

    Err(cmd.exec().into())
}
