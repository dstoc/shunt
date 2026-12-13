use super::*;
use crate::{backup, project_pause::CreateProject, store::external_project_grants::GrantRequest};
use axum::http::header::CONTENT_TYPE;
use reqwest::{Client, Response};
use std::{path::Path, time::Duration};

const OWNER: &str = "test-user";
const INTEGRATION: &str = "sk-she-test";
const WORKFLOW: Uuid = Uuid::from_u128(0x66978f1fb3c74f838af8a5a69c2b8b0d);

fn open(path: &Path) -> anyhow::Result<Store> {
    Store::open(
        path,
        Keys::new(&"ab".repeat(32), OWNER, "test-runner", Some(INTEGRATION))?,
        None,
    )
}

fn seed(path: &Path) -> anyhow::Result<(Uuid, Uuid)> {
    let mut store = open(path)?;
    for project in ["ops", "peer", "overflow"] {
        store.owner_create_project(
            OWNER,
            CreateProject {
                id: project.into(),
                name: project.into(),
                workflow_id: WORKFLOW,
                workflow_revision: shunt::workflow::WORKFLOW_REVISION,
            },
        )?;
    }
    let mut first_issues = Vec::new();
    for (project, count) in [
        ("ops", 130),
        ("peer", 1),
        ("overflow", 1025),
        ("default", 1),
    ] {
        for n in 0..count {
            let issue = store.create_in_project(
                project,
                CreateIssue {
                    workflow_id: None,
                    title: if project == "ops" && n < 24 {
                        "\"".repeat(shunt_api::issues::ISSUE_TITLE_LIMIT)
                    } else {
                        "qualified activity fixture".into()
                    },
                    description: None,
                    request_id: Uuid::new_v4(),

                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    parent: None,
                    duplicate_of: None,
                },
            )?;
            if n == 0 {
                first_issues.push(issue.issue_id);
            }
        }
    }
    store.fixture_set_external_project_grant(OWNER, 0, GrantRequest::All)?;
    store.install_destination(OWNER, ReplacePolicy {
        base_revision: 1,
        source: "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"tracer\"}".into(),
    })?;
    drop(store);
    // Seed the bounded read fixture directly. Route policy integration is
    // covered by the existing dispatch tests and is independent of SSE.
    let db = rusqlite::Connection::open(path)?;
    db.pragma_update(None, "foreign_keys", true)?;
    db.execute(
        "INSERT INTO agent_routes
         SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                h.revision,p.revision,i.id,'external_actor','tracer',NULL
         FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p",
        [],
    )?;
    Ok((first_issues[0], first_issues[1]))
}

async fn start(
    store: Store,
) -> anyhow::Result<(App, String, tokio::task::JoinHandle<()>, watch::Sender<()>)> {
    let (shutdown, stopped) = watch::channel(());
    let app = App {
        store: Arc::new(Mutex::new(store)),
        repository_lookups: Arc::new(Semaphore::new(1)),
        stopped: Stopped(stopped),
        wake: watch::channel(()).0,
        delivery: watch::channel(Delivery::Ready).0,
    };
    let router = routes()
        .merge(super::super::qualified_transition::routes())
        .route("/v1/activity", get(super::super::activity::subscribe_actor))
        .with_state(app.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Ok((app, url, server, shutdown))
}

struct Feed {
    reply: Response,
    pending: Vec<u8>,
}

impl Feed {
    fn new(reply: Response) -> Self {
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(reply.headers()[CONTENT_TYPE], "text/event-stream");
        Self {
            reply,
            pending: Vec::new(),
        }
    }

    async fn next_raw(&mut self) -> anyhow::Result<Option<String>> {
        loop {
            if let Some(end) = self.pending.windows(2).position(|b| b == b"\n\n") {
                let bytes: Vec<u8> = self.pending.drain(..end + 2).collect();
                return Ok(Some(String::from_utf8(bytes)?));
            }
            let Some(chunk) = self.reply.chunk().await? else {
                assert!(self.pending.is_empty());
                return Ok(None);
            };
            self.pending.extend_from_slice(&chunk);
        }
    }

    async fn next(&mut self) -> anyhow::Result<Option<(String, Value)>> {
        let Some(frame) = self.next_raw().await? else {
            return Ok(None);
        };
        let mut lines = frame.lines();
        let id = lines.next().and_then(|line| line.strip_prefix("id: "));
        let data = lines.next().and_then(|line| line.strip_prefix("data: "));
        if let (Some(id), Some(data)) = (id, data) {
            assert_eq!(id.len(), QUALIFIED_RESUME_TOKEN_LEN);
            assert_eq!(lines.next(), Some(""));
            return Ok(Some((id.to_owned(), serde_json::from_str(data)?)));
        }
        anyhow::bail!("unexpected qualified frame");
    }

    async fn frame(&mut self) -> anyhow::Result<(String, Value)> {
        tokio::time::timeout(Duration::from_secs(5), self.next())
            .await??
            .ok_or_else(|| anyhow::anyhow!("closed qualified feed"))
    }
}

async fn edit(app: &App, project: &'static str, issue: Uuid) {
    assert!(
        app.db(move |db| {
            db.edit_issue_in_project(
                project,
                issue,
                Ok(crate::issue_edit::EditIssue {
                    base_version: Some(1),
                    task: Some("route changed".into()),
                    description: None,
                }),
            )
        })
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn qualified_loopback_snapshot_resume_scope_and_restore() -> anyhow::Result<()> {
    let scratch = tempfile::tempdir()?;
    let source = scratch.path().join("source");
    let (ops, peer) = seed(&source)?;
    let reference = crate::store::schema_reference()?;
    let bundle = scratch.path().join("bundle");
    backup::backup(&source, &bundle, &reference)?;
    let restored = scratch.path().join("restored");
    let restore_id = backup::restore(&bundle, &restored, &reference)?
        .restore
        .unwrap()
        .restore_id;

    let (app, url, server, _shutdown) = start(open(&source)?).await?;
    let client = Client::builder().no_proxy().build()?;
    let get = |project: &str| {
        client
            .get(format!("{url}/v1/projects/{project}/activity"))
            .bearer_auth(INTEGRATION)
    };
    let mut source_feed = Feed::new(get("ops").send().await?);
    let (initial, snapshot) = source_feed.frame().await?;
    assert_eq!(snapshot["type"], "snapshot");
    let issues = snapshot["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 130);
    assert_eq!(issues[0]["issue_id"], ops.to_string());
    assert!(issues.iter().all(|row| row["issue_id"] != peer.to_string()));
    assert_eq!(snapshot.as_object().unwrap().len(), 2);
    assert!(issues.iter().all(|issue| issue.get("title").is_none()));

    // Escaping the quotes in otherwise legal titles exceeds the frame limit.
    // The one-shot response retains every routed row, then closes.
    let titled =
        |project: &str| get(project).header(shunt_api::routed::QUEUE_TITLES_HEADER, "true");
    let mut oversized = Feed::new(titled("ops").send().await?);
    assert_eq!(oversized.frame().await?.1, snapshot);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), oversized.next())
            .await??
            .is_none()
    );

    let mut small = Feed::new(titled("peer").send().await?);
    let (_, snapshot) = small.frame().await?;
    assert_eq!(snapshot["issues"][0]["issue_id"], peer.to_string());
    assert_eq!(snapshot["issues"][0]["title"], "qualified activity fixture");
    assert!(
        tokio::time::timeout(Duration::from_secs(5), small.next())
            .await??
            .is_none()
    );

    let mut legacy = Feed::new(
        client
            .get(format!("{url}/v1/activity?snapshot=true"))
            .bearer_auth(INTEGRATION)
            .send()
            .await?,
    );
    let legacy_frame = tokio::time::timeout(Duration::from_secs(5), legacy.next_raw())
        .await??
        .unwrap();
    let legacy_data = legacy_frame
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    let legacy_data: Value = serde_json::from_str(legacy_data)?;
    assert!(legacy_data["high_water"].is_number());
    assert_eq!(legacy_data["issues"].as_array().unwrap().len(), 1);
    drop(legacy);

    drop(source_feed);
    let mut resumed = Feed::new(get("ops").header("last-event-id", &initial).send().await?);
    edit(&app, "peer", peer).await;
    assert!(
        tokio::time::timeout(IDLE_POLL * 3, resumed.next())
            .await
            .is_err()
    );
    edit(&app, "ops", ops).await;
    let (after, page) = resumed.frame().await?;
    assert_ne!(after, initial);
    assert_eq!(
        page,
        json!({"type":"page","more":false,"events":[{
            "issue_id":ops,"membership":"exited","workflow_revision":shunt::workflow::WORKFLOW_REVISION,
            "workflow_state":shunt::workflow::WorkflowStateId::IMPLEMENT.as_str(),"issue_version":2
        }]})
    );
    assert!(
        tokio::time::timeout(IDLE_POLL * 2, resumed.next())
            .await
            .is_err()
    );

    for (project, token, expected) in [
        ("peer", initial.as_str(), StatusCode::UNPROCESSABLE_ENTITY),
        ("ops", "truncated", StatusCode::UNPROCESSABLE_ENTITY),
        (
            "ops",
            &"x".repeat(QUALIFIED_RESUME_TOKEN_LEN + 1),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "default",
            initial.as_str(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            get(project)
                .header("last-event-id", token)
                .send()
                .await?
                .status(),
            expected
        );
    }
    let mut forged = initial.clone().into_bytes();
    forged[26] = if forged[26] == b'A' { b'B' } else { b'A' };
    assert_eq!(
        get("ops")
            .header("last-event-id", forged)
            .send()
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        client
            .get(format!("{url}/v1/projects/ops/activity"))
            .bearer_auth(OWNER)
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(get("overflow").send().await?.status(), StatusCode::CONFLICT);
    assert_eq!(
        get("ops").query(&[("after", "0")]).send().await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    drop(resumed);
    let mut resumed = Feed::new(get("ops").header("last-event-id", &after).send().await?);
    assert!(
        tokio::time::timeout(IDLE_POLL * 2, resumed.next())
            .await
            .is_err()
    );

    assert!(
        app.db(|db| db.fixture_set_external_project_grant(OWNER, 1, GrantRequest::Selected(&[])))
            .await
            .is_ok()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(3), resumed.next())
            .await??
            .is_none()
    );
    assert_eq!(
        get("ops")
            .header("last-event-id", &after)
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(
        app.db(|db| db.fixture_set_external_project_grant(OWNER, 2, GrantRequest::All))
            .await
            .is_ok()
    );
    assert_eq!(
        get("ops")
            .header("last-event-id", &after)
            .send()
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let mut feeds = Vec::new();
    for _ in 0..STREAM_LIMIT {
        let mut feed = Feed::new(get("ops").send().await?);
        let rows = feed.frame().await?.1["issues"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 129);
        assert!(rows.iter().all(|row| row["issue_id"] != ops.to_string()));
        feeds.push(feed);
    }
    assert_eq!(
        get("ops").send().await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(feeds);
    server.abort();

    let (app, restored_url, restored_server, _restored_shutdown) =
        start(open(&restored.join("shunt.sqlite"))?).await?;
    let restore_get = || {
        client
            .get(format!("{restored_url}/v1/projects/ops/activity"))
            .bearer_auth(INTEGRATION)
            .header("last-event-id", &initial)
    };
    assert_eq!(restore_get().send().await?.status(), StatusCode::FORBIDDEN);
    assert!(
        app.db(move |db| db.activate_restored(OWNER, restore_id, true))
            .await
            .is_ok()
    );
    let fresh = app
        .db(|db| db.fixture_register_integration(OWNER))
        .await
        .ok()
        .expect("register new credential after restore");
    assert!(
        app.db(|db| db.fixture_set_external_project_grant(OWNER, 2, GrantRequest::All))
            .await
            .is_ok()
    );
    assert_eq!(
        client
            .get(format!("{restored_url}/v1/projects/ops/activity"))
            .bearer_auth(&fresh)
            .header("last-event-id", &initial)
            .send()
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    restored_server.abort();
    Ok(())
}

#[tokio::test]
async fn qualified_transition_uses_current_grant_and_records_exact_audit() -> anyhow::Result<()> {
    use crate::artifacts::{CheckUpload, Upload};
    use ring::digest::{SHA256, digest};
    use shunt::{
        workflow::{WORKFLOW_REVISION, WorkflowStateId},
        workflow_graph::{ArtifactKind, ArtifactRequirement},
    };

    let scratch = tempfile::tempdir()?;
    let source = scratch.path().join("transition-source");
    let mut store = open(&source)?;
    for project in ["ops", "outside"] {
        store.owner_create_project(
            OWNER,
            CreateProject {
                id: project.into(),
                name: project.into(),
                workflow_id: WORKFLOW,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
    }
    let mut definition = store.owner_workflow(OWNER, WORKFLOW, None)?;
    definition
        .transitions
        .iter_mut()
        .find(|edge| edge.action == "complete")
        .unwrap()
        .requirements
        .push(ArtifactRequirement {
            name: "proof".into(),
            kind: Some(ArtifactKind::File),
            content_type_prefix: None,
        });
    let mut definition = store.edit_workflow(OWNER, WORKFLOW, &serde_json::to_vec(&definition)?)?;
    let observed_revision = definition.revision;
    let issue = |store: &mut Store, project, task: &str| -> anyhow::Result<Uuid> {
        Ok(store
            .create_in_project(
                project,
                CreateIssue {
                    workflow_id: None,
                    title: task.into(),
                    description: None,
                    request_id: Uuid::new_v4(),

                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    parent: None,
                    duplicate_of: None,
                },
            )?
            .issue_id)
    };
    let first = issue(&mut store, "ops", "qualified transition fixture")?;
    let next = issue(&mut store, "ops", "qualified transition fixture")?;
    let outside = issue(&mut store, "outside", "qualified transition fixture")?;
    let local = issue(&mut store, "default", "qualified transition fixture")?;
    let unrouted = issue(&mut store, "ops", "no route")?;
    let mut publish = |base_version, bytes: &'static [u8]| -> anyhow::Result<_> {
        let upload = Upload {
            name: "proof".into(),
            request_id: Uuid::new_v4(),
            base_version,
            sha256: hex::encode(digest(&SHA256, bytes)),
            kind: shunt::workflow_graph::ArtifactKind::File,
            content_type: None,
            project: None,
        };
        Ok(store.publish_artifact_in_scope(
            OWNER,
            Some("ops"),
            first,
            upload.check(bytes.into())?,
        )?)
    };
    let stale_proof = publish(1, b"original")?;
    let proof = publish(stale_proof.issue_version, b"replacement")?;
    assert_ne!(stale_proof.version_id, proof.version_id);
    let first_version = proof.issue_version;
    let completed_version = first_version + 1;
    store.fixture_set_external_project_grant(OWNER, 0, GrantRequest::Selected(&["ops".into()]))?;
    store.install_destination(OWNER, ReplacePolicy {
        base_revision: 1,
        source: "package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"tracer\"} if input.issue.task != \"no route\"".into(),
    })?;
    let (app, url, server, _shutdown) = start(store).await?;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let post = |url: &str, project, id: &str, key: &str, body: Value| {
        client
            .post(format!(
                "{url}/v1/integration/projects/{project}/issues/{id}/transition/complete"
            ))
            .bearer_auth(key)
            .json(&body)
    };
    let ready =
        |base_version| json!({"base_version":base_version,"workflow_revision":observed_revision});
    let refresh = |app: App| async move {
        tokio::time::timeout(
            Duration::from_secs(5),
            app.dispatch_ready(&mut app.wake.subscribe()),
        )
        .await?
        .map_err(|e| anyhow::anyhow!("fixture request failed with {}", e.into_response().status()))
    };
    refresh(app.clone()).await?;
    let current = |app: App, id, project: &'static str| async move {
        app.db(move |db| db.show_in_project(project, id))
            .await
            .map_err(|e| {
                anyhow::anyhow!("fixture request failed with {}", e.into_response().status())
            })
    };
    let before = current(app.clone(), first, "ops").await?;
    for (project, id, key, body, expected) in [
        ("ops", first, OWNER, ready(1), 403),
        ("ops", first, "sk-she-unconfigured", ready(1), 403),
        ("outside", outside, INTEGRATION, ready(1), 403),
        ("outside", Uuid::new_v4(), INTEGRATION, ready(1), 403),
        ("default", local, INTEGRATION, ready(1), 403),
        ("ops", first, INTEGRATION, ready(first_version - 1), 409),
        (
            "ops",
            first,
            INTEGRATION,
            json!({"base_version":first_version,"workflow_revision":observed_revision+1}),
            409,
        ),
        (
            "ops",
            first,
            INTEGRATION,
            json!({"base_version":first_version,"workflow_revision":observed_revision,"evidence_versions":[stale_proof.version_id]}),
            409,
        ),
    ] {
        let reply = post(&url, project, &id.to_string(), key, body.clone())
            .send()
            .await?;
        assert_eq!(reply.status(), expected);
        if body.get("evidence_versions").is_some() {
            assert!(reply.json::<Value>().await?["artifact_gates"].is_array());
        }
        assert_eq!(current(app.clone(), first, "ops").await?, before);
    }
    let hidden = current(app.clone(), unrouted, "ops").await?;
    let foreign = current(app.clone(), outside, "outside").await?;
    let unrouted_number = hidden["number"].as_i64().expect("issue number").to_string();
    let denied_by_uuid = [
        Uuid::new_v4().to_string(),
        outside.to_string(),
        unrouted.to_string(),
    ];
    let mut opaque = None;
    for id in denied_by_uuid
        .iter()
        .map(String::as_str)
        .chain([unrouted_number.as_str(), "9999"])
    {
        for body in [ready(1), json!({"base_version":99,"workflow_revision":99})] {
            let reply = post(&url, "ops", id, INTEGRATION, body).send().await?;
            assert_eq!(reply.status(), 403);
            let body = reply.text().await?;
            assert_eq!(body.as_str(), opaque.get_or_insert_with(|| body.clone()));
        }
    }
    // Stale observations remain actionable only when the current route permits the actor.
    let first_number = before["number"].as_i64().expect("issue number").to_string();
    let stale = post(
        &url,
        "ops",
        &first_number,
        INTEGRATION,
        ready(first_version - 1),
    )
    .send()
    .await?;
    assert_eq!(stale.status(), 409);
    assert!(stale.text().await?.contains("stale base_version"));
    assert_eq!(current(app.clone(), first, "ops").await?, before);
    assert_eq!(current(app.clone(), unrouted, "ops").await?, hidden);
    assert_eq!(current(app.clone(), outside, "outside").await?, foreign);
    let mut feed = Feed::new(
        client
            .get(format!("{url}/v1/projects/ops/activity"))
            .bearer_auth(INTEGRATION)
            .send()
            .await?,
    );
    let (_, snapshot) = feed.frame().await?;
    assert_eq!(snapshot["issues"].as_array().unwrap().len(), 2);
    let updated: Value = post(
        &url,
        "ops",
        &first.to_string(),
        INTEGRATION,
        json!({
            "base_version":first_version,"workflow_revision":observed_revision,
            "evidence_versions":[proof.version_id],
        }),
    )
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
    assert_eq!(updated["workflow_state"], WorkflowStateId::DONE.as_str());
    assert_eq!(updated["version"], completed_version);
    let pin = current(app.clone(), first, "ops").await?["transition_evidence"].clone();
    assert_eq!(pin["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(pin["artifacts"][0]["version_id"], json!(proof.version_id));
    let (_, page) = feed.frame().await?;
    assert_eq!(
        page["events"],
        json!([{
            "issue_id":first,"membership":"exited","workflow_revision":observed_revision,
            "workflow_state":WorkflowStateId::IMPLEMENT,"issue_version":completed_version,
        }])
    );
    drop(feed);

    edit(&app, "ops", next).await;
    let old_route = app
        .db(|db| db.next_destination("ops"))
        .await
        .map_err(|e| anyhow::anyhow!("fixture request failed with {}", e.into_response().status()))?
        .expect("pending old-generation route")
        .evaluate()
        .expect("valid old-generation policy");
    let untouched = current(app.clone(), next, "ops").await?;
    assert!(
        app.db(|db| db.fixture_set_external_project_grant(OWNER, 1, GrantRequest::Selected(&[])))
            .await
            .is_ok()
    );
    assert_eq!(
        post(&url, "ops", &next.to_string(), INTEGRATION, ready(2))
            .send()
            .await?
            .status(),
        403
    );
    assert!(
        app.db(|db| db.fixture_set_external_project_grant(OWNER, 2, GrantRequest::All))
            .await
            .is_ok()
    );
    assert_eq!(
        post(&url, "ops", &next.to_string(), INTEGRATION, ready(2))
            .send()
            .await?
            .status(),
        403
    );
    assert_eq!(
        current(app.clone(), next, "ops").await?["version"],
        untouched["version"]
    );
    assert!(
        app.db(move |db| db.publish_destination("ops", old_route))
            .await
            .is_ok()
    );
    // A policy result is independent of credentials. After publication the
    // new grant can act on the current route, but still needs current proof.
    let missing_proof = post(&url, "ops", &next.to_string(), INTEGRATION, ready(2))
        .send()
        .await?;
    assert_eq!(missing_proof.status(), 409);
    assert!(missing_proof.json::<Value>().await?["artifact_gates"].is_array());
    assert_eq!(
        current(app.clone(), next, "ops").await?["version"],
        untouched["version"]
    );
    refresh(app.clone()).await?;

    definition.description = Some("Later revision for offline history checks".into());
    let bytes = serde_json::to_vec(&definition)?;
    let later_revision = app
        .db(move |db| db.edit_workflow(OWNER, WORKFLOW, &bytes))
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "fixture workflow edit failed with {}",
                e.into_response().status()
            )
        })?
        .revision;
    assert_ne!(later_revision, observed_revision);

    server.abort();
    let _ = server.await;
    drop(app);

    let connection = rusqlite::Connection::open(&source)?;
    let (generation, key_recorded, row_matches, writes): (i64, bool, bool, i64) = connection
        .query_row(
            "SELECT g.generation,g.key_audit_id IS NOT NULL,
                a.route_project_id='ops' AND a.actor='external:tracer' AND a.issue_id=?1
                    AND a.issue_version=?3 AND a.workflow_revision=?2 AND a.action='complete',
                (SELECT count(*) FROM activity WHERE kind='issue_transitioned')
         FROM activity a JOIN external_project_grants g ON g.grant_id=a.route_grant_id
         WHERE a.kind='issue_transitioned'",
            rusqlite::params![first.to_string(), observed_revision, completed_version],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
    assert_eq!(
        (generation, key_recorded, row_matches, writes),
        (1, true, true, 1)
    );
    drop(connection);

    let reference = crate::store::schema_reference()?;
    let bundle = scratch.path().join("transition-bundle");
    backup::backup(&source, &bundle, &reference)?;
    backup::verify(&bundle, &reference)?;
    let restored = scratch.path().join("transition-restored");
    backup::restore(&bundle, &restored, &reference)?;
    let (restored_app, restored_url, restored_server, _shutdown) =
        start(open(&restored.join("shunt.sqlite"))?).await?;
    assert_eq!(
        post(
            &restored_url,
            "ops",
            &next.to_string(),
            INTEGRATION,
            ready(2)
        )
        .send()
        .await?
        .status(),
        403
    );
    assert_eq!(
        current(restored_app.clone(), next, "ops").await?["version"],
        2
    );
    assert_eq!(
        current(restored_app, first, "ops").await?["transition_evidence"],
        pin
    );
    restored_server.abort();
    let _ = restored_server.await;

    let corrupted = scratch.path().join("transition-corrupt");
    std::fs::copy(&source, &corrupted)?;
    rusqlite::Connection::open(&corrupted)?.execute(
        "UPDATE activity SET route_actor=NULL,route_project_id=NULL,route_grant_id=NULL
         WHERE kind='issue_transitioned'",
        [],
    )?;
    let unpublished = scratch.path().join("invalid-transition-bundle");
    let rejection = backup::backup(&corrupted, &unpublished, &reference).unwrap_err();
    assert!(format!("{rejection:#}").contains("invalid qualified actor transition attribution"));
    assert!(!unpublished.exists());

    let image = bundle.join("shunt.sqlite");
    assert_eq!(
        rusqlite::Connection::open(&image)?.execute(
            "UPDATE activity SET definition_revision=?1 WHERE sequence=(
                SELECT sequence-1 FROM activity WHERE kind='issue_transitioned' AND issue_id=?2)",
            rusqlite::params![later_revision, first.to_string()],
        )?,
        1
    );
    let manifest = bundle.join("manifest.json");
    let mut metadata: Value = serde_json::from_slice(&std::fs::read(&manifest)?)?;
    let changed = std::fs::read(&image)?;
    metadata["bytes"] = json!(changed.len());
    metadata["sha256"] = json!(hex::encode(digest(&SHA256, &changed)));
    std::fs::write(manifest, serde_json::to_vec(&metadata)?)?;
    let unpublished = scratch.path().join("invalid-transition-restore");
    for rejection in [
        backup::verify(&bundle, &reference).unwrap_err(),
        backup::restore(&bundle, &unpublished, &reference).unwrap_err(),
    ] {
        assert!(
            format!("{rejection:#}").contains("invalid qualified actor transition attribution")
        );
    }
    assert!(!unpublished.exists());
    Ok(())
}

#[test]
fn qualified_frame_rejects_before_returning_oversized_data() {
    let token = "x".repeat(QUALIFIED_RESUME_TOKEN_LEN);
    let snapshot = || Frame::Snapshot { issues: Vec::new() };
    let exact =
        serde_json::to_string(&snapshot()).unwrap().len() + token.len() + "id: \ndata: \n\n".len();
    assert!(frame(snapshot(), &token, exact).is_ok());
    assert!(matches!(
        frame(snapshot(), &token, exact - 1),
        Err(ApiError::Domain(Error::Conflict(_)))
    ));
}

#[test]
fn qualified_watch_closes_quietly_only_after_confirmed_loss_of_authority() {
    assert_eq!(stream_read(Ok(3)).unwrap(), Some(3));
    for known in [Error::Unauthorized, Error::Missing] {
        assert_eq!(
            stream_read::<()>(Err(ApiError::Domain(known))).unwrap(),
            None
        );
    }
    for unexpected in [
        ApiError::Domain(Error::Database(rusqlite::Error::InvalidQuery)),
        ApiError::Domain(Error::InvalidActivity),
        ApiError::Domain(Error::Invalid("invalid qualified actor resume token")),
        ApiError::Internal,
    ] {
        assert_eq!(
            stream_read::<()>(Err(unexpected)).unwrap_err().to_string(),
            "qualified activity stream interrupted"
        );
    }
}
