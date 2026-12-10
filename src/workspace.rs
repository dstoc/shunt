//! Resolve local repository declarations and prepare a fresh agent workspace.

use std::collections::BTreeSet;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use crate::protocol::{CheckoutRevision, Repository};

impl Repository {
    /// Freeze a named ref when loading local configuration. Exact IDs need only
    /// be reachable on the executor. Shunt does not create refs to retain them.
    pub fn local(path: PathBuf, requested: String) -> Result<Self> {
        Self::local_until(path, requested, Instant::now() + GIT_LOOKUP_TIMEOUT)
    }

    fn local_until(path: PathBuf, requested: String, deadline: Instant) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "expected an absolute local repository path"
        );
        let commit = if is_object_id(&requested) {
            requested.to_ascii_lowercase()
        } else {
            ensure!(path.is_dir(), "configured local repository is unavailable");
            let reference = if requested == "HEAD" {
                "HEAD".to_owned()
            } else {
                let branch = format!("refs/heads/{requested}");
                git_text_until(&path, ["check-ref-format", &branch], deadline)
                    .context("invalid Git branch name")?;
                branch
            };
            git_text_until(
                &path,
                [
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{reference}^{{commit}}"),
                ],
                deadline,
            )
            .with_context(|| {
                format!(
                    "configured repository has no commit for {}",
                    display_revision(&requested)
                )
            })?
        };
        ensure!(is_object_id(&commit), "invalid resolved commit ID");
        Ok(Self {
            path,
            revision: requested,
            commit,
        })
    }

    /// Resolve a repository declaration on the local filesystem.
    pub fn local_context(path: PathBuf, requested: String) -> Result<Self> {
        Self::local_context_until(path, requested, Instant::now() + GIT_LOOKUP_TIMEOUT)
    }

    /// Share one lookup budget across all declarations in a launch.
    pub fn local_context_until(
        path: PathBuf,
        requested: String,
        deadline: Instant,
    ) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "expected an absolute local repository path"
        );
        let root = path
            .canonicalize()
            .context("local repository is unavailable")?;
        let bare =
            git_text_until(&root, ["rev-parse", "--is-bare-repository"], deadline)? == "true";
        let root_option = if bare {
            "--absolute-git-dir"
        } else {
            "--show-toplevel"
        };
        let reported = git_text_until(&root, ["rev-parse", root_option], deadline)?;
        ensure!(
            Path::new(&reported) == root,
            "expected a local Git repository root"
        );
        let mut repository = Self::local_until(root.clone(), requested, deadline)?;
        if is_object_id(&repository.revision) {
            ensure!(
                git_text_until(&root, ["cat-file", "-t", &repository.commit], deadline)?
                    == "commit",
                "local repository object is not a commit"
            );
        }
        // Keep the declared source for offline provenance and executor checkout.
        repository.path = path;
        Ok(repository)
    }

    pub fn valid_frozen_commit(&self) -> bool {
        is_object_id(&self.commit)
            && !self.commit.bytes().any(|byte| byte.is_ascii_uppercase())
            && (!is_object_id(&self.revision) || self.commit.eq_ignore_ascii_case(&self.revision))
    }
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn display_revision(value: &str) -> &str {
    if value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
    {
        value
    } else {
        "the requested ref"
    }
}

pub struct Workspace {
    directory: TempDir,
    pub checkouts: Vec<CheckoutRevision>,
}

impl Workspace {
    /// Prepare every checkout before the harness starts. The harness always uses
    /// the workspace root. Dropping the temporary directory also drops any partial setup.
    pub fn prepare(repositories: &[(&Repository, &str)]) -> Result<Self> {
        Self::prepare_in(repositories, None)
    }

    /// Use the runner's configured parent when present, otherwise the OS temp directory.
    pub fn prepare_in(repositories: &[(&Repository, &str)], parent: Option<&Path>) -> Result<Self> {
        let mut destinations = BTreeSet::new();
        for (repository, relative) in repositories {
            crate::context::validate_workspace_path(relative).map_err(anyhow::Error::msg)?;
            ensure!(
                destinations.insert(*relative),
                "duplicate checkout destination"
            );
            ensure!(
                repository.path.is_absolute(),
                "expected an absolute local repository path"
            );
            ensure!(is_object_id(&repository.commit), "invalid frozen commit ID");
        }
        for relative in &destinations {
            ensure!(
                !relative
                    .match_indices('/')
                    .any(|(offset, _)| destinations.contains(&relative[..offset])),
                "nested checkout destination"
            );
        }
        let directory = match parent {
            Some(path) => tempfile::tempdir_in(path),
            None => tempfile::tempdir(),
        }
        .context("create executor workspace")?;
        let mut checkouts = Vec::with_capacity(repositories.len());
        for (repository, relative) in repositories {
            let path = directory.path().join(relative);
            checkout(repository, &path)?;
            checkouts.push(CheckoutRevision {
                checkout_dir: (*relative).to_owned(),
                commit: repository.commit.clone(),
            });
        }
        Ok(Self {
            directory,
            checkouts,
        })
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }
}

fn checkout(repository: &Repository, path: &Path) -> Result<()> {
    ensure!(
        repository.path.is_dir(),
        "configured local repository is unavailable"
    );
    std::fs::create_dir_all(path).context("create declared checkout directory")?;
    let clone = git()
        .args(["clone", "--no-local", "--no-checkout", "--quiet", "--"])
        .arg(&repository.path)
        .arg(path)
        .status()?;
    ensure!(
        clone.success(),
        "cannot clone configured local Git repository"
    );
    let checkout = git()
        .current_dir(path)
        .args(["checkout", "--quiet", "--detach", &repository.commit, "--"])
        .status()?;
    if !checkout.success() {
        bail!(
            "frozen commit {} for {} is unavailable in a fresh checkout",
            repository.commit,
            display_revision(&repository.revision)
        );
    }
    let revision = git_text(path, ["rev-parse", "--verify", "HEAD"])?;
    ensure!(
        revision == repository.commit,
        "Git checkout differs from frozen commit"
    );
    Ok(())
}

fn git() -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["-c", "core.hooksPath=/dev/null"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

pub const GIT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(8);
const GIT_COMMAND_BUDGET: Duration = Duration::from_secs(2);

fn git_text<const N: usize>(dir: &Path, args: [&str; N]) -> Result<String> {
    git_text_until(dir, args, Instant::now() + GIT_COMMAND_BUDGET)
}

fn git_text_until<const N: usize>(
    dir: &Path,
    args: [&str; N],
    deadline: Instant,
) -> Result<String> {
    let now = Instant::now();
    ensure!(now < deadline, "Git revision lookup timed out");
    let deadline = deadline.min(now + GIT_COMMAND_BUDGET);
    let mut output = tempfile::tempfile().context("capture Git lookup")?;
    let mut child = git()
        .current_dir(dir)
        .args(args)
        .stdout(output.try_clone()?)
        .spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "Git revision lookup failed");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait()?;
            bail!("Git revision lookup timed out");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    output.rewind()?;
    let mut text = String::new();
    output.take(8193).read_to_string(&mut text)?;
    ensure!(text.len() <= 8192, "Git lookup output exceeded its limit");
    Ok(text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn configured_workspace_parent_must_exist_in_the_executor() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("executor-workspaces");
        let error = Workspace::prepare_in(&[], Some(&parent)).err().unwrap();
        assert_eq!(error.to_string(), "create executor workspace");
        assert!(!parent.exists());
    }

    #[test]
    fn local_repository_rejects_relative_paths_subdirs_bad_refs_and_non_commits() {
        // Relative paths are rejected before invoking git.
        assert!(Repository::local(PathBuf::from("relative/repo"), "HEAD".into()).is_err());
        assert!(Repository::local_context(PathBuf::from("relative/repo"), "HEAD".into()).is_err());

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        let sub = repo.join("nested");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("file.txt"), "hello\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "initial"]);

        // Subdirectory inside a repo is rejected by local_context (requires repo root).
        let err = Repository::local_context(sub, "HEAD".into()).err().unwrap();
        assert!(err.to_string().contains("repository root"), "{err}");

        // Option-injection and invalid ref names are rejected.
        for bad_ref in ["--upload-pack=evil", "../escape", "bad..ref", ""] {
            assert!(
                Repository::local_context(repo.clone(), bad_ref.into()).is_err(),
                "accepted bad ref {bad_ref:?}"
            );
        }

        // Non-commit object IDs (tree hash) are rejected.
        let tree_id = git(&repo, &["rev-parse", "HEAD^{tree}"]);
        let err = Repository::local_context(repo.clone(), tree_id)
            .err()
            .unwrap();
        assert!(err.to_string().contains("not a commit"), "{err}");

        // Valid HEAD resolves and passes valid_frozen_commit; uppercase commit fails.
        let mut resolved = Repository::local_context(repo, "HEAD".into()).unwrap();
        assert!(resolved.valid_frozen_commit());
        resolved.commit = resolved.commit.to_ascii_uppercase();
        assert!(!resolved.valid_frozen_commit());
    }
}
