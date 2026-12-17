//! The global `hooks` from `config.toml`: host commands run around `up` and
//! `destroy`.

use std::path::Path;

use indexmap::IndexMap;

use crate::config::{HookCommand, Hooks};
use crate::devcontainer::lifecycle_command::LifecycleCommand;
use crate::step::{Step, Target};
use crate::workspace::Workspace;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Hook {
    BeforeUp,
    AfterWaitFor,
    AfterUp,
    BeforeDestroy,
    AfterDestroy,
}

impl Hook {
    /// The config property, used to name the command in output and errors.
    fn field(self) -> &'static str {
        match self {
            Hook::BeforeUp => "hooks.beforeUp",
            Hook::AfterWaitFor => "hooks.afterWaitFor",
            Hook::AfterUp => "hooks.afterUp",
            Hook::BeforeDestroy => "hooks.beforeDestroy",
            Hook::AfterDestroy => "hooks.afterDestroy",
        }
    }

    fn commands(self, hooks: &Hooks) -> &IndexMap<String, HookCommand> {
        match self {
            Hook::BeforeUp => &hooks.before_up,
            Hook::AfterWaitFor => &hooks.after_wait_for,
            Hook::AfterUp => &hooks.after_up,
            Hook::BeforeDestroy => &hooks.before_destroy,
            Hook::AfterDestroy => &hooks.after_destroy,
        }
    }

    /// Where the hook runs: the workspace while it exists, else the project root.
    fn dir<'a>(self, workspace: &'a Workspace<'_>) -> &'a Path {
        match self {
            Hook::BeforeUp | Hook::AfterDestroy => &workspace.state.project.path,
            Hook::AfterWaitFor | Hook::AfterUp | Hook::BeforeDestroy => &workspace.path,
        }
    }
}

/// Run `hook` for `workspace`, if it is configured.
pub(crate) async fn run(hooks: &Hooks, hook: Hook, workspace: &Workspace<'_>) -> eyre::Result<()> {
    match step(hooks, hook, workspace) {
        Some(step) => step.run().await,
        None => Ok(()),
    }
}

/// The step that runs `hook` for `workspace`, if it is configured.
pub(crate) fn step(hooks: &Hooks, hook: Hook, workspace: &Workspace<'_>) -> Option<Step> {
    let commands = hook.commands(hooks);
    if commands.is_empty() {
        return None;
    }
    let commands = commands
        .iter()
        .map(|(name, command)| (name.clone(), command.command().clone()))
        .collect();
    Some(Step {
        name: hook.field().to_owned(),
        command: LifecycleCommand::Parallel(commands),
        target: Target::Host {
            dir: hook.dir(workspace).to_owned(),
            env: env(
                &workspace.state.project_name,
                &workspace.state.project.path,
                &workspace.name,
                &workspace.path,
                workspace.is_root,
            ),
        },
    })
}

/// The environment variables a hook gets.
fn env(
    project: &str,
    project_path: &Path,
    workspace: &str,
    workspace_path: &Path,
    is_root: bool,
) -> IndexMap<String, String> {
    [
        ("DEVCONCURRENT_PROJECT", project.to_owned()),
        (
            "DEVCONCURRENT_PROJECT_PATH",
            project_path.display().to_string(),
        ),
        ("DEVCONCURRENT_WORKSPACE", workspace.to_owned()),
        (
            "DEVCONCURRENT_WORKSPACE_PATH",
            workspace_path.display().to_string(),
        ),
        ("DEVCONCURRENT_ROOT", is_root.to_string()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hooks_get_their_env_and_dir() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let command: LifecycleCommand = serde_json::from_str(
            r#""printf '%s %s %s %s %s %s' \"$DEVCONCURRENT_PROJECT\" \"$DEVCONCURRENT_PROJECT_PATH\" \"$DEVCONCURRENT_WORKSPACE\" \"$DEVCONCURRENT_WORKSPACE_PATH\" \"$DEVCONCURRENT_ROOT\" \"$(pwd -P)\" > out""#,
        )
        .unwrap();
        let step = Step {
            name: "hooks.test".to_owned(),
            command,
            target: Target::Host {
                dir: dir.path().to_owned(),
                env: env("proj", Path::new("/p"), "ws", Path::new("/p/ws"), false),
            },
        };
        step.run().await.unwrap();

        let pwd = dir.path().canonicalize().unwrap();
        assert_eq!(
            std::fs::read_to_string(out).unwrap(),
            format!("proj /p ws /p/ws false {}", pwd.display()),
        );
    }
}
