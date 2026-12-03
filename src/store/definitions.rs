//! Install workflow identities and verify their immutable definitions.
use super::*;
use shunt::workflow::{
    Actor, DefinitionInput, Edge, EvidenceKind, EvidenceRequirement, NamedDefinition, StateKind,
    valid_id,
};

pub(super) fn install(tx: &Transaction, definition: &Definition) -> anyhow::Result<()> {
    definition.validate()?;
    let revision = definition.revision;
    let workflow_id = if revision == WORKFLOW_REVISION {
        "default".into()
    } else {
        format!("workflow-{revision}")
    };
    let installed_id: Option<String> = tx
        .query_row(
            "SELECT workflow_id FROM workflow_definitions WHERE revision=?",
            [revision],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(installed_id) = installed_id {
        anyhow::ensure!(
            installed_id == workflow_id,
            "workflow revision belongs to a different workflow"
        );
        let existing = read(tx, revision)?.ok_or(rusqlite::Error::InvalidQuery)?;
        anyhow::ensure!(
            same_definition(&existing, definition),
            "workflow revision already has a different definition"
        );
        return Ok(());
    }
    insert_workflow(tx, &workflow_id, definition)?;
    Ok(())
}

fn same_definition(left: &Definition, right: &Definition) -> bool {
    left.initial == right.initial
        && left.states == right.states
        && left.actions.len() == right.actions.len()
        && left.actions.iter().all(|stored| {
            right.actions.iter().any(|requested| {
                stored.id == requested.id
                    && stored.from == requested.from
                    && stored.to == requested.to
                    && stored.evidence == requested.evidence
                    && stored.actors.len() == requested.actors.len()
                    && stored
                        .actors
                        .iter()
                        .all(|actor| requested.actors.contains(actor))
            })
        })
}

fn insert_workflow(tx: &Transaction, workflow_id: &str, definition: &Definition) -> Result<()> {
    tx.execute(
        "INSERT INTO workflow_heads(id,revision) VALUES(?,?)",
        params![workflow_id, definition.revision],
    )?;
    insert_definition(tx, workflow_id, definition)
}

fn insert_definition(tx: &Transaction, workflow_id: &str, definition: &Definition) -> Result<()> {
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

fn read(db: &Connection, revision: u32) -> Result<Option<Definition>> {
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
            _ => return Err(rusqlite::Error::InvalidQuery.into()),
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
            _ => return Err(rusqlite::Error::InvalidQuery.into()),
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

fn head(db: &Connection, workflow_id: &str) -> Result<Option<u32>> {
    Ok(db
        .query_row(
            "SELECT revision FROM workflow_heads WHERE id=?",
            [workflow_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn next_revision(db: &Connection) -> Result<u32> {
    // The starter revision anchors the search. Stop at the first occupied
    // revision whose successor is free, using the revision primary key.
    db.query_row(
        "SELECT occupied.revision+1 FROM workflow_definitions occupied
         WHERE occupied.revision>=?1 AND occupied.revision<?2
           AND NOT EXISTS(
               SELECT 1 FROM workflow_definitions next WHERE next.revision=occupied.revision+1
           )
         ORDER BY occupied.revision LIMIT 1",
        params![WORKFLOW_REVISION, u32::MAX],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Conflict("workflow revision exhausted"))
}

fn record_publication(tx: &Transaction<'_>, revision: u32) -> Result<()> {
    tx.execute(
        "INSERT INTO activity(kind,actor,definition_revision) VALUES('workflow_definition_published','user',?)",
        [revision],
    )?;
    Ok(())
}

impl Store {
    pub fn owner_definition(&self, key: &str, workflow_id: String) -> Result<NamedDefinition> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let revision = head(&self.db, &workflow_id)?.ok_or(Error::Missing)?;
        let definition = read(&self.db, revision)?.ok_or(rusqlite::Error::InvalidQuery)?;
        Ok(NamedDefinition {
            workflow_id,
            definition,
        })
    }

    pub fn create_definition(
        &mut self,
        key: &str,
        workflow_id: String,
        input: DefinitionInput,
    ) -> Result<NamedDefinition> {
        let tx = self.db.transaction()?;
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        if !valid_id(&workflow_id)
            || workflow_id.strip_prefix("workflow-").is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
            })
        {
            return Err(Error::Invalid("invalid or reserved workflow ID"));
        }
        if head(&tx, &workflow_id)?.is_some() {
            // The earliest revision is the create receipt only if the owner API
            // published it. Startup definitions have no owner create receipt.
            let original: Option<u32> = tx.query_row(
                "SELECT a.definition_revision FROM activity a WHERE a.kind='workflow_definition_published'
                 AND a.definition_revision=(SELECT min(revision) FROM workflow_definitions WHERE workflow_id=?)",
                [&workflow_id], |row| row.get(0),
            ).optional()?;
            if let Some(revision) = original {
                let existing = read(&tx, revision)?.ok_or(rusqlite::Error::InvalidQuery)?;
                let requested = input.at_revision(revision);
                requested
                    .validate()
                    .map_err(|_| Error::Invalid("invalid workflow definition"))?;
                if same_definition(&existing, &requested) {
                    return Ok(NamedDefinition {
                        workflow_id,
                        definition: existing,
                    });
                }
            }
            return Err(Error::Conflict("workflow ID already exists"));
        }
        let definition = input.at_revision(next_revision(&tx)?);
        definition
            .validate()
            .map_err(|_| Error::Invalid("invalid workflow definition"))?;
        insert_workflow(&tx, &workflow_id, &definition)?;
        record_publication(&tx, definition.revision)?;
        let definition = read(&tx, definition.revision)?.ok_or(rusqlite::Error::InvalidQuery)?;
        tx.commit()?;
        Ok(NamedDefinition {
            workflow_id,
            definition,
        })
    }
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
