use std::{
    fs::File,
    io::Read,
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use rustix::fs::{CWD, Dir, Mode, OFlags, open, openat};

use super::{
    Entry, MAX_CONTENT, MAX_FILES, MAX_PATH, MAX_PAYLOAD, Payload, UploadFile, validate_manifest,
    validate_path,
};

const PIN: OFlags = OFlags::PATH.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);
// Every accepted directory contains a file, and each member path has at most
// this many components. Count directories as well as files during enumeration.
const MAX_ENTRIES: usize = MAX_FILES * MAX_PATH.div_ceil(2);

pub(super) fn encode(root: &Path) -> Result<Vec<u8>> {
    ensure!(!root.as_os_str().is_empty(), "expected a source directory");
    // A component-wise open also rejects symlinks before the selected root,
    // including when the command line ends with a slash.
    let flags = PIN | OFlags::DIRECTORY;
    let mut directory = openat(CWD, ".", flags, Mode::empty())?;
    for component in root.components() {
        directory = openat(&directory, component.as_os_str(), flags, Mode::empty())
            .context("open source directory without following symlinks")?;
    }
    let mut snapshot = Snapshot {
        payload: Payload { files: Vec::new() },
        bytes_left: MAX_CONTENT,
        entries_left: MAX_ENTRIES,
    };
    snapshot.walk(directory, "")?;
    snapshot.payload.sort();
    validate_manifest(snapshot.payload.files.iter().map(|file| &file.entry))?;
    let body = serde_json::to_vec(&snapshot.payload)?;
    ensure!(body.len() <= MAX_PAYLOAD, "folder payload exceeds 512 KiB");
    Ok(body)
}

struct Snapshot {
    payload: Payload,
    bytes_left: usize,
    entries_left: usize,
}

impl Snapshot {
    fn walk(&mut self, directory: OwnedFd, prefix: &str) -> Result<()> {
        let readable = openat(
            &directory,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let files_before = self.payload.files.len();
        for entry in Dir::new(readable)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            ensure!(self.entries_left > 0, "too many entries in folder source");
            self.entries_left -= 1;
            let component = name.to_str().context("invalid folder member path")?;
            let path = format!("{prefix}{component}");
            validate_path(&path).with_context(|| format!("source member {path:?}"))?;
            // Pin the inode for inspection without opening a FIFO or device
            // for I/O. A symlink is inspected as a symlink and rejected.
            let member = File::from(openat(&directory, name, PIN, Mode::empty())?);
            let metadata = member.metadata()?;
            if metadata.is_dir() {
                self.walk(member.into(), &format!("{path}/"))?;
            } else {
                ensure!(
                    metadata.is_file(),
                    "source member {path:?} must be a regular file or directory (no symlinks)"
                );
                self.read_member(member, path, metadata.len())?;
            }
        }
        ensure!(
            self.payload.files.len() > files_before,
            "empty source directory {prefix:?}"
        );
        Ok(())
    }

    fn read_member(&mut self, member: File, path: String, size: u64) -> Result<()> {
        ensure!(
            self.payload.files.len() < MAX_FILES,
            "folder requires 1 to 16 files"
        );
        let limit = self.bytes_left.min(super::super::LIMIT);
        ensure!(
            size <= limit as u64,
            "source member {path:?} exceeds folder byte limits"
        );
        // Read the inspected inode through its own descriptor, never by its
        // original pathname. Keep the pin alive until after this read.
        let pinned = format!("/proc/self/fd/{}", member.as_raw_fd());
        let mut bytes = Vec::new();
        open(&pinned, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
            .map(File::from)
            .context("open pinned folder member through /proc")?
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= limit,
            "source member {path:?} exceeds folder byte limits"
        );
        self.bytes_left -= bytes.len();
        self.payload.files.push(UploadFile {
            entry: Entry {
                path,
                bytes: bytes.len(),
                sha256: hex::encode(digest(&SHA256, &bytes)),
            },
            content_base64: STANDARD.encode(&bytes),
        });
        Ok(())
    }
}
