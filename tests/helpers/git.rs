//! Git operations on repositories created by integration tests.

use std::path::Path;
use std::process::Command;

/// Stage and commit all changes with a fixed identity and signing disabled.
pub fn git_commit_all(dir: &Path) {
    let commit_args = [
        "-c",
        "user.name=pike-tests",
        "-c",
        "user.email=pike-tests@localhost",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--no-verify",
        "-m",
        "test commit",
    ];

    run_git_successfully(dir, &["add", "-A"]);
    run_git_successfully(dir, &commit_args);
}

/// Returns the hash of `HEAD` of the git repository at `dir`.
pub fn git_head(dir: &Path) -> String {
    run_git_successfully(dir, &["rev-parse", "HEAD"])
}

/// Runs `git -C <dir> <args>`, asserts that it succeeded and returns its trimmed stdout.
fn run_git_successfully(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8_lossy(&output.stdout).trim().to_string()
}
