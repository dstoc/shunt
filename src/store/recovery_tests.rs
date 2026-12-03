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
            Keys::new(&"ab".repeat(32), USER, RUNNER, Some("ext_test")).unwrap(),
            Ok(Repository {
                path: "/fixture".into(),
                revision: "main".into(),
                commit: "test".into(),
            }),
            String::new(),
            None,
            Box::new(move || clock.load(Ordering::SeqCst)),
        )
        .unwrap()
    }
}

fn issue(s: &mut Store) -> Uuid {
    s.create(
        USER,
        CreateIssue {
            workflow_revision: None,
            request_id: Uuid::new_v4(),
            task: "verify recovery".into(),
            blocked_by: Default::default(),
            blocks: Default::default(),
            duplicate_of: None,
        },
    )
    .unwrap()
    .issue_id
}
// Each fixture models an independent server. Unit tests share one host
// evaluator, so serialize their policy calls even on high-core test machines.
fn policy_call<T>(operation: impl FnOnce() -> T) -> T {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap();
    operation()
}

// Drive the production scheduler boundaries with the fixture's clock.
fn assignment(s: &mut Store) -> Option<Assignment> {
    if s.connection.revision().is_none() {
        s.declare(
            RUNNER,
            None,
            shunt::runner_declaration::Declaration::local_command(),
        )
        .unwrap();
    }
    while let Some(work) = s.next_work().unwrap() {
        let result = policy_call(|| work.evaluate());
        s.apply(work, result).unwrap();
    }
    match s.delivery(s.connection.revision().unwrap().0).unwrap() {
        dispatch::Delivery::Pending(_, assignment) => assignment,
        dispatch::Delivery::Superseded => panic!("current generation superseded"),
    }
}
fn claim(s: &mut Store) -> Assignment {
    assignment(s).unwrap()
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
    .0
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

fn assert_recovery_export(s: &Store, run: Uuid, issue: Uuid, recovery: &str) {
    let timestamp: i64 =
        s.db.query_row(
            "SELECT timestamp FROM activity WHERE kind='run_finished' AND run_id=?",
            [run.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    let page = s
        .usage_page(
            USER,
            Ok(crate::usage_export::ExportUsage {
                since: timestamp,
                until: timestamp + 1,
                cursor: None,
            }),
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(page).unwrap(),
        json!({"items":[{
        "issue_id":issue,"run_id":run,"settled_at":timestamp,
        "outcome":null,"recovery":recovery,"usage":null
    }],"next_cursor":null})
    );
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
    assert_recovery_export(&s, a.run_id, id, "launch_timeout");
    drop(s);
    f.at(599);
    let mut s = f.open();
    assert!(assignment(&mut s).is_none());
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
        s.run_action(
            a.run_id,
            &a.run_key,
            Uuid::new_v4(),
            "complete",
            TakeAction {
                evidence_version: None,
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
    assert!(s.finish(a.run_id, &a.run_key, owner, finish()).is_err());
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
    assert!(assignment(&mut s).is_none());
    report(&mut s, &a, Uuid::new_v4(), Ownership::Stopped);
    assert_eq!(s.holds(RUNNER).unwrap(), [a.run_id.to_string()]);
    for _ in 0..2 {
        report(&mut s, &a, owner, Ownership::Stopped);
    }
    assert_eq!(events(&s, "run_finished"), 1);
    assert_eq!(events(&s, "local_stop_verified"), 1);
    assert_recovery_export(&s, a.run_id, first, "interrupted");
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
    assert!(s.finish(a.run_id, &a.run_key, owner, finish()).is_err());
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
    let settlement = s.finish(a.run_id, &a.run_key, owner, finish()).unwrap();
    f.at(1201);
    s.tick().unwrap();
    report(&mut s, &a, owner, Ownership::Exited);
    assert_eq!(s.show(USER, first).unwrap()["strikes"], 1);
    assert_eq!(settlement.receipt.usage.unwrap().input_tokens, Some(11));
    assert_eq!(
        s.finish(a.run_id, &a.run_key, owner, finish())
            .unwrap()
            .receipt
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
    s.finish(a.run_id, &a.run_key, owner, finish()).unwrap();
    let next = issue(&mut s);
    assert!(assignment(&mut s).is_none());
    drop(s);
    let mut s = f.open();
    assert_eq!(s.holds(RUNNER).unwrap(), [a.run_id.to_string()]);
    let unknown = Uuid::new_v4();
    assert!(report(&mut s, &a, unknown, Ownership::Stopped) == Directive::Stop);
    assert!(assignment(&mut s).is_none());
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
        policy_revision: None,
        prompt_versions: None,
        journal_revision: None,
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
    let execution_id = Uuid::new_v4();
    db.execute("INSERT INTO runs(id,issue_id,runner,seed_id,launch,execution_id,finish,receipt) VALUES(?,?,?,?,?,?,?,?)",
        params![run_id.to_string(),issue_id.to_string(),RUNNER_ID,keys.fingerprint(),legacy_launch.to_string(),
            execution_id.to_string(),serde_json::to_string(&finish).unwrap(),receipt.to_string()]).unwrap();
    db.execute(
        "INSERT INTO activity(timestamp,kind,actor,issue_id,run_id,workflow_state)
         VALUES(77,'run_finished',?1,?2,?1,'implement')",
        params![run_id.to_string(), issue_id.to_string()],
    )
    .unwrap();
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
    assert_eq!(
        s.db.query_row(
            "SELECT settlement_timestamp,settlement_sequence FROM runs",
            [],
            |row| { Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)) }
        )
        .unwrap(),
        (77, 1)
    );
    assert_eq!(
        s.finish(run_id, &key, execution_id, finish)
            .unwrap()
            .receipt
            .outcome,
        "stalled"
    );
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
fn admitted_v2_run_retains_recovery_but_cannot_act_on_another_revision() {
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
    assert!(matches!(s.launch(run_id, &key), Err(Error::Conflict(_))));
    let frozen: Launch =
        serde_json::from_value(s.show(USER, issue_id).unwrap()["run"]["launch"].clone()).unwrap();
    assert_eq!(
        (
            frozen.workflow_revision,
            frozen.state_entry_version,
            frozen.guidance.as_str()
        ),
        (1, 1, "old guidance")
    );
    assert_eq!(frozen.policy_revision, None);
    assert_eq!(s.policy(USER).unwrap().revision, 1);
    let current = s.run_workflow(run_id, &key).unwrap();
    assert_eq!(
        (
            current.workflow_revision,
            current.entry.as_ref().unwrap().entry_version,
            current.version
        ),
        (2, 1, 5)
    );
    assert!(current.available_actions.is_empty());
    let completion = s.run_action(
        run_id,
        &key,
        execution_id,
        "complete",
        TakeAction {
            evidence_version: None,
            base_version: 5,
        },
    );
    assert!(matches!(completion, Err(Error::Conflict(_))));
    assert_eq!(
        s.finish(run_id, &key, execution_id, finish())
            .unwrap()
            .receipt
            .outcome,
        "stalled"
    );
    let view = s.show(USER, issue_id).unwrap();
    assert_eq!(view["strikes"], 3);
    assert_eq!(view["run"]["stop_pending"], true);
    assert_eq!(view["run"]["launch"]["workflow_revision"], 1);
    assert!(assignment(&mut s).is_none());
    drop(s);
    let mut s = f.open();
    assert_eq!(
        s.finish(run_id, &key, execution_id, finish())
            .unwrap()
            .receipt
            .outcome,
        "stalled"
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
    assert!(stop.0 == Directive::Stop);
    assert_eq!(
        s.show(USER, issue_id).unwrap()["run"]["stop_pending"],
        false
    );
}

#[test]
fn revisions_capacity_and_terminal_entry_fence_a_paused_policy_result() {
    use dispatch::{Applied, Outcome};
    let f = Fixture::new();
    let mut s = f.open();
    let id = issue(&mut s);
    s.declare(
        RUNNER,
        None,
        shunt::runner_declaration::Declaration::local_command(),
    )
    .unwrap();
    let snapshot = s.next_work().unwrap().unwrap();
    let choices = policy_call(|| snapshot.evaluate());
    // Stop between evaluation and the claim transaction and commit a newer source.
    s.replace_policy(
        USER,
        policy_call(|| {
            dispatch::ValidatedPolicy::new(ReplacePolicy {
                base_revision: 1,
                source: dispatch::DEFAULT_SOURCE.into(),
            })
        })
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        s.apply(snapshot, choices).unwrap(),
        Applied::Stale
    ));

    let snapshot = s.next_work().unwrap().unwrap();
    let choices = policy_call(|| snapshot.evaluate());
    s.stream_closed(s.connection.revision().unwrap().0);
    assert!(matches!(
        s.apply(snapshot, choices).unwrap(),
        Applied::Stale
    ));

    s.declare(
        RUNNER,
        None,
        shunt::runner_declaration::Declaration::local_command(),
    )
    .unwrap();
    let work = s.next_work().unwrap().unwrap();
    assert!(matches!(
        s.apply(work, Outcome::Busy).unwrap(),
        Applied::Busy
    ));
    assert!(s.routing_hold(&id.to_string()).unwrap().is_none());

    let first = s.next_work().unwrap().unwrap();
    let competing = s.next_work().unwrap().unwrap();
    let first_choices = policy_call(|| first.evaluate());
    let second_choices = policy_call(|| competing.evaluate());
    assert!(matches!(
        s.apply(first, first_choices).unwrap(),
        Applied::Assigned
    ));
    assert!(matches!(
        s.apply(competing, second_choices).unwrap(),
        Applied::Stale
    ));
    assert_eq!(events(&s, "run_assigned"), 1);

    let other = issue(&mut s);
    let snapshot = s.next_work().unwrap().unwrap();
    let choices = policy_call(|| snapshot.evaluate());
    // A legitimate workflow write changes this same issue between policy evaluation and commit.
    s.external_action(
        other,
        "ext_test",
        "complete",
        TakeAction {
            evidence_version: None,
            base_version: 1,
        },
    )
    .unwrap();
    assert!(matches!(
        s.apply(snapshot, choices).unwrap(),
        Applied::Stale
    ));
    assert_eq!(events(&s, "run_assigned"), 1);
}

#[test]
fn a_fresh_claim_requires_a_selected_capability() {
    const WRONG_EFFORT: &str = r#"package route
choices := [{"model":"local-command","effort":"high"}]"#;
    let f = Fixture::new();
    let mut s = f.open();
    let id = issue(&mut s);
    let policy = |base_revision, source: &str| {
        policy_call(|| {
            dispatch::ValidatedPolicy::new(ReplacePolicy {
                base_revision,
                source: source.into(),
            })
        })
        .unwrap()
    };
    s.replace_policy(USER, policy(1, WRONG_EFFORT)).unwrap();
    assert!(assignment(&mut s).is_none());
    let held = s.show(USER, id).unwrap();
    assert_eq!(held["status"], "waiting");
    assert_eq!(held["hold_reason"], "no eligible runner capacity");
    assert!(held["run"].is_null());
    s.replace_policy(USER, policy(2, dispatch::DEFAULT_SOURCE))
        .unwrap();
    let assigned = claim(&mut s);
    assert_eq!(
        (assigned.model.as_str(), assigned.effort.as_str()),
        (FIXED_CHOICE.model, FIXED_CHOICE.effort)
    );
}

#[test]
fn blocker_committed_after_policy_evaluation_rejects_the_stale_claim() {
    let f = Fixture::new();
    let mut store = f.open();
    let dependent = issue(&mut store);
    let prerequisite = issue(&mut store);
    let generation = store
        .declare(
            RUNNER,
            None,
            shunt::runner_declaration::Declaration::local_command(),
        )
        .unwrap();
    let work = store.next_work().unwrap().unwrap();
    let outcome = policy_call(|| work.evaluate());
    store
        .set_blocker(USER, dependent, prerequisite, true)
        .unwrap();
    assert!(matches!(
        store.apply(work, outcome).unwrap(),
        dispatch::Applied::Stale
    ));
    assert!(matches!(
        store.delivery(generation).unwrap(),
        dispatch::Delivery::Pending(_, None)
    ));
    let assigned = claim(&mut store);
    let ready = store.show(USER, prerequisite).unwrap();
    assert_eq!(ready["run"]["id"], assigned.run_id.to_string());
    assert!(store.show(USER, dependent).unwrap()["run"].is_null());
}

#[test]
fn duplicate_edit_before_policy_commit_fences_both_alias_and_reopened_prerequisite() {
    let f = Fixture::new();
    let mut store = f.open();
    let first = issue(&mut store);
    let dependent = issue(&mut store);
    let root = issue(&mut store);
    store
        .external_action(
            root,
            "ext_test",
            "complete",
            TakeAction {
                evidence_version: None,
                base_version: 1,
            },
        )
        .unwrap();
    let generation = store
        .declare(
            RUNNER,
            None,
            shunt::runner_declaration::Declaration::local_command(),
        )
        .unwrap();
    let work = store.next_work().unwrap().unwrap();
    let choices = policy_call(|| work.evaluate());
    store
        .change_duplicate(USER, first, ChangeDuplicate::Add { target: root })
        .unwrap();
    assert!(matches!(
        store.apply(work, choices).unwrap(),
        dispatch::Applied::Stale
    ));
    store.set_blocker(USER, dependent, first, true).unwrap();
    let work = store.next_work().unwrap().unwrap();
    let choices = policy_call(|| work.evaluate());
    store
        .change_duplicate(USER, first, ChangeDuplicate::Remove { target: root })
        .unwrap();
    assert!(matches!(
        store.apply(work, choices).unwrap(),
        dispatch::Applied::Stale
    ));
    assert!(matches!(
        store.delivery(generation).unwrap(),
        dispatch::Delivery::Pending(_, None)
    ));
    let run = claim(&mut store);
    assert_eq!(
        store.show(USER, first).unwrap()["run"]["id"],
        run.run_id.to_string()
    );
    assert_eq!(store.show(USER, dependent).unwrap()["status"], "blocked");
}

#[test]
fn replayed_duplicate_and_create_leave_expiry_to_the_next_real_write_or_tick() {
    let f = Fixture::new();
    let mut s = f.open();
    let target = issue(&mut s);
    let dependent = issue(&mut s);
    let request_id = Uuid::new_v4();
    let create = || CreateIssue {
        workflow_revision: None,
        request_id,
        task: "alias".into(),
        duplicate_of: Some(target),
        blocked_by: Default::default(),
        blocks: [dependent].into(),
    };
    let alias = s.create(USER, create()).unwrap().issue_id;
    claim(&mut s);
    f.at(300);
    assert_eq!(s.create(USER, create()).unwrap().issue_id, alias);
    assert_eq!(events(&s, "run_finished"), 0);
    s.change_duplicate(USER, alias, ChangeDuplicate::Add { target })
        .unwrap();
    assert_eq!(events(&s, "run_finished"), 0);
    s.change_duplicate(USER, alias, ChangeDuplicate::Remove { target })
        .unwrap();
    assert_eq!(events(&s, "run_finished"), 1);
    assert_eq!(
        s.show(USER, target).unwrap()["run"]["recovery"],
        "launch_timeout"
    );
}

#[test]
fn handoff_rearm_survives_unstarted_timeout_and_ends_at_the_next_admitted_stall() {
    let fixture = Fixture::new();
    let mut s = fixture.open();
    let parent = issue(&mut s);
    let first = claim(&mut s);
    let execution = start(&mut s, &first);
    let child = s
        .propose(
            first.run_id,
            &first.run_key,
            ProposeChild {
                execution_id: execution,
                request_id: Uuid::new_v4(),
                task: "child".into(),
                requested_state: None,
                blocks_parent: true,
            },
        )
        .unwrap()
        .issue_id;
    let observed = s
        .run_workflow(first.run_id, &first.run_key)
        .unwrap()
        .version;
    s.confirm_handoff(
        first.run_id,
        &first.run_key,
        ConfirmHandoff {
            execution_id: execution,
            base_version: observed,
        },
    )
    .unwrap();
    assert_eq!(
        s.finish(first.run_id, &first.run_key, execution, finish())
            .unwrap()
            .receipt
            .outcome,
        "progress"
    );
    report(&mut s, &first, execution, Ownership::Stopped);
    // Verified local stop alone cannot resume a still-blocked parent.
    assert!(assignment(&mut s).is_none());
    s.review(
        USER,
        child,
        Review {
            base_version: 1,
            decision: ReviewDecision::Reject,
        },
    )
    .unwrap();
    let second = claim(&mut s);
    assert_ne!(first.run_id, second.run_id);
    fixture.at(300);
    assert!(assignment(&mut s).is_none());
    let view = s.show(USER, parent).unwrap();
    assert_eq!(view["run"]["recovery"], "launch_timeout");
    assert_eq!(view["strikes"], 0);
    drop(s);
    fixture.at(599);
    let mut s = fixture.open();
    assert!(assignment(&mut s).is_none());
    fixture.at(600);
    let third = claim(&mut s);
    assert_ne!(third.run_id, second.run_id);
    let execution = start(&mut s, &third);
    assert_eq!(
        s.finish(third.run_id, &third.run_key, execution, finish())
            .unwrap()
            .receipt
            .outcome,
        "stalled"
    );
    report(&mut s, &third, execution, Ownership::Stopped);
    assert!(assignment(&mut s).is_none());
    let view = s.show(USER, parent).unwrap();
    assert_eq!(view["strikes"], 1);
    assert_eq!(
        view["previous_attempts"][0]["result"]["outcome"],
        "progress"
    );
    assert_eq!(
        view["previous_attempts"][0]["handoff"]["base_version"],
        observed
    );
    assert_eq!(view["previous_attempts"][1]["recovery"], "launch_timeout");
}

#[test]
fn proposal_and_handoff_recheck_admission_ownership_and_deadline_before_replay() {
    let f = Fixture::new();
    let mut s = f.open();
    let parent = issue(&mut s);
    let a = claim(&mut s);
    let request = Uuid::new_v4();
    let body = |execution_id| ProposeChild {
        execution_id,
        request_id: request,
        task: "propose".into(),
        requested_state: None,
        blocks_parent: true,
    };
    let wrong = Uuid::new_v4();
    assert!(s.propose(a.run_id, &a.run_key, body(wrong)).is_err());
    let owner = start(&mut s, &a);
    assert!(s.propose(a.run_id, &a.run_key, body(wrong)).is_err());
    for key in [USER, RUNNER, "ext_test"] {
        assert!(s.propose(a.run_id, key, body(owner)).is_err());
    }
    let child = s
        .propose(a.run_id, &a.run_key, body(owner))
        .unwrap()
        .issue_id;
    let observed = s.run_workflow(a.run_id, &a.run_key).unwrap().version;
    assert!(
        s.confirm_handoff(
            a.run_id,
            &a.run_key,
            ConfirmHandoff {
                execution_id: wrong,
                base_version: observed
            }
        )
        .is_err()
    );
    assert!(
        s.confirm_handoff(
            a.run_id,
            &a.run_key,
            ConfirmHandoff {
                execution_id: owner,
                base_version: observed - 1
            }
        )
        .is_err()
    );
    let confirm = || ConfirmHandoff {
        execution_id: owner,
        base_version: observed,
    };
    s.confirm_handoff(a.run_id, &a.run_key, confirm()).unwrap();
    f.at(300);
    assert!(s.propose(a.run_id, &a.run_key, body(owner)).is_err());
    assert!(s.confirm_handoff(a.run_id, &a.run_key, confirm()).is_err());
    let stopped = s.show(USER, parent).unwrap();
    assert_eq!(stopped["run"]["recovery"], "interrupted");
    assert!(stopped["run"]["result"].is_null());
    assert_eq!(stopped["run"]["stop_pending"], true);
    assert_eq!(events(&s, "run_handoff_confirmed"), 1);
    assert_eq!(events(&s, "issue_proposed"), 1);
    s.review(
        USER,
        child,
        Review {
            base_version: 1,
            decision: ReviewDecision::Reject,
        },
    )
    .unwrap();
    report(&mut s, &a, owner, Ownership::Stopped);
    assert!(assignment(&mut s).is_none());
}

#[test]
fn failed_proposal_or_review_projection_rolls_back_the_receipt_and_blocker_change() {
    let f = Fixture::new();
    let mut s = f.open();
    let parent = issue(&mut s);
    let run = claim(&mut s);
    let owner = start(&mut s, &run);
    let request_id = Uuid::new_v4();
    let body = || ProposeChild {
        execution_id: owner,
        request_id,
        requested_state: None,
        task: "atomic".into(),
        blocks_parent: true,
    };
    let inject = |s: &Store| {
        s.db.execute_batch(
            "CREATE TRIGGER fail_related BEFORE INSERT ON activity_related
        BEGIN SELECT RAISE(ABORT,'local projection failure'); END;",
        )
        .unwrap()
    };
    let parent_before = s.show(USER, parent).unwrap();
    inject(&s);
    assert!(s.propose(run.run_id, &run.run_key, body()).is_err());
    assert_eq!(s.show(USER, parent).unwrap(), parent_before);
    for table in ["proposals", "issue_blockers"] {
        assert_eq!(
            s.db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    assert_eq!(
        s.db.query_row("SELECT count(*) FROM issues", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(events(&s, "issue_proposed"), 0);
    s.db.execute_batch("DROP TRIGGER fail_related").unwrap();
    let child = s
        .propose(run.run_id, &run.run_key, body())
        .unwrap()
        .issue_id;
    let parent_before = s.show(USER, parent).unwrap();
    inject(&s);
    assert!(
        s.review(
            USER,
            child,
            Review {
                decision: ReviewDecision::Reject,
                base_version: 1
            }
        )
        .is_err()
    );
    assert_eq!(s.show(USER, child).unwrap()["status"], "quarantined");
    assert_eq!(s.show(USER, parent).unwrap(), parent_before);
    assert_eq!(events(&s, "proposal_rejected"), 0);
}

#[test]
fn replayed_and_failed_blocker_writes_leave_recovery_to_the_next_real_write() {
    let f = Fixture::new();
    let mut s = f.open();
    let waiting = issue(&mut s);
    let dependent = issue(&mut s);
    let request_id = Uuid::new_v4();
    let create = || CreateIssue {
        workflow_revision: None,
        request_id,
        task: "prerequisite".into(),
        duplicate_of: None,
        blocked_by: Default::default(),
        blocks: [dependent].into(),
    };
    let prerequisite = s.create(USER, create()).unwrap().issue_id;
    let claim = claim(&mut s);
    assert_eq!(
        s.show(USER, waiting).unwrap()["run"]["id"],
        claim.run_id.to_string()
    );
    f.at(300);

    assert_eq!(s.create(USER, create()).unwrap().issue_id, prerequisite);
    assert_eq!(
        events(&s, "run_finished"),
        0,
        "create replay settled an unrelated deadline"
    );
    s.set_blocker(USER, dependent, prerequisite, true).unwrap();
    assert_eq!(
        events(&s, "run_finished"),
        0,
        "edge replay settled an unrelated deadline"
    );

    s.db.execute_batch(
        "CREATE TRIGGER fail_addition BEFORE INSERT ON activity_related
        BEGIN SELECT RAISE(ABORT,'fixture failure'); END;",
    )
    .unwrap();
    assert!(s.set_blocker(USER, waiting, prerequisite, true).is_err());
    assert_eq!(
        events(&s, "run_finished"),
        0,
        "failed edit committed recovery"
    );
    assert_eq!(s.show(USER, waiting).unwrap()["blockers"], json!([]));
    s.db.execute_batch("DROP TRIGGER fail_addition").unwrap();

    s.set_blocker(USER, waiting, prerequisite, true).unwrap();
    assert_eq!(events(&s, "run_finished"), 1);
    assert_eq!(
        s.show(USER, waiting).unwrap()["run"]["recovery"],
        "launch_timeout"
    );
}

#[test]
fn withdrawn_claim_expires_at_original_deadline_and_replacement_fences_evaluation() {
    use dispatch::{Applied, Outcome};
    use shunt::runner_declaration::Declaration;
    let f = Fixture::new();
    let mut s = f.open();
    let id = issue(&mut s);
    let g = s
        .declare(RUNNER, None, Declaration::local_command())
        .unwrap();
    let work = s.next_work().unwrap().unwrap();
    let value = serde_json::to_value(Declaration::local_command()).unwrap();
    let mut replacement = value.clone();
    replacement["sequence"] = json!(2);
    s.declare(
        RUNNER,
        Some(g),
        serde_json::from_value(replacement.clone()).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        s.apply(work, Outcome::Invalid).unwrap(),
        Applied::Stale
    ));
    let a = claim(&mut s);
    replacement["sequence"] = json!(3);
    replacement["groups"][0]["pairs"] = json!([]);
    s.declare(
        RUNNER,
        Some(g),
        serde_json::from_value(replacement).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        s.delivery(g).unwrap(),
        dispatch::Delivery::Pending(_, None)
    ));
    f.at(299);
    assert!(matches!(
        s.start(
            a.run_id,
            &a.run_key,
            Start {
                execution_id: Uuid::new_v4()
            }
        ),
        Err(Error::CapabilityUnavailable)
    ));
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
    assert_eq!(
        s.show(USER, id).unwrap()["run"]["recovery"],
        "launch_timeout"
    );
    s.declare(RUNNER, None, Declaration::local_command())
        .unwrap();
    assert!(assignment(&mut s).is_none());
    f.at(600);
    assert_ne!(claim(&mut s).run_id, a.run_id);
}

#[test]
fn v7_pending_run_keeps_its_local_group_key_and_launch_after_migration() {
    let f = Fixture::new();
    let keys = Keys::new(&"ab".repeat(32), USER, RUNNER, None).unwrap();
    let issue_id = Uuid::new_v4();
    let run_id = Uuid::new_v4();
    let expected = json!({"issue_id":issue_id,"task":"original","repository":{
        "path":"/fixture","revision":"main","commit":"frozen"},"workflow_state":"implement",
        "state_entry_version":1,"workflow_revision":2,"policy_revision":1,"guidance":"old guidance",
        "model":"local-command","effort":"fixed"});
    let mut db = Connection::open(f.dir.path().join("db")).unwrap();
    let tx = db.transaction().unwrap();
    migrate_through_quarantine(&tx, 0).unwrap();
    tx.execute(
        "INSERT INTO issues(id,request_id,task,version) VALUES(?,?,'original',2)",
        params![issue_id.to_string(), Uuid::new_v4().to_string()],
    )
    .unwrap();
    tx.execute("INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline) VALUES(?,?,?,?,?,1300)",
        params![run_id.to_string(),issue_id.to_string(),RUNNER_ID,keys.fingerprint(),expected.to_string()]).unwrap();
    tx.commit().unwrap();
    drop(db);
    let mut s = f.open();
    let replay = assignment(&mut s).unwrap();
    assert!(replay.run_id == run_id && replay.run_key == keys.issue(run_id));
    assert_eq!(s.show(USER, issue_id).unwrap()["run"]["launch"], expected);
    let group: String =
        s.db.query_row(
            "SELECT capacity_group FROM runs WHERE id=?",
            [run_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(group, "local");
    let execution_id = start(&mut s, &replay);
    assert_eq!(
        serde_json::to_value(s.launch(run_id, &replay.run_key).unwrap()).unwrap(),
        expected
    );
    assert!(matches!(
        s.frozen_journal(run_id, &replay.run_key, execution_id, 0),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        s.append_journal(
            run_id,
            &replay.run_key,
            JournalAppend {
                execution_id,
                request_id: Uuid::new_v4(),
                body: "late capability".into(),
            }
        ),
        Err(Error::Unauthorized)
    ));
}

#[test]
fn revision_install_create_replay_and_late_activation_failure_are_atomic() {
    use shunt::workflow::Definition;
    fn install(store: &mut Store, definition: &Definition) -> anyhow::Result<()> {
        let tx = store.db.transaction()?;
        definitions::install(&tx, definition)?;
        tx.commit()?;
        Ok(())
    }
    let f = Fixture::new();
    let mut store = f.open();
    let mut definition:Definition=serde_json::from_str(r#"{"revision": 12, "initial": "intake", "states": {"intake": "external_wait", "work": "work", "retired": "terminal"}, "actions": [{"id": "activate", "from": "intake", "to": "work", "actors": ["external:tracer"]}, {"id": "complete", "from": "work", "to": "retired", "actors": ["run"]}]}"#).unwrap();
    install(&mut store, &definition).unwrap();
    install(&mut store, &definition).unwrap();
    definition.actions[1].to = "changed".into();
    assert!(install(&mut store, &definition).is_err());
    definition.revision = 13;
    definition.actions[1].to = "work".into();
    assert!(install(&mut store, &definition).is_err());
    let request = Uuid::new_v4();
    let create = |revision| CreateIssue {
        workflow_revision: revision,
        request_id: request,
        task: "held".into(),
        blocks: Default::default(),
        blocked_by: Default::default(),
        duplicate_of: None,
    };
    assert!(matches!(
        store.create(USER, create(Some(13))),
        Err(Error::Invalid(_))
    ));
    let id = store.create(USER, create(Some(12))).unwrap().issue_id;
    assert!(matches!(
        store.create(USER, create(None)),
        Err(Error::Conflict(_))
    ));
    assert_eq!(store.create(USER, create(Some(12))).unwrap().issue_id, id);
    store.db.execute_batch("CREATE TEMP TRIGGER fail_event BEFORE INSERT ON activity WHEN NEW.action='activate' BEGIN SELECT RAISE(ABORT,'fixture failure');END;").unwrap();
    assert!(matches!(
        store.external_action(
            id,
            "ext_test",
            "activate",
            TakeAction {
                evidence_version: None,
                base_version: 1
            }
        ),
        Err(Error::Database(_))
    ));
    let view = store.show(USER, id).unwrap();
    assert_eq!(view["state_entry_version"], 1);
    assert_eq!(view["version"], 1);
    assert_eq!(view["workflow_state"], "intake");
    assert_eq!(events(&store, "issue_transitioned"), 0);
    assert!(store.next_work().unwrap().is_none());
}

#[test]
fn receipt_replay_and_late_ownership_reports_leave_an_unrelated_due_claim_untouched() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    issue(&mut store);
    let a = claim(&mut store);
    let owner = start(&mut store, &a);
    assert!(
        store
            .finish(a.run_id, &a.run_key, owner, finish())
            .unwrap()
            .recorded
    );
    report(&mut store, &a, owner, Ownership::Stopped);
    issue(&mut store);
    let _pending = claim(&mut store);
    fixture.at(300);
    let changes = store.db.total_changes();
    assert!(matches!(
        store.finish(a.run_id, &a.run_key, Uuid::new_v4(), finish()),
        Err(Error::Unauthorized)
    ));
    assert!(
        !store
            .finish(a.run_id, &a.run_key, owner, finish())
            .unwrap()
            .recorded
    );
    assert!(report(&mut store, &a, owner, Ownership::Live) == Directive::Stop);
    assert!(report(&mut store, &a, owner, Ownership::Stopped) == Directive::Stop);
    assert!(report(&mut store, &a, Uuid::new_v4(), Ownership::Exited) == Directive::Stop);
    assert_eq!(store.db.total_changes(), changes);
    assert_eq!(events(&store, "run_finished"), 1);
    store.tick().unwrap();
    assert_eq!(events(&store, "run_finished"), 2);
}

#[test]
fn competing_execution_cannot_trigger_recovery_or_renew_the_owner() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let id = issue(&mut store);
    let a = claim(&mut store);
    let owner = start(&mut store, &a);
    let other = Uuid::new_v4();
    fixture.at(300);
    let changes = store.db.total_changes();
    assert!(matches!(
        store.start(
            a.run_id,
            &a.run_key,
            Start {
                execution_id: other
            }
        ),
        Err(Error::Conflict(_))
    ));
    assert!(report(&mut store, &a, other, Ownership::Stopped) == Directive::Stop);
    assert_eq!(store.db.total_changes(), changes);
    assert_eq!(store.show(USER, id).unwrap()["run"]["phase"], "running");
    assert!(report(&mut store, &a, owner, Ownership::Live) == Directive::Stop);
    assert_eq!(
        store.show(USER, id).unwrap()["run"]["recovery"],
        "interrupted"
    );
}

#[test]
fn restore_fences_pending_replay_and_admission_until_natural_claim_expiry() {
    let f = Fixture::new();
    let mut s = f.open();
    issue(&mut s);
    let pending = claim(&mut s);
    let id = Uuid::new_v4();
    s.db.execute("UPDATE restore_control SET restore_id=?", [id.to_string()])
        .unwrap();
    assert!(assignment(&mut s).is_none());
    let execution_id = Uuid::new_v4();
    assert!(matches!(
        s.start(pending.run_id, &pending.run_key, Start { execution_id }),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        report(&mut s, &pending, execution_id, Ownership::Live),
        Directive::Stop
    ));
    assert!(matches!(
        s.activate_restored(USER, id, true),
        Err(Error::Conflict(_))
    ));
    assert_eq!(events(&s, "run_started"), 0);
    f.at(300);
    assert!(assignment(&mut s).is_none());
    s.activate_restored(USER, id, true).unwrap();
    assert!(assignment(&mut s).is_none());
    f.at(600);
    assert_ne!(claim(&mut s).run_id, pending.run_id);
}

#[test]
fn restore_hold_invalidates_policy_work_before_the_claim_commits() {
    let f = Fixture::new();
    let mut s = f.open();
    issue(&mut s);
    s.declare(
        RUNNER,
        None,
        shunt::runner_declaration::Declaration::local_command(),
    )
    .unwrap();
    let work = s.next_work().unwrap().unwrap();
    let outcome = policy_call(|| work.evaluate());
    s.db.execute(
        "UPDATE restore_control SET restore_id=?",
        [Uuid::new_v4().to_string()],
    )
    .unwrap();
    assert!(matches!(
        s.apply(work, outcome).unwrap(),
        dispatch::Applied::Stale
    ));
    assert!(assignment(&mut s).is_none());
    assert_eq!(events(&s, "run_assigned"), 0);
}

fn advance_starter_head(store: &mut Store) {
    let tx = store.db.transaction().unwrap();
    // Exercise read paths without exposing a workflow-edit operation.
    tx.execute_batch(
        "INSERT INTO workflow_states SELECT 13,id,kind FROM workflow_states WHERE revision=2;
         INSERT INTO workflow_definitions VALUES(13,'implement','default');
         INSERT INTO workflow_edges SELECT 13,source,action,destination,run,external,evidence_kind,evidence_name
             FROM workflow_edges WHERE revision=2;
         UPDATE workflow_heads SET revision=13 WHERE id='default';",
    )
    .unwrap();
    tx.commit().unwrap();
}

#[test]
fn workflow_head_change_invalidates_held_and_in_flight_routing() {
    let f = Fixture::new();
    let mut s = f.open();
    let id = issue(&mut s).to_string();
    s.declare(
        RUNNER,
        None,
        shunt::runner_declaration::Declaration::local_command(),
    )
    .unwrap();
    let old = s.next_work().unwrap().unwrap();
    let evaluated = s.next_work().unwrap().unwrap();
    assert!(matches!(
        s.apply(evaluated, dispatch::Outcome::Invalid).unwrap(),
        dispatch::Applied::Held
    ));
    assert_eq!(
        s.routing_hold(&id).unwrap().as_deref(),
        Some("routing_error")
    );
    assert!(s.next_work().unwrap().is_none());
    advance_starter_head(&mut s);
    assert!(s.routing_hold(&id).unwrap().is_none());
    assert!(matches!(
        s.apply(old, dispatch::Outcome::Invalid).unwrap(),
        dispatch::Applied::Stale
    ));
    assert!(s.next_work().unwrap().is_some());
}

#[test]
fn workflow_head_keeps_guidance_scope_and_frozen_run_entry() {
    let f = Fixture::new();
    let mut s = f.open();
    let first = issue(&mut s);
    let second = issue(&mut s);
    let item = Uuid::new_v4();
    s.edit_prompt(
        USER,
        item,
        EditPrompt {
            workflow_revision: Some(2),
            base_revision: 0,
            state: Some(WorkflowStateId::IMPLEMENT),
            name: "fixture guidance".into(),
            body: Some("retained instructions".into()),
        },
    )
    .unwrap();
    let a = claim(&mut s);
    let execution_id = start(&mut s, &a);
    let original = serde_json::to_value(s.launch(a.run_id, &a.run_key).unwrap()).unwrap();
    assert_eq!(original["issue_id"], first.to_string());
    assert_eq!(original["workflow_revision"], 2);
    assert_eq!(original["journal_revision"], 0);
    advance_starter_head(&mut s);
    assert_eq!(s.show(USER, first).unwrap()["workflow_revision"], 13);
    assert_eq!(
        serde_json::to_value(s.launch(a.run_id, &a.run_key).unwrap()).unwrap(),
        original
    );
    let receipt = s
        .append_journal(
            a.run_id,
            &a.run_key,
            JournalAppend {
                execution_id,
                request_id: Uuid::new_v4(),
                body: "learned on the original entry".into(),
            },
        )
        .unwrap();
    assert_eq!(receipt["workflow_revision"], 2);
    assert_eq!(receipt["revision"], 1);
    let frozen = s
        .frozen_journal(a.run_id, &a.run_key, execution_id, 0)
        .unwrap();
    assert_eq!(frozen["through"], 0);
    assert_eq!(frozen["entries"], json!([]));
    let current = s
        .owner_journal(USER, 13, WorkflowStateId::IMPLEMENT, 0)
        .unwrap();
    assert_eq!(
        current["entries"][0]["body"],
        "learned on the original entry"
    );
    s.finish(a.run_id, &a.run_key, execution_id, finish())
        .unwrap();
    report(&mut s, &a, Uuid::new_v4(), Ownership::Stopped);
    assert!(assignment(&mut s).is_none());
    report(&mut s, &a, execution_id, Ownership::Stopped);
    let b = claim(&mut s);
    start(&mut s, &b);
    let next = s.launch(b.run_id, &b.run_key).unwrap();
    assert_eq!(next.issue_id, second);
    assert_eq!(next.workflow_revision, 13);
    assert_eq!(next.guidance, "retained instructions");
    assert_eq!(next.prompt_versions.unwrap()[0].item, item);
    assert_eq!(next.journal_revision, Some(1));
    assert_eq!(s.show(USER, first).unwrap()["run"]["launch"], original);
}
