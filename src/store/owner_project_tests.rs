//! Private composition of owner collection and UUID detail reads. Startup
//! validates the singleton before this fixture adds a second project.
use super::*;
use crate::issue_list::{IssueList, IssuePage};
use crate::issue_reference::select_project_id;

const OWNER: &str = "test-user";
const SIBLING_ID: &str = "ops-7";
const SIBLING_NAME: &str = "Ops / Night Shift";

fn selected_project(store: &Store, key: &str, selector: &str) -> Result<String> {
    // Keep the actual owner credential gate. Only the set of selectable
    // records differs from the singleton adapter in this private composition.
    store.owner_issue_project(key, None)?;
    let mut rows = store.db.prepare("SELECT id,name FROM projects")?;
    let projects = rows
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let identities: Vec<_> = projects
        .iter()
        .map(|(id, name)| (id.as_str(), name.as_str()))
        .collect();
    select_project_id(selector, &identities)
        .map(str::to_owned)
        .ok_or(Error::Missing)
}

fn list(store: &Store, key: &str, selector: &str, query: Value) -> Result<IssuePage> {
    let project = selected_project(store, key, selector)?;
    store.list_project_issues(&project, serde_json::from_value::<IssueList>(query)?)
}

fn detail(store: &Store, key: &str, selector: &str, issue: Uuid) -> Result<Value> {
    let project = selected_project(store, key, selector)?;
    store.show_in_project(&project, issue)
}

fn create(
    store: &mut Store,
    key: &str,
    selector: &str,
    request: Uuid,
    task: &str,
    workflow_revision: u32,
) -> Result<Created> {
    let project = selected_project(store, key, selector)?;
    store.create_in_project(
        &project,
        CreateIssue {
            workflow_revision: Some(workflow_revision),
            request_id: request,
            task: task.into(),
            blocked_by: Default::default(),
            blocks: Default::default(),
            duplicate_of: None,
        },
    )
}

#[test]
fn private_owner_selection_keeps_numbers_details_cursors_and_receipts_in_project()
-> anyhow::Result<()> {
    let fixture = recovery_tests::Fixture::new();
    let mut store = fixture.open();
    let workflow_id = Uuid::new_v4();
    let state_id = Uuid::new_v4();
    let workflow = store.create_workflow(
        OWNER,
        &serde_json::to_vec(&json!({
            "id": workflow_id, "name": "Backlog fixture", "initial_state_id": state_id,
            "states": [{"id": state_id, "name": "Backlog", "category": "backlog", "position": 0}],
            "transitions": []
        }))?,
    )?;
    let mut tx = store.db.transaction()?;
    project_registry::create(
        &mut tx,
        SIBLING_ID,
        SIBLING_NAME,
        workflow_id,
        workflow.revision,
    )?;
    tx.commit()?;
    project_pause::verify_default_workflow_history(&store.db)?;

    let default = agent_work::PROJECT;
    let request = Uuid::new_v4();
    let local = create(
        &mut store,
        OWNER,
        default,
        request,
        "local issue",
        workflow.revision,
    )?
    .issue_id;
    let sibling = create(
        &mut store,
        OWNER,
        SIBLING_NAME,
        request,
        "sibling issue",
        workflow.revision,
    )?
    .issue_id;
    assert_ne!(local, sibling);
    let mut cursors = Vec::new();
    for (name, id, issue, other, other_issue, task) in [
        (default, default, local, SIBLING_ID, sibling, "local issue"),
        (
            SIBLING_NAME,
            SIBLING_ID,
            sibling,
            default,
            local,
            "sibling issue",
        ),
    ] {
        assert_eq!(
            create(&mut store, OWNER, id, request, task, workflow.revision)?.issue_id,
            issue
        );
        assert!(matches!(
            create(
                &mut store,
                OWNER,
                id,
                request,
                "changed intent",
                workflow.revision
            ),
            Err(Error::Conflict(
                "request ID already used for a different create"
            ))
        ));
        for selector in [name, id] {
            let page = list(&store, OWNER, selector, json!({"number":1}))?;
            assert_eq!(page.items.len(), 1);
            assert_eq!(page.items[0].issue_id, issue.to_string());
            let view = detail(&store, OWNER, selector, issue)?;
            assert_eq!(view["issue_id"], issue.to_string());
            assert_eq!(view["number"], 1);
            assert_eq!(view["task"], task);
            assert!(matches!(
                detail(&store, OWNER, selector, other_issue),
                Err(Error::Missing)
            ));
        }
        let second = create(
            &mut store,
            OWNER,
            id,
            Uuid::new_v4(),
            "second issue",
            workflow.revision,
        )?
        .issue_id;
        let first = list(&store, OWNER, id, json!({"limit":1}))?;
        cursors.push((id, other, first.next_cursor.unwrap(), second));
    }
    for (project, other, cursor, second) in cursors {
        let query = json!({"cursor": cursor});
        assert!(matches!(
            list(&store, OWNER, other, query.clone()),
            Err(Error::Invalid("issue list cursor outside this project"))
        ));
        let next = list(&store, OWNER, project, query)?;
        assert_eq!(next.items.len(), 1);
        assert_eq!(next.items[0].number, 2);
        assert_eq!(next.items[0].issue_id, second.to_string());
    }
    for unknown in ["other", "ops / Night Shift"] {
        assert!(matches!(
            list(&store, OWNER, unknown, json!({"number":1})),
            Err(Error::Missing)
        ));
        assert!(matches!(
            detail(&store, OWNER, unknown, local),
            Err(Error::Missing)
        ));
        assert!(matches!(
            create(
                &mut store,
                OWNER,
                unknown,
                request,
                "local issue",
                workflow.revision
            ),
            Err(Error::Missing)
        ));
    }
    for key in ["test-runner", "ext_test"] {
        for (project, issue) in [(default, local), (SIBLING_NAME, sibling)] {
            assert!(matches!(
                list(&store, key, project, json!({"number":1})),
                Err(Error::Unauthorized)
            ));
            assert!(matches!(
                detail(&store, key, project, issue),
                Err(Error::Unauthorized)
            ));
            assert!(matches!(
                create(
                    &mut store,
                    key,
                    project,
                    request,
                    "local issue",
                    workflow.revision
                ),
                Err(Error::Unauthorized)
            ));
        }
    }
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM issues", [], |row| row
                .get::<_, i64>(0))?,
        4
    );
    assert!(matches!(store.show(OWNER, sibling), Err(Error::Missing)));
    assert!(definitions::verify_heads(&store.db).is_err());
    Ok(())
}
