use super::*;
use crate::artifacts::Receipt;
use crate::artifacts::folder::{CheckedFolder, Entry, MAX_FILES, Publish, manifest_digest};
use artifacts::{AttachmentAuthority, Publisher};

impl Store {
    pub fn publish_folder<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        publish: Publish,
        folder: CheckedFolder,
    ) -> Result<Receipt> {
        let selected = project;
        let (project, principal) = self.work_project(key, selected)?;
        let tx = self.db.transaction()?;
        let issue = issue.into().resolve(&tx, selected)?;
        issues::require_project_issue(&tx, project, &issue)?;
        let receipt = publish_in(
            &tx,
            &issue,
            Publisher::Member(principal.id()),
            publish,
            folder,
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn publish_integration_folder(
        &mut self,
        key: &str,
        preflight: AttachmentAuthority,
        publish: Publish,
        folder: CheckedFolder,
    ) -> Result<Receipt> {
        self.with_integration_attachment(key, preflight, |tx, authority| {
            publish_in(
                tx,
                &authority.issue(),
                Publisher::Integration(authority),
                publish,
                folder,
            )
        })
    }

    pub fn folder_current<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        name: String,
    ) -> Result<Receipt> {
        let (tx, issue) = self.artifact_read_scope(key, project, issue)?;
        tx.query_row(
            "SELECT id,base_version+1,version FROM artifact_folders WHERE issue=? AND name=?
                 ORDER BY base_version DESC LIMIT 1",
            params![issue, name],
            |row| {
                Ok(Receipt {
                    version_id: row.get(0)?,
                    issue_version: row.get(1)?,
                    version: row.get(2)?,
                })
            },
        )
        .optional()?
        .ok_or(Error::MissingArtifact)
    }

    pub fn folder_manifest<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        id: Uuid,
    ) -> Result<Vec<Entry>> {
        let (tx, issue) = self.artifact_read_scope(key, project, issue)?;
        let version = id.to_string();
        manifest(&tx, &issue, &version)
    }

    pub fn folder_member<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        id: Uuid,
        path: String,
    ) -> Result<Vec<u8>> {
        let (tx, issue) = self.artifact_read_scope(key, project, issue)?;
        tx.query_row(
            "SELECT b.content FROM artifact_folders f
             JOIN artifact_folder_members m ON m.folder=f.id
             JOIN artifact_blobs b ON b.sha256=m.sha256
             WHERE f.issue=? AND f.id=? AND m.path=?",
            params![issue, id.to_string(), path],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::MissingArtifact)
    }
}

fn publish_in(
    tx: &Transaction<'_>,
    issue: &str,
    publisher: Publisher<'_>,
    publish: Publish,
    folder: CheckedFolder,
) -> Result<Receipt> {
    let hash = folder.digest();
    let request_id = publish.request_id.to_string();
    let previous = tx
        .query_row(
            "SELECT id,base_version,version,publication_sequence,
                    name=?3 AND base_version=?4 AND manifest_sha256=?5
             FROM artifact_folders WHERE issue=?1 AND request_id=?2",
            params![issue, request_id, publish.name, publish.base_version, hash],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, i64>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?;
    if let Some((version_id, base, version, sequence, exact)) = previous {
        if !exact || !publisher.matches_receipt(tx, issue, base, sequence)? {
            return Err(Error::Conflict(
                "request ID already used for a different folder upload",
            ));
        }
        return Ok(Receipt {
            version_id,
            version,
            issue_version: base + 1,
        });
    }

    project_archive::allow_issue_write(tx, issue)?;
    let (base, entry): (i64, Option<i64>) = tx
        .query_row(
            "SELECT version,state_entry_version FROM issues WHERE id=?",
            [issue],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(Error::Missing)?;
    if base != publish.base_version {
        return Err(Error::Conflict("stale artifact base version"));
    }
    let issue_version = base
        .checked_add(1)
        .ok_or(Error::Conflict("issue version exhausted"))?;
    artifacts::ensure_new_upload_request(tx, issue, &request_id)?;
    let version = artifacts::next_version(tx, issue, &publish.name)?;
    let version_id = Uuid::new_v4().to_string();
    let sequence = publisher.record(tx, issue, issue_version)?;
    tx.execute(
        "INSERT INTO artifact_folders(id,issue,name,request_id,base_version,state_entry_version,manifest_sha256,version,publication_sequence)
         VALUES(?,?,?,?,?,?,?,?,?)",
        params![version_id, issue, publish.name, request_id, base, entry, hash, version, sequence],
    )?;
    for file in folder.files {
        tx.execute(
            "INSERT INTO artifact_blobs VALUES(?,?) ON CONFLICT(sha256) DO NOTHING",
            params![file.digest, file.content],
        )?;
        tx.execute(
            "INSERT INTO artifact_folder_members VALUES(?,?,?,?)",
            params![version_id, file.entry.path, file.entry.bytes, file.digest],
        )?;
    }
    Ok(Receipt {
        version_id,
        version,
        issue_version,
    })
}

pub(super) fn manifest(db: &Connection, issue: &str, version: &str) -> Result<Vec<Entry>> {
    let expected: Vec<u8> = db
        .query_row(
            "SELECT manifest_sha256 FROM artifact_folders WHERE id=? AND issue=?",
            params![version, issue],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::MissingArtifact)?;
    let entries = entries(db, version)?;
    verify_manifest(&entries, &expected).map_err(|_| Error::InvalidFolderManifest)?;
    Ok(entries)
}

fn entries(db: &Connection, folder: &str) -> rusqlite::Result<Vec<Entry>> {
    db.prepare(
        "SELECT path,bytes,lower(hex(sha256)) FROM artifact_folder_members
         WHERE folder=? ORDER BY path LIMIT ?",
    )?
    .query_map(params![folder, MAX_FILES + 1], |row| {
        Ok(Entry {
            path: row.get(0)?,
            bytes: row.get(1)?,
            sha256: row.get(2)?,
        })
    })?
    .collect()
}

fn verify_manifest(entries: &[Entry], expected: &[u8]) -> anyhow::Result<()> {
    anyhow::ensure!(
        manifest_digest(entries.iter())? == expected,
        "folder manifest SHA-256 mismatch"
    );
    Ok(())
}

/// Foreign keys and the blob verifier already cover content existence and SHA-256.
/// Check each manifest's shape and digest, and each member's declared length.
pub(crate) fn verify_manifests(db: &Connection) -> anyhow::Result<()> {
    let mut folders = db.prepare("SELECT id,manifest_sha256 FROM artifact_folders")?;
    let mut rows = folders.query([])?;
    while let Some(row) = rows.next()? {
        let version: String = row.get(0)?;
        let expected: Vec<u8> = row.get(1)?;
        verify_manifest(&entries(db, &version)?, &expected)?;
    }
    let lengths_ok: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM artifact_folder_members m JOIN artifact_blobs b USING(sha256)
            WHERE m.bytes<>length(b.content))",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(lengths_ok, "folder member length mismatch");
    Ok(())
}
