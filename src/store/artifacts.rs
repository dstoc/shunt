use super::*;
use crate::artifacts::{
    Checked, FileName, ListNames, NamePage, Receipt, ShowVersions, VersionPage, check_name,
};

const PAGE_SIZE: usize = 32;

fn publish_file(
    tx: &Transaction<'_>,
    issue: &str,
    publisher: Option<(&str, &str)>,
    body: Checked,
) -> Result<Receipt> {
    let meta = body.upload;
    let request = meta.request_id.to_string();
    let (actor, run, claim) = publisher.map_or(("user", None, None), |(run, claim)| {
        (run, Some(run), Some(claim))
    });
    let existing = tx
        .query_row(
            "SELECT v.id,v.base_version,
                a.kind IS 'artifact_published' AND a.issue_id IS v.issue
                AND a.issue_version IS v.base_version+1
                AND a.actor IS ?3 AND a.run_id IS ?4 AND a.claim_id IS ?5
                AND v.name=?6 AND v.base_version=?7 AND v.sha256=?8
         FROM artifact_versions v LEFT JOIN activity a ON a.sequence=v.publication_sequence
         WHERE v.issue=?1 AND v.request_id=?2",
            params![
                issue,
                request,
                actor,
                run,
                claim,
                meta.name,
                meta.base_version,
                body.digest
            ],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)),
        )
        .optional()?;
    if let Some((version_id, base, exact)) = existing {
        if !exact {
            return Err(Error::Conflict(
                "request ID already used for a different artifact upload",
            ));
        }
        return Ok(Receipt {
            version_id,
            issue_version: base + 1,
        });
    }
    if publisher.is_none() {
        project_archive::allow_issue_write(tx, issue)?;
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
    tx.execute(
        "UPDATE issues SET version=? WHERE id=?",
        params![issue_version, issue],
    )?;
    match claim {
        Some(claim) => agents::claim_event(tx, "artifact_published", claim)?,
        None => event(tx, "artifact_published", "user", issue, None)?,
    }
    let sequence = tx.last_insert_rowid();
    let version_id = Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO artifact_versions(
             id,issue,name,request_id,base_version,state_entry_version,sha256,publication_sequence
         ) VALUES(?,?,?,?,?,?,?,?)",
        params![
            version_id,
            issue,
            meta.name,
            request,
            current,
            entry,
            body.digest,
            sequence
        ],
    )?;
    Ok(Receipt {
        version_id,
        issue_version,
    })
}

impl Store {
    pub fn publish_artifact(&mut self, key: &str, issue: Uuid, body: Checked) -> Result<Receipt> {
        self.publish_artifact_in_scope(key, None, issue, body)
    }

    pub(crate) fn publish_artifact_in_scope(
        &mut self,
        key: &str,
        project: Option<&str>,
        issue: Uuid,
        body: Checked,
    ) -> Result<Receipt> {
        let project = match project {
            Some(project) => self.owner_registry_project(key, project)?,
            None => self.owner_issue_project(key, None)?,
        };
        let tx = self.db.transaction()?;
        let issue = issue.to_string();
        issues::require_project_issue(&tx, project, &issue)?;
        let receipt = publish_file(&tx, &issue, None, body)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn publish_artifact_for_agent(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        issue: Uuid,
        body: Checked,
    ) -> Result<Receipt> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let issue = issue.to_string();
            issues::require_agent_issue(tx, run, &issue)?;
            let claim = agents::live_claim_for_issue(tx, run, &issue)?;
            restore::allow_work(tx)?;
            project_archive::allow_issue_write(tx, &issue)?;
            publish_file(tx, &issue, Some((run, &claim)), body)
        })
    }

    pub fn find_artifact_version(
        &self,
        key: &str,
        project: Option<&str>,
        issue: Uuid,
        name: &str,
        version: Option<Uuid>,
    ) -> Result<Receipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let issue = issue.to_string();
        issues::require_project_issue(&self.db, project.unwrap_or(agent_work::PROJECT), &issue)?;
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
        project: Option<&str>,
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
        issues::require_project_issue(&self.db, project.unwrap_or(agent_work::PROJECT), &issue)?;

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
        project: Option<&str>,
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
        issues::require_project_issue(&self.db, project.unwrap_or(agent_work::PROJECT), &issue)?;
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

    pub fn artifact_content(
        &self,
        key: &str,
        project: Option<&str>,
        issue: Uuid,
        version: Uuid,
    ) -> Result<Vec<u8>> {
        let project = match project {
            Some(project) => self.owner_registry_project(key, project)?,
            None => self.owner_issue_project(key, None)?,
        };
        let issue = issue.to_string();
        issues::require_project_issue(&self.db, project, &issue)?;
        self.db
            .query_row(
                "SELECT b.content FROM artifact_versions v JOIN artifact_blobs b USING(sha256)
            WHERE v.issue=? AND v.id=?",
                params![issue, version.to_string()],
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

#[cfg(test)]
mod tests {
    use super::super::recovery_tests::Fixture;
    use super::*;
    use crate::artifacts::folder::{CheckedFolder, Publish};
    use crate::artifacts::{Reaffirm, Upload};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ring::digest::{SHA256, digest};

    #[test]
    fn owner_artifact_reads_and_writes_are_bound_to_the_configured_project() -> anyhow::Result<()> {
        const USER: &str = "test-user";
        const NAME: &str = "proof";
        const MEMBER: &str = "test.txt";
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM configured_project JOIN projects USING(id)",
            [],
        )?;
        let file_upload = |bytes: &'static [u8], base_version, request_id| {
            Upload {
                name: NAME.into(),
                request_id,
                base_version,
                sha256: hex::encode(digest(&SHA256, bytes)),
            }
            .check(bytes.into())
        };
        let folder_body = |bytes: &[u8]| -> anyhow::Result<_> {
            let payload = serde_json::to_vec(&json!({"files":[{
                "entry":{"path":MEMBER,"bytes":bytes.len(),"sha256":hex::encode(digest(&SHA256, bytes))},
                "content_base64":STANDARD.encode(bytes)
            }]}))?;
            CheckedFolder::validate(&payload)
        };
        let folder_upload = |base_version, request_id| Publish {
            name: NAME.into(),
            request_id,
            base_version,
        };
        let reaffirm = |source_version, base_version, request_id| Reaffirm {
            name: NAME.into(),
            source_version,
            base_version,
            request_id,
        };
        let mut seed = |bytes: &'static [u8]| -> anyhow::Result<_> {
            let issue = store
                .create_in_project(
                    agent_work::PROJECT,
                    CreateIssue {
                        workflow_revision: None,
                        request_id: Uuid::new_v4(),
                        task: "Evidence fixture".into(),
                        blocked_by: Default::default(),
                        blocks: Default::default(),
                        duplicate_of: None,
                    },
                )?
                .issue_id;
            let requests = std::array::from_fn(|_| Uuid::new_v4());
            let [file_request, folder_request, reaffirm_request] = requests;
            let file = store.publish_artifact(USER, issue, file_upload(bytes, 1, file_request)?)?;
            let folder = store.publish_folder(
                USER,
                None,
                issue,
                folder_upload(file.issue_version, folder_request),
                folder_body(bytes)?,
            )?;
            let confirmed = store.reaffirm_artifact(
                USER,
                issue,
                reaffirm(
                    Uuid::parse_str(&folder.version_id)?,
                    folder.issue_version,
                    reaffirm_request,
                ),
            )?;
            Ok((issue, requests, [file, folder, confirmed]))
        };
        let (
            local,
            [
                local_file_request,
                local_folder_request,
                local_reaffirm_request,
            ],
            local_receipts,
        ) = seed(b"local")?;
        let (
            foreign,
            [
                foreign_file_request,
                foreign_folder_request,
                foreign_reaffirm_request,
            ],
            foreign_receipts,
        ) = seed(b"sibling")?;
        let [file, folder, _] = local_receipts
            .each_ref()
            .map(|receipt| Uuid::parse_str(&receipt.version_id).unwrap());
        let [foreign_file, foreign_folder, foreign_confirmed] = foreign_receipts
            .each_ref()
            .map(|receipt| Uuid::parse_str(&receipt.version_id).unwrap());
        // Seed real receipts through the owner API, then move only the test issue.
        assert_eq!(
            store.db.execute(
                "UPDATE issues SET project_id='sibling',number=1 WHERE id=?",
                [foreign.to_string()]
            )?,
            1
        );

        assert_eq!(store.artifact_content(USER, None, local, file)?, b"local");
        assert_eq!(
            store.folder_member(USER, None, local, folder, MEMBER.into())?,
            b"local"
        );

        let before = activity::high_water(&store.db)?;
        for (actual, expected) in [
            store.publish_artifact(USER, local, file_upload(b"local", 1, local_file_request)?)?,
            store.publish_folder(
                USER,
                None,
                local,
                folder_upload(2, local_folder_request),
                folder_body(b"local")?,
            )?,
            store.reaffirm_artifact(USER, local, reaffirm(folder, 3, local_reaffirm_request))?,
        ]
        .iter()
        .zip(local_receipts.iter())
        {
            assert_eq!(actual.version_id, expected.version_id);
            assert_eq!(actual.issue_version, expected.issue_version);
        }
        let fresh = Uuid::new_v4();
        let sibling_snapshot = |store: &Store| -> rusqlite::Result<(i64, i64, i64, i64, i64)> {
            store.db.query_row(
                "SELECT version,
                   (SELECT count(*) FROM artifact_versions WHERE issue=i.id),
                   (SELECT count(*) FROM artifact_folders WHERE issue=i.id),
                   (SELECT count(*) FROM artifact_reaffirmations WHERE issue=i.id),
                   (SELECT count(*) FROM artifact_blobs)
                 FROM issues i WHERE id=?",
                [foreign.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
        };
        let sibling_before = sibling_snapshot(&store)?;
        for (base, request, bytes) in [
            (2, foreign_folder_request, b"sibling".as_slice()),
            (4, fresh, b"new bytes".as_slice()),
        ] {
            assert!(matches!(
                store.publish_folder(
                    USER,
                    Some("sibling"),
                    foreign,
                    folder_upload(base, request),
                    folder_body(bytes)?,
                ),
                Err(Error::Missing)
            ));
        }

        // This seeded sibling has a current folder and a historical folder receipt.
        for request in [
            reaffirm(foreign_confirmed, 4, fresh),
            reaffirm(foreign_folder, 3, foreign_reaffirm_request),
        ] {
            assert!(matches!(
                store.reaffirm_artifact_in_scope(USER, Some("sibling"), foreign, request),
                Err(Error::MissingArtifact)
            ));
        }
        for issue in [foreign, Uuid::nil()] {
            for result in [
                store.publish_artifact(
                    USER,
                    issue,
                    file_upload(b"sibling", 1, foreign_file_request)?,
                ),
                store.publish_folder(
                    USER,
                    None,
                    issue,
                    folder_upload(2, foreign_folder_request),
                    folder_body(b"sibling")?,
                ),
                store.reaffirm_artifact(
                    USER,
                    issue,
                    reaffirm(foreign_folder, 3, foreign_reaffirm_request),
                ),
                store.publish_artifact(USER, issue, file_upload(b"new bytes", 4, fresh)?),
                store.publish_folder(
                    USER,
                    None,
                    issue,
                    folder_upload(4, fresh),
                    folder_body(b"new bytes")?,
                ),
                store.reaffirm_artifact(USER, issue, reaffirm(foreign_confirmed, 4, fresh)),
            ] {
                assert!(
                    matches!(result, Err(Error::Missing)),
                    "write was not rejected for {issue}"
                );
            }
        }
        assert_eq!(sibling_snapshot(&store)?, sibling_before);
        assert_eq!(activity::high_water(&store.db)?, before);

        let versions = || {
            Ok(ShowVersions {
                name: NAME.into(),
                before: None,
            })
        };
        for issue in [foreign, Uuid::nil()] {
            for (read, result) in [
                (
                    "file names",
                    store
                        .artifact_names(USER, None, issue, Ok(ListNames { after: None }))
                        .map(drop),
                ),
                (
                    "file versions",
                    store
                        .artifact_versions(USER, None, issue, versions())
                        .map(drop),
                ),
                (
                    "current file",
                    store
                        .find_artifact_version(USER, None, issue, NAME, None)
                        .map(drop),
                ),
                (
                    "exact file",
                    store
                        .find_artifact_version(USER, None, issue, NAME, Some(foreign_file))
                        .map(drop),
                ),
                (
                    "file bytes",
                    store
                        .artifact_content(USER, None, issue, foreign_file)
                        .map(drop),
                ),
                (
                    "current folder",
                    store
                        .folder_current(USER, None, issue, NAME.into())
                        .map(drop),
                ),
                (
                    "folder manifest",
                    store
                        .folder_manifest(USER, None, issue, foreign_folder)
                        .map(drop),
                ),
                (
                    "folder member",
                    store
                        .folder_member(USER, None, issue, foreign_folder, MEMBER.into())
                        .map(drop),
                ),
            ] {
                assert!(
                    matches!(result, Err(Error::Missing)),
                    "{read} for {issue}: {result:?}"
                );
            }
        }
        for result in [
            store
                .folder_current(USER, Some("sibling"), foreign, NAME.into())
                .map(drop),
            store
                .folder_manifest(USER, Some("sibling"), foreign, foreign_folder)
                .map(drop),
            store
                .folder_member(
                    USER,
                    Some("sibling"),
                    foreign,
                    foreign_folder,
                    MEMBER.into(),
                )
                .map(drop),
        ] {
            assert!(matches!(result, Err(Error::Missing)), "{result:?}");
        }
        for result in [
            store
                .find_artifact_version(USER, None, local, NAME, Some(foreign_file))
                .map(drop),
            store
                .artifact_content(USER, None, local, foreign_file)
                .map(drop),
            store
                .folder_manifest(USER, None, local, foreign_folder)
                .map(drop),
            store
                .folder_member(USER, None, local, foreign_folder, MEMBER.into())
                .map(drop),
        ] {
            assert!(matches!(result, Err(Error::MissingArtifact)), "{result:?}");
        }
        Ok(())
    }
}
