#[path = "../src/store/agent_routes.rs"]
mod agent_routes;

use agent_routes::*;
use rusqlite::{Connection, Transaction};
use serde_json::json;
use shunt::claim_lifecycle::IssueStatus::{self, Blocked, Ready};
use shunt_policy::Destination;
use uuid::Uuid;

fn check(
    tx: &Transaction<'_>,
    issue: Uuid,
    project: &str,
    status: IssueStatus,
    observed: Uuid,
) -> rusqlite::Result<Option<Destination>> {
    match inspect(tx, issue, project, status)? {
        RouteView::Routed {
            decision,
            destination,
        } if decision == observed => Ok(Some(destination)),
        _ => Ok(None),
    }
}

const PROJECT: &str = "default";
const WORKFLOW: &str = "30000000-0000-4000-8000-000000000001";
const STATE: &str = "30000000-0000-4000-8000-000000000002";

fn source() -> String {
    source_with_pairs(r#"[{"model":"astra","effort":"high"},{"model":"sol","effort":"medium"}]"#)
}

fn source_with_pairs(pairs_json: &str) -> String {
    format!(
        r#"package shunt.routing

destination := {{"kind":"external_actor","actor":"ci"}} if {{
    input.project.id == "{PROJECT}"
    input.workflow.id == "{WORKFLOW}"
    input.state.id == "{STATE}"
    "ci" in input.issue.labels
}}

destination := {{"kind":"agent","pairs":{pairs_json}}} if {{
    input.project.id == "{PROJECT}"
    input.workflow.id == "{WORKFLOW}"
    input.state.id == "{STATE}"
    input.issue.metadata.agent
}}
"#
    )
}

fn expected_agent_destination() -> Destination {
    Destination::Agent {
        pairs: vec![
            shunt_policy::Choice {
                model: "astra".into(),
                effort: "high".into(),
            },
            shunt_policy::Choice {
                model: "sol".into(),
                effort: "medium".into(),
            },
        ],
    }
}

fn fixture() -> (Connection, Uuid, Uuid) {
    let mut db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    let tx = db.transaction().unwrap();
    tx.execute_batch(include_str!("../src/schema.sql")).unwrap();
    tx.execute(
        "INSERT INTO instance_users(id,active) VALUES ('user',1)",
        [],
    )
    .unwrap();
    tx.execute_batch(include_str!("../src/store/agent_routes.sql"))
        .unwrap();
    tx.execute(
        "INSERT INTO workflow_heads(id,revision) VALUES (?1,2)",
        [WORKFLOW],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO workflow_states(revision,id,kind,name,position) VALUES (2,?1,'active','Implement',0)",
        [STATE],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO workflow_definitions(revision,initial,workflow_id,name) VALUES (2,?1,?2,'Routing fixture')",
        (STATE, WORKFLOW),
    )
    .unwrap();
    tx.execute(
        "INSERT INTO projects(id,name,default_workflow_id) VALUES (?1,?1,?2)",
        (PROJECT, WORKFLOW),
    )
    .unwrap();
    tx.execute("INSERT INTO configured_project(id) VALUES (?)", [PROJECT])
        .unwrap();
    let a = Uuid::from_u128(1);
    let b = Uuid::from_u128(2);
    for (index, id) in [a, b].into_iter().enumerate() {
        tx.execute(
            "INSERT INTO issues(id,task,version,project_id,workflow_id,workflow_state,number)
             VALUES (?1,'fixture',2,?2,?3,?4,?5)",
            (id.to_string(), PROJECT, WORKFLOW, STATE, index + 1),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    (db, a, b)
}

fn policy(db: &Connection, revision: i64, source: &str) {
    db.execute(
        "INSERT INTO routing_policy VALUES (1,?1,?2)
         ON CONFLICT(singleton) DO UPDATE SET revision=excluded.revision,source=excluded.source",
        (revision, source),
    )
    .unwrap();
}

fn work(db: &mut Connection, issue: Uuid, ci: bool) -> Evaluated {
    let labels = if ci { vec!["ci".into()] } else { vec![] };
    let tx = db.transaction().unwrap();
    let evaluation = observe(&tx, issue, PROJECT, Ready, &labels, &json!({"agent":!ci}))
        .unwrap()
        .unwrap();
    tx.commit().unwrap();
    evaluation.evaluate().unwrap()
}

fn route(tx: &Transaction<'_>, issue: Uuid) -> (Uuid, Destination) {
    match inspect(tx, issue, PROJECT, Ready).unwrap() {
        RouteView::Routed {
            decision,
            destination,
        } => (decision, destination),
        state => panic!("expected a destination, got {state:?}"),
    }
}

#[test]
fn same_state_issues_have_distinct_routes_and_only_current_decisions_can_act() {
    let (mut db, a, b) = fixture();
    policy(&db, 1, &source());
    let agent = work(&mut db, a, false);
    assert_eq!(agent.issue(), a);
    assert!(agent.is_agent());
    let external = work(&mut db, b, true);
    assert!(!external.is_agent());
    let tx = db.transaction().unwrap();
    assert!(matches!(
        publish(&tx, PROJECT, Ready, agent).unwrap(),
        Published::Current(Some(_))
    ));
    assert!(matches!(
        publish(&tx, PROJECT, Ready, external).unwrap(),
        Published::Current(Some(_))
    ));
    let (a_decision, a_destination) = route(&tx, a);
    let (b_decision, b_destination) = route(&tx, b);
    assert_eq!(a_destination, expected_agent_destination());
    assert_eq!(
        b_destination,
        Destination::ExternalActor { actor: "ci".into() }
    );
    assert_eq!(
        check(&tx, b, PROJECT, Ready, b_decision).unwrap(),
        Some(b_destination)
    );
    assert_eq!(check(&tx, b, PROJECT, Ready, a_decision).unwrap(), None);
    assert_eq!(check(&tx, a, PROJECT, Blocked, a_decision).unwrap(), None);
    assert_eq!(
        check(&tx, a, "other-project", Ready, a_decision).unwrap(),
        None
    );
    tx.commit().unwrap();
    verify(&db).unwrap();
}

#[test]
fn publication_fences_issue_input_entry_workflow_and_policy_races() {
    for change in [
        "UPDATE issues SET task='changed', version=3 WHERE number=1",
        "UPDATE issues SET state_entry_version=2 WHERE number=1",
        "INSERT INTO workflow_states(revision,id,kind,name,position)
             SELECT 3,id,kind,name,position FROM workflow_states WHERE revision=2;
         INSERT INTO workflow_definitions(revision,initial,workflow_id,name,description)
             SELECT 3,initial,workflow_id,name,description FROM workflow_definitions WHERE revision=2;
         UPDATE workflow_heads SET revision=3 WHERE revision=2",
        "UPDATE routing_policy SET revision=2",
        "DELETE FROM routing_policy",
    ] {
        let (mut db, issue, _) = fixture();
        policy(&db, 1, &source());
        let initial = work(&mut db, issue, false);
        let evaluation = work(&mut db, issue, true);
        let tx = db.transaction().unwrap();
        assert!(matches!(
            publish(&tx, PROJECT, Ready, initial).unwrap(),
            Published::Current(Some(_))
        ));
        let (old, _) = route(&tx, issue);
        tx.execute_batch(change).unwrap();
        assert_eq!(
            publish(&tx, PROJECT, Ready, evaluation).unwrap(),
            Published::Stale,
            "{change}"
        );
        let expected = if change.starts_with("DELETE") {
            Hold::MissingPolicy
        } else {
            Hold::Pending
        };
        assert_eq!(
            inspect(&tx, issue, PROJECT, Ready).unwrap(),
            RouteView::Held(expected),
            "{change}"
        );
        assert_eq!(check(&tx, issue, PROJECT, Ready, old).unwrap(), None);
        let still_stored: String = tx
            .query_row(
                "SELECT decision_id FROM agent_routes WHERE issue_id=?",
                [issue.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(still_stored, old.to_string());
        tx.commit().unwrap();
    }
}

#[test]
fn replay_keeps_identity_and_pair_reordering_publishes_a_new_decision() {
    let (mut db, issue, _) = fixture();
    let program = source();
    policy(&db, 1, &program);
    let first = work(&mut db, issue, false);
    let replay = work(&mut db, issue, false);
    let tx = db.transaction().unwrap();
    assert!(matches!(
        publish(&tx, PROJECT, Ready, first).unwrap(),
        Published::Current(Some(_))
    ));
    let (old, _) = route(&tx, issue);
    assert_eq!(
        publish(&tx, PROJECT, Ready, replay).unwrap(),
        Published::Current(None)
    );
    assert_eq!(route(&tx, issue).0, old);
    policy(&tx, 2, &program);
    assert_eq!(
        inspect(&tx, issue, PROJECT, Ready).unwrap(),
        RouteView::Held(Hold::Pending)
    );
    assert_eq!(check(&tx, issue, PROJECT, Ready, old).unwrap(), None);
    tx.commit().unwrap();

    let refreshed = work(&mut db, issue, false);
    let tx = db.transaction().unwrap();
    assert_eq!(
        publish(&tx, PROJECT, Ready, refreshed).unwrap(),
        Published::Current(None)
    );
    let (new, _) = route(&tx, issue);
    assert_ne!(new, old);
    assert_eq!(check(&tx, issue, PROJECT, Ready, old).unwrap(), None);
    assert_eq!(
        check(&tx, issue, PROJECT, Ready, new).unwrap(),
        Some(expected_agent_destination())
    );
    tx.commit().unwrap();

    let reordered = source_with_pairs(
        r#"[{"model":"sol","effort":"medium"},{"model":"astra","effort":"high"}]"#,
    );
    policy(&db, 3, &reordered);
    let evaluation = work(&mut db, issue, false);
    let tx = db.transaction().unwrap();
    let Published::Current(Some(change)) = publish(&tx, PROJECT, Ready, evaluation).unwrap() else {
        panic!("expected pair reorder to emit membership change");
    };
    assert_eq!(
        change.before.as_ref().unwrap().destination,
        expected_agent_destination()
    );
    let expected_reordered = Destination::Agent {
        pairs: vec![
            shunt_policy::Choice {
                model: "sol".into(),
                effort: "medium".into(),
            },
            shunt_policy::Choice {
                model: "astra".into(),
                effort: "high".into(),
            },
        ],
    };
    assert_eq!(
        change.after.as_ref().unwrap().destination,
        expected_reordered
    );
    let (reordered_id, stored_dest) = route(&tx, issue);
    assert_ne!(reordered_id, new);
    assert_eq!(stored_dest, expected_reordered);
    tx.commit().unwrap();
    verify(&db).unwrap();
}

#[test]
fn missing_and_invalid_policy_hold_ready_issues_and_withdraw_membership_once() {
    let (mut db, issue, _) = fixture();
    let tx = db.transaction().unwrap();
    assert_eq!(
        inspect(&tx, issue, PROJECT, Ready).unwrap(),
        RouteView::Held(Hold::MissingPolicy)
    );
    assert!(
        observe(&tx, issue, PROJECT, Ready, &[], &json!({}))
            .unwrap()
            .is_none()
    );
    policy(&tx, 1, &source());
    tx.commit().unwrap();

    let evaluation = work(&mut db, issue, false);
    let tx = db.transaction().unwrap();
    assert!(matches!(
        publish(&tx, PROJECT, Ready, evaluation).unwrap(),
        Published::Current(Some(_))
    ));
    let (old, _) = route(&tx, issue);
    tx.execute("DELETE FROM routing_policy", []).unwrap();
    assert_eq!(
        inspect(&tx, issue, PROJECT, Ready).unwrap(),
        RouteView::Held(Hold::MissingPolicy)
    );
    assert_eq!(check(&tx, issue, PROJECT, Ready, old).unwrap(), None);
    let exit = withdraw(&tx, issue).unwrap().unwrap();
    assert_eq!(
        exit.before.unwrap().destination,
        expected_agent_destination()
    );
    assert_eq!(exit.after, None);
    assert_eq!(withdraw(&tx, issue).unwrap(), None);
    policy(&tx, 2, "package shunt.routing\ndestination := false");
    tx.commit().unwrap();

    let invalid = work(&mut db, issue, false);
    let tx = db.transaction().unwrap();
    assert_eq!(
        publish(&tx, PROJECT, Ready, invalid).unwrap(),
        Published::Current(None)
    );
    assert_eq!(
        inspect(&tx, issue, PROJECT, Ready).unwrap(),
        RouteView::Held(Hold::Invalid)
    );
    assert_eq!(
        inspect(&tx, issue, PROJECT, Blocked).unwrap(),
        RouteView::Ineligible
    );
    assert_eq!(check(&tx, issue, PROJECT, Ready, old).unwrap(), None);
    tx.commit().unwrap();
}
