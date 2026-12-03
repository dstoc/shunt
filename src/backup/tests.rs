use super::*;
use std::os::unix::fs::symlink;

struct Fixture {
    root: TempDir,
    reference: Connection,
    source: PathBuf,
    bundle: PathBuf,
    restored: PathBuf,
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
        db.execute_batch("INSERT INTO issues(id,request_id,task) VALUES('i','q','fixture');
        INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline) VALUES('r','i','runner','fingerprint','{}',15);
        INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,execution_id,owner_deadline,recovery,stop_pending)
        VALUES('old','i','other','fingerprint','{}',10,'owner',20,'interrupted',1);
        INSERT INTO activity(timestamp,kind,actor,issue_id,run_id,workflow_state)
        VALUES(25,'run_finished','server','i','old','implement');
        UPDATE runs SET settlement_timestamp=25,settlement_sequence=last_insert_rowid() WHERE id='old';")?;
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
    Connection::open(&f.source)?.execute("UPDATE activity SET definition_revision=NULL", [])?;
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
fn workflow_publication_cannot_supply_related_issue_activity() -> Result<()> {
    let f = Fixture::new()?;
    Connection::open(&f.source)?.execute_batch(
        "INSERT INTO activity(kind,actor,definition_revision)
         VALUES('workflow_definition_published','user',2);
         INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
         VALUES(last_insert_rowid(),'i','blocking_relations_added','implement',1);",
    )?;
    assert!(f.backup().is_err());
    assert!(!f.bundle.exists());
    Ok(())
}

#[test]
fn backup_verification_rejects_existing_revisions_from_the_wrong_issue() -> Result<()> {
    for corruption in [
        "UPDATE activity SET definition_revision=13",
        "UPDATE activity SET workflow_revision=13",
        "UPDATE activity_related SET definition_revision=2",
    ] {
        let f = Fixture::new()?;
        Connection::open(&f.source)?.execute_batch(
            "BEGIN;
             INSERT INTO workflow_states VALUES(13,'implement','work');
             INSERT INTO workflow_heads VALUES('workflow-13',13);
             INSERT INTO workflow_definitions VALUES(13,'implement','workflow-13');
             INSERT INTO issues(id,task,workflow_id) VALUES('related','fixture','workflow-13');
             INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
             SELECT sequence,'related','blocker_completed','implement',1 FROM activity;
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
    db.execute_batch("DELETE FROM run_logs; DROP INDEX one_runner_slot")?;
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
