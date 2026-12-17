//! The `hooks` from `config.toml`, global and per project: host commands run around
//! `up` and `destroy`.

use std::path::Path;

use indexmap::IndexMap;

use crate::background::Background;
use crate::config::{HookCommand, Hooks};
use crate::devcontainer::lifecycle_command::LifecycleCommand;
use crate::step::{Step, Target};
use crate::workspace::Workspace;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Hook {
    BeforeUp,
    AfterWorktreeCreate,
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
            Hook::AfterWorktreeCreate => "hooks.afterWorktreeCreate",
            Hook::AfterWaitFor => "hooks.afterWaitFor",
            Hook::AfterUp => "hooks.afterUp",
            Hook::BeforeDestroy => "hooks.beforeDestroy",
            Hook::AfterDestroy => "hooks.afterDestroy",
        }
    }

    fn commands(self, hooks: &Hooks) -> &IndexMap<String, HookCommand> {
        match self {
            Hook::BeforeUp => &hooks.before_up,
            Hook::AfterWorktreeCreate => &hooks.after_worktree_create,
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
            Hook::AfterWorktreeCreate
            | Hook::AfterWaitFor
            | Hook::AfterUp
            | Hook::BeforeDestroy => &workspace.path,
        }
    }
}

/// Run `hook` for `workspace`, sending the commands configured to run in the background to
/// `background`. If that is `None`, everything runs in the foreground.
pub(crate) async fn run(
    hook: Hook,
    workspace: &Workspace<'_>,
    background: Option<&mut Background<'_>>,
) -> eyre::Result<()> {
    let (in_background, in_foreground): (Vec<_>, Vec<_>) = hook
        .commands(&workspace.state.hooks)
        .iter()
        .partition(|(_, command)| command.background() && background.is_some());

    if let Some(background) = background
        && let Some(step) = to_step(hook, in_background, workspace)
    {
        background.send(step)?;
    }
    if let Some(step) = to_step(hook, in_foreground, workspace) {
        step.run().await?;
    }
    Ok(())
}

/// A single step that runs all of `hook`'s commands for `workspace`, if it has any.
pub(crate) fn step(hook: Hook, workspace: &Workspace<'_>) -> Option<Step> {
    let commands = hook.commands(&workspace.state.hooks).iter().collect();
    to_step(hook, commands, workspace)
}

fn to_step(
    hook: Hook,
    commands: Vec<(&String, &HookCommand)>,
    workspace: &Workspace<'_>,
) -> Option<Step> {
    if commands.is_empty() {
        return None;
    }
    let commands = commands
        .into_iter()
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
