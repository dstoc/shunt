//! Install workflow identities and verify their immutable definitions.
use super::*;
use shunt::workflow::{Actor, Edge, EvidenceKind, EvidenceRequirement, StateKind};

pub(super) fn install(tx: &Transaction, definition: &Definition) -> anyhow::Result<()> {
    definition.validate()?;
    if let Some(existing) = read(tx, definition.revision)? {
        anyhow::ensure!(
            existing.initial == definition.initial
                && existing.states == definition.states
                && existing.actions.len() == definition.actions.len()
                && existing
                    .actions
                    .iter()
                    .all(|stored| definition.actions.iter().any(|requested| stored.id
                        == requested.id
                        && stored.from == requested.from
                        && stored.to == requested.to
                        && stored.evidence == requested.evidence
                        && stored.actors.len() == requested.actors.len()
                        && stored
                            .actors
                            .iter()
                            .all(|actor| requested.actors.contains(actor)))),
            "workflow revision already has a different definition"
        );
        return Ok(());
    }
    let workflow_id = format!("workflow-{}", definition.revision);
    tx.execute(
        "INSERT INTO workflow_heads(id,revision) VALUES(?,?)",
        params![workflow_id, definition.revision],
    )?;
    for (id, kind) in &definition.states {
        tx.execute(
            "INSERT INTO workflow_states VALUES(?,?,?)",
            params![definition.revision, id, kind.as_str()],
        )?;
    }
    tx.execute(
        "INSERT INTO workflow_definitions(revision,initial,workflow_id) VALUES(?,?,?)",
        params![definition.revision, definition.initial, workflow_id],
    )?;
    for edge in &definition.actions {
        let (kind, name) = edge.evidence.as_ref().map_or((None, None), |e| {
            (Some(e.kind.as_str()), Some(e.name.as_str()))
        });
        tx.execute(
            "INSERT INTO workflow_edges VALUES(?,?,?,?,?,?,?,?)",
            params![
                definition.revision,
                edge.from,
                edge.id,
                edge.to,
                edge.actors.contains(&Actor::Run),
                edge.actors.contains(&Actor::External),
                kind,
                name
            ],
        )?;
    }
    Ok(())
}

fn read(db: &Connection, revision: u32) -> anyhow::Result<Option<Definition>> {
    let Some(initial) = db
        .query_row(
            "SELECT initial FROM workflow_definitions WHERE revision=?",
            [revision],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut states = std::collections::BTreeMap::new();
    let mut select = db.prepare("SELECT id,kind FROM workflow_states WHERE revision=?")?;
    let mut rows = select.query([revision])?;
    while let Some(row) = rows.next()? {
        let kind = match row.get::<_, String>(1)?.as_str() {
            "external_wait" => StateKind::ExternalWait,
            "work" => StateKind::Work,
            "terminal" => StateKind::Terminal,
            _ => anyhow::bail!("invalid stored workflow state kind"),
        };
        states.insert(row.get(0)?, kind);
    }
    let mut actions = Vec::new();
    let mut select = db.prepare(
        "SELECT source,action,destination,run,external,evidence_kind,evidence_name
         FROM workflow_edges WHERE revision=?",
    )?;
    let mut rows = select.query([revision])?;
    while let Some(row) = rows.next()? {
        let mut actors = Vec::new();
        if row.get(3)? {
            actors.push(Actor::Run);
        }
        if row.get(4)? {
            actors.push(Actor::External);
        }
        let evidence = match row.get::<_, Option<String>>(5)?.as_deref() {
            Some("file") => Some(EvidenceRequirement {
                kind: EvidenceKind::File,
                name: row.get(6)?,
            }),
            Some("folder") => Some(EvidenceRequirement {
                kind: EvidenceKind::Folder,
                name: row.get(6)?,
            }),
            None => None,
            _ => anyhow::bail!("invalid stored workflow evidence kind"),
        };
        actions.push(Edge {
            from: row.get(0)?,
            id: row.get(1)?,
            to: row.get(2)?,
            actors,
            evidence,
        });
    }
    Ok(Some(Definition {
        revision,
        initial,
        states,
        actions,
    }))
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let revisions = db
        .prepare(
            "SELECT revision FROM workflow_states UNION SELECT revision FROM workflow_definitions",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<u32>>>()?;
    anyhow::ensure!(
        revisions.contains(&WORKFLOW_REVISION),
        "missing starter workflow"
    );
    for revision in revisions {
        read(db, revision)?
            .ok_or_else(|| anyhow::anyhow!("missing workflow definition"))?
            .validate()?;
    }
    Ok(())
}

pub(crate) fn verify_pinned_references(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM issues i LEFT JOIN workflow_definitions d ON d.revision=i.workflow_revision
             WHERE d.revision IS NULL
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "missing pinned workflow definition");
    anyhow::ensure!(
        db.prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_none(),
        "invalid reference in pinned workflows"
    );
    Ok(())
}

pub(crate) fn verify_heads(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_heads WHERE id='default')
         AND NOT EXISTS(
             SELECT 1 FROM workflow_heads h
             LEFT JOIN workflow_definitions d ON (d.workflow_id,d.revision)=(h.id,h.revision)
             WHERE d.revision IS NULL
         )
         AND NOT EXISTS(
             SELECT 1 FROM issues i
             LEFT JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
             WHERE i.workflow_state IS NOT NULL AND s.id IS NULL
         ) AND NOT EXISTS(
             SELECT 1 FROM proposals p JOIN issues i ON i.id=p.child
             LEFT JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,p.requested_state)
             WHERE p.decision IS NULL AND s.id IS NULL
         ) AND NOT EXISTS(
             SELECT 1 FROM prompt_versions p WHERE p.workflow_id IS NOT NULL AND NOT EXISTS(
                 SELECT 1 FROM workflow_definitions d JOIN workflow_states s ON s.revision=d.revision
                 WHERE d.workflow_id=p.workflow_id AND s.id=p.state
             )
         ) AND NOT EXISTS(
             SELECT 1 FROM journal_entries j WHERE NOT EXISTS(
                 SELECT 1 FROM workflow_definitions d JOIN workflow_states s ON s.revision=d.revision
                 WHERE d.workflow_id=j.workflow_id AND s.id=j.state
             )
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "missing workflow head or scoped state");
    Ok(())
}

/// An empty database still needs the built-in revision. Partial definitions
/// would otherwise pass foreign-key checks until their missing state is used.
pub(crate) fn verify_legacy(db: &Connection) -> anyhow::Result<()> {
    let valid:bool = db.query_row("SELECT
        (SELECT count(*) FROM workflow_states WHERE revision=2)=2
        AND EXISTS(SELECT 1 FROM workflow_states WHERE revision=2 AND id='implement' AND kind='work')
        AND EXISTS(SELECT 1 FROM workflow_states WHERE revision=2 AND id='done' AND kind='terminal')
        AND NOT EXISTS(SELECT revision FROM workflow_states WHERE revision>2 GROUP BY revision HAVING count(*)<>3)",
        [], |r|r.get(0))?;
    anyhow::ensure!(valid, "incomplete workflow definition");
    Ok(())
}
