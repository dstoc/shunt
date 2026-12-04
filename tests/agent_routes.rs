#[path = "../src/store/agent_routes.rs"]
mod agent_routes;

use agent_routes::*;
use rusqlite::{Connection, Transaction};
use serde_json::json;
use shunt::claim_lifecycle::IssueStatus::{Blocked, Ready};
use shunt_policy::Destination;
use uuid::Uuid;

const PROJECT: &str = "project-fixture";
const SOURCE: &str = r#"package shunt.routing

destination := {"kind":"external_actor","actor":"ci"} if {
    input.project.id == "project-fixture"
    input.workflow.id == "default"
    input.state.id == "implement"
    "ci" in input.issue.labels
}

destination := {"kind":"agent"} if {
    input.project.id == "project-fixture"
    input.workflow.id == "default"
    input.state.id == "implement"
    input.issue.metadata.agent
}
"#;

fn fixture() -> (Connection, Uuid, Uuid) {
    let mut db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    let tx = db.transaction().unwrap();
    tx.execute_batch(include_str!("../src/schema.sql")).unwrap();
    tx.execute_batch(include_str!("../src/store/agent_routes.sql"))
        .unwrap();
    tx.commit().unwrap();
    let a = Uuid::from_u128(1);
    let b = Uuid::from_u128(2);
    for id in [a, b] {
        db.execute(
            "INSERT INTO issues(id,task) VALUES (?,'fixture')",
            [id.to_string()],
        )
        .unwrap();
    }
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
    policy(&db, 1, SOURCE);
    let agent = work(&mut db, a, false);
    let external = work(&mut db, b, true);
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
    assert_eq!(a_destination, Destination::Agent);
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
}

#[test]
fn publication_fences_issue_input_entry_workflow_and_policy_races() {
    for change in [
        "UPDATE issues SET task='changed', version=2 WHERE number=1",
        "UPDATE issues SET state_entry_version=2, version=2 WHERE number=1",
        "INSERT INTO workflow_states VALUES (3,'implement','work');
         INSERT INTO workflow_definitions VALUES (3,'implement','default');
         UPDATE workflow_heads SET revision=3",
        "UPDATE routing_policy SET revision=2",
        "DELETE FROM routing_policy",
    ] {
        let (mut db, issue, _) = fixture();
        policy(&db, 1, SOURCE);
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
fn replay_keeps_identity_and_same_membership_refresh_is_silent() {
    let (mut db, issue, _) = fixture();
    policy(&db, 1, SOURCE);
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
    policy(&tx, 2, SOURCE);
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
        Some(Destination::Agent)
    );
    tx.commit().unwrap();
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
    policy(&tx, 1, SOURCE);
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
    assert_eq!(exit.before.unwrap().destination, Destination::Agent);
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
