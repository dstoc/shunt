//! Owner reaffirmation receipts and their offline validation.
use super::*;
use crate::artifacts::{Reaffirm, Receipt, check_name};
use shunt::workflow_graph::ArtifactKind;

impl Store {
    pub(crate) fn reaffirm_artifact(
        &mut self,
        key: &str,
        issue: Uuid,
        request: Reaffirm,
    ) -> Result<Receipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        check_name(&request.name)?;
        if request.base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let tx = self.db.transaction()?;
        let issue = issue.to_string();
        let request_id = request.request_id.to_string();
        let source = request.source_version.to_string();
        let previous = tx
            .query_row(
                "SELECT coalesce(r.file_id,r.folder_id),coalesce(r.source_file,r.source_folder),
                    coalesce(f.name,d.name),coalesce(f.base_version,d.base_version)
             FROM artifact_reaffirmations r LEFT JOIN artifact_versions f ON f.id=r.file_id
             LEFT JOIN artifact_folders d ON d.id=r.folder_id WHERE r.issue=? AND r.request_id=?",
                params![issue, request_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((version_id, previous_source, name, base)) = previous {
            if (previous_source, name, base) != (source, request.name, request.base_version) {
                return Err(Error::Conflict(
                    "request ID already used for a different artifact reaffirmation",
                ));
            }
            return Ok(Receipt {
                version_id,
                issue_version: next_version(base)?,
            });
        }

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
        let kind = current.kind;
        let file = kind == ArtifactKind::File;
        let copy = match kind {
            ArtifactKind::File => "INSERT INTO artifact_versions(id,issue,name,base_version,state_entry_version,sha256)
                 SELECT ?1,issue,name,?2,?3,sha256 FROM artifact_versions WHERE id=?4",
            ArtifactKind::Folder => "INSERT INTO artifact_folders(id,issue,name,base_version,state_entry_version,manifest_sha256)
                 SELECT ?1,issue,name,?2,?3,manifest_sha256 FROM artifact_folders WHERE id=?4",
            _ => return Err(Error::InvalidActivity),
        };
        if tx.execute(copy, params![version_id, base, entry, source])? != 1 {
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
        event(&tx, "artifact_reaffirmed", "user", &issue, None)?;
        tx.execute(
            "INSERT INTO artifact_reaffirmations(issue,request_id,sequence,file_id,source_file,folder_id,source_folder)
             VALUES(?,?,?,?,?,?,?)",
            params![issue,request_id,tx.last_insert_rowid(),file.then_some(&version_id),
                    file.then_some(&source), (!file).then_some(&version_id),(!file).then_some(&source)],
        )?;
        tx.commit()?;
        Ok(Receipt {
            version_id,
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
                coalesce(r.source_file,r.source_folder),r.file_id IS NOT NULL,
                coalesce(f.name,d.name),coalesce(f.base_version,d.base_version),
                coalesce(f.state_entry_version,d.state_entry_version), a.sequence,a.workflow_state,
                a.kind='artifact_reaffirmed' AND a.actor='user' AND a.issue_id IS r.issue
                 AND a.run_id IS NULL AND a.claim_id IS NULL AND a.action IS NULL
                 AND a.from_state IS NULL AND a.from_entry_version IS NULL AND a.workflow_revision IS NULL
                 AND a.route_actor IS NULL
                 AND coalesce(f.issue,d.issue) IS r.issue
                 AND coalesce(sf.issue,sd.issue) IS r.issue
                 AND coalesce(sf.name,sd.name) IS coalesce(f.name,d.name)
                 AND coalesce(sf.sha256,sd.manifest_sha256) IS coalesce(f.sha256,d.manifest_sha256)
                 AND a.issue_version IS coalesce(f.base_version,d.base_version)+1
                 AND a.issue_version<=i.version
         FROM artifact_reaffirmations r JOIN activity a USING(sequence) JOIN issues i ON i.id=r.issue
         LEFT JOIN artifact_versions f ON f.id=r.file_id
         LEFT JOIN artifact_folders d ON d.id=r.folder_id
         LEFT JOIN artifact_versions sf ON sf.id=r.source_file
         LEFT JOIN artifact_folders sd ON sd.id=r.source_folder",
    )?;
    let mut visit = db.prepare(
        "SELECT issue_version,workflow_state FROM activity WHERE issue_id=?1 AND issue_version<=?2
           AND kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
           AND sequence<?3 ORDER BY issue_version DESC LIMIT 1",
    )?;
    let mut rows = receipts.query([])?;
    while let Some(row) = rows.next()? {
        anyhow::ensure!(row.get::<_, Option<bool>>(10)? == Some(true), ERROR);
        let issue: String = row.get(0)?;
        let request: String = row.get(1)?;
        let result = parse_id(&row.get::<_, String>(2)?)?;
        let source = parse_id(&row.get::<_, String>(3)?)?;
        let kind = if row.get(4)? {
            ArtifactKind::File
        } else {
            ArtifactKind::Folder
        };
        let name: String = row.get(5)?;
        let base = row.get(6)?;
        let entry: Option<i64> = row.get(7)?;
        let state: Option<String> = row.get(9)?;
        anyhow::ensure!(
            check_name(&name).is_ok() && shunt::context::parse_canonical_uuid(&request).is_some(),
            ERROR
        );
        let previous = visit
            .query_row(params![issue, base, row.get::<_, i64>(8)?], |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
            .optional()?;
        anyhow::ensure!(
            entry.is_some() && state.is_some() && previous == Some((entry, state)),
            ERROR
        );
        let current = |version| {
            gates::current_publication(db, &issue, &name, version)
                .map_err(|_| anyhow::anyhow!(ERROR))
        };
        anyhow::ensure!(
            current(base)?
                .is_some_and(|publication| publication.id == source && publication.kind == kind)
                && current(next_version(base)?)?
                    == Some(gates::Publication {
                        id: result,
                        entry,
                        kind,
                        base
                    }),
            ERROR
        );
    }
    Ok(())
}
