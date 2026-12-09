//! Resolve credentials without putting file contents or paths in diagnostics.
use std::{ffi::OsString, fs::File, io::Read};

use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, open};

const FILE_LIMIT: usize = 4096;

pub(crate) struct Setting {
    pub value: OsString,
    pub source: &'static str,
}

pub(crate) fn get(name: &str, file_name: &str) -> Result<Option<Setting>> {
    match (std::env::var_os(name), std::env::var_os(file_name)) {
        (None, None) => Ok(None),
        (Some(_), Some(_)) => anyhow::bail!("set only one of {name} and {file_name}"),
        (Some(value), None) => Ok(Some(Setting {
            value,
            source: "environment",
        })),
        (None, Some(path)) => {
            // Do not hang on a FIFO during offline help. Follow symlinks to allow
            // secrets mounted by a container manager, and check the opened file.
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let fd = open(path.as_os_str(), flags, Mode::empty())
                .with_context(|| format!("cannot open credential file from {file_name}"))?;
            let file = File::from(fd);
            ensure!(
                file.metadata()?.is_file(),
                "{file_name} must point to a regular file"
            );
            let mut bytes = Vec::new();
            file.take(FILE_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)
                .with_context(|| format!("cannot read credential file from {file_name}"))?;
            ensure!(
                bytes.len() <= FILE_LIMIT,
                "{file_name} exceeds {FILE_LIMIT} bytes"
            );
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
                if bytes.last() == Some(&b'\r') {
                    bytes.pop();
                }
            }
            let value = String::from_utf8(bytes)
                .map_err(|_| anyhow::anyhow!("{file_name} must contain a UTF-8 credential"))?;
            ensure!(
                !value.is_empty() && !value.contains(['\r', '\n', '\0']),
                "{file_name} must contain a single non-empty credential"
            );
            Ok(Some(Setting {
                value: value.into(),
                source: "file",
            }))
        }
    }
}

pub(crate) fn server_seed() -> Result<String> {
    get("SHUNT_SERVER_SEED", "SHUNT_SERVER_SEED_FILE")?
        .context("configure SHUNT_SERVER_SEED or SHUNT_SERVER_SEED_FILE")?
        .value
        .into_string()
        .map_err(|_| anyhow::anyhow!("server seed must be hex"))
}
