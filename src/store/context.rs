//! Scoped launch context storage and activity-cutoff resolution.

pub(crate) mod owner;

use std::collections::BTreeMap;

use super::*;
use rusqlite::TransactionBehavior;
use shunt::context::{
    ContextItemMetadata, ContextKind, ContextPayload, ContextPlanOutcome, ContextScope,
    ContextSource, DEFAULT_MAX_DECODED_PAYLOAD_BYTES, LaunchBounds, LaunchContextOutcome,
    ResolvedSkill, SKILL_MAX_TOTAL_BYTES, assemble_resolved_context, canonical_uuid,
    parse_canonical_uuid, plan_context_resolution, validate_actor,
    validate_and_canonicalize_payload, validate_id, validate_item_name, validate_state_id,
    validate_uuid,
};

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UpsertContextItem {
    pub item_id: Uuid,
    pub base_revision: i64,
    pub scope: ContextScope,
    pub position: i64,
    pub name: String,
    pub payload: ContextPayload,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeleteContextItem {
    pub item_id: Uuid,
    pub base_revision: i64,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
pub(crate) struct ContextRevisionReceipt {
    pub item_id: Uuid,
    pub kind: ContextKind,
    pub scope: ContextScope,
    pub position: i64,
    pub name: String,
    pub revision: i64,
    pub activity_sequence: i64,
    pub deleted: bool,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
pub(crate) struct ContextItemRecord {
    pub item_id: Uuid,
    pub kind: ContextKind,
    pub scope: ContextScope,
    pub position: i64,
    pub name: String,
    pub revision: i64,
    pub activity_sequence: i64,
    pub payload: Option<ContextPayload>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchContextQuery {
    pub project_id: String,
    pub state_id: Uuid,
    pub activity_sequence: i64,
    pub base_instructions: String,
    pub bounds: LaunchBounds,
}

fn parse_stored_uuid(value: &str) -> Result<Uuid> {
    parse_canonical_uuid(value).ok_or(Error::Invalid("invalid stored identifier"))
}

#[allow(dead_code)]
pub(crate) fn upsert_context_item(
    db: &mut Connection,
    actor: &str,
    edit: UpsertContextItem,
) -> Result<ContextRevisionReceipt> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let receipt = upsert_in(&tx, actor, edit)?;
    tx.commit()?;
    Ok(receipt)
}

fn upsert_in(
    tx: &Transaction<'_>,
    actor: &str,
    mut edit: UpsertContextItem,
) -> Result<ContextRevisionReceipt> {
    validate_actor(actor).map_err(Error::Invalid)?;
    validate_uuid(edit.item_id, "invalid context item ID").map_err(Error::Invalid)?;
    if edit.base_revision < 0 {
        return Err(Error::Invalid("context base revision must be nonnegative"));
    }
    edit.scope.validate().map_err(Error::Invalid)?;
    let kind = edit.payload.kind();
    validate_item_name(kind, &edit.name).map_err(Error::Invalid)?;
    validate_and_canonicalize_payload(&mut edit.payload).map_err(Error::Invalid)?;
    let (required, content_bytes) = edit.payload.metadata(&edit.name);
    let content_bytes = i64::try_from(content_bytes)
        .map_err(|_| Error::Invalid("context payload exceeds limit"))?;
    let encoded = edit.payload.to_storage_json()?;

    let item_id_str = canonical_uuid(edit.item_id);
    let existing_kind: Option<String> = tx
        .query_row(
            "SELECT kind FROM context_items WHERE id=?",
            [&item_id_str],
            |row| row.get(0),
        )
        .optional()?;

    let (current_rev, current_deleted): (i64, bool) = match existing_kind.as_deref() {
        None => (0, false),
        Some(stored_kind) => {
            let (rev, has_payload): (i64, bool) = tx.query_row(
                "SELECT revision, payload IS NOT NULL
                 FROM context_item_versions
                 WHERE item_id=?
                 ORDER BY revision DESC LIMIT 1",
                [&item_id_str],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if rev == edit.base_revision && stored_kind != kind.as_str() {
                return Err(Error::Invalid("context item kind cannot change"));
            }
            (rev, !has_payload)
        }
    };

    if current_rev != edit.base_revision {
        return Err(Error::Conflict("stale context item revision"));
    }
    if current_deleted {
        return Err(Error::Conflict("deleted context item cannot be edited"));
    }

    let revision = current_rev
        .checked_add(1)
        .ok_or(Error::Conflict("context item revision exhausted"))?;

    let activity_sequence = activity::record_instance_event(tx, "context_item_updated", actor)?;

    if revision == 1 {
        tx.execute(
            "INSERT INTO context_items(id, kind) VALUES(?, ?)",
            params![item_id_str, kind.as_str()],
        )?;
    }

    let (project_id, state_id) = edit.scope.as_ids();
    let state_id = state_id.map(canonical_uuid);
    tx.execute(
        "INSERT INTO context_item_versions(
             item_id, revision, activity_sequence, project_id, state_id, position,
             name, required, content_bytes, payload
         ) VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            item_id_str,
            revision,
            activity_sequence,
            project_id,
            state_id,
            edit.position,
            edit.name,
            required,
            content_bytes,
            encoded,
        ],
    )?;
    Ok(ContextRevisionReceipt {
        item_id: edit.item_id,
        kind,
        scope: edit.scope,
        position: edit.position,
        name: edit.name,
        revision,
        activity_sequence,
        deleted: false,
    })
}

#[allow(dead_code)]
pub(crate) fn delete_context_item(
    db: &mut Connection,
    actor: &str,
    delete: DeleteContextItem,
) -> Result<ContextRevisionReceipt> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let receipt = delete_in(&tx, actor, delete, |_| Ok(()))?;
    tx.commit()?;
    Ok(receipt)
}

fn delete_in(
    tx: &Transaction<'_>,
    actor: &str,
    delete: DeleteContextItem,
    validate_scope: impl FnOnce(&ContextScope) -> Result<()>,
) -> Result<ContextRevisionReceipt> {
    validate_actor(actor).map_err(Error::Invalid)?;
    validate_uuid(delete.item_id, "invalid context item ID").map_err(Error::Invalid)?;
    if delete.base_revision < 1 {
        return Err(Error::Invalid(
            "context deletion requires a positive base revision",
        ));
    }

    let item_id_str = canonical_uuid(delete.item_id);
    struct CurrentItem {
        kind: String,
        revision: i64,
        project_id: Option<String>,
        state_id: Option<String>,
        position: i64,
        name: String,
        deleted: bool,
    }
    let current = tx
        .query_row(
            "SELECT i.kind, v.revision, v.project_id, v.state_id, v.position, v.name, v.payload IS NULL
             FROM context_items i
             JOIN context_item_versions v ON v.item_id = i.id
             WHERE i.id = ?
             ORDER BY v.revision DESC LIMIT 1",
            [&item_id_str],
            |row| {
                Ok(CurrentItem {
                    kind: row.get(0)?,
                    revision: row.get(1)?,
                    project_id: row.get(2)?,
                    state_id: row.get(3)?,
                    position: row.get(4)?,
                    name: row.get(5)?,
                    deleted: row.get(6)?,
                })
            },
        )
        .optional()?
        .ok_or(Error::Missing)?;

    if current.revision != delete.base_revision {
        return Err(Error::Conflict("stale context item revision"));
    }
    if current.deleted {
        return Err(Error::Conflict("context item already deleted"));
    }

    let kind =
        ContextKind::parse(&current.kind).ok_or(Error::Invalid("invalid stored context kind"))?;
    let state_uuid = current
        .state_id
        .as_deref()
        .map(parse_stored_uuid)
        .transpose()?;
    let scope = ContextScope::from_ids(current.project_id, state_uuid);
    validate_scope(&scope)?;
    let (project, state) = scope.as_ids();
    let revision = current
        .revision
        .checked_add(1)
        .ok_or(Error::Conflict("context item revision exhausted"))?;

    let activity_sequence = activity::record_instance_event(tx, "context_item_deleted", actor)?;

    tx.execute(
        "INSERT INTO context_item_versions(
             item_id, revision, activity_sequence, project_id, state_id, position,
             name, required, content_bytes, payload
         ) VALUES(?, ?, ?, ?, ?, ?, ?, 1, NULL, NULL)",
        params![
            item_id_str,
            revision,
            activity_sequence,
            project,
            state.map(canonical_uuid),
            current.position,
            current.name,
        ],
    )?;
    Ok(ContextRevisionReceipt {
        item_id: delete.item_id,
        kind,
        scope,
        position: current.position,
        name: current.name,
        revision,
        activity_sequence,
        deleted: true,
    })
}

#[allow(dead_code)]
pub(crate) fn get_context_item(
    db: &Connection,
    item_id: Uuid,
    revision: Option<i64>,
) -> Result<ContextItemRecord> {
    get_context_item_scoped(db, item_id, revision, None, true)
}

fn get_context_item_scoped(
    db: &Connection,
    item_id: Uuid,
    revision: Option<i64>,
    project: Option<&str>,
    include_shared: bool,
) -> Result<ContextItemRecord> {
    validate_uuid(item_id, "invalid context item ID").map_err(Error::Invalid)?;
    if revision.is_some_and(|rev| rev < 1) {
        return Err(Error::Invalid("context revision must be positive"));
    }
    struct Row {
        kind: String,
        revision: i64,
        activity_sequence: i64,
        project_id: Option<String>,
        state_id: Option<String>,
        position: i64,
        name: String,
        payload: Option<String>,
    }
    let row = db
        .query_row(
            "SELECT i.kind, v.revision, v.activity_sequence, v.project_id, v.state_id,
                    v.position, v.name, v.payload
             FROM context_items i
             JOIN context_item_versions v ON v.item_id = i.id
             WHERE i.id = ?1 AND v.revision = coalesce(?2, (
                 SELECT max(revision) FROM context_item_versions WHERE item_id=?1
             )) AND (?3 IS NULL OR (v.project_id IS NULL AND ?4) OR v.project_id=?3)",
            params![canonical_uuid(item_id), revision, project, include_shared],
            |row| {
                Ok(Row {
                    kind: row.get(0)?,
                    revision: row.get(1)?,
                    activity_sequence: row.get(2)?,
                    project_id: row.get(3)?,
                    state_id: row.get(4)?,
                    position: row.get(5)?,
                    name: row.get(6)?,
                    payload: row.get(7)?,
                })
            },
        )
        .optional()?
        .ok_or(Error::Missing)?;

    let kind =
        ContextKind::parse(&row.kind).ok_or(Error::Invalid("invalid stored context kind"))?;
    let state_uuid = row.state_id.as_deref().map(parse_stored_uuid).transpose()?;
    let payload = row
        .payload
        .as_deref()
        .map(|raw| ContextPayload::from_storage_json(kind, raw))
        .transpose()?;

    Ok(ContextItemRecord {
        item_id,
        kind,
        scope: ContextScope::from_ids(row.project_id, state_uuid),
        position: row.position,
        name: row.name,
        revision: row.revision,
        activity_sequence: row.activity_sequence,
        payload,
    })
}

fn resolve_launch_context_inner(
    db: &Connection,
    query: &LaunchContextQuery,
    kind: Option<ContextKind>,
) -> Result<(LaunchContextOutcome, usize)> {
    validate_id(&query.project_id, "invalid project ID").map_err(Error::Invalid)?;
    validate_state_id(query.state_id).map_err(Error::Invalid)?;
    let high_water = activity::high_water(db)?;
    if query.activity_sequence < 0 || query.activity_sequence > high_water {
        return Err(Error::Invalid(
            "launch activity sequence cutoff is outside recorded history",
        ));
    }

    let state_str = canonical_uuid(query.state_id);
    let candidate_limit =
        i64::try_from(query.bounds.max_matched_candidates.saturating_add(1)).unwrap_or(i64::MAX);

    // Phase 1: load bounded metadata without reading payload JSON blobs.
    let mut stmt = db.prepare(
        "SELECT i.id, i.kind, v.revision, v.activity_sequence, v.project_id, v.state_id,
                v.position, v.name, v.required, v.content_bytes, octet_length(v.payload)
         FROM context_items i
         JOIN context_item_versions v
           ON v.item_id = i.id
          AND v.revision = (
              SELECT max(r.revision)
              FROM context_item_versions r
              WHERE r.item_id = i.id AND r.activity_sequence <= ?1
          )
         WHERE v.payload IS NOT NULL
           AND (?5 IS NULL OR i.kind = ?5)
           AND (v.project_id IS NULL OR v.project_id = ?2)
           AND (v.state_id IS NULL OR v.state_id = ?3)
         ORDER BY
             CASE
                 WHEN v.project_id IS NULL AND v.state_id IS NULL THEN 0
                 WHEN v.project_id IS NULL AND v.state_id IS NOT NULL THEN 1
                 WHEN v.project_id IS NOT NULL AND v.state_id IS NULL THEN 2
                 ELSE 3
             END,
             v.position,
             i.id
         LIMIT ?4",
    )?;

    let mut rows = stmt.query(params![
        query.activity_sequence,
        query.project_id,
        state_str,
        candidate_limit,
        kind.map(ContextKind::as_str),
    ])?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next()? {
        let item_id = parse_stored_uuid(&row.get::<_, String>(0)?)?;
        let kind_str: String = row.get(1)?;
        let kind =
            ContextKind::parse(&kind_str).ok_or(Error::Invalid("invalid stored context kind"))?;
        let revision: i64 = row.get(2)?;
        let activity_sequence: i64 = row.get(3)?;
        let project_id: Option<String> = row.get(4)?;
        let state_id = row
            .get::<_, Option<String>>(5)?
            .as_deref()
            .map(parse_stored_uuid)
            .transpose()?;
        let position: i64 = row.get(6)?;
        let name: String = row.get(7)?;
        let required: bool = row.get(8)?;
        let content_bytes = usize::try_from(
            row.get::<_, Option<i64>>(9)?
                .ok_or(Error::Invalid("missing context content byte count"))?,
        )
        .map_err(|_| Error::Invalid("invalid context content byte count"))?;
        let payload_bytes = usize::try_from(
            row.get::<_, Option<i64>>(10)?
                .ok_or(Error::Invalid("missing context payload byte count"))?,
        )
        .map_err(|_| Error::Invalid("invalid context payload byte count"))?;

        candidates.push(ContextItemMetadata {
            kind,
            name,
            source: ContextSource {
                item_id,
                revision,
                activity_sequence,
                scope: ContextScope::from_ids(project_id, state_id),
                position,
            },
            required,
            content_bytes,
            payload_bytes,
        });
    }

    let plan = match plan_context_resolution(
        &query.project_id,
        query.state_id,
        query.activity_sequence,
        &query.base_instructions,
        &candidates,
        &query.bounds,
    )
    .map_err(Error::Invalid)?
    {
        ContextPlanOutcome::Held(hold) => return Ok((LaunchContextOutcome::Held(hold), 0)),
        ContextPlanOutcome::Planned(plan) => plan,
    };

    // Phase 2: fetch and decode only the winning items retained by the plan.
    let mut fetch_payload = db.prepare(
        "SELECT payload FROM context_item_versions WHERE item_id = ?1 AND revision = ?2",
    )?;
    let mut payloads = BTreeMap::new();
    let mut decoded_count = 0usize;
    for meta in plan
        .included_prompts
        .iter()
        .chain(plan.skills.iter())
        .chain(plan.repositories.iter())
        .chain(plan.env.iter())
    {
        let raw: String = fetch_payload
            .query_row(
                params![canonical_uuid(meta.source.item_id), meta.source.revision],
                |row| row.get(0),
            )
            .optional()?
            .flatten()
            .ok_or(Error::Invalid("missing resolved context payload"))?;
        decoded_count += 1;
        let mut payload = ContextPayload::from_storage_json(meta.kind, &raw)?;
        validate_and_canonicalize_payload(&mut payload).map_err(Error::Invalid)?;
        payloads.insert((meta.source.item_id, meta.source.revision), payload);
    }

    let outcome = assemble_resolved_context(
        &query.project_id,
        query.state_id,
        query.activity_sequence,
        &query.base_instructions,
        plan,
        &payloads,
        &query.bounds,
    )
    .map_err(Error::Invalid)?;

    Ok((outcome, decoded_count))
}

#[allow(dead_code)]
pub(crate) fn resolve_launch_context(
    db: &Connection,
    query: &LaunchContextQuery,
) -> Result<LaunchContextOutcome> {
    resolve_launch_context_inner(db, query, None).map(|(outcome, _)| outcome)
}

pub(super) fn resolve_repository_context(
    db: &Connection,
    project: &str,
    state: Uuid,
    cutoff: i64,
) -> Result<LaunchContextOutcome> {
    let query = LaunchContextQuery {
        project_id: project.into(),
        state_id: state,
        activity_sequence: cutoff,
        base_instructions: String::new(),
        bounds: LaunchBounds::default(),
    };
    resolve_launch_context_inner(db, &query, Some(ContextKind::Repository))
        .map(|(outcome, _)| outcome)
}

#[allow(dead_code)]
pub(crate) fn resolve_launch_skill(
    db: &Connection,
    project_id: &str,
    state_id: Uuid,
    activity_sequence: i64,
    skill_name: &str,
) -> Result<Option<ResolvedSkill>> {
    validate_id(project_id, "invalid project ID").map_err(Error::Invalid)?;
    validate_state_id(state_id).map_err(Error::Invalid)?;
    validate_item_name(ContextKind::Skill, skill_name).map_err(Error::Invalid)?;
    let high_water = activity::high_water(db)?;
    if activity_sequence < 0 || activity_sequence > high_water {
        return Err(Error::Invalid(
            "launch activity sequence cutoff is outside recorded history",
        ));
    }

    struct SkillMetaRow {
        id: String,
        revision: i64,
        activity_sequence: i64,
        project_id: Option<String>,
        state_id: Option<String>,
        position: i64,
        name: String,
        content_bytes: Option<i64>,
        payload_bytes: Option<i64>,
    }
    let Some(row) = db
        .query_row(
            "SELECT i.id, v.revision, v.activity_sequence, v.project_id, v.state_id,
                    v.position, v.name, v.content_bytes, octet_length(v.payload)
             FROM context_items i
             JOIN context_item_versions v
               ON v.item_id = i.id
              AND v.revision = (
                  SELECT max(r.revision)
                  FROM context_item_versions r
                  WHERE r.item_id = i.id AND r.activity_sequence <= ?1
              )
             WHERE i.kind = 'skill'
               AND v.name = ?4
               AND v.payload IS NOT NULL
               AND (v.project_id IS NULL OR v.project_id = ?2)
               AND (v.state_id IS NULL OR v.state_id = ?3)
             ORDER BY
                 CASE
                     WHEN v.project_id IS NULL AND v.state_id IS NULL THEN 0
                     WHEN v.project_id IS NULL AND v.state_id IS NOT NULL THEN 1
                     WHEN v.project_id IS NOT NULL AND v.state_id IS NULL THEN 2
                     ELSE 3
                 END DESC,
                 v.position DESC,
                 i.id DESC
             LIMIT 1",
            params![
                activity_sequence,
                project_id,
                canonical_uuid(state_id),
                skill_name
            ],
            |row| {
                Ok(SkillMetaRow {
                    id: row.get(0)?,
                    revision: row.get(1)?,
                    activity_sequence: row.get(2)?,
                    project_id: row.get(3)?,
                    state_id: row.get(4)?,
                    position: row.get(5)?,
                    name: row.get(6)?,
                    content_bytes: row.get(7)?,
                    payload_bytes: row.get(8)?,
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };

    let content_bytes = usize::try_from(
        row.content_bytes
            .ok_or(Error::Invalid("missing skill content byte count"))?,
    )
    .map_err(|_| Error::Invalid("invalid skill content byte count"))?;
    let payload_bytes = usize::try_from(
        row.payload_bytes
            .ok_or(Error::Invalid("missing skill payload byte count"))?,
    )
    .map_err(|_| Error::Invalid("invalid skill payload byte count"))?;
    if content_bytes > SKILL_MAX_TOTAL_BYTES || payload_bytes > DEFAULT_MAX_DECODED_PAYLOAD_BYTES {
        return Err(Error::Invalid("resolved skill exceeds launch byte limit"));
    }

    let raw_payload: String = db
        .query_row(
            "SELECT payload FROM context_item_versions WHERE item_id = ?1 AND revision = ?2",
            params![&row.id, row.revision],
            |r| r.get(0),
        )
        .optional()?
        .flatten()
        .ok_or(Error::Invalid("missing resolved skill payload"))?;

    let mut payload = ContextPayload::from_storage_json(ContextKind::Skill, &raw_payload)?;
    validate_and_canonicalize_payload(&mut payload).map_err(Error::Invalid)?;
    if payload.metadata(&row.name) != (true, content_bytes) {
        return Err(Error::Invalid("stored skill metadata mismatch"));
    }
    let ContextPayload::Skill(spec) = payload else {
        unreachable!();
    };
    let row_state_uuid = row.state_id.as_deref().map(parse_stored_uuid).transpose()?;
    Ok(Some(ResolvedSkill {
        name: row.name,
        source: ContextSource {
            item_id: parse_stored_uuid(&row.id)?,
            revision: row.revision,
            activity_sequence: row.activity_sequence,
            scope: ContextScope::from_ids(row.project_id, row_state_uuid),
            position: row.position,
        },
        files: spec.files,
    }))
}

impl Store {
    #[allow(dead_code)]
    pub(crate) fn current_activity_sequence(&self) -> Result<i64> {
        activity::high_water(&self.db)
    }

    #[allow(dead_code)]
    pub(crate) fn upsert_context_item(
        &mut self,
        actor: &str,
        edit: UpsertContextItem,
    ) -> Result<ContextRevisionReceipt> {
        upsert_context_item(&mut self.db, actor, edit)
    }

    #[allow(dead_code)]
    pub(crate) fn delete_context_item(
        &mut self,
        actor: &str,
        delete: DeleteContextItem,
    ) -> Result<ContextRevisionReceipt> {
        delete_context_item(&mut self.db, actor, delete)
    }

    #[allow(dead_code)]
    pub(crate) fn get_context_item(
        &self,
        item_id: Uuid,
        revision: Option<i64>,
    ) -> Result<ContextItemRecord> {
        get_context_item(&self.db, item_id, revision)
    }

    #[allow(dead_code)]
    pub(crate) fn resolve_launch_context(
        &self,
        query: &LaunchContextQuery,
    ) -> Result<LaunchContextOutcome> {
        resolve_launch_context(&self.db, query)
    }

    #[cfg(test)]
    pub(crate) fn resolve_launch_context_counted(
        &self,
        query: &LaunchContextQuery,
    ) -> Result<(LaunchContextOutcome, usize)> {
        resolve_launch_context_inner(&self.db, query, None)
    }

    #[allow(dead_code)]
    pub(crate) fn resolve_launch_skill(
        &self,
        project_id: &str,
        state_id: Uuid,
        activity_sequence: i64,
        skill_name: &str,
    ) -> Result<Option<ResolvedSkill>> {
        resolve_launch_skill(
            &self.db,
            project_id,
            state_id,
            activity_sequence,
            skill_name,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shunt::activity::IssueQuery;
    use shunt::context::{
        EnvSpec, LaunchContextHold, PromptSpec, RepositorySpec, SkillFile, SkillSpec,
    };
    use shunt::workflow_graph::{State, StateCategory};

    const STATE_IMPLEMENT: Uuid = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
    const STATE_CHECK: Uuid = Uuid::from_u128(0x2222_2222_3333_4444_5555_6666_7777_8888);

    fn test_store() -> Store {
        Store::open(
            Path::new(":memory:"),
            Keys::new(&"ab".repeat(32), "user", "runner", Some("sk-she-actor")).unwrap(),
            String::new(),
            None,
        )
        .unwrap()
    }

    fn upsert_prompt(
        store: &mut Store,
        item_id: Uuid,
        base_revision: i64,
        scope: ContextScope,
        position: i64,
        name: &str,
        (body, required): (&str, bool),
    ) -> Result<ContextRevisionReceipt> {
        store.upsert_context_item(
            "user",
            UpsertContextItem {
                item_id,
                base_revision,
                scope,
                position,
                name: name.into(),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: body.into(),
                    required,
                }),
            },
        )
    }

    #[test]
    fn four_scopes_precedence_and_same_name_replacement_persist_and_resolve() {
        let mut store = test_store();
        let state = State {
            id: STATE_IMPLEMENT,
            name: "Implement".into(),
            position: 1,
            category: StateCategory::Active,
        };
        let p_global = Uuid::from_u128(1);
        let p_gs = Uuid::from_u128(2);
        let p_proj = Uuid::from_u128(3);
        let p_ps = Uuid::from_u128(4);
        let p_other_proj = Uuid::from_u128(5);
        let p_other_state = Uuid::from_u128(6);

        let r1 = upsert_prompt(
            &mut store,
            p_ps,
            0,
            ContextScope::ProjectState {
                project_id: "project-shunt".into(),
                state_id: state.id,
            },
            0,
            "shared",
            ("project+state body", true),
        )
        .unwrap();
        upsert_prompt(
            &mut store,
            p_proj,
            0,
            ContextScope::Project {
                project_id: "project-shunt".into(),
            },
            0,
            "shared",
            ("project body", true),
        )
        .unwrap();
        upsert_prompt(
            &mut store,
            p_gs,
            0,
            ContextScope::GlobalState { state_id: state.id },
            0,
            "shared",
            ("global+state body", true),
        )
        .unwrap();
        upsert_prompt(
            &mut store,
            p_global,
            0,
            ContextScope::Global,
            0,
            "shared",
            ("global body", true),
        )
        .unwrap();
        upsert_prompt(
            &mut store,
            p_other_proj,
            0,
            ContextScope::Project {
                project_id: "project-other".into(),
            },
            0,
            "shared",
            ("other project", true),
        )
        .unwrap();
        upsert_prompt(
            &mut store,
            p_other_state,
            0,
            ContextScope::GlobalState {
                state_id: STATE_CHECK,
            },
            0,
            "shared",
            ("other state", true),
        )
        .unwrap();

        // Same-name whole-value replacement for skills, repositories, and env.
        let s_global = Uuid::from_u128(10);
        let s_gs = Uuid::from_u128(11);
        let s_proj = Uuid::from_u128(12);
        let s_ps = Uuid::from_u128(13);
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: s_global,
                    base_revision: 0,
                    scope: ContextScope::Global,
                    position: 0,
                    name: "review-skill".into(),
                    payload: ContextPayload::Skill(SkillSpec {
                        files: vec![
                            SkillFile {
                                path: "b.md".into(),
                                content: "global-b".into(),
                            },
                            SkillFile {
                                path: "a.md".into(),
                                content: "global-a".into(),
                            },
                        ],
                    }),
                },
            )
            .unwrap();
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: s_gs,
                    base_revision: 0,
                    scope: ContextScope::GlobalState { state_id: state.id },
                    position: 0,
                    name: "review-skill".into(),
                    payload: ContextPayload::Skill(SkillSpec {
                        files: vec![SkillFile {
                            path: "a.md".into(),
                            content: "global-state".into(),
                        }],
                    }),
                },
            )
            .unwrap();
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: s_proj,
                    base_revision: 0,
                    scope: ContextScope::Project {
                        project_id: "project-shunt".into(),
                    },
                    position: 0,
                    name: "review-skill".into(),
                    payload: ContextPayload::Skill(SkillSpec {
                        files: vec![SkillFile {
                            path: "SKILL.md".into(),
                            content: "project".into(),
                        }],
                    }),
                },
            )
            .unwrap();
        let s_ps_receipt = store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: s_ps,
                    base_revision: 0,
                    scope: ContextScope::ProjectState {
                        project_id: "project-shunt".into(),
                        state_id: state.id,
                    },
                    position: 0,
                    name: "review-skill".into(),
                    payload: ContextPayload::Skill(SkillSpec {
                        files: vec![SkillFile {
                            path: "SKILL.md".into(),
                            content: "project-state".into(),
                        }],
                    }),
                },
            )
            .unwrap();

        let repo_global = Uuid::from_u128(20);
        let repo_proj = Uuid::from_u128(21);
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: repo_global,
                    base_revision: 0,
                    scope: ContextScope::Global,
                    position: 0,
                    name: "main-repo".into(),
                    payload: ContextPayload::Repository(RepositorySpec {
                        source: "https://github.com/dstoc/global.git".into(),
                        reference: Some("main".into()),
                        checkout_dir: "src/main".into(),
                    }),
                },
            )
            .unwrap();
        let repo_proj_receipt = store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: repo_proj,
                    base_revision: 0,
                    scope: ContextScope::Project {
                        project_id: "project-shunt".into(),
                    },
                    position: 0,
                    name: "main-repo".into(),
                    payload: ContextPayload::Repository(RepositorySpec {
                        source: "https://github.com/dstoc/project.git".into(),
                        reference: None,
                        checkout_dir: "src/project".into(),
                    }),
                },
            )
            .unwrap();

        let env_1 = Uuid::from_u128(30);
        let env_2 = Uuid::from_u128(31);
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: env_1,
                    base_revision: 0,
                    scope: ContextScope::GlobalState { state_id: state.id },
                    position: 1,
                    name: "CARGO_TERM_COLOR".into(),
                    payload: ContextPayload::Env(EnvSpec {
                        value: "never".into(),
                    }),
                },
            )
            .unwrap();
        let env_2_receipt = store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: env_2,
                    base_revision: 0,
                    scope: ContextScope::GlobalState { state_id: state.id },
                    position: 2,
                    name: "CARGO_TERM_COLOR".into(),
                    payload: ContextPayload::Env(EnvSpec {
                        value: "always".into(),
                    }),
                },
            )
            .unwrap();

        let cutoff = store.current_activity_sequence().unwrap();
        let (outcome, decoded_count) = store
            .resolve_launch_context_counted(&LaunchContextQuery {
                project_id: "project-shunt".into(),
                state_id: state.id,
                activity_sequence: cutoff,
                base_instructions: String::new(),
                bounds: LaunchBounds::default(),
            })
            .unwrap();

        // Only 4 prompts + 1 winning skill + 1 winning repo + 1 winning env = 7 payloads decoded.
        assert_eq!(decoded_count, 7);
        let LaunchContextOutcome::Resolved(resolved) = outcome else {
            panic!("expected resolved launch context");
        };
        assert_eq!(
            resolved.instructions,
            "global body\n\nglobal+state body\n\nproject body\n\nproject+state body"
        );
        assert_eq!(
            resolved
                .prompts
                .iter()
                .map(|p| (&p.source.scope, p.source.revision))
                .collect::<Vec<_>>(),
            vec![
                (&ContextScope::Global, 1),
                (&ContextScope::GlobalState { state_id: state.id }, 1),
                (
                    &ContextScope::Project {
                        project_id: "project-shunt".into(),
                    },
                    1
                ),
                (
                    &ContextScope::ProjectState {
                        project_id: "project-shunt".into(),
                        state_id: state.id,
                    },
                    r1.revision
                ),
            ]
        );
        assert_eq!(resolved.skills.len(), 1);
        assert_eq!(resolved.skills[0].source.item_id, s_ps);
        assert_eq!(
            resolved.skills[0].source.activity_sequence,
            s_ps_receipt.activity_sequence
        );
        assert_eq!(
            resolved.skills[0].files,
            vec![SkillFile {
                path: "SKILL.md".into(),
                content: "project-state".into(),
            }]
        );
        assert_eq!(resolved.repositories.len(), 1);
        assert_eq!(resolved.repositories[0].source.item_id, repo_proj);
        assert_eq!(
            resolved.repositories[0].source.revision,
            repo_proj_receipt.revision
        );
        assert_eq!(
            resolved.repositories[0].repository.source,
            "https://github.com/dstoc/project.git"
        );
        assert_eq!(resolved.env.len(), 1);
        assert_eq!(resolved.env[0].source.item_id, env_2);
        assert_eq!(resolved.env[0].source.revision, env_2_receipt.revision);
        assert_eq!(resolved.env[0].value, "always");

        let skill = store
            .resolve_launch_skill("project-shunt", state.id, cutoff, "review-skill")
            .unwrap()
            .unwrap();
        assert_eq!(skill, resolved.skills[0]);
    }

    #[test]
    fn canonical_state_uuid_storage_rejects_alternate_spellings_and_nil() {
        let mut store = test_store();
        let canonical = "aabbccdd-3333-4444-5555-66667777eeff";
        let state_id = Uuid::parse_str(canonical).unwrap();

        // Alternate spellings parsed into Uuid target the exact same stored scope.
        let p1 = Uuid::from_u128(41);
        let p2 = Uuid::from_u128(42);
        for (item_id, spelling) in [
            (p1, canonical.to_ascii_uppercase()),
            (p2, format!("urn:uuid:{canonical}")),
        ] {
            let scope: ContextScope = serde_json::from_value(serde_json::json!({
                "scope": "global_state",
                "state_id": spelling,
            }))
            .unwrap();
            upsert_prompt(&mut store, item_id, 0, scope, 0, "alt", ("ok", true)).unwrap();
        }
        let stored_states: Vec<String> = store
            .db
            .prepare("SELECT DISTINCT state_id FROM context_item_versions")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(stored_states, vec![canonical.to_owned()]);
        let LaunchContextOutcome::Resolved(resolved) = store
            .resolve_launch_context(&LaunchContextQuery {
                project_id: "project-shunt".into(),
                state_id,
                activity_sequence: store.current_activity_sequence().unwrap(),
                base_instructions: String::new(),
                bounds: LaunchBounds::default(),
            })
            .unwrap()
        else {
            panic!("expected resolved prompts for canonical state UUID");
        };
        assert_eq!(resolved.prompts.len(), 2);

        // Nil UUID is rejected at domain boundary.
        assert!(matches!(
            upsert_prompt(
                &mut store,
                Uuid::from_u128(43),
                0,
                ContextScope::GlobalState {
                    state_id: Uuid::nil()
                },
                0,
                "nil",
                ("body", true),
            ),
            Err(Error::Invalid(_))
        ));

        // Raw SQLite CHECK rejects uppercase, unhyphenated, braced, slug, or nil state_id.
        let item_str = canonical_uuid(Uuid::from_u128(44));
        store
            .db
            .execute(
                "INSERT INTO context_items(id, kind) VALUES(?1, 'prompt')",
                [&item_str],
            )
            .unwrap();
        for (idx, bad_state) in [
            canonical.to_ascii_uppercase(),
            "aabbccdd33334444555566667777eeff".into(),
            format!("{{{canonical}}}"),
            "implement".into(),
            Uuid::nil().to_string(),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .db
                .execute(
                    "INSERT INTO activity(kind, actor) VALUES('context_item_updated', 'user')",
                    [],
                )
                .unwrap();
            let seq = store.db.last_insert_rowid();
            let res = store.db.execute(
                "INSERT INTO context_item_versions(
                     item_id, revision, activity_sequence, project_id, state_id, position,
                     name, required, content_bytes, payload
                 ) VALUES(?1, ?2, ?3, NULL, ?4, 0, 'bad', 1, 1, '{\"body\":\"x\"}')",
                params![item_str, (idx + 1) as i64, seq, bad_state],
            );
            assert!(res.is_err(), "expected CHECK failure for {bad_state}");
        }
    }

    #[test]
    fn metadata_first_resolution_bounds_before_decoding_loser_or_oversized_payloads() {
        let mut store = test_store();

        // Global giant skill (50 KiB) overridden by a 16-byte project skill.
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: Uuid::from_u128(50),
                    base_revision: 0,
                    scope: ContextScope::Global,
                    position: 0,
                    name: "big-skill".into(),
                    payload: ContextPayload::Skill(SkillSpec {
                        files: vec![SkillFile {
                            path: "large.txt".into(),
                            content: "x".repeat(50_000),
                        }],
                    }),
                },
            )
            .unwrap();
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: Uuid::from_u128(51),
                    base_revision: 0,
                    scope: ContextScope::Project {
                        project_id: "proj-bound".into(),
                    },
                    position: 0,
                    name: "big-skill".into(),
                    payload: ContextPayload::Skill(SkillSpec {
                        files: vec![SkillFile {
                            path: "a.txt".into(),
                            content: "tiny".into(),
                        }],
                    }),
                },
            )
            .unwrap();
        let cutoff_override = store.current_activity_sequence().unwrap();

        let (outcome, decoded_count) = store
            .resolve_launch_context_counted(&LaunchContextQuery {
                project_id: "proj-bound".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: cutoff_override,
                base_instructions: String::new(),
                bounds: LaunchBounds {
                    max_skill_total_bytes: 256,
                    max_decoded_payload_bytes: 512,
                    ..LaunchBounds::default()
                },
            })
            .unwrap();
        assert_eq!(decoded_count, 1);
        let LaunchContextOutcome::Resolved(resolved) = outcome else {
            panic!("expected tiny overriding skill to resolve without decoding giant global skill");
        };
        assert_eq!(resolved.skills[0].files[0].content, "tiny");

        // Add an optional prompt that will be omitted + a required prompt that exceeds tight limit.
        upsert_prompt(
            &mut store,
            Uuid::from_u128(52),
            0,
            ContextScope::Project {
                project_id: "proj-bound".into(),
            },
            0,
            "req",
            (&"r".repeat(200), true),
        )
        .unwrap();
        upsert_prompt(
            &mut store,
            Uuid::from_u128(53),
            0,
            ContextScope::Project {
                project_id: "proj-bound".into(),
            },
            1,
            "opt",
            (&"o".repeat(200), false),
        )
        .unwrap();
        let cutoff_prompts = store.current_activity_sequence().unwrap();

        // Omitted optional prompt is not decoded (1 skill + 1 included prompt = 2).
        let (omitted_outcome, omitted_decoded) = store
            .resolve_launch_context_counted(&LaunchContextQuery {
                project_id: "proj-bound".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: cutoff_prompts,
                base_instructions: String::new(),
                bounds: LaunchBounds {
                    max_instruction_bytes: 250,
                    ..LaunchBounds::default()
                },
            })
            .unwrap();
        assert_eq!(omitted_decoded, 2);
        let LaunchContextOutcome::Resolved(omitted_resolved) = omitted_outcome else {
            panic!("expected resolved with omission");
        };
        assert_eq!(omitted_resolved.omitted_prompts.len(), 1);

        // Tight required instruction bound holds before decoding ANY payloads (decoded_count == 0).
        let (held_req, held_req_decoded) = store
            .resolve_launch_context_counted(&LaunchContextQuery {
                project_id: "proj-bound".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: cutoff_prompts,
                base_instructions: String::new(),
                bounds: LaunchBounds {
                    max_instruction_bytes: 100,
                    ..LaunchBounds::default()
                },
            })
            .unwrap();
        assert_eq!(held_req_decoded, 0);
        assert!(matches!(
            held_req,
            LaunchContextOutcome::Held(LaunchContextHold::RequiredInstructionsExceedBound { .. })
        ));

        // Exceeding max_matched_candidates holds before decoding ANY payloads (4 matched > 2).
        let (held_candidates, held_cand_decoded) = store
            .resolve_launch_context_counted(&LaunchContextQuery {
                project_id: "proj-bound".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: cutoff_prompts,
                base_instructions: String::new(),
                bounds: LaunchBounds {
                    max_matched_candidates: 2,
                    ..LaunchBounds::default()
                },
            })
            .unwrap();
        assert_eq!(held_cand_decoded, 0);
        assert!(matches!(
            held_candidates,
            LaunchContextOutcome::Held(LaunchContextHold::LaunchInputExceedsBound { .. })
        ));

        // Exceeding max_decoded_payload_bytes holds before decoding ANY payloads.
        let (held_bytes, held_bytes_decoded) = store
            .resolve_launch_context_counted(&LaunchContextQuery {
                project_id: "proj-bound".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: cutoff_prompts,
                base_instructions: String::new(),
                bounds: LaunchBounds {
                    max_decoded_payload_bytes: 100,
                    ..LaunchBounds::default()
                },
            })
            .unwrap();
        assert_eq!(held_bytes_decoded, 0);
        assert!(matches!(
            held_bytes,
            LaunchContextOutcome::Held(LaunchContextHold::LaunchInputExceedsBound { .. })
        ));
    }

    #[test]
    fn old_versus_new_launch_cutoffs_and_deletions_are_respected_without_leaking_to_issue_feeds() {
        let mut store = test_store();
        store.fixture_grant_default_actor("user").unwrap();
        let issue_id = store
            .create(
                "user",
                None,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: "cutoff test".into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )
            .unwrap()
            .issue_id;
        let issue_sub = store
            .open_activity(
                "sk-she-actor",
                IssueQuery {
                    issue_id,
                    state: Some(WorkflowStateId::IMPLEMENT),
                    kind: None,
                },
            )
            .unwrap();
        let actor_sub = store
            .open_actor_activity("sk-she-actor", true, None, None)
            .unwrap();

        let prompt_id = Uuid::from_u128(100);
        let env_global = Uuid::from_u128(101);
        let env_project = Uuid::from_u128(102);

        upsert_prompt(
            &mut store,
            prompt_id,
            0,
            ContextScope::GlobalState {
                state_id: STATE_IMPLEMENT,
            },
            0,
            "guide",
            ("v1 body", true),
        )
        .unwrap();
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: env_global,
                    base_revision: 0,
                    scope: ContextScope::Global,
                    position: 0,
                    name: "MODE".into(),
                    payload: ContextPayload::Env(EnvSpec {
                        value: "global".into(),
                    }),
                },
            )
            .unwrap();
        store
            .upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: env_project,
                    base_revision: 0,
                    scope: ContextScope::Project {
                        project_id: "proj-a".into(),
                    },
                    position: 0,
                    name: "MODE".into(),
                    payload: ContextPayload::Env(EnvSpec {
                        value: "proj-override".into(),
                    }),
                },
            )
            .unwrap();
        let launch_cutoff_1 = store.current_activity_sequence().unwrap();

        // Advance context after launch 1: edit prompt (and move scope), delete project env override.
        upsert_prompt(
            &mut store,
            prompt_id,
            1,
            ContextScope::Global,
            0,
            "guide",
            ("v2 body", true),
        )
        .unwrap();
        store
            .delete_context_item(
                "user",
                DeleteContextItem {
                    item_id: env_project,
                    base_revision: 1,
                },
            )
            .unwrap();
        // Move prompt to unrelated project at rev 3 to test later deletion & scope move isolation.
        let launch_cutoff_2 = store.current_activity_sequence().unwrap();
        upsert_prompt(
            &mut store,
            prompt_id,
            2,
            ContextScope::Project {
                project_id: "proj-b".into(),
            },
            0,
            "guide",
            ("v3 body for proj-b", true),
        )
        .unwrap();
        let launch_cutoff_3 = store.current_activity_sequence().unwrap();

        // Future cutoff is rejected.
        assert!(matches!(
            store.resolve_launch_context(&LaunchContextQuery {
                project_id: "proj-a".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: launch_cutoff_3 + 1,
                base_instructions: String::new(),
                bounds: LaunchBounds::default(),
            }),
            Err(Error::Invalid(_))
        ));

        // Cutoff 1 sees v1 body and project override.
        let LaunchContextOutcome::Resolved(ctx1) = store
            .resolve_launch_context(&LaunchContextQuery {
                project_id: "proj-a".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: launch_cutoff_1,
                base_instructions: String::new(),
                bounds: LaunchBounds::default(),
            })
            .unwrap()
        else {
            panic!("expected resolved ctx1");
        };
        assert_eq!(ctx1.instructions, "v1 body");
        assert_eq!(ctx1.prompts[0].source.revision, 1);
        assert_eq!(ctx1.env[0].value, "proj-override");
        assert_eq!(ctx1.env[0].source.item_id, env_project);

        // Cutoff 2 sees v2 body and falls back to global env because override was deleted.
        let LaunchContextOutcome::Resolved(ctx2) = store
            .resolve_launch_context(&LaunchContextQuery {
                project_id: "proj-a".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: launch_cutoff_2,
                base_instructions: String::new(),
                bounds: LaunchBounds::default(),
            })
            .unwrap()
        else {
            panic!("expected resolved ctx2");
        };
        assert_eq!(ctx2.instructions, "v2 body");
        assert_eq!(ctx2.prompts[0].source.revision, 2);
        assert_eq!(ctx2.env[0].value, "global");
        assert_eq!(ctx2.env[0].source.item_id, env_global);

        // Cutoff 3 for proj-a no longer sees prompt_id because rev 3 moved it to proj-b.
        let LaunchContextOutcome::Resolved(ctx3) = store
            .resolve_launch_context(&LaunchContextQuery {
                project_id: "proj-a".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: launch_cutoff_3,
                base_instructions: String::new(),
                bounds: LaunchBounds::default(),
            })
            .unwrap()
        else {
            panic!("expected resolved ctx3");
        };
        assert_eq!(ctx3.instructions, "");
        assert!(ctx3.prompts.is_empty());

        // Stale edits, kind changes, double deletes, and post-delete edits fail.
        assert!(matches!(
            upsert_prompt(
                &mut store,
                prompt_id,
                2,
                ContextScope::Global,
                0,
                "guide",
                ("stale", true),
            ),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            store.upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: prompt_id,
                    base_revision: 3,
                    scope: ContextScope::Global,
                    position: 0,
                    name: "guide".into(),
                    payload: ContextPayload::Env(EnvSpec { value: "x".into() }),
                },
            ),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            store.delete_context_item(
                "user",
                DeleteContextItem {
                    item_id: env_project,
                    base_revision: 2,
                },
            ),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            store.upsert_context_item(
                "user",
                UpsertContextItem {
                    item_id: env_project,
                    base_revision: 2,
                    scope: ContextScope::Project {
                        project_id: "proj-a".into(),
                    },
                    position: 0,
                    name: "MODE".into(),
                    payload: ContextPayload::Env(EnvSpec {
                        value: "resurrect".into(),
                    }),
                },
            ),
            Err(Error::Conflict(_))
        ));

        // Retained history includes both active and tombstone revisions.
        let deleted_record = store.get_context_item(env_project, None).unwrap();
        assert_eq!(deleted_record.revision, 2);
        assert!(deleted_record.payload.is_none());
        let prior_record = store.get_context_item(env_project, Some(1)).unwrap();
        assert_eq!(prior_record.revision, 1);
        assert!(prior_record.payload.is_some());

        // Non-issue context events do not leak into issue or actor feeds.
        let issue_page = store
            .activity_page(&issue_sub, issue_sub.high_water, None, None, None)
            .unwrap();
        assert!(issue_page.events.is_empty());
        assert!(issue_page.through >= launch_cutoff_3);

        let actor_page = store
            .actor_activity_page(
                &actor_sub,
                actor_sub.high_water,
                launch_cutoff_3,
                None,
                None,
                None,
            )
            .unwrap();
        assert!(actor_page.events.is_empty());
        assert_eq!(actor_page.through, launch_cutoff_3);
    }

    #[test]
    fn required_instruction_overflow_holds_then_releases_after_shortening_at_later_cutoff() {
        let mut store = test_store();
        let req_id = Uuid::from_u128(200);
        let opt_id = Uuid::from_u128(201);

        upsert_prompt(
            &mut store,
            req_id,
            0,
            ContextScope::Global,
            0,
            "required",
            (&"r".repeat(6000), true),
        )
        .unwrap();
        upsert_prompt(
            &mut store,
            opt_id,
            0,
            ContextScope::Global,
            1,
            "optional",
            (&"o".repeat(5000), false),
        )
        .unwrap();
        let cutoff_opt_omitted = store.current_activity_sequence().unwrap();

        let LaunchContextOutcome::Resolved(resolved_omitted) = store
            .resolve_launch_context(&LaunchContextQuery {
                project_id: "p1".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: cutoff_opt_omitted,
                base_instructions: String::new(),
                bounds: LaunchBounds::default(),
            })
            .unwrap()
        else {
            panic!("expected optional prompt omission");
        };
        assert_eq!(resolved_omitted.prompts.len(), 1);
        assert_eq!(resolved_omitted.omitted_prompts.len(), 1);
        assert_eq!(resolved_omitted.omitted_prompts[0].name, "optional");

        // Make optional required -> exceeds 8192 limit -> launch held.
        upsert_prompt(
            &mut store,
            opt_id,
            1,
            ContextScope::Global,
            1,
            "optional",
            (&"o".repeat(5000), true),
        )
        .unwrap();
        let cutoff_held = store.current_activity_sequence().unwrap();
        assert!(matches!(
            store
                .resolve_launch_context(&LaunchContextQuery {
                    project_id: "p1".into(),
                    state_id: STATE_IMPLEMENT,
                    activity_sequence: cutoff_held,
                    base_instructions: String::new(),
                    bounds: LaunchBounds::default(),
                })
                .unwrap(),
            LaunchContextOutcome::Held(LaunchContextHold::RequiredInstructionsExceedBound { .. })
        ));

        // Shorten at rev 3 -> resolves cleanly at new cutoff while old cutoff remains held.
        upsert_prompt(
            &mut store,
            opt_id,
            2,
            ContextScope::Global,
            1,
            "optional",
            ("short", true),
        )
        .unwrap();
        let cutoff_fixed = store.current_activity_sequence().unwrap();
        assert!(matches!(
            store
                .resolve_launch_context(&LaunchContextQuery {
                    project_id: "p1".into(),
                    state_id: STATE_IMPLEMENT,
                    activity_sequence: cutoff_held,
                    base_instructions: String::new(),
                    bounds: LaunchBounds::default(),
                })
                .unwrap(),
            LaunchContextOutcome::Held(_)
        ));
        let LaunchContextOutcome::Resolved(fixed) = store
            .resolve_launch_context(&LaunchContextQuery {
                project_id: "p1".into(),
                state_id: STATE_IMPLEMENT,
                activity_sequence: cutoff_fixed,
                base_instructions: String::new(),
                bounds: LaunchBounds::default(),
            })
            .unwrap()
        else {
            panic!("expected resolved after shortening");
        };
        assert_eq!(fixed.prompts.len(), 2);
        assert!(fixed.omitted_prompts.is_empty());
    }

    #[test]
    fn failed_version_insert_rolls_back_activity_and_item_creation() {
        let mut store = test_store();
        let before: i64 = store
            .db
            .query_row("SELECT count(*) FROM activity", [], |r| r.get(0))
            .unwrap();
        store
            .db
            .execute_batch(
                "CREATE TRIGGER fail_context_version
                 BEFORE INSERT ON context_item_versions
                 BEGIN
                     SELECT RAISE(ABORT, 'fixture rollback');
                 END;",
            )
            .unwrap();
        let item_id = Uuid::from_u128(300);
        assert!(
            upsert_prompt(
                &mut store,
                item_id,
                0,
                ContextScope::Global,
                0,
                "rollback",
                ("should roll back", true),
            )
            .is_err()
        );
        let items: i64 = store
            .db
            .query_row("SELECT count(*) FROM context_items", [], |r| r.get(0))
            .unwrap();
        let activities: i64 = store
            .db
            .query_row("SELECT count(*) FROM activity", [], |r| r.get(0))
            .unwrap();
        assert_eq!((items, activities), (0, before));
    }
}
