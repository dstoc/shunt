use super::*;

const PAGE_SIZE: usize = 32;

fn live_scope(tx: &Transaction<'_>, scope: &ContextScope) -> Result<()> {
    scope.validate().map_err(Error::Invalid)?;
    let (project, state) = scope.as_ids();
    if let Some(project) = project {
        let exists = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM configured_project WHERE id=?)",
            [project],
            |row| row.get::<_, bool>(0),
        )?;
        if !exists {
            return Err(Error::Invalid("unknown context project"));
        }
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

#[derive(serde::Serialize)]
pub(crate) struct ContextPage {
    items: Vec<ContextRevisionReceipt>,
    next_cursor: Option<String>,
}

fn cursor(value: &str, high_water: i64) -> Result<(i64, &str)> {
    let invalid = || Error::Invalid("invalid context list cursor");
    let (sequence, id) = value.split_once(':').ok_or_else(invalid)?;
    let sequence = sequence
        .parse::<i64>()
        .ok()
        .filter(|sequence| (0..=high_water).contains(sequence))
        .ok_or_else(invalid)?;
    parse_canonical_uuid(id).ok_or_else(invalid)?;
    Ok((sequence, id))
}

impl Store {
    pub(crate) fn owner_context_list(&self, key: &str, after: Option<&str>) -> Result<ContextPage> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let high_water = activity::high_water(&self.db)?;
        let (sequence, after) = match after {
            Some(after) => cursor(after, high_water)?,
            None => (high_water, ""),
        };
        let mut query = self.db.prepare(
            "SELECT i.id,i.kind,v.revision,v.activity_sequence,v.project_id,v.state_id,
                    v.position,v.name,v.content_bytes IS NULL
             FROM context_items i
             JOIN context_item_versions v ON v.item_id=i.id AND v.revision=(
                 SELECT latest.revision FROM context_item_versions latest
                 WHERE latest.item_id=i.id AND latest.activity_sequence<=?1
                 ORDER BY latest.activity_sequence DESC LIMIT 1
             )
             WHERE i.id>?2 ORDER BY i.id LIMIT ?3",
        )?;
        let mut rows = query.query(params![sequence, after, PAGE_SIZE + 1])?;
        let mut items = Vec::with_capacity(PAGE_SIZE);
        while let Some(row) = rows.next()? {
            if items.len() == PAGE_SIZE {
                let next = items
                    .last()
                    .map(|item: &ContextRevisionReceipt| format!("{sequence}:{}", item.item_id));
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
        item: Uuid,
        revision: Option<i64>,
    ) -> Result<ContextItemRecord> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        get_context_item(&self.db, item, revision)
    }

    pub(crate) fn owner_context_put(
        &mut self,
        key: &str,
        edit: UpsertContextItem,
    ) -> Result<ContextRevisionReceipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        restore::allow_work(&tx)?;
        live_scope(&tx, &edit.scope)?;
        let receipt = upsert_in(&tx, "user", edit)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn owner_context_delete(
        &mut self,
        key: &str,
        delete: DeleteContextItem,
    ) -> Result<ContextRevisionReceipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        restore::allow_work(&tx)?;
        let receipt = delete_in(&tx, "user", delete, |scope| live_scope(&tx, scope))?;
        tx.commit()?;
        Ok(receipt)
    }
}
