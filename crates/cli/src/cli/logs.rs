use std::io::Write;
use std::time::Duration;

use clap::Args;
use clap_complete::ArgValueCompleter;

use crate::background::{Paths, Process, Status};
use crate::cli::{State, either_workspace};
use crate::complete::complete_workspace;
use crate::config::Config;

/// Show the output of the commands that `up` or `destroy` runs in the background
#[derive(Debug, Args)]
pub(crate) struct Logs {
    /// Keep printing until the commands finish; exits with an error if they fail
    #[arg(short, long)]
    follow: bool,

    /// Workspace name
    #[arg(value_name = "WORKSPACE", add = ArgValueCompleter::new(complete_workspace))]
    workspace_name: Option<String>,
}

impl Logs {
    pub(crate) async fn run(
        self,
        project: Option<String>,
        workspace: Option<String>,
    ) -> eyre::Result<()> {
        let config = Config::load()?;
        let state = State::new(project, &config).await?;
        let workspace = state
            .resolve_workspace(either_workspace(self.workspace_name, workspace)?)
            .await?;
        let Some(mut process) = Paths::new(&workspace).open()? else {
            eyre::bail!(
                "nothing has run in the background for workspace '{}'",
                workspace.name
            );
        };

        if !self.follow {
            return print(&mut process);
        }
        loop {
            // Check this before printing, so that the last print includes all of the output.
            let status = process.status();
            print(&mut process)?;
            match status {
                Some(Status::Running) => tokio::time::sleep(Duration::from_millis(100)).await,
                Some(Status::Succeeded) => return Ok(()),
                Some(Status::Failed) | None => {
                    eyre::bail!(
                        "the background commands of workspace '{}' failed",
                        workspace.name
                    )
                }
            }
        }
    }
}

/// Print any output since the last call.
fn print(process: &mut Process) -> eyre::Result<()> {
    let mut stdout = std::io::stdout().lock();
    std::io::copy(&mut process.log, &mut stdout)?;
    stdout.flush()?;
    Ok(())
}
