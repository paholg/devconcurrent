use std::io::{BufRead, Write};

use clap::{Parser, Subcommand};
use clap_complete::engine::ArgValueCompleter;

use crate::{complete, state::State, workspace::Workspace};

mod compose;
mod destroy;
mod exec;
pub(crate) mod fwd;
mod go;
mod logs;
pub(crate) mod proxy;
mod run_background;
mod show;
mod status;
mod up;

const ABOUT: &str =
    "A tool for managing devcontainers, especially when combined with git worktrees";

#[derive(Debug, Parser)]
#[command(version, about = ABOUT)]
pub(crate) struct Cli {
    #[arg(
        short,
        long,
        global = true,
        help = "name of project [default: The DEVCONCURRENT_PROJECT variable, then `primaryProject`, then the first configured project]",
        add = ArgValueCompleter::new(complete::complete_project),
    )]
    pub(crate) project: Option<String>,

    #[arg(
        short,
        long,
        global = true,
        help = "name of workspace [default: current working directory]",
        add = ArgValueCompleter::new(complete::complete_workspace),
    )]
    pub(crate) workspace: Option<String>,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Commands {
    #[command()]
    Up(up::Up),
    #[command(hide = true)]
    RunBackground(run_background::RunBackground),
    #[command(visible_alias = "x")]
    Exec(exec::Exec),
    #[command(visible_alias = "f")]
    Fwd(fwd::Fwd),
    Logs(logs::Logs),
    #[command(visible_alias = "c")]
    Compose(compose::Compose),
    #[command()]
    Destroy(destroy::Destroy),
    Show(show::Show),
    #[command(visible_alias = "s")]
    Status(status::Status),
    #[command()]
    Go(go::Go),
    Proxy(proxy::Proxy),
}

/// Combine a command's positional workspace with the global `--workspace`.
pub(crate) fn either_workspace(
    positional: Option<String>,
    flag: Option<String>,
) -> eyre::Result<Option<String>> {
    match (positional, flag) {
        (Some(a), Some(b)) if a != b => {
            eyre::bail!("workspace given as both '{a}' and '{b}'")
        }
        (a, b) => Ok(a.or(b)),
    }
}

/// Check that the workspace is safe to tear down (clean git).
pub(crate) async fn safety_check(workspace: &Workspace<'_>, force: bool) -> eyre::Result<()> {
    if force {
        return Ok(());
    }

    if workspace.is_dirty().await? {
        eyre::bail!(
            "workspace '{}' has uncommitted changes (use --force to override)",
            workspace.name
        );
    }

    Ok(())
}

pub(crate) fn confirm() -> eyre::Result<bool> {
    eprint!("Proceed? [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().eq_ignore_ascii_case("y"))
}

impl Cli {
    pub(crate) async fn run(self) -> eyre::Result<()> {
        match self.command {
            Commands::Up(up) => up.run(self.project, self.workspace).await,
            Commands::RunBackground(run_background) => run_background.run().await,
            Commands::Exec(exec) => exec.run(self.project, self.workspace).await,
            Commands::Fwd(fwd) => fwd.run(self.project, self.workspace).await,
            Commands::Logs(logs) => logs.run(self.project, self.workspace).await,
            Commands::Compose(compose) => compose.run(self.project, self.workspace).await,
            Commands::Show(show) => show.run(self.project, self.workspace).await,
            Commands::Status(status) => status.run(self.project, self.workspace).await,
            Commands::Destroy(destroy) => destroy.run(self.project, self.workspace).await,
            Commands::Go(go) => go.run(self.project, self.workspace).await,
            Commands::Proxy(proxy) => proxy.run(self.project, self.workspace).await,
        }
    }
}
