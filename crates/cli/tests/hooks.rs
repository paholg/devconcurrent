//! End-to-end tests for hooks, in a project without a devcontainer.

use std::path::Path;
use std::process::Command;

fn run(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn after_worktree_create_only_runs_for_new_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let repo = dir.join("demo");
    let log = dir.join("log");
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "[projects.demo]\npath = {repo:?}\nworktreeFolder = {:?}\n\
             [hooks]\n\
             beforeUp = {{ a = \"echo beforeUp $(pwd -P) >> {log}\" }}\n\
             afterWorktreeCreate = {{ a = \"echo afterWorktreeCreate $(pwd -P) >> {log}\" }}\n\
             afterUp = {{ a = \"echo afterUp $(pwd -P) >> {log}\" }}\n",
            dir.join("worktrees"),
            log = log.display(),
        ),
    )
    .unwrap();
    run(Command::new("git").args(["init", "--quiet"]).arg(&repo));
    run(Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(["commit", "--quiet", "--allow-empty", "-m", "test"])
        .current_dir(&repo));

    let hooks_of_up = |workspace: &str| {
        let _ = std::fs::remove_file(&log);
        run(Command::new(env!("CARGO_BIN_EXE_devconcurrent"))
            .args(["up", workspace])
            .current_dir(&repo)
            .env("HOME", &dir)
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("DEVCONCURRENT_CONFIG", &dir)
            .env_remove("DEVCONCURRENT_PROJECT"));
        std::fs::read_to_string(&log).unwrap()
    };
    let expected = |hooks: &[(&str, &Path)]| -> String {
        hooks
            .iter()
            .map(|(hook, dir)| format!("{hook} {}\n", dir.display()))
            .collect()
    };

    let worktree = dir.join("worktrees/new");
    assert_eq!(
        hooks_of_up("new"),
        expected(&[
            ("beforeUp", &repo),
            ("afterWorktreeCreate", &worktree),
            ("afterUp", &worktree),
        ])
    );
    assert_eq!(
        hooks_of_up("new"),
        expected(&[("beforeUp", &repo), ("afterUp", &worktree)])
    );
    assert_eq!(
        hooks_of_up("demo"),
        expected(&[("beforeUp", &repo), ("afterUp", &repo)])
    );
}
