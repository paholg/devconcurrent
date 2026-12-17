use std::path::PathBuf;

use clap::Args;
use eyre::WrapErr;

use crate::background::{Operation, Running, Status};

/// Run the steps sent by a foreground `dc` process; see `background`
#[derive(Debug, Args)]
pub(crate) struct RunBackground {
    workspace_name: String,
    state: PathBuf,
    operation: Operation,
}

impl RunBackground {
    pub(crate) async fn run(self) -> eyre::Result<()> {
        let mut running = Running::start(&self.state)?;
        let result = running
            .run_steps()
            .await
            .wrap_err_with(|| format!("workspace: {}", self.workspace_name));
        let message = self.operation.message(&self.workspace_name, result.is_ok());
        // Print before recording the status, as `dc logs --follow` stops then.
        let status = match &result {
            Ok(()) => {
                tracing::info!("{message}.");
                Status::Succeeded
            }
            Err(err) => {
                crate::print_error(err);
                Status::Failed
            }
        };
        running.finish(status, &message)?;

        if result.is_err() {
            std::process::exit(1);
        }
        Ok(())
    }
}
