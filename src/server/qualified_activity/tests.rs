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
        Err("no runner in this fixture".into()),
        String::new(),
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
                    task: "qualified activity fixture".into(),
                    request_id: Uuid::new_v4(),
                    workflow_revision: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?;
            if n == 0 {
                first_issues.push(issue.issue_id);
            }
        }
    }
    let grant = store
        .set_external_project_grant(OWNER, 0, GrantRequest::All)?
        .unwrap();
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
                h.revision,p.revision,i.id,'external_actor','tracer',
                CASE WHEN i.project_id='default' THEN NULL ELSE ? END
         FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p",
        [grant.grant_id.to_string()],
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
                    base_version: 1,
                    task: "route changed".into(),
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
        ("default", initial.as_str(), StatusCode::FORBIDDEN),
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
        app.db(|db| db.set_external_project_grant(OWNER, 1, GrantRequest::Selected(&[])))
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
        app.db(|db| db.set_external_project_grant(OWNER, 2, GrantRequest::All))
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
        assert!(
            feed.frame().await?.1["issues"]
                .as_array()
                .unwrap()
                .is_empty()
        );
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
    assert!(
        app.db(|db| db.set_external_project_grant(OWNER, 2, GrantRequest::All))
            .await
            .is_ok()
    );
    assert_eq!(
        restore_get().send().await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    restored_server.abort();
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
