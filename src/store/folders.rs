use super::*;
use crate::artifacts::Receipt;
use crate::artifacts::folder::{CheckedFolder, Entry, MAX_FILES, Publish, manifest_digest};

impl Store {
    pub fn publish_folder(
        &mut self,
        key: &str,
        project: Option<&str>,
        issue: Uuid,
        publish: Publish,
        folder: CheckedFolder,
    ) -> Result<Receipt> {
        let project = self.owner_registry_project(key, project.unwrap_or(agent_work::PROJECT))?;
        let hash = folder.digest();
        let tx = self.db.transaction()?;
        let issue = issue.to_string();
        issues::require_project_issue(&tx, project, &issue)?;
        let request_id = publish.request_id.to_string();
        let previous: Option<(String, String, i64, Vec<u8>)> = tx
            .query_row(
                "SELECT id,name,base_version,manifest_sha256 FROM artifact_folders
                 WHERE issue=? AND request_id=?",
                params![issue, request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((version_id, name, base, previous_hash)) = previous {
            if name != publish.name || base != publish.base_version || previous_hash != hash {
                return Err(Error::Conflict(
                    "request ID already used for a different folder upload",
                ));
            }
            return Ok(Receipt {
                version_id,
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
        let version_id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO artifact_folders VALUES(?,?,?,?,?,?,?)",
            params![
                version_id,
                issue,
                publish.name,
                request_id,
                base,
                entry,
                hash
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
        event(&tx, "artifact_published", "user", &issue, None)?;
        tx.commit()?;
        Ok(Receipt {
            version_id,
            issue_version,
        })
    }

    pub fn folder_current(
        &self,
        key: &str,
        project: Option<&str>,
        issue: Uuid,
        name: String,
    ) -> Result<Receipt> {
        let project = self.owner_registry_project(key, project.unwrap_or(agent_work::PROJECT))?;
        let issue = issue.to_string();
        issues::require_project_issue(&self.db, project, &issue)?;
        self.db
            .query_row(
                "SELECT id,base_version+1 FROM artifact_folders WHERE issue=? AND name=?
                 ORDER BY base_version DESC LIMIT 1",
                params![issue, name],
                |row| {
                    Ok(Receipt {
                        version_id: row.get(0)?,
                        issue_version: row.get(1)?,
                    })
                },
            )
            .optional()?
            .ok_or(Error::MissingArtifact)
    }

    pub fn folder_manifest(
        &self,
        key: &str,
        project: Option<&str>,
        issue: Uuid,
        id: Uuid,
    ) -> Result<Vec<Entry>> {
        let project = self.owner_registry_project(key, project.unwrap_or(agent_work::PROJECT))?;
        let issue = issue.to_string();
        issues::require_project_issue(&self.db, project, &issue)?;
        let version = id.to_string();
        let expected: Vec<u8> = self
            .db
            .query_row(
                "SELECT manifest_sha256 FROM artifact_folders WHERE id=? AND issue=?",
                params![version, issue],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::MissingArtifact)?;
        let entries = entries(&self.db, &version)?;
        verify_manifest(&entries, &expected).map_err(|_| Error::InvalidFolderManifest)?;
        Ok(entries)
    }

    pub fn folder_member(
        &self,
        key: &str,
        project: Option<&str>,
        issue: Uuid,
        id: Uuid,
        path: String,
    ) -> Result<Vec<u8>> {
        let project = self.owner_registry_project(key, project.unwrap_or(agent_work::PROJECT))?;
        let issue = issue.to_string();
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
