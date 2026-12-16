use std::path::PathBuf;

use clap::Args;
use eyre::WrapErr;

use crate::background::Running;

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
        if result.is_ok() {
            tracing::info!("Workspace {} is fully set up.", self.workspace_name);
        }
        running.finish(result.is_ok())?;
        result
    }
}
