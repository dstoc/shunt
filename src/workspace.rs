//! Local Git materialization for the command executor.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

pub struct Checkout {
    directory: TempDir,
    pub revision: String,
}

impl Checkout {
    /// Clone committed content into a new directory, including for a repeated run.
    pub fn create(repository: &Path, requested: &str) -> Result<Self> {
        ensure!(
            repository.is_absolute(),
            "expected an absolute local repository path"
        );
        ensure!(!requested.is_empty(), "missing Git revision");
        let directory = tempfile::tempdir().context("create executor workspace")?;
        let clone = git()
            .args(["clone", "--no-local", "--no-checkout", "--quiet", "--"])
            .arg(repository)
            .arg(directory.path())
            .status()?;
        ensure!(clone.success(), "Git clone failed");
        let is_oid =
            matches!(requested.len(), 40 | 64) && requested.bytes().all(|c| c.is_ascii_hexdigit());
        let reference = if is_oid {
            requested.to_owned()
        } else {
            let branch = format!("refs/heads/{requested}");
            ensure!(
                git()
                    .args(["check-ref-format", &branch])
                    .status()?
                    .success(),
                "invalid branch name"
            );
            format!("refs/remotes/origin/{requested}")
        };
        let revision = git_text(
            directory.path(),
            [
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        )?;
        let checkout = git()
            .current_dir(directory.path())
            .args(["checkout", "--quiet", "--detach", &revision, "--"])
            .status()?;
        ensure!(checkout.success(), "Git checkout failed");
        let revision = git_text(directory.path(), ["rev-parse", "--verify", "HEAD"])?;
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
            std::env::var_os("PATH").unwrap_or_else(|| OsStr::new("/usr/bin:/bin").into()),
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
