//! Resolve the tracer's local repository configuration and materialize a fresh checkout.

use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use crate::protocol::Repository;

impl Repository {
    /// Freeze a named ref when loading local configuration. Exact IDs need only
    /// be reachable on the executor. Shunt does not create refs to retain them.
    pub fn local(path: PathBuf, requested: String) -> Result<Self> {
        Self::local_until(path, requested, Instant::now() + LOOKUP_BUDGET)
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
        let deadline = Instant::now() + LOOKUP_BUDGET;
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

pub struct Checkout {
    _directory: TempDir,
    checkout: PathBuf,
    pub revision: String,
}

impl Checkout {
    /// The configured commit must be available from a normal, fresh clone.
    pub fn create(repository: &Repository) -> Result<Self> {
        Self::at(repository, None)
    }

    pub fn at(repository: &Repository, checkout_dir: Option<&str>) -> Result<Self> {
        ensure!(
            repository.path.is_absolute(),
            "expected an absolute local repository path"
        );
        ensure!(is_object_id(&repository.commit), "invalid frozen commit ID");
        ensure!(
            repository.path.is_dir(),
            "configured local repository is unavailable"
        );
        let directory = tempfile::tempdir().context("create executor workspace")?;
        let checkout_path = match checkout_dir {
            Some(relative) => {
                crate::context::validate_workspace_path(relative).map_err(anyhow::Error::msg)?;
                let path = directory.path().join(relative);
                std::fs::create_dir_all(&path).context("create declared checkout directory")?;
                path
            }
            None => directory.path().to_path_buf(),
        };
        let clone = git()
            .args(["clone", "--no-local", "--no-checkout", "--quiet", "--"])
            .arg(&repository.path)
            .arg(&checkout_path)
            .status()?;
        ensure!(
            clone.success(),
            "cannot clone configured local Git repository"
        );
        let checkout = git()
            .current_dir(&checkout_path)
            .args(["checkout", "--quiet", "--detach", &repository.commit, "--"])
            .status()?;
        if !checkout.success() {
            bail!(
                "frozen commit {} for {} is unavailable in a fresh checkout",
                repository.commit,
                display_revision(&repository.revision)
            );
        }
        let revision = git_text(&checkout_path, ["rev-parse", "--verify", "HEAD"])?;
        ensure!(
            revision == repository.commit,
            "Git checkout differs from frozen commit"
        );
        Ok(Self {
            _directory: directory,
            checkout: checkout_path,
            revision,
        })
    }

    pub fn path(&self) -> &Path {
        &self.checkout
    }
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

const LOOKUP_BUDGET: Duration = Duration::from_secs(8);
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
