//! Offline maintenance for the single SQLite store. Callers supply an empty
//! reference database built from the current Store schema.
mod record_activity;

pub(crate) use record_activity::verify_persisted_runs;

use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use ring::digest::{Context as Digest, SHA256};
use rusqlite::{Connection, OpenFlags};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::Serialize;
use tempfile::TempDir;
#[cfg(test)]
use {
    rusqlite::backup::{Backup, StepResult},
    serde::Deserialize,
    std::io::Write,
};

#[cfg(test)]
const DATABASE: &str = "shunt.sqlite";
#[cfg(test)]
const MANIFEST: &str = "manifest.json";

#[cfg(test)]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    schema: u32,
    database: String,
    bytes: u64,
    sha256: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, ts_rs::TS)]
pub struct Report {
    pub schema: u32,
    pub live_claims: u64,
    pub stop_holds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub restore: Option<RestoreInfo>,
}

#[derive(Debug, PartialEq, Eq, Serialize, ts_rs::TS)]
pub struct RestoreInfo {
    pub restore_id: uuid::Uuid,
    pub snapshot_sha256: String,
    pub restored_sha256: String,
}

pub(crate) fn objects(db: &Connection) -> Result<Vec<(String, String, String)>> {
    Ok(db.prepare("SELECT type,name,sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn validate(db: &Connection, reference: &Connection) -> Result<Report> {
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
    crate::store::definitions::verify_project_references(db)?;
    crate::store::agent_routes::verify(db)?;
    crate::store::restore::identity(db)?;
    crate::store::runner_registry::verify(db)?;
    crate::store::runner_backoff::verify_local(db)?;
    crate::store::runner_activity::verify(db)?;
    verify_artifact_blobs(db)?;
    crate::store::artifacts::verify_types(db)?;
    crate::store::artifacts::verify_history(db)?;
    crate::store::folders::verify_manifests(db)?;
    crate::store::artifact_reaffirmations::verify(db)?;
    verify_configured_evidence(db)?;
    verify_direct_moves(db)?;
    verify_persisted_runs(db)?;
    crate::store::issue_labels::verify(db)?;
    crate::store::issue_parking::verify(db)?;
    record_activity::verify_artifact_publications(db)?;
    record_activity::verify_comments(db)?;
    record_activity::verify_pending_cancellations(db)?;
    record_activity::verify_context_and_journals(db)?;
    crate::store::project_maintenance::verify(db)?;
    crate::store::actor_activity::verify_provenance(db)?;
    crate::store::execution_access::verify(db)?;
    verify_workflow_publications(db)?;
    crate::store::project_pause::verify_default_workflow_history(db)?;
    crate::store::project_pause::verify_pickup_history(db)?;
    crate::store::project_archive::verify(db)?;
    crate::store::shared_runs::verify_registration_projects(db)?;
    crate::store::integration_keys::verify(db)?;
    let epoch: String = db.query_row(
        "SELECT routing_epoch FROM restore_control WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        epoch.is_empty()
            || shunt::context::parse_canonical_uuid(&epoch)
                .is_some_and(|id| id.get_version_num() == 4),
        "invalid routing restore epoch"
    );
    ensure!(
        crate::store::restore::identity(db)?.is_none_or(|hold| hold == epoch),
        "routing restore epoch does not match the dispatch hold"
    );
    crate::store::external_project_grants::verify(db)?;
    crate::store::issue_changes::verify(db)?;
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
    // Every revision has one publication. Only the initial revision may
    // come from the server. Revisions follow publication order, and the
    // last published revision is the current head.
    let complete: bool = db.query_row(
        "WITH history AS (
            SELECT a.sequence,a.actor,d.revision,h.revision AS head,
                   lag(a.sequence) OVER revisions AS predecessor,
                   row_number() OVER revisions AS position,
                   lead(d.revision) OVER revisions AS successor
            FROM workflow_definitions d
            JOIN workflow_heads h ON h.id=d.workflow_id
            LEFT JOIN activity a ON a.definition_revision=d.revision
                AND a.kind='workflow_definition_published'
            WINDOW revisions AS (PARTITION BY d.workflow_id ORDER BY d.revision)
         )
         SELECT NOT EXISTS (
             SELECT 1 FROM history WHERE sequence IS NULL
                 OR (position>1 AND predecessor>=sequence)
                 OR ((position=1 AND actor='server') OR EXISTS(
                       SELECT 1 FROM external_instance_config_audit m WHERE m.sequence=history.sequence
                   ) OR EXISTS(
                       SELECT 1 FROM instance_users u WHERE u.id=history.actor
                       AND (u.id='user' OR (u.grant_sequence<history.sequence
                            AND (u.revoke_sequence IS NULL OR u.revoke_sequence>history.sequence))))) IS NOT TRUE
                 OR (successor IS NULL AND head<>revision)
         )",
        [],
        |row| row.get(0),
    )?;
    ensure!(complete, "inconsistent workflow publication history");
    Ok(())
}

fn verify_configured_evidence(db: &Connection) -> anyhow::Result<()> {
    use crate::store::gates;

    const ERROR: &str = "inconsistent configured action evidence";
    let mut transitions = db.prepare(
        "SELECT a.sequence,a.issue_id,a.kind,a.issue_version,a.from_entry_version,
                edge.revision,edge.id,
                edge.destination IS a.workflow_state AND CASE
                    WHEN EXISTS(SELECT 1 FROM instance_users u WHERE u.id=a.actor
                      AND (u.id='user' OR (u.grant_sequence<a.sequence
                           AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence)))) THEN edge.user_action AND a.run_id IS NULL
                    WHEN a.run_id IS NULL THEN substr(a.actor,1,9)='external:' AND a.external_credential_id IS NOT NULL
                        AND (edge.actors_unrestricted OR EXISTS(
                            SELECT 1 FROM workflow_edge_external_actors allowed
                            WHERE (allowed.revision,allowed.edge_id,allowed.name)=(edge.revision,edge.id,substr(a.actor,10))))
                    ELSE edge.run AND a.actor=a.run_id END,
                i.version
         FROM activity a
         LEFT JOIN issues i ON i.id=a.issue_id
         LEFT JOIN workflow_edges edge
            ON (edge.revision,edge.source,edge.action)=(a.workflow_revision,a.from_state,a.action)
         WHERE EXISTS (SELECT 1 FROM workflow_edge_gates g
            WHERE (g.revision,g.edge_id)=(edge.revision,edge.id))
            OR EXISTS (SELECT 1 FROM transition_evidence e WHERE e.sequence=a.sequence)",
    )?;
    let mut pins = db.prepare(
        "SELECT position,issue,file_id,folder_id FROM transition_evidence
         WHERE sequence=? ORDER BY position",
    )?;
    let mut events = transitions.query([])?;
    while let Some(event) = events.next()? {
        let sequence: i64 = event.get(0)?;
        let issue: String = event.get::<_, Option<String>>(1)?.context(ERROR)?;
        let category: String = event.get(2)?;
        let version: i64 = event.get::<_, Option<i64>>(3)?.context(ERROR)?;
        let entry: i64 = event.get::<_, Option<i64>>(4)?.context(ERROR)?;
        let revision: u32 = event.get::<_, Option<u32>>(5)?.context(ERROR)?;
        let edge: String = event.get::<_, Option<String>>(6)?.context(ERROR)?;
        let authorized: Option<bool> = event.get(7)?;
        let issue_version: i64 = event.get::<_, Option<i64>>(8)?.context(ERROR)?;
        ensure!(
            category == "issue_transitioned"
                && authorized == Some(true)
                && entry > 0
                && version > entry
                && version <= issue_version,
            ERROR
        );
        let requirements = gates::requirements(db, revision, &edge).context(ERROR)?;
        // The event stores the resulting issue version. A publication belongs
        // to this snapshot iff its own resulting version is at most the base.
        let checks =
            gates::evaluate(db, &issue, entry, version - 1, requirements).context(ERROR)?;
        let mut stored = pins.query([sequence])?;
        for (position, check) in checks.iter().enumerate() {
            let (id, kind) = gates::pin(check).context(ERROR)?;
            let pin = stored.next()?.context(ERROR)?;
            let id = id.to_string();
            let (file, folder) = if kind.is_blob() {
                (Some(id), None)
            } else {
                (None, Some(id))
            };
            ensure!(
                pin.get::<_, usize>(0)? == position
                    && pin.get::<_, String>(1)? == issue
                    && pin.get::<_, Option<String>>(2)? == file
                    && pin.get::<_, Option<String>>(3)? == folder,
                ERROR
            );
        }
        ensure!(stored.next()?.is_none(), ERROR);
    }

    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS (
           SELECT 1 FROM activity a WHERE a.kind='issue_transitioned' AND substr(a.actor,1,9)<>'external:'
           AND (a.run_id IS NULL OR a.actor IN (SELECT id FROM instance_users))
           AND (a.run_id IS NOT NULL OR a.claim_id IS NOT NULL OR NOT EXISTS(SELECT 1 FROM instance_users u WHERE u.id=a.actor
                      AND (u.id='user' OR (u.grant_sequence<a.sequence
                           AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence)))) OR NOT EXISTS (
             SELECT 1 FROM workflow_edges e
             JOIN workflow_states source ON (source.revision,source.id)=(e.revision,e.source)
             JOIN workflow_states destination ON (destination.revision,destination.id)=(e.revision,e.destination)
             WHERE (e.revision,e.source,e.action,e.destination)=
                   (a.workflow_revision,a.from_state,a.action,a.workflow_state)
             AND e.user_action AND (source.kind='active'
               OR (source.kind IN ('backlog','terminal') AND destination.kind='active')))))",
        [], |r| r.get(0))?;
    ensure!(consistent, ERROR);
    Ok(())
}

fn verify_direct_moves(db: &Connection) -> Result<()> {
    let consistent: bool = db.query_row(
        &format!(
            "WITH lifetimes AS MATERIALIZED ({}),
             published AS MATERIALIZED (
               SELECT d.revision,d.workflow_id,a.sequence,h.retired_sequence,
                      lead(a.sequence) OVER (PARTITION BY d.workflow_id ORDER BY d.revision) AS next
               FROM workflow_definitions d JOIN activity a
                 ON a.kind='workflow_definition_published' AND a.definition_revision=d.revision
               JOIN workflow_heads h ON h.id=d.workflow_id
             )
             SELECT NOT EXISTS (
               SELECT 1 FROM activity a JOIN issues i ON i.id=a.issue_id
               LEFT JOIN direct_move_audit m ON m.sequence=a.sequence
               LEFT JOIN published psrc ON psrc.revision=m.source_revision
               LEFT JOIN published pdst ON pdst.revision=a.workflow_revision
               LEFT JOIN workflow_states source ON (source.revision,source.id)=(m.source_revision,a.from_state)
               LEFT JOIN workflow_states target ON (target.revision,target.id)=(a.workflow_revision,a.workflow_state)
               LEFT JOIN integration_key_history key ON key.credential_id=m.external_credential
               LEFT JOIN integration_key actor ON actor.id=key.integration_id
               LEFT JOIN external_project_grants grant_scope ON grant_scope.grant_id=m.external_grant
               LEFT JOIN member_credentials member ON member.locator=m.member_credential
               WHERE a.kind='issue_directly_moved' AND (
                   m.issue_id IS NOT a.issue_id
                   OR a.action IS NOT NULL OR a.route_actor IS NOT NULL
                   OR a.external_credential_id IS NOT NULL
                   OR a.run_id IS NOT NULL OR a.claim_id IS NOT NULL
                   OR (source.kind IN ('backlog','active','terminal')
                       AND target.kind IN ('backlog','active','terminal')) IS NOT TRUE
                   OR EXISTS (
                       SELECT 1 FROM activity_related related
                       WHERE related.sequence=a.sequence
                         AND (related.issue_id=a.issue_id OR CASE
                           WHEN source.kind='terminal' AND target.kind<>'terminal'
                             THEN related.kind IS NOT 'blocker_reopened' OR
                                  (related.run_id IS NOT NULL AND NOT EXISTS(
                                     SELECT 1 FROM runs reserved
                                     WHERE (reserved.id,reserved.issue_id,reserved.settlement_sequence)
                                          =(related.run_id,related.issue_id,a.sequence)
                                       AND reserved.recovery='blocked_before_start'
                                       AND reserved.execution_id IS NULL))
                           WHEN source.kind<>'terminal' AND target.kind='terminal'
                             THEN related.kind IS NOT 'blocker_completed' OR related.run_id IS NOT NULL
                           ELSE TRUE END))
                   OR psrc.sequence IS NULL OR pdst.sequence IS NULL
                   OR psrc.sequence>=a.sequence OR psrc.next<=a.sequence
                   OR pdst.sequence>=a.sequence OR pdst.next<=a.sequence
                   OR (psrc.workflow_id=pdst.workflow_id AND a.from_state=a.workflow_state)
                   OR psrc.retired_sequence<=a.sequence OR pdst.retired_sequence<=a.sequence
                   OR (a.from_entry_version,a.from_state,psrc.workflow_id) IS NOT (
                       SELECT entry.issue_version,entry.workflow_state,d.workflow_id
                       FROM activity entry JOIN workflow_definitions d
                         ON d.revision=entry.definition_revision
                       WHERE entry.issue_id=i.id AND entry.sequence<a.sequence
                         AND entry.kind IN ('issue_created','proposal_approved',
                                            'issue_transitioned','issue_directly_moved')
                       ORDER BY entry.issue_version DESC LIMIT 1)
                   OR (NOT EXISTS (
                       SELECT 1 FROM activity entry
                       WHERE entry.issue_id=i.id AND entry.sequence>a.sequence
                         AND entry.kind IN ('issue_created','proposal_approved',
                                            'issue_transitioned','issue_directly_moved'))
                       AND (a.issue_version,a.workflow_state,pdst.workflow_id) IS NOT
                           (i.state_entry_version,i.workflow_state,i.workflow_id))
                   OR a.from_entry_version IS NULL OR a.from_entry_version<1
                   OR a.issue_version IS NULL OR a.issue_version<=a.from_entry_version
                   OR a.issue_version>i.version
                   OR m.revoked_claim IS NOT (
                     SELECT c.id FROM claims c JOIN lifetimes l ON l.claim_id=c.id
                     WHERE c.issue_id=i.id AND c.state_entry=a.from_entry_version
                       AND l.opened<a.sequence AND (l.closed IS NULL OR l.closed>a.sequence)
                   )
                   OR (m.revoked_claim IS NOT NULL AND NOT EXISTS (
                     SELECT 1 FROM activity r JOIN claims c ON c.id=r.claim_id
                     WHERE c.id=m.revoked_claim AND c.outcome='revoked'
                       AND r.kind='claim_revoked' AND r.sequence=a.sequence+1
                       AND r.actor=a.actor AND r.issue_version=a.issue_version
                   ))
                   OR CASE WHEN m.external_credential IS NOT NULL THEN (
                       a.actor IS NOT ('external:'||actor.actor) OR actor.id IS NULL
                       OR key.sequence>=a.sequence
                       OR EXISTS (
                         SELECT 1 FROM integration_key_history newer
                         WHERE newer.integration_id=key.integration_id
                           AND newer.sequence>key.sequence AND newer.sequence<a.sequence)
                       OR grant_scope.integration_id IS NOT actor.id OR grant_scope.direct_move IS NOT 1
                       OR grant_scope.sequence>=a.sequence
                       OR EXISTS (
                         SELECT 1 FROM external_project_grants newer
                         WHERE newer.integration_id=actor.id AND newer.sequence>grant_scope.sequence
                           AND newer.sequence<a.sequence)
                       OR NOT (grant_scope.scope='all' OR EXISTS (
                         SELECT 1 FROM external_project_grant_members selected
                         WHERE selected.grant_id=grant_scope.grant_id AND selected.project_id=i.project_id))
                   ) WHEN m.member_credential IS NOT NULL THEN (
                       member.user_id IS NOT a.actor OR NOT EXISTS (
                         SELECT 1 FROM instance_users u WHERE u.id=a.actor AND u.grant_sequence<a.sequence
                           AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence))
                       OR (m.member_key_through<>0 AND NOT EXISTS (
                         SELECT 1 FROM member_key_events e WHERE e.sequence=m.member_key_through))
                       OR (NOT (member.name='default' AND member.generation=1) AND NOT EXISTS (
                         SELECT 1 FROM member_key_events e
                         WHERE e.target=member.locator AND e.kind IN ('add','rotate')
                           AND e.sequence<=m.member_key_through))
                       OR EXISTS (
                         SELECT 1 FROM member_key_events e
                         WHERE ((e.kind='revoke' AND e.target=member.locator)
                               OR (e.kind='rotate' AND e.previous=member.locator))
                           AND e.sequence<=m.member_key_through)
                   ) WHEN m.deployment_credential IS NOT NULL THEN (
                       NOT EXISTS(SELECT 1 FROM deployment_instance_binding)
                       OR (a.actor<>'user' AND NOT EXISTS (
                         SELECT 1 FROM instance_users u WHERE u.id=a.actor AND u.grant_sequence<a.sequence
                           AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence)))
                   ) ELSE a.actor IS NOT 'user'
                       OR EXISTS(SELECT 1 FROM deployment_instance_binding) END
               )
             ) AND NOT EXISTS (
               SELECT 1 FROM direct_move_audit m JOIN activity a USING(sequence)
               WHERE a.kind<>'issue_directly_moved'
             )",
            crate::store::agents::CLAIM_LIFETIMES
        ),
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent direct issue move activity");
    Ok(())
}

// Reject symlink components and parent traversal before opening maintenance paths.
pub(crate) fn path(input: &Path) -> Result<PathBuf> {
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

pub(crate) fn regular(p: &Path) -> Result<File> {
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
pub(crate) fn private_file(p: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(p)?)
}

pub(crate) fn readonly(p: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        p,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}
pub(crate) fn fingerprint(mut input: impl Read) -> Result<(u64, String)> {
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

pub(crate) fn stage(target: &Path) -> Result<TempDir> {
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

pub(crate) fn publish(staging: TempDir, target: &Path) -> Result<()> {
    File::open(staging.path())?.sync_all()?;
    let parent = File::open(target.parent().context("missing destination parent")?)?;
    renameat_with(CWD, staging.path(), CWD, target, RenameFlags::NOREPLACE)
        .context("publish without replacement")?;
    let _ = staging.keep();
    parent
        .sync_all()
        .context("destination published but parent sync failed; verify durability before use")
}

#[cfg(test)]
fn require_standalone(db: &Connection) -> Result<()> {
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM deployment_instance_binding)",
            [],
            |row| row.get::<_, bool>(0)
        )?,
        "registered instance requires whole-deployment maintenance"
    );
    Ok(())
}

#[cfg(test)]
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
    // Check the current schema first to distinguish an old standalone bundle.
    crate::store::require_current_schema(&db)?;
    require_standalone(&db)?;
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

#[cfg(test)]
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
    let db = readonly(dest)?;
    let report = validate(&db, reference)?;
    require_standalone(&db)?;
    ensure!(report.schema == m.schema, "manifest schema mismatch");
    output.sync_all()?;
    Ok(report)
}

#[cfg(test)]
pub fn verify(bundle: &Path, reference: &Connection) -> Result<Report> {
    let scratch = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    checked_copy(&path(bundle)?, &scratch.path().join(DATABASE), reference)
}
#[cfg(test)]
pub fn restore(bundle: &Path, target: &Path, reference: &Connection) -> Result<Report> {
    let bundle = path(bundle)?;
    let target = path(target)?;
    ensure!(
        !target.starts_with(&bundle),
        "restore destination overlaps bundle"
    );
    let staging = stage(&target)?;
    let image = staging.path().join(DATABASE);
    let report = checked_copy(&bundle, &image, reference)?;
    let report = prepare_restore(&image, reference, report)?;
    let mut destination_manifest = private_file(&staging.path().join("restore-manifest.json"))?;
    serde_json::to_writer(&mut destination_manifest, &report)?;
    destination_manifest.sync_all()?;
    publish(staging, &target)?;
    Ok(report)
}

pub(crate) fn prepare_restore(
    image: &Path,
    reference: &Connection,
    mut report: Report,
) -> Result<Report> {
    let (_, snapshot_sha256) = fingerprint(regular(image)?)?;
    let restore_id = uuid::Uuid::new_v4();
    {
        let mut db = Connection::open(image)?;
        db.pragma_update(None, "foreign_keys", true)?;
        let tx = db.transaction()?;
        crate::store::integration_keys::retire_for_restore(&tx)?;
        tx.execute("DELETE FROM runner_backoff", [])?;
        tx.execute(
            "DELETE FROM agent_routes WHERE outcome IN ('external_actor','any_actor')",
            [],
        )?;
        ensure!(
            tx.execute(
                "UPDATE restore_control SET restore_id=?1,routing_epoch=?1,runner_activity_epoch=?2 WHERE singleton=1",
                [restore_id.to_string(), restore_id.simple().to_string()]
            )? == 1,
            "missing restore control"
        );
        tx.commit()?;
    }
    let staged = readonly(image)?;
    ensure!(
        validate(&staged, reference)? == report
            && crate::store::restore::identity(&staged)? == Some(restore_id.to_string()),
        "staged restore validation failed"
    );
    drop(staged);
    let file = regular(image)?;
    file.sync_all()?;
    report.restore = Some(RestoreInfo {
        restore_id,
        snapshot_sha256,
        restored_sha256: fingerprint(file)?.1,
    });
    Ok(report)
}

#[cfg(test)]
#[path = "backup/tests.rs"]
mod tests;
