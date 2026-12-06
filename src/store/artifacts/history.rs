use super::stored_kind;
use crate::artifacts::{
    ArtifactName, ArtifactRevision, ListNames, NamePage, ShowVersions, Version, VersionPage,
    check_name,
};
use crate::store::{Error, Result, Store, agent_work, folders, issues};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

const PAGE_SIZE: usize = 32;

// SQLite merges the two ordered (issue,name,version) index ranges, stopping at
// the limit. Both storage kinds share one named history.
const REVISIONS: &str = "
    SELECT id,version,base_version+1,kind,content_type
    FROM artifact_versions WHERE issue=?1 AND name=?2 AND version<=?3
    UNION ALL
    SELECT id,version,base_version+1,'folder',NULL
    FROM artifact_folders WHERE issue=?1 AND name=?2 AND version<=?3
    ORDER BY version DESC LIMIT ?4";

const NEXT_NAME: &str = "SELECT min(name) FROM (
                SELECT name FROM (
                    SELECT name FROM artifact_versions WHERE issue=?1 AND name>?2 ORDER BY name LIMIT 1
                )
                UNION ALL
                SELECT name FROM (
                    SELECT name FROM artifact_folders WHERE issue=?1 AND name>?2 ORDER BY name LIMIT 1
                )
            )";

pub(in crate::store) fn next_version(tx: &Transaction<'_>, issue: &str, name: &str) -> Result<i64> {
    let previous: i64 = tx
        .prepare_cached(
            "SELECT max(
                coalesce((SELECT max(version) FROM artifact_versions WHERE issue=?1 AND name=?2),0),
                coalesce((SELECT max(version) FROM artifact_folders WHERE issue=?1 AND name=?2),0)
            )",
        )?
        .query_row(params![issue, name], |row| row.get(0))?;
    previous
        .checked_add(1)
        .ok_or(Error::Conflict("artifact version exhausted"))
}

// Call after the authorized path has checked its own exact retry receipt.
pub(in crate::store) fn ensure_new_upload_request(
    tx: &Transaction<'_>,
    issue: &str,
    request: &str,
) -> Result<()> {
    let used: bool = tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM artifact_versions WHERE issue=?1 AND request_id=?2)
                 OR EXISTS(SELECT 1 FROM artifact_folders WHERE issue=?1 AND request_id=?2)",
        )?
        .query_row(params![issue, request], |row| row.get(0))?;
    if used {
        return Err(Error::Conflict(
            "request ID already used for an artifact upload",
        ));
    }
    Ok(())
}

impl Store {
    pub fn find_artifact_version<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        name: &str,
        version: Option<i64>,
    ) -> Result<Version> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        check_name(name)?;
        if version.is_some_and(|version| version < 1) {
            return Err(Error::Invalid("expected a positive artifact version"));
        }
        let issue = issue.into().resolve(&self.db, project)?;
        issues::require_project_issue(&self.db, project.unwrap_or(agent_work::PROJECT), &issue)?;
        self.artifact_at_or_before(&issue, name, version.unwrap_or(i64::MAX))?
            .filter(|item| version.is_none_or(|version| item.version == version))
            .ok_or(Error::MissingArtifact)
    }

    fn artifact_at_or_before(
        &self,
        issue: &str,
        name: &str,
        version: i64,
    ) -> Result<Option<Version>> {
        Ok(self
            .db
            .prepare_cached(REVISIONS)?
            .query_row(params![issue, name, version, 1], version_metadata)
            .optional()?)
    }

    pub(crate) fn artifact_names<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        query: Result<ListNames>,
    ) -> Result<NamePage> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let query = query?;
        if let Some(after) = &query.after {
            check_name(after)?;
        }
        let issue = issue.into().resolve(&self.db, project)?;
        issues::require_project_issue(&self.db, project.unwrap_or(agent_work::PROJECT), &issue)?;

        // Seek to each next name without walking the preceding name's versions.
        let mut seek = self.db.prepare_cached(NEXT_NAME)?;
        let start = query.after.as_deref().unwrap_or("");
        let mut items: Vec<ArtifactName> = Vec::with_capacity(PAGE_SIZE);
        let next_after = loop {
            let after = items.last().map_or(start, |item| &item.name);
            let name =
                seek.query_row(params![issue, after], |row| row.get::<_, Option<String>>(0))?;
            let Some(name) = name else { break None };
            if items.len() == PAGE_SIZE {
                break Some(after.to_owned());
            }
            let current = self
                .artifact_at_or_before(&issue, &name, i64::MAX)?
                .ok_or(Error::MissingArtifact)?;
            items.push(ArtifactName { name, current });
        };
        Ok(NamePage { items, next_after })
    }

    pub(crate) fn artifact_versions<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        query: Result<ShowVersions>,
    ) -> Result<VersionPage> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let ShowVersions { name, before } = query?;
        check_name(&name)?;
        if before.is_some_and(|version| version < 1) {
            return Err(Error::Invalid("before must be a positive artifact version"));
        }
        let issue = issue.into().resolve(&self.db, project)?;
        issues::require_project_issue(&self.db, project.unwrap_or(agent_work::PROJECT), &issue)?;
        let current = self
            .artifact_at_or_before(&issue, &name, i64::MAX)?
            .ok_or(Error::MissingArtifact)?;
        let upper_bound = before.unwrap_or(current.version).min(current.version) - 1;
        let mut history = self
            .db
            .prepare_cached(REVISIONS)?
            .query_map(
                params![issue, name, upper_bound, PAGE_SIZE + 1],
                version_metadata,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next_before = if history.len() > PAGE_SIZE {
            history.pop();
            history.last().map(|revision| revision.version)
        } else {
            None
        };
        let describe = |metadata: Version| -> Result<ArtifactRevision> {
            let manifest = if metadata.kind.is_blob() {
                None
            } else {
                Some(folders::manifest(&self.db, &issue, &metadata.version_id)?)
            };
            Ok(ArtifactRevision { metadata, manifest })
        };
        Ok(VersionPage {
            name,
            current: describe(current)?,
            history: history.into_iter().map(describe).collect::<Result<_>>()?,
            next_before,
        })
    }
}

fn version_metadata(row: &Row<'_>) -> rusqlite::Result<Version> {
    Ok(Version {
        version_id: row.get(0)?,
        version: row.get(1)?,
        issue_version: row.get(2)?,
        kind: stored_kind(row, 3)?,
        content_type: row.get(4)?,
    })
}

pub(crate) fn verify_history(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "WITH publications AS (
            SELECT issue,name,base_version,version FROM artifact_versions
            UNION ALL
            SELECT issue,name,base_version,version FROM artifact_folders
        ), ordered AS (
            SELECT base_version,version,
                   row_number() OVER history AS expected,
                   lag(base_version) OVER history AS preceding_base
            FROM publications
            WINDOW history AS (PARTITION BY issue,name ORDER BY base_version)
        )
        SELECT NOT EXISTS (
            SELECT 1 FROM ordered WHERE version<>expected OR base_version=preceding_base
        ) AND NOT EXISTS (
            SELECT 1 FROM artifact_versions v
            JOIN artifact_folders f USING(issue,request_id)
            WHERE v.request_id IS NOT NULL
        )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "invalid named artifact version history");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    fn fixture() -> Connection {
        let db = crate::store::schema_reference().unwrap();
        db.execute_batch(
            "INSERT INTO issues(number,id,task,version) VALUES(1,'issue','evidence',8194);
             INSERT INTO artifact_blobs(sha256,content) VALUES(zeroblob(32),X'');
             WITH RECURSIVE n(v) AS (VALUES(1) UNION ALL SELECT v+2 FROM n WHERE v<8191)
             INSERT INTO artifact_versions(id,issue,name,base_version,sha256,version)
                SELECT 'file-'||v,'issue','results',v,zeroblob(32),v FROM n;
             WITH RECURSIVE n(v) AS (VALUES(2) UNION ALL SELECT v+2 FROM n WHERE v<8192)
             INSERT INTO artifact_folders(id,issue,name,base_version,manifest_sha256,version)
                SELECT 'folder-'||v,'issue','results',v,zeroblob(32),v FROM n;
             INSERT INTO artifact_folders(id,issue,name,base_version,manifest_sha256,version)
                VALUES('next','issue','summary',8193,zeroblob(32),1);",
        )
        .unwrap();
        db
    }

    #[test]
    fn merged_reads_seek_across_deep_histories() {
        let db = fixture();
        let mut ranges = db.prepare(REVISIONS).unwrap();
        for upper in [i64::MAX, 4096, 33] {
            let rows = ranges
                .query_map(params!["issue", "results", upper, 33], version_metadata)
                .unwrap()
                .map(std::result::Result::unwrap)
                .collect::<Vec<_>>();
            let expected = upper.min(8192);
            assert_eq!(rows[0].version, expected);
            assert_eq!(rows[32].version, expected - 32);
            let steps = ranges.reset_status(StatementStatus::VmStep);
            assert!(steps < 1600, "history seek took {steps} VM steps");
        }
        let mut names = db.prepare(NEXT_NAME).unwrap();
        for (after, expected) in [("", "results"), ("results", "summary")] {
            let name: String = names
                .query_row(params!["issue", after], |r| r.get(0))
                .unwrap();
            assert_eq!(name, expected);
            let steps = names.reset_status(StatementStatus::VmStep);
            assert!(steps < 160, "name seek took {steps} VM steps");
        }
    }

    #[test]
    fn verifies_contiguous_publication_order_across_kinds() {
        let db = fixture();
        verify_history(&db).unwrap();
        for update in [
            // Both mutations pass the per-table unique constraint.
            "UPDATE artifact_folders SET version=8193 WHERE id='folder-8192'",
            "UPDATE artifact_folders SET version=8191 WHERE id='folder-8192'",
            "UPDATE artifact_folders SET base_version=8191 WHERE id='folder-8192'",
        ] {
            db.execute_batch("SAVEPOINT damaged;").unwrap();
            assert_eq!(db.execute(update, []).unwrap(), 1);
            assert!(
                verify_history(&db)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid named artifact version history")
            );
            db.execute_batch("ROLLBACK TO damaged; RELEASE damaged;")
                .unwrap();
        }
    }
}
