mod attachment;
mod history;

pub(crate) use attachment::AttachmentAuthority;
pub(super) use attachment::Publisher;

pub(crate) use history::verify_history;
pub(super) use history::{ensure_new_upload_request, next_version};

use super::*;
use crate::artifacts::{Checked, Receipt, validate_content_type, validate_payload};
use anyhow::Context as _;
use shunt::workflow_graph::ArtifactKind;

fn publish_blob(
    tx: &Transaction<'_>,
    issue: &str,
    publisher: Publisher<'_>,
    body: Checked,
) -> Result<Receipt> {
    let meta = body.upload;
    let request = meta.request_id.to_string();
    let existing = tx
        .query_row(
            "SELECT id,base_version,version,publication_sequence,
                name=?3 AND base_version=?4 AND sha256=?5 AND kind=?6 AND content_type IS ?7
             FROM artifact_versions WHERE issue=?1 AND request_id=?2",
            params![
                issue,
                request,
                meta.name,
                meta.base_version,
                body.digest,
                meta.kind.as_str(),
                meta.content_type
            ],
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
    if let Some((version_id, base, version, sequence, exact)) = existing {
        if !exact || !publisher.matches_receipt(tx, issue, base, sequence)? {
            return Err(Error::Conflict(
                "request ID already used for a different artifact upload",
            ));
        }
        return Ok(Receipt {
            version_id,
            version,
            issue_version: base + 1,
        });
    }
    if !matches!(publisher, Publisher::Run(..)) {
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
    ensure_new_upload_request(tx, issue, &request)?;
    let version = next_version(tx, issue, &meta.name)?;
    tx.execute(
        "INSERT INTO artifact_blobs VALUES(?,?) ON CONFLICT(sha256) DO NOTHING",
        params![body.digest, &body.bytes[..]],
    )?;
    let sequence = publisher.record(tx, issue, issue_version)?;
    let version_id = Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO artifact_versions(
             id,issue,name,request_id,base_version,state_entry_version,sha256,publication_sequence,
             kind,content_type,version
         ) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
        params![
            version_id,
            issue,
            meta.name,
            request,
            current,
            entry,
            body.digest,
            sequence,
            meta.kind.as_str(),
            meta.content_type,
            version,
        ],
    )?;
    Ok(Receipt {
        version_id,
        version,
        issue_version,
    })
}

impl Store {
    pub fn publish_artifact(&mut self, key: &str, issue: Uuid, body: Checked) -> Result<Receipt> {
        self.publish_artifact_in_scope(key, None, issue, body)
    }

    pub(crate) fn publish_artifact_in_scope<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        body: Checked,
    ) -> Result<Receipt> {
        let selected = project;
        let (project, principal) = self.work_project(key, selected)?;
        let tx = self.db.transaction()?;
        let issue = issue.into().resolve(&tx, selected)?;
        issues::require_project_issue(&tx, project, &issue)?;
        let receipt = publish_blob(&tx, &issue, Publisher::Member(principal.id()), body)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn publish_integration_artifact(
        &mut self,
        key: &str,
        preflight: AttachmentAuthority,
        body: Checked,
    ) -> Result<Receipt> {
        self.with_integration_attachment(key, preflight, |tx, authority| {
            publish_blob(
                tx,
                &authority.issue(),
                Publisher::Integration(authority),
                body,
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn publish_artifact_for_agent(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        issue: Uuid,
        body: Checked,
    ) -> Result<Receipt> {
        self.publish_artifact_for_agent_reference(
            run,
            key,
            execution,
            (&issue.to_string(), None),
            body,
        )
    }

    pub(crate) fn publish_artifact_for_agent_reference(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        (reference, selected): (&str, Option<&str>),
        body: Checked,
    ) -> Result<Receipt> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let (project, _) = agents::agent_scope(tx, run)?;
            if selected.is_some_and(|selected| selected != project && selected != AUTO_PROJECT_ID) {
                return Err(Error::Missing);
            }
            let issue = issues::resolve_project_path_issue(tx, &project, reference)?.to_string();
            let claim = agents::live_claim_for_issue(tx, run, &issue)?;
            restore::allow_work(tx)?;
            project_archive::allow_issue_write(tx, &issue)?;
            publish_blob(tx, &issue, Publisher::Run(run, &claim), body)
        })
    }

    /// Authorize and resolve the exact issue inside the snapshot
    /// from which the manifest, metadata or bytes will be read.
    pub(crate) fn read_artifacts<T>(
        &mut self,
        key: &str,
        actor: Option<(Uuid, Uuid)>,
        project: Option<&str>,
        reference: &str,
        read: impl FnOnce(ArtifactRead<'_>) -> Result<T>,
    ) -> Result<T> {
        if let Some(actor) = actor {
            return self.with_run_project(key, actor, |tx, admitted| {
                let issue = issues::resolve_agent_show_reference(
                    tx,
                    admitted,
                    project.unwrap_or(AUTO_PROJECT_ID),
                    reference,
                )?;
                read(ArtifactRead {
                    tx,
                    issue: issue.to_string(),
                })
            });
        }
        let tx = self.db.unchecked_transaction()?;
        let issue = if crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Integration) {
            let selected = project.ok_or(Error::Unauthorized)?;
            integration_reads::read_issue(
                &tx,
                &self.keys,
                key,
                selected,
                reference,
                crate::integration_grant::Capability::ReadArtifacts,
            )?
            .0
            .to_string()
        } else {
            let resolved = self.work_project(key, project)?.0;
            let issue = issues::OwnerIssueOperand::from(reference).resolve(&tx, project)?;
            issues::require_project_issue(&tx, resolved, &issue)?;
            issue
        };
        read(ArtifactRead { tx: &tx, issue })
    }
}

pub(crate) struct ArtifactRead<'a> {
    pub(super) tx: &'a Connection,
    pub(super) issue: String,
}

impl ArtifactRead<'_> {
    pub fn artifact_content(self, version: Uuid) -> Result<Vec<u8>> {
        let Self { tx, issue } = self;
        tx.query_row(
            "SELECT b.content FROM artifact_versions v JOIN artifact_blobs b USING(sha256)
            WHERE v.issue=? AND v.id=?",
            params![issue, version.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error::MissingArtifact)
    }
}

pub(super) fn stored_kind(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<ArtifactKind> {
    let kind: String = row.get(column)?;
    ArtifactKind::from_name(&kind).ok_or(rusqlite::Error::InvalidQuery)
}

pub(crate) fn verify_types(db: &Connection) -> anyhow::Result<()> {
    let mut metadata = db.prepare("SELECT kind,content_type FROM artifact_versions")?;
    let mut rows = metadata.query([])?;
    while let Some(row) = rows.next()? {
        let content_type: Option<&str> = row.get_ref(1)?.as_str_or_null()?;
        validate_content_type(stored_kind(row, 0)?, content_type)
            .context("invalid stored artifact content type")?;
    }
    // Validate bytes once per kind and digest, not once per version or
    // reaffirmation. The separate blob verifier hashes every distinct blob.
    let mut typed = db.prepare(
        "SELECT content.kind,b.content FROM (
            SELECT DISTINCT kind,sha256 FROM artifact_versions WHERE kind<>'file'
         ) content JOIN artifact_blobs b USING(sha256)",
    )?;
    let mut rows = typed.query([])?;
    while let Some(row) = rows.next()? {
        validate_payload(stored_kind(row, 0)?, row.get_ref(1)?.as_blob()?)
            .context("invalid stored typed artifact payload")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::recovery_tests::Fixture;
    use super::*;
    use crate::artifacts::folder::{CheckedFolder, Publish};
    use crate::artifacts::{CheckUpload, Reaffirm, Upload};
    use crate::artifacts::{ListNames, ShowVersions};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ring::digest::{SHA256, digest};

    #[test]
    fn invalid_typed_payload_fails_verification_even_with_matching_digest() -> anyhow::Result<()> {
        let db = schema_reference()?;
        let url_with_credentials = b"https://user:fixture@example.invalid/review";
        let sha = digest(&SHA256, url_with_credentials);
        db.execute(
            "INSERT INTO issues(number,id,task) VALUES(1,'fixture','evidence')",
            [],
        )?;
        db.execute(
            "INSERT INTO artifact_blobs(sha256,content) VALUES(?,?)",
            params![sha.as_ref(), url_with_credentials],
        )?;
        db.execute(
            "INSERT INTO artifact_versions(id,issue,name,base_version,sha256,kind,version)
             VALUES('fixture-evidence','fixture','review',1,?,'file',1)",
            [sha.as_ref()],
        )?;
        verify_types(&db)?;
        db.execute("UPDATE artifact_versions SET kind='pull_request'", [])?;
        let error = verify_types(&db).unwrap_err();
        assert!(format!("{error:#}").contains("invalid stored typed artifact payload"));
        Ok(())
    }

    #[test]
    fn owner_artifact_reads_and_writes_are_bound_to_the_requested_project() -> anyhow::Result<()> {
        const USER: &str = "test-user";
        const NAME: &str = "proof";
        const MEMBER: &str = "test.txt";
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.owner_create_project(
            USER,
            crate::project_pause::CreateProject {
                id: "sibling".into(),
                name: "Sibling".into(),
                workflow_id: definitions::STARTER_WORKFLOW,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        let file_upload = |bytes: &'static [u8], base_version, request_id| {
            Upload {
                name: NAME.into(),
                request_id,
                base_version,
                sha256: hex::encode(digest(&SHA256, bytes)),
                kind: shunt::workflow_graph::ArtifactKind::File,
                content_type: None,
                project: None,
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
        let mut seed = |project: Option<&str>, bytes: &'static [u8]| -> anyhow::Result<_> {
            let issue = store
                .create_in_project(
                    project.unwrap_or(agent_work::PROJECT),
                    CreateIssue {
                        workflow_id: None,
                        request_id: Uuid::new_v4(),
                        title: "Evidence fixture".into(),
                        description: None,
                        blocked_by: Default::default(),
                        blocks: Default::default(),
                        parent: None,
                        duplicate_of: None,
                    },
                )?
                .issue_id;
            let requests = std::array::from_fn(|_| Uuid::new_v4());
            let [file_request, folder_request, reaffirm_request] = requests;
            let file = store.publish_artifact_in_scope(
                USER,
                project,
                issue,
                file_upload(bytes, 1, file_request)?,
            )?;
            let folder = store.publish_folder(
                USER,
                project,
                issue,
                folder_upload(file.issue_version, folder_request),
                folder_body(bytes)?,
            )?;
            let confirmed = store.reaffirm_artifact_in_scope(
                USER,
                project,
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
        ) = seed(None, b"local")?;
        let (
            foreign,
            [
                foreign_file_request,
                foreign_folder_request,
                foreign_reaffirm_request,
            ],
            foreign_receipts,
        ) = seed(Some("sibling"), b"sibling")?;
        let [file, folder, _] = local_receipts
            .each_ref()
            .map(|receipt| Uuid::parse_str(&receipt.version_id).unwrap());
        let [foreign_file, foreign_folder, foreign_confirmed] = foreign_receipts
            .each_ref()
            .map(|receipt| Uuid::parse_str(&receipt.version_id).unwrap());
        assert_eq!(
            store.read_artifacts(USER, None, None, &local.to_string(), |r| r
                .artifact_content(file))?,
            b"local"
        );
        assert_eq!(
            store
                .read_artifacts(USER, None, None, &local.to_string(), |r| r
                    .find_artifact_version(NAME, Some(1)))?
                .version_id,
            file.to_string(),
        );
        assert_eq!(
            store
                .read_artifacts(USER, None, Some("sibling"), &foreign.to_string(), |r| r
                    .find_artifact_version(NAME, Some(1)))?
                .version_id,
            foreign_file.to_string(),
        );
        assert_eq!(
            store.read_artifacts(USER, None, None, &local.to_string(), |r| r
                .folder_member(folder, MEMBER.into()))?,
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
        let published = store.publish_folder(
            USER,
            Some("sibling"),
            foreign,
            folder_upload(2, foreign_folder_request),
            folder_body(b"sibling")?,
        )?;
        assert_eq!(published.version_id, foreign_receipts[1].version_id);
        assert_eq!(published.issue_version, foreign_receipts[1].issue_version);
        let replayed = store.reaffirm_artifact_in_scope(
            USER,
            Some("sibling"),
            foreign,
            reaffirm(foreign_folder, 3, foreign_reaffirm_request),
        )?;
        assert_eq!(replayed.version_id, foreign_receipts[2].version_id);
        assert_eq!(replayed.issue_version, foreign_receipts[2].issue_version);
        assert_eq!(
            store
                .read_artifacts(USER, None, Some("sibling"), &foreign.to_string(), |r| r
                    .folder_current(NAME.into()))?
                .version_id,
            replayed.version_id
        );
        assert_eq!(
            store.read_artifacts(USER, None, Some("sibling"), &foreign.to_string(), |r| r
                .folder_manifest(foreign_folder))?,
            store.read_artifacts(USER, None, Some("sibling"), &foreign.to_string(), |r| r
                .folder_manifest(foreign_confirmed))?
        );
        assert_eq!(
            store.read_artifacts(USER, None, Some("sibling"), &foreign.to_string(), |r| r
                .folder_member(foreign_confirmed, MEMBER.into()))?,
            b"sibling"
        );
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
                run_id: None,
                execution_id: None,
                name: NAME.into(),
                before: None,
            })
        };
        for issue in [foreign, Uuid::nil()] {
            for (read, result) in [
                (
                    "file names",
                    store
                        .read_artifacts(USER, None, None, &issue.to_string(), |r| {
                            r.artifact_names(Ok(ListNames {
                                run_id: None,
                                execution_id: None,
                                after: None,
                            }))
                        })
                        .map(drop),
                ),
                (
                    "file versions",
                    store
                        .read_artifacts(USER, None, None, &issue.to_string(), |r| {
                            r.artifact_versions(versions())
                        })
                        .map(drop),
                ),
                (
                    "current file",
                    store
                        .read_artifacts(USER, None, None, &issue.to_string(), |r| {
                            r.find_artifact_version(NAME, None)
                        })
                        .map(drop),
                ),
                (
                    "exact file",
                    store
                        .read_artifacts(USER, None, None, &issue.to_string(), |r| {
                            r.find_artifact_version(NAME, Some(1))
                        })
                        .map(drop),
                ),
                (
                    "file bytes",
                    store
                        .read_artifacts(USER, None, None, &issue.to_string(), |r| {
                            r.artifact_content(foreign_file)
                        })
                        .map(drop),
                ),
                (
                    "current folder",
                    store
                        .read_artifacts(USER, None, None, &issue.to_string(), |r| {
                            r.folder_current(NAME.into())
                        })
                        .map(drop),
                ),
                (
                    "folder manifest",
                    store
                        .read_artifacts(USER, None, None, &issue.to_string(), |r| {
                            r.folder_manifest(foreign_folder)
                        })
                        .map(drop),
                ),
                (
                    "folder member",
                    store
                        .read_artifacts(USER, None, None, &issue.to_string(), |r| {
                            r.folder_member(foreign_folder, MEMBER.into())
                        })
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
                .read_artifacts(USER, None, None, &local.to_string(), |r| {
                    r.find_artifact_version(NAME, Some(4))
                })
                .map(drop),
            store
                .read_artifacts(USER, None, None, &local.to_string(), |r| {
                    r.artifact_content(foreign_file)
                })
                .map(drop),
            store
                .read_artifacts(USER, None, None, &local.to_string(), |r| {
                    r.folder_manifest(foreign_folder)
                })
                .map(drop),
            store
                .read_artifacts(USER, None, None, &local.to_string(), |r| {
                    r.folder_member(foreign_folder, MEMBER.into())
                })
                .map(drop),
        ] {
            assert!(matches!(result, Err(Error::MissingArtifact)), "{result:?}");
        }
        Ok(())
    }
}
