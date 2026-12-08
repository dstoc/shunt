use super::*;
use std::os::unix::fs::symlink;

struct Fixture {
    root: TempDir,
    reference: Connection,
    source: PathBuf,
    bundle: PathBuf,
    restored: PathBuf,
}

fn provision_runner(db: &Connection) -> Result<()> {
    let keys = crate::auth::Keys::server(&"ab".repeat(32), "test-user")?;
    crate::store::runner_registry::fixture(db, &keys, "test-runner")?;
    Ok(())
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source.db");
        let bundle = root.path().join("backup");
        let restored = root.path().join("restore");
        let reference = crate::store::schema_reference()?;
        let mut db = Connection::open(&source)?;
        ensure!(
            matches!(
                Backup::new(&reference, &mut db)?.step(-1)?,
                StepResult::Done
            ),
            "fixture copy incomplete"
        );
        provision_runner(&db)?;
        db.execute_batch(
            "INSERT INTO issues(number,id,request_id,task,create_task)
                VALUES(1,'i','q','fixture','fixture');
             INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,
                              execution_id,owner_deadline,stop_pending)
             SELECT 'r',i.id,runner.id,runner.seed_id,
                 json_object('workflow_state',i.workflow_state,'workflow_revision',h.revision),
                 15,'owner',20,1
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN runners runner
             WHERE i.id='i';
             INSERT INTO activity(timestamp,kind,actor,issue_id,run_id,workflow_state)
             SELECT 10,'run_assigned',runner.id,i.id,'r',i.workflow_state
             FROM issues i CROSS JOIN runners runner WHERE i.id='i';",
        )?;
        Ok(Self {
            root,
            reference,
            source,
            bundle,
            restored,
        })
    }
    fn backup(&self) -> Result<Report> {
        backup(&self.source, &self.bundle, &self.reference)
    }
    fn restore(&self) -> Result<Report> {
        restore(&self.bundle, &self.restored, &self.reference)
    }
}

#[test]
fn project_registry_fixture_restores_under_hold_and_validates_before_publication() -> Result<()> {
    use crate::store::{self, restore as dispatch_hold};
    use shunt::workflow::WORKFLOW_REVISION;

    let root = tempfile::tempdir()?;
    let source = root.path().join("source.sqlite");
    let bundle = root.path().join("bundle");
    let destination = root.path().join("restored");
    let refused = root.path().join("refused");
    let reference = store::schema_reference()?;
    let (primary, sibling, sibling_revision) = store::project_backup_source(&source)?;
    let original = fs::read(&source)?;
    let report = backup(&source, &bundle, &reference)?;
    assert_eq!(verify(&bundle, &reference)?, report);
    let restored = restore(&bundle, &destination, &reference)?;
    let restore_id = restored.restore.unwrap().restore_id.to_string();
    for _ in 0..2 {
        let db = readonly(&destination.join(DATABASE))?;
        assert_eq!(
            dispatch_hold::identity(&db)?.as_deref(),
            Some(restore_id.as_str())
        );
        assert!(matches!(
            dispatch_hold::allow_work(&db),
            Err(store::Error::Conflict("dispatch held after restore"))
        ));
        let mut issues = db.prepare(
            "SELECT p.id,p.name,i.number,i.id,a.definition_revision
             FROM projects p JOIN issues i ON i.project_id=p.id AND i.workflow_id=p.default_workflow_id
             JOIN activity a ON a.project_id=p.id AND a.kind='project_created'
             ORDER BY p.id",
        )?;
        assert_eq!(
            issues
                .query_map([], |r| Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?
                )))?
                .collect::<rusqlite::Result<Vec<(String, String, i64, String, u32)>>>()?,
            [
                (
                    "default".into(),
                    "default".into(),
                    1,
                    primary.to_string(),
                    WORKFLOW_REVISION
                ),
                (
                    "ops".into(),
                    "Ops / West".into(),
                    1,
                    sibling.to_string(),
                    sibling_revision
                ),
            ]
        );
        let mut pickup =
            db.prepare("SELECT id,pickup_paused,pickup_revision FROM projects ORDER BY id")?;
        assert_eq!(
            pickup
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<(String, bool, u32)>>>()?,
            [("default".into(), true, 2), ("ops".into(), false, 3)]
        );
        let mut history = db.prepare(
            "SELECT project_id,kind,project_pickup_revision FROM activity
             WHERE project_pickup_revision IS NOT NULL ORDER BY sequence",
        )?;
        assert_eq!(
            history
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<(String, String, u32)>>>()?,
            [
                ("ops".into(), "project_pickup_paused".into(), 2),
                ("default".into(), "project_pickup_paused".into(), 2),
                ("ops".into(), "project_pickup_resumed".into(), 3),
            ]
        );
    }

    let image = bundle.join(DATABASE);
    let snapshot = fs::read(&image)?;
    let manifest = bundle.join(MANIFEST);
    let mut metadata: Manifest = serde_json::from_slice(&fs::read(&manifest)?)?;
    // Moving only the sibling's creation leaves its pickup revisions in order.
    // Both pickup events still follow the configured project's creation.
    let creation_after_pickup =
        "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
        WHERE project_id='ops' AND kind='project_created'";
    for (change, expected) in [
        (
            "UPDATE projects SET name='ops' WHERE id='default'",
            "expected only the configured default project",
        ),
        (
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'ops-west','ops',default_workflow_id FROM projects WHERE id='default'",
            "inconsistent project name and ID namespace",
        ),
        (
            "DELETE FROM activity WHERE project_id='ops' AND kind='project_created'",
            "inconsistent project default workflow history",
        ),
        (
            "DELETE FROM activity WHERE project_id='default' AND kind='project_created'",
            "inconsistent project default workflow history",
        ),
        (
            "DELETE FROM activity WHERE project_id='default' AND kind='project_pickup_paused'",
            "inconsistent project pickup history",
        ),
        (
            "DELETE FROM activity WHERE project_id='ops' AND kind='project_pickup_paused'",
            "inconsistent project pickup history",
        ),
        (
            "UPDATE activity SET project_id='default'
             WHERE project_id='ops' AND kind='project_pickup_resumed'",
            "inconsistent project pickup history",
        ),
        (creation_after_pickup, "inconsistent project pickup history"),
    ] {
        fs::write(&image, &snapshot)?;
        assert_eq!(Connection::open(&image)?.execute(change, [])?, 1);
        (metadata.bytes, metadata.sha256) = fingerprint(regular(&image)?)?;
        fs::write(&manifest, serde_json::to_vec(&metadata)?)?;
        for result in [
            verify(&bundle, &reference),
            restore(&bundle, &refused, &reference),
        ] {
            assert_eq!(result.unwrap_err().to_string(), expected, "{change}");
        }
        assert!(!refused.exists());
        if change == creation_after_pickup {
            let before_start = fs::read(&image)?;
            let keys = crate::auth::Keys::new(&"ab".repeat(32), "test-user", "test-runner", None)?;
            let start = store::Store::open(&image, keys, None);
            assert_eq!(
                start
                    .err()
                    .context("startup accepted invalid pickup history")?
                    .to_string(),
                expected
            );
            assert_eq!(fs::read(&image)?, before_start);
        }
    }
    assert_eq!(fs::read(source)?, original);
    Ok(())
}

#[test]
fn claim_and_proposal_ownership_distinguish_projects_sharing_a_workflow() -> Result<()> {
    let db = crate::store::schema_reference()?;
    // Exercise the claim-ownership check directly with both projects present.
    provision_runner(&db)?;
    db.execute_batch(
        "INSERT INTO projects(id,name,default_workflow_id)
         SELECT 'sibling','sibling',default_workflow_id FROM projects WHERE id='default';
         INSERT INTO issues(number,id,task,project_id) VALUES
             (1,'parent','local issue','default'),(1,'sibling-issue','sibling issue','sibling');
         INSERT INTO issues(number,id,task,workflow_state,state_entry_version)
         VALUES(2,'child','proposal',NULL,NULL);
         INSERT INTO runs(id,agent_launch_request,agent_project,agent_workflow,agent_state,
                          runner,seed_id,launch,assignment_deadline,execution_id,owner_deadline,
                          agent_activity_cutoff)
         SELECT 'agent','request',p.id,d.workflow_id,d.initial,runner.id,runner.seed_id,
                json_object('repositories',json_array(),
                            'model','local-command','effort','fixed',
                            'harness','local-command','runner_name','fixture runner',
                            'workflow_revision',d.revision,'admitted_at',10),
                15,'execution',20,1
         FROM projects p JOIN workflow_heads h ON h.id=p.default_workflow_id
         JOIN workflow_definitions d ON d.revision=h.revision CROSS JOIN runners runner WHERE p.id='default';
         INSERT INTO activity(timestamp,kind,actor,run_id,project_id)
         SELECT 9,'agent_registered',runner,id,agent_project FROM runs WHERE id='agent';
         UPDATE runs SET agent_activity_cutoff=(SELECT coalesce(max(sequence),0) FROM activity)
         WHERE id='agent';
         INSERT INTO activity(timestamp,kind,actor,run_id)
         VALUES(10,'agent_started','agent','agent');
         INSERT INTO claims(id,run_id,issue_id,state_entry,observed_version,request_id)
         VALUES('claim','agent','parent',1,1,'request');
         INSERT INTO proposals(child,creator_run,request_id,initial_task,initial_links)
         VALUES('child','agent','request','proposal','[[],[]]');
         INSERT INTO activity(kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version)
         SELECT 'issue_claimed','agent',id,'agent','claim',workflow_state,1 FROM issues WHERE id='parent';
         INSERT INTO activity(kind,actor,issue_id,run_id,claim_id,issue_version)
         VALUES('issue_proposed','agent','child','agent',NULL,1);",
    )?;
    record_activity::verify_claims(&db)?;

    for (field, invalid) in [("harness", "not a harness ID"), ("runner_name", "")] {
        let tx = db.unchecked_transaction()?;
        tx.execute(
            "UPDATE runs SET launch=json_set(launch,?1,?2) WHERE id='agent'",
            rusqlite::params![format!("$.{field}"), invalid],
        )?;
        assert_eq!(
            record_activity::verify_claims(&tx).unwrap_err().to_string(),
            "invalid frozen agent launch provenance"
        );
        tx.rollback()?;
    }

    for mutation in [
        "UPDATE activity SET issue_version=2 WHERE kind='issue_proposed' AND issue_id='child'",
        "DELETE FROM activity WHERE kind='issue_proposed' AND issue_id='child';
         INSERT INTO activity(sequence,kind,actor,issue_id,run_id,issue_version)
         SELECT 0,'issue_proposed','agent','child','agent',1",
        "INSERT INTO activity(timestamp,kind,actor,run_id) VALUES(30,'agent_cancelled','user','agent');
         UPDATE runs SET recovery='cancelled',settlement_sequence=last_insert_rowid(),settlement_timestamp=30
         WHERE id='agent';
         UPDATE claims SET outcome='revoked' WHERE run_id='agent';
         UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
         WHERE kind='issue_proposed' AND issue_id='child'",
    ] {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(mutation)?;
        assert_eq!(record_activity::verify_claims(&tx).unwrap_err().to_string(), "inconsistent claim activity");
        tx.rollback()?;
    }

    // Both issues must stay in the authenticated run's project.
    db.execute_batch(
        "UPDATE issues SET number=2,project_id='sibling' WHERE id='parent';
         UPDATE issues SET number=3,project_id='sibling' WHERE id='child';",
    )?;
    let reject = || {
        assert_eq!(
            record_activity::verify_claims(&db).unwrap_err().to_string(),
            "inconsistent claim activity"
        );
    };
    reject();
    db.execute_batch(
        "UPDATE runs SET recovery='cancelled' WHERE id='agent';
         UPDATE claims SET outcome='revoked' WHERE id='claim';",
    )?;
    reject();

    // Restore the claim's scope and leave only the proposal out of project.
    db.execute(
        "UPDATE issues SET number=1,project_id='default' WHERE id='parent'",
        [],
    )?;
    reject();
    db.execute(
        "UPDATE issues SET number=2,project_id='default' WHERE id='child'",
        [],
    )?;
    record_activity::verify_claims(&db)
}

#[test]
fn snapshot_round_trip_preserves_claims_and_original_bytes() -> Result<()> {
    let f = Fixture::new()?;
    let original = fs::read(&f.source)?;
    let report = f.backup()?;
    assert_eq!((report.live_claims, report.stop_holds), (1, 1));
    assert_eq!(verify(&f.bundle, &f.reference)?, report);
    let mut restored = f.restore()?;
    let info = restored.restore.take().unwrap();
    assert_eq!(restored, report);
    assert_eq!(
        fingerprint(regular(&f.bundle.join(DATABASE))?)?.1,
        info.snapshot_sha256
    );
    assert_eq!(
        fingerprint(regular(&f.restored.join(DATABASE))?)?.1,
        info.restored_sha256
    );
    assert_ne!(info.restored_sha256, info.snapshot_sha256);
    assert_eq!(fs::read(&f.source)?, original);

    for (p, mode) in [
        (&f.bundle, 0o700),
        (&f.restored, 0o700),
        (&f.bundle.join(MANIFEST), 0o600),
        (&f.restored.join(DATABASE), 0o600),
    ] {
        assert_eq!(p.metadata()?.mode() & 0o777, mode);
    }
    Ok(())
}

#[test]
fn backup_rejects_missing_workflow_activity_provenance() -> Result<()> {
    let f = Fixture::new()?;
    Connection::open(&f.source)?.execute(
        "UPDATE activity SET definition_revision=NULL WHERE issue_id IS NOT NULL",
        [],
    )?;
    assert!(
        f.backup()
            .unwrap_err()
            .to_string()
            .contains("workflow activity provenance")
    );
    assert!(!f.bundle.exists());
    Ok(())
}

#[test]
fn backup_verification_rejects_existing_revisions_from_the_wrong_issue() -> Result<()> {
    for corruption in [
        "UPDATE activity SET definition_revision=13 WHERE issue_id IS NOT NULL",
        "UPDATE activity SET workflow_revision=13 WHERE issue_id IS NOT NULL",
        "UPDATE activity_related SET definition_revision=2",
    ] {
        let f = Fixture::new()?;
        Connection::open(&f.source)?.execute_batch(
            "BEGIN;
             INSERT INTO workflow_states(revision,id,kind,name,position)
             VALUES(13,'00000000-0000-0000-0000-000000000013','active','Work',0);
             INSERT INTO workflow_heads(id,revision) VALUES('00000000-0000-0000-0000-000000000014',13);
             INSERT INTO workflow_definitions(revision,initial,workflow_id,name)
             VALUES(13,'00000000-0000-0000-0000-000000000013','00000000-0000-0000-0000-000000000014','Other');
             INSERT INTO activity(kind,actor,definition_revision) VALUES('workflow_definition_published','server',13);
             INSERT INTO issues(number,id,task,workflow_id,workflow_state)
             SELECT 2,'related','fixture',workflow_id,initial FROM workflow_definitions WHERE revision=13;
             INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
             SELECT a.sequence,i.id,'blocker_completed',i.workflow_state,i.version
             FROM activity a CROSS JOIN issues i WHERE i.id='related' AND a.issue_id IS NOT NULL;
             COMMIT;",
        )?;
        f.backup()?;
        let image = f.bundle.join(DATABASE);
        Connection::open(&image)?.execute_batch(corruption)?;
        let path = f.bundle.join(MANIFEST);
        let mut manifest: Manifest = serde_json::from_slice(&fs::read(&path)?)?;
        (manifest.bytes, manifest.sha256) = fingerprint(regular(&image)?)?;
        fs::write(path, serde_json::to_vec(&manifest)?)?;
        for result in [verify(&f.bundle, &f.reference), f.restore()] {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("workflow activity provenance"),
                "{corruption}"
            );
        }
        assert!(!f.restored.exists());
    }
    Ok(())
}

#[test]
fn live_or_missing_source_fails_without_publication() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(&f.source)?;
    db.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT")?;
    assert!(f.backup().is_err());
    let missing = f.root.path().join("missing");
    assert!(backup(&missing, &f.bundle, &f.reference).is_err());
    assert!(!missing.exists() && !f.bundle.exists());
    Ok(())
}

#[test]
fn invalid_schema_or_orphan_is_rejected_before_publication() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(&f.source)?;
    db.execute_batch("PRAGMA foreign_keys=OFF; INSERT INTO run_logs VALUES('absent',1,'{}')")?;
    assert!(f.backup().is_err());
    db.execute_batch("DELETE FROM run_logs; DROP INDEX charged_runner_slots")?;
    assert!(f.backup().is_err());
    assert!(!f.bundle.exists());
    Ok(())
}

#[test]
fn changed_or_truncated_bundle_never_publishes_restore() -> Result<()> {
    let f = Fixture::new()?;
    f.backup()?;
    let image = f.bundle.join(DATABASE);
    let mut bytes = fs::read(&image)?;
    bytes[0] ^= 1;
    fs::write(&image, &bytes)?;
    assert!(f.restore().is_err());
    fs::write(&image, &bytes[..100])?;
    assert!(verify(&f.bundle, &f.reference).is_err());
    assert!(f.restore().is_err());
    assert!(!f.restored.exists());
    Ok(())
}

#[test]
fn rejects_existing_destinations_and_aliases() -> Result<()> {
    let f = Fixture::new()?;
    assert!(backup(&f.source, &f.source, &f.reference).is_err());
    f.backup()?;
    assert!(f.backup().is_err());
    assert!(restore(&f.bundle, &f.bundle.join("nested"), &f.reference).is_err());
    symlink(&f.bundle, &f.restored)?;
    assert!(f.restore().is_err());
    let alias = f.root.path().join("alias");
    fs::hard_link(&f.source, &alias)?;
    assert!(backup(&alias, &f.root.path().join("second"), &f.reference).is_err());
    Ok(())
}

#[test]
fn no_replace_when_target_appears_after_staging() -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = root.path().join("published");
    let staging = stage(&target)?;
    fs::create_dir(&target)?;
    let inode = target.metadata()?.ino();
    assert!(publish(staging, &target).is_err());
    assert_eq!(target.metadata()?.ino(), inode);
    Ok(())
}

#[test]
fn manifest_cannot_select_another_file_or_schema() -> Result<()> {
    let f = Fixture::new()?;
    f.backup()?;
    let manifest = f.bundle.join(MANIFEST);
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&manifest)?)?;
    for (field, value) in [
        ("database", serde_json::json!("../source.db")),
        ("schema", serde_json::json!(0)),
        ("format", serde_json::json!(99)),
    ] {
        let mut changed = original.clone();
        changed[field] = value;
        fs::write(&manifest, serde_json::to_vec(&changed)?)?;
        assert!(f.restore().is_err());
    }
    assert!(!f.restored.exists());
    Ok(())
}

#[test]
fn matching_manifest_hash_does_not_hide_invalid_references() -> Result<()> {
    let f = Fixture::new()?;
    f.backup()?;
    let image = f.bundle.join(DATABASE);
    Connection::open(&image)?
        .execute_batch("PRAGMA foreign_keys=OFF; INSERT INTO run_logs VALUES('absent',2,'{}')")?;
    let (bytes, sha256) = fingerprint(regular(&image)?)?;
    let path = f.bundle.join(MANIFEST);
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&path)?)?;
    manifest.bytes = bytes;
    manifest.sha256 = sha256;
    fs::write(path, serde_json::to_vec(&manifest)?)?;
    assert!(f.restore().unwrap_err().to_string().contains("references"));
    assert!(!f.restored.exists());
    Ok(())
}

#[test]
fn sidecar_paths_remain_reserved_for_sqlite() -> Result<()> {
    let f = Fixture::new()?;
    let journal = f.source.with_file_name("source.db-journal");
    assert!(backup(&f.source, &journal, &f.reference).is_err());
    assert!(!journal.exists());
    fs::write(&journal, b"fixture")?;
    assert!(f.backup().is_err());
    assert_eq!(fs::read(&journal)?, b"fixture");
    Ok(())
}

#[test]
fn reference_excludes_runtime_tables_and_recovery_work() -> Result<()> {
    let db = crate::store::schema_reference()?;
    let runtime: u64 = db.query_row("SELECT count(*) FROM sqlite_temp_schema", [], |r| r.get(0))?;
    let clock: i64 = db.query_row(
        "SELECT observed FROM recovery_clock WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    assert_eq!((runtime, clock), (0, 0));
    Ok(())
}

#[test]
fn missing_routing_policy_rejects_create_verify_and_restore() -> Result<()> {
    let f = Fixture::new()?;
    f.backup()?;
    let image = f.bundle.join(DATABASE);
    for path in [&f.source, &image] {
        assert_eq!(
            Connection::open(path)?.execute("DELETE FROM routing_policy WHERE singleton=1", [])?,
            1
        );
    }
    let manifest_path = f.bundle.join(MANIFEST);
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    (manifest.bytes, manifest.sha256) = fingerprint(regular(&image)?)?;
    fs::write(manifest_path, serde_json::to_vec(&manifest)?)?;
    let new_bundle = f.root.path().join("new-bundle");
    let results = [
        backup(&f.source, &new_bundle, &f.reference),
        verify(&f.bundle, &f.reference),
        f.restore(),
    ];
    assert_eq!(results.each_ref().map(Result::is_ok), [false; 3]);
    for result in results {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("missing routing policy")
        );
    }
    assert!(!new_bundle.exists() && !f.restored.exists());
    Ok(())
}

#[test]
fn inconsistent_artifact_content_fails_even_with_a_matching_bundle_manifest() -> Result<()> {
    let f = Fixture::new()?;
    let expected = ring::digest::digest(&SHA256, b"original");
    let insert = |path: &Path, bytes: &[u8]| -> Result<()> {
        Connection::open(path)?.execute(
            "INSERT INTO artifact_blobs VALUES(?,?)",
            rusqlite::params![expected.as_ref(), bytes],
        )?;
        Ok(())
    };
    f.backup()?;
    insert(&f.source, b"altered!")?;
    let failed = f.root.path().join("failed");
    assert!(
        backup(&f.source, &failed, &f.reference)
            .unwrap_err()
            .to_string()
            .contains("artifact SHA-256")
    );
    assert!(!failed.exists());
    let image = f.bundle.join(DATABASE);
    insert(&image, b"altered!")?;
    let (bytes, sha256) = fingerprint(regular(&image)?)?;
    let path = f.bundle.join(MANIFEST);
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&path)?)?;
    manifest.bytes = bytes;
    manifest.sha256 = sha256;
    fs::write(path, serde_json::to_vec(&manifest)?)?;
    for result in [verify(&f.bundle, &f.reference), f.restore()] {
        assert!(result.unwrap_err().to_string().contains("artifact SHA-256"));
    }
    assert!(!f.restored.exists());
    Ok(())
}

#[test]
fn missing_dispatch_control_never_publishes_a_restored_directory() -> Result<()> {
    let f = Fixture::new()?;
    f.backup()?;
    let image = f.bundle.join(DATABASE);
    Connection::open(&image)?.execute("DELETE FROM restore_control", [])?;
    let path = f.bundle.join(MANIFEST);
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&path)?)?;
    (manifest.bytes, manifest.sha256) = fingerprint(regular(&image)?)?;
    fs::write(path, serde_json::to_vec(&manifest)?)?;
    assert!(verify(&f.bundle, &f.reference).is_err());
    assert!(f.restore().is_err());
    assert!(!f.restored.exists());
    Ok(())
}

#[test]
fn backup_and_restore_preserve_context_and_journals_and_reject_corrupted_provenance() -> Result<()>
{
    let f = Fixture::new()?;
    let state_id = uuid::Uuid::parse_str(shunt::workflow::WorkflowStateId::IMPLEMENT.as_str())?;
    {
        let mut db = Connection::open(&f.source)?;
        db.pragma_update(None, "foreign_keys", true)?;
        crate::store::context::upsert_context_item(
            &mut db,
            "user",
            crate::store::context::UpsertContextItem {
                item_id: uuid::Uuid::from_u128(10),
                base_revision: 0,
                scope: shunt::context::ContextScope::Global,
                position: 0,
                name: "guide".into(),
                payload: shunt::context::ContextPayload::Prompt(shunt::context::PromptSpec {
                    body: "hello".into(),
                    required: true,
                }),
            },
        )?;
        crate::store::context::delete_context_item(
            &mut db,
            "user",
            crate::store::context::DeleteContextItem {
                item_id: uuid::Uuid::from_u128(10),
                base_revision: 1,
            },
        )?;
        crate::store::context::upsert_context_item(
            &mut db,
            "user",
            crate::store::context::UpsertContextItem {
                item_id: uuid::Uuid::from_u128(11),
                base_revision: 0,
                scope: shunt::context::ContextScope::ProjectState {
                    project_id: "proj-a".into(),
                    state_id,
                },
                position: 0,
                name: "repo".into(),
                payload: shunt::context::ContextPayload::Repository(
                    shunt::context::RepositorySpec {
                        source: "https://github.com/dstoc/shunt.git".into(),
                        reference: Some("main".into()),
                        checkout_dir: "work/shunt".into(),
                    },
                ),
            },
        )?;
        crate::store::journals::append_journal(
            &mut db,
            crate::store::journals::JournalAppendRequest {
                project_id: "proj-a".into(),
                state_id,
                actor: "run:1".into(),
                request_id: uuid::Uuid::from_u128(20),
                entry: "entry one".into(),
            },
        )?;
        crate::store::journals::rewrite_journal(
            &mut db,
            crate::store::journals::JournalRewriteRequest {
                project_id: "proj-a".into(),
                state_id,
                actor: "user".into(),
                request_id: uuid::Uuid::from_u128(21),
                base_version: 1,
                body: "compacted".into(),
            },
        )?;
    }

    let report = f.backup()?;
    assert_eq!(verify(&f.bundle, &f.reference)?, report);
    f.restore()?;
    let restored = readonly(&f.restored.join(DATABASE))?;
    let live = crate::store::journals::read_journal(&restored, "proj-a", state_id)?;
    assert_eq!(live.version, 2);
    assert_eq!(live.body, "compacted");
    let deleted =
        crate::store::context::get_context_item(&restored, uuid::Uuid::from_u128(10), None)?;
    assert_eq!(deleted.revision, 2);
    assert!(deleted.payload.is_none());

    // Corrupting context, journal, or related non-issue activity fails verify & restore.
    let image = f.bundle.join(DATABASE);
    let clean = fs::read(&image)?;
    let bad_restore = f.root.path().join("bad-restore");
    for (sql, expected) in [
        (
            "UPDATE activity SET kind='context_item_updated' WHERE kind='context_item_deleted'",
            "inconsistent context activity",
        ),
        (
            "UPDATE journals SET body='tampered' WHERE project_id='proj-a'",
            "inconsistent journal activity",
        ),
        (
            "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
             SELECT sequence,'i','blocker_completed','implement',1 FROM activity WHERE kind='journal_updated' LIMIT 1",
            "workflow activity provenance",
        ),
    ] {
        fs::write(&image, &clean)?;
        Connection::open(&image)?.execute_batch(sql)?;
        let (bytes, sha256) = fingerprint(regular(&image)?)?;
        let manifest_path = f.bundle.join(MANIFEST);
        let mut manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        manifest.bytes = bytes;
        manifest.sha256 = sha256;
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        for result in [
            verify(&f.bundle, &f.reference),
            restore(&f.bundle, &bad_restore, &f.reference),
        ] {
            assert!(
                result.unwrap_err().to_string().contains(expected),
                "{sql}"
            );
        }
        assert!(!bad_restore.exists());
    }
    Ok(())
}

#[test]
fn backup_verify_and_restore_reject_invalid_context_payloads_even_with_valid_manifest_digest()
-> Result<()> {
    let f = Fixture::new()?;
    let state_id = uuid::Uuid::parse_str(shunt::workflow::WorkflowStateId::IMPLEMENT.as_str())?;
    let prompt_id = uuid::Uuid::from_u128(101);
    let skill_id = uuid::Uuid::from_u128(102);
    let repo_id = uuid::Uuid::from_u128(103);
    let env_id = uuid::Uuid::from_u128(104);
    {
        let mut db = Connection::open(&f.source)?;
        db.pragma_update(None, "foreign_keys", true)?;
        crate::store::context::upsert_context_item(
            &mut db,
            "user",
            crate::store::context::UpsertContextItem {
                item_id: prompt_id,
                base_revision: 0,
                scope: shunt::context::ContextScope::Global,
                position: 0,
                name: "guide".into(),
                payload: shunt::context::ContextPayload::Prompt(shunt::context::PromptSpec {
                    body: "valid prompt".into(),
                    required: true,
                }),
            },
        )?;
        crate::store::context::upsert_context_item(
            &mut db,
            "user",
            crate::store::context::UpsertContextItem {
                item_id: skill_id,
                base_revision: 0,
                scope: shunt::context::ContextScope::GlobalState { state_id },
                position: 0,
                name: "lint-skill".into(),
                payload: shunt::context::ContextPayload::Skill(shunt::context::SkillSpec {
                    files: vec![shunt::context::SkillFile {
                        path: "SKILL.md".into(),
                        content: "valid skill".into(),
                    }],
                }),
            },
        )?;
        crate::store::context::upsert_context_item(
            &mut db,
            "user",
            crate::store::context::UpsertContextItem {
                item_id: repo_id,
                base_revision: 0,
                scope: shunt::context::ContextScope::Project {
                    project_id: "proj-a".into(),
                },
                position: 0,
                name: "main-repo".into(),
                payload: shunt::context::ContextPayload::Repository(
                    shunt::context::RepositorySpec {
                        source: "https://github.com/dstoc/shunt.git".into(),
                        reference: Some("main".into()),
                        checkout_dir: "repos/shunt".into(),
                    },
                ),
            },
        )?;
        crate::store::context::upsert_context_item(
            &mut db,
            "user",
            crate::store::context::UpsertContextItem {
                item_id: env_id,
                base_revision: 0,
                scope: shunt::context::ContextScope::ProjectState {
                    project_id: "proj-a".into(),
                    state_id,
                },
                position: 0,
                name: "RUST_LOG".into(),
                payload: shunt::context::ContextPayload::Env(shunt::context::EnvSpec {
                    value: "info".into(),
                }),
            },
        )?;
    }

    f.backup()?;
    let image = f.bundle.join(DATABASE);
    let clean = fs::read(&image)?;
    let bad_restore = f.root.path().join("rejected-payload-restore");

    let malformed_json = "not json";
    let unknown_secret_field = r#"{"value":"plain","secret":true}"#;
    let unsafe_repo_source = r#"{"source":"ext::sh -c evil","checkout_dir":"repos/shunt"}"#;
    let escaping_skill_path = r#"{"files":[{"path":"../escape","content":"x"}]}"#;
    let blank_prompt = r#"{"body":"   ","required":true}"#;

    let prompt_str = shunt::context::canonical_uuid(prompt_id);
    let skill_str = shunt::context::canonical_uuid(skill_id);
    let repo_str = shunt::context::canonical_uuid(repo_id);
    let env_str = shunt::context::canonical_uuid(env_id);

    for (sql, expected) in [
        (
            format!(
                "UPDATE context_item_versions SET payload='{malformed_json}' WHERE item_id='{prompt_str}'"
            ),
            "invalid stored context payload JSON",
        ),
        (
            format!(
                "UPDATE context_item_versions SET payload='{unknown_secret_field}' WHERE item_id='{env_str}'"
            ),
            "invalid stored context payload JSON",
        ),
        (
            format!(
                "UPDATE context_item_versions SET payload='{unsafe_repo_source}' WHERE item_id='{repo_str}'"
            ),
            "invalid repository source",
        ),
        (
            format!(
                "UPDATE context_item_versions SET payload='{escaping_skill_path}' WHERE item_id='{skill_str}'"
            ),
            "invalid workspace path",
        ),
        (
            format!(
                "UPDATE context_item_versions SET payload='{blank_prompt}' WHERE item_id='{prompt_str}'"
            ),
            "prompt body must be nonblank",
        ),
        (
            format!(
                "UPDATE context_item_versions SET content_bytes=999 WHERE item_id='{prompt_str}'"
            ),
            "inconsistent context payload metadata",
        ),
        (
            format!(
                "UPDATE context_item_versions SET name='SHUNT_RUN_KEY' WHERE item_id='{env_str}'"
            ),
            "reserved environment variable name",
        ),
    ] {
        fs::write(&image, &clean)?;
        Connection::open(&image)?.execute_batch(&sql)?;
        let (bytes, sha256) = fingerprint(regular(&image)?)?;
        let manifest_path = f.bundle.join(MANIFEST);
        let mut manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        manifest.bytes = bytes;
        manifest.sha256 = sha256;
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;

        for result in [
            verify(&f.bundle, &f.reference),
            restore(&f.bundle, &bad_restore, &f.reference),
        ] {
            let err = result.unwrap_err();
            assert!(err.to_string().contains(expected), "{sql}: {err}");
        }
        assert!(!bad_restore.exists());
    }
    Ok(())
}

#[test]
fn backup_verifies_direct_move_endpoints_and_owner_attribution() -> Result<()> {
    let f = Fixture::new()?;
    let source = Connection::open(&f.source)?;
    let target = "00000000-0000-4000-8000-000000000012";
    source.execute(
        "INSERT INTO workflow_states(revision,id,kind,name,position)
         VALUES(?1,?2,'active','Move destination',2)",
        rusqlite::params![shunt::workflow::WORKFLOW_REVISION, target],
    )?;
    source.execute(
        "INSERT INTO activity(kind,issue_id,actor,workflow_state,issue_version)
         SELECT 'issue_created',id,'user',workflow_state,1 FROM issues WHERE id='i'",
        [],
    )?;
    source.execute(
        "INSERT INTO activity(kind,issue_id,actor,workflow_state,issue_version,
            from_state,from_entry_version,workflow_revision)
         SELECT 'issue_directly_moved',id,'user',?1,2,workflow_state,1,?2 FROM issues WHERE id='i'",
        rusqlite::params![target, shunt::workflow::WORKFLOW_REVISION],
    )?;
    source.execute(
        "INSERT INTO direct_move_audit(sequence,issue_id,source_revision)
         VALUES(last_insert_rowid(),'i',?1)",
        [shunt::workflow::WORKFLOW_REVISION],
    )?;
    source.execute(
        "UPDATE issues SET workflow_state=?,version=2,state_entry_version=2 WHERE id='i'",
        [target],
    )?;
    drop(source);
    f.backup()?;
    verify(&f.bundle, &f.reference)?;

    let image = f.bundle.join(DATABASE);
    let original = fs::read(&image)?;
    let path = f.bundle.join(MANIFEST);
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&path)?)?;
    for corruption in [
        "actor='external:tracer'",
        "route_actor='tracer'",
        "from_state=workflow_state",
        "workflow_state='93bb59f3-2088-4d63-adb0-ffc27db7fc25'",
        "from_entry_version=issue_version",
        "action='complete'",
    ] {
        fs::write(&image, &original)?;
        assert_eq!(
            Connection::open(&image)?.execute(
                &format!("UPDATE activity SET {corruption} WHERE kind='issue_directly_moved'"),
                [],
            )?,
            1
        );
        (manifest.bytes, manifest.sha256) = fingerprint(regular(&image)?)?;
        fs::write(&path, serde_json::to_vec(&manifest)?)?;
        for result in [verify(&f.bundle, &f.reference), f.restore()] {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("inconsistent direct issue move activity"),
                "{corruption}"
            );
        }
        assert!(!f.restored.exists());
    }
    Ok(())
}

#[test]
fn credential_and_grant_restore_validation_rejects_matching_checksum_forgery() -> Result<()> {
    use crate::integration_key::{Change, Operation};
    for active_key in [false, true] {
        let f = Fixture::new()?;
        {
            let mut store = crate::store::Store::open(
                &f.source,
                crate::auth::Keys::server(&"ab".repeat(32), "test-user")?,
                None,
            )?;
            store.change_integration_key(
                "test-user",
                "ci",
                Change {
                    expected: None,
                    operation: Operation::Register,
                },
            )?;
            if !active_key {
                let expected = store.integration_key("test-user", "ci")?.version;
                store.change_integration_key(
                    "test-user",
                    "ci",
                    Change {
                        expected: Some(expected),
                        operation: Operation::Revoke,
                    },
                )?;
            }
        }
        f.backup()?;
        let image = f.bundle.join(DATABASE);
        {
            let db = Connection::open(&image)?;
            if active_key {
                db.execute(
                    "UPDATE restore_control SET restore_id=? WHERE singleton=1",
                    [uuid::Uuid::new_v4().to_string()],
                )?;
            } else {
                db.execute(
                    "INSERT INTO activity(kind,actor) VALUES('external_project_granted','user')",
                    [],
                )?;
                db.execute(
                    "INSERT INTO external_project_grants(integration_id,generation,grant_id,sequence,key_audit_id,scope)
                     SELECT id,1,?,?,id,'all' FROM integration_key WHERE actor='ci'",
                    rusqlite::params![uuid::Uuid::new_v4().to_string(), db.last_insert_rowid()],
                )?;
            }
        }
        let (bytes, sha256) = fingerprint(regular(&image)?)?;
        let path = f.bundle.join(MANIFEST);
        let mut manifest: Manifest = serde_json::from_slice(&fs::read(&path)?)?;
        manifest.bytes = bytes;
        manifest.sha256 = sha256;
        fs::write(path, serde_json::to_vec(&manifest)?)?;
        let expected = if active_key {
            "invalid integration key state"
        } else {
            "no active integration credential"
        };
        for result in [verify(&f.bundle, &f.reference), f.restore()] {
            let actual = format!("{:#}", result.unwrap_err());
            assert!(
                actual.contains(expected),
                "expected {expected}; got {actual}"
            );
        }
        assert!(!f.restored.exists());
    }
    Ok(())
}

#[test]
fn issue_labels_restore_exact_names_and_reject_inconsistent_history() -> Result<()> {
    use crate::auth::Keys;
    use crate::issue_labels::{Change, Operation};
    use crate::store::Store;
    use shunt::protocol::CreateIssue;
    use uuid::Uuid;

    let root = tempfile::tempdir()?;
    let source = root.path().join("source.sqlite");
    let bundle = root.path().join("bundle");
    let restored = root.path().join("restored");
    let refused = root.path().join("refused");
    let reference = crate::store::schema_reference()?;
    let write = |store: &mut Store, issue: &str, base_version, operation, label: &str| {
        store.change_issue_label(
            "test-user",
            "default",
            issue,
            Ok(Change {
                base_version,
                operation,
                label: label.into(),
            }),
        )
    };
    let open = |path: &Path| Store::open(path, Keys::server(&"ab".repeat(32), "test-user")?, None);
    let issue = {
        let mut store = open(&source)?;
        let issue = store
            .create(
                "test-user",
                None,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: "label backup fixture".into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?
            .issue_id
            .to_string();
        write(&mut store, &issue, 1, Operation::Add, "temporary")?;
        write(&mut store, &issue, 2, Operation::Add, "É review")?;
        write(&mut store, &issue, 3, Operation::Remove, "temporary")?;
        issue
    };
    let report = backup(&source, &bundle, &reference)?;
    assert_eq!(verify(&bundle, &reference)?, report);
    assert!(restore(&bundle, &restored, &reference)?.restore.is_some());
    {
        let mut store = open(&restored.join(DATABASE))?;
        let labels = store.issue_labels("test-user", "default", &issue)?;
        assert_eq!(
            (labels.version, labels.labels),
            (4, vec!["É review".into()])
        );
        // The restore hold stops dispatch, not ordinary edits.
        assert!(write(&mut store, &issue, 4, Operation::Add, "on restored copy")?.1);
    }

    let image = bundle.join(DATABASE);
    let original = fs::read(&image)?;
    let manifest = bundle.join(MANIFEST);
    let mut metadata: Manifest = serde_json::from_slice(&fs::read(&manifest)?)?;
    for (corrupt, expected) in [
        (
            "UPDATE issue_labels SET label=' invalid'",
            "invalid issue label or add event",
        ),
        (
            "UPDATE issue_labels SET added_sequence=(SELECT sequence FROM activity WHERE kind='issue_labels_removed')",
            "invalid issue label or add event",
        ),
        (
            "DELETE FROM issue_labels",
            "inconsistent issue label event history",
        ),
        (
            "UPDATE activity SET actor='missing' WHERE kind='issue_labels_removed'",
            "inconsistent membership or runner consent history",
        ),
    ] {
        fs::write(&image, &original)?;
        assert_eq!(Connection::open(&image)?.execute(corrupt, [])?, 1);
        (metadata.bytes, metadata.sha256) = fingerprint(regular(&image)?)?;
        fs::write(&manifest, serde_json::to_vec(&metadata)?)?;
        for result in [
            verify(&bundle, &reference),
            restore(&bundle, &refused, &reference),
        ] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(expected), "{corrupt}: {error}");
        }
        assert!(!refused.exists());
    }
    Ok(())
}

// These archival fixtures model issue-specific attempts and historical claims
// directly. The production deployment no longer exposes standalone startup.
fn assert_invalid_archive_activity(
    root: &Path,
    source: &Path,
    reference: &Connection,
    cases: &[(&str, &str)],
) -> Result<()> {
    let source_bytes = fs::read(source)?;
    let bundle = root.join("bundle");
    let report = backup(source, &bundle, reference)?;
    assert_eq!(verify(&bundle, reference)?, report);
    assert!(
        restore(&bundle, &root.join("restored"), reference)?
            .restore
            .is_some()
    );
    let image = bundle.join(DATABASE);
    let original = fs::read(&image)?;
    let manifest_path = bundle.join(MANIFEST);
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    let destination = root.join("rejected");
    for &(sql, expected) in cases {
        fs::write(&image, &original)?;
        {
            let db = Connection::open(&image)?;
            assert_eq!(db.execute(sql, [])?, 1);
            let integrity: String = db.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
            assert_eq!(integrity, "ok");
            assert!(
                db.prepare("PRAGMA foreign_key_check")?
                    .query([])?
                    .next()?
                    .is_none()
            );
        }
        let changed = fs::read(&image)?;
        (manifest.bytes, manifest.sha256) = fingerprint(changed.as_slice())?;
        let manifest_bytes = serde_json::to_vec(&manifest)?;
        fs::write(&manifest_path, &manifest_bytes)?;
        for (verb, result) in [
            ("verify", verify(&bundle, reference)),
            ("restore", restore(&bundle, &destination, reference)),
        ] {
            let error = result.expect_err("corrupt archive must not pass");
            assert!(
                format!("{error:#}").contains(expected),
                "{verb} for {sql}: {error:#}"
            );
        }
        assert!(!destination.exists());
        assert_eq!(fs::read(&image)?, changed);
        assert_eq!(fs::read(&manifest_path)?, manifest_bytes);
    }
    assert_eq!(fs::read(source)?, source_bytes);
    Ok(())
}
#[test]
fn offline_commands_require_owner_activity_for_pending_attempt_receipts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let reference = crate::store::schema_reference()?;
    let mut db = Connection::open(&database)?;
    assert!(matches!(
        Backup::new(&reference, &mut db)?.step(-1)?,
        StepResult::Done
    ));
    let keys = crate::auth::Keys::server(&"ab".repeat(32), "test-user")?;
    crate::store::runner_registry::fixture(&db, &keys, "fixture runner")?;
    db.execute_batch(
        r#"INSERT INTO issues(number,id,task,version) VALUES(1,'resumed','resumed fixture',5),(2,'parked','parked fixture',3);
         INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery,
                          settlement_sequence,settlement_timestamp)
         VALUES('resumed-run','resumed',(SELECT id FROM runners),(SELECT seed_id FROM runners),'{"workflow_state":"implement"}',10,'cancelled_before_start',10,20),
               ('parked-run','parked',(SELECT id FROM runners),(SELECT seed_id FROM runners),'{"workflow_state":"implement"}',10,'cancelled_before_start',12,25);
         INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state)
         VALUES(10,20,'run_cancelled_before_start','user','resumed','resumed-run',3,'implement'),
               (11,19,'issue_resumed','user','resumed','resumed-run',5,'implement'),
               (12,25,'run_cancelled_before_start','user','parked','parked-run',3,'implement');
         INSERT INTO pending_cancellations(run_id,cancel_base_version,resume_base_version)
         VALUES('resumed-run',2,4),('parked-run',2,NULL);"#,
    )?;
    drop(db);
    const ERROR: &str = "inconsistent pending cancellation activity";
    assert_invalid_archive_activity(root.path(), &database, &reference, &[
        ("DELETE FROM activity WHERE sequence=11", ERROR),
        ("UPDATE activity SET issue_version=6 WHERE sequence=11", ERROR),
        ("UPDATE activity SET issue_id='parked' WHERE sequence=11", ERROR),
        ("UPDATE activity SET workflow_state='done' WHERE sequence=11", ERROR),
        ("UPDATE activity SET sequence=9 WHERE sequence=11", ERROR),
        ("INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state)
          SELECT 13,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state FROM activity WHERE sequence=11", ERROR),
        ("UPDATE activity SET actor='external:tracer' WHERE sequence=10", ERROR),
        ("UPDATE pending_cancellations SET cancel_base_version=1 WHERE run_id='parked-run'", ERROR),
        ("UPDATE pending_cancellations SET resume_base_version=3 WHERE run_id='parked-run'", ERROR),
        ("DELETE FROM pending_cancellations WHERE run_id='parked-run'", ERROR),
        ("DELETE FROM pending_cancellations WHERE run_id='resumed-run'", ERROR),
        ("INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state)
          SELECT 13,timestamp,kind,actor,'parked',run_id,issue_version,workflow_state FROM activity WHERE sequence=11", ERROR),
        ("INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state)
          SELECT 13,timestamp,kind,actor,issue_id,NULL,issue_version,workflow_state FROM activity WHERE sequence=11", ERROR),
    ])
}

#[test]
fn offline_commands_verify_claim_ownership_and_causal_issue() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let reference = crate::store::schema_reference()?;
    let mut db = Connection::open(&database)?;
    assert!(matches!(
        Backup::new(&reference, &mut db)?.step(-1)?,
        StepResult::Done
    ));
    let keys = crate::auth::Keys::server(&"ab".repeat(32), "test-user")?;
    crate::store::runner_registry::fixture(&db, &keys, "fixture runner")?;
    db.execute_batch(
        r#"INSERT INTO issues(number,id,task) VALUES(1,'claimed','fixture'),(2,'peer','related fixture'),(3,'handed','handed off');
         INSERT INTO issues(number,id,task,workflow_state) VALUES
               (4,'aaaaaaaa-0000-0000-0000-000000000001','former blocker alias','b27b9e16-41d0-486a-90cf-b0681f9a0056'),
               (5,'bbbbbbbb-0000-0000-0000-000000000002','former root now terminal','93bb59f3-2088-4d63-adb0-ffc27db7fc25');
         INSERT INTO issues(number,id,task,workflow_state,state_entry_version) VALUES(6,'child','proposal',NULL,NULL);
         INSERT INTO runs(id,agent_launch_request,agent_project,agent_workflow,agent_state,runner,seed_id,launch,
                          assignment_deadline,execution_id,owner_deadline,agent_activity_cutoff,
                          recovery,settlement_sequence,settlement_timestamp)
         SELECT fixture.id,fixture.request,p.id,d.workflow_id,d.initial,(SELECT id FROM runners),(SELECT seed_id FROM runners),
                json_object('repositories',json_array(),
                            'model','local-command','effort','fixed',
                            'harness','local-command','runner_name','fixture runner',
                            'workflow_revision',d.revision,'admitted_at',fixture.admitted_at),
                10,fixture.execution,fixture.owner_deadline,fixture.cutoff,
                fixture.recovery,fixture.sequence,fixture.settled_at
         FROM projects p JOIN workflow_definitions d ON d.workflow_id=p.default_workflow_id
         CROSS JOIN (
             SELECT 'agent' AS id,'first' AS request,10 AS admitted_at,'execution' AS execution,
                    20 AS owner_deadline,2 AS cutoff,'cancelled' AS recovery,21 AS sequence,30 AS settled_at
             UNION ALL SELECT 'other','second',NULL,NULL,NULL,NULL,'launch_timeout',22,40
         ) fixture;
         INSERT INTO activity(timestamp,kind,actor,run_id,project_id)
         SELECT 9,'agent_registered',runner,id,agent_project FROM runs ORDER BY id;
         INSERT INTO claims(id,run_id,issue_id,state_entry,observed_version,request_id,outcome)
         VALUES('c','agent','claimed',1,1,'claim','revoked'),
               ('prior','agent','peer',1,1,'earlier','expired'),
               ('h','agent','handed',1,1,'handoff','handed_off');
         UPDATE runs SET stop_pending=1 WHERE id='agent';
         INSERT INTO claim_handoffs(claim_id,base_version,blockers)
         VALUES('h',1,'[{"issue_id":"aaaaaaaa-0000-0000-0000-000000000001","canonical_issue_id":"bbbbbbbb-0000-0000-0000-000000000002"}]');
         INSERT INTO proposals(child,creator_run,request_id,initial_task,initial_links)
         VALUES('child','agent','proposal request','proposal',json_array(json_array(),json_array('claimed')));
         INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version)
         VALUES(11,10,'agent_started','agent',NULL,'agent',NULL,NULL,NULL),
               (12,11,'issue_claimed','agent','claimed','agent','c','implement',1),
               (13,12,'issue_claimed','agent','peer','agent','prior','implement',1),
               (14,13,'blocking_relations_added','agent','peer','agent','c','implement',1),
               (15,14,'blocking_relations_removed','agent','peer','agent','c','implement',1),
               (16,15,'claim_revoked','user','claimed','agent','c','implement',1),
               (17,16,'issue_claimed','agent','handed','agent','h','implement',1),
               (18,17,'claim_handoff_confirmed','agent','handed','agent','h','implement',2),
               (19,18,'issue_proposed','agent','child','agent',NULL,NULL,1),
               (21,30,'agent_cancelled','user',NULL,'agent',NULL,NULL,NULL),
               (22,40,'run_finished','server',NULL,'other',NULL,NULL,NULL);
         UPDATE runs SET agent_activity_cutoff=(SELECT coalesce(max(sequence),0) FROM activity WHERE sequence<11)
         WHERE id='agent';
         UPDATE issues SET version=2 WHERE id='claimed';
         INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version,run_id)
         SELECT 19,id,'blocking_relations_added',workflow_state,version,NULL FROM issues WHERE id='claimed';"#,
    )?;
    drop(db);
    const ERROR: &str = "inconsistent claim activity";
    const BLOCKERS: &str = "invalid claim handoff blockers";
    assert_invalid_archive_activity(
        root.path(),
        &database,
        &reference,
        &[
            ("UPDATE claims SET outcome=NULL WHERE id='prior'", ERROR),
            ("UPDATE activity SET run_id='other' WHERE sequence=14", ERROR),
            ("UPDATE activity SET run_id='other' WHERE sequence=16", ERROR),
            (
                "UPDATE activity SET issue_id='peer' WHERE sequence=16",
                ERROR,
            ),
            ("UPDATE activity SET claim_id=NULL WHERE sequence=12", ERROR),
            ("UPDATE claims SET outcome='expired' WHERE id='c'", ERROR),
            ("DELETE FROM claim_handoffs WHERE claim_id='h'", ERROR),
            ("UPDATE claim_handoffs SET base_version=2 WHERE claim_id='h'", ERROR),
            ("UPDATE claim_handoffs SET blockers='[]' WHERE claim_id='h'", BLOCKERS),
            ("UPDATE claim_handoffs SET blockers='{' WHERE claim_id='h'", BLOCKERS),
            (r#"UPDATE claim_handoffs SET blockers='[{"issue_id":123,"canonical_issue_id":"bbbbbbbb-0000-0000-0000-000000000002"}]' WHERE claim_id='h'"#, BLOCKERS),
            (r#"UPDATE claim_handoffs SET blockers='[{"issue_id":"aaaaaaaa-0000-0000-0000-000000000001","canonical_issue_id":"cccccccc-0000-0000-0000-000000000003"}]' WHERE claim_id='h'"#, BLOCKERS),
            (r#"UPDATE claim_handoffs SET blockers='[{"issue_id":"cccccccc-0000-0000-0000-000000000003","canonical_issue_id":"bbbbbbbb-0000-0000-0000-000000000002"}]' WHERE claim_id='h'"#, BLOCKERS),
            ("UPDATE claim_handoffs SET blockers=replace(blockers,'aaaaaaaa','AAAAAAAA') WHERE claim_id='h'", BLOCKERS),
            ("UPDATE claim_handoffs SET blockers='[' || trim(blockers,'[]') || ',' || trim(blockers,'[]') || ']' WHERE claim_id='h'", BLOCKERS),
            ("UPDATE claim_handoffs SET blockers=blockers || printf('%4096s','') WHERE claim_id='h'", BLOCKERS),
            ("DELETE FROM activity WHERE sequence=18", ERROR),
            ("UPDATE activity SET issue_id='peer' WHERE sequence=18", ERROR),
            ("UPDATE activity SET run_id='other' WHERE sequence=18", ERROR),
            ("INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version)
               SELECT 20,timestamp,kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version
               FROM activity WHERE sequence=18", ERROR),
            ("UPDATE proposals SET initial_links=json_array(json_array(),json_array()) WHERE child='child'", ERROR),
            ("UPDATE proposals SET initial_links=json_array(json_array(),json_array('peer')) WHERE child='child'", ERROR),
            ("UPDATE activity SET issue_version=2 WHERE sequence=19", ERROR),
            ("UPDATE activity_related SET issue_version=1 WHERE sequence=19", ERROR),
            ("UPDATE proposals SET initial_links=json_array(json_array('claimed'),json_array('claimed')) WHERE child='child'", ERROR),
            ("UPDATE activity_related SET issue_id='peer' WHERE sequence=19", ERROR),
            ("UPDATE activity_related SET run_id='other' WHERE sequence=19", ERROR),
            ("DELETE FROM activity_related WHERE sequence=19", ERROR),
            ("DELETE FROM proposals WHERE child='child'", ERROR),
            ("UPDATE activity SET kind='blocking_relations_added',issue_id='claimed' WHERE sequence=19", ERROR),
            ("UPDATE activity SET issue_id='peer' WHERE sequence=19", ERROR),
            ("UPDATE activity SET run_id='other' WHERE sequence=19", ERROR),
            ("UPDATE activity SET claim_id='prior' WHERE sequence=19", ERROR),
            ("UPDATE activity SET workflow_state='implement' WHERE sequence=19", ERROR),
            ("UPDATE proposals SET creator_run='other' WHERE child='child'", ERROR),
        ],
    )?;
    let restored = Connection::open(root.path().join("restored").join(DATABASE))?;
    let snapshot: String = restored.query_row(
        "SELECT blockers FROM claim_handoffs WHERE claim_id='h'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        snapshot,
        r#"[{"issue_id":"aaaaaaaa-0000-0000-0000-000000000001","canonical_issue_id":"bbbbbbbb-0000-0000-0000-000000000002"}]"#
    );
    let held: bool =
        restored.query_row("SELECT stop_pending FROM runs WHERE id='agent'", [], |r| {
            r.get(0)
        })?;
    assert!(held);
    Ok(())
}
