//! Resolve the tracer's local repository configuration and materialize a fresh checkout.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use crate::protocol::Repository;

impl Repository {
    /// Freeze a named ref when loading local configuration. Exact IDs need only
    /// be reachable on the executor. Shunt does not create refs to retain them.
    pub fn local(path: PathBuf, requested: String) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "expected an absolute local repository path"
        );
        let commit = if is_object_id(&requested) {
            requested.to_ascii_lowercase()
        } else {
            let reference = if requested == "HEAD" {
                "HEAD".to_owned()
            } else {
                let branch = format!("refs/heads/{requested}");
                ensure!(
                    git()
                        .args(["check-ref-format", &branch])
                        .status()?
                        .success(),
                    "invalid Git branch name"
                );
                branch
            };
            ensure!(path.is_dir(), "configured local repository is unavailable");
            git_text(
                &path,
                [
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{reference}^{{commit}}"),
                ],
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
    directory: TempDir,
    pub revision: String,
}

impl Checkout {
    /// The configured commit must be available from a normal, fresh clone.
    pub fn create(repository: &Repository) -> Result<Self> {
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
        let clone = git()
            .args(["clone", "--no-local", "--no-checkout", "--quiet", "--"])
            .arg(&repository.path)
            .arg(directory.path())
            .status()?;
        ensure!(
            clone.success(),
            "cannot clone configured local Git repository"
        );
        let checkout = git()
            .current_dir(directory.path())
            .args(["checkout", "--quiet", "--detach", &repository.commit, "--"])
            .status()?;
        if !checkout.success() {
            bail!(
                "frozen commit {} for {} is unavailable in a fresh checkout",
                repository.commit,
                display_revision(&repository.revision)
            );
        }
        let revision = git_text(directory.path(), ["rev-parse", "--verify", "HEAD"])?;
        ensure!(
            revision == repository.commit,
            "Git checkout differs from frozen commit"
        );
        Ok(Self {
            directory,
            revision,
        })
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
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
        .args(["-c", "core.hooksPath=/dev/null"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn git_text<const N: usize>(dir: &Path, args: [&str; N]) -> Result<String> {
    let result = git()
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::piped())
        .output()?;
    ensure!(result.status.success(), "Git revision lookup failed");
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}
