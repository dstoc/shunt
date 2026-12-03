use super::*;
use crate::artifacts::{Checked, Receipt};

impl Store {
    pub fn publish_artifact(&mut self, key: &str, issue: Uuid, body: Checked) -> Result<Receipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self.db.transaction()?;
        let issue = issue.to_string();
        let meta = body.upload;
        let request = meta.request_id.to_string();
        let existing = tx.query_row(
            "SELECT id,name,base_version,sha256 FROM artifact_versions WHERE issue=? AND request_id=?",
            params![issue, request],
            |r| Ok((r.get(0)?, r.get::<_,String>(1)?, r.get::<_,i64>(2)?, r.get::<_,Vec<u8>>(3)?)),
        ).optional()?;
        if let Some((version_id, name, base, hash)) = existing {
            if name != meta.name || base != meta.base_version || hash != body.digest {
                return Err(Error::Conflict(
                    "request ID already used for a different artifact upload",
                ));
            }
            return Ok(Receipt {
                version_id,
                issue_version: base + 1,
            });
        }
        let (current, entry): (i64, Option<i64>) = tx
            .query_row(
                "SELECT version,state_entry_version FROM issues WHERE id=?",
                [&issue],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        if current != meta.base_version {
            return Err(Error::Conflict("stale artifact base version"));
        }
        let issue_version = current
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        tx.execute(
            "INSERT INTO artifact_blobs VALUES(?,?) ON CONFLICT(sha256) DO NOTHING",
            params![body.digest, &body.bytes[..]],
        )?;
        let version_id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO artifact_versions(id,issue,name,request_id,base_version,state_entry_version,sha256)
             VALUES(?,?,?,?,?,?,?)",
            params![version_id, issue, meta.name, request, current, entry, body.digest],
        )?;
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![issue_version, issue],
        )?;
        review_evidence::on_upload(&tx, &issue, "file", &meta.name, &version_id, issue_version)?;
        event(&tx, "artifact_published", "user", &issue, None)?;
        tx.commit()?;
        Ok(Receipt {
            version_id,
            issue_version,
        })
    }

    pub fn current_artifact(&self, key: &str, issue: Uuid, name: String) -> Result<Receipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        self.db
            .query_row(
                "SELECT id,base_version+1 FROM artifact_versions WHERE issue=? AND name=?
                 ORDER BY base_version DESC LIMIT 1",
                params![issue.to_string(), name],
                |r| {
                    Ok(Receipt {
                        version_id: r.get(0)?,
                        issue_version: r.get(1)?,
                    })
                },
            )
            .optional()?
            .ok_or(Error::MissingArtifact)
    }

    pub fn artifact_content(&self, key: &str, issue: Uuid, version: Uuid) -> Result<Vec<u8>> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        file_content(&self.db, issue, version)
    }
}

pub(super) fn file_content(db: &Connection, issue: Uuid, version: Uuid) -> Result<Vec<u8>> {
    db.query_row(
        "SELECT b.content FROM artifact_versions v JOIN artifact_blobs b USING(sha256)
         WHERE v.issue=? AND v.id=?",
        params![issue.to_string(), version.to_string()],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(Error::MissingArtifact)
}
