//! End-to-end tests for `dc up` running the lifecycle commands after `waitFor` in the background.
//!
//! Gated behind the `docker-tests` feature; needs a live daemon.

#![cfg(feature = "docker-tests")]

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// A project whose `postCreateCommand` blocks until [`Project::release`]. Each command and hook
/// appends its name to the `steps` file.
struct Project {
    dir: TempDir,
    /// The root workspace's name. The compose project is named after it, so it must be unique to
    /// the test.
    name: String,
}

impl Project {
    fn new(test: &str) -> Self {
        Self::with_hooks(
            test,
            r#"
[hooks]
afterWaitFor = { step = "echo afterWaitFor >> steps" }
afterUp = { step = "echo afterUp >> steps" }
"#,
        )
    }

    fn with_hooks(test: &str, hooks: &str) -> Self {
        let name = format!("dc-test-{test}-{}", std::process::id());
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join(&name);
        let devcontainer = repo.join(".devcontainer");
        std::fs::create_dir_all(&devcontainer).unwrap();
        std::fs::write(
            devcontainer.join("docker-compose.yml"),
            "services:\n  app:\n    image: alpine:3.20\n    init: true\n    \
             command: sleep infinity\n    volumes: [\"..:/workspace\"]\n",
        )
        .unwrap();
        std::fs::write(
            devcontainer.join("devcontainer.json"),
            r#"{
                "dockerComposeFile": "docker-compose.yml",
                "service": "app",
                "workspaceFolder": "/workspace",
                "onCreateCommand": "echo onCreate >> steps",
                "postCreateCommand": "echo waiting; until [ -e release ]; do sleep 0.1; done; echo postCreate >> steps"
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[projects.demo]\npath = {:?}\n{hooks}",
                repo.display().to_string()
            ),
        )
        .unwrap();
        let status = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success());
        let project = Self { dir, name };
        project.clear_steps();
        project
    }

    /// Empty the `steps` file, rather than removing it. If a command in the container created it,
    /// it would belong to root, and hooks on the host couldn't append to it.
    fn clear_steps(&self) {
        std::fs::write(self.repo().join("steps"), "").unwrap();
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join(&self.name)
    }

    fn dc(&self, args: &str) -> Output {
        let out = self.try_dc(args);
        assert!(
            out.status.success(),
            "dc {args}:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// Run `dc` through the bash wrapper, which hangs if the background process keeps fd 3 open.
    fn try_dc(&self, args: &str) -> Output {
        let script = format!("source <(COMPLETE=bash \"$DC\"); dc {args}");
        Command::new("bash")
            .args(["-c", &script])
            .current_dir(self.repo())
            .env("DC", env!("CARGO_BIN_EXE_devconcurrent"))
            .env("HOME", self.dir.path())
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .env("DEVCONCURRENT_CONFIG", self.dir.path())
            .env_remove("DEVCONCURRENT_PROJECT")
            .output()
            .unwrap()
    }

    fn release(&self) {
        std::fs::write(self.repo().join("release"), "").unwrap();
    }

    fn steps(&self) -> Vec<String> {
        std::fs::read_to_string(self.repo().join("steps"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The background process's state and log files.
    fn files(&self) -> [PathBuf; 2] {
        // `directories` ignores XDG variables on macOS.
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            "data"
        };
        let dir = self
            .dir
            .path()
            .join(data)
            .join("devconcurrent/workspaces/demo");
        ["json", "log"].map(|ext| dir.join(format!("{}-up.{ext}", self.name)))
    }

    fn wait_for(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done(self) {
            let [state, log] = self.files().map(std::fs::read_to_string);
            assert!(
                Instant::now() < deadline,
                "timed out on {what}; steps: {:?}\nstate: {state:?}\nlog: {log:?}",
                self.steps(),
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn state_is(&self, status: &str) -> bool {
        std::fs::read_to_string(&self.files()[0]).is_ok_and(|state| state.contains(status))
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        // Don't use `dc destroy`, as it may be what the test found broken.
        let project = format!("{}_devcontainer", self.name);
        let _ = Command::new("docker")
            .args(["compose", "-p", &project, "down", "-v", "-t", "0"])
            .output();
    }
}

#[test]
fn up_returns_at_wait_for_and_finishes_in_the_background() {
    let project = Project::new("finish");
    let out = project.dc("up");
    assert_eq!(project.steps(), ["onCreate", "afterWaitFor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Continuing in the background: postCreateCommand, hooks.afterUp."),
        "{stdout}"
    );

    let out = project.dc("x true");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("still being set up"), "{stderr}");
    let out = project.dc("status");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("setting up"), "{stdout}");

    let follow = std::thread::scope(|s| {
        let follow = s.spawn(|| project.dc("logs -f"));
        std::thread::sleep(Duration::from_millis(300));
        project.release();
        follow.join().unwrap()
    });
    assert!(project.state_is("succeeded"));
    assert_eq!(
        project.steps(),
        ["onCreate", "afterWaitFor", "postCreate", "afterUp"]
    );
    let log = std::fs::read_to_string(&project.files()[1]).unwrap();
    assert!(log.lines().any(|l| l == "waiting"), "{log}");
    assert!(!log.contains('\u{1b}'), "{log}");
    assert_eq!(String::from_utf8_lossy(&follow.stdout), log);

    let out = project.dc("x true");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("set up"), "{stderr}");
}

#[test]
fn wait_runs_everything_in_the_foreground() {
    let project = Project::new("wait");
    project.release();
    let _ = project.dc("up --wait");
    assert_eq!(
        project.steps(),
        ["onCreate", "afterWaitFor", "postCreate", "afterUp"]
    );
    assert!(!project.files()[0].exists());
}

#[test]
fn a_background_failure_is_recorded_and_skips_after_up() {
    let project = Project::new("fail");
    let _ = project.dc("up");
    project.wait_for("setup to start", |p| p.state_is("running"));
    let _ = Command::new("docker")
        .args(["compose", "-p", &format!("{}_devcontainer", project.name)])
        .args(["kill"])
        .output()
        .unwrap();

    let out = project.try_dc("logs -f");
    assert!(!out.status.success());
    let log = String::from_utf8_lossy(&out.stdout);
    assert!(log.contains("Error:"), "{log}");
    assert_eq!(project.steps(), ["onCreate", "afterWaitFor"]);
}

/// A stopped background process must not run `afterUp`.
#[test]
fn up_and_destroy_stop_what_is_still_running() {
    let project = Project::new("stop");
    let _ = project.dc("up");
    let _ = project.dc("up");
    project.release();
    project.wait_for("setup", |p| p.state_is("succeeded"));
    let steps = project.steps();
    assert_eq!(
        steps.iter().filter(|s| *s == "afterUp").count(),
        1,
        "{steps:?}"
    );

    std::fs::remove_file(project.repo().join("release")).unwrap();
    project.clear_steps();
    let _ = project.dc("up");
    let _ = project.dc("destroy --force <<< y");
    project.release();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(project.steps(), ["onCreate", "afterWaitFor"]);
    assert!(!project.files().iter().any(|f| f.exists()));
}

const BACKGROUND_HOOKS: &str = r#"
[hooks.beforeUp]
foreground = "echo beforeUp >> steps"
slow = { command = "until [ -e release-hook ]; do sleep 0.1; done; echo slow >> steps", background = true }

[hooks.afterUp]
step = "echo afterUp >> steps"

[hooks.beforeDestroy]
slow = { command = "sleep 1; echo beforeDestroy >> steps", background = true }

[hooks.afterDestroy]
slow = { command = "sleep 1; echo afterDestroy >> steps", background = true }
"#;

#[test]
fn background_hooks_run_in_order_with_the_remaining_commands() {
    let project = Project::with_hooks("hooks", BACKGROUND_HOOKS);
    project.release();
    let out = project.dc("up");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(
            "Continuing in the background: hooks.beforeUp, postCreateCommand, hooks.afterUp."
        ),
        "{stdout}"
    );
    assert_eq!(project.steps(), ["beforeUp", "onCreate"]);

    std::fs::write(project.repo().join("release-hook"), "").unwrap();
    let _ = project.dc("logs -f");
    assert_eq!(
        project.steps(),
        ["beforeUp", "onCreate", "slow", "postCreate", "afterUp"]
    );

    let _ = project.dc("destroy --force <<< y");
    assert!(!project.steps().contains(&"afterDestroy".to_owned()));
    let out = project.dc("logs -f");
    let log = String::from_utf8_lossy(&out.stdout);
    assert!(log.contains("is fully destroyed."), "{log}");
    assert!(
        project
            .steps()
            .ends_with(&["beforeDestroy".to_owned(), "afterDestroy".to_owned()])
    );
}

#[test]
fn wait_runs_background_hooks_in_the_foreground() {
    let project = Project::with_hooks("hooks-wait", BACKGROUND_HOOKS);
    project.release();
    std::fs::write(project.repo().join("release-hook"), "").unwrap();
    let _ = project.dc("up --wait");
    let mut steps = project.steps();
    // These two run in parallel.
    steps[..2].sort();
    assert_eq!(
        steps,
        ["beforeUp", "slow", "onCreate", "postCreate", "afterUp"]
    );
    assert!(!project.files()[0].exists());
}

#[test]
fn a_failed_background_hook_fails_setup() {
    let project = Project::with_hooks(
        "hooks-fail",
        "[hooks.beforeUp]\nbroken = { command = \"exit 3\", background = true }\n",
    );
    project.release();
    // It fails long before `up` sends the rest, which must not make `up` itself fail.
    let out = project.dc("up");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Failed in the background: hooks.beforeUp"),
        "{stderr}"
    );
    let out = project.try_dc("logs -f");
    assert!(!out.status.success());
    assert!(project.state_is("failed"));
    assert_eq!(project.steps(), ["onCreate"]);
}

/// Probing the user's environment must not hold up `up` if only background commands need it.
#[test]
fn the_background_process_probes_the_environment() {
    let project = Project::with_hooks("probe", "");
    let devcontainer = project.repo().join(".devcontainer");
    std::fs::write(
        devcontainer.join("docker-compose.yml"),
        "services:\n  app:\n    image: alpine:3.20\n    init: true\n    \
         command: sleep infinity\n    volumes:\n      - ..:/workspace\n      \
         - ./profile.sh:/etc/profile.d/probe.sh\n",
    )
    .unwrap();
    // This makes the probe hang until the release.
    std::fs::write(
        devcontainer.join("profile.sh"),
        "until [ -e /workspace/release ]; do sleep 0.1; done\nexport A=profile B=profile\n",
    )
    .unwrap();
    std::fs::write(
        devcontainer.join("devcontainer.json"),
        r#"{
            "dockerComposeFile": "docker-compose.yml",
            "service": "app",
            "workspaceFolder": "/workspace",
            "remoteEnv": { "B": "remoteEnv" },
            "postCreateCommand": "echo postCreate $A $B >> steps",
            "postStartCommand": "echo postStart $A $B >> steps"
        }"#,
    )
    .unwrap();

    let _ = project.dc("up");
    assert!(project.state_is("running"));
    project.release();
    let _ = project.dc("logs -f");
    assert_eq!(
        project.steps(),
        [
            "postCreate profile remoteEnv",
            "postStart profile remoteEnv"
        ]
    );

    project.clear_steps();
    let _ = project.dc("up --wait");
    assert_eq!(
        project.steps(),
        [
            "postCreate profile remoteEnv",
            "postStart profile remoteEnv"
        ]
    );
}
