use super::*;
use recovery_tests::{Fixture, issue};

const RUNNER: &str = "test-runner";

fn launch(store: &mut Store) -> (Uuid, String, Uuid) {
    let request = Uuid::new_v4();
    let run = store
        .register_agent(
            RUNNER,
            request,
            (
                agent_work::PROJECT,
                &definitions::STARTER_WORKFLOW.to_string(),
                WorkflowStateId::IMPLEMENT.as_str(),
            ),
            "local",
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(
        store
            .register_agent(
                RUNNER,
                request,
                (
                    agent_work::PROJECT,
                    &definitions::STARTER_WORKFLOW.to_string(),
                    WorkflowStateId::IMPLEMENT.as_str()
                ),
                "local",
                |_| panic!("replay reevaluated")
            )
            .unwrap(),
        run
    );
    assert!(matches!(
        store.register_agent(
            RUNNER,
            request,
            (
                agent_work::PROJECT,
                &definitions::STARTER_WORKFLOW.to_string(),
                WorkflowStateId::DONE.as_str()
            ),
            "local",
            |_| Ok(())
        ),
        Err(Error::Conflict(_))
    ));
    let key = store.keys.issue(run);
    let execution = Uuid::new_v4();
    store.admit_agent(run, &key, execution, |_| Ok(())).unwrap();
    store.admit_agent(run, &key, execution, |_| Ok(())).unwrap();
    (run, key, execution)
}

fn request(issue: Uuid) -> agents::ClaimRequest {
    agents::ClaimRequest {
        issue,
        request: Uuid::new_v4(),
        version: 1,
    }
}

fn count(store: &Store, sql: &str) -> i64 {
    store.db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn action() -> TakeClaimAction {
    TakeClaimAction {
        base_version: 1,
        evidence_versions: vec![],
        workflow_revision: WORKFLOW_REVISION,
    }
}

fn add_sibling_project(store: &Store) {
    store
        .db
        .execute(
            "INSERT INTO projects(id,name,default_workflow_id)
         SELECT 'sibling','sibling',default_workflow_id FROM configured_project JOIN projects USING(id)",
            [],
        )
        .unwrap();
}

#[test]
fn run_key_issue_reads_follow_the_admitted_project_on_every_page() -> anyhow::Result<()> {
    use crate::issue_comments::{AppendComment, ListComments};
    use crate::issue_list::IssueList;

    const OWNER: &str = "test-user";
    const SIBLING: &str = "sibling";
    let fixture = Fixture::new();
    let mut store = fixture.open();
    add_sibling_project(&store);
    let create = |store: &mut Store, project: &str, task: &str| {
        store
            .create_in_project(
                project,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: task.into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    parent: None,
                    duplicate_of: None,
                },
            )
            .unwrap()
            .issue_id
    };
    let foreign = create(&mut store, agent_work::PROJECT, "owner project issue one");
    create(&mut store, agent_work::PROJECT, "owner project issue two");
    let target = create(&mut store, SIBLING, "agent project issue one");
    let peer = create(&mut store, SIBLING, "agent project issue two");
    for _ in 2..128 {
        create(&mut store, SIBLING, "unmatched task");
    }
    let tail = create(&mut store, SIBLING, "sparse needle");
    let query = |value| -> Result<IssueList> { Ok(serde_json::from_value(value).unwrap()) };
    let owner_page = store.list_issues(OWNER, None, query(json!({"limit": 1})))?;
    assert_eq!(owner_page.items[0].number, 1);
    assert_eq!(owner_page.items[0].issue_id, foreign.to_string());
    let foreign_cursor = owner_page.next_cursor.unwrap();
    let comment = |body: String| {
        Ok(AppendComment {
            body,
            base_version: None,
            blind: Some(true),
            request_id: Uuid::new_v4(),
        })
    };
    store.append_comment(OWNER, foreign, comment("foreign comment".into()))?;

    let workflow = definitions::STARTER_WORKFLOW.to_string();
    let run = recovery_tests::register_fixture_sibling(&fixture, &mut store, SIBLING, &workflow)?;
    let key = store.keys.issue(run);
    let execution = Uuid::new_v4();
    let scope = (run, execution);
    assert!(matches!(
        store.list_issues_for_agent(&key, scope, query(json!({}))),
        Err(Error::Unauthorized)
    ));
    store.admit_agent(run, &key, execution, |_| Ok(()))?;
    for index in 0..33 {
        store.append_agent_comment(&key, scope, target, comment(format!("comment {index}")))?;
    }
    store.append_agent_comment(&key, scope, peer, comment("unclaimed comment".into()))?;
    let version = store.show_for_agent(&key, scope, target)?.issue.version;
    store.claim_issue(
        run,
        &key,
        execution,
        agents::ClaimRequest {
            version,
            ..request(target)
        },
        |_, _| Ok(None),
    )?;

    assert!(store.show_for_agent(&key, scope, target)?.issue.claimed);
    assert!(!store.show_for_agent(&key, scope, peer)?.issue.claimed);
    let absent_state = store.list_issues_for_agent(
        &key,
        scope,
        query(json!({"claimed":true,"state":Uuid::new_v4()})),
    )?;
    assert!(absent_state.items.is_empty());
    assert!(absent_state.next_cursor.is_none());
    let first = store.list_issues_for_agent(&key, scope, query(json!({"limit": 1})))?;
    assert_eq!(first.items.len(), 1);
    assert_eq!(
        serde_json::to_value(&first.items[0])?,
        json!({
            "issue_id": target, "number": 1, "title": "agent project issue one",
            "version": version, "workflow_revision": WORKFLOW_REVISION,
            "workflow_state": WorkflowStateId::IMPLEMENT.as_str(),
            "workflow_id": workflow, "workflow_name": "Starter",
            "workflow_state_name": "Implement", "workflow_state_kind": "active",
            "effective_status": "claimed",
        })
    );
    let first_cursor = first.next_cursor.unwrap();
    let following = query(json!({"limit": 1, "cursor": first_cursor}));
    let second = store.list_issues_for_agent(&key, scope, following)?;
    assert_eq!(second.items[0].issue_id, peer.to_string());
    assert!(matches!(
        store.list_issues_for_agent(&key, scope, query(json!({"cursor": foreign_cursor}))),
        Err(Error::Invalid(
            "issue list cursor outside this project or filter"
        ))
    ));

    let sparse = store.list_issues_for_agent(
        &key,
        scope,
        query(json!({
            "search": "NEEDLE", "state": WorkflowStateId::IMPLEMENT.as_str(),
            "workflow_revision": WORKFLOW_REVISION,
        })),
    )?;
    assert!(sparse.items.is_empty());
    let sparse_next = store.list_issues_for_agent(
        &key,
        scope,
        query(json!({
            "search": "NEEDLE", "state": WorkflowStateId::IMPLEMENT.as_str(),
            "workflow_revision": WORKFLOW_REVISION, "cursor": sparse.next_cursor.unwrap(),
        })),
    )?;
    assert_eq!(sparse_next.items.len(), 1);
    assert_eq!(sparse_next.items[0].issue_id, tail.to_string());
    assert!(sparse_next.next_cursor.is_none());

    let history = |after| Ok(ListComments { after });
    let comments = store.list_comments_for_agent(&key, scope, target, history(None))?;
    assert_eq!(comments.items.len(), 32);
    let row = &comments.items[0];
    assert_eq!(
        serde_json::to_value(row)?,
        json!({
            "issue_version": 2, "sequence": row.receipt.sequence, "revision": 1,
            "timestamp": row.timestamp, "body": "comment 0",
        })
    );
    assert!(
        comments
            .items
            .iter()
            .map(|row| row.receipt.issue_version)
            .eq(2..34)
    );
    assert_eq!(comments.next_after, Some(33));
    let final_page =
        store.list_comments_for_agent(&key, scope, target, history(comments.next_after))?;
    assert_eq!(final_page.items.len(), 1);
    assert_eq!(final_page.items[0].body, "comment 32");
    assert_eq!(final_page.items[0].receipt.issue_version, 34);
    assert!(final_page.next_after.is_none());
    let unclaimed = store.list_comments_for_agent(&key, scope, peer, history(None))?;
    assert_eq!(unclaimed.items[0].body, "unclaimed comment");
    assert!(
        store
            .list_comments_for_agent(&key, scope, peer, history(Some(33)))?
            .items
            .is_empty()
    );
    for issue in [foreign, Uuid::new_v4()] {
        assert!(matches!(
            store.show_for_agent(&key, scope, issue),
            Err(Error::Missing)
        ));
        assert!(matches!(
            store.list_comments_for_agent(&key, scope, issue, history(Some(33))),
            Err(Error::Missing)
        ));
    }
    assert_eq!(
        store.list_comments(OWNER, foreign, history(None))?.items[0].body,
        "foreign comment"
    );

    for (bearer, actor) in [
        (OWNER, scope),
        (key.as_str(), (run, Uuid::new_v4())),
        (key.as_str(), (Uuid::new_v4(), execution)),
    ] {
        assert!(matches!(
            store.list_issues_for_agent(bearer, actor, query(json!({"cursor": first_cursor}))),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.list_comments_for_agent(bearer, actor, target, history(Some(33))),
            Err(Error::Unauthorized)
        ));
    }
    fixture.at(recovery::GRACE + 1);
    assert!(matches!(
        store.list_issues_for_agent(&key, scope, query(json!({"cursor": first_cursor}))),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        store.list_comments_for_agent(&key, scope, target, history(Some(33))),
        Err(Error::Unauthorized)
    ));
    Ok(())
}

#[test]
fn run_show_bounds_direct_relations_in_uuid_order() -> anyhow::Result<()> {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let center = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let mut prerequisites = Vec::new();
    let mut dependents = Vec::new();
    for _ in 0..33 {
        let before = issue(&mut store);
        let after = issue(&mut store);
        store.set_blocker("test-user", center, before, true)?;
        store.set_blocker("test-user", after, center, true)?;
        prerequisites.push(before);
        dependents.push(after);
    }
    prerequisites.sort();
    dependents.sort();
    let view = serde_json::to_value(store.show_for_agent(&key, (run, execution), center)?)?;
    let expected: Vec<_> = prerequisites[..32]
        .iter()
        .map(|id| json!({"issue_id":id,"canonical_issue_id":id}))
        .collect();
    assert_eq!(view["blocked_by"], json!(expected));
    assert_eq!(view["blocks"], json!(dependents[..32]));
    assert_eq!(view["blocked_by_truncated"], true);
    assert_eq!(view["blocks_truncated"], true);
    Ok(())
}

#[test]
fn sibling_persisted_evidence_guards_backup_and_startup() -> anyhow::Result<()> {
    use crate::backup::{backup, verify_persisted_runs};
    const LIFECYCLE: &str = "inconsistent sibling run lifecycle";

    let fixture = Fixture::new();
    let mut store = fixture.open();
    add_sibling_project(&store);
    let workflow = definitions::STARTER_WORKFLOW.to_string();
    let run = recovery_tests::register_fixture_sibling(&fixture, &mut store, "sibling", &workflow)?;
    let key = store.keys.issue(run);
    let execution = Uuid::new_v4();
    let run_id = run.to_string();
    let reject_for = |db: &Connection, id: &str, sql: &str, expected: &str| -> anyhow::Result<()> {
        let tx = db.unchecked_transaction()?;
        assert_eq!(tx.execute(sql, [id])?, 1);
        let error = verify_persisted_runs(&tx).unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        tx.rollback()?;
        Ok(())
    };

    let rejected = |db: &Connection, sql, expected| reject_for(db, &run_id, sql, expected);

    verify_persisted_runs(&store.db)?;
    rejected(
        &store.db,
        "INSERT INTO activity(kind,actor,run_id) VALUES('agent_started',?1,?1)",
        LIFECYCLE,
    )?;

    rejected(
        &store.db,
        "UPDATE runs SET launch=json_set(launch,'$.repositories',json_array(json_object(
            'name','unadmitted','checkout_dir','workspace',
            'source',json_object('item_id','00000000-0000-0000-0000-000000000003',
                'revision',1,'activity_sequence',1,'scope',json_object('scope','global'),'position',0),
            'repository',json_object('path','/configured','revision','main','commit','fixture')
        ))) WHERE id=?",
        "inconsistent frozen repository context",
    )?;

    for sql in [
        "DELETE FROM activity WHERE kind='agent_registered' AND run_id=?",
        "UPDATE activity SET actor='user' WHERE kind='agent_registered' AND run_id=?",
        "INSERT INTO activity(kind,actor,run_id,project_id) SELECT kind,actor,run_id,project_id
         FROM activity WHERE kind='agent_registered' AND run_id=?",
    ] {
        rejected(&store.db, sql, LIFECYCLE)?;
    }

    // Keep a valid start cutoff when testing registration's own ordering.
    recovery_tests::issue(&mut store);
    store.admit_agent(run, &key, execution, |_| Ok(()))?;
    let inputs = store.agent_inputs(run, &key, execution)?;
    let frozen = &inputs.launch.repositories[0];
    store.owner_context_delete(
        "test-user",
        Some("sibling"),
        context::DeleteContextItem {
            item_id: frozen.source.item_id,
            base_revision: frozen.source.revision,
        },
    )?;
    let issue = Uuid::new_v4();
    store.db.execute(
        "INSERT INTO issues(number,id,task,project_id) VALUES(1,?,'private issue','sibling')",
        [issue.to_string()],
    )?;
    store.claim_issue(run, &key, execution, request(issue), |_, _| Ok(None))?;
    verify_persisted_runs(&store.db)?;
    for (sql, expected) in [
        (
            "UPDATE runs SET launch=json_set(launch,'$.workflow_revision',0) WHERE id=?",
            "inconsistent frozen agent launch scope",
        ),
        (
            "UPDATE runs SET agent_activity_cutoff=agent_activity_cutoff+1 WHERE id=?",
            "inconsistent frozen repository activity cutoff",
        ),
        (
            "UPDATE runs SET launch=json_set(launch,'$.repositories[0].source.revision',99) WHERE id=?",
            "inconsistent frozen repository context",
        ),
        (
            "UPDATE issues SET project_id='default',number=2 WHERE id=(SELECT issue_id FROM claims WHERE run_id=?)",
            "inconsistent claim activity",
        ),
    ] {
        rejected(&store.db, sql, expected)?;
    }

    for sql in [
        "DELETE FROM activity WHERE kind='issue_claimed' AND run_id=?",
        "UPDATE activity SET actor='user' WHERE kind='issue_claimed' AND run_id=?",
        "INSERT INTO activity(kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version)
         SELECT kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version
         FROM activity WHERE kind='issue_claimed' AND run_id=?",
    ] {
        rejected(&store.db, sql, LIFECYCLE)?;
    }

    let late_registration = "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
         WHERE kind='agent_registered' AND run_id=?";
    rejected(&store.db, late_registration, LIFECYCLE)?;

    store.finish(
        run,
        &key,
        execution,
        Finish {
            process: ProcessResult::Exited {
                code: 0,
                checkouts: inputs
                    .launch
                    .repositories
                    .iter()
                    .map(|entry| CheckoutRevision {
                        checkout_dir: entry.checkout_dir.clone(),
                        commit: entry.repository.commit.clone(),
                    })
                    .collect(),
            },
            usage: None,
            log_status: None,
        },
    )?;
    verify_persisted_runs(&store.db)?;
    rejected(
        &store.db,
        "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
         WHERE kind='issue_claimed' AND run_id=?",
        LIFECYCLE,
    )?;
    for (sql, expected) in [
        (
            "UPDATE runs SET settlement_sequence=NULL,settlement_timestamp=NULL WHERE id=?",
            "inconsistent run settlement activity",
        ),
        (
            "UPDATE runs SET finish=json_set(finish,'$.process.checkouts[0].commit','other') WHERE id=?",
            "reported checkouts differ from frozen repositories",
        ),
        (
            "UPDATE activity SET actor='server' WHERE kind='run_finished' AND run_id=?",
            LIFECYCLE,
        ),
        ("UPDATE runs SET stop_pending=0 WHERE id=?", LIFECYCLE),
    ] {
        rejected(&store.db, sql, expected)?;
    }
    store.ownership(
        run,
        RUNNER,
        OwnershipReport {
            execution_id: execution,
            observation: Ownership::Stopped,
        },
    )?;
    verify_persisted_runs(&store.db)?;
    rejected(
        &store.db,
        "UPDATE activity SET actor='user' WHERE kind='local_stop_verified' AND run_id=?",
        LIFECYCLE,
    )?;

    let unstarted = store.register_agent(
        RUNNER,
        Uuid::new_v4(),
        ("sibling", &workflow, WorkflowStateId::IMPLEMENT.as_str()),
        "local",
        |_| Ok(()),
    )?;
    let deadline = store.db.query_row(
        "SELECT assignment_deadline FROM runs WHERE id=?",
        [unstarted.to_string()],
        |row| row.get(0),
    )?;
    assert!(store.sweep_at(deadline)?);
    assert_eq!(
        json!(store.agent_history("test-user", unstarted)?)["recovery"],
        "launch_timeout"
    );
    verify_persisted_runs(&store.db)?;

    reject_for(
        &store.db,
        &unstarted.to_string(),
        late_registration,
        LIFECYCLE,
    )?;
    reject_for(
        &store.db,
        &unstarted.to_string(),
        "UPDATE activity SET actor=run_id WHERE kind='run_finished' AND run_id=?",
        LIFECYCLE,
    )?;

    let cancelled = store.register_agent(
        RUNNER,
        Uuid::new_v4(),
        ("sibling", &workflow, WorkflowStateId::IMPLEMENT.as_str()),
        "local",
        |_| Ok(()),
    )?;
    store.cancel_agent("test-user", cancelled)?;
    verify_persisted_runs(&store.db)?;
    reject_for(
        &store.db,
        &cancelled.to_string(),
        "UPDATE activity SET actor='server' WHERE kind='agent_cancelled' AND run_id=?",
        "inconsistent run settlement activity",
    )?;

    // The composed prototype permits verified sibling records. This
    // inconsistent image must still fail before recovery or publication.
    store.db.execute(
        "DELETE FROM activity WHERE kind='agent_registered' AND run_id=?",
        [&cancelled.to_string()],
    )?;
    drop(store);
    let path = fixture.path();
    let before = std::fs::read(&path)?;
    let startup = Store::open(
        &path,
        Keys::new(&"ab".repeat(32), "test-user", RUNNER, None)?,
        None,
    );
    let Err(error) = startup else {
        anyhow::bail!("startup accepted a sibling run");
    };
    assert!(error.to_string().contains(LIFECYCLE));
    let bundle = path.with_file_name("bundle");
    let error = backup(&path, &bundle, &schema_reference()?).unwrap_err();
    assert!(error.to_string().contains(LIFECYCLE));
    assert!(!bundle.exists());
    assert_eq!(std::fs::read(&path)?, before);
    Ok(())
}

#[test]
fn owner_review_keeps_its_target_scope_and_updates_open_blocker_dependents() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let parent = issue(&mut store);
    let alias = issue(&mut store);
    let peer = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let claim = store
        .claim_issue(run, &key, execution, request(parent), |_, _| Ok(None))
        .unwrap();
    let propose = |store: &mut Store, blocks_parent| {
        store
            .propose(
                run,
                &key,
                ProposeIssue {
                    parent: None,
                    execution_id: execution,
                    request_id: Uuid::new_v4(),
                    title: "review fixture".into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: if blocks_parent {
                        [parent.to_string()].into()
                    } else {
                        Default::default()
                    },
                },
            )
            .unwrap()
            .issue_id
    };
    let child = propose(&mut store, true);
    let foreign = propose(&mut store, false);
    add_sibling_project(&store);
    store
        .db
        .execute(
            "UPDATE issues SET project_id='sibling',number=1 WHERE id=?",
            [foreign.to_string()],
        )
        .unwrap();
    store
        .db
        .execute(
            "UPDATE issues SET project_id='sibling',number=2 WHERE id=?",
            [peer.to_string()],
        )
        .unwrap();

    let before = activity::high_water(&store.db).unwrap();
    for id in [foreign, Uuid::nil()] {
        for decision in [ReviewDecision::Approve, ReviewDecision::Reject] {
            assert!(matches!(
                store.review(
                    "test-user",
                    id,
                    Review {
                        base_version: 1,
                        decision
                    }
                ),
                Err(Error::Missing)
            ));
        }
    }
    assert_eq!(activity::high_water(&store.db).unwrap(), before);

    // One local alias reaches the reviewed child. The sibling depends on that
    // alias, and the parent has a separate foreign prerequisite.
    store
        .change_duplicate(
            "test-user",
            None,
            alias,
            ChangeDuplicate::Add { target: child },
        )
        .unwrap();
    store.set_blocker("test-user", peer, alias, true).unwrap();
    store
        .set_blocker("test-user", parent, foreign, true)
        .unwrap();
    let view = store
        .claim_workflow(run, &key, execution, claim)
        .unwrap()
        .view;
    assert_eq!(view.effective_blockers.len(), 1);
    assert_eq!(view.effective_blockers[0].issue_id, child.to_string());
    let child_version = store.show("test-user", child).unwrap()["version"]
        .as_i64()
        .unwrap();
    let peer_before = store.show_in_project("sibling", peer).unwrap();
    store
        .review(
            "test-user",
            child,
            Review {
                base_version: child_version,
                decision: ReviewDecision::Reject,
            },
        )
        .unwrap();
    let current = store.show_in_project("sibling", peer).unwrap();
    assert_eq!(current["blockers"][0]["withdrawn"], true);
    assert_eq!(
        current["version"].as_i64().unwrap(),
        peer_before["version"].as_i64().unwrap() + 1
    );
}

#[test]
fn qualified_owner_revoke_only_releases_the_selected_claim() -> anyhow::Result<()> {
    const OWNER: &str = "test-user";
    let fixture = Fixture::new();
    let mut store = fixture.open();
    add_sibling_project(&store);
    let workflow = definitions::STARTER_WORKFLOW.to_string();
    let run = recovery_tests::register_fixture_sibling(&fixture, &mut store, "sibling", &workflow)?;
    let key = store.keys.issue(run);
    let execution = Uuid::new_v4();
    store.admit_agent(run, &key, execution, |_| Ok(()))?;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    for (number, id) in [(1, first), (2, second)] {
        store.db.execute(
            "INSERT INTO issues(number,id,task,project_id) VALUES(?,?,'fixture issue','sibling')",
            params![number, id.to_string()],
        )?;
    }
    let first_claim = store.claim_issue(run, &key, execution, request(first), |_, _| Ok(None))?;
    let second_claim = store.claim_issue(run, &key, execution, request(second), |_, _| Ok(None))?;
    let version = store.show_in_project("sibling", first)?["version"]
        .as_i64()
        .unwrap();
    let before = activity::high_water(&store.db)?;
    for project in [None, Some("default"), Some("unknown")] {
        assert!(matches!(
            store.revoke_claim(OWNER, project, first, first_claim),
            Err(Error::Missing)
        ));
    }
    assert!(matches!(
        store.revoke_claim(OWNER, Some("sibling"), second, first_claim),
        Err(Error::Missing)
    ));
    assert!(matches!(
        store.revoke_claim(&key, Some("sibling"), first, first_claim),
        Err(Error::Unauthorized)
    ));
    assert_eq!(activity::high_water(&store.db)?, before);
    store.revoke_claim(OWNER, Some("sibling"), first, first_claim)?;
    let revoked = activity::high_water(&store.db)?;
    assert_eq!(revoked, before + 1);
    store.revoke_claim(OWNER, Some("sibling"), first, first_claim)?;
    assert!(matches!(
        store.revoke_claim(OWNER, Some("default"), first, first_claim),
        Err(Error::Missing)
    ));
    assert_eq!(activity::high_water(&store.db)?, revoked);
    let after = store.show_in_project("sibling", first)?;
    assert_eq!(after["version"], version + 1);
    assert!(after["claim"].is_null());
    assert_eq!(
        store.show_in_project("sibling", second)?["claim"]["id"],
        second_claim.to_string()
    );
    assert_eq!(
        json!(store.agent_history(OWNER, run)?)["stop_pending"],
        true
    );
    Ok(())
}

#[test]
fn standalone_revoke_checks_the_issue_and_run_project_before_replay() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let live = issue(&mut store);
    let prior = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let live_claim = store
        .claim_issue(run, &key, execution, request(live), |_, _| Ok(None))
        .unwrap();
    let prior_claim = store
        .claim_issue(run, &key, execution, request(prior), |_, _| Ok(None))
        .unwrap();
    store
        .revoke_claim("test-user", None, prior, prior_claim)
        .unwrap();
    add_sibling_project(&store);
    let before = activity::high_water(&store.db).unwrap();
    store
        .db
        .execute(
            "UPDATE issues SET project_id='sibling' WHERE id=?",
            [live.to_string()],
        )
        .unwrap();
    for id in [live, Uuid::nil()] {
        assert!(matches!(
            store.revoke_claim("test-user", None, id, live_claim),
            Err(Error::Missing)
        ));
    }

    store
        .db
        .execute(
            "UPDATE issues SET project_id=? WHERE id=?",
            params![agent_work::PROJECT, live.to_string()],
        )
        .unwrap();
    store
        .db
        .execute(
            "UPDATE runs SET agent_project='sibling' WHERE id=?",
            [run.to_string()],
        )
        .unwrap();
    for (issue, claim) in [(live, live_claim), (prior, prior_claim)] {
        assert!(matches!(
            store.revoke_claim("test-user", None, issue, claim),
            Err(Error::Missing)
        ));
    }
    assert_eq!(activity::high_water(&store.db).unwrap(), before);
    assert_eq!(
        count(&store, "SELECT count(*) FROM claims WHERE outcome IS NULL"),
        1
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM claims WHERE outcome='revoked'"
        ),
        1
    );
    assert_eq!(
        count(&store, "SELECT count(*) FROM runs WHERE stop_pending=1"),
        1
    );
}

#[test]
fn claim_action_fences_head_changes_and_replays_the_exact_receipt() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let first = issue(&mut store);
    let second = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let first = store
        .claim_issue(run, &key, execution, request(first), |_, _| Ok(None))
        .unwrap();
    let second = store
        .claim_issue(run, &key, execution, request(second), |_, _| Ok(None))
        .unwrap();
    let receipt = store
        .claim_action(run, &key, execution, first, "complete", action())
        .unwrap();
    let before = store
        .claim_workflow(run, &key, execution, second)
        .unwrap()
        .view;
    recovery_tests::advance_starter_head(&mut store, None);
    let after = store
        .claim_workflow(run, &key, execution, second)
        .unwrap()
        .view;
    assert_eq!(after.version, before.version);
    assert_eq!(
        after.entry.into_option().unwrap().entry_version,
        before.entry.into_option().unwrap().entry_version
    );
    assert_ne!(after.workflow_revision, before.workflow_revision);
    assert!(matches!(
        store.claim_action(run, &key, execution, second, "complete", action()),
        Err(Error::Conflict(
            "stale workflow_revision. GET the claim workflow again"
        ))
    ));
    assert_eq!(
        store
            .claim_workflow(run, &key, execution, second)
            .unwrap()
            .view
            .version,
        after.version
    );
    assert_eq!(
        store
            .claim_action(run, &key, execution, first, "complete", action())
            .unwrap(),
        receipt
    );
    let current = || TakeClaimAction {
        workflow_revision: after.workflow_revision,
        ..action()
    };
    assert!(matches!(
        store.claim_action(run, &key, execution, first, "complete", current()),
        Err(Error::Conflict("claim action changed"))
    ));
    let transitions = "SELECT count(*) FROM activity WHERE kind='issue_transitioned'";
    assert_eq!(count(&store, transitions), 1);
    store
        .claim_action(run, &key, execution, second, "complete", current())
        .unwrap();
    assert_eq!(count(&store, transitions), 2);
}

#[test]
fn issue_claim_action_fences_reacquisition_and_replays_exactly() -> anyhow::Result<()> {
    const OWNER: &str = "test-user";
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let target = issue(&mut store);
    let peer = issue(&mut store);
    let foreign = issue(&mut store);
    add_sibling_project(&store);
    store.db.execute(
        "UPDATE issues SET project_id='sibling' WHERE id=?",
        [foreign.to_string()],
    )?;
    let (run, key, execution) = launch(&mut store);
    let old_claim = store.claim_issue(run, &key, execution, request(target), |_, _| Ok(None))?;
    let peer_claim = store.claim_issue(run, &key, execution, request(peer), |_, _| Ok(None))?;
    let observed = store.issue_claim_workflow(run, &key, execution, target)?;
    assert_eq!(observed.view.issue_id, target);
    let number: i64 = store.db.query_row(
        "SELECT number FROM issues WHERE id=?",
        [target.to_string()],
        |r| r.get(0),
    )?;
    let number = number.to_string();
    let numbered = store.issue_claim_workflow_reference(run, &key, execution, (&number, None))?;
    assert_eq!(
        serde_json::to_value(&numbered)?,
        serde_json::to_value(&observed)?
    );
    assert!(matches!(
        store.issue_claim_workflow_reference(run, &key, execution, (&number, Some("sibling"))),
        Err(Error::Missing)
    ));
    assert!(matches!(
        store.issue_claim_action_reference(
            run,
            &key,
            execution,
            (&number, Some("sibling")),
            "complete",
            action()
        ),
        Err(Error::Missing)
    ));
    let old_version = observed.view.version;
    let entry = observed.view.entry.into_option().unwrap();

    assert!(matches!(
        store.issue_claim_workflow(run, &key, execution, foreign),
        Err(Error::Missing)
    ));
    assert!(matches!(
        store.issue_claim_action(run, &key, execution, foreign, "complete", action()),
        Err(Error::Missing)
    ));
    assert!(matches!(
        store.issue_claim_action(
            Uuid::new_v4(),
            &key,
            execution,
            target,
            "complete",
            action()
        ),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        store.issue_claim_workflow(run, &key, Uuid::new_v4(), target),
        Err(Error::Unauthorized)
    ));

    store.revoke_claim(OWNER, None, target, old_claim)?;
    assert!(matches!(
        store.issue_claim_workflow(run, &key, execution, target),
        Err(Error::Unauthorized)
    ));
    let new_version = old_version + 1;
    let replacement = store.claim_issue(
        run,
        &key,
        execution,
        agents::ClaimRequest {
            version: new_version,
            ..request(target)
        },
        |_, _| Ok(None),
    )?;
    assert_ne!(replacement, old_claim);
    let fresh = store.issue_claim_workflow(run, &key, execution, target)?;
    assert_eq!(fresh.view.version, new_version);
    assert_eq!(fresh.view.entry.as_ref(), Some(&entry));
    let high_water = activity::high_water(&store.db)?;
    assert!(matches!(
        store.issue_claim_action(
            run,
            &key,
            execution,
            target,
            "complete",
            TakeClaimAction {
                base_version: old_version,
                ..action()
            }
        ),
        Err(Error::Conflict(
            "stale base_version; GET the workflow again"
        ))
    ));
    assert_eq!(activity::high_water(&store.db)?, high_water);

    let take = || TakeClaimAction {
        base_version: new_version,
        ..action()
    };
    let receipt = store.issue_claim_action(run, &key, execution, target, "complete", take())?;
    let high_water = activity::high_water(&store.db)?;
    assert!(matches!(
        store.issue_claim_workflow(run, &key, execution, target),
        Err(Error::Unauthorized)
    ));
    assert_eq!(
        store.issue_claim_action_reference(
            run,
            &key,
            execution,
            (&number, Some("auto")),
            "complete",
            take()
        )?,
        receipt
    );
    assert_eq!(
        store.claim_action(run, &key, execution, replacement, "complete", take())?,
        receipt
    );
    for (verb, changed) in [
        ("other", take()),
        (
            "complete",
            TakeClaimAction {
                workflow_revision: WORKFLOW_REVISION + 1,
                ..take()
            },
        ),
        (
            "complete",
            TakeClaimAction {
                evidence_versions: vec![Uuid::new_v4()],
                ..take()
            },
        ),
    ] {
        assert!(matches!(
            store.issue_claim_action(run, &key, execution, target, verb, changed),
            Err(Error::Conflict("claim action changed"))
        ));
    }
    assert_eq!(activity::high_water(&store.db)?, high_water);
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='issue_transitioned'"
        ),
        1
    );
    assert_eq!(
        store.show(OWNER, peer)?["claim"]["id"],
        peer_claim.to_string()
    );

    // A second event for the same exact observation is inconsistent history.
    store.db.execute(
        "INSERT INTO activity(kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version,
                              action,from_state,from_entry_version,workflow_revision)
         SELECT kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version,
                action,from_state,from_entry_version,workflow_revision
         FROM activity WHERE kind='issue_transitioned' AND claim_id=?",
        [replacement.to_string()],
    )?;
    let ambiguous = activity::high_water(&store.db)?;
    assert!(matches!(
        store.issue_claim_action(run, &key, execution, target, "complete", take()),
        Err(Error::Conflict("ambiguous claim action receipt"))
    ));
    assert_eq!(activity::high_water(&store.db)?, ambiguous);
    // Remove the synthetic event's feed row before removing the event itself.
    let cleanup = store.db.transaction()?;
    assert_eq!(
        cleanup.execute("DELETE FROM issue_change_log WHERE sequence=?", [ambiguous])?,
        1
    );
    cleanup.execute("DELETE FROM activity WHERE sequence=?", [ambiguous])?;
    cleanup.commit()?;

    store.finish(run, &key, execution, finish_report())?;
    store.ownership(
        run,
        RUNNER,
        OwnershipReport {
            execution_id: execution,
            observation: Ownership::Stopped,
        },
    )?;
    let (other_run, other_key, other_execution) = launch(&mut store);
    assert!(matches!(
        store.issue_claim_action(
            other_run,
            &other_key,
            other_execution,
            target,
            "complete",
            take()
        ),
        Err(Error::Unauthorized)
    ));
    Ok(())
}

#[test]
fn one_agent_slot_and_one_claim_winner_under_concurrent_attempts() {
    use std::sync::{Barrier, Mutex};
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let first = issue(&mut store);
    let second = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let store = Mutex::new(store);
    let start = Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let claim = || {
            let request = request(first);
            start.wait();
            let result =
                store
                    .lock()
                    .unwrap()
                    .claim_issue(run, &key, execution, request, |_, _| Ok(None));
            (request, result)
        };
        let a = scope.spawn(claim);
        let b = scope.spawn(claim);
        [a.join().unwrap(), b.join().unwrap()]
    });
    let mut store = store.into_inner().unwrap();
    let (winner, id) = results
        .iter()
        .find_map(|(request, result)| result.as_ref().ok().map(|id| (*request, *id)))
        .unwrap();
    assert_eq!(
        results
            .iter()
            .filter(|(_, result)| matches!(result, Err(Error::Conflict(_))))
            .count(),
        1
    );
    assert_eq!(
        store
            .claim_issue(run, &key, execution, winner, |_, _| panic!(
                "replay checked pickup"
            ))
            .unwrap(),
        id
    );
    store
        .claim_issue(run, &key, execution, request(second), |_, _| Ok(None))
        .unwrap();
    assert_eq!(count(&store, "SELECT count(*) FROM claims"), 2);
    assert_eq!(count(&store, "SELECT count(*) FROM runs"), 1);
    assert!(matches!(
        store.register_agent(
            RUNNER,
            Uuid::new_v4(),
            (
                agent_work::PROJECT,
                &definitions::STARTER_WORKFLOW.to_string(),
                WorkflowStateId::IMPLEMENT.as_str()
            ),
            "local",
            |_| Ok(())
        ),
        Err(Error::Conflict(_))
    ));
}

#[test]
fn rollback_and_exact_transition_replay_survive_restart() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let id = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let req = request(id);
    store.db.execute_batch("CREATE TEMP TRIGGER fail_claim BEFORE INSERT ON activity WHEN NEW.kind='issue_claimed' BEGIN SELECT RAISE(ABORT,'test'); END").unwrap();
    assert!(
        store
            .claim_issue(run, &key, execution, req, |_, _| Ok(None))
            .is_err()
    );
    assert_eq!(count(&store, "SELECT count(*) FROM claims"), 0);
    store
        .db
        .execute_batch("DROP TRIGGER fail_claim; UPDATE issues SET strikes=1")
        .unwrap();
    let claim = store
        .claim_issue(run, &key, execution, req, |_, _| Ok(None))
        .unwrap();
    store.db.execute_batch("CREATE TEMP TRIGGER fail_outcome BEFORE UPDATE OF action_receipt ON claims BEGIN SELECT RAISE(ABORT,'test'); END").unwrap();
    assert!(
        store
            .claim_action(run, &key, execution, claim, "complete", action())
            .is_err()
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='issue_transitioned'"
        ),
        0
    );
    assert_eq!(count(&store, "SELECT strikes FROM issues"), 1);
    assert_eq!(count(&store, "SELECT version FROM issues"), 1);
    assert_eq!(
        count(&store, "SELECT count(*) FROM claims WHERE outcome IS NULL"),
        1
    );
    store.db.execute_batch("DROP TRIGGER fail_outcome").unwrap();
    let receipt = store
        .claim_action(run, &key, execution, claim, "complete", action())
        .unwrap();
    drop(store);
    let mut store = fixture.open();
    assert_eq!(
        store
            .claim_issue(run, &key, execution, req, |_, _| panic!("exact replay"))
            .unwrap(),
        claim
    );
    assert_eq!(
        store
            .claim_action(run, &key, execution, claim, "complete", action())
            .unwrap(),
        receipt
    );
    assert!(matches!(
        store.claim_action(run, &key, Uuid::new_v4(), claim, "complete", action()),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        store.claim_action(run, &key, execution, claim, "different", action()),
        Err(Error::Conflict(_))
    ));
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='issue_transitioned' AND claim_id IS NOT NULL"
        ),
        1
    );
    assert_eq!(count(&store, "SELECT strikes FROM issues"), 0);
}

#[test]
fn expiry_and_stop_are_independent_and_wrong_execution_cannot_release_capacity() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let id = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    store
        .claim_issue(run, &key, execution, request(id), |_, _| Ok(None))
        .unwrap();
    fixture.at(recovery::GRACE);
    let observe = |store: &mut Store, reporter, observation| {
        store
            .ownership(
                run,
                RUNNER,
                OwnershipReport {
                    execution_id: reporter,
                    observation,
                },
            )
            .unwrap();
    };
    observe(&mut store, execution, Ownership::Live);
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM claims WHERE outcome='expired'"
        ),
        1
    );
    observe(&mut store, Uuid::new_v4(), Ownership::Stopped);
    assert_eq!(count(&store, "SELECT stop_pending FROM runs"), 1);
    assert_eq!(count(&store, "SELECT strikes FROM issues"), 0);
    observe(&mut store, execution, Ownership::Stopped);
    assert_eq!(count(&store, "SELECT stop_pending FROM runs"), 0);
    launch(&mut store);
}

#[test]
fn artifact_upload_replay_is_bound_to_the_original_live_claim() {
    use crate::artifacts::{CheckUpload, Upload};
    use ring::digest::{SHA256, digest};

    let fixture = Fixture::new();
    let mut store = fixture.open();
    let issue = issue(&mut store);
    let key_owner = "test-user";
    let owned = Uuid::new_v4();
    let requested = Uuid::new_v4();
    let file = |request_id, base_version, bytes: &'static [u8]| {
        Upload {
            name: "proof".into(),
            request_id,
            base_version,
            sha256: hex::encode(digest(&SHA256, bytes)),
            kind: shunt::workflow_graph::ArtifactKind::File,
            content_type: None,
            project: None,
        }
        .check(bytes.into())
        .unwrap()
    };
    let owner_file = || file(owned, 1, b"owner");
    let original = || file(requested, 2, b"agent");
    let (run, key, execution) = launch(&mut store);
    let state = |store: &Store| {
        (
            store.show(key_owner, issue).unwrap()["version"].clone(),
            count(store, "SELECT count(*) FROM artifact_versions"),
            count(store, "SELECT count(*) FROM artifact_blobs"),
            count(
                store,
                "SELECT count(*) FROM activity WHERE kind='artifact_published'",
            ),
        )
    };
    let initial = state(&store);
    assert!(matches!(
        store.publish_artifact_for_agent(run, &key, execution, issue, original()),
        Err(Error::Unauthorized)
    ));
    assert_eq!(state(&store), initial);
    let claim = store
        .claim_issue(run, &key, execution, request(issue), |_, _| Ok(None))
        .unwrap();
    let owner = store
        .publish_artifact(key_owner, issue, owner_file())
        .unwrap();
    let before = state(&store);
    assert!(matches!(
        store.publish_artifact_for_agent(run, &key, execution, issue, owner_file()),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        store.publish_artifact_for_agent(run, &key, Uuid::new_v4(), issue, original()),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        store.publish_artifact_for_agent(run, &key, execution, issue, file(requested, 1, b"stale")),
        Err(Error::Conflict("stale artifact base version"))
    ));
    assert_eq!(state(&store), before);
    let receipt = store
        .publish_artifact_for_agent(run, &key, execution, issue, original())
        .unwrap();
    assert_eq!(receipt.issue_version, 3);
    assert_eq!(state(&store), (json!(3), 2, 2, 2));
    assert_eq!(
        store
            .publish_artifact_for_agent(run, &key, execution, issue, original())
            .unwrap()
            .version_id,
        receipt.version_id
    );
    assert!(matches!(
        store.publish_artifact(key_owner, issue, original()),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        store.publish_artifact_for_agent(
            run,
            &key,
            execution,
            issue,
            file(requested, 2, b"changed")
        ),
        Err(Error::Conflict(_))
    ));
    assert_eq!(
        store
            .publish_artifact(key_owner, issue, owner_file())
            .unwrap()
            .version_id,
        owner.version_id
    );
    assert_eq!(state(&store), (json!(3), 2, 2, 2));

    store
        .db
        .execute(
            "UPDATE restore_control SET restore_id=?",
            [Uuid::new_v4().to_string()],
        )
        .unwrap();
    assert!(matches!(
        store.publish_artifact_for_agent(run, &key, execution, issue, original()),
        Err(Error::Conflict("dispatch held after restore"))
    ));
    assert_eq!(state(&store), (json!(3), 2, 2, 2));
    store
        .db
        .execute("UPDATE restore_control SET restore_id=NULL", [])
        .unwrap();

    store.revoke_claim(key_owner, None, issue, claim).unwrap();
    let revoked = state(&store);
    assert!(matches!(
        store.publish_artifact_for_agent(run, &key, execution, issue, original()),
        Err(Error::Unauthorized)
    ));
    let replacement = store
        .claim_issue(
            run,
            &key,
            execution,
            agents::ClaimRequest {
                version: 4,
                ..request(issue)
            },
            |_, _| Ok(None),
        )
        .unwrap();
    assert_ne!(claim, replacement);
    for upload in [original(), file(requested, 4, b"agent")] {
        assert!(matches!(
            store.publish_artifact_for_agent(run, &key, execution, issue, upload),
            Err(Error::Conflict(_))
        ));
    }
    assert_eq!(state(&store), revoked);
    assert_eq!(
        store
            .publish_artifact_for_agent(
                run,
                &key,
                execution,
                issue,
                file(Uuid::new_v4(), 4, b"new claim")
            )
            .unwrap()
            .issue_version,
        5
    );
}

#[test]
fn owner_revoke_stays_final_through_agent_reconnect_or_grace_expiry() {
    owner_revocation_during_grace(None);
}

#[test]
fn owner_direct_move_stays_final_through_agent_reconnect_or_grace_expiry() {
    owner_revocation_during_grace(Some(Uuid::from_u128(0x1234)));
}

fn owner_revocation_during_grace(destination: Option<Uuid>) {
    const USER: &str = "test-user";

    for reconnect in [true, false] {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let issues = [issue(&mut store), issue(&mut store), issue(&mut store)];
        let (run, key, execution) = launch(&mut store);
        let claims = issues.map(|issue| {
            store
                .claim_issue(run, &key, execution, request(issue), |_, _| Ok(None))
                .unwrap()
        });
        assert_eq!(
            count(&store, "SELECT count(*) FROM claims WHERE outcome IS NULL"),
            3
        );

        // The execution sends no ownership renewals while the owner revokes one claim.
        fixture.at(recovery::GRACE / 2);
        if let Some(state) = destination {
            store
                .db
                .execute(
                    "INSERT INTO workflow_states(revision,id,kind,name,position)
                     VALUES(?1,?2,'active','Move destination',2)",
                    params![WORKFLOW_REVISION, state.to_string()],
                )
                .unwrap();
            store
                .move_issue(
                    USER,
                    None,
                    issues[0],
                    DirectMove {
                        state,
                        base_version: 1,
                        workflow_id: None,
                    },
                )
                .unwrap();
            let moved = store.show(USER, issues[0]).unwrap();
            assert_eq!(moved["workflow_state"], state.to_string());
            assert_eq!(moved["state_entry_version"], 2);
            assert!(moved["claim"].is_null());
            assert_eq!(moved["recent_claims"][0]["id"], claims[0].to_string());
            assert_eq!(moved["recent_claims"][0]["outcome"], "revoked");
        } else {
            store
                .revoke_claim(USER, None, issues[0], claims[0])
                .unwrap();
        }
        fixture.at(recovery::GRACE - 1);
        store.tick().unwrap();
        assert_eq!(
            count(&store, "SELECT count(*) FROM claims WHERE outcome IS NULL"),
            2
        );

        let reconnect_execution = |store: &mut Store| {
            store
                .ownership(
                    run,
                    RUNNER,
                    OwnershipReport {
                        execution_id: execution,
                        observation: Ownership::Live,
                    },
                )
                .unwrap()
                .0
        };
        if reconnect {
            assert!(reconnect_execution(&mut store) == Directive::Continue);
        }
        fixture.at(recovery::GRACE);
        store.tick().unwrap();
        if !reconnect {
            assert!(reconnect_execution(&mut store) == Directive::Stop);
        }

        let history = json!(store.agent_history(USER, run).unwrap());
        assert_eq!(
            history["recovery"],
            json!((!reconnect).then_some("interrupted"))
        );
        let rows = history["claims"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        for (index, (issue, claim)) in issues.into_iter().zip(claims).enumerate() {
            let row = rows
                .iter()
                .find(|row| row["id"] == claim.to_string())
                .unwrap();
            let outcome = match (index, reconnect) {
                (0, _) => Some("revoked"),
                (_, true) => None,
                (_, false) => Some("expired"),
            };
            assert_eq!(row["issue_id"], issue.to_string());
            assert_eq!(row["outcome"], json!(outcome));
            let view = store.show(USER, issue).unwrap();
            let moved_to = destination.filter(|_| index == 0).map(|id| id.to_string());
            assert_eq!(
                view["workflow_state"],
                moved_to
                    .as_deref()
                    .unwrap_or(WorkflowStateId::IMPLEMENT.as_str())
            );
            assert_eq!(
                view["state_entry_version"],
                if moved_to.is_some() { 2 } else { 1 }
            );
            assert_eq!(view["version"], if index == 0 { 2 } else { 1 });
            assert_eq!(view["strikes"], 0);
            let access = store.claim_workflow(run, &key, execution, claim);
            if outcome.is_none() {
                assert!(access.is_ok());
            } else {
                assert!(matches!(access, Err(Error::Unauthorized)));
            }
        }
    }
}

#[test]
fn reentry_and_duplicate_exit_do_not_apply_a_stale_or_double_strike() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let stale = issue(&mut store);
    let current = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let stale_claim = store
        .claim_issue(run, &key, execution, request(stale), |_, _| Ok(None))
        .unwrap();
    store
        .claim_issue(run, &key, execution, request(current), |_, _| Ok(None))
        .unwrap();
    // Emulate a replaced entry defensively, bypassing the normal transition revocation.
    store
        .db
        .execute(
            "UPDATE issues SET version=2,state_entry_version=2 WHERE id=?",
            [stale.to_string()],
        )
        .unwrap();
    assert!(matches!(
        store.claim_action(run, &key, execution, stale_claim, "complete", action()),
        Err(Error::Conflict(_))
    ));
    for observation in [Ownership::Exited, Ownership::Exited, Ownership::Stopped] {
        store
            .ownership(
                run,
                RUNNER,
                OwnershipReport {
                    execution_id: execution,
                    observation,
                },
            )
            .unwrap();
    }
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM claims WHERE outcome='revoked'"
        ),
        1
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM claims WHERE outcome='stalled'"
        ),
        1
    );
    assert_eq!(count(&store, "SELECT sum(strikes) FROM issues"), 1);
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='run_finished' AND issue_id IS NULL"
        ),
        1
    );
}

#[test]
fn launch_cutoff_uses_shared_sequence_and_issue_projection_skips_other_subjects() {
    use shunt::context::{
        ContextPayload, ContextScope, LaunchBounds, LaunchContextOutcome, PromptSpec,
    };

    let f = Fixture::new();
    let mut store = f.open();
    store.fixture_grant_default_actor("test-user").unwrap();
    let before = activity::high_water(&store.db).unwrap();
    let item = Uuid::new_v4();
    assert!(
        store
            .db
            .execute(
                "INSERT INTO activity(kind,actor) VALUES('issue_transitioned','user')",
                []
            )
            .is_err()
    );
    let created = store
        .upsert_context_item(
            "user",
            context::UpsertContextItem {
                item_id: item,
                base_revision: 0,
                scope: ContextScope::Global,
                position: 0,
                name: "guidance".into(),
                payload: ContextPayload::Prompt(PromptSpec {
                    body: "original context".into(),
                    required: true,
                }),
            },
        )
        .unwrap()
        .activity_sequence;
    assert_eq!(created, before + 1);
    let id = issue(&mut store);
    let sub = store
        .open_activity(
            "test-user",
            shunt::activity::IssueQuery {
                issue_id: id,
                state: None,
                kind: None,
            },
        )
        .unwrap();
    let actor = store
        .open_actor_activity("sk-she-test", false, None, None)
        .unwrap();
    let (run, key, execution) = launch(&mut store);
    let (project, state) = agents::agent_scope(&store.db, &run.to_string()).unwrap();
    for (kind, issue_id) in [
        ("issue_transitioned", None),
        ("context_item_updated", Some(id.to_string())),
        ("agent_started", Some(id.to_string())),
    ] {
        let error = store
            .db
            .execute(
                "INSERT INTO activity(kind,actor,issue_id,run_id) VALUES(?1,'user',?2,?3)",
                params![kind, issue_id, run.to_string()],
            )
            .unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
    }
    let a = store.admit_agent(run, &key, execution, |_| Ok(())).unwrap();
    assert!(a > sub.high_water);
    assert_eq!(
        a,
        count(
            &store,
            "SELECT sequence FROM activity WHERE kind='agent_registered'"
        )
    );
    assert!(a < activity::high_water(&store.db).unwrap());
    let deletion = store
        .delete_context_item(
            "user",
            context::DeleteContextItem {
                item_id: item,
                base_revision: 1,
            },
        )
        .unwrap()
        .activity_sequence;
    let journal = journals::append_journal(
        &mut store.db,
        journals::JournalAppendRequest {
            project_id: project.clone(),
            state_id: state,
            actor: "user".into(),
            request_id: Uuid::new_v4(),
            entry: "live journal".into(),
        },
    )
    .unwrap()
    .activity_sequence;
    assert!(a < deletion && deletion < journal);
    actor_activity::verify_provenance(&store.db).unwrap();
    let page = store
        .activity_page(&sub, sub.high_water, None, None, None)
        .unwrap();
    assert_eq!(page.through, journal);
    assert!(page.events.is_empty());
    let actor_page = store
        .actor_activity_page(&actor, actor.high_water, journal, None, None, None)
        .unwrap();
    assert_eq!(actor_page.through, journal);
    assert!(actor_page.events.is_empty());
    drop(store);

    let mut store = f.open();
    assert_eq!(
        store.admit_agent(run, &key, execution, |_| Ok(())).unwrap(),
        a
    );
    let visible_prompts = |tx: &Transaction<'_>, _: agents::AgentLaunch, cutoff| {
        let LaunchContextOutcome::Resolved(context) = context::resolve_launch_context(
            tx,
            &context::LaunchContextQuery {
                project_id: project.clone(),
                state_id: state,
                activity_sequence: cutoff,
                bounds: LaunchBounds::default(),
            },
            None,
        )?
        else {
            panic!("context did not resolve")
        };
        let live = journals::read_journal(tx, &project, state)?;
        assert!(live.body.contains("live journal"));
        Ok(context.prompts.len())
    };
    assert_eq!(
        store
            .with_agent_launch(run, &key, execution, visible_prompts)
            .unwrap(),
        1
    );
    let req = request(id);
    store
        .claim_issue(run, &key, execution, req, |tx, stamp| {
            assert_eq!(stamp.request, req);
            assert_eq!(
                (
                    stamp.workflow,
                    stamp.state,
                    stamp.workflow_revision,
                    stamp.policy_revision
                ),
                (
                    definitions::STARTER_WORKFLOW.to_string().as_str(),
                    WorkflowStateId::IMPLEMENT.as_str(),
                    2,
                    1
                )
            );
            assert_eq!(activity::high_water(tx)?, journal);
            Ok(None)
        })
        .unwrap();
    let page = store
        .activity_page(&sub, sub.high_water, None, None, None)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert!(page.through > journal);
    assert_eq!(page.events[0].kind, "issue_claimed");

    store.finish(run, &key, execution, finish_report()).unwrap();
    store
        .ownership(
            run,
            RUNNER,
            OwnershipReport {
                execution_id: execution,
                observation: Ownership::Stopped,
            },
        )
        .unwrap();
    let (next_run, next_key, next_execution) = launch(&mut store);
    let b = store
        .with_agent_launch(next_run, &next_key, next_execution, |tx, launch, cutoff| {
            assert_eq!(visible_prompts(tx, launch, cutoff)?, 0);
            Ok(cutoff)
        })
        .unwrap();
    assert!(b > journal);
    actor_activity::verify_provenance(&store.db).unwrap();
    assert_eq!(
        json!(store.agent_history("test-user", run).unwrap())["activity_cutoff"],
        a
    );
}

fn finish_report() -> Finish {
    Finish {
        process: ProcessResult::Exited {
            code: 0,
            checkouts: vec![],
        },
        usage: Some(json!({"input_tokens": 15})),
        log_status: None,
    }
}

#[test]
fn finish_transaction_replays_exactly_and_holds_the_slot_until_verified_stop() {
    let f = Fixture::new();
    let mut store = f.open();
    let id = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    store
        .claim_issue(run, &key, execution, request(id), |_, _| Ok(None))
        .unwrap();
    assert!(matches!(
        store.finish(run, &key, Uuid::new_v4(), finish_report()),
        Err(Error::Unauthorized)
    ));
    store.db.execute_batch(
        "CREATE TEMP TRIGGER fail_terminal BEFORE INSERT ON activity WHEN NEW.kind='run_finished'
         BEGIN SELECT RAISE(ABORT,'fixture'); END;"
    ).unwrap();
    assert!(store.finish(run, &key, execution, finish_report()).is_err());
    assert_eq!(count(&store, "SELECT strikes FROM issues"), 0);
    assert_eq!(
        count(&store, "SELECT count(*) FROM claims WHERE outcome IS NULL"),
        1
    );
    assert_eq!(
        count(&store, "SELECT count(*) FROM runs WHERE finish IS NOT NULL"),
        0
    );
    store
        .db
        .execute_batch("DROP TRIGGER fail_terminal")
        .unwrap();
    let accepted = store.finish(run, &key, execution, finish_report()).unwrap();
    assert!(accepted.recorded);
    assert_eq!(accepted.receipt.outcome, "stalled");
    assert_eq!(
        accepted.receipt.usage.as_ref().unwrap().requested_model,
        "local-command"
    );
    drop(store);
    let mut store = f.open();
    let replay = store.finish(run, &key, execution, finish_report()).unwrap();
    assert!(!replay.recorded);
    let (directive, _) = store
        .ownership(
            run,
            RUNNER,
            OwnershipReport {
                execution_id: execution,
                observation: Ownership::Live,
            },
        )
        .unwrap();
    assert!(directive == Directive::Continue);
    assert_eq!(
        serde_json::to_value(replay.receipt).unwrap(),
        serde_json::to_value(accepted.receipt).unwrap()
    );
    let mut changed = finish_report();
    changed.usage = None;
    assert!(matches!(
        store.finish(run, &key, execution, changed),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        store.agent_history(RUNNER, run),
        Err(Error::Unauthorized)
    ));
    let history = json!(store.agent_history("test-user", run).unwrap());
    assert_eq!(history["claims"][0]["outcome"], "stalled");
    assert_eq!(history["stop_pending"], true);
    assert_eq!(count(&store, "SELECT strikes FROM issues"), 1);
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='run_finished' AND issue_id IS NULL"
        ),
        1
    );
    assert!(matches!(
        store.register_agent(
            RUNNER,
            Uuid::new_v4(),
            (
                agent_work::PROJECT,
                &definitions::STARTER_WORKFLOW.to_string(),
                WorkflowStateId::IMPLEMENT.as_str()
            ),
            "local",
            |_| Ok(())
        ),
        Err(Error::Conflict(_))
    ));
    store
        .ownership(
            run,
            RUNNER,
            OwnershipReport {
                execution_id: execution,
                observation: Ownership::Stopped,
            },
        )
        .unwrap();
    assert_eq!(
        json!(store.agent_history("test-user", run).unwrap())["stop_pending"],
        false
    );
    launch(&mut store);
}

#[test]
fn restored_agent_claims_reconcile_while_held_and_terminal_anchor_survives_backup() {
    let f = Fixture::new();
    let mut store = f.open();
    let id = issue(&mut store);
    let another = issue(&mut store);
    let sibling = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let claim = store
        .claim_issue(run, &key, execution, request(id), |_, _| Ok(None))
        .unwrap();
    let sibling_claim = store
        .claim_issue(run, &key, execution, request(sibling), |_, _| Ok(None))
        .unwrap();
    let requests = [false, true].map(|blocks_parent| ProposeIssue {
        parent: None,
        execution_id: execution,
        request_id: Uuid::new_v4(),

        title: "review after restore".into(),

        description: None,
        blocked_by: Default::default(),
        blocks: if blocks_parent {
            [id.to_string()].into()
        } else {
            Default::default()
        },
    });
    let children = requests
        .clone()
        .map(|request| store.propose(run, &key, request).unwrap().issue_id);
    let cutoff = store
        .with_agent_launch(run, &key, execution, |_, _, cutoff| Ok(cutoff))
        .unwrap();
    drop(store);
    let scratch = tempfile::tempdir().unwrap();
    let bundle = scratch.path().join("bundle");
    let restored = scratch.path().join("restored");
    let reference = schema_reference().unwrap();
    let snapshot = crate::backup::backup(&f.path(), &bundle, &reference).unwrap();
    assert_eq!((snapshot.live_claims, snapshot.stop_holds), (2, 1));
    let hold = crate::backup::restore(&bundle, &restored, &reference)
        .unwrap()
        .restore
        .unwrap()
        .restore_id;
    let path = restored.join("shunt.sqlite");
    let mut store = f.open_path(&path);
    assert_eq!(
        json!(store.agent_history("test-user", run).unwrap())["activity_cutoff"],
        cutoff
    );
    assert!(matches!(
        store.with_agent_launch(run, &key, execution, |_, _, cutoff| Ok(cutoff)),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        store.claim_issue(run, &key, execution, request(another), |_, _| Ok(None)),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        store.claim_action(run, &key, execution, claim, "complete", action()),
        Err(Error::Conflict(_))
    ));
    for (request, child) in requests.into_iter().zip(children) {
        assert_eq!(store.propose(run, &key, request).unwrap().issue_id, child);
    }
    assert!(matches!(
        store.propose(
            run,
            &key,
            ProposeIssue {
                parent: None,
                execution_id: execution,
                request_id: Uuid::new_v4(),

                title: "held proposal".into(),

                description: None,
                blocked_by: Default::default(),
                blocks: Default::default(),
            }
        ),
        Err(Error::Conflict("dispatch held after restore"))
    ));
    for (child, decision, expected) in [
        (children[0], ReviewDecision::Approve, "approved"),
        (children[1], ReviewDecision::Reject, "rejected"),
    ] {
        store
            .review(
                "test-user",
                child,
                Review {
                    base_version: 1,
                    decision,
                },
            )
            .unwrap();
        assert_eq!(
            store.show("test-user", child).unwrap()["proposal"]["decision"],
            expected
        );
    }
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity_related WHERE kind='blocker_resolution_changed'"
        ),
        1
    );
    let before_revoke = store.show("test-user", id).unwrap();
    store.revoke_claim("test-user", None, id, claim).unwrap();
    store.revoke_claim("test-user", None, id, claim).unwrap();
    let after_revoke = store.show("test-user", id).unwrap();
    assert_eq!(
        after_revoke["version"],
        before_revoke["version"].as_i64().unwrap() + 1
    );
    assert_eq!(after_revoke["strikes"], before_revoke["strikes"]);
    assert!(after_revoke["claim"].is_null());
    assert_eq!(
        store.show("test-user", sibling).unwrap()["claim"]["id"],
        sibling_claim.to_string()
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='claim_revoked'"
        ),
        1
    );
    assert_eq!(
        store.restore_status("test-user").unwrap().restore_id,
        Some(hold.to_string())
    );
    assert_eq!(
        json!(store.agent_history("test-user", run).unwrap())["stop_pending"],
        true
    );
    assert!(matches!(
        store.activate_restored("test-user", hold, true),
        Err(Error::Conflict(_))
    ));
    let report = |id, observation| OwnershipReport {
        execution_id: id,
        observation,
    };
    let (directive, _) = store
        .ownership(run, RUNNER, report(execution, Ownership::Live))
        .unwrap();
    assert!(directive == Directive::Stop);
    assert!(
        store
            .finish(run, &key, execution, finish_report())
            .unwrap()
            .recorded
    );
    assert!(
        !store
            .finish(run, &key, execution, finish_report())
            .unwrap()
            .recorded
    );
    store
        .ownership(run, RUNNER, report(Uuid::new_v4(), Ownership::Stopped))
        .unwrap();
    assert!(matches!(
        store.activate_restored("test-user", hold, true),
        Err(Error::Conflict(_))
    ));
    store
        .ownership(run, RUNNER, report(execution, Ownership::Stopped))
        .unwrap();
    store.activate_restored("test-user", hold, true).unwrap();
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='issue_transitioned'"
        ),
        0
    );
    drop(store);
    let terminal =
        crate::backup::backup(&path, &scratch.path().join("terminal"), &reference).unwrap();
    assert_eq!((terminal.live_claims, terminal.stop_holds), (0, 0));
}

#[test]
fn registered_agent_waits_for_a_current_route_and_matching_capability_before_admission() {
    use super::agent_work::Register;
    use shunt::runner_declaration::Declaration;
    let f = Fixture::new();
    let mut store = f.open();
    let issue = issue(&mut store);
    let policy = |base_revision, source: &str| ReplacePolicy {
        base_revision,
        source: source.into(),
    };
    let source = "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}";
    store
        .install_destination("test-user", policy(1, source))
        .unwrap();
    let work = store
        .next_destination(super::agent_work::PROJECT)
        .unwrap()
        .unwrap();
    let evaluated = work.evaluate().unwrap();
    assert_eq!(evaluated.issue(), issue);
    store
        .publish_destination(super::agent_work::PROJECT, evaluated)
        .unwrap();
    let generation = store
        .declare(RUNNER, None, Declaration::local_command())
        .unwrap();
    let available = store.availability(generation).unwrap().unwrap();
    let assignment = store
        .register_available(
            RUNNER,
            Register {
                request: Uuid::new_v4(),
                available,
            },
        )
        .unwrap();
    let execution = Uuid::new_v4();
    assert!(store.stream_closed(generation));
    let start = |store: &mut Store| {
        store.admit_registered(assignment.run_id, &assignment.run_key, execution)
    };
    assert!(matches!(
        start(&mut store),
        Err(Error::CapabilityUnavailable)
    ));
    store
        .declare(RUNNER, None, Declaration::local_command())
        .unwrap();
    store
        .install_destination("test-user", policy(2, ""))
        .unwrap();
    assert!(matches!(
        start(&mut store),
        Err(Error::CapabilityUnavailable)
    ));
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM runs WHERE execution_id IS NOT NULL"
        ),
        0
    );
    store
        .install_destination("test-user", policy(3, source))
        .unwrap();
    let work = store
        .next_destination(super::agent_work::PROJECT)
        .unwrap()
        .unwrap();
    store
        .publish_destination(super::agent_work::PROJECT, work.evaluate().unwrap())
        .unwrap();
    start(&mut store).unwrap();
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM runs WHERE execution_id IS NOT NULL"
        ),
        1
    );
}

#[test]
fn legacy_direct_move_and_resume_are_configured_only() -> anyhow::Result<()> {
    const USER: &str = "test-user";
    const SIBLING: &str = "sibling";

    let fixture = Fixture::new();
    let mut store = fixture.open();
    let local = issue(&mut store);
    let moved = Uuid::new_v4();
    let parked = Uuid::new_v4();
    let target = Uuid::new_v4();
    let workflow = definitions::STARTER_WORKFLOW.to_string();
    store.db.execute(
        "INSERT INTO projects(id,name,default_workflow_id) VALUES(?1,?1,?2)",
        params![SIBLING, workflow],
    )?;
    store.db.execute(
        "INSERT INTO issues(number,id,task,project_id,strikes)
         VALUES(1,?1,'Movable',?3,0),(2,?2,'Parked',?3,?4)",
        params![
            moved.to_string(),
            parked.to_string(),
            SIBLING,
            STALL_LIMIT.get()
        ],
    )?;
    store.db.execute(
        "INSERT INTO workflow_states(revision,id,kind,name,position)
         VALUES(?,?,'active','Move destination',2)",
        params![WORKFLOW_REVISION, target.to_string()],
    )?;
    let run = recovery_tests::register_fixture_sibling(&fixture, &mut store, SIBLING, &workflow)?;
    let key = store.keys.issue(run);
    let execution = Uuid::new_v4();
    store.admit_agent(run, &key, execution, |_| Ok(()))?;
    let claim = store.claim_issue(run, &key, execution, request(moved), |_, _| Ok(None))?;

    let snapshot = |store: &Store| -> rusqlite::Result<String> {
        store.db.query_row(
            "SELECT json_array(
                (SELECT json_group_array(json_array(id, version, workflow_state, state_entry_version, strikes))
                 FROM (SELECT * FROM issues ORDER BY id)),
                (SELECT json_array(outcome, state_entry) FROM claims WHERE id=?1),
                (SELECT json_array(execution_id, finish, recovery, stop_pending) FROM runs WHERE id=?2),
                (SELECT count(*) FROM activity),
                (SELECT count(*) FROM transition_evidence))",
            params![claim.to_string(), run.to_string()],
            |row| row.get(0),
        )
    };
    let before = snapshot(&store)?;
    let movement = || DirectMove {
        state: target,
        base_version: 1,
        workflow_id: None,
    };
    let reject_foreign_and_missing = |store: &mut Store| {
        for id in [moved, Uuid::nil()] {
            assert!(matches!(
                store.move_issue(USER, None, id, movement()),
                Err(Error::Missing)
            ));
        }
        for id in [parked, Uuid::nil()] {
            assert!(matches!(
                store.resume_issue(USER, None, id, 1),
                Err(Error::Missing)
            ));
        }
    };

    reject_foreign_and_missing(&mut store);
    for project in [agent_work::PROJECT, "missing"] {
        assert!(matches!(
            store.resume_issue(USER, Some(project), parked, 1),
            Err(Error::Missing)
        ));
    }
    store.db.execute(
        "UPDATE restore_control SET restore_id=?",
        [Uuid::new_v4().to_string()],
    )?;
    reject_foreign_and_missing(&mut store);
    assert!(matches!(
        store.move_issue(USER, None, local, movement()),
        Err(Error::Conflict("dispatch held after restore"))
    ));
    assert!(matches!(
        store.resume_issue(USER, None, local, 1),
        Err(Error::Conflict("dispatch held after restore"))
    ));
    assert!(matches!(
        store.resume_issue(USER, Some(SIBLING), parked, 1),
        Err(Error::Conflict("dispatch held after restore"))
    ));
    for foreign in [local, Uuid::nil()] {
        assert!(matches!(
            store.resume_issue(USER, Some(SIBLING), foreign, 1),
            Err(Error::Missing)
        ));
    }
    assert_eq!(snapshot(&store)?, before);
    Ok(())
}

#[test]
fn direct_move_rolls_back_revocation_and_preserves_pickup_holds() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let moved = issue(&mut store);
    let blocker = issue(&mut store);
    let parked = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let claim = store
        .claim_issue(run, &key, execution, request(moved), |_, _| Ok(None))
        .unwrap();
    let target = Uuid::from_u128(0x1234);
    store
        .db
        .execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position)
         VALUES(?1,?2,'active','Move destination',2)",
            params![WORKFLOW_REVISION, target.to_string()],
        )
        .unwrap();
    store
        .db
        .execute(
            "INSERT INTO issue_blockers(dependent,prerequisite) VALUES(?,?)",
            params![moved.to_string(), blocker.to_string()],
        )
        .unwrap();
    store
        .db
        .execute(
            "UPDATE issues SET strikes=? WHERE id=?",
            params![STALL_LIMIT.get(), parked.to_string()],
        )
        .unwrap();
    store
        .db
        .execute_batch(
            "CREATE TRIGGER fail_move BEFORE INSERT ON activity WHEN NEW.kind='claim_revoked'
         BEGIN SELECT RAISE(ABORT,'move rollback fixture'); END;",
        )
        .unwrap();

    let before = store.show("test-user", moved).unwrap();
    let body = || DirectMove {
        state: target,
        base_version: 1,
        workflow_id: None,
    };
    assert!(store.move_issue("test-user", None, moved, body()).is_err());
    assert_eq!(store.show("test-user", moved).unwrap(), before);
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='issue_directly_moved'"
        ),
        0
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='claim_revoked'"
        ),
        0
    );

    store.db.execute_batch("DROP TRIGGER fail_move").unwrap();
    store.move_issue("test-user", None, moved, body()).unwrap();
    store.move_issue("test-user", None, parked, body()).unwrap();
    let after = store.show("test-user", moved).unwrap();
    assert_eq!(after["status"], "blocked");
    assert_eq!(after["blockers"], before["blockers"]);
    assert_eq!(after["strikes"], before["strikes"]);
    assert!(after["claim"].is_null());
    assert_eq!(store.show("test-user", parked).unwrap()["status"], "parked");
    assert_eq!(
        count(
            &store,
            &format!("SELECT count(*) FROM claims WHERE id='{claim}' AND outcome='revoked'")
        ),
        1
    );
    assert_eq!(
        count(&store, "SELECT count(*) FROM runs WHERE stop_pending=1"),
        1
    );
}

#[test]
fn direct_move_expires_an_elapsed_claim_before_recording_the_move() {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let id = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let claim = store
        .claim_issue(run, &key, execution, request(id), |_, _| Ok(None))
        .unwrap();
    let target = Uuid::from_u128(0x1234);
    store
        .db
        .execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position)
             VALUES(?1,?2,'active','Move destination',2)",
            params![WORKFLOW_REVISION, target.to_string()],
        )
        .unwrap();

    fixture.at(recovery::GRACE + 1);
    assert_eq!(
        count(&store, "SELECT count(*) FROM claims WHERE outcome IS NULL"),
        1
    );
    store
        .move_issue(
            "test-user",
            None,
            id,
            DirectMove {
                state: target,
                base_version: 1,
                workflow_id: None,
            },
        )
        .unwrap();

    let view = store.show("test-user", id).unwrap();
    assert_eq!(view["state_entry_version"], 2);
    assert_eq!(view["version"], 2);
    assert_eq!(view["workflow_state"], target.to_string());
    assert_eq!(view["strikes"], 0);
    assert!(view["claim"].is_null());
    let history = json!(store.agent_history("test-user", run).unwrap());
    assert_eq!(history["recovery"], "interrupted");
    assert_eq!(history["stop_pending"], true);
    assert_eq!(history["claims"][0]["id"], claim.to_string());
    assert_eq!(history["claims"][0]["outcome"], "expired");
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='claim_revoked'"
        ),
        0
    );
    let events: Vec<String> = store.db
        .prepare("SELECT kind FROM activity WHERE kind IN ('claim_expired','issue_directly_moved') ORDER BY sequence")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(events, ["claim_expired", "issue_directly_moved"]);
}

#[test]
fn a_closed_claim_moved_to_another_workflow_requires_its_historical_open() -> anyhow::Result<()> {
    const OWNER: &str = "test-user";
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let issue = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let claim = store.claim_issue(run, &key, execution, request(issue), |_, _| Ok(None))?;
    let workflow = Uuid::new_v4();
    let state = Uuid::new_v4();
    store.create_workflow(
        OWNER,
        &serde_json::to_vec(&json!({
            "id":workflow, "name":"Target", "initial_state_id":state,
            "states":[{"id":state,"name":"Current","category":"active","position":0}],
            "transitions":[]
        }))?,
    )?;
    store.move_issue(
        OWNER,
        Some(agent_work::PROJECT),
        issue,
        DirectMove {
            state,
            base_version: 1,
            workflow_id: Some(workflow),
        },
    )?;
    assert_eq!(
        store.show(OWNER, issue)?["workflow_state"],
        state.to_string()
    );
    crate::backup::verify_persisted_runs(&store.db)?;

    let edit = store.db.transaction()?;
    assert_eq!(
        edit.execute(
            "DELETE FROM activity WHERE kind='issue_claimed' AND claim_id=?",
            [claim.to_string()],
        )?,
        1
    );
    assert_eq!(
        crate::backup::verify_persisted_runs(&edit)
            .unwrap_err()
            .to_string(),
        "inconsistent claim activity"
    );
    edit.rollback()?;
    Ok(())
}

#[test]
fn qualified_move_rolls_back_recovery_on_refusal_and_expires_before_success() -> anyhow::Result<()>
{
    use crate::project_pause::SetPickup;

    const OWNER: &str = "test-user";
    const DEFAULT: &str = agent_work::PROJECT;
    const SIBLING: &str = "sibling";
    let fixture = Fixture::new();
    let mut store = fixture.open();
    add_sibling_project(&store);
    let id = issue(&mut store);
    let sibling = store
        .create_in_project(
            SIBLING,
            CreateIssue {
                workflow_id: None,
                title: "sibling issue".into(),
                description: None,
                request_id: Uuid::new_v4(),

                blocked_by: Default::default(),
                blocks: Default::default(),
                parent: None,
                duplicate_of: None,
            },
        )?
        .issue_id;
    let (run, key, execution) = launch(&mut store);
    let claim = store.claim_issue(run, &key, execution, request(id), |_, _| Ok(None))?;
    let destination = Uuid::from_u128(0x1234);
    store.db.execute(
        "INSERT INTO workflow_states(revision,id,kind,name,position)
         VALUES(?1,?2,'active','Move destination',2)",
        params![WORKFLOW_REVISION, destination.to_string()],
    )?;
    store.set_project_pickup(
        OWNER,
        Some(SIBLING),
        SetPickup {
            paused: true,
            base_revision: 1,
        },
    )?;
    store.set_project_archived(OWNER, Some(SIBLING), 1, true)?;
    store.tick()?;
    fixture.at(recovery::GRACE + 1);

    let snapshot = |store: &Store| -> anyhow::Result<Value> {
        Ok(json!({
            "issue": store.show_in_project(DEFAULT, id)?,
            "sibling": store.show_in_project(SIBLING, sibling)?,
            "run": store.agent_history(OWNER, run)?,
            "activity": store.current_activity_sequence()?,
            "recovery_clock": count(store, "SELECT observed FROM recovery_clock"),
            "dispatch_changed": store.dispatch_changed,
        }))
    };
    let body = |state, base_version, workflow_id| DirectMove {
        state,
        base_version,
        workflow_id,
    };
    let valid = || body(destination, 1, None);
    let before = snapshot(&store)?;
    assert_eq!(before["run"]["claims"][0]["id"], claim.to_string());
    assert!(before["run"]["claims"][0]["outcome"].is_null());

    assert!(matches!(
        store.move_issue(OWNER, Some(SIBLING), id, valid()),
        Err(Error::Missing)
    ));
    assert_eq!(snapshot(&store)?, before);

    for (body, expected) in [
        (
            body(destination, 0, None),
            shunt::protocol::STALE_ISSUE_MOVE,
        ),
        (
            body(destination, 1, Some(Uuid::nil())),
            "direct move requires a different existing destination state",
        ),
        (
            body(Uuid::nil(), 1, None),
            "direct move requires a different existing destination state",
        ),
    ] {
        assert!(matches!(
            store.move_issue(OWNER, Some(DEFAULT), id, body),
            Err(Error::Conflict(reason)) if reason == expected
        ));
        assert_eq!(snapshot(&store)?, before);
    }

    assert!(matches!(
        store.move_issue(OWNER, Some(SIBLING), sibling, valid()),
        Err(Error::Conflict("project is archived"))
    ));
    assert_eq!(snapshot(&store)?, before);

    store.db.execute(
        "UPDATE restore_control SET restore_id=? WHERE singleton=1",
        [Uuid::new_v4().to_string()],
    )?;
    assert!(matches!(
        store.move_issue(OWNER, Some(DEFAULT), id, valid()),
        Err(Error::Conflict("dispatch held after restore"))
    ));
    let mut held = before.clone();
    for issue in ["issue", "sibling"] {
        held[issue]["pickup_hold_reason"] = json!("restore_hold");
    }
    assert_eq!(snapshot(&store)?, held);
    store.db.execute(
        "UPDATE restore_control SET restore_id=NULL WHERE singleton=1",
        [],
    )?;

    store.db.execute_batch(
        "CREATE TEMP TRIGGER fail_move_after_expiry BEFORE UPDATE OF workflow_state ON issues
         WHEN EXISTS(SELECT 1 FROM claims WHERE outcome='expired')
         BEGIN SELECT raise(ABORT,'move refused after expiry'); END;",
    )?;
    assert!(matches!(
        store.move_issue(OWNER, Some(DEFAULT), id, valid()),
        Err(Error::Database(error)) if error.to_string().contains("move refused after expiry")
    ));
    assert_eq!(snapshot(&store)?, before);
    store
        .db
        .execute_batch("DROP TRIGGER fail_move_after_expiry")?;

    store.move_issue(OWNER, Some(DEFAULT), id, valid())?;
    let after = snapshot(&store)?;
    assert_eq!(after["issue"]["state_entry_version"], 2);
    assert_eq!(after["issue"]["version"], 2);
    assert_eq!(after["issue"]["workflow_state"], destination.to_string());
    assert_eq!(after["issue"]["strikes"], 0);
    assert!(after["issue"]["claim"].is_null());
    for field in [
        "version",
        "state_entry_version",
        "workflow_state",
        "strikes",
    ] {
        assert_eq!(after["sibling"][field], before["sibling"][field]);
    }
    assert_eq!(after["run"]["recovery"], "interrupted");
    assert_eq!(after["run"]["stop_pending"], true);
    assert_eq!(after["run"]["claims"][0]["outcome"], "expired");
    let events: Vec<String> = store
        .db
        .prepare(
            "SELECT kind FROM activity WHERE issue_id=?
             AND kind IN ('claim_expired','claim_revoked','issue_directly_moved') ORDER BY sequence",
        )?
        .query_map([id.to_string()], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    assert_eq!(events, ["claim_expired", "issue_directly_moved"]);
    Ok(())
}

#[test]
fn pause_first_archive_checks_all_run_phases_and_exact_stop() -> anyhow::Result<()> {
    use crate::issue_comments::AppendComment;
    use crate::project_pause::SetPickup;

    let fixture = Fixture::new();
    let mut store = fixture.open();
    let first = issue(&mut store);
    let owner = "test-user";
    let checkpoint = |s: &mut Store, reason| -> anyhow::Result<()> {
        let before = s.current_activity_sequence()?;
        assert!(matches!(s.set_project_archived(owner, None, 1, true),
            Err(Error::Conflict(message)) if message == reason));
        assert_eq!(s.current_activity_sequence()?, before);
        assert!(!project_archive::archived(&s.db, "default")?);
        Ok(())
    };
    let pause = |paused, base_revision| SetPickup {
        base_revision,
        paused,
    };
    checkpoint(&mut store, "pause project pickup before archiving")?;
    let reserved = store.register_agent(
        RUNNER,
        Uuid::new_v4(),
        (
            "default",
            &definitions::STARTER_WORKFLOW.to_string(),
            WorkflowStateId::IMPLEMENT.as_str(),
        ),
        "local",
        |_| Ok(()),
    )?;
    store.set_project_pickup(owner, None, pause(true, 1))?;
    checkpoint(&mut store, "project has a pending reservation")?;
    store.cancel_agent(owner, reserved)?;
    store.set_project_pickup(owner, None, pause(false, 2))?;
    let (run, key, execution) = launch(&mut store);
    let claim = store.claim_issue(run, &key, execution, request(first), |_, _| Ok(None))?;
    store.set_project_pickup(owner, None, pause(true, 3))?;
    checkpoint(&mut store, "project has a live claim")?;
    store.revoke_claim(owner, None, first, claim)?;
    checkpoint(&mut store, "project has a running agent")?;
    assert!(
        store
            .finish(run, &key, execution, finish_report())?
            .recorded
    );
    checkpoint(&mut store, "project is awaiting verified stop")?;
    let stopped = |execution_id| OwnershipReport {
        execution_id,
        observation: Ownership::Stopped,
    };
    store.ownership(run, RUNNER, stopped(Uuid::new_v4()))?;
    checkpoint(&mut store, "project is awaiting verified stop")?;
    store.ownership(run, RUNNER, stopped(execution))?;
    let comment = Uuid::new_v4();
    let append = |request_id| {
        Ok(AppendComment {
            request_id,
            base_version: None,
            blind: Some(true),
            body: "fixture comment".into(),
        })
    };
    let receipt = store.append_comment(owner, first, append(comment))?;
    store.db.execute_batch(
        "CREATE TEMP TRIGGER fail_archive BEFORE INSERT ON activity WHEN NEW.kind='project_archived'
         BEGIN SELECT RAISE(ABORT,'fixture'); END;",
    )?;
    assert!(store.set_project_archived(owner, None, 1, true).is_err());
    assert!(!project_archive::archived(&store.db, "default")?);
    store.db.execute_batch("DROP TRIGGER fail_archive")?;
    store.set_project_archived(owner, None, 1, true)?;
    store.set_project_archived(owner, None, 1, true)?;
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='project_archived'"
        ),
        1
    );
    assert_eq!(
        store
            .append_comment(owner, first, append(comment))?
            .sequence,
        receipt.sequence
    );
    assert!(matches!(
        store.append_comment(owner, first, append(Uuid::new_v4())),
        Err(Error::Conflict("project is archived"))
    ));
    assert!(matches!(
        store.set_project_pickup(owner, None, pause(false, 4)),
        Err(Error::Conflict("project is archived"))
    ));
    assert_eq!(store.show(owner, first)?["title"], "verify recovery");
    assert!(
        !store
            .finish(run, &key, execution, finish_report())?
            .recorded
    );
    let altered = store.db.unchecked_transaction()?;
    altered.execute(
        "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
         WHERE kind='local_stop_verified' AND run_id=?",
        [run.to_string()],
    )?;
    assert!(
        project_archive::verify(&altered)
            .unwrap_err()
            .to_string()
            .contains("before its runs were quiescent")
    );
    altered.rollback()?;
    drop(store);

    let mut store = fixture.open();
    assert!(project_archive::archived(&store.db, "default")?);
    store.set_project_archived(owner, None, 2, false)?;
    // A delayed archive replay must leave the later unarchive in effect.
    store.set_project_archived(owner, None, 1, true)?;
    assert!(!project_archive::archived(&store.db, "default")?);
    let pickup = store.project_pickup(owner, None)?;
    assert_eq!((pickup.paused, pickup.revision), (true, 4));
    store.append_comment(owner, first, append(Uuid::new_v4()))?;
    store.set_project_pickup(owner, None, pause(false, 4))?;
    let (later, _, _) = launch(&mut store);
    let history = json!(store.agent_history(owner, later)?);
    assert_eq!(history["phase"], "running");
    assert_eq!(history["stop_pending"], true);
    project_archive::verify(&store.db)?;
    Ok(())
}

#[test]
fn pause_first_archive_is_read_only_after_restore_and_leaves_sibling_open() -> anyhow::Result<()> {
    use crate::backup::{backup, restore, verify};
    use crate::project_pause::SetPickup;
    let fixture = Fixture::new();
    let mut store = fixture.open();
    store.fixture_grant_default_actor("test-user").unwrap();
    let owner = "test-user";
    let first = issue(&mut store);
    let mut tx = store.db.transaction()?;
    project_registry::create(
        &mut tx,
        "ops",
        "Operations",
        definitions::STARTER_WORKFLOW,
        WORKFLOW_REVISION,
    )?;
    tx.commit()?;
    let create = || CreateIssue {
        workflow_id: None,
        request_id: Uuid::new_v4(),
        title: "sibling task".into(),
        description: None,
        blocked_by: Default::default(),
        blocks: Default::default(),
        parent: None,
        duplicate_of: None,
    };
    store.install_destination(
        owner,
        ReplacePolicy {
            base_revision: 1,
            source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"} if input.project.id == "default"
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if input.project.id == "ops"
"#
            .into(),
        },
    )?;
    let route = store
        .next_destination("default")?
        .unwrap()
        .evaluate()
        .unwrap();
    store.publish_destination("default", route)?;
    let before = store.actor_workflow(first, "sk-she-test")?;
    let issue_query = || shunt::activity::IssueQuery {
        issue_id: first,
        state: None,
        kind: None,
    };
    assert!(!before.view.available_actions.is_empty());
    store.qualified_actor_workflow("default", &first.to_string(), "sk-she-test")?;
    assert!(before.route_decision.is_some());
    store.set_project_pickup(
        owner,
        None,
        SetPickup {
            base_revision: 1,
            paused: true,
        },
    )?;
    assert_eq!(
        store.actor_workflow(first, "sk-she-test")?.route_decision,
        before.route_decision
    );
    store.set_project_archived(owner, None, 1, true)?;
    let after = store.actor_workflow(first, "sk-she-test")?;
    assert!(after.route_decision.is_none() && after.view.available_actions.is_empty());
    assert!(matches!(
        store.qualified_actor_workflow("default", &first.to_string(), "sk-she-test"),
        Err(Error::Unauthorized)
    ));
    let activity = store.open_activity(owner, issue_query())?.issue.unwrap();
    assert_eq!(activity.issue_id, first);
    assert!(activity.available_actions.is_empty());
    let stale = store.actor_action(
        first,
        "sk-she-test",
        "complete",
        TakeClaimAction {
            base_version: before.view.version,
            workflow_revision: before.view.workflow_revision,
            evidence_versions: vec![],
        },
    );
    assert!(matches!(
        stale,
        Err(Error::Conflict(
            "stale or unauthorized route. GET the workflow again"
        ))
    ));
    assert_eq!(
        count(&store, "SELECT count(*) FROM current_actor_routes"),
        0
    );
    assert_eq!(
        count(
            &store,
            "SELECT count(*) FROM activity WHERE kind='route_exited' AND route_actor='tracer'"
        ),
        1
    );
    assert!(store.next_destination("default")?.is_none());
    assert!(matches!(
        store.create_in_project("default", create()),
        Err(Error::Conflict("project is archived"))
    ));
    assert!(store.create_in_project("ops", create()).is_ok());
    assert!(store.next_destination("ops")?.is_some());
    let archived_issue = store.show(owner, first)?;
    let policy = store.install_destination(
        owner,
        ReplacePolicy {
            base_revision: 2,
            source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#
            .into(),
        },
    )?;
    assert_eq!(policy.revision, 3);
    let workflow = definitions::STARTER_WORKFLOW;
    let original = store.owner_workflow(owner, workflow, None)?;
    let mut renamed = original.clone();
    renamed.name = "Updated shared workflow".into();
    let updated = store.edit_workflow(owner, workflow, &serde_json::to_vec(&renamed)?)?;
    assert!(updated.revision > original.revision);
    assert_eq!(
        store
            .owner_workflow(owner, workflow, Some(original.revision))?
            .name,
        original.name,
    );
    let unchanged = store.show(owner, first)?;
    for field in ["title", "version", "workflow_state", "state_entry_version"] {
        assert_eq!(unchanged[field], archived_issue[field]);
    }
    assert!(store.next_destination("default")?.is_none());
    let inspection = store.actor_workflow(first, "sk-she-test")?;
    assert_eq!(inspection.view.workflow_revision, updated.revision);
    assert!(inspection.route_decision.is_none() && inspection.view.available_actions.is_empty());
    drop(store);

    let root = tempfile::tempdir()?;
    let bundle = root.path().join("bundle");
    let restored = root.path().join("restored");
    let reference = schema_reference()?;
    let report = backup(&fixture.path(), &bundle, &reference)?;
    assert_eq!((report.live_claims, report.stop_holds), (0, 0));
    verify(&bundle, &reference)?;
    restore(&bundle, &restored, &reference)?;
    let restored = fixture.open_path(&restored.join("shunt.sqlite"));
    assert!(restore::identity(&restored.db)?.is_some());
    assert!(project_archive::archived(&restored.db, "default")?);
    assert!(restored.project_pickup(owner, None)?.paused);
    assert!(!project_archive::archived(&restored.db, "ops")?);
    assert_eq!(restored.show(owner, first)?["title"], "verify recovery");
    drop(restored);

    let image = bundle.join("shunt.sqlite");
    Connection::open(&image)?.execute(
        "UPDATE projects SET archive_revision=3 WHERE id='default'",
        [],
    )?;
    let changed = std::fs::read(&image)?;
    let manifest_path = bundle.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
    manifest["bytes"] = json!(changed.len());
    manifest["sha256"] = json!(hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        &changed
    )));
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
    let refused = root.path().join("refused");
    assert!(
        verify(&bundle, &reference)
            .unwrap_err()
            .to_string()
            .contains("inconsistent project archive")
    );
    assert!(
        restore(&bundle, &refused, &reference)
            .unwrap_err()
            .to_string()
            .contains("inconsistent project archive")
    );
    assert!(!refused.exists());
    let open = Store::open(
        &image,
        Keys::new(&"ab".repeat(32), owner, RUNNER, None)?,
        None,
    );
    assert!(
        matches!(open, Err(error) if error.to_string().contains("inconsistent project archive"))
    );
    assert_eq!(std::fs::read(&image)?, changed);
    Ok(())
}

#[test]
fn pause_first_archive_rejects_impossible_archived_intervals() -> anyhow::Result<()> {
    use crate::backup::{backup, restore, verify};
    use crate::project_pause::SetPickup;
    use std::fs;

    let fixture = Fixture::new();
    let mut store = fixture.open();
    let owner = "test-user";
    let mut tx = store.db.transaction()?;
    project_registry::create(
        &mut tx,
        "ops",
        "Operations",
        definitions::STARTER_WORKFLOW,
        WORKFLOW_REVISION,
    )?;
    project_registry::create(
        &mut tx,
        "cold",
        "Cold storage",
        definitions::STARTER_WORKFLOW,
        WORKFLOW_REVISION,
    )?;
    tx.commit()?;
    for project in [Some("default"), Some("ops")] {
        store.set_project_pickup(
            owner,
            project,
            SetPickup {
                base_revision: 1,
                paused: true,
            },
        )?;
        store.set_project_archived(owner, project, 1, true)?;
        store.set_project_archived(owner, project, 2, false)?;
        store.set_project_pickup(
            owner,
            project,
            SetPickup {
                base_revision: 2,
                paused: false,
            },
        )?;
    }
    // A genuine post-unarchive run is fully quiescent in the saved image.
    issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    store.finish(run, &key, execution, finish_report())?;
    store.ownership(
        run,
        RUNNER,
        OwnershipReport {
            execution_id: execution,
            observation: Ownership::Stopped,
        },
    )?;
    for project in [None, Some("ops")] {
        store.set_project_pickup(
            owner,
            project,
            SetPickup {
                base_revision: 3,
                paused: true,
            },
        )?;
    }
    let archived_issue = store
        .create_in_project(
            "cold",
            CreateIssue {
                workflow_id: None,
                request_id: Uuid::new_v4(),
                title: "retain this issue".into(),
                description: None,
                blocked_by: Default::default(),
                blocks: Default::default(),
                parent: None,
                duplicate_of: None,
            },
        )?
        .issue_id;
    store.set_project_pickup(
        owner,
        Some("cold"),
        SetPickup {
            base_revision: 1,
            paused: true,
        },
    )?;
    store.set_project_archived(owner, Some("cold"), 1, true)?;
    drop(store);
    drop(fixture.open());

    let root = tempfile::tempdir()?;
    let bundle = root.path().join("bundle");
    let reference = schema_reference()?;
    let report = backup(&fixture.path(), &bundle, &reference)?;
    assert_eq!((report.live_claims, report.stop_holds), (0, 0));
    verify(&bundle, &reference)?;
    restore(&bundle, &root.path().join("genuine"), &reference)?;

    let image = bundle.join("shunt.sqlite");
    let pristine = fs::read(&image)?;
    let manifest_path = bundle.join("manifest.json");
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    for (defect, error) in [
        ("resume", "project pickup resumed while archived"),
        ("run", "project had a run registered while archived"),
        (
            "retained-route",
            "archived project retains a route decision",
        ),
    ] {
        fs::write(&image, &pristine)?;
        let db = Connection::open(&image)?;
        // Move a boundary around valid events. Keep the resume/repause pair
        // outside the run case's archived interval to isolate the two checks.
        let move_event = |project, kind| -> anyhow::Result<()> {
            assert_eq!(
                db.execute(
                    "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
                 WHERE project_id=?1 AND kind=?2
                   AND (kind<>'project_pickup_paused' OR project_pickup_revision=4)",
                    params![project, kind],
                )?,
                1
            );
            Ok(())
        };
        match defect {
            "resume" => move_event("ops", "project_unarchived")?,
            "run" => {
                for kind in [
                    "project_unarchived",
                    "project_pickup_resumed",
                    "project_pickup_paused",
                ] {
                    move_event("default", kind)?;
                }
            }
            "retained-route" => {
                assert_eq!(
                    db.execute(
                        "INSERT INTO agent_routes
                     SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,
                            i.workflow_state,h.revision,p.revision,?2,'agent',NULL,'[{\"model\":\"local-command\",\"effort\":\"fixed\"}]'
                     FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
                     JOIN routing_policy p ON p.singleton=1 WHERE i.id=?1",
                        params![archived_issue.to_string(), Uuid::new_v4().to_string()],
                    )?,
                    1
                );
            }
            _ => unreachable!(),
        }
        // Synthetic timeline edits can change the event just before admission.
        // Keep that separate witness coherent to isolate archive validation.
        db.execute_batch(
            "UPDATE runs SET agent_activity_cutoff=(
                SELECT coalesce(max(previous.sequence),0) FROM activity started
                LEFT JOIN activity previous ON previous.sequence<started.sequence
                WHERE started.kind='agent_started' AND started.run_id=runs.id
             ) WHERE execution_id IS NOT NULL;",
        )?;
        drop(db);
        let changed = fs::read(&image)?;
        let mut metadata = manifest.clone();
        metadata["bytes"] = json!(changed.len());
        metadata["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &changed
        )));
        fs::write(&manifest_path, serde_json::to_vec(&metadata)?)?;
        let refused = root.path().join(defect);
        let startup = Store::open(
            &image,
            Keys::new(&"ab".repeat(32), owner, RUNNER, None)?,
            None,
        );
        assert!(matches!(startup, Err(failure) if failure.to_string().contains(error)));
        let verify_error = verify(&bundle, &reference).unwrap_err();
        assert!(
            verify_error.to_string().contains(error),
            "{defect}: {verify_error:#}"
        );
        let restore_error = restore(&bundle, &refused, &reference).unwrap_err();
        assert!(
            restore_error.to_string().contains(error),
            "{defect}: {restore_error:#}"
        );
        assert!(!refused.exists());
        assert_eq!(fs::read(&image)?, changed);
    }
    Ok(())
}

#[test]
fn parking_history_rejects_a_claim_started_or_left_live_during_manual_park() -> anyhow::Result<()> {
    use super::issue_parking::verify;

    let fixture = Fixture::new();
    let mut store = fixture.open();
    let target = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let first = store.claim_issue(run, &key, execution, request(target), |_, _| Ok(None))?;
    let before = activity::high_water(&store.db)?;
    store.db.execute_batch(
        "CREATE TEMP TRIGGER stop_consent_revoke BEFORE INSERT ON activity
         WHEN NEW.kind='claim_revoked' BEGIN SELECT RAISE(ABORT,'test'); END;",
    )?;
    assert!(store.park_issue("test-user", None, target, Ok(1)).is_err());
    assert_eq!(activity::high_water(&store.db)?, before);
    assert_eq!(
        store.db.query_row(
            "SELECT i.version,i.manually_parked,c.outcome
             FROM claims c JOIN issues i ON i.id=c.issue_id WHERE c.id=?",
            [first.to_string()],
            |r| Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, Option<String>>(2)?
            )),
        )?,
        (1, false, None)
    );
    store.db.execute_batch("DROP TRIGGER stop_consent_revoke")?;
    store.park_issue("test-user", None, target, Ok(1))?;
    store.resume_issue("test-user", None, target, 2)?;
    store.claim_issue(
        run,
        &key,
        execution,
        agents::ClaimRequest {
            version: 3,
            ..request(target)
        },
        |_, _| Ok(None),
    )?;
    verify(&store.db)?;
    for (corruption, rekey_feed) in [
        (
            "UPDATE activity SET actor=run_id WHERE kind='claim_revoked'",
            false,
        ),
        (
            "UPDATE activity SET sequence=sequence+100 WHERE kind='claim_revoked'",
            false,
        ),
        (
            "UPDATE activity SET sequence=sequence+100 WHERE kind='issue_manual_park_cleared'",
            true,
        ),
    ] {
        let tx = store.db.unchecked_transaction()?;
        if rekey_feed {
            // Move the derived feed row with its source. The fault being
            // exercised is claim chronology, not a dangling projection.
            tx.pragma_update(None, "defer_foreign_keys", true)?;
            assert_eq!(
                tx.execute(
                    "UPDATE issue_change_log SET sequence=sequence+100
                     WHERE sequence=(SELECT sequence FROM activity WHERE kind='issue_manual_park_cleared')",
                    [],
                )?,
                1
            );
        }
        assert_eq!(tx.execute(corruption, [])?, 1);
        issue_changes::verify(&tx)?;
        assert!(
            verify(&tx)
                .unwrap_err()
                .to_string()
                .contains("claim history violates"),
            "{corruption}"
        );
        tx.rollback()?;
    }
    verify(&store.db)?;
    Ok(())
}

#[test]
fn manual_and_retry_parking_share_resume_without_inventing_strikes() -> anyhow::Result<()> {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    for (strikes, expected) in [(1, 1), (STALL_LIMIT.get(), 0)] {
        let id = issue(&mut store);
        let read = |db: &Connection| {
            db.query_row(
                "SELECT version,strikes,manually_parked FROM issues WHERE id=?",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
        };
        store.db.execute(
            "UPDATE issues SET strikes=? WHERE id=?",
            params![strikes, id.to_string()],
        )?;
        store.park_issue("test-user", None, id, Ok(1))?;
        assert_eq!(read(&store.db)?, (2, strikes, true));
        store.resume_issue("test-user", None, id, 2)?;
        assert_eq!(read(&store.db)?, (3, expected, false));
    }
    Ok(())
}

#[test]
fn restored_parallel_reservations_release_only_the_matching_execution() -> anyhow::Result<()> {
    use crate::backup::{backup, restore};
    use shunt::runner_declaration::Declaration;
    let fixture = Fixture::new();
    let reference = schema_reference()?;
    let project = agent_work::PROJECT;
    let declaration = || {
        serde_json::from_value::<Declaration>(json!({
            "version":1, "sequence":1, "total_slots":2,
            "groups":[
                {"id":"a","slots":1,"pairs":[{"model":"a","effort":"high","harness":"local-command"}]},
                {"id":"b","slots":1,"pairs":[{"model":"b","effort":"low","harness":"local-command"}]}
            ]
        }))
        .unwrap()
    };
    let mut store = fixture.open();
    let issues = [issue(&mut store), issue(&mut store), issue(&mut store)];
    store.install_destination(
        "test-user",
        ReplacePolicy {
            base_revision: 1,
            source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"a","effort":"high"},{"model":"b","effort":"low"}]}"#
                .into(),
        },
    )?;
    while let Some(work) = store.next_destination(project)? {
        store.publish_destination(project, work.evaluate().unwrap())?;
    }
    let generation = store.declare(RUNNER, None, declaration())?;
    let mut claims = Vec::new();
    for (id, model) in issues.into_iter().zip(["a", "b"]) {
        let request = agent_work::Register {
            request: Uuid::new_v4(),
            available: store.availability(generation)?.unwrap(),
        };
        let run = store.register_available(RUNNER, request.clone())?;
        assert_eq!(run.model, model);
        let execution = Uuid::new_v4();
        store.admit_registered(run.run_id, &run.run_key, execution)?;
        let candidate = store
            .agent_candidates(&run.run_key, run.run_id, execution)?
            .into_iter()
            .find(|candidate| candidate.issue == id)
            .unwrap();
        store.take_published_claim(
            &run.run_key,
            run.run_id,
            agent_work::Claim {
                execution_id: execution,
                request: Uuid::new_v4(),
                candidate,
            },
        )?;
        if claims.is_empty() {
            // Give the first live agent its quiet period before occupying slot two.
            fixture.at(150);
            store.ownership(
                run.run_id,
                RUNNER,
                OwnershipReport {
                    execution_id: execution,
                    observation: Ownership::Live,
                },
            )?;
            fixture.at(300);
        }
        claims.push((run, execution, request));
    }
    assert!(store.availability(generation)?.is_none());
    for (i, (assignment, _, request)) in claims.iter().enumerate() {
        let replay = store.register_available(RUNNER, request.clone())?;
        assert_eq!(replay.run_id, assignment.run_id);
        assert_eq!(replay.model, ["a", "b"][i]);
    }
    let (first, first_execution, _) = &claims[0];
    let (second, second_execution, _) = &claims[1];
    drop(store);

    let scratch = tempfile::tempdir()?;
    let bundle = scratch.path().join("bundle");
    let restored = scratch.path().join("restored");
    let summary = backup(&fixture.path(), &bundle, &reference)?;
    assert_eq!((summary.live_claims, summary.stop_holds), (2, 2));
    let hold = restore(&bundle, &restored, &reference)?
        .restore
        .unwrap()
        .restore_id;
    let mut store = fixture.open_path(&restored.join("shunt.sqlite"));
    let generation = store.declare(RUNNER, None, declaration())?;
    assert!(store.availability(generation)?.is_none());
    let stop = |store: &mut Store, id, execution_id| {
        store.ownership(
            id,
            RUNNER,
            OwnershipReport {
                execution_id,
                observation: Ownership::Stopped,
            },
        )
    };
    assert!(!stop(&mut store, first.run_id, *second_execution)?.1);
    assert!(store.activate_restored("test-user", hold, true).is_err());
    assert!(stop(&mut store, first.run_id, *first_execution)?.1);
    assert_eq!(
        json!(store.agent_history("test-user", first.run_id)?)["stop_pending"],
        false
    );
    assert_eq!(
        json!(store.agent_history("test-user", second.run_id)?)["stop_pending"],
        true
    );
    assert!(store.activate_restored("test-user", hold, true).is_err());
    assert!(stop(&mut store, second.run_id, *second_execution)?.1);
    store.activate_restored("test-user", hold, true)?;
    assert!(store.availability(generation)?.is_some());
    Ok(())
}

#[test]
fn revoked_member_can_verify_a_finished_stop_but_cannot_continue_or_replay() -> anyhow::Result<()> {
    let f = Fixture::new();
    let mut store = f.open();
    let member = format!("sk-shu-{}", "ab".repeat(32));
    let proof = hex::encode(execution_access::fingerprint(&member).unwrap());
    store.grant_member("test-user", "member".into(), &proof)?;
    let runner = format!("sk-shn-{}", "cd".repeat(32));
    store.register_runner(
        &member,
        crate::runner_registration::Register {
            name: "member runner".into(),
            bearer: runner.clone(),
        },
    )?;
    let run = store.register_agent(
        &runner,
        Uuid::new_v4(),
        (
            agent_work::PROJECT,
            &definitions::STARTER_WORKFLOW.to_string(),
            WorkflowStateId::IMPLEMENT.as_str(),
        ),
        "local",
        |_| Ok(()),
    )?;
    let key = store.keys.issue(run);
    let execution = Uuid::new_v4();
    store.admit_agent(run, &key, execution, |_| Ok(()))?;
    store.finish(run, &key, execution, finish_report())?;
    let observation = |o| OwnershipReport {
        execution_id: execution,
        observation: o,
    };
    assert!(matches!(
        store
            .ownership(run, &runner, observation(Ownership::Live))?
            .0,
        Directive::Continue
    ));
    store.revoke_member("test-user", "member".into())?;
    assert!(matches!(
        store
            .ownership(run, &runner, observation(Ownership::Live))?
            .0,
        Directive::Stop
    ));
    assert!(matches!(
        store.finish(run, &key, execution, finish_report()),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        store
            .ownership(run, &runner, observation(Ownership::Stopped))?
            .0,
        Directive::Stop
    ));
    let pending: bool = store.db.query_row(
        "SELECT stop_pending FROM runs WHERE id=?",
        [run.to_string()],
        |r| r.get(0),
    )?;
    assert!(!pending);
    Ok(())
}

#[test]
fn run_issue_watch_filters_peer_claim_and_consent_and_binds_cursor_to_execution()
-> anyhow::Result<()> {
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let issue = issue(&mut store);
    add_sibling_project(&store);
    let sibling = store
        .create_in_project(
            "sibling",
            CreateIssue {
                workflow_id: None,
                request_id: Uuid::new_v4(),
                title: "sibling issue".into(),
                description: None,
                blocked_by: Default::default(),
                blocks: Default::default(),
                parent: None,
                duplicate_of: None,
            },
        )?
        .issue_id;
    let (previous_run, previous_key, previous_execution) = launch(&mut store);
    store.claim_issue(
        previous_run,
        &previous_key,
        previous_execution,
        request(issue),
        |_, _| Ok(None),
    )?;
    let reference = issue.to_string();
    let old = store.open_run_issue_watch(
        previous_key.clone(),
        (previous_run, previous_execution),
        "auto",
        &reference,
        Some("0"),
        false,
    )?;
    let old_page = store.run_issue_watch_page(&old, old.after, Some(old.opening))?;
    let kind =
        |event: &issue_watch::RunIssueChange| serde_json::to_value(event).unwrap()["kind"].clone();
    assert!(
        old_page
            .events
            .iter()
            .any(|(e, _)| kind(e) == "issue_claimed")
    );
    store.finish(
        previous_run,
        &previous_key,
        previous_execution,
        finish_report(),
    )?;
    assert!(matches!(
        store.check_run_issue_watch(&old),
        Err(Error::Unauthorized)
    ));
    store.ownership(
        previous_run,
        RUNNER,
        OwnershipReport {
            execution_id: previous_execution,
            observation: Ownership::Stopped,
        },
    )?;

    let (run, key, execution) = launch(&mut store);
    for project in ["auto", "sibling"] {
        assert!(matches!(
            store.open_run_issue_watch(
                key.clone(),
                (run, execution),
                project,
                &sibling.to_string(),
                None,
                true
            ),
            Err(Error::Missing)
        ));
    }
    assert!(matches!(
        store.open_run_issue_watch(
            key.clone(),
            (run, execution),
            "auto",
            &reference,
            Some(&old.opening_token),
            false
        ),
        Err(Error::Invalid(_))
    ));
    store.db.execute(
        "INSERT INTO activity(kind,actor,issue_id,issue_version)
         SELECT 'issue_runner_opted_out','user',id,version FROM issues WHERE id=?",
        [&reference],
    )?;
    // Exercise both real label changes, not just their projected names.
    let mut version = store
        .issue_labels("test-user", agent_work::PROJECT, &reference)?
        .version;
    for operation in [
        crate::issue_labels::Operation::Add,
        crate::issue_labels::Operation::Remove,
    ] {
        let (labels, changed) = store.change_issue_label(
            "test-user",
            agent_work::PROJECT,
            &reference,
            Ok(crate::issue_labels::Change {
                operation,
                label: "watch fixture".into(),
                base_version: Some(version),
            }),
        )?;
        assert!(changed);
        version = labels.version;
    }
    let original = store.append_comment(
        "test-user",
        issue,
        Ok(crate::issue_comments::AppendComment {
            body: "original private body".into(),
            base_version: Some(version),
            blind: Some(false),
            request_id: Uuid::new_v4(),
        }),
    )?;
    store.edit_comment(
        "test-user",
        issue,
        original.issue_version,
        Ok(crate::issue_comments::EditComment {
            body: "current private body".into(),
            base_revision: 1,
            request_id: Uuid::new_v4(),
        }),
    )?;
    let watch = store.open_run_issue_watch(
        key.clone(),
        (run, execution),
        "auto",
        &reference,
        Some("0"),
        false,
    )?;
    let page = store.run_issue_watch_page(&watch, watch.after, Some(watch.opening))?;
    for (event, _) in &page.events {
        let wire = serde_json::to_value(event)?;
        assert!(wire.get("body").is_none());
        assert!(wire.get("label").is_none());
    }
    let kinds: Vec<_> = page
        .events
        .into_iter()
        .map(|(event, _)| kind(&event))
        .collect();
    assert_eq!(
        kinds,
        vec![
            json!("issue_created"),
            json!("issue_labels_added"),
            json!("issue_labels_removed"),
            json!("comment_added"),
            json!("comment_edited"),
        ]
    );
    // Isolate the watch epoch check from the runner revocation that a real
    // restore also performs.
    store.db.execute(
        "UPDATE restore_control SET routing_epoch=? WHERE singleton=1",
        [Uuid::new_v4().to_string()],
    )?;
    assert!(matches!(
        store.check_run_issue_watch(&watch),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        store.open_run_issue_watch(
            key,
            (run, execution),
            "auto",
            &reference,
            Some(&watch.opening_token),
            false
        ),
        Err(Error::Invalid(_))
    ));
    Ok(())
}

#[test]
fn reported_runner_backoff_holds_fresh_state_agent_launches_until_server_expiry()
-> anyhow::Result<()> {
    use super::agent_work::Register;
    use shunt::runner_declaration::Declaration;

    let f = Fixture::new();
    let mut store = f.open();
    let issue = issue(&mut store);
    store.install_destination(
        "test-user",
        ReplacePolicy {
            base_revision: 1,
            source: "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}".into(),
        },
    )?;
    let work = store
        .next_destination(agent_work::PROJECT)?
        .unwrap()
        .evaluate()
        .unwrap();
    store.publish_destination(agent_work::PROJECT, work)?;
    let declaration = |sequence, seconds: Option<u16>| -> anyhow::Result<Declaration> {
        let mut json = serde_json::to_value(Declaration::local_command())?;
        json["sequence"] = json!(sequence);
        // Two slots let the fixture exercise a fresh launch while one is reserved.
        json["total_slots"] = json!(2);
        json["groups"][0]["slots"] = json!(2);
        if let Some(value) = seconds {
            json["backoff_seconds"] = json!(value);
        }
        Ok(serde_json::from_value(json)?)
    };
    const OTHER: &str = "sk-shn-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let other = store
        .register_runner(
            "test-user",
            crate::runner_registration::Register {
                name: "other".into(),
                bearer: OTHER.into(),
            },
        )?
        .id;
    let g = store.declare(RUNNER, None, declaration(1, None)?)?;
    let g_other = store.declare(OTHER, None, declaration(1, None)?)?;
    let runner = store.runner(RUNNER)?;
    let offer = store.availability(g)?.unwrap();
    let request = Uuid::new_v4();
    let reserve = |store: &mut Store, request| {
        store.register_available(
            RUNNER,
            Register {
                request,
                available: offer.clone(),
            },
        )
    };
    let reserved = reserve(&mut store, request)?;
    let execution = Uuid::new_v4();
    let admission =
        |store: &mut Store| store.admit_registered(reserved.run_id, &reserved.run_key, execution);
    assert!(matches!(
        store.declare(RUNNER, None, declaration(2, Some(20))?),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        store.declare(RUNNER, Some(g), declaration(2, Some(3601))?),
        Err(Error::Invalid(_))
    ));
    let pending = store.plan_registered_admission(reserved.run_id, &reserved.run_key, execution)?;
    let agents::Admission::Pending(plan) = pending else {
        panic!("expected fresh admission");
    };
    let repositories = plan.resolve_repositories();
    store.declare(RUNNER, Some(g), declaration(2, Some(20))?)?;
    assert!(store.availability(g)?.is_none());
    assert!(store.availability_for(other, g_other)?.is_some());
    store.set_runner_pickup(
        "test-user",
        other,
        crate::runner_pickup::SetPickup {
            base_revision: 1,
            paused: true,
        },
    )?;
    // The two free-looking slots cannot actually launch: one runner is paused,
    // the other is backing off and its pending reservation cannot start.
    assert_eq!(
        store.show("test-user", issue)?["pickup_hold_reason"],
        "agent_pair_unavailable"
    );
    store.set_runner_pickup(
        "test-user",
        other,
        crate::runner_pickup::SetPickup {
            base_revision: 2,
            paused: false,
        },
    )?;
    assert_eq!(reserve(&mut store, request)?.run_id, reserved.run_id);
    assert!(matches!(
        reserve(&mut store, Uuid::new_v4()),
        Err(Error::Conflict("runner is backing off"))
    ));
    assert!(matches!(
        admission(&mut store),
        Err(Error::Conflict("runner is backing off"))
    ));
    assert!(matches!(
        store.finish_registered_admission(*plan, &reserved.run_key, repositories),
        Err(Error::Conflict("runner is backing off"))
    ));

    f.at(5);
    assert!(matches!(
        store.declare(RUNNER, Some(g), declaration(2, Some(20))?),
        Err(Error::Conflict(_))
    ));
    store.declare(RUNNER, Some(g), declaration(3, None)?)?;
    store.declare(RUNNER, Some(g), declaration(4, Some(1))?)?;
    assert_eq!(
        store.db.query_row(
            "SELECT until FROM runner_backoff WHERE runner=?",
            [runner.to_string()],
            |row| row.get::<_, i64>(0)
        )?,
        1020
    );
    store.tick()?;
    assert!(runner_backoff::active(&store.db, runner, 1005)?);

    let snapshot = tempfile::tempdir()?;
    let reference = super::schema_reference()?;
    drop(store);
    let bundle = snapshot.path().join("bundle");
    crate::backup::backup(&f.path(), &bundle, &reference)?;
    let restored = snapshot.path().join("restored");
    crate::backup::restore(&bundle, &restored, &reference)?;
    let restored_db = restored.join("shunt.sqlite");
    let mut copy = f.open_path(&restored_db);
    assert!(copy.restore_status("test-user")?.restore_id.is_some());
    assert!(!runner_backoff::active(&copy.db, runner, 1005)?);
    assert_eq!(copy.runner_pickup("test-user", runner)?.backoff_until, None);
    let restored_stream = copy.declare(RUNNER, None, declaration(1, None)?)?;
    assert!(matches!(
        copy.declare(RUNNER, Some(restored_stream), declaration(2, Some(20))?),
        Err(Error::Conflict("dispatch held after restore"))
    ));
    assert_eq!(
        copy.connections[&runner].revision(),
        Some((restored_stream, 1))
    );
    assert!(!runner_backoff::active(&copy.db, runner, 1005)?);
    copy.declare(RUNNER, Some(restored_stream), declaration(2, None)?)?;
    drop(copy);
    drop(f.open_path(&restored_db));
    crate::backup::backup(
        &restored_db,
        &snapshot.path().join("held-again"),
        &reference,
    )?;

    // Reopen with a backward clock; five elapsed seconds cannot return.
    f.at(3);
    let mut store = f.open();
    let g = store.declare(RUNNER, None, declaration(1, None)?)?;
    f.at(17);
    assert!(store.availability(g)?.is_none());
    assert!(runner_backoff::active(
        &store.db,
        runner,
        store.runner_backoff_now()
    )?);
    assert_eq!(
        store.runner_pickup("test-user", runner)?.backoff_until,
        Some(1020)
    );
    f.at(18);
    assert_eq!(
        store.runner_pickup("test-user", runner)?.backoff_until,
        None
    );
    // Showing an elapsed deadline must not delete it or replace the scheduler tick.
    assert_eq!(
        store.db.query_row(
            "SELECT until FROM runner_backoff WHERE runner=?",
            [runner.to_string()],
            |row| row.get::<_, i64>(0)
        )?,
        1020
    );
    assert!(store.tick()?.dispatch_changed);
    assert!(!runner_backoff::active(
        &store.db,
        runner,
        store.runner_backoff_now()
    )?);
    admission(&mut store)?;

    // An admitted worker can claim and settle normally during a later hold.
    store.declare(RUNNER, Some(g), declaration(2, Some(20))?)?;
    admission(&mut store)?;
    assert!(store.availability(g)?.is_none());
    assert!(store.show("test-user", issue)?["pickup_hold_reason"].is_null());
    let candidate = store
        .agent_candidates(&reserved.run_key, reserved.run_id, execution)?
        .remove(0);
    store.take_published_claim(
        &reserved.run_key,
        reserved.run_id,
        super::agent_work::Claim {
            execution_id: execution,
            request: Uuid::new_v4(),
            candidate,
        },
    )?;
    assert!(
        store
            .finish(
                reserved.run_id,
                &reserved.run_key,
                execution,
                finish_report()
            )?
            .recorded
    );
    assert!(
        !store
            .finish(
                reserved.run_id,
                &reserved.run_key,
                execution,
                finish_report()
            )?
            .recorded
    );
    Ok(())
}

#[test]
fn delegated_park_revokes_only_the_same_issue_claim_and_keeps_history() -> anyhow::Result<()> {
    use crate::integration_grant::{Capabilities, Capability, DesiredGrant};
    use crate::integration_key::{Change, Mutation, Operation};
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let target = issue(&mut store);
    let sibling = issue(&mut store);
    let (run, run_key, execution) = launch(&mut store);
    let claim = |store: &mut Store, target, version| {
        store.claim_issue(
            run,
            &run_key,
            execution,
            agents::ClaimRequest {
                version,
                ..request(target)
            },
            |_, _| Ok(None),
        )
    };
    let first = claim(&mut store, target, 1)?;
    let sibling_claim = claim(&mut store, sibling, 1)?;
    let Mutation::Provisioned(actor) = store.change_integration_key(
        "test-user",
        "park-operator",
        Change {
            expected: None,
            operation: Operation::Register,
        },
    )?
    else {
        anyhow::bail!("expected a provisioned credential")
    };
    let version = store
        .external_project_grant("test-user", "park-operator")?
        .version;
    store.set_external_project_grant(
        "test-user",
        "park-operator",
        version,
        DesiredGrant::Selected {
            project_ids: vec!["default".into()],
            capabilities: Capabilities::from([Capability::ParkIssue]),
        },
    )?;
    store.park_issue(&actor.bearer, Some("default"), target, Ok(1))?;
    assert_eq!(
        store.db.query_row(
            "SELECT outcome FROM claims WHERE id=?",
            [first.to_string()],
            |r| r.get::<_, String>(0)
        )?,
        "revoked"
    );
    assert_eq!(
        store.db.query_row(
            "SELECT outcome FROM claims WHERE id=?",
            [sibling_claim.to_string()],
            |r| r.get::<_, Option<String>>(0)
        )?,
        None,
    );
    assert_eq!(
        store.db.query_row(
            "SELECT strikes FROM issues WHERE id=?",
            [target.to_string()],
            |r| r.get::<_, i64>(0)
        )?,
        0,
    );
    assert!(claim(&mut store, target, 2).is_err());
    store.resume_issue(&actor.bearer, Some("default"), target, 2)?;
    let new = claim(&mut store, target, 3)?;
    assert_ne!(first, new);
    super::issue_parking::verify(&store.db)?;
    super::project_graph::verify(&store.db)?;
    {
        let tx = store.db.transaction()?;
        tx.execute(
            "UPDATE external_issue_graph_audit SET revoked_claim=? WHERE revoked_claim IS NOT NULL",
            [sibling_claim.to_string()],
        )?;
        assert!(
            super::project_graph::verify(&tx)
                .unwrap_err()
                .to_string()
                .contains("invalid integration issue graph audit")
        );
    }
    drop(store);
    let reference = schema_reference()?;
    let bundle = fixture.path().with_file_name("delegated-park-backup");
    crate::backup::backup(&fixture.path(), &bundle, &reference)?;
    crate::backup::verify(&bundle, &reference)?;
    Ok(())
}

#[test]
fn admitted_launch_pins_briefing_and_older_records_do_not_acquire_it_retroactively()
-> anyhow::Result<()> {
    use shunt::context::{ContextScope, PromptSource, briefing};

    let fixture = Fixture::new();
    let mut store = fixture.open();
    let (run, key, execution) = launch(&mut store);

    let expected = briefing::RunBriefing::render(
        briefing::CURRENT_REVISION,
        "default",
        "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d",
        "Starter",
        "b27b9e16-41d0-486a-90cf-b0681f9a0056",
        "Implement",
    )
    .unwrap();
    let before = store.agent_inputs(run, &key, execution)?;
    assert_eq!(
        before.launch.briefing_revision,
        Some(briefing::CURRENT_REVISION)
    );
    assert_eq!(before.context.instructions, expected.body());
    assert_eq!(before.context.prompts.len(), 1);
    assert_eq!(
        before.context.prompts[0].source,
        PromptSource::Builtin {
            builtin: briefing::BuiltinPrompt::RunBriefing,
            revision: briefing::CURRENT_REVISION,
            scope: ContextScope::Global,
            position: 0,
        }
    );

    // Renaming the workflow and state after admission must not alter the pinned briefing.
    let mut workflow = store.owner_workflow("test-user", definitions::STARTER_WORKFLOW, None)?;
    workflow.name = "Renamed Workflow".into();
    workflow
        .states
        .iter_mut()
        .find(|state| state.id.to_string() == WorkflowStateId::IMPLEMENT.as_str())
        .unwrap()
        .name = "Build".into();
    store.edit_workflow(
        "test-user",
        definitions::STARTER_WORKFLOW,
        &serde_json::to_vec(&workflow)?,
    )?;

    let refetched = store.agent_inputs(run, &key, execution)?;
    assert_eq!(refetched.context, before.context);
    assert_eq!(
        serde_json::to_value(&store.agent_history("test-user", run)?)?["launch_context"],
        serde_json::to_value(&before.context)?
    );

    // Simulate an older supported admitted record without briefing_revision in runs.launch.
    let stored: String = store.db.query_row(
        "SELECT launch FROM runs WHERE id=?",
        [run.to_string()],
        |row| row.get(0),
    )?;
    let mut legacy: serde_json::Value = serde_json::from_str(&stored)?;
    assert!(
        legacy
            .as_object_mut()
            .unwrap()
            .remove("briefing_revision")
            .is_some()
    );
    store.db.execute(
        "UPDATE runs SET launch=? WHERE id=?",
        params![legacy.to_string(), run.to_string()],
    )?;

    let legacy_inputs = store.agent_inputs(run, &key, execution)?;
    assert_eq!(legacy_inputs.launch.briefing_revision, None);
    assert!(legacy_inputs.context.instructions.is_empty());
    assert!(legacy_inputs.context.prompts.is_empty());
    let legacy_history = serde_json::to_value(&store.agent_history("test-user", run)?)?;
    assert_eq!(legacy_history["launch_context"]["instructions"], "");
    assert_eq!(legacy_history["launch_context"]["prompts"], json!([]));

    drop(store);
    let reference = schema_reference()?;
    let bundle = fixture.path().with_file_name("legacy-briefing-backup");
    crate::backup::backup(&fixture.path(), &bundle, &reference)?;
    crate::backup::verify(&bundle, &reference)?;
    Ok(())
}

#[test]
fn hierarchy_keeps_claims_and_attributes_parent_edits_to_the_claimed_endpoint() -> anyhow::Result<()>
{
    let fixture = Fixture::new();
    let mut store = fixture.open();
    let parent = issue(&mut store);
    let child = issue(&mut store);
    let other = issue(&mut store);
    let (run, key, execution) = launch(&mut store);
    let claim = store.claim_issue(run, &key, execution, request(parent), |_, _| Ok(None))?;
    let edit = |store: &mut Store, edit| {
        store.change_agent_relation_references(
            &key,
            (run, execution),
            Some("default"),
            &child.to_string(),
            RelationKind::Parent,
            edit,
        )
    };
    let add = |target: Uuid| ChangeRelation::Add {
        target: target.to_string(),
    };
    assert!(matches!(
        edit(&mut store, add(other)),
        Err(Error::Unauthorized)
    ));
    edit(&mut store, add(parent))?;
    assert!(matches!(
        edit(
            &mut store,
            ChangeRelation::Move {
                from: parent.to_string(),
                to: other.to_string()
            }
        ),
        Err(Error::Unauthorized)
    ));
    let view = serde_json::to_value(store.show_for_agent(&key, (run, execution), parent)?)?;
    assert_eq!(view["children"], json!([child]));
    assert_eq!(view["blockers"][0]["kind"], "child");
    assert_eq!(view["claimed"], true);
    let witness: String = store.db.query_row(
        "SELECT claim_id FROM activity WHERE kind='parent_changed'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(witness, claim.to_string());
    crate::backup::verify_persisted_runs(&store.db)?;
    let tx = store.db.transaction()?;
    tx.execute("UPDATE issue_parents SET parent=?", [other.to_string()])?;
    assert!(blockers::verify_project_endpoints(&tx).is_err());
    assert!(crate::backup::validate(&tx, &schema_reference()?).is_err());
    tx.rollback()?;
    drop(store);
    let reopened = fixture.open();
    assert_eq!(
        blockers::family(&reopened.db, &child.to_string())?.0,
        Some(parent.to_string())
    );
    Ok(())
}
