//! Offline maintenance for the single SQLite store. Callers supply an empty
//! reference database built from the current Store schema.
mod record_activity;

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use ring::digest::{Context as Digest, SHA256};
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

const DATABASE: &str = "shunt.sqlite";
const MANIFEST: &str = "manifest.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    schema: u32,
    database: String,
    bytes: u64,
    sha256: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub live_claims: u64,
    pub stop_holds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreInfo>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct RestoreInfo {
    pub restore_id: uuid::Uuid,
    pub snapshot_sha256: String,
    pub restored_sha256: String,
}

fn objects(db: &Connection) -> Result<Vec<(String, String, String)>> {
    Ok(db.prepare("SELECT type,name,sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn validate(db: &Connection, reference: &Connection) -> Result<Report> {
    let schema: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let expected: u32 = reference.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        schema == expected && objects(db)? == objects(reference)?,
        "unrecognized Shunt schema"
    );
    let integrity: Vec<String> = db
        .prepare("PRAGMA integrity_check")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    ensure!(integrity == ["ok"], "SQLite integrity check failed");
    ensure!(
        db.prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_none(),
        "unresolved database references"
    );
    ensure!(
        db.query_row(
            "SELECT count(*) FROM recovery_clock WHERE singleton=1",
            [],
            |r| r.get::<_, u64>(0)
        )? == 1,
        "missing recovery clock"
    );
    ensure!(
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM routing_policy WHERE singleton=1)",
            [],
            |r| r.get::<_, bool>(0)
        )?,
        "missing routing policy"
    );
    crate::store::definitions::verify(db)?;
    crate::store::definitions::verify_heads(db)?;
    crate::store::project_pause::verify(db)?;
    crate::store::restore::identity(db)?;
    verify_artifact_blobs(db)?;
    crate::store::folders::verify_manifests(db)?;
    verify_configured_evidence(db)?;
    verify_direct_moves(db)?;
    record_activity::verify_settlements(db)?;
    record_activity::verify_claims(db)?;
    record_activity::verify_comments(db)?;
    record_activity::verify_pending_cancellations(db)?;
    record_activity::verify_context_and_journals(db)?;
    crate::store::actor_activity::verify_provenance(db)?;
    verify_workflow_publications(db)?;
    Ok(Report {
        restore: None,
        schema,
        live_claims: db.query_row(
            "SELECT (SELECT count(*) FROM runs WHERE issue_id IS NOT NULL AND finish IS NULL AND recovery IS NULL)
                  + (SELECT count(*) FROM claims WHERE outcome IS NULL)",
            [],
            |r| r.get(0),
        )?,
        stop_holds: db.query_row("SELECT count(*) FROM runs WHERE stop_pending=1", [], |r| {
            r.get(0)
        })?,
    })
}

fn verify_workflow_publications(db: &Connection) -> Result<()> {
    // Startup installs only the first revision of a workflow. Owner edits
    // allocate a higher revision and record its publication in the same write.
    let complete: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM workflow_definitions d
            LEFT JOIN activity a ON a.definition_revision=d.revision
                AND a.kind='workflow_definition_published'
            WHERE (a.sequence IS NOT NULL) <>
                (d.revision > (SELECT min(first.revision) FROM workflow_definitions first
                               WHERE first.workflow_id=d.workflow_id))
         )",
        [],
        |row| row.get(0),
    )?;
    ensure!(complete, "inconsistent workflow publication history");
    Ok(())
}

fn verify_configured_evidence(db: &Connection) -> anyhow::Result<()> {
    // Publications advance the issue by one from their base version. The
    // transition advanced it once more, so its observed version is the cutoff.
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
           SELECT 1 FROM activity a
           LEFT JOIN workflow_edges edge ON (edge.revision,edge.source,edge.action)=(a.workflow_revision,a.from_state,a.action)
           LEFT JOIN transition_evidence e USING(sequence)
           LEFT JOIN artifact_versions f ON f.id=e.file_id LEFT JOIN artifact_folders d ON d.id=e.folder_id
           WHERE (edge.evidence_kind IS NOT NULL OR e.sequence IS NOT NULL) AND
             (a.kind<>'issue_transitioned' OR edge.evidence_kind IS NULL OR e.issue IS NOT a.issue_id
              OR edge.destination IS NOT a.workflow_state
              OR CASE WHEN a.actor='user' THEN (NOT edge.user_action OR a.run_id IS NOT NULL)
                      WHEN a.run_id IS NULL THEN (NOT edge.external OR a.actor IS NOT 'external:tracer')
                      ELSE (NOT edge.run OR a.actor IS NOT a.run_id) END
              OR edge.evidence_kind IS NOT (CASE WHEN f.id IS NOT NULL THEN 'file' ELSE 'folder' END)
              OR coalesce(f.issue,d.issue) IS NOT a.issue_id OR coalesce(f.name,d.name) IS NOT edge.evidence_name
              OR a.from_entry_version IS NULL OR a.issue_version IS NULL
              OR coalesce(f.state_entry_version,d.state_entry_version) IS NOT a.from_entry_version
              OR coalesce(f.base_version,d.base_version)<a.from_entry_version
              OR coalesce(f.base_version,d.base_version)>=a.issue_version-1
              OR EXISTS (
                  SELECT 1 FROM artifact_versions newer
                  WHERE (newer.issue,newer.name)=(a.issue_id,edge.evidence_name)
                  AND newer.base_version>=coalesce(f.base_version,d.base_version)
                  AND newer.base_version<a.issue_version-1 AND newer.id IS NOT e.file_id)
              OR EXISTS (
                  SELECT 1 FROM artifact_folders newer
                  WHERE (newer.issue,newer.name)=(a.issue_id,edge.evidence_name)
                  AND newer.base_version>=coalesce(f.base_version,d.base_version)
                  AND newer.base_version<a.issue_version-1 AND newer.id IS NOT e.folder_id)))
         AND NOT EXISTS (
           SELECT 1 FROM activity a WHERE a.kind='issue_transitioned' AND a.actor='user'
           AND (a.run_id IS NOT NULL OR a.claim_id IS NOT NULL OR NOT EXISTS (
             SELECT 1 FROM workflow_edges e
             JOIN workflow_states source ON (source.revision,source.id)=(e.revision,e.source)
             JOIN workflow_states destination ON (destination.revision,destination.id)=(e.revision,e.destination)
             WHERE (e.revision,e.source,e.action,e.destination)=
                   (a.workflow_revision,a.from_state,a.action,a.workflow_state)
             AND e.user_action AND source.kind IN ('backlog','terminal') AND destination.kind='active')))",
        [], |r| r.get(0))?;
    ensure!(consistent, "inconsistent configured action evidence");
    Ok(())
}

fn verify_direct_moves(db: &Connection) -> Result<()> {
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS (
           SELECT 1 FROM activity a JOIN issues i ON i.id=a.issue_id
           LEFT JOIN workflow_states source ON (source.revision,source.id)=(a.workflow_revision,a.from_state)
           LEFT JOIN workflow_states target ON (target.revision,target.id)=(a.workflow_revision,a.workflow_state)
           WHERE a.kind='issue_directly_moved' AND (
               a.actor IS NOT 'user' OR a.action IS NOT NULL
               OR a.route_actor IS NOT NULL
               OR a.run_id IS NOT NULL OR a.claim_id IS NOT NULL
               OR source.kind IS NOT 'active' OR target.kind IS NOT 'active'
               OR a.from_state IS a.workflow_state
               OR a.from_entry_version IS NULL OR a.from_entry_version<1
               OR a.issue_version IS NULL OR a.issue_version<=a.from_entry_version
               OR a.issue_version>i.version
           )
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent direct issue move activity");
    Ok(())
}

// Reject symlink components and parent traversal before opening maintenance paths.
fn path(input: &Path) -> Result<PathBuf> {
    ensure!(!input.as_os_str().is_empty(), "empty maintenance path");
    let mut result = std::env::current_dir()?;
    for part in input.components() {
        match part {
            Component::RootDir => result = PathBuf::from("/"),
            Component::CurDir => (),
            Component::Normal(name) => {
                result.push(name);
                match result.symlink_metadata() {
                    Ok(m) => ensure!(!m.file_type().is_symlink(), "symlink in maintenance path"),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
            _ => anyhow::bail!("invalid maintenance path"),
        }
    }
    Ok(result)
}

fn regular(p: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(
            rustix::fs::OFlags::NOFOLLOW.bits() as i32 | rustix::fs::OFlags::NONBLOCK.bits() as i32,
        )
        .open(p)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1,
        "expected an unaliased regular file"
    );
    Ok(f)
}
fn private_file(p: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(p)?)
}

fn readonly(p: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        p,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}
fn fingerprint(mut input: impl Read) -> Result<(u64, String)> {
    let mut digest = Digest::new(&SHA256);
    let mut bytes = 0;
    let mut buffer = [0; 65536];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
        bytes += n as u64;
    }
    Ok((bytes, hex::encode(digest.finish())))
}

// Iterate once per distinct digest. SQLite foreign_key_check above verifies every version reference.
fn verify_artifact_blobs(db: &Connection) -> Result<()> {
    let mut stmt = db.prepare("SELECT rowid,hex(sha256) FROM artifact_blobs")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let expected: String = row.get(1)?;
        let content = db.blob_open("main", "artifact_blobs", "content", row.get(0)?, true)?;
        ensure!(
            content.len() <= crate::artifacts::LIMIT,
            "artifact exceeds 64 KiB"
        );
        let (_, actual) = fingerprint(content)?;
        ensure!(
            actual.eq_ignore_ascii_case(&expected),
            "artifact SHA-256 mismatch"
        );
    }
    Ok(())
}

fn stage(target: &Path) -> Result<TempDir> {
    match target.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Ok(_) => anyhow::bail!("destination exists"),
        Err(e) => return Err(e.into()),
    }
    Ok(tempfile::Builder::new()
        .prefix(".shunt-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(target.parent().context("missing destination parent")?)?)
}

fn publish(staging: TempDir, target: &Path) -> Result<()> {
    File::open(staging.path())?.sync_all()?;
    let parent = File::open(target.parent().context("missing destination parent")?)?;
    renameat_with(CWD, staging.path(), CWD, target, RenameFlags::NOREPLACE)
        .context("publish without replacement")?;
    let _ = staging.keep();
    parent
        .sync_all()
        .context("destination published but parent sync failed; verify durability before use")
}

pub fn backup(source: &Path, target: &Path, reference: &Connection) -> Result<Report> {
    let source = path(source)?;
    let target = path(target)?;
    let _source_file = regular(&source)?;
    // The current server uses an exclusive rollback-journal connection. Require
    // a clean offline source so maintenance never triggers journal recovery.
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sibling = source.clone().into_os_string();
        sibling.push(suffix);
        ensure!(
            target.as_os_str() != sibling,
            "destination aliases a database sidecar"
        );
        match fs::symlink_metadata(sibling) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Ok(_) => anyhow::bail!("database sidecar present; cleanly stop the source"),
            Err(e) => return Err(e.into()),
        }
    }
    let db = readonly(&source)?;
    db.busy_timeout(std::time::Duration::ZERO)?;
    db.execute_batch("BEGIN")?;
    let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    ensure!(
        mode == "delete",
        "expected an offline rollback-journal database"
    );
    let staging = stage(&target)?;
    let image = staging.path().join(DATABASE);
    private_file(&image)?;
    {
        let mut dest = Connection::open(&image)?;
        ensure!(
            matches!(Backup::new(&db, &mut dest)?.step(-1)?, StepResult::Done),
            "SQLite backup did not complete"
        );
    }
    let report = validate(&readonly(&image)?, reference)?;
    let file = regular(&image)?;
    file.sync_all()?;
    let (bytes, sha256) = fingerprint(file)?;
    let manifest = Manifest {
        format: 1,
        schema: report.schema,
        database: DATABASE.to_owned(),
        bytes,
        sha256,
    };
    let mut output = private_file(&staging.path().join(MANIFEST))?;
    serde_json::to_writer(&mut output, &manifest)?;
    output.sync_all()?;
    publish(staging, &target)?;
    Ok(report)
}

fn checked_copy(bundle: &Path, dest: &Path, reference: &Connection) -> Result<Report> {
    let names: Vec<_> = fs::read_dir(bundle)?
        .take(3)
        .map(|e| e.map(|e| e.file_name()))
        .collect::<std::io::Result<_>>()?;
    ensure!(
        names.len() == 2 && names.iter().all(|n| n == DATABASE || n == MANIFEST),
        "unexpected bundle contents"
    );
    let mut json = Vec::new();
    regular(&bundle.join(MANIFEST))?
        .take(4097)
        .read_to_end(&mut json)?;
    ensure!(json.len() <= 4096, "oversized manifest");
    let m: Manifest = serde_json::from_slice(&json)?;
    ensure!(
        m.format == 1 && m.database == DATABASE,
        "unknown backup format or database path"
    );
    let input = regular(&bundle.join(DATABASE))?;
    ensure!(input.metadata()?.len() == m.bytes, "database size mismatch");
    let mut output = private_file(dest)?;
    std::io::copy(&mut input.take(m.bytes.saturating_add(1)), &mut output)?;
    output.flush()?;
    ensure!(
        fingerprint(regular(dest)?)? == (m.bytes, m.sha256),
        "database fingerprint mismatch"
    );
    let report = validate(&readonly(dest)?, reference)?;
    ensure!(report.schema == m.schema, "manifest schema mismatch");
    output.sync_all()?;
    Ok(report)
}

pub fn verify(bundle: &Path, reference: &Connection) -> Result<Report> {
    let scratch = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    checked_copy(&path(bundle)?, &scratch.path().join(DATABASE), reference)
}
pub fn restore(bundle: &Path, target: &Path, reference: &Connection) -> Result<Report> {
    let bundle = path(bundle)?;
    let target = path(target)?;
    ensure!(
        !target.starts_with(&bundle),
        "restore destination overlaps bundle"
    );
    let staging = stage(&target)?;
    let image = staging.path().join(DATABASE);
    let mut report = checked_copy(&bundle, &image, reference)?;
    let (_, snapshot_sha256) = fingerprint(regular(&image)?)?;
    let restore_id = uuid::Uuid::new_v4();
    {
        let mut db = Connection::open(&image)?;
        db.pragma_update(None, "foreign_keys", true)?;
        let tx = db.transaction()?;
        ensure!(
            tx.execute(
                "UPDATE restore_control SET restore_id=? WHERE singleton=1",
                [restore_id.to_string()]
            )? == 1,
            "missing restore control"
        );
        tx.commit()?;
    }
    let staged = readonly(&image)?;
    ensure!(
        validate(&staged, reference)? == report
            && crate::store::restore::identity(&staged)? == Some(restore_id.to_string()),
        "staged restore validation failed"
    );
    drop(staged);
    let file = regular(&image)?;
    file.sync_all()?;
    report.restore = Some(RestoreInfo {
        restore_id,
        snapshot_sha256,
        restored_sha256: fingerprint(file)?.1,
    });
    let mut destination_manifest = private_file(&staging.path().join("restore-manifest.json"))?;
    serde_json::to_writer(&mut destination_manifest, &report)?;
    destination_manifest.sync_all()?;
    publish(staging, &target)?;
    Ok(report)
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Snapshot a stopped database into a new private bundle directory.
    Create { database: PathBuf, bundle: PathBuf },
    /// Verify a bundle against a supported snapshot schema.
    Verify { bundle: PathBuf },
    /// Restore a verified database into a new directory without starting Shunt.
    Restore {
        bundle: PathBuf,
        destination: PathBuf,
    },
}

impl Command {
    pub fn run(self) -> Result<()> {
        let reference = crate::store::schema_reference()?;
        let report = match self {
            Self::Create { database, bundle } => backup(&database, &bundle, &reference)?,
            Self::Verify { bundle } => verify(&bundle, &reference)?,
            Self::Restore {
                bundle,
                destination,
            } => restore(&bundle, &destination, &reference)?,
        };
        println!("{}", serde_json::to_string(&report)?);
        Ok(())
    }
}

#[cfg(test)]
#[path = "backup/tests.rs"]
mod tests;
