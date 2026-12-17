use std::collections::BTreeSet;

use clap::Args;
use clap_complete::ArgValueCompleter;
use console::style;
use eyre::WrapErr;
use indexmap::IndexMap;
use itertools::{Either, Itertools};
use tracing::info_span;
use tracing_indicatif::span_ext::IndicatifSpanExt;

use docker::MANAGED_LABEL;

use crate::background::{self, Background, Operation};
use crate::cli::exec::{exec_interactive, remote_env};
use crate::cli::fwd::forward;
use crate::cli::{State, either_workspace, go, proxy};
use crate::complete::complete_workspace;
use crate::config::Config;
use crate::devcontainer::lifecycle_command::LifecycleCommandTemplate;
use crate::devcontainer::{DevcontainerConfig, WaitFor, substitution};
use crate::docker::compose::{self, compose_cmd, compose_image, compose_ps_q, compose_pull};
use crate::docker::probe::{self, ProbeData};
use crate::docker::uid;
use crate::hooks::{self, Hook};
use crate::lock::WorkspaceLock;
use crate::run::cmd::NamedCmd;
use crate::run::{self, Runner};
use crate::state::DevcontainerState;
use crate::step::{Step, Target};
use crate::workspace::Workspace;
use crate::worktree;

/// Bring up a workspace, creating it if it does not exist
#[derive(Debug, Args)]
pub(crate) struct Up {
    /// Foward configured `forwardPorts` once up
    #[arg(short, long)]
    forward: bool,

    /// Detach worktree rather than creating a branch
    #[arg(short, long)]
    detach: bool,

    /// Specify an explicit branch
    #[arg(short, long)]
    branch: Option<String>,

    /// Start a new worktree from this commit or branch [default: the root's HEAD]
    #[arg(long, value_name = "COMMIT-ISH")]
    from: Option<String>,

    /// Navigate to the directory after creating (if using via shell wrapper)
    #[arg(short, long)]
    go: bool,

    /// Wait for every command, even lifecycle commands after `waitFor` and background hooks
    #[arg(long)]
    wait: bool,

    /// Workspace name
    #[arg(value_name = "WORKSPACE", add = ArgValueCompleter::new(complete_workspace))]
    workspace_name: Option<String>,

    /// Exec once up with the given command [default: the container user's shell]
    #[arg(short = 'x', long, num_args = 0.., allow_hyphen_values = true)]
    exec: Option<Vec<String>>,
}

impl Up {
    pub(crate) async fn run(
        self,
        project: Option<String>,
        workspace: Option<String>,
    ) -> eyre::Result<()> {
        let config = Config::load()?;
        let state = State::new(project, &config).await?;
        let workspace = state
            .resolve_workspace(either_workspace(self.workspace_name.clone(), workspace)?)
            .await?;

        // Set up span. Styled as in `run::run_span`.
        let name = &workspace.name;
        let colored_name = style(name).cyan();
        let path = workspace.path.display().to_string();
        let description = &path;
        let message = format!(
            "Spinning up workspace {colored_name} from root {}",
            state.project.path.display()
        );
        let finish_message = format!("Workspace {colored_name} is available.");
        let span = info_span!(
            "up",
            indicatif.pb_show = true,
            name = "up",
            name_style = "cyan",
            description,
            message,
            finish_message,
            failed = tracing::field::Empty,
        );
        span.pb_set_message(&format!(
            "[{}] Spinning up workspace {}",
            style("up").cyan().for_stderr(),
            style(name).cyan().for_stderr(),
        ));
        let _guard = span.enter();

        let brought_up: eyre::Result<()> = async {
            let lock = WorkspaceLock::acquire(&workspace)?;

            // First, stop any background jobs from a prior run.
            background::stop(&workspace).await?;

            let mut background = (!self.wait).then(|| Background::new(&workspace, Operation::Up));
            hooks::run(
                &config.hooks,
                Hook::BeforeUp,
                &workspace,
                background.as_mut(),
            )
            .await?;

            if !workspace.is_root {
                let branch = worktree::resolve_branch(
                    self.branch.as_deref(),
                    config.branch_template(state.project),
                    state.project_name.as_str(),
                    &workspace.name,
                )?;
                let checkout = if self.detach {
                    worktree::Checkout::Detach
                } else {
                    worktree::Checkout::Branch(&branch)
                };
                if worktree::create(&workspace, checkout, self.from.as_deref()).await? {
                    let hook = Hook::AfterWorktreeCreate;
                    hooks::run(&config.hooks, hook, &workspace, background.as_mut()).await?;
                }
            }

            if state.has_devcontainer() {
                // Runs `afterWaitFor` and `afterUp` itself.
                self.up_devcontainer(&config, &state, &workspace, lock, background)
                    .await?;
            } else {
                for hook in [Hook::AfterWaitFor, Hook::AfterUp] {
                    hooks::run(&config.hooks, hook, &workspace, background.as_mut()).await?;
                }
                if let Some(background) = background {
                    background.finish()?;
                }
            }

            if self.go {
                go::go(&workspace.path)?;
            }

            Ok(())
        }
        .await;

        // Name the workspace in the error itself: an error gets pasted around
        // without the log line above it that says which one we were bringing up.
        let result = brought_up.wrap_err_with(|| format!("workspace: {}", workspace.name));

        if result.is_err() {
            run::mark_failed(&span);
        }

        result
    }

    async fn up_devcontainer(
        &self,
        config: &Config,
        state: &State<'_>,
        workspace: &Workspace<'_>,
        lock: WorkspaceLock,
        mut background: Option<Background<'_>>,
    ) -> eyre::Result<()> {
        let devcontainer = state.devcontainer_for(&workspace.path)?;
        let devcontainer = &devcontainer;

        // initializeCommand runs on the host, from the worktree, before any
        // container exists — so `${containerEnv:…}` is an error here.
        if let Some(cmd) = &devcontainer.config.initialize_command {
            let context = devcontainer.context(&workspace.path);
            cmd.render("initializeCommand", &context)?
                .run_on_host("initializeCommand", Some(&workspace.path), &[])
                .await?;
        }

        // If proxy is configured for this project, make sure the proxy
        // container is running before compose-up so it can react to start
        // events.
        if devcontainer.proxy_enabled(config) {
            let project = workspace.state.project_name.clone();

            // Catch a hostname template that renders outside proxy.tlds now,
            // rather than as a DNS miss or certificate error in the browser.
            let opts = &devcontainer.devconcurrent().proxy;
            let mut services: BTreeSet<&str> = opts.services.keys().map(String::as_str).collect();
            services.insert(devcontainer.config.service.as_str());
            if let Some(run) = &devcontainer.config.run_services {
                services.extend(run.iter().map(String::as_str));
            }
            proxy::check_hostname_tlds(
                opts,
                project.as_str(),
                &workspace.name,
                workspace.is_root,
                services,
                &config.proxy.tlds,
            )?;

            let proxy = proxy::ProxyState::from_workspace(config, project, Some(workspace)).await?;
            proxy::ensure_up(proxy).await?;
        }

        let project_name = compose::project_name(devcontainer, workspace).await?;
        compose::ensure_project_unclaimed(devcontainer, workspace, project_name).await?;

        // Build first, separately from `up`: the uid remap layers onto the
        // service's built image, so the image has to exist before the override
        // that pins it can be written.
        let mut compose_build_cmd = compose_cmd(devcontainer, workspace).await?;
        compose_build_cmd.arg("build");
        self.add_services(devcontainer, &mut compose_build_cmd);
        let build_cmd = compose_build_cmd.into_std().into();
        Runner::run(NamedCmd {
            name: "docker compose build",
            cmd: &build_cmd,
            dir: None,
            // Attestations off, so a fully-cached rebuild keeps its image ID
            // and the uid layer and `compose up` see an unchanged image.
            env: crate::docker::build_env(),
        })
        .await?;

        self.update_remote_user_uid(devcontainer, workspace, project_name)
            .await?;

        let mut compose_up_cmd = compose_cmd(devcontainer, workspace).await?;
        // No `--build`: the build above already ran, and rebuilding here would
        // re-tag the service's own Dockerfile output over the pinned image.
        compose_up_cmd.args(["up", "-d", "--remove-orphans", "--force-recreate"]);
        self.add_services(devcontainer, &mut compose_up_cmd);

        let up_cmd = compose_up_cmd.into_std().into();
        let cmd = NamedCmd {
            name: "docker compose up",
            cmd: &up_cmd,
            dir: None,
            env: &[],
        };
        Runner::run(cmd).await?;

        let container_id = compose_ps_q(devcontainer, workspace).await?;

        let container =
            probe::ContainerData::inspect(&devcontainer.docker().await?.client, &container_id)
                .await?;
        let context = devcontainer
            .context(&workspace.path)
            .with_container_env(&container.env);
        let user = render_remote_user(devcontainer, &context)?;
        let user = user.as_deref();
        let probe = ProbeData {
            container_id: container_id.clone(),
            user: user.map(str::to_owned),
            container_env: container.env.clone(),
            kind: devcontainer.config.user_env_probe,
        };

        let (waited_for, remaining) = lifecycle_commands(&devcontainer.config);
        // Probing can be slow, so leave it to the background process if nothing here needs it.
        let probe_here = !waited_for.is_empty() || (background.is_none() && !remaining.is_empty());
        let probe_in_background = !probe_here && !remaining.is_empty();
        let probed = if probe_here {
            probe.run().await?
        } else {
            IndexMap::new()
        };
        let lifecycle_env = remote_env(devcontainer, &context, probed)?;

        let container_target = Target::Container {
            id: container_id.clone(),
            service: devcontainer.config.service.clone(),
            user: user.map(str::to_owned),
            workdir: devcontainer.workspace_folder.clone(),
            env: lifecycle_env,
        };
        let step = |name: &str, cmd: &LifecycleCommandTemplate, target| {
            eyre::Ok(Step {
                name: name.to_owned(),
                command: cmd.render(name, &context)?,
                target,
            })
        };
        let in_container = |(name, cmd)| step(name, cmd, container_target.clone());
        let waited_for: Vec<Step> = waited_for.into_iter().map(in_container).try_collect()?;
        let mut remaining: Vec<Step> = remaining.into_iter().map(in_container).try_collect()?;
        if let Some(cmd) = &devcontainer.devconcurrent().finalize_command {
            let target = Target::Host {
                dir: workspace.path.clone(),
                env: IndexMap::new(),
            };
            remaining.push(step("finalizeCommand", cmd, target)?);
        }

        for step in waited_for {
            step.run().await?;
        }
        hooks::run(
            &config.hooks,
            Hook::AfterWaitFor,
            workspace,
            background.as_mut(),
        )
        .await?;

        // `afterUp` runs wherever the last lifecycle command does.
        match &mut background {
            Some(background) if !remaining.is_empty() => {
                if probe_in_background {
                    background.send_probe(probe.clone())?;
                }
                remaining.extend(hooks::step(&config.hooks, Hook::AfterUp, workspace));
                for step in remaining {
                    background.send(step)?;
                }
            }
            _ => {
                for step in remaining {
                    step.run().await?;
                }
                hooks::run(&config.hooks, Hook::AfterUp, workspace, background.as_mut()).await?;
            }
        }
        if let Some(background) = background {
            background.finish()?;
        }

        // Any background process holds its own lock by now. Release this one, so that a long-running
        // `--forward` or `--exec` doesn't block another `up`.
        drop(lock);

        // Port forward if requested
        if self.forward {
            forward(devcontainer, workspace).await?;
        }

        // Interactive exec if requested
        if let Some(cmd_args) = &self.exec {
            // Even if it was already probed, lifecycle commands may have installed shell config
            // that changes the env.
            let probed = probe.run().await?;
            let env = remote_env(devcontainer, &context, probed)?;
            exec_interactive(&container_id, devcontainer, &env, cmd_args, user).await?;
        }

        Ok(())
    }

    /// Append the services `up`/`build` should act on.
    fn add_services(&self, devcontainer: &DevcontainerState, cmd: &mut tokio::process::Command) {
        if let Some(ref services) = devcontainer.config.run_services {
            cmd.args(services);
            if !services.contains(&devcontainer.config.service) {
                // Ensure the primary service is included.
                cmd.arg(&devcontainer.config.service);
            }
        }
    }

    /// Apply `updateRemoteUserUID`, recording the image it builds so that
    /// later `compose_cmd` calls pin the service to it.
    async fn update_remote_user_uid(
        &self,
        devcontainer: &DevcontainerState,
        workspace: &Workspace<'_>,
        project_name: &str,
    ) -> eyre::Result<()> {
        // The build above rewrote the override without a pin, so this is the
        // service's own image, not a `-uid` image from an earlier `up`.
        let base_image = compose_image(devcontainer, workspace).await?;
        let client = &devcontainer.docker().await?.client;

        let details = match client.inspect_image(&base_image).await {
            Ok(details) => details,
            // A service that only names an image has nothing for `compose
            // build` to do, so the image may not be here yet — `up` used to be
            // what fetched it. Pull through compose rather than the API so the
            // user's registry credentials apply.
            Err(docker::Error::NotFound { .. }) => {
                compose_pull(devcontainer, workspace).await?;
                client
                    .inspect_image(&base_image)
                    .await
                    .wrap_err_with(|| format!("failed to inspect image {base_image}"))?
            }
            Err(e) => {
                return Err(e).wrap_err_with(|| format!("failed to inspect image {base_image}"));
            }
        };

        // The container doesn't exist yet, so `${containerEnv:…}` resolves
        // against the image's environment — which is what the container will
        // inherit anyway.
        let image_env = details.config.parsed_env();
        let context = devcontainer
            .context(&workspace.path)
            .with_container_env(&image_env);
        let remote_user = render_remote_user(devcontainer, &context)?;
        let container_user = devcontainer
            .config
            .container_user
            .as_ref()
            .map(|user| context.render_field("containerUser", user))
            .transpose()?;

        let base = uid::BaseImage {
            user: &details.config.user,
            platform: details.platform(),
        };
        let Some(update) = uid::plan(
            &devcontainer.config,
            &base,
            uid::derived_image_name(project_name, &devcontainer.config.service),
            container_user.as_deref(),
            remote_user.as_deref(),
            uid::host_ids(),
        ) else {
            return Ok(());
        };

        // The same labels the compose override puts on the service, so
        // `destroy` finds the image with the query it already runs for
        // containers.
        let labels = [
            (MANAGED_LABEL, "true"),
            workspace.project_label(),
            workspace.workspace_label(),
        ];
        uid::build(
            client,
            &update,
            &base_image,
            workspace.state.project_working_dir(),
            &labels,
        )
        .await?;

        devcontainer
            .derived_image
            .set(update.fixed_image)
            .map_err(|_| eyre::eyre!("the updateRemoteUserUID image was already set"))?;
        Ok(())
    }
}

type NamedLifecycleCommand<'a> = (&'static str, &'a LifecycleCommandTemplate);

/// The configured container lifecycle commands, in order, split into those up to and including
/// `waitFor` and those after it.
///
/// Some should only run when the container is first created, but `up` always recreates it.
fn lifecycle_commands(
    config: &DevcontainerConfig,
) -> (
    Vec<NamedLifecycleCommand<'_>>,
    Vec<NamedLifecycleCommand<'_>>,
) {
    [
        (
            "onCreateCommand",
            &config.on_create_command,
            Some(WaitFor::OnCreateCommand),
        ),
        (
            "updateContentCommand",
            &config.update_content_command,
            Some(WaitFor::UpdateContentCommand),
        ),
        (
            "postCreateCommand",
            &config.post_create_command,
            Some(WaitFor::PostCreateCommand),
        ),
        (
            "postStartCommand",
            &config.post_start_command,
            Some(WaitFor::PostStartCommand),
        ),
        // `waitFor` can't be set to this, so it always comes after.
        ("postAttachCommand", &config.post_attach_command, None),
    ]
    .into_iter()
    .filter_map(|(name, cmd, stage)| Some(((name, cmd.as_ref()?), stage)))
    .partition_map(|(cmd, stage)| {
        if stage.is_some_and(|stage| stage <= config.wait_for) {
            Either::Left(cmd)
        } else {
            Either::Right(cmd)
        }
    })
}

fn render_remote_user(
    devcontainer: &DevcontainerState,
    context: &substitution::Context<'_>,
) -> eyre::Result<Option<String>> {
    devcontainer
        .config
        .remote_user
        .as_ref()
        .map(|user| context.render_field("remoteUser", user))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names of the commands up to `waitFor`, and of those after it.
    fn split(wait_for: Option<&str>) -> (Vec<&'static str>, Vec<&'static str>) {
        let mut config = serde_json::json!({
            "dockerComposeFile": "docker-compose.yml",
            "service": "app",
            "workspaceFolder": "/workspace",
            "onCreateCommand": "a",
            "postCreateCommand": "b",
            "postStartCommand": "c",
            "postAttachCommand": "d",
        });
        if let Some(wait_for) = wait_for {
            config["waitFor"] = wait_for.into();
        }
        let config = serde_json::from_value(config).expect("valid devcontainer config");
        let (waited_for, remaining) = lifecycle_commands(&config);
        let names = |cmds: Vec<NamedLifecycleCommand<'_>>| cmds.iter().map(|c| c.0).collect();
        (names(waited_for), names(remaining))
    }

    #[test]
    fn commands_split_after_wait_for() {
        let all = [
            "onCreateCommand",
            "postCreateCommand",
            "postStartCommand",
            "postAttachCommand",
        ];
        for (wait_for, waited_for) in [
            (Some("initializeCommand"), 0),
            (Some("onCreateCommand"), 1),
            // Defaults to `updateContentCommand`, which isn't configured here.
            (None, 1),
            (Some("postCreateCommand"), 2),
            (Some("postStartCommand"), 3),
        ] {
            let (before, after) = all.split_at(waited_for);
            assert_eq!(
                split(wait_for),
                (before.to_vec(), after.to_vec()),
                "{wait_for:?}"
            );
        }
    }
}
