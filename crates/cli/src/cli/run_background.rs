use std::path::PathBuf;

use clap::Args;
use eyre::WrapErr;

use crate::background::{Running, Status};

/// Run the steps sent by a foreground `dc` process; see `background`
#[derive(Debug, Args)]
pub(crate) struct RunBackground {
    workspace_name: String,
    state: PathBuf,
}

impl RunBackground {
    pub(crate) async fn run(self) -> eyre::Result<()> {
        let mut running = Running::start(&self.state)?;
        let result = running
            .run_steps()
            .await
            .wrap_err_with(|| format!("workspace: {}", self.workspace_name));
        let (status, message) = match &result {
            Ok(()) => {
                let message = format!("Workspace {} is fully set up", self.workspace_name);
                tracing::info!("{message}.");
                (Status::Succeeded, message)
            }
            Err(err) => {
                // Print this before recording the status, as `dc logs --follow` stops then.
                crate::print_error(err);
                let message = format!("Setting up workspace {} failed", self.workspace_name);
                (Status::Failed, message)
            }
        };
        running.finish(status, &message)?;

        if result.is_err() {
            std::process::exit(1);
        }
        Ok(())
    }
}
