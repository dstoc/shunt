//! Resolve named, visit-scoped artifact metadata without loading artifact bytes.
use std::collections::{BTreeMap, HashMap};

use shunt::artifact_gate::{
    CurrentArtifactVersion, GateCheck, GateStatus, evaluate_artifact_gates,
};
use shunt::workflow_graph::{ArtifactKind, ArtifactRequirement, MAX_REQUIREMENTS};

use super::*;

pub(crate) fn requirements(
    db: &Connection,
    revision: u32,
    edge: &str,
) -> Result<Vec<ArtifactRequirement>> {
    let mut query = db.prepare(
        "SELECT position,name,kind,content_type_prefix FROM workflow_edge_gates WHERE revision=? AND edge_id=? ORDER BY position",
    )?;
    let mut rows = query.query(params![revision, edge])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        if row.get::<_, usize>(0)? != items.len() || items.len() >= MAX_REQUIREMENTS {
            return Err(Error::InvalidActivity);
        }
        let kind = match row.get::<_, Option<String>>(2)?.as_deref() {
            None => None,
            Some(kind) => Some(ArtifactKind::from_name(kind).ok_or(Error::InvalidActivity)?),
        };
        items.push(ArtifactRequirement {
            name: row.get(1)?,
            kind,
            content_type_prefix: row.get(3)?,
        });
    }
    Ok(items)
}

pub(crate) fn evaluate(
    db: &Connection,
    issue: &str,
    entry: i64,
    observed_version: i64,
    gates: Vec<ArtifactRequirement>,
) -> Result<Vec<GateCheck>> {
    if gates.is_empty() {
        return Ok(Vec::new());
    }
    let mut publications = HashMap::with_capacity(gates.len());
    for gate in &gates {
        let Some(publication) = current_publication(db, issue, &gate.name, observed_version)?
        else {
            continue;
        };
        publications.insert(gate.name.as_str(), publication);
    }
    let current = publications
        .iter()
        .map(|(&name, publication)| {
            (
                name,
                CurrentArtifactVersion {
                    version_id: publication.id,
                    state_entry_version: publication.entry.filter(|_| publication.base >= entry),
                    kind: publication.kind,
                    content_type: publication.content_type.as_deref(),
                },
            )
        })
        .collect();
    let statuses = evaluate_artifact_gates(&gates, entry, &current);
    let kinds: Vec<_> = gates
        .iter()
        .map(|gate| current.get(gate.name.as_str()).map(|v| v.kind))
        .collect();
    Ok(gates
        .into_iter()
        .zip(statuses)
        .zip(kinds)
        .map(|((requirement, status), current_kind)| GateCheck {
            requirement,
            status,
            current_kind,
        })
        .collect())
}

#[derive(PartialEq, Eq)]
pub(super) struct Publication {
    pub id: Uuid,
    pub entry: Option<i64>,
    pub kind: ArtifactKind,
    pub base: i64,
    pub content_type: Option<String>,
}

pub(super) fn current_publication(
    db: &Connection,
    issue: &str,
    name: &str,
    observed_version: i64,
) -> Result<Option<Publication>> {
    // One indexed seek per kind and exact name. Both publishers advance the
    // issue version, so a publication belongs to the snapshot iff base < observed.
    let mut query = db.prepare_cached(
        "SELECT id,state_entry_version,kind,base_version,content_type FROM artifact_versions
         WHERE issue=?1 AND name=?2 AND base_version<?3
         UNION ALL
         SELECT id,state_entry_version,'folder',base_version,NULL FROM artifact_folders
         WHERE issue=?1 AND name=?2 AND base_version<?3
         ORDER BY base_version DESC LIMIT 2",
    )?;
    let mut rows = query.query(params![issue, name, observed_version])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let base = row.get::<_, i64>(3)?;
    let publication = Publication {
        id: parse_id(&row.get::<_, String>(0)?)?,
        entry: row.get(1)?,
        kind: ArtifactKind::from_name(&row.get::<_, String>(2)?).ok_or(Error::InvalidActivity)?,
        base,
        content_type: row.get(4)?,
    };
    if rows.next()?.map(|row| row.get(3)).transpose()? == Some(base) {
        return Err(Error::InvalidActivity);
    }
    Ok(Some(publication))
}

pub(super) fn preflight(db: &Connection, issue: &str, view: &mut WorkflowView) -> Result<()> {
    let Some(entry) = view.entry.as_ref() else {
        return Ok(());
    };
    let mut query = db.prepare(
        "SELECT e.action,e.id FROM workflow_edges e
         WHERE e.revision=? AND e.source=? AND EXISTS (
             SELECT 1 FROM workflow_edge_gates g WHERE (g.revision,g.edge_id)=(e.revision,e.id)
         ) ORDER BY e.action",
    )?;
    let mut rows = query.query(params![view.workflow_revision, entry.state.as_str()])?;
    let mut checks = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let action: String = row.get(0)?;
        if !view.available_actions.contains(&action) {
            continue;
        }
        let edge: String = row.get(1)?;
        let required = requirements(db, view.workflow_revision, &edge)?;
        checks.insert(
            action,
            evaluate(db, issue, entry.entry_version, view.version, required)?,
        );
    }
    view.artifact_gates = checks;
    Ok(())
}

pub(crate) fn pin(check: &GateCheck) -> Option<(Uuid, ArtifactKind)> {
    match (check.status, check.current_kind) {
        (GateStatus::Satisfied { version_id }, Some(kind)) => Some((version_id, kind)),
        _ => None,
    }
}

/// Resolve PR pins from the current entry and its authorized preflight.
pub(super) fn preflight_pull_requests(
    tx: &Transaction<'_>,
    issue: &str,
    view: &WorkflowView,
) -> Result<Vec<PullRequestEvidence>> {
    // Deduplicate pins shared by several actions. Keep the aggregate read
    // bounded even if a definition requires many individually valid links.
    let mut pins: std::collections::BTreeSet<_> = view
        .artifact_gates
        .values()
        .flatten()
        .filter_map(|gate| match pin(gate)? {
            (id, ArtifactKind::PullRequest) => Some(id),
            _ => None,
        })
        .collect();
    if let Some(entry) = view.entry.as_ref() {
        let mut query = tx.prepare_cached(
            "SELECT v.id,v.name
             FROM activity a INDEXED BY artifact_visit_history
             JOIN transition_evidence e ON e.sequence=a.sequence AND e.issue=a.issue_id
             JOIN artifact_versions v ON v.id=e.file_id AND v.issue=e.issue AND v.kind='pull_request'
             WHERE a.issue_id=?1 AND a.issue_version=?2 AND a.workflow_state=?3
               AND a.kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
               AND a.kind='issue_transitioned'",
        )?;
        let mut rows = query.query(params![issue, entry.entry_version, entry.state.as_str()])?;
        // An incoming gate can identify the PR to check even when the
        // outgoing gate requires a different artifact (such as a CI result).
        while let Some(row) = rows.next()? {
            let id = parse_id(&row.get::<_, String>(0)?)?;
            let name = row.get::<_, String>(1)?;
            if current_publication(tx, issue, &name, view.version)?.is_some_and(|p| p.id == id) {
                pins.insert(id);
            }
        }
    }
    if pins.is_empty() {
        return Ok(Vec::new());
    }
    let mut remaining = crate::artifacts::LIMIT * MAX_REQUIREMENTS;
    let mut query = tx.prepare_cached(
        "SELECT content FROM artifact_versions v JOIN artifact_blobs b USING(sha256)
         WHERE v.issue=?1 AND v.id=?2 AND v.kind='pull_request'",
    )?;
    pins.into_iter()
        .map(|id| {
            let mut rows = query.query(params![issue, id.to_string()])?;
            let row = rows.next()?.ok_or(Error::InvalidActivity)?;
            let content = row.get_ref(0)?.as_blob().map_err(rusqlite::Error::from)?;
            remaining = remaining.checked_sub(content.len()).ok_or(Error::Conflict(
                "pull request evidence exceeds preflight limit",
            ))?;
            crate::artifacts::validate_payload(ArtifactKind::PullRequest, content)
                .map_err(|_| Error::InvalidActivity)?;
            let url = std::str::from_utf8(content)
                .map_err(|_| Error::InvalidActivity)?
                .to_owned();
            Ok(PullRequestEvidence {
                version_id: id,
                url,
            })
        })
        .collect()
}
