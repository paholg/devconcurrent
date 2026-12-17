use std::path::PathBuf;

use eyre::WrapErr;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::devcontainer::lifecycle_command::LifecycleCommand;

/// A lifecycle command or hook, with everything needed to run it, so that it can be sent to the
/// background process.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Step {
    /// The config property, used to name the command in output and errors.
    pub(crate) name: String,
    pub(crate) command: LifecycleCommand,
    pub(crate) target: Target,
}

/// Where a step runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Target {
    Host {
        dir: PathBuf,
        /// Set on top of the inherited environment.
        env: IndexMap<String, String>,
    },
    Container {
        id: String,
        service: String,
        user: Option<String>,
        workdir: PathBuf,
        env: IndexMap<String, Option<String>>,
    },
}

impl Step {
    /// Add to the environment of a step that runs in a container. Anything it already sets wins.
    pub(crate) fn add_container_env(&mut self, added: &IndexMap<String, String>) {
        if let Target::Container { env, .. } = &mut self.target {
            for (name, value) in added {
                env.entry(name.clone())
                    .or_insert_with(|| Some(value.clone()));
            }
        }
    }

    pub(crate) async fn run(&self) -> eyre::Result<()> {
        match &self.target {
            Target::Host { dir, env } => {
                let env: Vec<_> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                self.command.run_on_host(&self.name, Some(dir), &env).await
            }
            Target::Container {
                id,
                service,
                user,
                workdir,
                env,
            } => self
                .command
                .run_in_container(&self.name, id, user.as_deref(), Some(workdir), env)
                .await
                // The container id alone doesn't tell the user which compose service failed.
                .wrap_err_with(|| format!("service: {service}")),
        }
    }
}
