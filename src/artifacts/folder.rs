//! Validation and content identity for a bounded folder upload.
//! Paths identify virtual members. Content is always opaque bytes.

mod cli;
mod source;
pub(crate) use cli::{attach, download};

use std::collections::BTreeSet;

use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::store::Error;

pub(crate) const MAX_FILES: usize = 16;
const MAX_CONTENT: usize = 256 * 1024;
pub(crate) const MAX_PAYLOAD: usize = 512 * 1024;
const MAX_PATH: usize = 240;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub path: String,
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UploadFile {
    entry: Entry,
    content_base64: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    files: Vec<UploadFile>,
}

impl Payload {
    fn sort(&mut self) {
        self.files
            .sort_unstable_by(|a, b| a.entry.path.cmp(&b.entry.path));
    }
}

pub(crate) struct CheckedFile {
    pub entry: Entry,
    pub digest: [u8; 32],
    pub content: Vec<u8>,
}

pub(crate) struct CheckedFolder {
    pub files: Vec<CheckedFile>,
    manifest_hash: [u8; 32],
}

impl CheckedFolder {
    pub(crate) fn validate(body: &[u8]) -> Result<Self> {
        ensure!(body.len() <= MAX_PAYLOAD, "folder payload exceeds 512 KiB");
        let mut payload: Payload = serde_json::from_slice(body)?;
        payload.sort();
        let manifest_hash = manifest_digest(payload.files.iter().map(|file| &file.entry))?;

        let files = payload
            .files
            .into_iter()
            .map(|file| {
                ensure!(
                    file.content_base64.len() <= 4 * file.entry.bytes.div_ceil(3),
                    "folder member content exceeds its declared length"
                );
                let content = STANDARD.decode(file.content_base64)?;
                let digest = file.entry.verify(&content)?;
                Ok(CheckedFile {
                    entry: file.entry,
                    digest,
                    content,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            files,
            manifest_hash,
        })
    }

    #[cfg(test)]
    fn manifest(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(
            &self
                .files
                .iter()
                .map(|file| &file.entry)
                .collect::<Vec<_>>(),
        )?)
    }

    pub(crate) fn digest(&self) -> [u8; 32] {
        self.manifest_hash
    }

    #[cfg(test)]
    fn member(&self, path: &str) -> Option<&[u8]> {
        let index = self
            .files
            .binary_search_by(|file| file.entry.path.as_str().cmp(path))
            .ok()?;
        Some(self.files[index].content.as_slice())
    }
}

impl Entry {
    pub(crate) fn verify(&self, content: &[u8]) -> Result<[u8; 32]> {
        ensure!(content.len() == self.bytes, "folder member length mismatch");
        let hash = digest(&SHA256, content);
        ensure!(
            hex::encode(hash) == self.sha256,
            "folder member SHA-256 mismatch"
        );
        Ok(hash.as_ref().try_into().unwrap())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Publish {
    pub name: String,
    pub request_id: Uuid,
    pub base_version: i64,
}

impl Publish {
    pub(crate) fn validate(&self) -> std::result::Result<(), Error> {
        super::check_name(&self.name)?;
        if self.base_version < 1 {
            return Err(Error::Invalid("invalid artifact base version"));
        }
        Ok(())
    }
}

pub(crate) fn manifest_digest<'a>(
    entries: impl ExactSizeIterator<Item = &'a Entry> + Clone,
) -> Result<[u8; 32]> {
    validate_manifest(entries.clone())?;
    let bytes = serde_json::to_vec(&entries.collect::<Vec<_>>())?;
    Ok(digest(&SHA256, &bytes).as_ref().try_into().unwrap())
}

pub(super) fn validate_manifest<'a>(
    entries: impl ExactSizeIterator<Item = &'a Entry>,
) -> Result<()> {
    ensure!(
        (1..=MAX_FILES).contains(&entries.len()),
        "folder requires 1 to 16 files"
    );
    let mut seen = BTreeSet::new();
    let mut last = None;
    let mut total = 0;
    for entry in entries {
        let path = entry.path.as_str();
        validate_path(path)?;
        ensure!(
            last.is_none_or(|prior| prior < path),
            "folder member paths must be unique and sorted"
        );
        ensure!(
            !path
                .match_indices('/')
                .any(|(i, _)| seen.contains(&path[..i])),
            "folder file and directory paths collide"
        );
        seen.insert(path);
        last = Some(path);
        ensure!(entry.bytes <= super::LIMIT, "folder member exceeds 64 KiB");
        total += entry.bytes;
        ensure!(total <= MAX_CONTENT, "folder content exceeds 256 KiB");
        ensure!(
            entry.sha256.len() == 64
                && entry
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "folder member requires a lowercase SHA-256 digest"
        );
    }
    Ok(())
}

fn validate_path(path: &str) -> Result<()> {
    ensure!(
        path.len() <= MAX_PATH && path.split('/').all(valid_component),
        "invalid folder member path"
    );
    Ok(())
}

fn valid_component(component: &str) -> bool {
    !matches!(component, "" | "." | "..")
        && component
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

#[cfg(test)]
mod tests;
