//! Persist the shared workflow graph in the instance workflow tables.
use super::*;
use shunt::workflow_graph::{
    ActionActor, State, StateCategory, Transition, WorkflowDefinitionExt,
    validate_instance_definitions,
};

pub(super) const STARTER_WORKFLOW: Uuid = uuid::uuid!("66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d");
const STATE_OWNERSHIP: &str = "state ID belongs to another workflow";
const STATE_CATEGORY: &str = "state ID must retain its historical category";
const TRANSITION_OWNERSHIP: &str = "transition ID belongs to another workflow";

pub(super) fn starter() -> WorkflowDefinition {
    let implement =
        Uuid::parse_str(WorkflowStateId::IMPLEMENT.as_str()).expect("starter state UUID");
    let done = Uuid::parse_str(WorkflowStateId::DONE.as_str()).expect("starter state UUID");
    WorkflowDefinition {
        id: STARTER_WORKFLOW,
        name: "Starter".into(),
        description: None,
        revision: WORKFLOW_REVISION,
        initial_state_id: implement,
        states: vec![
            State {
                id: implement,
                name: "Implement".into(),
                position: 0,
                category: StateCategory::Active,
            },
            State {
                id: done,
                name: "Done".into(),
                position: 1,
                category: StateCategory::Terminal,
            },
        ],
        transitions: vec![Transition {
            id: uuid::uuid!("a1e1313e-c85b-4361-8fcb-19e4978b86f1"),
            action: "complete".into(),
            source_state_id: implement,
            destination_state_id: done,
            actors: None,
            requirements: vec![],
        }],
    }
}

fn category_name(category: StateCategory) -> &'static str {
    match category {
        StateCategory::Backlog => "backlog",
        StateCategory::Active => "active",
        StateCategory::Terminal => "terminal",
    }
}

fn same_graph(mut left: WorkflowDefinition, mut right: WorkflowDefinition) -> bool {
    for graph in [&mut left, &mut right] {
        graph.states.sort_by_key(|state| state.id);
        graph.transitions.sort_by_key(|edge| edge.id);
        for edge in &mut graph.transitions {
            if let Some(actors) = &mut edge.actors {
                actors.sort_by(|left, right| actor_order(left).cmp(&actor_order(right)));
            }
        }
    }
    left == right
}

fn actor_order(actor: &ActionActor) -> (u8, &str) {
    match actor {
        ActionActor::User => (0, ""),
        ActionActor::Agent => (1, ""),
        ActionActor::External { name } => (2, name),
    }
}

pub(super) fn install(tx: &Transaction<'_>, definition: &WorkflowDefinition) -> anyhow::Result<()> {
    definition.validate()?;
    if let Some(existing) = read(tx, definition.revision)? {
        anyhow::ensure!(
            same_graph(existing, definition.clone()),
            "workflow revision already has a different definition"
        );
        return Ok(());
    }
    let id = definition.id.to_string();
    anyhow::ensure!(
        !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workflow_heads WHERE id=?)",
            [&id],
            |row| row.get::<_, bool>(0)
        )?,
        "startup installation cannot edit an existing workflow"
    );
    insert_workflow(tx, definition, "server")?;
    Ok(())
}

fn insert_workflow(
    tx: &Transaction<'_>,
    definition: &WorkflowDefinition,
    actor: &str,
) -> Result<()> {
    validate_install(tx, definition)?;
    tx.execute(
        "INSERT INTO workflow_heads(id,revision) VALUES(?,?)",
        params![definition.id.to_string(), definition.revision],
    )?;
    write_revision(tx, definition)?;
    publish(tx, definition.revision, actor)
}

fn write_revision(tx: &Transaction<'_>, definition: &WorkflowDefinition) -> Result<()> {
    insert_revision(tx, definition).map_err(|error| match error.downcast::<rusqlite::Error>() {
        Ok(database) => Error::Database(database),
        Err(_) => Error::Invalid("unsupported workflow action, actor, or artifact gate"),
    })
}

fn publish(tx: &Transaction<'_>, revision: u32, actor: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO activity(kind,actor,definition_revision) VALUES('workflow_definition_published',?,?)",
        params![actor, revision],
    )?;
    Ok(())
}

// Find the first free revision above the supplied floor without scanning gaps.
fn next_revision(db: &Connection, floor: u32) -> Result<u32> {
    db.query_row(
        "SELECT d.revision+1 FROM workflow_definitions d
         WHERE d.revision>=? AND d.revision<4294967295
         AND NOT EXISTS(SELECT 1 FROM workflow_definitions next WHERE next.revision=d.revision+1)
         ORDER BY d.revision LIMIT 1",
        [floor],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Conflict("workflow revisions exhausted"))
}

fn validate_install(tx: &Transaction<'_>, definition: &WorkflowDefinition) -> Result<()> {
    let mut definitions = latest_definitions(tx).map_err(|_| Error::InvalidActivity)?;
    definitions.retain(|workflow| workflow.id != definition.id);
    definitions.push(definition.clone());
    validate_instance_definitions(&definitions)
        .map_err(|_| Error::Invalid("workflow conflicts with another current definition"))?;
    validate_state_history(tx, definition)?;
    if !owns_transitions(tx, definition)? {
        return Err(Error::Invalid(TRANSITION_OWNERSHIP));
    }
    Ok(())
}

fn check_response_bound(definition: &mut WorkflowDefinition) -> Result<()> {
    // Reserve space for the revision width of future reads and edits.
    definition.revision = u32::MAX;
    if serde_json::to_vec(definition)?.len() > shunt::workflow_graph::MAX_WORKFLOW_EDIT_BYTES {
        return Err(Error::Invalid(
            "canonical workflow definition exceeds the editor byte limit",
        ));
    }
    Ok(())
}

fn insert_revision(tx: &Transaction<'_>, definition: &WorkflowDefinition) -> anyhow::Result<()> {
    let id = definition.id.to_string();
    for state in &definition.states {
        tx.execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position) VALUES(?,?,?,?,?)",
            params![
                definition.revision,
                state.id.to_string(),
                category_name(state.category),
                state.name,
                state.position
            ],
        )?;
    }
    tx.execute(
        "INSERT INTO workflow_definitions(revision,initial,workflow_id,name,description) VALUES(?,?,?,?,?)",
        params![definition.revision,definition.initial_state_id.to_string(),id,definition.name,definition.description],
    )?;
    for edge in &definition.transitions {
        // The transition transport addresses actions by slug.
        anyhow::ensure!(
            shunt::workflow::valid_id(&edge.action),
            "unsupported startup action name"
        );
        let mut run = edge.actors.is_none();
        let mut external = run;
        let mut user = run;
        for actor in edge.actors.iter().flatten() {
            match actor {
                ActionActor::User => user = true,
                ActionActor::Agent => run = true,
                ActionActor::External { .. } => external = true,
            }
        }
        let edge_id = edge.id.to_string();
        tx.execute(
            "INSERT INTO workflow_edges(revision,source,action,destination,id,actors_unrestricted,
                                        run,external,user_action)
             VALUES(?,?,?,?,?,?,?,?,?)",
            params![
                definition.revision,
                edge.source_state_id.to_string(),
                edge.action,
                edge.destination_state_id.to_string(),
                edge_id,
                edge.actors.is_none(),
                run,
                external,
                user
            ],
        )?;
        for actor in edge.actors.iter().flatten() {
            if let ActionActor::External { name } = actor {
                tx.execute(
                    "INSERT INTO workflow_edge_external_actors(revision,edge_id,name) VALUES(?,?,?)",
                    params![definition.revision, edge_id, name],
                )?;
            }
        }
        for (position, gate) in edge.requirements.iter().enumerate() {
            tx.execute(
                "INSERT INTO workflow_edge_gates(revision,edge_id,position,name,kind,content_type_prefix)
                 VALUES(?,?,?,?,?,?)",
                params![definition.revision, edge_id, position, gate.name,
                    gate.kind.map(|kind| kind.as_str()), gate.content_type_prefix],
            )?;
        }
    }
    Ok(())
}

fn validate_state_history(tx: &Transaction<'_>, definition: &WorkflowDefinition) -> Result<()> {
    let workflow = definition.id.to_string();
    // Verification establishes a single owner and category across all revisions.
    let mut history = tx.prepare(
        "SELECT d.workflow_id,s.kind FROM workflow_states s
         JOIN workflow_definitions d USING(revision)
         WHERE s.id=? ORDER BY s.revision LIMIT 1",
    )?;
    for state in &definition.states {
        let previous: Option<(String, String)> = history
            .query_row([state.id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let Some((owner, category)) = previous {
            if owner != workflow {
                return Err(Error::Invalid(STATE_OWNERSHIP));
            }
            if category != category_name(state.category) {
                return Err(Error::Invalid(STATE_CATEGORY));
            }
        }
    }
    Ok(())
}

fn owns_transitions(
    tx: &Transaction<'_>,
    definition: &WorkflowDefinition,
) -> rusqlite::Result<bool> {
    let workflow = definition.id.to_string();
    let mut owner = tx.prepare(
        "SELECT d.workflow_id FROM workflow_edges e
         JOIN workflow_definitions d USING(revision)
         WHERE e.id=? ORDER BY e.revision LIMIT 1",
    )?;
    for edge in &definition.transitions {
        let previous: Option<String> = owner
            .query_row([edge.id.to_string()], |row| row.get(0))
            .optional()?;
        if previous.is_some_and(|id| id != workflow) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Store {
    pub(crate) fn owner_workflows(
        &self,
        key: &str,
        after: Option<Uuid>,
    ) -> Result<shunt::workflow_graph::WorkflowPage> {
        use shunt::workflow_graph::{WorkflowPage, WorkflowSummary};
        const PAGE_LIMIT: usize = 32;
        use instance_configuration::{Authorization, Permission};
        let tx = self.db.unchecked_transaction()?;
        Authorization::check(&tx, &self.keys, key, Permission::ReadWorkflows)?;
        let mut stmt = tx.prepare(
            "SELECT h.id,d.name,h.revision FROM active_workflow_heads h
             JOIN workflow_definitions d ON d.revision=h.revision
             WHERE h.id>?1 ORDER BY h.id LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![
            after.map(|id| id.to_string()).unwrap_or_default(),
            PAGE_LIMIT + 1
        ])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            items.push(WorkflowSummary {
                id: parse_id(&row.get::<_, String>(0)?)?,
                name: row.get(1)?,
                revision: row.get(2)?,
            });
        }
        let next_after = if items.len() > PAGE_LIMIT {
            items.pop();
            items.last().map(|item| item.id)
        } else {
            None
        };
        Ok(WorkflowPage { items, next_after })
    }

    pub(crate) fn owner_workflow(
        &self,
        key: &str,
        id: Uuid,
        revision: Option<u32>,
    ) -> Result<WorkflowDefinition> {
        use instance_configuration::{Authorization, Permission};
        let tx = self.db.unchecked_transaction()?;
        Authorization::check(&tx, &self.keys, key, Permission::ReadWorkflows)?;
        let revision = match revision {
            Some(revision) => revision,
            None => workflow_head(&tx, id)?,
        };
        read(&tx, revision)
            .map_err(|_| Error::InvalidActivity)?
            .filter(|definition| definition.id == id)
            .ok_or(Error::MissingWorkflow)
    }

    pub(crate) fn create_workflow(
        &mut self,
        key: &str,
        bytes: &[u8],
    ) -> Result<WorkflowDefinition> {
        use instance_configuration::{Authorization, Permission};
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let actor = Authorization::check(&tx, &self.keys, key, Permission::ManageWorkflows)?;
        let mut definition: WorkflowDefinition = serde_json::from_slice(bytes)
            .map_err(|_| Error::Invalid("invalid workflow definition"))?;
        if definition.revision != 0 {
            return Err(Error::Invalid("omit the revision when creating a workflow"));
        }
        check_response_bound(&mut definition)?;
        definition
            .validate()
            .map_err(|_| Error::Invalid("invalid workflow definition"))?;
        let original: Option<u32> = tx.query_row(
            "SELECT min(revision) FROM workflow_definitions WHERE workflow_id=?",
            [definition.id.to_string()],
            |row| row.get(0),
        )?;
        if let Some(revision) = original {
            let existing = read(&tx, revision)
                .map_err(|_| Error::InvalidActivity)?
                .ok_or(Error::InvalidActivity)?;
            definition.revision = revision;
            if same_graph(existing.clone(), definition) {
                return Ok(existing);
            }
            return Err(Error::Conflict(
                "workflow ID already used for a different definition",
            ));
        }
        restore::allow_work(&tx)?;
        definition.revision = next_revision(&tx, WORKFLOW_REVISION)?;
        insert_workflow(&tx, &definition, actor.actor())?;
        actor.record(&tx, tx.last_insert_rowid(), None)?;
        let published = read(&tx, definition.revision)
            .map_err(|_| Error::InvalidActivity)?
            .ok_or(Error::InvalidActivity)?;
        tx.commit()?;
        Ok(published)
    }

    pub(crate) fn retire_workflow(&mut self, key: &str, id: Uuid, observed: u32) -> Result<()> {
        use instance_configuration::{Authorization, Permission};
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let actor = Authorization::check(&tx, &self.keys, key, Permission::ManageWorkflows)?;
        restore::allow_work(&tx)?;
        let revision = workflow_head(&tx, id)?;
        if revision != observed {
            return Err(Error::Conflict(
                "stale workflow revision. Read the workflow again",
            ));
        }
        let workflow = id.to_string();
        let live: Option<(String, String)> = tx
            .query_row(
                &format!(
                    "SELECT 'project default',id FROM projects WHERE default_workflow_id=?1
                UNION ALL SELECT 'issue',id FROM issues WHERE workflow_id=?1
                UNION ALL SELECT kind,reference FROM ({LIVE_STATE_REFERENCES}) refs
                WHERE refs.workflow_id=?1 OR (refs.workflow_id IS NULL AND refs.state IN (
                    SELECT id FROM workflow_states WHERE revision=?2
                )) LIMIT 1"
                ),
                params![workflow, revision],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((kind, reference)) = live {
            if actor.delegated() {
                return Err(Error::Conflict("workflow is still in use"));
            }
            return Err(Error::WorkflowInUse {
                workflow: id,
                kind,
                reference,
            });
        }
        if let Some(scope) = self
            .connections
            .values()
            .filter_map(RunnerConnection::declaration)
            .filter_map(|d| d.enabled_agents())
            .flatten()
            .find(|scope| scope.workflow == workflow)
        {
            if actor.delegated() {
                return Err(Error::Conflict("workflow is still in use"));
            }
            return Err(Error::WorkflowInUse {
                workflow: id,
                kind: "runner declaration for project".into(),
                reference: scope.project_id.clone(),
            });
        }
        tx.execute(
            "INSERT INTO activity(kind,actor,definition_revision) VALUES('workflow_definition_retired',?,?)",
            params![actor.actor(),revision],
        )?;
        let retired = tx.last_insert_rowid();
        actor.record(&tx, retired, None)?;
        tx.execute(
            "UPDATE workflow_heads SET retired_sequence=? WHERE id=?",
            params![retired, workflow],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn edit_workflow(
        &mut self,
        key: &str,
        id: Uuid,
        bytes: &[u8],
    ) -> Result<WorkflowDefinition> {
        use instance_configuration::{Authorization, Permission};
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let actor = Authorization::check(&tx, &self.keys, key, Permission::ManageWorkflows)?;
        let mut definition: WorkflowDefinition = serde_json::from_slice(bytes)
            .map_err(|_| Error::Invalid("invalid workflow definition"))?;
        definition
            .validate()
            .map_err(|_| Error::Invalid("invalid workflow definition"))?;
        if definition.id != id {
            return Err(Error::Invalid(
                "workflow ID does not match the request path",
            ));
        }
        restore::allow_work(&tx)?;
        let base = workflow_head(&tx, id)?;
        if definition.revision != base {
            return Err(Error::Conflict(
                "stale workflow revision. Read the workflow again",
            ));
        }
        let current = read(&tx, base)
            .map_err(|_| Error::InvalidActivity)?
            .ok_or(Error::InvalidActivity)?;
        if definition.initial_state_id != current.initial_state_id {
            return Err(Error::Invalid("edits must preserve the initial state"));
        }
        let mut removed = current
            .states
            .iter()
            .filter(|old| !definition.states.iter().any(|state| state.id == old.id));
        if let Some(state) = removed.next() {
            if removed.next().is_some() {
                return Err(Error::Invalid("remove at most one state per edit"));
            }
            require_unused_state(&tx, self.connections.values(), id, state.id).map_err(
                |error| match error {
                    Error::WorkflowStateInUse { .. } if actor.delegated() => {
                        Error::Conflict("workflow state is still in use")
                    }
                    error => error,
                },
            )?;
        }
        validate_install(&tx, &definition)?;
        check_response_bound(&mut definition)?;
        definition.revision = next_revision(&tx, base)?;
        write_revision(&tx, &definition)?;
        let changed = tx.execute(
            "UPDATE workflow_heads SET revision=? WHERE id=? AND revision=?",
            params![definition.revision, id.to_string(), base],
        )?;
        if changed != 1 {
            return Err(Error::Conflict(
                "stale workflow revision. Read the workflow again",
            ));
        }
        publish(&tx, definition.revision, actor.actor())?;
        actor.record(&tx, tx.last_insert_rowid(), None)?;
        let published = read(&tx, definition.revision)
            .map_err(|_| Error::InvalidActivity)?
            .ok_or(Error::InvalidActivity)?;
        tx.commit()?;
        Ok(published)
    }
}

// NULL workflow IDs mark scopes addressed by an instance-wide state UUID.
const LIVE_STATE_REFERENCES: &str = "
    SELECT i.workflow_id,i.workflow_state AS state,'issue' AS kind,i.id AS reference
    FROM issues i WHERE i.workflow_state IS NOT NULL

    UNION ALL
    SELECT r.agent_workflow,r.agent_state,'unsettled run',r.id
    FROM runs r WHERE r.issue_id IS NULL AND r.finish IS NULL AND r.recovery IS NULL
    UNION ALL
    SELECT i.workflow_id,json_extract(r.launch,'$.workflow_state'),'unsettled run',r.id
    FROM runs r JOIN issues i ON i.id=r.issue_id WHERE r.finish IS NULL AND r.recovery IS NULL
    UNION ALL
    SELECT NULL,v.state_id,'context item',v.item_id FROM context_item_versions v
    WHERE v.state_id IS NOT NULL AND v.payload IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM context_item_versions newer
        WHERE newer.item_id=v.item_id AND newer.revision>v.revision)
    UNION ALL
    SELECT v.workflow_id,v.state,'prompt',v.item FROM prompt_versions v
    WHERE v.state IS NOT NULL AND v.body IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM prompt_versions newer WHERE newer.item=v.item AND newer.revision>v.revision)
    UNION ALL
    SELECT NULL,j.state_id,'journal in project',j.project_id FROM journals j
    UNION ALL
    SELECT j.workflow_id,j.state,'legacy journal for workflow',j.workflow_id FROM journal_entries j
";

fn require_unused_state<'a>(
    tx: &Transaction<'_>,
    runners: impl Iterator<Item = &'a RunnerConnection>,
    workflow: Uuid,
    state: Uuid,
) -> Result<()> {
    let workflow = workflow.to_string();
    let id = state.to_string();
    let reference: Option<(String, String)> = tx
        .query_row(
            &format!(
                "SELECT kind,reference FROM ({LIVE_STATE_REFERENCES}) AS refs
                      WHERE state=?2 AND (workflow_id=?1 OR workflow_id IS NULL) LIMIT 1"
            ),
            params![workflow, id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((kind, reference)) = reference {
        return Err(Error::WorkflowStateInUse {
            state,
            kind,
            reference,
        });
    }
    if let Some(scope) = runners
        .filter_map(RunnerConnection::declaration)
        .filter_map(|d| d.enabled_agents())
        .flatten()
        .find(|scope| scope.workflow == workflow && scope.state == id)
    {
        return Err(Error::WorkflowStateInUse {
            state,
            kind: "runner declaration for project".into(),
            reference: scope.project_id.clone(),
        });
    }
    Ok(())
}

pub(super) fn workflow_head(db: &Connection, id: Uuid) -> Result<u32> {
    db.query_row(
        "SELECT revision FROM active_workflow_heads WHERE id=?",
        [id.to_string()],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::MissingWorkflow)
}

/// UUIDs are never interpreted as names, even if the ID does not exist.
pub(super) fn selector_name(selector: &str) -> Result<Option<&str>> {
    if Uuid::parse_str(selector).is_ok() {
        return Ok(None);
    }
    if !shunt::workflow::valid_artifact_name(selector) || selector.trim() != selector {
        return Err(Error::Invalid(
            "expected a UUID or exact workflow/state name",
        ));
    }
    Ok(Some(selector))
}

pub(super) fn ambiguous_workflow(mut candidates: Vec<Uuid>) -> Error {
    candidates.sort_unstable();
    candidates.dedup();
    candidates.truncate(shunt_api::issues::WORKFLOW_CANDIDATE_LIMIT);
    Error::AmbiguousWorkflow(candidates)
}

/// Call only after authorizing access to the instance workflow catalog.
pub(super) fn resolve_workflow_selector(db: &Connection, selector: &str) -> Result<Uuid> {
    let Some(name) = selector_name(selector)? else {
        return parse_id(selector);
    };
    let mut statement = db.prepare(
        "SELECT h.id FROM active_workflow_heads h
         JOIN workflow_definitions d ON d.revision=h.revision
         WHERE d.name=?1 COLLATE BINARY ORDER BY h.id LIMIT ?2",
    )?;
    let candidates = statement
        .query_map(
            params![name, shunt_api::issues::WORKFLOW_CANDIDATE_LIMIT],
            |row| row.get::<_, String>(0),
        )?
        .map(|candidate| parse_id(&candidate?))
        .collect::<Result<Vec<_>>>()?;
    match candidates.as_slice() {
        [] => Err(Error::MissingWorkflow),
        [id] => Ok(*id),
        _ => Err(ambiguous_workflow(candidates)),
    }
}

pub(super) fn resolve_state_selector(
    db: &Connection,
    workflow: &str,
    selector: &str,
) -> Result<String> {
    let Some(name) = selector_name(selector)? else {
        return Ok(parse_id(selector)?.to_string());
    };
    let mut statement = db.prepare(
        "SELECT s.id FROM active_workflow_heads h
         JOIN workflow_states s ON s.revision=h.revision
         WHERE h.id=?1 AND s.name=?2 COLLATE BINARY LIMIT 2",
    )?;
    let mut rows = statement.query(params![workflow, name])?;
    let id = rows
        .next()?
        .ok_or(Error::Conflict("workflow has no state with that name"))?
        .get(0)?;
    if rows.next()?.is_some() {
        return Err(Error::Conflict("state name is ambiguous; use its UUID"));
    }
    Ok(id)
}

fn read(db: &Connection, revision: u32) -> anyhow::Result<Option<WorkflowDefinition>> {
    let Some((initial, id, name, description)): Option<(String,String,String,Option<String>)> = db.query_row(
        "SELECT initial,workflow_id,name,description FROM workflow_definitions WHERE revision=?",
        [revision], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
    ).optional()? else { return Ok(None) };
    let mut states = Vec::new();
    let mut select = db.prepare(
        "SELECT id,kind,name,position FROM workflow_states WHERE revision=? ORDER BY position,id",
    )?;
    let mut rows = select.query([revision])?;
    while let Some(row) = rows.next()? {
        let category = match row.get::<_, String>(1)?.as_str() {
            "backlog" => StateCategory::Backlog,
            "active" => StateCategory::Active,
            "terminal" => StateCategory::Terminal,
            _ => anyhow::bail!("invalid stored workflow state category"),
        };
        states.push(State {
            id: canonical(&row.get::<_, String>(0)?)?,
            name: row.get(2)?,
            position: row.get(3)?,
            category,
        });
    }
    let mut transitions = Vec::new();
    let mut select = db.prepare(
        "SELECT id,source,action,destination,actors_unrestricted,run,external,user_action
         FROM workflow_edges WHERE revision=? ORDER BY id",
    )?;
    let mut external_actors = db.prepare_cached(
        "SELECT name FROM workflow_edge_external_actors WHERE revision=? AND edge_id=? ORDER BY name",
    )?;
    let mut rows = select.query([revision])?;
    while let Some(row) = rows.next()? {
        let edge_id: String = row.get(0)?;
        let unrestricted: bool = row.get(4)?;
        let run: bool = row.get(5)?;
        let external: bool = row.get(6)?;
        let user: bool = row.get(7)?;
        let mut actors = Vec::new();
        if user {
            actors.push(ActionActor::User);
        }
        if run {
            actors.push(ActionActor::Agent);
        }
        let names = external_actors
            .query_map(params![revision, edge_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_named_actors = !names.is_empty();
        anyhow::ensure!(
            if unrestricted {
                run && external && user && !has_named_actors
            } else {
                external == has_named_actors
            },
            "invalid external workflow actor summary"
        );
        actors.extend(names.into_iter().map(|name| ActionActor::External { name }));
        let requirements = super::gates::requirements(db, revision, &edge_id)?;
        transitions.push(Transition {
            id: canonical(&edge_id)?,
            source_state_id: canonical(&row.get::<_, String>(1)?)?,
            action: row.get(2)?,
            destination_state_id: canonical(&row.get::<_, String>(3)?)?,
            actors: (!unrestricted).then_some(actors),
            requirements,
        });
    }
    Ok(Some(WorkflowDefinition {
        id: canonical(&id)?,
        name,
        description,
        revision,
        initial_state_id: canonical(&initial)?,
        states,
        transitions,
    }))
}

fn canonical(value: &str) -> anyhow::Result<Uuid> {
    shunt::context::parse_canonical_uuid(value)
        .ok_or_else(|| anyhow::anyhow!("invalid workflow UUID"))
}

// Validate latest names across retained identities pending a decision on name reuse.
fn latest_definitions(db: &Connection) -> anyhow::Result<Vec<WorkflowDefinition>> {
    let revisions = db
        .prepare("SELECT revision FROM workflow_heads")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<u32>>>()?;
    revisions
        .into_iter()
        .map(|revision| {
            read(db, revision)?.ok_or_else(|| anyhow::anyhow!("missing workflow definition"))
        })
        .collect()
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let revisions = db
        .prepare("SELECT revision FROM workflow_definitions")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<u32>>>()?;
    for revision in revisions {
        read(db, revision)?
            .ok_or_else(|| anyhow::anyhow!("missing workflow definition"))?
            .validate()?;
    }
    validate_instance_definitions(&latest_definitions(db)?)?;
    let (states_owned, categories_stable, transitions_owned): (bool, bool, bool) = db.query_row(
        "WITH state_history AS (
            SELECT min(d.workflow_id) <> max(d.workflow_id) AS multiple_owners,
                   min(s.kind) <> max(s.kind) AS changed_category
            FROM workflow_states s JOIN workflow_definitions d USING(revision)
            GROUP BY s.id
         )
         SELECT coalesce(max(multiple_owners),0)=0, coalesce(max(changed_category),0)=0, NOT EXISTS(
            SELECT 1 FROM workflow_edges e JOIN workflow_definitions d USING(revision)
            GROUP BY e.id HAVING min(d.workflow_id) <> max(d.workflow_id)
         ) FROM state_history",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    anyhow::ensure!(states_owned, STATE_OWNERSHIP);
    anyhow::ensure!(categories_stable, STATE_CATEGORY);
    anyhow::ensure!(transitions_owned, TRANSITION_OWNERSHIP);
    Ok(())
}

pub(crate) fn verify_project_references(db: &Connection) -> anyhow::Result<()> {
    let (configured, collision, reserved): (bool, bool, bool) = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM configured_project JOIN projects USING(id)
                       WHERE id='default' AND projects.name='default'),
                EXISTS(SELECT 1 FROM projects named JOIN projects identified
                       ON identified.id=named.name WHERE named.id<>identified.id),
                EXISTS(SELECT 1 FROM projects WHERE id=?1)",
        [super::project_registry::AUTO_PROJECT_ID],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    anyhow::ensure!(configured, "expected only the configured default project");
    anyhow::ensure!(!reserved, "project ID auto is reserved");
    anyhow::ensure!(!collision, "inconsistent project name and ID namespace");
    super::project_registry::verify_names(db)?;
    super::blockers::verify_project_endpoints(db)?;

    let valid: bool = db.query_row(
        "SELECT NOT EXISTS(
             SELECT 1 FROM workflow_heads h
             LEFT JOIN workflow_definitions d ON (d.workflow_id,d.revision)=(h.id,h.revision)
             WHERE d.revision IS NULL
         )
         AND NOT EXISTS(
             SELECT 1 FROM prompt_versions p WHERE p.workflow_id IS NOT NULL AND NOT EXISTS(
                 SELECT 1 FROM workflow_definitions d JOIN workflow_states s ON s.revision=d.revision
                 WHERE d.workflow_id=p.workflow_id AND s.id=p.state
             )
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "missing workflow head or scoped state");
    let retirement_valid: bool = db.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM workflow_heads h LEFT JOIN activity a ON a.sequence=h.retired_sequence
             LEFT JOIN activity p ON p.kind='workflow_definition_published' AND p.definition_revision=h.revision
             WHERE h.retired_sequence IS NOT NULL AND (
                 a.kind IS NOT 'workflow_definition_retired' OR a.definition_revision IS NOT h.revision
                 OR NOT a.valid_subject OR p.sequence IS NULL OR p.sequence>=a.sequence
                 OR EXISTS(SELECT 1 FROM workflow_definitions newer
                           WHERE newer.workflow_id=h.id AND newer.revision>h.revision)
             )
         ) AND NOT EXISTS (
             SELECT 1 FROM activity a LEFT JOIN workflow_heads h ON h.retired_sequence=a.sequence
             WHERE a.kind='workflow_definition_retired' AND h.id IS NULL
         ) AND NOT EXISTS (
             SELECT 1 FROM activity a JOIN workflow_definitions d ON d.revision=a.definition_revision
             JOIN workflow_heads h ON h.id=d.workflow_id
             WHERE a.project_default_workflow_revision IS NOT NULL
                 AND a.sequence>=h.retired_sequence
         )", [], |row| row.get(0),
    )?;
    anyhow::ensure!(retirement_valid, "inconsistent workflow retirement history");
    let current: bool = db.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM projects p LEFT JOIN active_workflow_heads h ON h.id=p.default_workflow_id
             WHERE h.id IS NULL
         ) AND NOT EXISTS (
             SELECT 1 FROM issues i LEFT JOIN active_workflow_heads h ON h.id=i.workflow_id
             WHERE h.id IS NULL
         )", [], |row| row.get(0),
    )?;
    anyhow::ensure!(
        current,
        "current issue or project default references an inactive workflow"
    );
    let missing: Option<(String, String)> = prepare_missing_live_state_reference(db)?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    if let Some((kind, reference)) = missing {
        anyhow::bail!("missing current workflow state for {kind} {reference}");
    }
    verify_retired_run_history(db)
}

fn verify_retired_run_history(db: &Connection) -> anyhow::Result<()> {
    use super::agents::{INVALID_LIFECYCLE, LIFECYCLE_EVIDENCE};

    // Retirement requires settlement. The supervising runner may prove stop later.
    let consistent: bool = db.query_row(
        &format!(
            "WITH lifecycle_runs AS MATERIALIZED (
            SELECT r.id,r.runner,r.execution_id,r.agent_activity_cutoff,r.settlement_sequence,
                   r.settlement_timestamp,r.stop_pending,r.finish IS NOT NULL AS finished,
                   r.recovery,h.retired_sequence
            FROM workflow_heads h JOIN runs r ON r.agent_workflow=h.id
            WHERE h.retired_sequence IS NOT NULL AND r.issue_id IS NULL
        ), evidence AS ({LIFECYCLE_EVIDENCE})
        SELECT NOT EXISTS (
            SELECT 1 FROM lifecycle_runs r LEFT JOIN evidence e ON e.run_id=r.id
            LEFT JOIN activity terminal ON terminal.sequence=r.settlement_sequence
            WHERE ({INVALID_LIFECYCLE})
               OR e.registered>=r.retired_sequence OR e.started>=r.retired_sequence
               OR r.settlement_sequence IS NULL OR r.settlement_sequence>=r.retired_sequence
        )"
        ),
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent retired workflow run lifecycle");
    Ok(())
}

fn prepare_missing_live_state_reference(
    db: &Connection,
) -> rusqlite::Result<rusqlite::Statement<'_>> {
    // A scoped reference seeks the head and then the exact state in that revision.
    // UUID-only references share a lookup set made from current states once.
    db.prepare(&format!(
        "SELECT kind,reference FROM ({LIVE_STATE_REFERENCES}) AS refs
         WHERE CASE WHEN refs.workflow_id IS NULL THEN
             refs.state IS NULL OR refs.state NOT IN (
                 SELECT s.id FROM active_workflow_heads h
                 CROSS JOIN workflow_states s ON s.revision=h.revision
             )
         ELSE NOT EXISTS (
             SELECT 1 FROM active_workflow_heads h
             CROSS JOIN workflow_states s ON s.revision=h.revision AND s.id=refs.state
             WHERE h.id=refs.workflow_id
         ) END LIMIT 1"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_and_move_resolve_names_without_changing_canonical_intent() -> anyhow::Result<()> {
        const USER: &str = "test-user";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let graph = |number, name: &str| WorkflowDefinition {
            id: Uuid::from_u128(number),
            revision: 0,
            name: name.into(),
            description: None,
            initial_state_id: Uuid::from_u128(number + 1),
            states: vec![
                State {
                    id: Uuid::from_u128(number + 1),
                    name: "Start".into(),
                    category: StateCategory::Active,
                    position: 0,
                },
                State {
                    id: Uuid::from_u128(number + 2),
                    name: "Ready for review".into(),
                    category: StateCategory::Active,
                    position: 1,
                },
            ],
            transitions: vec![],
        };
        let mut original =
            store.create_workflow(USER, &serde_json::to_vec(&graph(101, "Build"))?)?;
        let request_id = Uuid::new_v4();
        let create = |request_id, selector: &str| CreateIssue::<String, String> {
            request_id,
            workflow_id: Some(selector.into()),
            title: "Test selectors".into(),
            description: None,
            blocked_by: Default::default(),
            blocks: Default::default(),
            duplicate_of: None,
        };
        let project = Some(agent_work::PROJECT);
        let build = store
            .create_with_workflow_selector(USER, project, create(request_id, "Build"))?
            .issue_id;
        let saved: String = store.db.query_row(
            "SELECT initial_links FROM issues WHERE id=?",
            [build.to_string()],
            |r| r.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&saved)?,
            serde_json::json!([[], [], null, original.id])
        );
        original.name = "New build".into();
        store.edit_workflow(USER, original.id, &serde_json::to_vec(&original)?)?;
        let replacement =
            store.create_workflow(USER, &serde_json::to_vec(&graph(201, "Build"))?)?;
        assert_eq!(
            store
                .create_with_workflow_selector(USER, project, create(request_id, "Build"))?
                .issue_id,
            build
        );
        assert!(matches!(
            store.create_with_workflow_selector(USER, project, create(request_id, "New build")),
            Err(Error::Conflict(_))
        ));
        let second = store
            .create_with_workflow_selector(USER, project, create(Uuid::new_v4(), "Build"))?
            .issue_id;
        let move_to = |state: &str, workflow: Option<&str>| DirectMove {
            state: state.to_owned(),
            workflow_id: workflow.map(str::to_owned),
            base_version: 1,
        };
        assert!(matches!(
            store.move_issue_with_selectors(
                USER,
                project,
                second,
                move_to("ready for review", None)
            ),
            Err(Error::Conflict(_))
        ));
        store.move_issue_with_selectors(
            USER,
            project,
            second,
            move_to("Ready for review", Some("New build")),
        )?;
        let current: (String, String) = store.db.query_row(
            "SELECT workflow_id,workflow_state FROM issues WHERE id=?",
            [second.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(
            current,
            (original.id.to_string(), original.states[1].id.to_string())
        );

        store.create_workflow(USER, &serde_json::to_vec(&graph(301, "Build"))?)?;
        assert!(matches!(
            store.create_with_workflow_selector(USER, project, create(Uuid::new_v4(), "Build")),
            Err(Error::AmbiguousWorkflow(ids))
                if ids == vec![replacement.id, Uuid::from_u128(301)]
        ));
        assert_eq!(
            store
                .create_with_workflow_selector(USER, project, create(request_id, "Build"))?
                .issue_id,
            build,
        );
        store.create_with_workflow_selector(
            USER,
            project,
            create(Uuid::new_v4(), &replacement.id.to_string()),
        )?;
        let uuid_name = Uuid::from_u128(501).to_string();
        store.create_workflow(USER, &serde_json::to_vec(&graph(401, &uuid_name))?)?;
        assert!(matches!(
            store.create_with_workflow_selector(USER, project, create(Uuid::new_v4(), &uuid_name)),
            Err(Error::MissingWorkflow)
        ));
        Ok(())
    }

    #[test]
    fn workflow_comparison_ignores_actor_order_but_not_external_names() {
        let external = |name: &str| ActionActor::External { name: name.into() };
        let mut first = starter();
        first.transitions[0].actors =
            Some(vec![external("review"), ActionActor::Agent, external("ci")]);
        let mut reordered = first.clone();
        reordered.transitions[0].actors.as_mut().unwrap().reverse();
        assert!(same_graph(first.clone(), reordered.clone()));

        reordered.transitions[0].actors.as_mut().unwrap()[0] = external("test-ci");
        assert!(!same_graph(first, reordered));
    }

    #[test]
    fn retirement_fences_live_references_and_preserves_history_under_held_restore()
    -> anyhow::Result<()> {
        use crate::store::context::{DeleteContextItem, UpsertContextItem};
        use shunt::context::{ContextPayload, ContextScope, PromptSpec};
        use shunt::runner_declaration::Declaration;

        const USER: &str = "test-user";
        const RUNNER: &str = "test-runner";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let workflow = Uuid::from_u128(713);
        let state = Uuid::from_u128(714);
        let terminal = Uuid::from_u128(717);
        let input = serde_json::to_vec(&WorkflowDefinition {
            id: workflow,
            revision: 0,
            name: "Retirement fixture".into(),
            description: None,
            initial_state_id: state,
            states: vec![
                State {
                    id: state,
                    category: StateCategory::Active,
                    name: "Run".into(),
                    position: 0,
                },
                State {
                    id: terminal,
                    category: StateCategory::Terminal,
                    name: "Done".into(),
                    position: 1,
                },
            ],
            transitions: vec![],
        })?;
        let published = store.create_workflow(USER, &input)?;
        let revision = published.revision;
        let create_project = |workflow_id, workflow_revision| crate::project_pause::CreateProject {
            id: "ops".into(),
            name: "Ops".into(),
            workflow_id,
            workflow_revision,
        };
        store.owner_create_project(USER, create_project(workflow, revision))?;
        let retire = |store: &mut Store| store.retire_workflow(USER, workflow, revision);
        let blocked = |result, expected_kind: &str, expected_reference: &str| {
            assert!(
                matches!(result, Err(Error::WorkflowInUse { ref kind, ref reference, .. })
                if kind == expected_kind && reference == expected_reference),
                "{result:?}"
            );
        };
        assert!(matches!(
            store.retire_workflow(RUNNER, workflow, revision),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.retire_workflow(USER, workflow, revision + 1),
            Err(Error::Conflict(_))
        ));
        blocked(retire(&mut store), "project default", "ops");
        store.set_project_pickup(
            USER,
            Some("ops"),
            crate::project_pause::SetPickup {
                base_revision: 1,
                paused: true,
            },
        )?;
        store.set_project_archived(USER, Some("ops"), 1, true)?;
        blocked(retire(&mut store), "project default", "ops");
        assert!(matches!(
            store.set_project_default_workflow(
                USER,
                Some("ops"),
                crate::project_pause::SetDefaultWorkflow {
                    base_revision: 1,
                    workflow_id: STARTER_WORKFLOW,
                },
            ),
            Err(Error::Conflict("project is archived"))
        ));
        store.set_project_archived(USER, Some("ops"), 2, false)?;
        store.set_project_default_workflow(
            USER,
            Some("ops"),
            crate::project_pause::SetDefaultWorkflow {
                base_revision: 1,
                workflow_id: STARTER_WORKFLOW,
            },
        )?;

        // The issue guard must also cover rows outside #161's current-state projection.
        let issue = Uuid::from_u128(715).to_string();
        store.db.execute(
            "INSERT INTO issues(project_id,number,id,task,workflow_id,workflow_state,state_entry_version)
             VALUES('ops',1,?1,'quarantined fixture',?2,NULL,NULL)",
            params![issue, workflow.to_string()],
        )?;
        blocked(retire(&mut store), "issue", &issue);
        store.db.execute(
            "UPDATE issues SET workflow_state=?, state_entry_version=1 WHERE id=?",
            params![terminal.to_string(), issue],
        )?;
        blocked(retire(&mut store), "issue", &issue);
        store
            .db
            .execute("DELETE FROM issues WHERE id=?", [&issue])?;

        let item = Uuid::from_u128(716);
        store.owner_context_put(
            USER,
            Some("ops"),
            UpsertContextItem {
                item_id: item,
                base_revision: 0,
                position: 0,
                name: "retained prompt".into(),
                scope: ContextScope::ProjectState {
                    project_id: "ops".into(),
                    state_id: state,
                },
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "history".into(),
                    required: false,
                }),
            },
        )?;
        blocked(retire(&mut store), "context item", &item.to_string());
        let original_prompt =
            serde_json::to_value(store.owner_context_show(USER, Some("ops"), item, Some(1))?)?;
        store.owner_context_delete(
            USER,
            Some("ops"),
            DeleteContextItem {
                item_id: item,
                base_revision: 1,
            },
        )?;

        let generation = store.declare(
            RUNNER,
            None,
            Declaration::local_command().with_enabled_agents(Some(vec![
                format!("ops/{workflow}/{state}").parse().unwrap(),
            ])),
        )?;
        blocked(retire(&mut store), "runner declaration for project", "ops");
        assert!(store.stream_closed(generation));
        let run = store.register_agent(
            RUNNER,
            Uuid::new_v4(),
            ("default", &workflow.to_string(), &state.to_string()),
            "local",
            |_| Ok(()),
        )?;
        blocked(retire(&mut store), "unsettled run", &run.to_string());
        let key = store.keys.issue(run);
        let execution = Uuid::new_v4();
        store.admit_agent(run, &key, execution, |_| Ok(()))?;
        blocked(retire(&mut store), "unsettled run", &run.to_string());
        store.finish(
            run,
            &key,
            execution,
            Finish {
                process: ProcessResult::Exited {
                    code: 0,
                    checkouts: vec![],
                },
                usage: None,
            },
        )?;
        assert_eq!(json!(store.agent_history(USER, run)?)["stop_pending"], true);
        assert_eq!(store.owner_workflow(USER, workflow, None)?, published);
        retire(&mut store)?;

        let check_retired = |store: &mut Store| -> anyhow::Result<()> {
            assert!(matches!(
                store.owner_workflow(USER, workflow, None),
                Err(Error::MissingWorkflow)
            ));
            assert_eq!(
                store.owner_workflow(USER, workflow, Some(revision))?,
                published
            );
            assert_eq!(store.create_workflow(USER, &input)?, published);
            assert_eq!(
                serde_json::to_value(store.owner_context_show(
                    USER,
                    Some("ops"),
                    item,
                    Some(1)
                )?)?,
                original_prompt
            );
            Ok(())
        };
        check_retired(&mut store)?;
        assert!(matches!(
            store.edit_workflow(USER, workflow, &serde_json::to_vec(&published)?),
            Err(Error::MissingWorkflow)
        ));
        assert!(matches!(
            store.set_project_default_workflow(
                USER,
                Some("ops"),
                crate::project_pause::SetDefaultWorkflow {
                    base_revision: 2,
                    workflow_id: workflow,
                }
            ),
            Err(Error::MissingWorkflow)
        ));
        drop(store);
        check_retired(&mut fixture.open())?;

        let scratch = tempfile::tempdir()?;
        let bundle = scratch.path().join("bundle");
        let restored = scratch.path().join("restored");
        let reference = schema_reference()?;
        crate::backup::backup(&fixture.path(), &bundle, &reference)?;
        crate::backup::verify(&bundle, &reference)?;
        assert!(
            crate::backup::restore(&bundle, &restored, &reference)?
                .restore
                .is_some()
        );
        let restored_db = restored.join("shunt.sqlite");
        let mut restored_store = fixture.open_path(&restored_db);
        check_retired(&mut restored_store)?;
        assert_eq!(
            json!(restored_store.agent_history(USER, run)?)["stop_pending"],
            true
        );
        restored_store.ownership(
            run,
            RUNNER,
            OwnershipReport {
                execution_id: execution,
                observation: Ownership::Stopped,
            },
        )?;
        assert_eq!(
            json!(restored_store.agent_history(USER, run)?)["stop_pending"],
            false
        );
        drop(restored_store);
        let stopped = scratch.path().join("stopped");
        crate::backup::backup(&restored_db, &stopped, &reference)?;
        crate::backup::verify(&stopped, &reference)?;

        let rehash = |bundle: &std::path::Path| -> anyhow::Result<()> {
            let bytes = std::fs::read(bundle.join("shunt.sqlite"))?;
            let manifest = bundle.join("manifest.json");
            let mut metadata: Value = serde_json::from_slice(&std::fs::read(&manifest)?)?;
            metadata["bytes"] = json!(bytes.len());
            metadata["sha256"] = json!(hex::encode(ring::digest::digest(
                &ring::digest::SHA256,
                &bytes
            )));
            std::fs::write(manifest, serde_json::to_vec(&metadata)?)?;
            Ok(())
        };
        let refuse = |bundle: &std::path::Path, reason: &str| {
            let refused = scratch.path().join("refused");
            for result in [
                crate::backup::verify(bundle, &reference),
                crate::backup::restore(bundle, &refused, &reference),
            ] {
                let error = result.unwrap_err();
                assert!(error.to_string().contains(reason), "{error:#}");
            }
            assert!(!refused.exists());
        };
        let old_image = std::fs::read(bundle.join("shunt.sqlite"))?;
        let old_manifest = std::fs::read(bundle.join("manifest.json"))?;
        let corrupt = scratch.path().join("corrupt");
        std::fs::create_dir(&corrupt)?;
        let image = corrupt.join("shunt.sqlite");
        std::fs::write(&image, &old_image)?;
        std::fs::write(corrupt.join("manifest.json"), &old_manifest)?;
        let db = Connection::open(&image)?;
        let later: i64 =
            db.query_row("SELECT max(sequence)+1 FROM activity", [], |row| row.get(0))?;
        assert_eq!(
            db.execute(
                "UPDATE activity SET sequence=? WHERE kind=?",
                params![later, "run_finished"]
            )?,
            1
        );
        assert_eq!(
            db.execute(
                "UPDATE runs SET settlement_sequence=? WHERE id=?",
                params![later, run.to_string()]
            )?,
            1
        );
        drop(db);
        rehash(&corrupt)?;
        refuse(&corrupt, "inconsistent retired workflow run lifecycle");
        assert_eq!(std::fs::read(bundle.join("shunt.sqlite"))?, old_image);
        assert_eq!(std::fs::read(bundle.join("manifest.json"))?, old_manifest);

        let image = bundle.join("shunt.sqlite");
        let db = Connection::open(&image)?;
        db.execute(
            "UPDATE projects SET default_workflow_id=? WHERE id='ops'",
            [workflow.to_string()],
        )?;
        drop(db);
        rehash(&bundle)?;
        refuse(
            &bundle,
            "current issue or project default references an inactive workflow",
        );
        Ok(())
    }
}
