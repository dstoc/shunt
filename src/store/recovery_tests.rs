use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

const USER: &str = "test-user";
const RUNNER: &str = "test-runner";

pub(super) struct Fixture {
    dir: tempfile::TempDir,
    now: Arc<AtomicI64>,
}

impl Fixture {
    pub(super) fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            now: Arc::new(AtomicI64::new(1000)),
        }
    }
    pub(super) fn at(&self, second: i64) {
        self.now.store(1000 + second, Ordering::SeqCst);
    }
    pub(super) fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("db")
    }

    pub(super) fn open(&self) -> Store {
        self.open_path(&self.path())
    }

    pub(super) fn open_path(&self, path: &Path) -> Store {
        let clock = self.now.clone();
        let store = Store::open_at(
            path,
            Keys::new(&"ab".repeat(32), USER, RUNNER, Some("sk-she-test")).unwrap(),
            None,
            Box::new(move || clock.load(Ordering::SeqCst)),
        )
        .unwrap();
        // Legacy dispatch is exercised only in these Store fixtures.
        store
            .db
            .execute(
                "UPDATE routing_policy SET source=? WHERE singleton=1 AND source IS NULL",
                [dispatch::DEFAULT_SOURCE],
            )
            .unwrap();
        store
    }
}

/// A disposable local repository used by private sibling claim fixtures.
pub(super) fn local_git_fixture(fixture: &Fixture) -> std::path::PathBuf {
    use std::process::Command;

    let path = fixture.dir.path().join("fixture-repository");
    std::fs::create_dir(&path).unwrap();
    for args in [
        vec!["init", "--initial-branch=main"],
        vec!["commit", "--allow-empty", "-m", "fixture checkout"],
    ] {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(&path)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
    }
    path
}

pub(super) fn repository_fixture_item(
    project: &str,
    path: &Path,
    reference: Option<&str>,
) -> context::UpsertContextItem {
    use shunt::context::{ContextPayload, ContextScope, RepositorySpec};

    context::UpsertContextItem {
        item_id: Uuid::new_v4(),
        base_revision: 0,
        scope: ContextScope::Project {
            project_id: project.into(),
        },
        position: 0,
        name: "fixture-repository".into(),
        payload: ContextPayload::Repository(RepositorySpec {
            source: path.to_str().unwrap().into(),
            reference: reference.map(str::to_owned),
            checkout_dir: "workspace".into(),
        }),
    }
}

pub(super) fn register_fixture_sibling(
    fixture: &Fixture,
    store: &mut Store,
    project: &str,
    workflow: &str,
) -> Result<Uuid> {
    let path = local_git_fixture(fixture);
    store.owner_context_put(
        USER,
        Some(project),
        repository_fixture_item(project, &path, Some("main")),
    )?;
    store.register_agent(
        RUNNER,
        Uuid::new_v4(),
        (project, workflow, WorkflowStateId::IMPLEMENT.as_str()),
        "local",
        |_| Ok(()),
    )
}

pub(super) fn issue(s: &mut Store) -> Uuid {
    s.create(
        USER,
        None,
        CreateIssue {
            workflow_id: None,
            request_id: Uuid::new_v4(),
            title: "verify recovery".into(),
            description: None,
            blocked_by: Default::default(),
            blocks: Default::default(),
            parent: None,
            duplicate_of: None,
        },
    )
    .unwrap()
    .issue_id
}
pub(crate) fn project_backup_source(path: &Path) -> anyhow::Result<(Uuid, Uuid, u32)> {
    let fixture = Fixture::new();
    let mut store = fixture.open_path(path);
    let primary = issue(&mut store);
    let workflow_id = Uuid::new_v4();
    let state = Uuid::new_v4();
    let workflow = store.create_workflow(
        USER,
        &serde_json::to_vec(&json!({
            "id": workflow_id, "name": "Operations", "initial_state_id": state,
            "states": [{"id": state, "name": "Work", "category": "active", "position": 0}],
            "transitions": []
        }))?,
    )?;
    let mut tx = store
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    project_registry::create(&mut tx, "ops", "Ops / West", workflow_id, workflow.revision)?;
    tx.commit()?;
    let sibling = store
        .create_in_project(
            "ops",
            CreateIssue {
                workflow_id: None,
                request_id: Uuid::new_v4(),
                title: "check operations".into(),
                description: None,
                blocked_by: Default::default(),
                blocks: Default::default(),
                parent: None,
                duplicate_of: None,
            },
        )?
        .issue_id;
    use crate::project_pause::SetPickup;
    let (before, changed) = project_pause::set_pickup(
        &mut store.db,
        "ops",
        false,
        SetPickup {
            base_revision: 1,
            paused: true,
        },
        "user",
    )?;
    assert!(changed);
    assert_eq!((before.paused, before.revision), (true, 2));
    let untouched = store.project_pickup(USER, None)?;
    assert_eq!((untouched.paused, untouched.revision), (false, 1));
    store.set_project_pickup(
        USER,
        None,
        SetPickup {
            base_revision: 1,
            paused: true,
        },
    )?;
    let (resumed, changed) = project_pause::set_pickup(
        &mut store.db,
        "ops",
        false,
        SetPickup {
            base_revision: 2,
            paused: false,
        },
        "user",
    )?;
    assert!(changed);
    assert_eq!((resumed.paused, resumed.revision), (false, 3));
    let (_, changed) = project_pause::set_pickup(
        &mut store.db,
        "ops",
        false,
        SetPickup {
            base_revision: 2,
            paused: false,
        },
        "user",
    )?;
    assert!(!changed);
    Ok((primary, sibling, workflow.revision))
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
    if s.fixture_connection().revision().is_none() {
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
    match s
        .delivery(s.fixture_connection().revision().unwrap().0)
        .unwrap()
    {
        dispatch::Delivery::Pending(assignment) => assignment,
        dispatch::Delivery::Superseded => panic!("current generation superseded"),
    }
}
pub(super) fn claim(s: &mut Store) -> Assignment {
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
            checkouts: vec![],
        },
        usage: Some(json!({"input_tokens":11})),
        log_status: None,
    }
}
fn events(s: &Store, kind: &str) -> usize {
    s.db.query_row("SELECT count(*) FROM activity WHERE kind=?", [kind], |r| {
        r.get(0)
    })
    .unwrap()
}

fn assert_legacy_recovery_is_excluded_from_agent_export(s: &Store, run: Uuid) {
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
            None,
            Ok(crate::usage_export::ExportUsage {
                since: timestamp,
                until: timestamp + 1,
                cursor: None,
            }),
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(page).unwrap(),
        json!({"items":[],"next_cursor":null})
    );
}

#[test]
fn refused_backlog_activation_leaves_recovery_to_legacy_lifecycle_or_tick() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let id = issue(&mut store);
    store
        .owner_create_project(
            USER,
            crate::project_pause::CreateProject {
                id: "ops".into(),
                name: "Operations".into(),
                workflow_id: definitions::STARTER_WORKFLOW,
                workflow_revision: WORKFLOW_REVISION,
            },
        )
        .unwrap();
    claim(&mut store);
    let version = store.show(USER, id).unwrap()["version"].as_i64().unwrap();
    let observation = || LifecycleAction {
        base_version: version,
        workflow_revision: WORKFLOW_REVISION,
        evidence_versions: Vec::new(),
    };

    fixture.at(300);
    assert!(matches!(
        store.activate_backlog(id, USER, Some("ops"), "complete", observation()),
        Err(Error::Missing)
    ));
    assert_eq!(events(&store, "run_finished"), 0);
    assert!(matches!(
        store.activate_backlog(id, USER, None, "complete", observation()),
        Err(Error::Conflict("activation requires a backlog entry"))
    ));
    assert_eq!(events(&store, "run_finished"), 0);

    assert!(matches!(
        store.lifecycle_action(id, USER, "complete", observation()),
        Err(Error::Conflict(_))
    ));
    assert_eq!(events(&store, "run_finished"), 1);
    assert_eq!(
        store.show(USER, id).unwrap()["run"]["recovery"],
        "launch_timeout"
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
    assert_legacy_recovery_is_excluded_from_agent_export(&s, a.run_id);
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
                evidence_versions: vec![],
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
    assert_legacy_recovery_is_excluded_from_agent_export(&s, a.run_id);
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
    s.stream_closed(s.fixture_connection().revision().unwrap().0);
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
        "sk-she-test",
        "complete",
        TakeAction {
            evidence_versions: vec![],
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
    assert_eq!(
        s.routing_hold(&id.to_string()).unwrap().as_deref(),
        Some("waiting")
    );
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
        dispatch::Delivery::Pending(None)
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
            "sk-she-test",
            "complete",
            TakeAction {
                evidence_versions: vec![],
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
        .change_duplicate(USER, None, first, ChangeDuplicate::Add { target: root })
        .unwrap();
    assert!(matches!(
        store.apply(work, choices).unwrap(),
        dispatch::Applied::Stale
    ));
    store.set_blocker(USER, dependent, first, true).unwrap();
    let work = store.next_work().unwrap().unwrap();
    let choices = policy_call(|| work.evaluate());
    store
        .change_duplicate(USER, None, first, ChangeDuplicate::Remove { target: root })
        .unwrap();
    assert!(matches!(
        store.apply(work, choices).unwrap(),
        dispatch::Applied::Stale
    ));
    assert!(matches!(
        store.delivery(generation).unwrap(),
        dispatch::Delivery::Pending(None)
    ));
    let run = claim(&mut store);
    assert_eq!(
        store.show(USER, first).unwrap()["run"]["id"],
        run.run_id.to_string()
    );
    assert_eq!(store.show(USER, dependent).unwrap()["status"], "blocked");
}

#[test]
fn delegated_duplicate_settlements_bind_each_optional_run_to_its_subject() -> anyhow::Result<()> {
    use crate::integration_grant::{Capabilities, Capability, DesiredGrant};
    use crate::integration_key::{Change, Mutation, Operation};

    for settle_dependent in [false, true] {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let alias = issue(&mut store);
        let canonical = issue(&mut store);
        let (reserved_issue, write, peer) = if settle_dependent {
            // Removing this alias's duplicate target reopens the blocker and
            // settles a dependent's pending reservation, not the alias's.
            let dependent = issue(&mut store);
            store.move_issue(
                USER,
                None,
                canonical,
                DirectMove {
                    state: WorkflowStateId::DONE.as_str().parse()?,
                    base_version: 1,
                    workflow_id: None,
                },
            )?;
            store.change_duplicate(
                USER,
                None,
                alias,
                ChangeDuplicate::Add { target: canonical },
            )?;
            store.set_blocker(USER, dependent, alias, true)?;
            (
                dependent,
                ChangeDuplicate::Remove {
                    target: canonical.to_string(),
                },
                dependent,
            )
        } else {
            // Adding a duplicate target settles the alias's own reservation.
            (
                alias,
                ChangeDuplicate::Add {
                    target: canonical.to_string(),
                },
                canonical,
            )
        };

        let Mutation::Provisioned(actor) = store.change_integration_key(
            USER,
            "relation-editor",
            Change {
                expected: None,
                operation: Operation::Register,
            },
        )?
        else {
            anyhow::bail!("expected a provisioned credential")
        };
        let version = store
            .external_project_grant(USER, "relation-editor")?
            .version;
        store.set_external_project_grant(
            USER,
            "relation-editor",
            version,
            DesiredGrant::Selected {
                project_ids: vec!["default".into()],
                capabilities: Capabilities::from([Capability::EditIssueRelations]),
            },
        )?;
        let run = claim(&mut store).run_id.to_string();
        let reserved = store
            .db
            .query_row("SELECT issue_id FROM runs WHERE id=?", [&run], |r| {
                r.get::<_, String>(0)
            })?;
        assert_eq!(reserved, reserved_issue.to_string());

        store.change_relation_references(
            &actor.bearer,
            Some("default"),
            &alias.to_string(),
            RelationKind::Duplicate,
            write,
        )?;
        let (sequence, primary, related): (i64, Option<String>, Option<String>) =
            store.db.query_row(
                "SELECT a.sequence,a.run_id,r.run_id FROM external_issue_graph_audit m
             JOIN activity a USING(sequence)
             JOIN activity_related r ON r.sequence=a.sequence AND r.issue_id=?",
                [peer.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        if settle_dependent {
            assert_eq!((primary, related), (None, Some(run.clone())));
        } else {
            assert_eq!((primary, related), (Some(run.clone()), None));
        }
        super::project_graph::verify(&store.db)?;

        // Adding a second reference to the real settled run does not disturb
        // the inverse settlement witness. It still cannot name another issue.
        let tx = store.db.transaction()?;
        if settle_dependent {
            tx.execute(
                "UPDATE activity SET run_id=? WHERE sequence=?",
                params![run, sequence],
            )?;
        } else {
            tx.execute(
                "UPDATE activity_related SET run_id=? WHERE sequence=? AND issue_id=?",
                params![run, sequence, peer.to_string()],
            )?;
        }
        assert!(
            super::project_graph::verify(&tx)
                .unwrap_err()
                .to_string()
                .contains("invalid integration issue graph audit")
        );
        tx.rollback()?;
        super::project_graph::verify(&store.db)?;
        drop(store);
        let bundle = fixture.path().with_file_name("delegated-graph-backup");
        let schema = schema_reference()?;
        crate::backup::backup(&fixture.path(), &bundle, &schema)?;
        crate::backup::verify(&bundle, &schema)?;
    }
    Ok(())
}

#[test]
fn replayed_duplicate_and_create_leave_expiry_to_the_next_real_write_or_tick() {
    let f = Fixture::new();
    let mut s = f.open();
    let target = issue(&mut s);
    let dependent = issue(&mut s);
    let request_id = Uuid::new_v4();
    let create = || CreateIssue {
        workflow_id: None,
        request_id,
        title: "alias".into(),
        description: None,
        parent: None,
        duplicate_of: Some(target.to_string()),
        blocked_by: Default::default(),
        blocks: [dependent.to_string()].into(),
    };
    let alias = s.create(USER, None, create()).unwrap().issue_id;
    claim(&mut s);
    f.at(300);
    assert_eq!(s.create(USER, None, create()).unwrap().issue_id, alias);
    assert_eq!(events(&s, "run_finished"), 0);
    s.change_duplicate(USER, None, alias, ChangeDuplicate::Add { target })
        .unwrap();
    assert_eq!(events(&s, "run_finished"), 0);
    s.change_duplicate(USER, None, alias, ChangeDuplicate::Remove { target })
        .unwrap();
    assert_eq!(events(&s, "run_finished"), 1);
    assert_eq!(
        s.show(USER, target).unwrap()["run"]["recovery"],
        "launch_timeout"
    );
}

fn register_proposal_agent(s: &mut Store) -> (Uuid, String) {
    let run = s
        .register_agent(
            RUNNER,
            Uuid::new_v4(),
            (
                agent_work::PROJECT,
                &definitions::STARTER_WORKFLOW.to_string(),
                WorkflowStateId::IMPLEMENT.as_str(),
            ),
            "local",
            |_| Ok(()),
        )
        .unwrap();
    (run, s.keys.issue(run))
}

fn admit_and_claim(s: &mut Store, parent: Uuid, run: Uuid, key: &str) -> (Uuid, Uuid) {
    let execution = Uuid::new_v4();
    s.admit_agent(run, key, execution, |_| Ok(())).unwrap();
    let view = s.show(USER, parent).unwrap();
    let claim = s
        .claim_issue(
            run,
            key,
            execution,
            agents::ClaimRequest {
                issue: parent,
                request: Uuid::new_v4(),
                version: view["version"].as_i64().unwrap(),
            },
            |_, _| Ok(None),
        )
        .unwrap();
    (execution, claim)
}

#[test]
fn handoff_remains_progress_through_unstarted_timeout_and_later_claim_stall() {
    let fixture = Fixture::new();
    let mut s = fixture.open();
    let parent = issue(&mut s);
    let (run, key) = register_proposal_agent(&mut s);
    let (execution, claim) = admit_and_claim(&mut s, parent, run, &key);
    let child = s
        .propose(
            run,
            &key,
            ProposeIssue {
                parent: None,
                execution_id: execution,
                request_id: Uuid::new_v4(),
                title: "child".into(),
                description: None,
                blocked_by: Default::default(),
                blocks: [parent.to_string()].into(),
            },
        )
        .unwrap()
        .issue_id;
    let observed = s.show(USER, parent).unwrap()["version"].as_i64().unwrap();
    s.confirm_handoff(
        run,
        &key,
        parent,
        ConfirmHandoff {
            execution_id: execution,
            base_version: observed,
        },
    )
    .unwrap();
    assert_eq!(
        s.finish(run, &key, execution, finish())
            .unwrap()
            .receipt
            .outcome,
        "progress"
    );
    assert!(
        s.register_agent(
            RUNNER,
            Uuid::new_v4(),
            (
                agent_work::PROJECT,
                &definitions::STARTER_WORKFLOW.to_string(),
                WorkflowStateId::IMPLEMENT.as_str()
            ),
            "local",
            |_| Ok(())
        )
        .is_err()
    );
    s.ownership(
        run,
        RUNNER,
        OwnershipReport {
            execution_id: execution,
            observation: Ownership::Stopped,
        },
    )
    .unwrap();
    assert_eq!(s.show(USER, parent).unwrap()["status"], "blocked");
    s.review(
        USER,
        child,
        Review {
            base_version: 1,
            decision: ReviewDecision::Reject,
        },
    )
    .unwrap();
    let (unstarted, _) = register_proposal_agent(&mut s);
    fixture.at(300);
    s.sweep_at(1300).unwrap();
    assert_eq!(
        json!(s.agent_history(USER, unstarted).unwrap())["recovery"],
        "launch_timeout"
    );
    assert_eq!(s.show(USER, parent).unwrap()["strikes"], 0);

    drop(s);
    let mut s = fixture.open();
    let (later, later_key) = register_proposal_agent(&mut s);
    let (execution, _) = admit_and_claim(&mut s, parent, later, &later_key);
    assert_eq!(
        s.finish(later, &later_key, execution, finish())
            .unwrap()
            .receipt
            .outcome,
        "stalled"
    );
    assert_eq!(s.show(USER, parent).unwrap()["strikes"], 1);
    let progress = json!(s.agent_history(USER, run).unwrap());
    assert_eq!(progress["settlement"]["outcome"], "progress");
    assert_eq!(progress["claims"][0]["outcome"], "handed_off");
    let receipt: i64 =
        s.db.query_row(
            "SELECT base_version FROM claim_handoffs WHERE claim_id=?",
            [claim.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipt, observed);
}

#[test]
fn proposal_and_handoff_recheck_admission_ownership_and_deadline_before_replay() {
    let f = Fixture::new();
    let mut s = f.open();
    let parent = issue(&mut s);
    let (run, key) = register_proposal_agent(&mut s);
    let request = Uuid::new_v4();
    let body = |execution_id| ProposeIssue {
        parent: None,
        execution_id,
        request_id: request,
        title: "propose".into(),
        description: None,
        blocked_by: Default::default(),
        blocks: [parent.to_string()].into(),
    };
    let wrong = Uuid::new_v4();
    assert!(s.propose(run, &key, body(wrong)).is_err());
    let (owner, _) = admit_and_claim(&mut s, parent, run, &key);
    assert!(s.propose(run, &key, body(wrong)).is_err());
    for other_key in [USER, RUNNER, "sk-she-test"] {
        assert!(s.propose(run, other_key, body(owner)).is_err());
    }
    let child = s.propose(run, &key, body(owner)).unwrap().issue_id;
    let observed = s.show(USER, parent).unwrap()["version"].as_i64().unwrap();
    let confirm = |execution_id, base_version| ConfirmHandoff {
        execution_id,
        base_version,
    };
    assert!(
        s.confirm_handoff(run, &key, parent, confirm(wrong, observed))
            .is_err()
    );
    assert!(
        s.confirm_handoff(run, &key, parent, confirm(owner, observed - 1))
            .is_err()
    );
    s.confirm_handoff(run, &key, parent, confirm(owner, observed))
        .unwrap();
    let released = s.show(USER, parent).unwrap();
    assert_eq!(s.propose(run, &key, body(owner)).unwrap().issue_id, child);
    assert_eq!(s.show(USER, parent).unwrap(), released);
    f.at(300);
    assert!(s.propose(run, &key, body(owner)).is_err());
    assert!(
        s.confirm_handoff(run, &key, parent, confirm(owner, observed))
            .is_err()
    );
    let stopped = json!(s.agent_history(USER, run).unwrap());
    assert_eq!(stopped["recovery"], "interrupted");
    assert!(stopped["settlement"].is_null());
    assert_eq!(stopped["stop_pending"], true);
    assert_eq!(stopped["claims"][0]["outcome"], "handed_off");
    assert_eq!(events(&s, "claim_handoff_confirmed"), 1);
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
    s.ownership(
        run,
        RUNNER,
        OwnershipReport {
            execution_id: owner,
            observation: Ownership::Stopped,
        },
    )
    .unwrap();
    assert_eq!(s.show(USER, parent).unwrap()["strikes"], 0);
}

#[test]
fn proposal_replay_retains_original_intent_after_default_change_and_revocation() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let parent = issue(&mut store);
    let (run, key) = register_proposal_agent(&mut store);
    let (execution_id, _) = admit_and_claim(&mut store, parent, run, &key);
    let request_id = Uuid::new_v4();
    let request = || ProposeIssue {
        parent: None,
        execution_id,
        request_id,
        title: "exact original proposal".into(),
        description: None,
        blocked_by: Default::default(),
        blocks: Default::default(),
    };
    let child = store.propose(run, &key, request()).unwrap().issue_id;
    let proposal_actor = |store: &Store, actor: &str| {
        store
            .db
            .execute(
                "UPDATE activity SET actor=? WHERE kind='issue_proposed' AND issue_id=?",
                params![actor, child.to_string()],
            )
            .unwrap()
    };
    assert_eq!(proposal_actor(&store, USER), 1);
    assert!(matches!(
        store.propose(run, &key, request()),
        Err(Error::Conflict(
            "request ID already used for a different proposal"
        ))
    ));
    assert_eq!(proposal_actor(&store, &run.to_string()), 1);
    let mut explicit = request();
    explicit.title = "different proposal".into();
    assert!(matches!(
        store.propose(run, &key, explicit),
        Err(Error::Conflict(_))
    ));

    let mut changed_version = request();
    changed_version.blocks.insert(parent.to_string());
    assert!(matches!(
        store.propose(run, &key, changed_version),
        Err(Error::Conflict(_))
    ));

    // Publish a fixture definition through the existing head model. The claim's
    // issue and state entry stay intact until the real transition below.
    advance_starter_head(&mut store, Some(INTAKE));
    assert_eq!(store.propose(run, &key, request()).unwrap().issue_id, child);
    store
        .review(
            USER,
            child,
            Review {
                base_version: 1,
                decision: ReviewDecision::Approve,
            },
        )
        .unwrap();
    assert_eq!(store.show(USER, child).unwrap()["workflow_state"], INTAKE);

    let version = store.show(USER, parent).unwrap()["version"]
        .as_i64()
        .unwrap();
    store
        .external_action(
            parent,
            "sk-she-test",
            "complete",
            TakeAction {
                base_version: version,
                evidence_versions: vec![],
            },
        )
        .unwrap();
    assert_eq!(
        json!(store.agent_history(USER, run).unwrap())["claims"][0]["outcome"],
        "revoked"
    );
    let parent_view = store.show(USER, parent).unwrap();
    assert_eq!(store.propose(run, &key, request()).unwrap().issue_id, child);
    let mut fresh = request();
    fresh.request_id = Uuid::new_v4();
    assert!(store.propose(run, &key, fresh).is_ok());

    assert!(store.propose(run, "wrong-run-key", request()).is_err());
    let mut wrong_execution = request();
    wrong_execution.execution_id = Uuid::new_v4();
    assert!(store.propose(run, &key, wrong_execution).is_err());
    assert_eq!(store.show(USER, parent).unwrap(), parent_view);
    assert_eq!(events(&store, "issue_proposed"), 2);
}

#[test]
fn failed_proposal_or_review_projection_rolls_back_the_receipt_and_blocker_change() {
    let f = Fixture::new();
    let mut s = f.open();
    let parent = issue(&mut s);
    let (run, key) = register_proposal_agent(&mut s);
    let (owner, _) = admit_and_claim(&mut s, parent, run, &key);
    let request_id = Uuid::new_v4();
    let body = || ProposeIssue {
        parent: None,
        execution_id: owner,
        request_id,
        blocked_by: Default::default(),
        title: "atomic".into(),
        description: None,
        blocks: [parent.to_string()].into(),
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
    assert!(s.propose(run, &key, body()).is_err());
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
    let child = s.propose(run, &key, body()).unwrap().issue_id;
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
        workflow_id: None,
        request_id,
        title: "prerequisite".into(),
        description: None,
        parent: None,
        duplicate_of: None,
        blocked_by: Default::default(),
        blocks: [dependent.to_string()].into(),
    };
    let prerequisite = s.create(USER, None, create()).unwrap().issue_id;
    let claim = claim(&mut s);
    assert_eq!(
        s.show(USER, waiting).unwrap()["run"]["id"],
        claim.run_id.to_string()
    );
    f.at(300);

    assert_eq!(
        s.create(USER, None, create()).unwrap().issue_id,
        prerequisite
    );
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
        dispatch::Delivery::Pending(None)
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
fn revision_install_create_replay_and_late_activation_failure_are_atomic() {
    use shunt::workflow_graph::{
        ActionActor, State, StateCategory, Transition, WorkflowDefinition,
    };
    fn install(store: &mut Store, definition: &WorkflowDefinition) -> anyhow::Result<()> {
        let tx = store.db.transaction()?;
        definitions::install(&tx, definition)?;
        tx.commit()?;
        Ok(())
    }
    let f = Fixture::new();
    let mut store = f.open();
    let intake = Uuid::new_v4();
    let active = Uuid::new_v4();
    let mut definition = WorkflowDefinition {
        revision: 12,
        id: Uuid::new_v4(),
        name: "Imported fixture".into(),
        description: None,
        initial_state_id: intake,
        states: vec![
            State {
                id: intake,
                name: "Intake".into(),
                position: 0,
                category: StateCategory::Backlog,
            },
            State {
                id: active,
                name: "Build".into(),
                position: 1,
                category: StateCategory::Active,
            },
        ],
        transitions: vec![Transition {
            id: Uuid::new_v4(),
            action: "activate".into(),
            source_state_id: intake,
            destination_state_id: active,
            actors: Some(vec![ActionActor::External {
                name: "tracer".into(),
            }]),
            requirements: vec![],
        }],
    };
    install(&mut store, &definition).unwrap();
    install(&mut store, &definition).unwrap();
    definition.states[1].name = "Changed".into();
    assert!(install(&mut store, &definition).is_err());
    definition.revision = 13;
    assert!(install(&mut store, &definition).is_err());
    let request = Uuid::new_v4();
    store
        .set_project_default_workflow(
            USER,
            None,
            crate::project_pause::SetDefaultWorkflow {
                base_revision: 1,
                workflow_id: definition.id,
            },
        )
        .unwrap();
    let create = || CreateIssue {
        workflow_id: None,
        request_id: request,
        title: "held".into(),
        description: None,
        blocks: Default::default(),
        blocked_by: Default::default(),
        parent: None,
        duplicate_of: None,
    };
    let id = store.create(USER, None, create()).unwrap().issue_id;
    assert_eq!(store.create(USER, None, create()).unwrap().issue_id, id);
    store.db.execute_batch("CREATE TEMP TRIGGER fail_event BEFORE INSERT ON activity WHEN NEW.action='activate' BEGIN SELECT RAISE(ABORT,'fixture failure');END;").unwrap();
    assert!(matches!(
        store.external_action(
            id,
            "sk-she-test",
            "activate",
            TakeAction {
                evidence_versions: vec![],
                base_version: 1
            }
        ),
        Err(Error::Database(_))
    ));
    let view = store.show(USER, id).unwrap();
    assert_eq!(view["state_entry_version"], 1);
    assert_eq!(view["version"], 1);
    assert_eq!(view["workflow_state"], intake.to_string());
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

const INTAKE: &str = "00000000-0000-0000-0000-000000000013";

pub(super) fn advance_starter_head(store: &mut Store, initial: Option<&str>) {
    let workflow = definitions::STARTER_WORKFLOW.to_string();
    let tx = store.db.transaction().unwrap();
    // Exercise read paths without exposing a workflow-edit operation.
    tx.execute(
        "INSERT INTO workflow_states(revision,id,kind,name,position)
         SELECT 13,id,kind,name,position FROM workflow_states WHERE revision=2",
        [],
    )
    .unwrap();
    if let Some(initial) = initial {
        tx.execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position)
             VALUES(13,?,'active','Intake',2)",
            [initial],
        )
        .unwrap();
    }
    tx.execute(
        "INSERT INTO workflow_definitions(revision,initial,workflow_id,name,description)
         SELECT 13,coalesce(?1,initial),workflow_id,name,description
         FROM workflow_definitions WHERE (revision,workflow_id)=(2,?2)",
        params![initial, workflow],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO workflow_edges(revision,source,action,destination,id,actors_unrestricted,
                                    run,external,user_action)
         SELECT 13,source,action,destination,id,actors_unrestricted,run,external,user_action
         FROM workflow_edges WHERE revision=2",
        [],
    )
    .unwrap();
    if let Some(initial) = initial {
        tx.execute(
            "INSERT INTO workflow_edges(revision,source,action,destination,id,actors_unrestricted,run,external,user_action)
             VALUES(13,?,'activate',?,'00000000-0000-0000-0000-000000000014',0,0,1,0)",
            params![initial, WorkflowStateId::IMPLEMENT.as_str()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO workflow_edge_external_actors(revision,edge_id,name)
             VALUES(13,'00000000-0000-0000-0000-000000000014','tracer')",
            [],
        )
        .unwrap();
    }
    tx.execute(
        "UPDATE workflow_heads SET revision=13 WHERE id=?",
        [&workflow],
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
    advance_starter_head(&mut s, None);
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
    advance_starter_head(&mut s, None);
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

#[test]
fn issue_handoff_refuses_ambiguous_history_without_appending_evidence() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let parent = issue(&mut store);
    let (run, key) = register_proposal_agent(&mut store);
    let (execution, claim) = admit_and_claim(&mut store, parent, run, &key);
    store
        .propose(
            run,
            &key,
            ProposeIssue {
                parent: None,
                execution_id: execution,
                request_id: Uuid::new_v4(),
                title: "fixture blocker".into(),
                description: None,
                blocked_by: Default::default(),
                blocks: [parent.to_string()].into(),
            },
        )
        .unwrap();
    let observed = store.show(USER, parent).unwrap()["version"]
        .as_i64()
        .unwrap();
    let confirm = || ConfirmHandoff {
        execution_id: execution,
        base_version: observed,
    };
    store.confirm_handoff(run, &key, parent, confirm()).unwrap();

    crate::backup::verify_persisted_runs(&store.db).unwrap();

    let duplicate = Uuid::new_v4().to_string();
    store
        .db
        .execute(
            "INSERT INTO claims(id,run_id,issue_id,state_entry,observed_version,request_id,outcome)
         SELECT ?1,run_id,issue_id,state_entry,observed_version,?1,outcome FROM claims WHERE id=?2",
            params![duplicate, claim.to_string()],
        )
        .unwrap();
    store
        .db
        .execute(
            "INSERT INTO claim_handoffs(claim_id,base_version,blockers)
         SELECT ?1,base_version,blockers FROM claim_handoffs WHERE claim_id=?2",
            params![duplicate, claim.to_string()],
        )
        .unwrap();
    // Each receipt has a matching causal event. The selector itself is ambiguous.
    let tx = store.db.transaction().unwrap();
    agents::claim_event(&tx, "claim_handoff_confirmed", &duplicate).unwrap();
    tx.commit().unwrap();
    let before = store.show(USER, parent).unwrap();
    assert!(matches!(
        store.confirm_handoff(run, &key, parent, confirm()),
        Err(Error::Conflict("ambiguous handoff receipt"))
    ));
    assert_eq!(store.show(USER, parent).unwrap(), before);
    assert_eq!(events(&store, "claim_handoff_confirmed"), 2);
    let message = "ambiguous handoff receipt history";
    assert_eq!(
        crate::backup::verify_persisted_runs(&store.db)
            .unwrap_err()
            .to_string(),
        message
    );
    drop(store);
    let startup = Store::open(
        &fixture.path(),
        Keys::new(&"ab".repeat(32), USER, RUNNER, Some("sk-she-test")).unwrap(),
        None,
    );
    assert_eq!(startup.err().unwrap().to_string(), message);
}

#[test]
fn hierarchy_child_fences_only_a_pending_parent_reservation() -> anyhow::Result<()> {
    for admitted in [false, true] {
        let f = Fixture::new();
        let mut store = f.open();
        let parent = issue(&mut store);
        let pending = claim(&mut store);
        if admitted {
            start(&mut store, &pending);
        }
        let child = issue(&mut store);
        store.change_relation_references(
            USER,
            Some("default"),
            &child.to_string(),
            RelationKind::Parent,
            ChangeRelation::Add {
                target: parent.to_string(),
            },
        )?;
        let recovery: Option<String> = store.db.query_row(
            "SELECT recovery FROM runs WHERE id=?",
            [pending.run_id.to_string()],
            |r| r.get(0),
        )?;
        assert_eq!(
            recovery.as_deref(),
            (!admitted).then_some("blocked_before_start")
        );
        crate::backup::verify_persisted_runs(&store.db)?;
    }
    Ok(())
}
