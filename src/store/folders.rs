use super::*;
use crate::artifacts::Receipt;
use crate::artifacts::folder::{CheckedFolder, Entry, MAX_FILES, Publish, manifest_digest};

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
        let hash = folder.digest();
        let tx = self.db.transaction()?;
        let issue = issue.into().resolve(&tx, selected)?;
        issues::require_project_issue(&tx, project, &issue)?;
        let request_id = publish.request_id.to_string();
        let previous = tx
            .query_row(
                "SELECT f.id,f.name,f.base_version,f.manifest_sha256,f.version,
                 EXISTS(SELECT 1 FROM activity a WHERE a.issue_id=f.issue
                    AND a.kind='artifact_published' AND a.issue_version=f.base_version+1
                    AND a.run_id IS NULL AND a.claim_id IS NULL AND a.actor=?3)
                 FROM artifact_folders f WHERE f.issue=?1 AND f.request_id=?2",
                params![issue, request_id, principal.id()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                        row.get(4)?,
                        row.get::<_, bool>(5)?,
                    ))
                },
            )
            .optional()?;
        if let Some((version_id, name, base, previous_hash, version, actor_matches)) = previous {
            if !actor_matches
                || name != publish.name
                || base != publish.base_version
                || previous_hash != hash
            {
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

        project_archive::allow_issue_write(&tx, &issue)?;
        let (base, entry): (i64, Option<i64>) = tx
            .query_row(
                "SELECT version,state_entry_version FROM issues WHERE id=?",
                [&issue],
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
        artifacts::ensure_new_upload_request(&tx, &issue, &request_id)?;
        let version = artifacts::next_version(&tx, &issue, &publish.name)?;
        let version_id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO artifact_folders(id,issue,name,request_id,base_version,state_entry_version,manifest_sha256,version)
             VALUES(?,?,?,?,?,?,?,?)",
            params![
                version_id,
                issue,
                publish.name,
                request_id,
                base,
                entry,
                hash,
                version,
            ],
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
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![issue_version, issue],
        )?;
        event(&tx, "artifact_published", principal.id(), &issue, None)?;
        tx.commit()?;
        Ok(Receipt {
            version_id,
            version,
            issue_version,
        })
    }

    pub fn folder_current<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        name: String,
    ) -> Result<Receipt> {
        let selected = project;
        let (project, _) = self.work_project(key, selected)?;
        let issue = issue.into().resolve(&self.db, selected)?;
        issues::require_project_issue(&self.db, project, &issue)?;
        self.db
            .query_row(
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
        let selected = project;
        let (project, _) = self.work_project(key, selected)?;
        let issue = issue.into().resolve(&self.db, selected)?;
        issues::require_project_issue(&self.db, project, &issue)?;
        let version = id.to_string();
        manifest(&self.db, &issue, &version)
    }

    pub fn folder_member<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        id: Uuid,
        path: String,
    ) -> Result<Vec<u8>> {
        let selected = project;
        let (project, _) = self.work_project(key, selected)?;
        let issue = issue.into().resolve(&self.db, selected)?;
        issues::require_project_issue(&self.db, project, &issue)?;
        self.db
            .query_row(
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
