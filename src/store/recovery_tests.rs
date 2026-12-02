use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

const USER: &str = "test-user";
const RUNNER: &str = "test-runner";

struct Fixture {
    dir: tempfile::TempDir,
    now: Arc<AtomicI64>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            now: Arc::new(AtomicI64::new(1000)),
        }
    }
    fn at(&self, second: i64) {
        self.now.store(1000 + second, Ordering::SeqCst);
    }
    fn open(&self) -> Store {
        let clock = self.now.clone();
        Store::open_at(
            &self.dir.path().join("db"),
            Keys::new(&"ab".repeat(32), USER, RUNNER, None).unwrap(),
            Ok(Repository {
                path: "/fixture".into(),
                revision: "main".into(),
                commit: "test".into(),
            }),
            String::new(),
            Box::new(move || clock.load(Ordering::SeqCst)),
        )
        .unwrap()
    }
}

fn issue(s: &mut Store) -> Uuid {
    s.create(
        USER,
        CreateIssue {
            request_id: Uuid::new_v4(),
            task: "verify recovery".into(),
        },
    )
    .unwrap()
    .issue_id
}
fn claim(s: &mut Store) -> Assignment {
    s.assignment(RUNNER, FIXED_CHOICE).unwrap().unwrap()
}
fn start(s: &mut Store, a: &Assignment) -> Uuid {
    let execution_id = Uuid::new_v4();
    s.start(a.run_id, &a.run_key, Start { execution_id })
        .unwrap();
    execution_id
}
fn report(s: &mut Store, a: &Assignment, execution_id: Uuid, observation: Ownership) -> Directive {
    s.ownership(
        a.run_id,
        RUNNER,
        OwnershipReport {
            execution_id,
            observation,
        },
    )
    .unwrap()
}
fn finish() -> Finish {
    Finish {
        process: ProcessResult::Exited {
            code: 0,
            revision: "test".into(),
        },
        usage: Some(json!({"input_tokens":11})),
    }
}
fn events(s: &Store, kind: &str) -> usize {
    s.db.query_row("SELECT count(*) FROM activity WHERE kind=?", [kind], |r| {
        r.get(0)
    })
    .unwrap()
}

#[test]
fn unacknowledged_deadline_and_backoff_are_durable() {
    let f = Fixture::new();
    let mut s = f.open();
    let id = issue(&mut s);
    let a = claim(&mut s);
    f.at(299);
    assert_eq!(claim(&mut s).run_id, a.run_id);
    f.at(300);
    assert!(matches!(
        s.start(
            a.run_id,
            &a.run_key,
            Start {
                execution_id: Uuid::new_v4()
            }
        ),
        Err(Error::Unauthorized)
    ));
    let v = s.show(USER, id).unwrap();
    assert_eq!(v["run"]["recovery"], "launch_timeout");
    assert_eq!(v["run"]["stop_pending"], false);
    assert_eq!(v["strikes"], 0);
    assert!(v["run"]["result"].is_null());
    assert_eq!(events(&s, "run_finished"), 1);
    drop(s);
    f.at(599);
    let mut s = f.open();
    assert!(s.assignment(RUNNER, FIXED_CHOICE).unwrap().is_none());
    f.at(600);
    let b = claim(&mut s);
    assert_ne!(a.run_id, b.run_id);
    assert!(a.run_key != b.run_key);
    assert_eq!(
        s.show(USER, id).unwrap()["previous_attempts"][0]["id"],
        a.run_id.to_string()
    );
    assert!(s.launch(a.run_id, &a.run_key).is_err());
    let version = s.show(USER, id).unwrap()["version"].as_i64().unwrap();
    assert!(matches!(
        s.run_complete(
            a.run_id,
            &a.run_key,
            Complete {
                base_version: version
            }
        ),
        Err(Error::Unauthorized)
    ));
    assert_eq!(s.show(USER, id).unwrap()["version"], version);
    assert_eq!(events(&s, "issue_transitioned"), 0);
    assert_eq!(events(&s, "run_assigned"), 2);
}

#[test]
fn only_exact_live_owner_renews_a_quiet_execution() {
    let f = Fixture::new();
    let mut s = f.open();
    let first = issue(&mut s);
    let a = claim(&mut s);
    let owner = start(&mut s, &a);
    let second = issue(&mut s);
    let version = s.show(USER, first).unwrap()["version"].clone();
    for t in [299, 598] {
        f.at(t);
        assert!(report(&mut s, &a, owner, Ownership::Live) == Directive::Continue);
    }
    assert_eq!(s.show(USER, first).unwrap()["version"], version);
    assert_eq!(events(&s, "run_started"), 1);
    f.at(897);
    assert!(report(&mut s, &a, Uuid::new_v4(), Ownership::Live) == Directive::Stop);
    assert!(
        s.ownership(
            a.run_id,
            &a.run_key,
            OwnershipReport {
                execution_id: owner,
                observation: Ownership::Live
            }
        )
        .is_err()
    );
    assert!(s.launch(a.run_id, &a.run_key).is_ok());
    f.at(898);
    assert!(s.finish(a.run_id, &a.run_key, finish()).is_err());
    let v = s.show(USER, first).unwrap();
    assert_eq!(v["run"]["recovery"], "interrupted");
    assert_eq!(v["strikes"], 0);
    assert_eq!(v["run"]["stop_pending"], true);
    assert!(v["run"]["result"].is_null());
    assert!(
        s.show(USER, second).unwrap()["hold_reason"]
            .as_str()
            .unwrap()
            .contains("local stop")
    );
    assert!(s.assignment(RUNNER, FIXED_CHOICE).unwrap().is_none());
    report(&mut s, &a, Uuid::new_v4(), Ownership::Stopped);
    assert_eq!(s.holds(RUNNER).unwrap(), [a.run_id.to_string()]);
    for _ in 0..2 {
        report(&mut s, &a, owner, Ownership::Stopped);
    }
    assert_eq!(events(&s, "run_finished"), 1);
    assert_eq!(events(&s, "local_stop_verified"), 1);
    assert_ne!(claim(&mut s).run_id, a.run_id);
}

#[test]
fn outage_grants_one_persisted_reconciliation_window() {
    let f = Fixture::new();
    let mut s = f.open();
    let first = issue(&mut s);
    let a = claim(&mut s);
    let owner = start(&mut s, &a);
    drop(s);
    f.at(900);
    let s = f.open();
    assert_eq!(s.show(USER, first).unwrap()["run"]["phase"], "running");
    drop(s);
    f.at(1199);
    let mut s = f.open();
    assert!(s.launch(a.run_id, &a.run_key).is_ok());
    drop(s);
    f.at(1200);
    let mut s = f.open();
    assert_eq!(
        s.show(USER, first).unwrap()["run"]["recovery"],
        "interrupted"
    );
    assert!(report(&mut s, &a, owner, Ownership::Live) == Directive::Stop);
    assert!(s.finish(a.run_id, &a.run_key, finish()).is_err());
    assert_eq!(events(&s, "run_finished"), 1);
}

#[test]
fn retained_finish_wins_before_restart_window_closes() {
    let f = Fixture::new();
    let mut s = f.open();
    let first = issue(&mut s);
    let a = claim(&mut s);
    let owner = start(&mut s, &a);
    drop(s);
    f.at(900);
    let mut s = f.open();
    f.at(1199);
    let receipt = s.finish(a.run_id, &a.run_key, finish()).unwrap();
    f.at(1201);
    s.tick().unwrap();
    report(&mut s, &a, owner, Ownership::Exited);
    assert_eq!(s.show(USER, first).unwrap()["strikes"], 1);
    assert_eq!(receipt.usage.unwrap().input_tokens, Some(11));
    assert_eq!(
        s.finish(a.run_id, &a.run_key, finish())
            .unwrap()
            .usage
            .unwrap()
            .input_tokens,
        Some(11)
    );
    assert_eq!(events(&s, "run_finished"), 1);
    assert!(s.show(USER, first).unwrap()["run"]["recovery"].is_null());
}

#[test]
fn clock_rollback_on_restart_cannot_buy_a_second_window() {
    let f = Fixture::new();
    let mut s = f.open();
    let id = issue(&mut s);
    let a = claim(&mut s);
    start(&mut s, &a);
    drop(s);
    f.at(900);
    let mut s = f.open();
    f.at(1199);
    s.tick().unwrap();
    drop(s);
    f.at(200);
    let mut s = f.open();
    assert!(s.launch(a.run_id, &a.run_key).is_ok());
    f.at(201);
    assert!(s.launch(a.run_id, &a.run_key).is_err());
    assert_eq!(s.show(USER, id).unwrap()["run"]["recovery"], "interrupted");
}

#[test]
fn stopped_owner_is_required_even_after_success_and_restart() {
    let f = Fixture::new();
    let mut s = f.open();
    issue(&mut s);
    let a = claim(&mut s);
    let owner = start(&mut s, &a);
    s.finish(a.run_id, &a.run_key, finish()).unwrap();
    let next = issue(&mut s);
    assert!(s.assignment(RUNNER, FIXED_CHOICE).unwrap().is_none());
    drop(s);
    let mut s = f.open();
    assert_eq!(s.holds(RUNNER).unwrap(), [a.run_id.to_string()]);
    let unknown = Uuid::new_v4();
    assert!(report(&mut s, &a, unknown, Ownership::Stopped) == Directive::Stop);
    assert!(s.assignment(RUNNER, FIXED_CHOICE).unwrap().is_none());
    assert!(s.show(USER, next).unwrap()["run"].is_null());
    report(&mut s, &a, owner, Ownership::Stopped);
    assert!(s.holds(RUNNER).unwrap().is_empty());
    assert_ne!(claim(&mut s).run_id, a.run_id);
}

#[test]
fn migration_preserves_finished_receipt_logs_and_foreign_keys() {
    let f = Fixture::new();
    let db = Connection::open(f.dir.path().join("db")).unwrap();
    db.execute_batch(include_str!("../schema.sql")).unwrap();
    let issue_id = Uuid::new_v4();
    let run_id = Uuid::new_v4();
    let keys = Keys::new(&"ab".repeat(32), USER, RUNNER, None).unwrap();
    let key = keys.issue(run_id);
    let requested = finish();
    let launch = Launch {
        issue_id,
        task: "v1".into(),
        repository: Repository {
            path: "/tmp/repo".into(),
            revision: "main".into(),
            commit: "old".into(),
        },
        workflow_state: WorkflowStateId::IMPLEMENT,
        state_entry_version: 1,
        workflow_revision: 1,
        guidance: String::new(),
        model: FIXED_CHOICE.model.into(),
        effort: FIXED_CHOICE.effort.into(),
    };
    let mut legacy_launch = serde_json::to_value(launch).unwrap();
    legacy_launch
        .as_object_mut()
        .unwrap()
        .remove("state_entry_version");
    let receipt =
        json!({"run_id":run_id,"process":requested.process,"outcome":"stalled","usage":null});
    let finish = Finish {
        usage: None,
        ..requested
    };
    db.execute(
        "INSERT INTO issues(id,request_id,task) VALUES(?,?,?)",
        params![issue_id.to_string(), Uuid::new_v4().to_string(), "v1"],
    )
    .unwrap();
    db.execute("INSERT INTO runs(id,issue_id,runner,seed_id,launch,execution_id,finish,receipt) VALUES(?,?,?,?,?,?,?,?)",
        params![run_id.to_string(),issue_id.to_string(),RUNNER_ID,keys.fingerprint(),legacy_launch.to_string(),
            Uuid::new_v4().to_string(),serde_json::to_string(&finish).unwrap(),receipt.to_string()]).unwrap();
    db.execute(
        "INSERT INTO run_logs VALUES(?,1,?)",
        params![
            run_id.to_string(),
            r#"{"sequence":1,"stream":"stdout","text":"saved","truncated":false}"#
        ],
    )
    .unwrap();
    drop(db);
    let mut s = f.open();
    let view = s.show(USER, issue_id).unwrap();
    assert_eq!(view["run"]["result"], receipt);
    assert_eq!(view["run"]["launch"]["state_entry_version"], 1);
    assert_eq!(view["run"]["launch"]["workflow_revision"], 1);
    assert_eq!(view["state_entry_version"], 1);
    assert_eq!(view["run"]["logs"][0]["text"], "saved");
    assert_eq!(view["strikes"], 1);
    assert_eq!(s.finish(run_id, &key, finish).unwrap().outcome, "stalled");
    let fk: bool =
        s.db.pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
    assert!(fk);
}

#[test]
fn failed_stop_acknowledgement_rolls_back_settlement_and_reservation_release() {
    let f = Fixture::new();
    let mut s = f.open();
    let id = issue(&mut s);
    let a = claim(&mut s);
    let owner = start(&mut s, &a);
    s.db.execute_batch(
        "CREATE TRIGGER fail_stop BEFORE INSERT ON activity WHEN new.kind='local_stop_verified'
        BEGIN SELECT RAISE(ABORT,'synthetic stop error'); END;",
    )
    .unwrap();
    let stopped = || OwnershipReport {
        execution_id: owner,
        observation: Ownership::Stopped,
    };
    assert!(s.ownership(a.run_id, RUNNER, stopped()).is_err());
    assert!(s.launch(a.run_id, &a.run_key).is_ok());
    assert_eq!(s.show(USER, id).unwrap()["run"]["phase"], "running");
    assert_eq!(events(&s, "run_finished"), 0);
    assert_eq!(s.holds(RUNNER).unwrap(), [a.run_id.to_string()]);
    s.db.execute_batch("DROP TRIGGER fail_stop").unwrap();
    s.ownership(a.run_id, RUNNER, stopped()).unwrap();
    assert!(s.launch(a.run_id, &a.run_key).is_err());
    assert_eq!(s.show(USER, id).unwrap()["run"]["stop_pending"], false);
    assert_eq!(s.show(USER, id).unwrap()["strikes"], 0);
    assert_eq!(events(&s, "run_finished"), 1);
}

#[test]
fn stop_before_delayed_start_is_acknowledged_only_after_admission_or_expiry() {
    let f = Fixture::new();
    let mut s = f.open();
    let first = issue(&mut s);
    let a = claim(&mut s);
    let owner = Uuid::new_v4();
    assert!(report(&mut s, &a, owner, Ownership::Stopped) == Directive::AwaitAdmission);
    assert_eq!(events(&s, "local_stop_verified"), 0);
    s.start(
        a.run_id,
        &a.run_key,
        Start {
            execution_id: owner,
        },
    )
    .unwrap();
    assert!(report(&mut s, &a, owner, Ownership::Stopped) == Directive::Stop);
    assert_eq!(
        s.show(USER, first).unwrap()["run"]["recovery"],
        "interrupted"
    );
    assert!(s.holds(RUNNER).unwrap().is_empty());
    assert!(s.launch(a.run_id, &a.run_key).is_err());

    issue(&mut s);
    let b = claim(&mut s);
    assert!(report(&mut s, &b, owner, Ownership::Stopped) == Directive::AwaitAdmission);
    f.at(300);
    assert!(report(&mut s, &b, owner, Ownership::Stopped) == Directive::Stop);
    assert!(
        s.start(
            b.run_id,
            &b.run_key,
            Start {
                execution_id: owner
            }
        )
        .is_err()
    );
    assert_eq!(events(&s, "local_stop_verified"), 1);
}

#[test]
fn admitted_v2_run_transitions_current_entry_and_preserves_its_frozen_revision() {
    let f = Fixture::new();
    let db = Connection::open(f.dir.path().join("db")).unwrap();
    db.execute_batch(include_str!("../schema.sql")).unwrap();
    db.execute_batch(include_str!("../recovery-schema.sql"))
        .unwrap();
    let issue_id = Uuid::new_v4();
    let run_id = Uuid::new_v4();
    let execution_id = Uuid::new_v4();
    let keys = Keys::new(&"ab".repeat(32), USER, RUNNER, None).unwrap();
    let launch = json!({"issue_id":issue_id, "task":"migration", "repository":{
        "path":"/fixture","revision":"main","commit":"frozen"}, "workflow_state":"implement",
        "workflow_revision":1,"guidance":"old guidance","model":"local-command","effort":"fixed"});
    db.execute(
        "INSERT INTO issues(id,request_id,task,version,strikes) VALUES(?,?,?,5,2)",
        params![
            issue_id.to_string(),
            Uuid::new_v4().to_string(),
            "migration"
        ],
    )
    .unwrap();
    db.execute("INSERT INTO runs(id,issue_id,runner,seed_id,launch,execution_id,assignment_deadline,owner_deadline,stop_pending)
        VALUES(?,?,?,?,?,?,1300,1300,1)", params![run_id.to_string(),issue_id.to_string(),RUNNER_ID,keys.fingerprint(),
        launch.to_string(),execution_id.to_string()]).unwrap();
    drop(db);
    let mut s = f.open();
    let key = keys.issue(run_id);
    let frozen = s.launch(run_id, &key).unwrap();
    assert_eq!(
        (
            frozen.workflow_revision,
            frozen.state_entry_version,
            frozen.guidance.as_str()
        ),
        (1, 1, "old guidance")
    );
    let current = s.run_workflow(run_id, &key).unwrap();
    assert_eq!(
        (
            current.workflow_revision,
            current.entry.entry_version,
            current.version
        ),
        (2, 1, 5)
    );
    let done = s
        .run_complete(run_id, &key, Complete { base_version: 5 })
        .unwrap();
    assert_eq!(done.entry.entry_version, 6);
    assert_eq!(
        s.finish(run_id, &key, finish()).unwrap().outcome,
        "progress"
    );
    let view = s.show(USER, issue_id).unwrap();
    assert_eq!(view["strikes"], 0);
    assert_eq!(view["run"]["stop_pending"], true);
    assert_eq!(view["run"]["launch"]["workflow_revision"], 1);
    assert!(s.assignment(RUNNER, FIXED_CHOICE).unwrap().is_none());
    drop(s);
    let mut s = f.open();
    assert_eq!(
        s.finish(run_id, &key, finish()).unwrap().outcome,
        "progress"
    );
    let stop = s
        .ownership(
            run_id,
            RUNNER,
            OwnershipReport {
                execution_id,
                observation: Ownership::Stopped,
            },
        )
        .unwrap();
    assert!(stop == Directive::Stop);
    assert_eq!(
        s.show(USER, issue_id).unwrap()["run"]["stop_pending"],
        false
    );
}
