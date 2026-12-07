//! Generate the runner credential locally and send it in the owner-authenticated request.
//! Shunt persists only its verifier.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::{
    fs::{AtFlags, Mode, OFlags, RenameFlags, open, openat, renameat_with, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const PATH: &str = "/v1/runners";
pub(crate) const KEY_PATH: &str = "/v1/runners/{id}/key";

pub(crate) fn key_path(id: Uuid) -> String {
    format!("/v1/runners/{id}/key")
}

pub(crate) const PREFIX: &str = "sk-shn-";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Register {
    pub(crate) name: String,
    pub(crate) bearer: String,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct Registered {
    pub(crate) id: Uuid,
    pub(crate) name: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RotateKey {
    pub(crate) generation: i64,
    pub(crate) bearer: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RevokeKey {
    pub(crate) generation: i64,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct KeyStatus {
    pub(crate) generation: i64,
    pub(crate) revoked: bool,
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.trim() == name
        && !name.chars().any(char::is_control)
}

pub(crate) fn valid_bearer(key: &str) -> bool {
    valid_typed_bearer(key, PREFIX)
}

fn valid_typed_bearer(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix).is_some_and(|tail| {
        tail.len() == 64
            && tail
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn read_private(file: &File, prefix: &str, kind: &str) -> Result<String> {
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.nlink() == 1
            && metadata.mode() & 0o7777 == 0o600,
        "{kind} key file must be a private regular file owned by you (mode 0600)"
    );
    let mut buffer = Vec::new();
    file.take((prefix.len() + 64 + 2) as u64)
        .read_to_end(&mut buffer)?;
    let key = std::str::from_utf8(&buffer)
        .ok()
        .map(|key| key.strip_suffix('\n').unwrap_or(key))
        .filter(|key| valid_typed_bearer(key, prefix))
        .with_context(|| format!("existing file does not contain a {kind} key"))?;
    Ok(key.to_owned())
}

fn open_key(parent: &File, name: &OsStr) -> Result<File, Errno> {
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
}

/// Read an existing registered credential. A daemon must not generate or register
/// a credential as a side effect of opening its configuration.
pub(crate) fn read_registered_key(path: &Path) -> Result<String> {
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("open registered runner key file")?,
    );
    read_private(&file, PREFIX, "runner")
}

fn publish_key(parent: &File, name: &OsStr, prefix: &str, kind: &str) -> Result<File> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("generate {kind} key"))?;
    let key = format!("{prefix}{}", hex::encode(bytes));
    let temp = format!(".shunt-{kind}-key-{}", Uuid::new_v4());
    let mut file = File::from(openat(
        parent,
        &temp,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let mut pending = true;
    let publish = (|| -> Result<File> {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        writeln!(file, "{key}")?;
        file.sync_all()?;
        file.rewind()?;
        match renameat_with(parent, &temp, parent, name, RenameFlags::NOREPLACE) {
            Ok(()) => {
                pending = false;
                Ok(file)
            }
            Err(Errno::EXIST) => {
                open_key(parent, name).with_context(|| format!("open {kind} key file"))
            }
            Err(error) => Err(error).with_context(|| format!("save {kind} key file")),
        }
    })();
    if pending {
        let _ = unlinkat(parent, &temp, AtFlags::empty());
    }
    publish
}

pub(crate) fn key_file(path: &Path, sync: impl Fn(&File) -> io::Result<()>) -> Result<String> {
    durable_key_file(path, PREFIX, "runner", sync)
}

pub(crate) fn durable_key_file(
    path: &Path,
    prefix: &str,
    kind: &str,
    sync: impl Fn(&File) -> io::Result<()>,
) -> Result<String> {
    let name = path
        .file_name()
        .with_context(|| format!("provide a {kind} key file path"))?;
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = File::from(
        open(
            directory,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("open {kind} key directory"))?,
    );
    let file = match open_key(&parent, name) {
        Ok(file) => file,
        Err(Errno::NOENT) => publish_key(&parent, name, prefix, kind)?,
        Err(error) => return Err(error).with_context(|| format!("open {kind} key file")),
    };
    let key = read_private(&file, prefix, kind)?;
    // A retry can open the winner's file before its publisher synced the directory.
    sync(&file).with_context(|| format!("sync {kind} key file"))?;
    sync(&parent).with_context(|| format!("sync {kind} key directory"))?;
    Ok(key)
}

pub(crate) fn register(endpoint: &str, name: String, path: &Path) -> Result<()> {
    ensure!(valid_name(&name), "provide a runner name of 1 to 64 bytes");
    let key = crate::api_key::read()?;
    ensure!(
        crate::api_key::Kind::of(&key) == Some(crate::api_key::Kind::Owner),
        "runner registration requires an owner key"
    );
    let registered = register_durable(endpoint, &key, name, path, File::sync_all)?;
    crate::print_json(&serde_json::to_vec(&registered)?)
}

fn register_durable(
    endpoint: &str,
    owner_key: &str,
    name: String,
    path: &Path,
    sync: impl Fn(&File) -> io::Result<()>,
) -> Result<Registered> {
    let api = crate::client::Api::new(endpoint)?;
    let body = Register {
        name,
        bearer: key_file(path, sync)?,
    };
    let bytes = crate::client::request_bounded(api.post(PATH, owner_key, &body), 8 * 1024)?;
    let registered: Registered = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("invalid runner registration response"))?;
    ensure!(
        registered.name == body.name,
        "runner registration returned a different name"
    );
    Ok(registered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, net::TcpListener};

    #[test]
    fn retry_syncs_existing_key_and_directory_before_post() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key = dir.path().join("runner.key");
        let secret = key_file(&key, File::sync_all)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let endpoint = format!("http://{}", listener.local_addr()?);

        for fail_directory in [false, true] {
            let order = RefCell::new(Vec::new());
            let failure = register_durable(
                &endpoint,
                "sk-shu-synthetic-owner",
                "test runner".into(),
                &key,
                |file| {
                    let directory = file.metadata()?.is_dir();
                    order.borrow_mut().push(directory);
                    if fail_directory == directory {
                        Err(io::Error::other("injected sync failure"))
                    } else {
                        file.sync_all()
                    }
                },
            )
            .err()
            .context("sync failure must abort registration")?;
            if fail_directory {
                assert_eq!(failure.to_string(), "sync runner key directory");
                assert_eq!(*order.borrow(), [false, true]);
            } else {
                assert_eq!(failure.to_string(), "sync runner key file");
                assert_eq!(*order.borrow(), [false]);
            }
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert!(key_file(&key, File::sync_all)? == secret);
        }
        Ok(())
    }
}
