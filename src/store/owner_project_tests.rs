//! Private composition of owner collection and UUID detail reads. Startup
//! validates the singleton before this fixture adds a second project.
use super::*;
use crate::issue_list::{IssueList, IssuePage};

const OWNER: &str = "test-user";
const SIBLING_ID: &str = "ops-7";
const SIBLING_NAME: &str = "Ops / Night Shift";

fn selected_project(store: &Store, key: &str, selector: &str) -> Result<String> {
    store
        .owner_registry_project(key, selector)
        .map(str::to_owned)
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
) -> Result<Created> {
    let project = selected_project(store, key, selector)?;
    store.create_in_project(
        &project,
        CreateIssue {
            workflow_id: None,
            request_id: request,
            title: task.into(),
            description: None,
            blocked_by: Default::default(),
            blocks: Default::default(),
            parent: None,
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
    let local = create(&mut store, OWNER, default, request, "local issue")?.issue_id;
    let sibling = create(&mut store, OWNER, SIBLING_ID, request, "sibling issue")?.issue_id;
    assert_ne!(local, sibling);
    let mut cursors = Vec::new();
    for (id, issue, other, other_issue, task) in [
        (default, local, SIBLING_ID, sibling, "local issue"),
        (SIBLING_ID, sibling, default, local, "sibling issue"),
    ] {
        assert_eq!(
            create(&mut store, OWNER, id, request, task)?.issue_id,
            issue
        );
        assert!(matches!(
            create(&mut store, OWNER, id, request, "changed intent"),
            Err(Error::Conflict(
                "request ID already used for a different create"
            ))
        ));
        {
            let selector = id;
            let page = list(&store, OWNER, selector, json!({"number":1}))?;
            assert_eq!(page.items.len(), 1);
            assert_eq!(page.items[0].issue_id, issue.to_string());
            let view = detail(&store, OWNER, selector, issue)?;
            assert_eq!(view["issue_id"], issue.to_string());
            assert_eq!(view["number"], 1);
            assert_eq!(view["title"], task);
            assert!(matches!(
                detail(&store, OWNER, selector, other_issue),
                Err(Error::Missing)
            ));
        }
        let second = create(&mut store, OWNER, id, Uuid::new_v4(), "second issue")?.issue_id;
        let first = list(&store, OWNER, id, json!({"limit":1}))?;
        cursors.push((id, other, first.next_cursor.unwrap(), second));
    }
    for (project, other, cursor, second) in cursors {
        let query = json!({"cursor": cursor});
        assert!(matches!(
            list(&store, OWNER, other, query.clone()),
            Err(Error::Invalid(
                "issue list cursor outside this project or filter"
            ))
        ));
        let next = list(&store, OWNER, project, query)?;
        assert_eq!(next.items.len(), 1);
        assert_eq!(next.items[0].number, 2);
        assert_eq!(next.items[0].issue_id, second.to_string());
    }
    for unknown in ["other", SIBLING_NAME, "ops / Night Shift"] {
        assert!(matches!(
            list(&store, OWNER, unknown, json!({"number":1})),
            Err(Error::Missing)
        ));
        assert!(matches!(
            detail(&store, OWNER, unknown, local),
            Err(Error::Missing)
        ));
        assert!(matches!(
            create(&mut store, OWNER, unknown, request, "local issue"),
            Err(Error::Missing)
        ));
    }
    for key in ["test-runner", "sk-she-test"] {
        for (project, issue) in [(default, local), (SIBLING_ID, sibling)] {
            assert!(matches!(
                list(&store, key, project, json!({"number":1})),
                Err(Error::Unauthorized)
            ));
            assert!(matches!(
                detail(&store, key, project, issue),
                Err(Error::Unauthorized)
            ));
            assert!(matches!(
                create(&mut store, key, project, request, "local issue"),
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
    Ok(())
}
