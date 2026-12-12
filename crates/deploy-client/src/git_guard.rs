//! Pre-deploy Git safety checks for preparation and push.
use crate::PushError;
use std::{path::Path, process::Command};

fn run_git(cwd: &Path, args: &[&str]) -> Result<std::process::Output, PushError> {
    Command::new("git")
        .env_remove("R2WARE_PUBLISH_INTENT")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| PushError::new("git", format!("failed to run git: {e}")))
}

/// Compare Git's effective origin with the configured Dash destination before
/// giving the service either half of the one-time credential.
pub(crate) fn verify_destination(origin: &str, site: &str) -> Result<(), PushError> {
    let mismatch = || PushError::new("git", "One-time publication requires the same HTTPS Dash origin and /git/<site>.git repository");
    let dash = reqwest::Url::parse(origin).map_err(|_| mismatch())?;
    let output = run_git(Path::new("."), &["remote", "get-url", "--all", "origin"])?;
    let raw = std::str::from_utf8(&output.stdout).map_err(|_| mismatch())?;
    let raw = raw.strip_suffix('\n').unwrap_or(raw);
    let repo = reqwest::Url::parse(raw).map_err(|_| mismatch())?;
    let path = format!("git/{site}.git");
    if !output.status.success()
        || dash.scheme() != "https"
        || repo.origin() != dash.origin()
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || raw.contains(['@', '?', '#', '\\'])
        || !raw.split_once("://").is_some_and(|(_, rest)| {
            rest.split_once('/').is_some_and(|(host, suffix)| {
                !host.is_empty() && suffix == path
            })
        })
    {
        return Err(mismatch());
    }
    Ok(())
}

fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn parse_ls_remote_sha<'a>(stdout: &'a str, expected_ref: &str) -> Option<&'a str> {
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let sha = parts.next()?;
        let reference = parts.next()?;
        if reference == expected_ref && parts.next().is_none() && !sha.is_empty() {
            return Some(sha);
        }
    }
    None
}

/// Verify that `cwd` is on `expected_branch` (non-detached), has a completely clean
/// worktree, and has `HEAD == origin/<expected_branch>`.
pub fn verify(cwd: &Path, expected_branch: &str) -> Result<(), PushError> {
    let branch_output = run_git(cwd, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    if !branch_output.status.success() {
        return Err(PushError::new(
            "git",
            "cannot verify Git branch: detached HEAD or not inside a Git repository",
        ));
    }
    let current_branch = String::from_utf8(branch_output.stdout)
        .map_err(|_| PushError::new("git", "current Git branch name is not valid UTF-8"))?;
    let current_branch = current_branch.trim_end_matches(['\r', '\n']);
    if current_branch != expected_branch {
        return Err(PushError::new(
            "git",
            format!(
                "current Git branch {current_branch:?} does not match target branch {expected_branch:?}"
            ),
        ));
    }

    let status_output = run_git(cwd, &["status", "--porcelain", "--untracked-files=all"])?;
    if !status_output.status.success() {
        return Err(PushError::new(
            "git",
            "git status failed; ensure the working directory is inside a valid Git repository",
        ));
    }
    if !status_output.stdout.is_empty() {
        return Err(PushError::new(
            "git",
            "working tree is not clean; commit or stash all staged, unstaged, and untracked changes before deploying",
        ));
    }

    let head_output = run_git(cwd, &["rev-parse", "HEAD"])?;
    if !head_output.status.success() {
        return Err(PushError::new("git", "cannot resolve local HEAD commit"));
    }
    let local_sha = String::from_utf8(head_output.stdout)
        .map_err(|_| PushError::new("git", "invalid UTF-8 from git rev-parse HEAD"))?;
    let local_sha = local_sha.trim();
    if local_sha.is_empty() || !local_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PushError::new("git", "invalid commit SHA from git rev-parse HEAD"));
    }

    if std::env::var_os("PFLY_REVISION").is_some_and(|expected| expected != local_sha) {
        return Err(PushError::new("git", "HEAD does not match PFLY_REVISION"));
    }

    let remote_ref = format!("refs/heads/{expected_branch}");
    let remote_output = run_git(cwd, &["ls-remote", "--exit-code", "--", "origin", &remote_ref])?;
    if !remote_output.status.success() {
        let message = if remote_output.status.code() == Some(2) {
            format!("remote branch origin/{expected_branch} does not exist; push the branch before deploying")
        } else {
            format!("cannot verify origin/{expected_branch} via git ls-remote")
        };
        return Err(PushError::new("git", message));
    }
    let remote_stdout = String::from_utf8(remote_output.stdout)
        .map_err(|_| PushError::new("git", "invalid UTF-8 from git ls-remote"))?;
    let remote_sha = parse_ls_remote_sha(&remote_stdout, &remote_ref).ok_or_else(|| {
        PushError::new(
            "git",
            format!("remote ref {remote_ref} was not returned by origin"),
        )
    })?;

    if local_sha != remote_sha {
        return Err(PushError::new(
            "git",
            format!(
                "local HEAD ({}) does not match origin/{expected_branch} ({}); push or pull before deploying",
                short_sha(local_sha),
                short_sha(remote_sha)
            ),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn commit(cwd: &Path, msg: &str) {
        git(
            cwd,
            &[
                "-c",
                "user.name=Takeoff Test",
                "-c",
                "user.email=takeoff@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                msg,
            ],
        );
    }

    fn synced_repo(branch: &str) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("origin.git");
        let work = root.path().join("work");
        std::fs::create_dir(&bare).unwrap();
        std::fs::create_dir(&work).unwrap();
        git(&bare, &["init", "--bare", &format!("--initial-branch={branch}")]);
        git(&work, &["init", &format!("--initial-branch={branch}")]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        std::fs::write(work.join("index.html"), "hello\n").unwrap();
        git(&work, &["add", "index.html"]);
        commit(&work, "initial");
        git(&work, &["push", "-u", "origin", branch]);
        (root, work)
    }

    #[test]
    fn passes_when_clean_on_matching_branch_synced_with_origin() {
        let (_root, work) = synced_repo("main");
        verify(&work, "main").unwrap();
    }

    #[test]
    fn fails_on_dirty_tracked_file() {
        let (_root, work) = synced_repo("main");
        std::fs::write(work.join("index.html"), "modified\n").unwrap();
        let err = verify(&work, "main").unwrap_err().to_string();
        assert!(err.contains("not clean"), "{err}");
    }

    #[test]
    fn fails_on_untracked_file() {
        let (_root, work) = synced_repo("main");
        std::fs::write(work.join("untracked.txt"), "hi\n").unwrap();
        let err = verify(&work, "main").unwrap_err().to_string();
        assert!(err.contains("not clean"), "{err}");
    }

    #[test]
    fn fails_on_detached_head() {
        let (_root, work) = synced_repo("main");
        git(&work, &["switch", "--detach"]);
        let err = verify(&work, "main").unwrap_err().to_string();
        assert!(err.contains("detached HEAD"), "{err}");
    }

    #[test]
    fn fails_on_wrong_branch() {
        let (_root, work) = synced_repo("main");
        let err = verify(&work, "preview").unwrap_err().to_string();
        assert!(err.contains("does not match target branch"), "{err}");
    }

    #[test]
    fn fails_on_unpushed_local_commit() {
        let (_root, work) = synced_repo("main");
        std::fs::write(work.join("index.html"), "v2\n").unwrap();
        git(&work, &["add", "index.html"]);
        commit(&work, "unpushed");
        let err = verify(&work, "main").unwrap_err().to_string();
        assert!(err.contains("does not match origin/main"), "{err}");
    }

    #[test]
    fn fails_on_missing_remote_branch() {
        let (_root, work) = synced_repo("main");
        git(&work, &["switch", "-c", "preview"]);
        let err = verify(&work, "preview").unwrap_err().to_string();
        assert!(err.contains("origin/preview does not exist"), "{err}");
    }

    #[test]
    fn fails_outside_git_repository() {
        let dir = tempfile::tempdir().unwrap();
        let err = verify(dir.path(), "main").unwrap_err().to_string();
        assert!(err.contains("not inside a Git repository"), "{err}");
    }
}
