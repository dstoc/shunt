use super::*;
use project_maintenance::{
    Capability, Maintainer, authorize_project_read, authorize_shared_context_read,
};

const PAGE_SIZE: usize = 32;

fn live_scope(
    tx: &Transaction<'_>,
    selected: &str,
    scope: &ContextScope,
    integration: bool,
) -> Result<()> {
    scope.validate().map_err(Error::Invalid)?;
    let (project, state) = scope.as_ids();
    if !writable_scope(selected, project, integration) {
        return Err(Error::Invalid(
            "context scope does not match selected project",
        ));
    }
    if let Some(state) = state {
        let exists = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM current_workflow_states WHERE id=?)",
            [canonical_uuid(state)],
            |row| row.get::<_, bool>(0),
        )?;
        if !exists {
            return Err(Error::Invalid("unknown current workflow state"));
        }
    }
    Ok(())
}

// Shared items are writable through the configured adapter. A sibling
// selection can read shared revisions but can only write its own.
fn writable_scope(selected: &str, project: Option<&str>, integration: bool) -> bool {
    project.map_or(!integration && selected == agent_work::PROJECT, |id| {
        id == selected
    })
}

fn visible_head(
    tx: &Transaction<'_>,
    item: Uuid,
    project: &str,
    integration: bool,
) -> Result<Option<Option<String>>> {
    let scope: Option<Option<String>> = tx.query_row(
        "SELECT project_id FROM context_item_versions WHERE item_id=?1 ORDER BY revision DESC LIMIT 1",
        [canonical_uuid(item)], |row| row.get(0),
    ).optional()?;
    if scope
        .as_ref()
        .is_some_and(|scope| !writable_scope(project, scope.as_deref(), integration))
    {
        return Err(Error::Missing);
    }
    Ok(scope)
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct ContextPage {
    items: Vec<ContextRevisionReceipt>,
    next_cursor: Option<String>,
}

fn cursor<'a>(
    db: &Connection,
    read: ReadScope<'_>,
    value: &'a str,
    high_water: i64,
) -> Result<(i64, &'a str)> {
    let invalid = || Error::Invalid("invalid context list cursor");
    let (scope, rest) = value.split_once(':').ok_or_else(invalid)?;
    if scope != read.cursor_scope() {
        return Err(invalid());
    }
    let (sequence, rest) = rest.split_once(':').ok_or_else(invalid)?;
    let (id, revision) = rest.split_once(':').ok_or_else(invalid)?;
    let sequence = sequence
        .parse::<i64>()
        .ok()
        .filter(|sequence| (0..=high_water).contains(sequence))
        .ok_or_else(invalid)?;
    parse_canonical_uuid(id).ok_or_else(invalid)?;
    let revision: i64 = revision.parse().map_err(|_| invalid())?;
    let visible: Option<bool> = db
        .query_row(
            "SELECT revision=?4 AND coalesce((project_id IS NULL AND ?5) OR project_id=?3, false)
         FROM context_item_versions WHERE item_id=?2 AND activity_sequence<=?1
         ORDER BY activity_sequence DESC LIMIT 1",
            params![sequence, id, read.project, revision, read.include_shared],
            |row| row.get(0),
        )
        .optional()?;
    if visible != Some(true) {
        return Err(invalid());
    }
    Ok((sequence, id))
}

impl Store {
    pub(crate) fn owner_context_list(
        &self,
        key: &str,
        project: Option<&str>,
        after: Option<&str>,
    ) -> Result<ContextPage> {
        let tx = self.db.unchecked_transaction()?;
        let member = authorize_project_read(&tx, &self.keys, key, project, Capability::Context)?;
        let scope = ReadScope::project(project.unwrap_or(agent_work::PROJECT), member);
        Self::context_page_in(&tx, scope, after)
    }

    pub(crate) fn shared_context_list(
        &self,
        key: &str,
        after: Option<&str>,
    ) -> Result<ContextPage> {
        let tx = self.db.unchecked_transaction()?;
        authorize_shared_context_read(&tx, &self.keys, key)?;
        Self::context_page_in(&tx, ReadScope::SHARED, after)
    }

    fn context_page_in(
        db: &Connection,
        scope: ReadScope<'_>,
        after: Option<&str>,
    ) -> Result<ContextPage> {
        let high_water = activity::high_water(db)?;
        let (sequence, after) = match after {
            Some(after) => cursor(db, scope, after, high_water)?,
            None => (high_water, ""),
        };
        let mut query = db.prepare(
            "SELECT i.id,i.kind,v.revision,v.activity_sequence,v.project_id,v.state_id,
                    v.position,v.name,v.content_bytes IS NULL
             FROM context_items i
             JOIN context_item_versions v ON v.item_id=i.id AND v.revision=(
                 SELECT latest.revision FROM context_item_versions latest
                 WHERE latest.item_id=i.id AND latest.activity_sequence<=?1
                 ORDER BY latest.activity_sequence DESC LIMIT 1
             )
             WHERE i.id>?2 AND ((v.project_id IS NULL AND ?5) OR v.project_id=?3)
             ORDER BY i.id LIMIT ?4",
        )?;
        let mut rows = query.query(params![
            sequence,
            after,
            scope.project,
            PAGE_SIZE + 1,
            scope.include_shared
        ])?;
        let mut items = Vec::with_capacity(PAGE_SIZE);
        while let Some(row) = rows.next()? {
            if items.len() == PAGE_SIZE {
                let next = items.last().map(|item: &ContextRevisionReceipt| {
                    format!(
                        "{}:{sequence}:{}:{}",
                        scope.cursor_scope(),
                        item.item_id,
                        item.revision
                    )
                });
                return Ok(ContextPage {
                    items,
                    next_cursor: next,
                });
            }
            let kind: String = row.get(1)?;
            let state = row
                .get::<_, Option<String>>(5)?
                .as_deref()
                .map(parse_stored_uuid)
                .transpose()?;
            items.push(ContextRevisionReceipt {
                item_id: parse_stored_uuid(&row.get::<_, String>(0)?)?,
                kind: ContextKind::parse(&kind)
                    .ok_or(Error::Invalid("invalid stored context kind"))?,
                revision: row.get(2)?,
                activity_sequence: row.get(3)?,
                scope: ContextScope::from_ids(row.get(4)?, state),
                position: row.get(6)?,
                name: row.get(7)?,
                deleted: row.get(8)?,
            });
        }
        Ok(ContextPage {
            items,
            next_cursor: None,
        })
    }

    pub(crate) fn owner_context_show(
        &self,
        key: &str,
        project: Option<&str>,
        item: Uuid,
        revision: Option<i64>,
    ) -> Result<ContextItemRecord> {
        let tx = self.db.unchecked_transaction()?;
        let member = authorize_project_read(&tx, &self.keys, key, project, Capability::Context)?;
        let scope = ReadScope::project(project.unwrap_or(agent_work::PROJECT), member);
        get_context_item_scoped(&tx, item, revision, Some(scope))
    }

    pub(crate) fn shared_context_show(
        &self,
        key: &str,
        item: Uuid,
        revision: Option<i64>,
    ) -> Result<ContextItemRecord> {
        let tx = self.db.unchecked_transaction()?;
        authorize_shared_context_read(&tx, &self.keys, key)?;
        get_context_item_scoped(&tx, item, revision, Some(ReadScope::SHARED))
    }

    pub(crate) fn owner_context_put(
        &mut self,
        key: &str,
        project: Option<&str>,
        edit: UpsertContextItem,
    ) -> Result<ContextRevisionReceipt> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let writer = Maintainer::authorize(&tx, &self.keys, key, project, Capability::Context)?;
        let project = project.unwrap_or(agent_work::PROJECT);
        restore::allow_work(&tx)?;
        let previous = visible_head(&tx, edit.item_id, project, writer.integration())?;
        if previous.is_none() && edit.base_revision != 0 {
            return Err(Error::Missing);
        }
        live_scope(&tx, project, &edit.scope, writer.integration())?;
        if let Some(destination) = edit.scope.as_ids().0 {
            project_archive::allow_write(&tx, destination)?;
        }
        if let Some(Some(previous)) = previous {
            project_archive::allow_write(&tx, &previous)?;
        }
        let receipt = upsert_in(&tx, writer.actor(), edit)?;
        writer.record(&tx, receipt.activity_sequence)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn owner_context_delete(
        &mut self,
        key: &str,
        project: Option<&str>,
        delete: DeleteContextItem,
    ) -> Result<ContextRevisionReceipt> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let writer = Maintainer::authorize(&tx, &self.keys, key, project, Capability::Context)?;
        let project = project.unwrap_or(agent_work::PROJECT);
        restore::allow_work(&tx)?;
        if visible_head(&tx, delete.item_id, project, writer.integration())?.is_none() {
            return Err(Error::Missing);
        }
        let receipt = delete_in(&tx, writer.actor(), delete, |scope| {
            live_scope(&tx, project, scope, writer.integration())?;
            if let Some(local) = scope.as_ids().0 {
                project_archive::allow_write(&tx, local)?;
            }
            Ok(())
        })?;
        writer.record(&tx, receipt.activity_sequence)?;
        tx.commit()?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::recovery_tests::Fixture;
    use shunt::context::PromptSpec;

    #[test]
    fn owner_context_scope_follows_the_selected_revision_and_cursor() -> Result<()> {
        const USER: &str = "test-user";
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM configured_project JOIN projects USING(id)",
            [],
        )?;
        let state_id = parse_id(WorkflowStateId::IMPLEMENT.as_str())?;
        let local = ContextScope::ProjectState {
            project_id: agent_work::PROJECT.into(),
            state_id,
        };
        let sibling = ContextScope::ProjectState {
            project_id: "sibling".into(),
            state_id,
        };
        let edit = |id, base_revision, scope| UpsertContextItem {
            item_id: Uuid::from_u128(id),
            base_revision,
            scope,
            position: 0,
            name: "fixture".into(),
            payload: ContextPayload::Prompt(PromptSpec {
                body: "fixture text".into(),
                required: true,
            }),
        };
        for id in 1..=33 {
            store.owner_context_put(USER, None, edit(id, 0, local.clone()))?;
        }
        store.owner_context_put(USER, None, edit(34, 0, ContextScope::Global))?;
        store.owner_context_put(
            USER,
            None,
            edit(35, 0, ContextScope::GlobalState { state_id }),
        )?;
        for id in 100..=132 {
            store.upsert_context_item("user", edit(id, 0, sibling.clone()))?;
        }
        let current = store.owner_context_list(USER, None, None)?;
        assert_eq!(
            current
                .items
                .iter()
                .map(|item| item.item_id)
                .collect::<Vec<_>>(),
            (1..=32).map(Uuid::from_u128).collect::<Vec<_>>()
        );
        let anchor = current.next_cursor.unwrap();
        let foreign = store
            .owner_context_list(USER, Some("sibling"), None)?
            .next_cursor
            .unwrap();
        let relabeled = foreign.replacen("sibling:", &format!("{}:", agent_work::PROJECT), 1);
        let wrong_revision = format!("{}:2", anchor.rsplit_once(':').unwrap().0);
        for cursor in [&foreign, &relabeled, &wrong_revision] {
            assert!(matches!(
                store.owner_context_list(USER, None, Some(cursor)),
                Err(Error::Invalid(_))
            ));
        }

        for id in [32, 33] {
            store.upsert_context_item("user", edit(id, 1, sibling.clone()))?;
        }
        let continued = store.owner_context_list(USER, None, Some(&anchor))?;
        assert_eq!(
            continued
                .items
                .iter()
                .map(|item| (item.item_id, item.revision))
                .collect::<Vec<_>>(),
            (33..=35)
                .map(|id| (Uuid::from_u128(id), 1))
                .collect::<Vec<_>>()
        );
        let fresh = store.owner_context_list(USER, None, None)?;
        assert_eq!(fresh.items.last().unwrap().item_id, Uuid::from_u128(34));
        let tail = store.owner_context_list(USER, None, fresh.next_cursor.as_deref())?;
        assert_eq!(tail.items.len(), 1);
        assert_eq!(tail.items[0].item_id, Uuid::from_u128(35));
        assert_eq!(
            store
                .owner_context_show(USER, None, Uuid::from_u128(33), Some(1))?
                .scope,
            local
        );
        for (id, revision) in [
            (33, None),
            (33, Some(2)),
            (100, None),
            (100, Some(1)),
            (200, None),
        ] {
            assert!(matches!(
                store.owner_context_show(USER, None, Uuid::from_u128(id), revision),
                Err(Error::Missing)
            ));
        }

        let before = activity::high_water(&store.db)?;
        for id in [33, 200] {
            for base in [-1, 1, 2] {
                assert!(matches!(
                    store.owner_context_put(USER, None, edit(id, base, ContextScope::Global)),
                    Err(Error::Missing)
                ));
                assert!(matches!(
                    store.owner_context_delete(
                        USER,
                        None,
                        DeleteContextItem {
                            item_id: Uuid::from_u128(id),
                            base_revision: base
                        }
                    ),
                    Err(Error::Missing)
                ));
            }
        }
        assert!(matches!(
            store.owner_context_put(USER, None, edit(33, 0, ContextScope::Global)),
            Err(Error::Missing)
        ));
        assert!(matches!(
            store.owner_context_put(USER, None, edit(201, 0, sibling)),
            Err(Error::Invalid(_))
        ));
        assert_eq!(activity::high_water(&store.db)?, before);
        assert_eq!(
            store
                .owner_context_put(USER, None, edit(34, 1, local))?
                .revision,
            2
        );
        assert_eq!(
            store
                .owner_context_put(USER, None, edit(34, 2, ContextScope::Global))?
                .revision,
            3
        );
        assert_eq!(
            store
                .owner_context_delete(
                    USER,
                    None,
                    DeleteContextItem {
                        item_id: Uuid::from_u128(34),
                        base_revision: 3,
                    },
                )?
                .revision,
            4
        );
        Ok(())
    }
}
