use std::path::{Path, PathBuf};

use eyre::{WrapErr, eyre};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shared::Template;

use crate::devcontainer::DevcontainerConfig;
use crate::helpers::{deserialize_shell_path, deserialize_shell_path_opt, validate_name};
use crate::run::cmd::Cmd;

pub(crate) const DEFAULT_PROXY_PORT: u16 = 43770;

/// Name of the project to operate on, if `--project` isn't given.
pub(crate) const PROJECT_ENV: &str = "DEVCONCURRENT_PROJECT";
/// Directory to read `config.toml` from, overriding the platform default.
pub(crate) const CONFIG_DIR_ENV: &str = "DEVCONCURRENT_CONFIG";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ProjectName(String);

impl JsonSchema for ProjectName {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ProjectName".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "pattern": r"^[A-Za-z0-9_-]+$",
        })
    }
}

impl ProjectName {
    pub(crate) fn new(s: String) -> Result<Self, String> {
        validate_name(&s)?;
        Ok(Self(s))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProjectName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::ops::Deref for ProjectName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ProjectName {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::new(s).map_err(|e| serde::de::Error::custom(format!("invalid project name: {e}")))
    }
}

/// Per-user configuration for devconcurrent.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(title = "devconcurrent config")]
pub(crate) struct Config {
    /// The project to use when none is given and none can be inferred from the
    /// current directory. Defaults to the first project listed.
    #[serde(default, rename = "primaryProject")]
    pub(crate) primary_project: Option<ProjectName>,
    /// Configured projects by name.
    #[serde(default)]
    #[schemars(with = "crate::helpers::PatternMap<ProjectName, Project>")]
    pub(crate) projects: IndexMap<ProjectName, Project>,
    /// Global proxy settings.
    #[serde(default)]
    pub(crate) proxy: ProxyGlobal,
    /// Shell-integration settings.
    #[serde(default)]
    pub(crate) shell: ShellGlobal,
    /// Worktree settings.
    #[serde(default)]
    pub(crate) worktree: WorktreeGlobal,
    /// Commands to run on the host around `up` and `destroy` for every project, whether
    /// or not it has a devcontainer.
    ///
    /// Each is a map of named commands, run in parallel. A command is a string run with
    /// `/bin/sh -c`, an array of arguments, or a table.
    ///
    /// As a table, `command` is either the string or array, and optionally `background = true` will
    /// cause it to run in the background.
    ///
    /// No `${...}` substitution applies. Instead, these environment variables are set:
    ///
    /// - `DEVCONCURRENT_PROJECT`: the project name
    /// - `DEVCONCURRENT_PROJECT_PATH`: the project's root directory
    /// - `DEVCONCURRENT_WORKSPACE`: the workspace name
    /// - `DEVCONCURRENT_WORKSPACE_PATH`: the workspace directory
    /// - `DEVCONCURRENT_ROOT`: `true` for the root workspace, `false` otherwise
    ///
    /// If any command that isn't in the background fails, `up` or `destroy` stops there.
    ///
    /// Use `projects.<name>.hooks` to add to or override these for a single project.
    #[serde(default)]
    pub(crate) hooks: Hooks,
}

/// Host commands to run around `up` and `destroy`; see `Config::hooks`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Hooks {
    /// Runs at the start of `up`, before the worktree is created, from the project root.
    pub(crate) before_up: IndexMap<String, HookCommand>,
    /// Runs when `up` creates a worktree, right after doing so, from the workspace. Doesn't
    /// run for the root workspace, or one whose worktree already exists.
    pub(crate) after_worktree_create: IndexMap<String, HookCommand>,
    /// Runs once the devcontainer's `waitFor` command has finished, before `--forward`
    /// or `--exec` and before the remaining lifecycle commands, from the workspace.
    /// Without a devcontainer, it runs right before `afterUp`.
    pub(crate) after_wait_for: IndexMap<String, HookCommand>,
    /// Runs once `up` has brought the workspace up, after every lifecycle command, from
    /// the workspace. If some of those run in the background, so does this; use
    /// `afterWaitFor` for something that should happen before `--forward` or `--exec`.
    pub(crate) after_up: IndexMap<String, HookCommand>,
    /// Runs before `destroy` removes anything, from the workspace. Nothing
    /// waits for background commands, so the workspace may be removed while they run.
    pub(crate) before_destroy: IndexMap<String, HookCommand>,
    /// Runs once `destroy` has finished, from the project root.
    pub(crate) after_destroy: IndexMap<String, HookCommand>,
}

impl Hooks {
    /// Add the commands from `other`, replacing any with the same name in the same hook.
    fn extend(&mut self, other: Self) {
        let Self {
            before_up,
            after_worktree_create,
            after_wait_for,
            after_up,
            before_destroy,
            after_destroy,
        } = other;
        self.before_up.extend(before_up);
        self.after_worktree_create.extend(after_worktree_create);
        self.after_wait_for.extend(after_wait_for);
        self.after_up.extend(after_up);
        self.before_destroy.extend(before_destroy);
        self.after_destroy.extend(after_destroy);
    }
}

/// A command in a hook.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(
    untagged,
    expecting = "expected a string, an array of strings, or a table with a `command`"
)]
pub(crate) enum HookCommand {
    Command(Cmd),
    Options {
        command: Cmd,
        /// Run the command in the background, unless using `up --wait`. It is treated like the
        /// lifecycle commands after `waitFor`: all of these run in order, stopping if one fails.
        #[serde(default)]
        background: bool,
    },
}

impl HookCommand {
    pub(crate) fn command(&self) -> &Cmd {
        match self {
            Self::Command(command) | Self::Options { command, .. } => command,
        }
    }

    pub(crate) fn background(&self) -> bool {
        matches!(
            self,
            Self::Options {
                background: true,
                ..
            }
        )
    }
}

/// Global worktree settings.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct WorktreeGlobal {
    /// Template for the default branch name for `up` on a new workspace
    #[schemars(extend("default" = "`\"{{ workspace }}\"`"))]
    pub(crate) branch: Option<Template>,
}

/// Global shell-integration settings, applied when you source
/// `COMPLETE=<shell> devconcurrent`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ShellGlobal {
    /// Register a prompt hook to auto-set the variables from `customizations.devconcurrent.env`
    /// based on your current working directory.
    pub(crate) export_env: bool,
}

impl Default for ShellGlobal {
    fn default() -> Self {
        Self { export_env: true }
    }
}

/// Global user proxy settings.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ProxyGlobal {
    /// Enable the devconcurrent DNS and HTTP proxy.
    ///
    /// When false, `up` never starts the proxy and no root CA is minted,
    /// regardless of per-project `customizations.devconcurrent.proxy.enable`.
    pub(crate) enable: bool,
    /// The DNS port the proxy listens on.
    pub(crate) port: u16,
    /// Directory holding the root CA used to terminate TLS.
    ///
    /// Defaults to `devconcurrent/ca` in your platform's data directory.
    #[serde(default, deserialize_with = "deserialize_shell_path_opt")]
    pub(crate) ca_root: Option<PathBuf>,

    /// TLDs that the proxy may mint certificates for and serve TLS on.
    ///
    /// Changing this list regenerates the root CA, which will need to be trusted again.
    pub(crate) tlds: Vec<String>,
}

impl ProxyGlobal {
    /// The configured `caRoot`, or its default under the data dir.
    pub(crate) fn ca_root_dir(&self) -> eyre::Result<PathBuf> {
        match &self.ca_root {
            Some(dir) => Ok(dir.clone()),
            None => Ok(data_dir()?.join("ca")),
        }
    }
}

impl Default for ProxyGlobal {
    fn default() -> Self {
        Self {
            enable: true,
            port: DEFAULT_PROXY_PORT,
            ca_root: None,
            tlds: vec!["test".to_string()],
        }
    }
}

/// A devconcurrent-enabled project.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Project {
    /// The project location on your host.
    #[serde(deserialize_with = "deserialize_shell_path")]
    pub(crate) path: PathBuf,
    /// The directory where devconcurrent will place worktrees. Defaults to
    /// `workspaces/<project>` under the platform data directory. This is also settable in the
    /// devcontainer, but it's available here for projects that don't use devcontainers.
    #[serde(default, deserialize_with = "deserialize_shell_path_opt")]
    pub(crate) worktree_folder: Option<PathBuf>,
    /// Template for the default branch name for `up` on a new workspace, overriding `worktree.branch`
    #[serde(default)]
    pub(crate) branch: Option<Template>,
    /// Any of the options from `devcontainer.json` (<https://containers.dev/implementors/json_reference/>),
    /// as per-user overrides. These are merged with the project's `devcontainer.json`, with arrays
    /// concatenated and this file winning conflicts.
    // NOTE: This gets parsed properly later, when merging with Figment.
    #[schemars(with = "Option<DevcontainerConfig>")]
    pub(crate) devcontainer: Option<toml::Value>,
    /// Commands to run on the host around `up` and `destroy` for this project, in the same form as
    /// the global `hooks`. These are merged with the global hooks, with these taking precedence on
    /// conflict.
    #[serde(default)]
    pub(crate) hooks: Hooks,
}

impl Config {
    pub(crate) fn load() -> eyre::Result<Self> {
        let path = config_dir()?.join("config.toml");
        Self::load_from_path(&path)
    }

    pub(crate) fn load_from_path(path: &Path) -> eyre::Result<Self> {
        let contents = std::fs::read_to_string(path)
            .wrap_err_with(|| format!("failed to load {}", path.display()))?;
        let de = toml::Deserializer::parse(&contents)
            .wrap_err_with(|| format!("failed to parse {}", path.display()))?;
        let config: Self = serde_path_to_error::deserialize(de)
            .wrap_err_with(|| format!("failed to parse {}", path.display()))?;
        if let Some(name) = &config.primary_project
            && !config.projects.contains_key(name)
        {
            return Err(eyre!(
                "failed to load {}: primaryProject {name:?} is not a configured project",
                path.display()
            ));
        }
        Ok(config)
    }

    /// The branch template for `project`: its own, or the global one.
    pub(crate) fn branch_template<'a>(&'a self, project: &'a Project) -> Option<&'a Template> {
        project.branch.as_ref().or(self.worktree.branch.as_ref())
    }

    /// The hooks for `project` after merging with the global hooks.
    pub(crate) fn hooks(&self, project: &Project) -> Hooks {
        let mut hooks = self.hooks.clone();
        hooks.extend(project.hooks.clone());
        hooks
    }

    pub(crate) fn project(
        &self,
        project_name: Option<String>,
    ) -> eyre::Result<(ProjectName, &Project)> {
        if let Some(name) = project_name.or_else(|| std::env::var(PROJECT_ENV).ok()) {
            let name = ProjectName::new(name).map_err(|e| eyre!("invalid project name: {e}"))?;
            let project = self
                .projects
                .get(&name)
                .ok_or_else(|| eyre!("no project configured with name: {name:?}"))?;
            return Ok((name, project));
        }
        let repo_root = std::env::current_dir()
            .ok()
            .and_then(|cwd| repo_root_for(&cwd));
        if let Some(root) = repo_root
            && let Some(name) = self.project_name_for_repo_root(&root)?
        {
            let project = self
                .projects
                .get(&name)
                .expect("we just found this project");
            return Ok((name, project));
        }

        if let Some(name) = &self.primary_project {
            let project = self
                .projects
                .get(name)
                .ok_or_else(|| eyre!("no project configured with name: {name:?}"))?;
            return Ok((name.clone(), project));
        }

        let (name, project) = self
            .projects
            .iter()
            .next()
            .ok_or_else(|| eyre!("no projects configured"))?;
        Ok((name.clone(), project))
    }

    fn project_name_for_repo_root(&self, repo_root: &Path) -> eyre::Result<Option<ProjectName>> {
        let canonical_root = repo_root.canonicalize()?;
        let name = self
            .projects
            .iter()
            .find(|(_, p)| {
                p.path == canonical_root || p.path.canonicalize().is_ok_and(|p| p == canonical_root)
            })
            .map(|(name, _)| name.clone());

        Ok(name)
    }
}

/// The platform data directory devconcurrent keeps its state in: generated
/// worktrees under `workspaces/`, the root CA under `ca`.
pub(crate) fn data_dir() -> eyre::Result<PathBuf> {
    Ok(directories::ProjectDirs::from("", "", "devconcurrent")
        .ok_or_else(|| eyre!("could not determine data directory"))?
        .data_dir()
        .to_path_buf())
}

/// The directory we read `config.toml` from.
pub(crate) fn config_dir() -> eyre::Result<PathBuf> {
    if let Some(dir) = std::env::var_os(CONFIG_DIR_ENV) {
        let dir = dir
            .into_string()
            .map_err(|_| eyre!("{CONFIG_DIR_ENV} is not valid unicode"))?;
        return Ok(PathBuf::from(shellexpand::tilde(&dir).as_ref()));
    }
    Ok(directories::ProjectDirs::from("", "", "devconcurrent")
        .ok_or_else(|| eyre!("could not determine config directory"))?
        .config_dir()
        .to_path_buf())
}

fn repo_root_for(cwd: &Path) -> Option<PathBuf> {
    let repo = gix::discover(cwd).ok()?;
    let main = repo.main_repo().ok()?;
    main.workdir().map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use itertools::Itertools;

    use super::*;

    #[test]
    fn project_order_is_stable() {
        let names = [
            "zebra", "alpha", "mike", "bravo", "yankee", "charlie", "xray", "delta",
        ];
        let mut toml = String::new();
        for name in names {
            toml.push_str(&format!("[projects.{name}]\npath = \"/tmp/{name}\"\n\n"));
        }

        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        file.write_all(toml.as_bytes()).unwrap();

        let first = Config::load_from_path(file.path()).unwrap();
        let expected: Vec<&str> = first.projects.keys().map(ProjectName::as_str).collect();
        assert_eq!(expected, names);

        for i in 0..50 {
            let cfg = Config::load_from_path(file.path()).unwrap();
            let got: Vec<&str> = cfg.projects.keys().map(ProjectName::as_str).collect();
            assert_eq!(got, expected, "project order changed on iteration {i}");
        }
    }

    #[test]
    fn primary_project_must_be_configured() {
        let load = |toml: &str| {
            let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
            file.write_all(toml.as_bytes()).unwrap();
            Config::load_from_path(file.path())
        };
        let projects = "[projects.a]\npath = \"/tmp/a\"\n\n[projects.b]\npath = \"/tmp/b\"\n";

        let cfg = load(&format!("primaryProject = \"b\"\n\n{projects}")).unwrap();
        assert_eq!(cfg.primary_project.as_deref(), Some("b"));

        let err = load(&format!("primaryProject = \"c\"\n\n{projects}")).expect_err("unknown");
        assert!(format!("{err:#}").contains("primaryProject"), "{err:#}");
    }

    #[test]
    fn project_branch_template_overrides_the_global_one() {
        let toml = r#"
[worktree]
branch = "plg/{{workspace}}"

[projects.a]
path = "/tmp/a"

[projects.b]
path = "/tmp/b"
branch = "{{project}}/{{workspace}}"
"#;
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        file.write_all(toml.as_bytes()).unwrap();
        let cfg = Config::load_from_path(file.path()).unwrap();

        let template = |name: &str| {
            cfg.branch_template(&cfg.projects[&ProjectName::new(name.to_string()).unwrap()])
                .map(Template::source)
        };
        assert_eq!(template("a"), Some("plg/{{workspace}}"));
        assert_eq!(template("b"), Some("{{project}}/{{workspace}}"));
    }

    #[test]
    fn branch_template_syntax_errors_fail_at_load() {
        let toml = "[worktree]\nbranch = \"{{workspace\"\n";
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        file.write_all(toml.as_bytes()).unwrap();
        let _ = Config::load_from_path(file.path()).expect_err("unclosed template");
    }

    fn load_hooks(toml: &str) -> eyre::Result<Hooks> {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        file.write_all(toml.as_bytes()).unwrap();
        Ok(Config::load_from_path(file.path())?.hooks)
    }

    #[test]
    fn hooks_take_every_command_form() {
        let hooks = load_hooks(
            r#"
[hooks.afterUp]
shell = "echo $DEVCONCURRENT_WORKSPACE"
args = ["notify-send", "up"]
foreground = { command = "a" }
background = { command = ["b", "c"], background = true }
"#,
        )
        .unwrap();

        let commands: Vec<_> = hooks
            .after_up
            .iter()
            .map(|(name, cmd)| (name.as_str(), cmd.command().as_args(), cmd.background()))
            .collect();
        assert_eq!(
            commands,
            [
                (
                    "shell",
                    vec!["/bin/sh", "-c", "echo $DEVCONCURRENT_WORKSPACE"],
                    false
                ),
                ("args", vec!["notify-send", "up"], false),
                ("foreground", vec!["/bin/sh", "-c", "a"], false),
                ("background", vec!["b", "c"], true),
            ]
        );
    }

    #[test]
    fn invalid_hooks_are_errors() {
        for (toml, expected) in [
            ("afterUp = 'echo'", "expected a map"),
            ("afterUp = { a = 1 }", "or a table with a `command`"),
        ] {
            let err = load_hooks(&format!("[hooks]\n{toml}")).expect_err(toml);
            let err = format!("{err:#}");
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn hooks_default_to_empty() {
        let hooks = load_hooks("").unwrap();
        assert!(hooks.before_up.is_empty() && hooks.after_up.is_empty());
        assert!(hooks.before_destroy.is_empty() && hooks.after_destroy.is_empty());
    }

    fn load_project_hooks(toml: &str) -> eyre::Result<Hooks> {
        let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        file.write_all(toml.as_bytes()).unwrap();
        let config = Config::load_from_path(file.path())?;
        let (_, project) = config.project(Some("a".to_owned()))?;
        Ok(config.hooks(project))
    }

    #[test]
    fn project_hooks_merge_with_the_global_ones() {
        let hooks = load_project_hooks(
            r#"
[hooks.beforeUp]
global = "global"

[hooks.afterUp]
global = "global"
replaced = "global"
args = ["echo", "global"]
options = { command = "global", background = true }

[projects.a]
path = "/tmp/a"

[projects.a.hooks.afterUp]
project = "project"
replaced = { command = "project", background = true }
args = ["project"]
options = { command = "project" }

[projects.a.hooks.afterDestroy]
project = "project"

[projects.b]
path = "/tmp/b"
hooks.beforeUp.other = "other"
"#,
        )
        .unwrap();

        let commands = |commands: &IndexMap<String, HookCommand>| -> Vec<_> {
            commands
                .iter()
                .map(|(name, cmd)| {
                    let args = cmd.command().as_args().join(" ");
                    (name.clone(), args, cmd.background())
                })
                .sorted()
                .collect()
        };
        let expected = |expected: &[(&str, &str, bool)]| -> Vec<_> {
            expected
                .iter()
                .map(|&(name, args, background)| (name.to_owned(), args.to_owned(), background))
                .collect()
        };
        assert_eq!(
            commands(&hooks.before_up),
            expected(&[("global", "/bin/sh -c global", false)])
        );
        assert_eq!(
            commands(&hooks.after_up),
            expected(&[
                ("args", "project", false),
                ("global", "/bin/sh -c global", false),
                ("options", "/bin/sh -c project", false),
                ("project", "/bin/sh -c project", false),
                ("replaced", "/bin/sh -c project", true),
            ])
        );
        assert_eq!(
            commands(&hooks.after_destroy),
            expected(&[("project", "/bin/sh -c project", false)])
        );
    }

    #[test]
    fn invalid_project_hooks_are_errors() {
        let err = load_project_hooks("[projects.a]\npath = '/tmp/a'\nhooks.afterUp = { a = 1 }")
            .expect_err("not a command");
        let err = format!("{err:#}");
        assert!(err.contains("projects.a.hooks.afterUp"), "{err}");
        assert!(err.contains("or a table with a `command`"), "{err}");
    }
}
