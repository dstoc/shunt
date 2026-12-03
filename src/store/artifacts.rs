use super::*;
use crate::artifacts::{
    Checked, FileName, ListNames, NamePage, Receipt, ShowVersions, VersionPage, check_name,
};

const PAGE_SIZE: usize = 32;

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
        event(&tx, "artifact_published", "user", &issue, None)?;
        tx.commit()?;
        Ok(Receipt {
            version_id,
            issue_version,
        })
    }

    pub fn find_artifact_version(
        &self,
        key: &str,
        issue: Uuid,
        name: &str,
        version: Option<Uuid>,
    ) -> Result<Receipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let issue = issue.to_string();
        let Some(version) = version else {
            return self.latest_artifact(&issue, name);
        };
        self.db
            .query_row(
                "SELECT id,base_version+1 FROM artifact_versions WHERE id=? AND issue=? AND name=?",
                params![version.to_string(), issue, name],
                version_receipt,
            )
            .optional()?
            .ok_or(Error::MissingArtifact)
    }

    fn latest_artifact(&self, issue: &str, name: &str) -> Result<Receipt> {
        self.db
            .prepare_cached(
                "SELECT id,base_version+1 FROM artifact_versions WHERE issue=? AND name=?
                 ORDER BY base_version DESC LIMIT 1",
            )?
            .query_row(params![issue, name], version_receipt)
            .optional()?
            .ok_or(Error::MissingArtifact)
    }

    pub(crate) fn artifact_names(
        &self,
        key: &str,
        issue: Uuid,
        query: Result<ListNames>,
    ) -> Result<NamePage> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let query = query?;
        if let Some(after) = &query.after {
            check_name(after)?;
        }
        let issue = issue.to_string();
        if !self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE id=?)",
            [&issue],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(Error::Missing);
        }

        // Seek to each next name on (issue, name, base_version) without
        // walking the versions of the preceding name.
        let mut seek = self.db.prepare(
            "SELECT name FROM artifact_versions WHERE issue=? AND name>? ORDER BY name LIMIT 1",
        )?;
        let start = query.after.as_deref().unwrap_or("");
        let mut items: Vec<FileName> = Vec::with_capacity(PAGE_SIZE);
        let next_after = loop {
            let after = items.last().map_or(start, |item| &item.name);
            let name = seek
                .query_row(params![issue, after], |row| row.get::<_, String>(0))
                .optional()?;
            let Some(name) = name else { break None };
            if items.len() == PAGE_SIZE {
                break Some(after.to_owned());
            }
            let current = self.latest_artifact(&issue, &name)?;
            items.push(FileName { name, current });
        };
        Ok(NamePage { items, next_after })
    }

    pub(crate) fn artifact_versions(
        &self,
        key: &str,
        issue: Uuid,
        query: Result<ShowVersions>,
    ) -> Result<VersionPage> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let ShowVersions { name, before } = query?;
        check_name(&name)?;
        if before.is_some_and(|version| version < 1) {
            return Err(Error::Invalid("before must be a positive issue version"));
        }
        let issue = issue.to_string();
        let current = self.latest_artifact(&issue, &name)?;
        let before = before
            .unwrap_or(current.issue_version)
            .min(current.issue_version);
        let mut statement = self.db.prepare(
            "SELECT id,base_version+1 FROM artifact_versions WHERE issue=? AND name=? AND base_version<?
             ORDER BY base_version DESC LIMIT ?",
        )?;
        let mut history = statement
            .query_map(
                params![issue, name, before - 1, PAGE_SIZE + 1],
                version_receipt,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next_before = if history.len() > PAGE_SIZE {
            history.pop();
            history.last().map(|version| version.issue_version)
        } else {
            None
        };
        Ok(VersionPage {
            name,
            current,
            history,
            next_before,
        })
    }

    pub fn artifact_content(&self, key: &str, issue: Uuid, version: Uuid) -> Result<Vec<u8>> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        self.db
            .query_row(
                "SELECT b.content FROM artifact_versions v JOIN artifact_blobs b USING(sha256)
            WHERE v.issue=? AND v.id=?",
                params![issue.to_string(), version.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::MissingArtifact)
    }
}

fn version_receipt(row: &rusqlite::Row<'_>) -> rusqlite::Result<Receipt> {
    Ok(Receipt {
        version_id: row.get(0)?,
        issue_version: row.get(1)?,
    })
}
