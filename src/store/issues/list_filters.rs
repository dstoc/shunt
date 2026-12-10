//! Resolve selectors only against the workflow catalog or data already visible in
//! the caller's project. In particular, read-issues is not a catalog grant.
use super::*;

pub(super) struct Filters {
    pub workflow: Option<String>,
    pub state: Option<String>,
}

impl Filters {
    pub(super) fn resolve(
        db: &Connection,
        project: &str,
        catalog: bool,
        query: &IssueList,
    ) -> Result<Self> {
        let workflow = query.workflow.as_deref().map(|selector| {
            let name = definitions::selector_name(selector)?;
            if catalog {
                let id = definitions::resolve_workflow_selector(db, selector)?;
                definitions::workflow_head(db, id)?;
                return Ok(id.to_string());
            }
            let operand = name.map(str::to_owned).unwrap_or_else(|| Uuid::parse_str(selector).unwrap().to_string());
            visible_workflow(db, "SELECT DISTINCT h.id FROM workflow_heads h JOIN workflow_definitions d ON d.revision=h.revision
                WHERE ((?3 AND d.name=?2) OR (NOT ?3 AND h.id=?2))
                AND EXISTS(SELECT 1 FROM issues i WHERE i.project_id=?1 AND i.workflow_id=h.id)
                ORDER BY h.id LIMIT ?4", params![project,operand,name.is_some(),shunt_api::issues::WORKFLOW_CANDIDATE_LIMIT])
        }).transpose()?;
        let state = query.state.as_deref().map(|selector| {
            let name = definitions::selector_name(selector)?;
            if name.is_some() && workflow.is_none() {
                return Err(Error::Invalid("a state name requires --workflow; otherwise use a state UUID"));
            }
            let operand = name.map(str::to_owned).unwrap_or_else(|| Uuid::parse_str(selector).unwrap().to_string());
            if catalog {
                if let Some(workflow) = workflow.as_ref() {
                    if name.is_some() {
                        return definitions::resolve_state_selector(db,workflow,selector);
                    }
                }
                return lookup_visible(db,"SELECT DISTINCT s.id FROM current_workflow_states s
                    WHERE (?1 IS NULL OR s.workflow_id=?1) AND s.id=?2 LIMIT 2",params![workflow,operand]);
            }
            lookup_visible(db, "SELECT DISTINCT s.id FROM workflow_heads h JOIN workflow_states s ON s.revision=h.revision
                WHERE (?2 IS NULL OR h.id=?2) AND ((?4 AND s.name=?3) OR (NOT ?4 AND s.id=?3))
                AND EXISTS(SELECT 1 FROM issues i WHERE i.project_id=?1 AND i.workflow_id=h.id AND i.workflow_state=s.id)
                ORDER BY s.id LIMIT 2",params![project,workflow,operand,name.is_some()])
        }).transpose()?;
        Ok(Self { workflow, state })
    }
}

fn visible_workflow(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<String> {
    let mut stmt = db.prepare(sql)?;
    let ids = stmt
        .query_map(params, |r| r.get::<_, String>(0))?
        .map(|s| parse_id(&s?))
        .collect::<Result<Vec<_>>>()?;
    match ids.as_slice() {
        [] => Err(Error::MissingWorkflow),
        [id] => Ok(id.to_string()),
        _ => Err(definitions::ambiguous_workflow(ids)),
    }
}
fn lookup_visible(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<String> {
    let mut stmt = db.prepare(sql)?;
    let mut rows = stmt.query(params)?;
    let id = rows.next()?.ok_or(Error::MissingWorkflow)?.get(0)?;
    if rows.next()?.is_some() {
        return Err(Error::Conflict("state name is ambiguous; use its UUID"));
    }
    Ok(id)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::recovery_tests::Fixture;
    use shunt::workflow::WorkflowStateId;

    #[test]
    fn visibility_and_effective_status_are_independent_and_combine_before_paging()
    -> anyhow::Result<()> {
        let fixture = Fixture::new();
        let store = fixture.open();
        let project = agent_work::PROJECT;
        let ids: Vec<_> = (0..6).map(|_| Uuid::new_v4().to_string()).collect();
        for (n, id) in ids.iter().enumerate() {
            store.db.execute(
                "INSERT INTO issues(number,id,task) VALUES(?,?,?)",
                params![(n + 1) as i64, id, "fixture"],
            )?;
        }
        store.db.execute(
            "UPDATE issues SET workflow_state=? WHERE number IN (2,4)",
            [WorkflowStateId::DONE.as_str()],
        )?;
        store.db.execute(
            "UPDATE issues SET duplicate_of=? WHERE number IN (3,4)",
            [&ids[0]],
        )?;
        store.db.execute(
            "INSERT INTO issue_blockers(dependent,prerequisite) VALUES(?,?)",
            params![ids[4], ids[0]],
        )?;
        store
            .db
            .execute("UPDATE issues SET manually_parked=1 WHERE number=6", [])?;
        let list = |q: Value| -> Result<_> {
            store.list_project_issues(project, serde_json::from_value(q)?)
        };
        let numbers =
            |q: Value| -> Result<Vec<_>> { Ok(list(q)?.items.iter().map(|i| i.number).collect()) };
        assert_eq!(numbers(json!({}))?, [1, 5, 6]);
        assert_eq!(numbers(json!({"include_duplicates":true}))?, [1, 3, 5, 6]);
        assert_eq!(numbers(json!({"include_terminal":true}))?, [1, 2, 5, 6]);
        assert_eq!(numbers(json!({"effective_status":"terminal"}))?, []);
        assert_eq!(
            numbers(
                json!({"include_terminal":true,"include_duplicates":true,"effective_status":"terminal"})
            )?,
            [2, 4]
        );
        let first = list(json!({"limit":1}))?;
        let row = &first.items[0];
        assert_eq!(
            numbers(
                json!({"workflow":row.workflow_name,"state":row.workflow_state_name,"effective_status":"blocked"})
            )?,
            [5]
        );
        assert_eq!(
            numbers(
                json!({"workflow":row.workflow_id,"state":row.workflow_state,"effective_status":"parked"})
            )?,
            [6]
        );
        assert!(list(json!({"state":row.workflow_state_name})).is_err());
        let token = first.next_cursor.unwrap();
        assert!(list(json!({"cursor":token,"include_terminal":true})).is_err());
        assert!(list(json!({"cursor":token,"effective_status":"blocked"})).is_err());
        assert_eq!(numbers(json!({"cursor":token}))?, [5, 6]);
        assert!(store.show("test-user", Uuid::parse_str(&ids[3])?).is_ok());
        Ok(())
    }
}
