//! Owner reaffirmation receipts and their offline validation.
use super::*;
use crate::artifacts::{Reaffirm, Receipt, check_name};
use anyhow::Context as _;
use shunt::workflow_graph::ArtifactKind;

impl Store {
    pub(crate) fn reaffirm_artifact(
        &mut self,
        key: &str,
        issue: Uuid,
        request: Reaffirm,
    ) -> Result<Receipt> {
        self.reaffirm_artifact_in_scope(key, None, issue, request)
    }

    pub(crate) fn reaffirm_artifact_in_scope<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        request: Reaffirm,
    ) -> Result<Receipt> {
        let selected = project;
        let (project, principal) = self.work_project(key, selected)?;
        check_name(&request.name)?;
        if request.base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let tx = self.db.transaction()?;
        let issue = issue.into().resolve(&tx, selected)?;
        issues::require_project_issue(&tx, project, &issue)?;
        let request_id = request.request_id.to_string();
        let source = request.source_version.to_string();
        let previous = tx
            .query_row(
                "SELECT coalesce(r.file_id,r.folder_id),coalesce(r.source_file,r.source_folder),
                    coalesce(f.name,d.name),coalesce(f.base_version,d.base_version),
                    coalesce(f.version,d.version),a.actor=?3
             FROM artifact_reaffirmations r JOIN activity a USING(sequence) LEFT JOIN artifact_versions f ON f.id=r.file_id
             LEFT JOIN artifact_folders d ON d.id=r.folder_id WHERE r.issue=?1 AND r.request_id=?2",
                params![issue, request_id,principal.id()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get(4)?,
                        row.get::<_,bool>(5)?,
                    ))
                },
            )
            .optional()?;
        if let Some((version_id, previous_source, name, base, version, actor_matches)) = previous {
            if !actor_matches
                || (previous_source, name, base) != (source, request.name, request.base_version)
            {
                return Err(Error::Conflict(
                    "request ID already used for a different artifact reaffirmation",
                ));
            }
            return Ok(Receipt {
                version_id,
                version,
                issue_version: next_version(base)?,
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
        if base != request.base_version {
            return Err(Error::Conflict("stale artifact base version"));
        }
        let entry = entry.ok_or(Error::Conflict(
            "artifact reaffirmation requires a state visit",
        ))?;
        let current = gates::current_publication(&tx, &issue, &request.name, base)?
            .ok_or(Error::MissingArtifact)?;
        if current.id != request.source_version {
            return Err(Error::Conflict("artifact source is not current"));
        }

        let version_id = Uuid::new_v4().to_string();
        let issue_version = next_version(base)?;
        let version = artifacts::next_version(&tx, &issue, &request.name)?;
        let file = current.kind.is_blob();
        let copy = if file {
            "INSERT INTO artifact_versions(id,issue,name,base_version,state_entry_version,sha256,kind,content_type,version)
                 SELECT ?1,issue,name,?2,?3,sha256,kind,content_type,?5 FROM artifact_versions WHERE id=?4"
        } else {
            "INSERT INTO artifact_folders(id,issue,name,base_version,state_entry_version,manifest_sha256,version)
                 SELECT ?1,issue,name,?2,?3,manifest_sha256,?5 FROM artifact_folders WHERE id=?4"
        };
        if tx.execute(copy, params![version_id, base, entry, source, version])? != 1 {
            return Err(Error::InvalidActivity);
        }
        if !file {
            tx.execute(
                "INSERT INTO artifact_folder_members(folder,path,bytes,sha256)
                 SELECT ?1,path,bytes,sha256 FROM artifact_folder_members WHERE folder=?2",
                params![version_id, source],
            )?;
        }
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![issue_version, issue],
        )?;
        event(&tx, "artifact_reaffirmed", principal.id(), &issue, None)?;
        tx.execute(
            "INSERT INTO artifact_reaffirmations(issue,request_id,sequence,file_id,source_file,folder_id,source_folder)
             VALUES(?,?,?,?,?,?,?)",
            params![issue,request_id,tx.last_insert_rowid(),file.then_some(&version_id),
                    file.then_some(&source), (!file).then_some(&version_id),(!file).then_some(&source)],
        )?;
        tx.commit()?;
        Ok(Receipt {
            version_id,
            version,
            issue_version,
        })
    }
}

fn next_version(base: i64) -> Result<i64> {
    base.checked_add(1)
        .ok_or(Error::Conflict("issue version exhausted"))
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    const ERROR: &str = "inconsistent artifact reaffirmation";
    let complete: bool = db.query_row(
        "SELECT NOT EXISTS(
             SELECT 1 FROM artifact_versions v LEFT JOIN artifact_reaffirmations r ON r.file_id=v.id
             WHERE (v.request_id IS NULL) <> (r.sequence IS NOT NULL))
         AND NOT EXISTS(
             SELECT 1 FROM artifact_folders v LEFT JOIN artifact_reaffirmations r ON r.folder_id=v.id
             WHERE (v.request_id IS NULL) <> (r.sequence IS NOT NULL))
         AND NOT EXISTS(
             SELECT 1 FROM activity a LEFT JOIN artifact_reaffirmations r USING(sequence)
             WHERE a.kind='artifact_reaffirmed' AND r.sequence IS NULL)",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(complete, ERROR);
    // Blob and manifest validation separately establishes that the digests
    // identify the stored bytes, including all folder member paths and lengths.
    let mut receipts = db.prepare(
        "SELECT r.issue,r.request_id,coalesce(r.file_id,r.folder_id),
                coalesce(r.source_file,r.source_folder),coalesce(f.kind,'folder'),
                coalesce(f.name,d.name),coalesce(f.base_version,d.base_version),
                coalesce(f.state_entry_version,d.state_entry_version), a.sequence,a.workflow_state,
                a.kind='artifact_reaffirmed' AND a.issue_id IS r.issue
                 AND EXISTS(SELECT 1 FROM instance_users u WHERE u.id=a.actor
                   AND (u.id='user' OR (u.grant_sequence<a.sequence
                   AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence))))
                 AND a.run_id IS NULL AND a.claim_id IS NULL AND a.action IS NULL
                 AND a.from_state IS NULL AND a.from_entry_version IS NULL AND a.workflow_revision IS NULL
                 AND a.route_actor IS NULL
                 AND coalesce(f.issue,d.issue) IS r.issue
                 AND coalesce(sf.issue,sd.issue) IS r.issue
                 AND coalesce(sf.name,sd.name) IS coalesce(f.name,d.name)
                 AND coalesce(sf.sha256,sd.manifest_sha256) IS coalesce(f.sha256,d.manifest_sha256)
                 AND a.issue_version IS coalesce(f.base_version,d.base_version)+1
                 AND a.issue_version<=i.version AND sf.kind IS f.kind AND sf.content_type IS f.content_type,
                 f.content_type
         FROM artifact_reaffirmations r JOIN activity a USING(sequence) JOIN issues i ON i.id=r.issue
         LEFT JOIN artifact_versions f ON f.id=r.file_id
         LEFT JOIN artifact_folders d ON d.id=r.folder_id
         LEFT JOIN artifact_versions sf ON sf.id=r.source_file
         LEFT JOIN artifact_folders sd ON sd.id=r.source_folder",
    )?;
    // Both lookups seek the existing partial index by issue and version.
    // Check sequence after choosing the neighbors so a misordered event
    // cannot hide the opening of the visit it actually belongs to.
    let mut opening = db.prepare(
        "SELECT issue_version,workflow_state,sequence FROM activity
         WHERE issue_id=?1 AND issue_version<=?2
           AND kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
         ORDER BY issue_version DESC LIMIT 1",
    )?;
    let mut closing = db.prepare(
        "SELECT sequence FROM activity WHERE issue_id=?1 AND issue_version>?2
           AND kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
         ORDER BY issue_version LIMIT 1",
    )?;
    let mut rows = receipts.query([])?;
    while let Some(row) = rows.next()? {
        anyhow::ensure!(row.get::<_, Option<bool>>(10)? == Some(true), ERROR);
        let issue: String = row.get(0)?;
        let request: String = row.get(1)?;
        let result = parse_id(&row.get::<_, String>(2)?)?;
        let source = parse_id(&row.get::<_, String>(3)?)?;
        let kind = ArtifactKind::from_name(&row.get::<_, String>(4)?).context(ERROR)?;
        let content_type: Option<String> = row.get(11)?;
        let name: String = row.get(5)?;
        let base = row.get(6)?;
        let entry: Option<i64> = row.get(7)?;
        let state: Option<String> = row.get(9)?;
        anyhow::ensure!(
            check_name(&name).is_ok() && shunt::context::parse_canonical_uuid(&request).is_some(),
            ERROR
        );
        let sequence: i64 = row.get(8)?;
        let issue_version = next_version(base)?;
        let (opened_version, opened_state, opened_sequence) = opening
            .query_row(params![issue, issue_version], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .optional()?
            .ok_or_else(|| anyhow::anyhow!(ERROR))?;
        let closed_sequence: Option<i64> = closing
            .query_row(params![issue, issue_version], |row| row.get(0))
            .optional()?;
        anyhow::ensure!(
            opened_version < issue_version
                && entry == Some(opened_version)
                && state.is_some()
                && state == opened_state
                && opened_sequence < sequence
                && closed_sequence.is_none_or(|closed| sequence < closed),
            ERROR
        );
        let current = |version| {
            gates::current_publication(db, &issue, &name, version)
                .map_err(|_| anyhow::anyhow!(ERROR))
        };
        anyhow::ensure!(
            current(base)?
                .is_some_and(|publication| publication.id == source && publication.kind == kind)
                && current(issue_version)?
                    == Some(gates::Publication {
                        id: result,
                        entry,
                        kind,
                        base,
                        content_type,
                    }),
            ERROR
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaffirmation_sequence_must_be_inside_the_visit_selected_by_version() {
        let db = schema_reference().unwrap();
        db.execute_batch(
            "INSERT INTO issues(number,id,task,version,state_entry_version,workflow_state)
                 VALUES(1,'i','fixture',8,8,'later');
             INSERT INTO activity(sequence,kind,actor,issue_id,issue_version,workflow_state)
                 VALUES(10,'issue_created','user','i',1,'earlier'),
                       (20,'issue_transitioned','user','i',4,'current'),
                       (12,'artifact_published','user','i',3,'earlier'),
                       (30,'artifact_reaffirmed','user','i',6,'current'),
                       (40,'issue_directly_moved','user','i',8,'later');
             INSERT INTO artifact_blobs(sha256,content) VALUES(zeroblob(32),X'00');
             INSERT INTO artifact_versions(id,issue,name,request_id,base_version,state_entry_version,sha256,publication_sequence,version)
                 VALUES('10000000-0000-4000-8000-000000000001','i','proof','upload',2,1,zeroblob(32),12,1),
                       ('10000000-0000-4000-8000-000000000002','i','proof',NULL,5,4,zeroblob(32),NULL,2);
             INSERT INTO artifact_reaffirmations(issue,request_id,sequence,file_id,source_file)
                 VALUES('i','10000000-0000-4000-8000-000000000003',30,
                        '10000000-0000-4000-8000-000000000002','10000000-0000-4000-8000-000000000001');",
        ).unwrap();
        verify(&db).unwrap();

        for (reason, edits) in [
            (
                "at the opening version",
                "UPDATE activity SET issue_version=6 WHERE sequence=20;
                 UPDATE artifact_versions SET state_entry_version=6 WHERE request_id IS NULL;",
            ),
            (
                "before the opening",
                "UPDATE activity SET sequence=35 WHERE sequence=20;",
            ),
            (
                "after the closing",
                "UPDATE activity SET sequence=25 WHERE sequence=40;",
            ),
            (
                "falsely attributed to the earlier visit",
                "UPDATE activity SET sequence=35 WHERE sequence=20;
                 UPDATE activity SET workflow_state='earlier' WHERE sequence=30;
                 UPDATE artifact_versions SET state_entry_version=1 WHERE request_id IS NULL;",
            ),
        ] {
            db.execute_batch("SAVEPOINT corruption").unwrap();
            db.execute_batch(edits).unwrap();
            assert_eq!(
                verify(&db).unwrap_err().to_string(),
                "inconsistent artifact reaffirmation",
                "{reason}"
            );
            db.execute_batch("ROLLBACK TO corruption; RELEASE corruption;")
                .unwrap();
        }

        db.execute_batch(
            "DELETE FROM activity WHERE sequence=40;
             UPDATE issues SET version=6,state_entry_version=4,workflow_state='current' WHERE id='i';",
        ).unwrap();
        verify(&db).unwrap();
    }
}
