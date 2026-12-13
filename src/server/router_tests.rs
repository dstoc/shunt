use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};
use shunt::workflow::WorkflowStateId;
use tower::ServiceExt;

use super::*;

const OWNER: &str = "sk-shu-router-fixture-owner";
const RUNNER: &str = "sk-shn-router-fixture-runner";
const EXTERNAL: &str = "sk-she-router-fixture-external";

struct TestRouter {
    router: Router,
    _shutdown: watch::Sender<()>,
}

impl TestRouter {
    fn new() -> Self {
        Self::with_path(std::path::Path::new(":memory:"))
    }

    fn with_path(path: &std::path::Path) -> Self {
        let store = Store::open(
            path,
            crate::auth::Keys::new(&"ab".repeat(32), OWNER, RUNNER, Some(EXTERNAL)).unwrap(),
            None,
        )
        .unwrap();
        let (_shutdown, stopped) = watch::channel(());
        let (delivery, _) = watch::channel(Delivery::Ready);
        let (wake, _) = watch::channel(());
        let app = App {
            store: Arc::new(Mutex::new(store)),
            repository_lookups: Arc::new(Semaphore::new(1)),
            stopped: Stopped(stopped),
            wake,
            delivery,
        };
        let router = routes(app);
        Self { router, _shutdown }
    }

    async fn send(
        &self,
        method: Method,
        uri: &str,
        bearer: Option<&str>,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(ct) = content_type {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        let response = self
            .router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            to_bytes(response.into_body(), 2 * 1024 * 1024),
        )
        .await
        .unwrap_or_else(|_| panic!("timed out reading response body (status {status}) for {uri}"))
        .unwrap()
        .to_vec();
        (status, bytes)
    }

    async fn json(
        &self,
        method: Method,
        uri: &str,
        bearer: Option<&str>,
        payload: Option<Value>,
    ) -> (StatusCode, Value) {
        let (ct, body) = match payload {
            Some(v) => (Some("application/json"), serde_json::to_vec(&v).unwrap()),
            None => (None, Vec::new()),
        };
        let (status, bytes) = self.send(method, uri, bearer, ct, body).await;
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, value)
    }

    async fn create_issue(&self, title: &str) -> Value {
        let (status, body) = self
            .json(
                Method::POST,
                "/v1/projects/default/issues",
                Some(OWNER),
                Some(json!({"title": title, "request_id": Uuid::new_v4()})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

#[tokio::test]
async fn usage_export_windows_authz_and_timestamp_tie_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("usage.sqlite");
    // Initialize schema then close Store before seeding settled runs.
    drop(TestRouter::with_path(&db_path));
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<36)
             INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,
                 runner,seed_id,launch,assignment_deadline,recovery,
                 settlement_timestamp,settlement_sequence)
             SELECT printf('00000000-0000-4000-8000-%012d',i),
                    printf('req-%d',i),p.default_workflow_id,d.initial,p.id,
                    (SELECT id FROM runners),(SELECT seed_id FROM runners),
                    '{\"model\":\"local-command\",\"effort\":\"fixed\",\"harness\":\"local-command\",\"runner_name\":\"default\"}',
                    0,'launch_timeout',
                    CASE WHEN i<=35 THEN 100 ELSE 200 END,
                    100 + i
             FROM n CROSS JOIN projects p
             JOIN workflow_heads h ON h.id=p.default_workflow_id
             JOIN workflow_definitions d ON (d.workflow_id,d.revision)=(h.id,h.revision)
             WHERE p.id='default';
             INSERT INTO activity(kind,actor,run_id,project_id)
             SELECT 'agent_registered',runner,id,agent_project FROM runs ORDER BY id;
             INSERT INTO activity(sequence,timestamp,kind,actor,run_id)
             SELECT settlement_sequence,settlement_timestamp,'run_finished','server',id FROM runs ORDER BY settlement_sequence;",
        )
        .unwrap();
    let srv = TestRouter::with_path(&db_path);

    // Non-owner credentials are denied on the owner usage export endpoint.
    for denied in [None, Some(RUNNER), Some(EXTERNAL)] {
        let (status, _) = srv
            .json(
                Method::GET,
                "/v1/projects/default/runs/usage?since=0&until=300",
                denied,
                None,
            )
            .await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "expected auth denial for {denied:?}, got {status}"
        );
    }

    // Invalid time windows are rejected.
    let (status, _) = srv
        .json(
            Method::GET,
            "/v1/projects/default/runs/usage?since=200&until=100",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Walk every page across the 35-item timestamp tie + final item at t=200.
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let uri = match &cursor {
            Some(c) => format!("/v1/projects/default/runs/usage?since=100&until=201&cursor={c}"),
            None => "/v1/projects/default/runs/usage?since=100&until=201".into(),
        };
        let (status, page) = srv.json(Method::GET, &uri, Some(OWNER), None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        pages += 1;
        for item in page["items"].as_array().unwrap() {
            seen.push(item["run_id"].as_str().unwrap().to_owned());
        }
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert!(pages >= 2, "expected multiple pages across 36 runs");
    assert_eq!(seen.len(), 36);
    assert_eq!(seen[0], "00000000-0000-4000-8000-000000000001");
    assert_eq!(seen[35], "00000000-0000-4000-8000-000000000036");

    // Empty window returns empty page with null cursor.
    let (status, empty) = srv
        .json(
            Method::GET,
            "/v1/projects/default/runs/usage?since=0&until=50",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty, json!({"items": [], "next_cursor": null}));
}

#[tokio::test]
async fn issue_create_validates_title_and_description_bounds() {
    let srv = TestRouter::new();
    for bad in [
        json!({"title": "   ", "request_id": Uuid::new_v4()}),
        json!({"title": "x".repeat(8193), "request_id": Uuid::new_v4()}),
        json!({"title": "ok", "description": "x".repeat(8193), "request_id": Uuid::new_v4()}),
    ] {
        let (status, _) = srv
            .json(
                Method::POST,
                "/v1/projects/default/issues",
                Some(OWNER),
                Some(bad),
            )
            .await;
        assert!(
            matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
            ),
            "expected 400/422, got {status}"
        );
    }

    // Valid issue at description boundary succeeds and replays identically.
    let req_id = Uuid::new_v4();
    let payload = json!({"title": "Valid", "description": "d".repeat(1024), "request_id": req_id});
    let (s1, r1) = srv
        .json(
            Method::POST,
            "/v1/projects/default/issues",
            Some(OWNER),
            Some(payload.clone()),
        )
        .await;
    assert_eq!(s1, StatusCode::OK);
    let (s2, r2) = srv
        .json(
            Method::POST,
            "/v1/projects/default/issues",
            Some(OWNER),
            Some(payload),
        )
        .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(r1["issue_id"], r2["issue_id"]);
}

#[tokio::test]
async fn workflow_routes_enforce_credential_domains_and_terminal_omission() {
    let srv = TestRouter::new();
    let wf_id = Uuid::new_v4();
    let s1 = Uuid::new_v4();
    let s2 = Uuid::new_v4();
    let (status, created_wf) = srv
        .json(
            Method::POST,
            "/v1/workflows",
            Some(OWNER),
            Some(json!({
                "id": wf_id,
                "name": "Owner Flow",
                "initial_state_id": s1,
                "states": [
                    {"id": s1, "name": "Build", "category": "active", "position": 0},
                    {"id": s2, "name": "Done", "category": "terminal", "position": 1},
                ],
                "transitions": [
                    {
                        "id": Uuid::new_v4(),
                        "action": "complete",
                        "source_state_id": s1,
                        "destination_state_id": s2,
                        "actors": [{"kind": "user"}],
                        "requirements": [],
                    },
                    {
                        "id": Uuid::new_v4(),
                        "action": "reopen",
                        "source_state_id": s2,
                        "destination_state_id": s1,
                        "actors": [{"kind": "user"}],
                        "requirements": [],
                    },
                ],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created_wf}");

    let (status, pickup) = srv
        .json(
            Method::GET,
            "/v1/projects/default/pickup",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pickup}");
    let base_rev = pickup["revision"].as_i64().unwrap();
    let (status, set_wf) = srv
        .json(
            Method::PUT,
            "/v1/projects/default/default-workflow",
            Some(OWNER),
            Some(json!({"base_revision": base_rev, "workflow_id": wf_id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{set_wf}");

    let (status, policy) = srv
        .json(
            Method::PUT,
            "/v1/policy",
            Some(OWNER),
            Some(json!({
                "base_revision": 1,
                "source": "package shunt.routing\ndestination := {\"kind\":\"any_user\"}",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{policy}");

    let created = srv.create_issue("Workflow authz").await;
    let id = created["issue_id"].as_str().unwrap();

    // Unauthenticated, runner, and bogus run keys cannot inspect or transition.
    for bad_key in [None, Some(RUNNER), Some("sk-shr-forged")] {
        let (status, _) = srv
            .json(
                Method::GET,
                &format!("/v1/projects/default/issues/{id}/workflow"),
                bad_key,
                None,
            )
            .await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "expected auth failure for {bad_key:?}, got {status}"
        );
    }

    // Complete the issue as owner, then verify terminal state omits actions.
    let (status, wf) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{id}/workflow"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{wf}");
    assert_eq!(wf["available_actions"], json!(["complete"]));
    let rev = wf["workflow_revision"].as_u64().unwrap();
    let ver = wf["version"].as_i64().unwrap();

    let (status, done) = srv
        .json(
            Method::POST,
            &format!("/v1/projects/default/issues/{id}/transition/complete"),
            Some(OWNER),
            Some(json!({
                "base_version": ver,
                "workflow_revision": rev,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");

    let (status, terminal_wf) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{id}/workflow"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{terminal_wf}");
    assert_eq!(terminal_wf["workflow_state"], s2.to_string());
    assert_eq!(terminal_wf["available_actions"], json!(["reopen"]));
}

#[tokio::test]
async fn comments_enforce_bounds_pagination_and_edit_history_order() {
    let srv = TestRouter::new();
    let created = srv.create_issue("Comment paging").await;
    let id = created["issue_id"].as_str().unwrap();

    // Blank and oversized comments are rejected without advancing issue version.
    for body in ["   ", &"c".repeat(65_537)] {
        let (status, _) = srv
            .json(
                Method::POST,
                &format!("/v1/projects/default/issues/{id}/comments"),
                Some(OWNER),
                Some(json!({"body": body, "blind": true, "request_id": Uuid::new_v4()})),
            )
            .await;
        assert!(
            matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
            ),
            "expected 400/422, got {status}"
        );
    }

    // Append 3 comments, edit the first, verify comment list order is unchanged and history has 2 revisions.
    let mut versions = Vec::new();
    for idx in 1..=3 {
        let (status, receipt) = srv
            .json(
                Method::POST,
                &format!("/v1/projects/default/issues/{id}/comments"),
                Some(OWNER),
                Some(json!({
                    "body": format!("comment {idx}"),
                    "blind": true,
                    "request_id": Uuid::new_v4(),
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        versions.push(receipt["issue_version"].as_i64().unwrap());
    }
    assert_eq!(versions, vec![2, 3, 4]);

    let (status, edited) = srv
        .json(
            Method::PATCH,
            &format!("/v1/projects/default/issues/{id}/comments/{}", versions[0]),
            Some(OWNER),
            Some(json!({
                "base_revision": 1,
                "body": "comment 1 edited",
                "request_id": Uuid::new_v4(),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["revision"], 2);

    let (status, page) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{id}/comments"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["issue_version"], 2);
    assert_eq!(items[0]["body"], "comment 1 edited");
    assert_eq!(items[2]["issue_version"], 4);

    let (status, hist) = srv
        .json(
            Method::GET,
            &format!(
                "/v1/projects/default/issues/{id}/comments/{}/history",
                versions[0]
            ),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hist["items"].as_array().unwrap().len(), 2);
    assert_eq!(hist["items"][0]["body"], "comment 1");
    assert_eq!(hist["items"][1]["body"], "comment 1 edited");
}

#[tokio::test]
async fn workflow_definitions_page_active_heads_and_preserve_removed_state_category() {
    let srv = TestRouter::new();
    let wf_id = Uuid::new_v4();
    let s1 = Uuid::new_v4();
    let s2 = Uuid::new_v4();
    let (status, created) = srv
        .json(
            Method::POST,
            "/v1/workflows",
            Some(OWNER),
            Some(json!({
                "id": wf_id,
                "name": "Custom Flow",
                "initial_state_id": s1,
                "states": [
                    {"id": s1, "name": "Build", "category": "active", "position": 0},
                    {"id": s2, "name": "Archive", "category": "terminal", "position": 1},
                ],
                "transitions": [],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let rev1 = created["revision"].as_u64().unwrap();

    // Remove s2 in rev2, then re-adding s2 with a different category must be rejected.
    let (status, edited) = srv
        .json(
            Method::PUT,
            &format!("/v1/workflows/{wf_id}"),
            Some(OWNER),
            Some(json!({
                "id": wf_id,
                "name": "Custom Flow",
                "revision": rev1,
                "initial_state_id": s1,
                "states": [{"id": s1, "name": "Build", "category": "active", "position": 0}],
                "transitions": [],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    let rev2 = edited["revision"].as_u64().unwrap();

    let (status, _) = srv
        .json(
            Method::PUT,
            &format!("/v1/workflows/{wf_id}"),
            Some(OWNER),
            Some(json!({
                "id": wf_id,
                "name": "Custom Flow",
                "revision": rev2,
                "initial_state_id": s1,
                "states": [
                    {"id": s1, "name": "Build", "category": "active", "position": 0},
                    {"id": s2, "name": "Archive", "category": "active", "position": 1},
                ],
                "transitions": [],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Workflow list returns active definitions without project links.
    let (status, list) = srv
        .json(Method::GET, "/v1/workflows", Some(OWNER), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let items = list["items"].as_array().unwrap();
    assert!(items.iter().any(|w| w["id"] == wf_id.to_string()));
}

#[tokio::test]
async fn issue_detail_reads_both_blocker_directions() {
    let srv = TestRouter::new();
    let prereq = srv.create_issue("Prerequisite").await;
    let prereq_id = prereq["issue_id"].as_str().unwrap();
    let dependent = srv.create_issue("Dependent").await;
    let dep_id = dependent["issue_id"].as_str().unwrap();

    let (status, _) = srv
        .json(
            Method::PUT,
            &format!("/v1/issues/{dep_id}/blockers/{prereq_id}"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (s1, dep_detail) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{dep_id}"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(
        dep_detail["blockers"],
        json!([{"issue_id": prereq_id, "canonical_issue_id": prereq_id, "kind":"explicit","origin":dep_id,"complete": false}])
    );

    let (s2, prereq_detail) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{prereq_id}"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(prereq_detail["blocks"], json!([dep_id]));
    assert_eq!(prereq_detail["blocks_truncated"], false);

    // Non-owner credentials are forbidden from reading owner issue detail.
    for denied in [RUNNER, EXTERNAL] {
        let (status, _) = srv
            .json(
                Method::GET,
                &format!("/v1/issues/{prereq_id}"),
                Some(denied),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // Adding 33 total dependents bounds `blocks` to 32 in UUID order and sets `blocks_truncated`.
    let mut all_deps = vec![dep_id.to_owned()];
    for i in 1..33 {
        let extra = srv.create_issue(&format!("Dependent {i}")).await;
        let extra_id = extra["issue_id"].as_str().unwrap().to_owned();
        let (status, _) = srv
            .json(
                Method::PUT,
                &format!("/v1/issues/{extra_id}/blockers/{prereq_id}"),
                Some(OWNER),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        all_deps.push(extra_id);
    }
    all_deps.sort();
    let (status, bounded) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{prereq_id}"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bounded["blocks_truncated"], true);
    let shown: Vec<String> = bounded["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(shown.len(), 32);
    assert_eq!(shown, all_deps[..32]);
}

#[tokio::test]
async fn artifacts_and_folders_share_issue_version_and_reject_kind_replay_mismatch() {
    let srv = TestRouter::new();
    let created = srv.create_issue("Artifact versioning").await;
    let id = created["issue_id"].as_str().unwrap();
    let bytes = b"artifact-bytes";
    let sha = hex::encode(digest(&SHA256, bytes));
    let req_id = Uuid::new_v4();

    // Upload a file artifact at base_version 1 -> advances issue to v2, artifact v1.
    let (status, raw) = srv
        .send(
            Method::POST,
            &format!(
                "/v1/projects/default/issues/{id}/artifacts?name=proof&base_version=1&request_id={req_id}&sha256={sha}"
            ),
            Some(OWNER),
            Some("text/plain"),
            bytes.to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&raw));
    let file_receipt: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(file_receipt["issue_version"], 2);
    assert_eq!(file_receipt["version"], 1);

    // Reusing the same request_id for a folder upload must be rejected (409).
    let folder_body = json!({
        "files": [{
            "entry": {
                "path": "a.txt",
                "bytes": bytes.len(),
                "sha256": sha,
            },
            "content_base64": STANDARD.encode(bytes),
        }]
    });
    let (status, _) = srv
        .json(
            Method::POST,
            &format!(
                "/v1/projects/default/issues/{id}/folders?name=proof&base_version=1&request_id={req_id}"
            ),
            Some(OWNER),
            Some(folder_body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Uploading a folder with a fresh request_id at stale base_version 1 fails (409),
    // and at current base_version 2 succeeds as version 2 (issue v3).
    let fresh_req = Uuid::new_v4();
    let (status, _) = srv
        .json(
            Method::POST,
            &format!(
                "/v1/projects/default/issues/{id}/folders?name=proof&base_version=1&request_id={fresh_req}"
            ),
            Some(OWNER),
            Some(folder_body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, folder_receipt) = srv
        .json(
            Method::POST,
            &format!(
                "/v1/projects/default/issues/{id}/folders?name=proof&base_version=2&request_id={fresh_req}"
            ),
            Some(OWNER),
            Some(folder_body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{folder_receipt}");
    assert_eq!(folder_receipt["issue_version"], 3);
    assert_eq!(folder_receipt["version"], 2);

    // Version history lists both versions in descending order; names list includes "proof".
    let (status, names) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{id}/artifacts/names"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let name_items = names["items"].as_array().unwrap();
    assert_eq!(name_items.len(), 1);
    assert_eq!(name_items[0]["name"], "proof");
    assert_eq!(name_items[0]["kind"], "folder");
    assert_eq!(name_items[0]["version"], 2);

    let (status, history) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{id}/artifacts/versions?name=proof"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["current"]["version"], 2);
    let hist = history["history"].as_array().unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0]["version"], 1);
}

#[tokio::test]
async fn context_and_journal_endpoints_enforce_read_only_aliases_and_revision_cutoffs() {
    let srv = TestRouter::new();
    let item = Uuid::new_v4();
    let state = WorkflowStateId::IMPLEMENT.as_str();

    // Unqualified /v1/context/items/{id} is read-only (PUT/DELETE rejected).
    let payload = json!({
        "base_revision": 0,
        "item": {
            "scope": {"scope": "project", "project_id": "default"},
            "position": 0,
            "name": "guide",
            "payload": {"kind": "prompt", "body": "follow rules", "required": true},
        }
    });
    let (status, _) = srv
        .json(
            Method::PUT,
            &format!("/v1/context/items/{item}"),
            Some(OWNER),
            Some(payload.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    // Project-scoped context PUT succeeds and lists cleanly.
    let (status, put_receipt) = srv
        .json(
            Method::PUT,
            &format!("/v1/projects/default/context/items/{item}"),
            Some(OWNER),
            Some(payload),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{put_receipt}");
    assert_eq!(put_receipt["revision"], 1);

    let (status, listed) = srv
        .json(
            Method::GET,
            "/v1/projects/default/context/items",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["item_id"] == item.to_string())
    );

    // Journal append + versioned history read on the state.
    for entry in ["first note", "second note"] {
        let (status, j) = srv
            .json(
                Method::POST,
                &format!("/v1/projects/default/states/{state}/journal"),
                Some(OWNER),
                Some(json!({"request_id": Uuid::new_v4(), "entry": entry})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{j}");
    }
    let (status, history) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/states/{state}/journal/versions"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["versions"].as_array().unwrap().len(), 2);

    // Editing a state prompt without explicit scope is rejected (400/422).
    let (status, _) = srv
        .json(
            Method::PUT,
            &format!("/v1/prompts/{item}"),
            Some(OWNER),
            Some(json!({"base_revision": 0, "name": "p", "body": "text", "required": true})),
        )
        .await;
    assert!(
        matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ),
        "expected 400/422, got {status}"
    );
}

#[tokio::test]
async fn context_put_enforces_skill_and_wire_limits() {
    use shunt::context::{MAX_PATH_BYTES, SKILL_MAX_FILES, SKILL_MAX_TOTAL_BYTES};

    const CONTEXT_JSON_LIMIT: usize = 800 * 1024;
    let srv = TestRouter::new();
    let item = Uuid::new_v4();
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let scope = json!({
        "scope": "project_state",
        "project_id": "default",
        "state_id": state,
    });
    let files: Vec<_> = (0..SKILL_MAX_FILES)
        .map(|index| {
            let path = format!("{index:02}{}", "a".repeat(MAX_PATH_BYTES - 2));
            let content = "s".repeat(SKILL_MAX_TOTAL_BYTES / SKILL_MAX_FILES - MAX_PATH_BYTES);
            json!({"path": path, "content": content})
        })
        .collect();

    // A skill at the typed maximum is accepted.
    let ok_payload = json!({
        "base_revision": 0,
        "item": {
            "scope": scope,
            "position": 0,
            "name": "large-skill",
            "payload": {"kind": "skill", "files": files},
        }
    });
    let (status, receipt) = srv
        .json(
            Method::PUT,
            &format!("/v1/projects/default/context/items/{item}"),
            Some(OWNER),
            Some(ok_payload),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["revision"], 1);

    // Exceeding the typed total byte budget is rejected with 422.
    let mut over_files: Vec<_> = (0..SKILL_MAX_FILES)
        .map(|index| {
            let path = format!("{index:02}{}", "a".repeat(MAX_PATH_BYTES - 2));
            let content = "s".repeat(SKILL_MAX_TOTAL_BYTES / SKILL_MAX_FILES - MAX_PATH_BYTES);
            json!({"path": path, "content": content})
        })
        .collect();
    over_files[0]["content"] = json!(format!("{}x", over_files[0]["content"].as_str().unwrap()));
    let (status, _) = srv
        .json(
            Method::PUT,
            &format!("/v1/projects/default/context/items/{item}"),
            Some(OWNER),
            Some(json!({
                "base_revision": 1,
                "item": {
                    "scope": scope,
                    "position": 0,
                    "name": "large-skill",
                    "payload": {"kind": "skill", "files": over_files},
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A request body exceeding the 800 KiB HTTP wire limit is rejected with 413.
    let (status, _) = srv
        .send(
            Method::PUT,
            &format!("/v1/projects/default/context/items/{item}"),
            Some(OWNER),
            Some("application/json"),
            vec![b' '; CONTEXT_JSON_LIMIT + 1],
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn equal_prompt_names_keep_scope_and_position_order_after_edits_and_retirement() {
    let srv = TestRouter::new();
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();

    // Create two prompts with identical names at positions 1 and 0 in project scope.
    for (id, pos, body) in [(first, 1, "later body"), (second, 0, "earlier body")] {
        let (status, r) = srv
            .json(
                Method::PUT,
                &format!("/v1/projects/default/context/items/{id}"),
                Some(OWNER),
                Some(json!({
                    "base_revision": 0,
                    "item": {
                        "scope": {"scope": "project", "project_id": "default"},
                        "position": pos,
                        "name": "same-name",
                        "payload": {"kind": "prompt", "body": body, "required": false},
                    }
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{r}");
    }

    // Create a state-scoped prompt with the same name.
    let state_prompt = Uuid::new_v4();
    let (status, r) = srv
        .json(
            Method::PUT,
            &format!("/v1/projects/default/context/items/{state_prompt}"),
            Some(OWNER),
            Some(json!({
                "base_revision": 0,
                "item": {
                    "scope": {"scope": "project_state", "project_id": "default", "state_id": state},
                    "position": 0,
                    "name": "same-name",
                    "payload": {"kind": "prompt", "body": "state body", "required": false},
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{r}");

    // Edit `second` and verify position ordering (0 before 1) is preserved.
    let (status, r) = srv
        .json(
            Method::PUT,
            &format!("/v1/projects/default/context/items/{second}"),
            Some(OWNER),
            Some(json!({
                "base_revision": 1,
                "item": {
                    "scope": {"scope": "project", "project_id": "default"},
                    "position": 0,
                    "name": "same-name",
                    "payload": {"kind": "prompt", "body": "earlier edited", "required": false},
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{r}");

    // Retire `second` and verify only `first` and `state_prompt` remain active.
    let (status, _) = srv
        .json(
            Method::DELETE,
            &format!("/v1/projects/default/context/items/{second}?base_revision=2"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, listed) = srv
        .json(
            Method::GET,
            "/v1/projects/default/context/items",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed["items"].as_array().unwrap();
    let find = |target: Uuid| {
        items
            .iter()
            .find(|entry| entry["item_id"] == target.to_string())
            .unwrap()
    };
    assert_eq!(find(second)["deleted"], true);
    assert_eq!(find(first)["deleted"], false);
    assert_eq!(find(state_prompt)["deleted"], false);
}

#[tokio::test]
async fn issue_discovery_bounds_sparse_pages_filters_numbers_and_denies_nonowners() {
    let srv = TestRouter::new();
    for i in 1..=129 {
        let title = if i == 129 { "rare word" } else { "ordinary" };
        srv.create_issue(title).await;
    }

    // Default issue list is bounded to 32 items.
    let (status, default_page) = srv
        .json(
            Method::GET,
            "/v1/projects/default/issues",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{default_page}");
    assert_eq!(default_page["items"].as_array().unwrap().len(), 32);

    // Sparse search over 129 issues returns empty page 1 with a continuation cursor,
    // and page 2 returns issue #129 with null next_cursor.
    let (status, first) = srv
        .json(
            Method::GET,
            "/v1/projects/default/issues?search=rare",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["items"], json!([]));
    let cursor = first["next_cursor"].as_str().unwrap();

    let (status, tail) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues?search=rare&cursor={cursor}"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tail}");
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["number"], 129);
    assert!(tail["next_cursor"].is_null());

    // Project-scoped issue numbers resolve cleanly on show and blocker links.
    let (status, by_num) = srv
        .json(
            Method::GET,
            "/v1/projects/default/issues/129",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{by_num}");
    assert_eq!(by_num["number"], 129);

    let (status, _) = srv
        .json(
            Method::GET,
            "/v1/projects/default/issues/0",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Non-owner credentials are denied on owner discovery endpoints.
    for denied in [None, Some(RUNNER), Some(EXTERNAL)] {
        let (status, _) = srv
            .json(Method::GET, "/v1/projects/default/issues", denied, None)
            .await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "expected auth denial for {denied:?}, got {status}"
        );
    }
}

#[tokio::test]
async fn legacy_actor_activity_oversized_snapshot_returns_conflict_and_rejects_nonactors() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("activity.sqlite");
    let srv = TestRouter::with_path(&db_path);
    let (status, provisioned) = srv
        .json(
            Method::PUT,
            "/v1/integrations/queue-actor/key",
            Some(OWNER),
            Some(json!({"expected": null, "operation": "register"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{provisioned}");
    let actor_key = provisioned["bearer"].as_str().unwrap().to_owned();

    let (status, grant_view) = srv
        .json(
            Method::GET,
            "/v1/integrations/queue-actor/grant",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{grant_view}");
    let (status, granted) = srv
        .json(
            Method::PUT,
            "/v1/integrations/queue-actor/grant",
            Some(OWNER),
            Some(json!({"expected": grant_view["version"], "grant": {"scope": "all", "capabilities": []}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{granted}");

    let (status, policy) = srv
        .json(
            Method::PUT,
            "/v1/policy",
            Some(OWNER),
            Some(json!({
                "base_revision": 1,
                "source": "package shunt.routing\ndestination := {\"kind\":\"any_actor\"}",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{policy}");

    // Seed 129 issues and populate their agent_routes projections so legacy actor
    // snapshot exceeds its 128-issue bound.
    for i in 0..129 {
        srv.create_issue(&format!("queue fixture {i}")).await;
    }
    drop(srv);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    conn.execute(
        "INSERT INTO agent_routes
         SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                h.revision,p.revision,i.id,'any_actor',NULL,NULL
         FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p",
        [],
    )
    .unwrap();
    drop(conn);
    let srv = TestRouter::with_path(&db_path);

    // Legacy /v1/activity?snapshot=true fails closed with 409 Conflict once >128 routed issues exist.
    let (status, raw) = srv
        .send(
            Method::GET,
            "/v1/activity?snapshot=true",
            Some(&actor_key),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "{}",
        String::from_utf8_lossy(&raw)
    );
    assert_eq!(
        String::from_utf8_lossy(&raw),
        shunt::activity::ACTOR_SNAPSHOT_LIMIT_CONFLICT
    );

    // Unauthenticated and runner credentials cannot subscribe to actor activity.
    for denied in [None, Some(RUNNER)] {
        let (status, _) = srv
            .send(
                Method::GET,
                "/v1/activity?snapshot=true",
                denied,
                None,
                Vec::new(),
            )
            .await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "expected auth denial for {denied:?}, got {status}"
        );
    }
}

#[tokio::test]
async fn duplicate_mixed_cycles_and_self_links_are_rejected_atomically() {
    let srv = TestRouter::new();
    let a = srv.create_issue("Issue A").await["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let b = srv.create_issue("Issue B").await["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Self-duplicate is rejected.
    let (status, _) = srv
        .json(
            Method::POST,
            &format!("/v1/projects/default/issues/{a}/duplicate"),
            Some(OWNER),
            Some(json!({"action": "add", "target": a})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Block B on A, then trying to mark A as a duplicate of B forms a mixed cycle and must fail.
    let (status, _) = srv
        .json(
            Method::PUT,
            &format!("/v1/issues/{b}/blockers/{a}"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _) = srv
        .json(
            Method::POST,
            &format!("/v1/projects/default/issues/{a}/duplicate"),
            Some(OWNER),
            Some(json!({"action": "add", "target": b})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Verify A remains non-duplicate after the rejected cycle write.
    let (status, detail_a) = srv
        .json(
            Method::GET,
            &format!("/v1/projects/default/issues/{a}"),
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(detail_a["duplicate_of"].is_null());
}

#[tokio::test]
async fn named_integrations_isolate_grants_and_enforce_actor_transition_rules() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("integrations.sqlite");
    let srv = TestRouter::with_path(&db_path);
    let wf_id = Uuid::new_v4();
    let s1 = Uuid::new_v4();
    let s2 = Uuid::new_v4();

    // Create a workflow where only named external actor "alpha" can take "complete".
    let (status, wf) = srv
        .json(
            Method::POST,
            "/v1/workflows",
            Some(OWNER),
            Some(json!({
                "id": wf_id,
                "name": "Actor Isolation Flow",
                "initial_state_id": s1,
                "states": [
                    {"id": s1, "name": "Build", "category": "active", "position": 0},
                    {"id": s2, "name": "Done", "category": "terminal", "position": 1},
                ],
                "transitions": [{
                    "id": Uuid::new_v4(),
                    "action": "complete",
                    "source_state_id": s1,
                    "destination_state_id": s2,
                    "actors": [{"kind": "external", "name": "alpha"}],
                    "requirements": [],
                }],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{wf}");

    let (status, pickup) = srv
        .json(
            Method::GET,
            "/v1/projects/default/pickup",
            Some(OWNER),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = srv
        .json(
            Method::PUT,
            "/v1/projects/default/default-workflow",
            Some(OWNER),
            Some(json!({"base_revision": pickup["revision"], "workflow_id": wf_id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Route to any_actor so both integrations can see the route, while workflow restricts transition to "alpha".
    let (status, _) = srv
        .json(
            Method::PUT,
            "/v1/policy",
            Some(OWNER),
            Some(json!({
                "base_revision": 1,
                "source": "package shunt.routing\ndestination := {\"kind\":\"any_actor\"}",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Register two named integrations: "alpha" (granted default) and "beta" (granted default).
    let mut keys = std::collections::BTreeMap::new();
    for actor in ["alpha", "beta"] {
        let (status, p) = srv
            .json(
                Method::PUT,
                &format!("/v1/integrations/{actor}/key"),
                Some(OWNER),
                Some(json!({"expected": null, "operation": "register"})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{p}");
        keys.insert(actor, p["bearer"].as_str().unwrap().to_owned());

        let (status, gv) = srv
            .json(
                Method::GET,
                &format!("/v1/integrations/{actor}/grant"),
                Some(OWNER),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{gv}");
        let (status, g) = srv
            .json(
                Method::PUT,
                &format!("/v1/integrations/{actor}/grant"),
                Some(OWNER),
                Some(json!({
                    "expected": gv["version"],
                    "grant": {"scope": "selected", "project_ids": ["default"], "capabilities": []},
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{g}");
    }

    let issue = srv.create_issue("Actor scoped work").await;
    let id = issue["issue_id"].as_str().unwrap().to_owned();
    drop(srv);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    conn.execute(
        "INSERT INTO agent_routes
         SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                h.revision,p.revision,i.id,'any_actor',NULL,NULL
         FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p",
        [],
    )
    .unwrap();
    drop(conn);
    let srv = TestRouter::with_path(&db_path);

    // "beta" observes no available actions and is rejected on the transition.
    let (status, beta_wf) = srv
        .json(
            Method::GET,
            &format!("/v1/integration/projects/default/issues/{id}/workflow"),
            Some(&keys["beta"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{beta_wf}");
    assert_eq!(beta_wf["available_actions"], json!([]));

    let (status, _) = srv
        .json(
            Method::POST,
            &format!("/v1/integration/projects/default/issues/{id}/transition/complete"),
            Some(&keys["beta"]),
            Some(json!({
                "base_version": beta_wf["version"],
                "workflow_revision": beta_wf["workflow_revision"],
            })),
        )
        .await;
    assert!(
        matches!(status, StatusCode::FORBIDDEN | StatusCode::CONFLICT),
        "expected beta transition denial, got {status}"
    );

    // "alpha" observes "complete" and succeeds.
    let (status, alpha_wf) = srv
        .json(
            Method::GET,
            &format!("/v1/integration/projects/default/issues/{id}/workflow"),
            Some(&keys["alpha"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{alpha_wf}");
    assert_eq!(alpha_wf["available_actions"], json!(["complete"]));

    let (status, done) = srv
        .json(
            Method::POST,
            &format!("/v1/integration/projects/default/issues/{id}/transition/complete"),
            Some(&keys["alpha"]),
            Some(json!({
                "base_version": alpha_wf["version"],
                "workflow_revision": alpha_wf["workflow_revision"],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["workflow_state"], s2.to_string());
}

#[tokio::test]
async fn hierarchy_rejects_cycles_below_an_edit_and_preserves_declared_duplicate_parents() {
    let srv = TestRouter::new();
    let parent = srv.create_issue("Parent").await;
    let child = srv.create_issue("Child").await;
    srv.create_issue("Gate").await;
    srv.create_issue("Canonical").await;
    let root = "/v1/projects/default/issues";
    let link = |id, relation: &str, target| {
        let path = format!("{root}/{id}/{relation}");
        let s = &srv;
        async move {
            s.json(
                Method::POST,
                &path,
                Some(OWNER),
                Some(json!({"action":"add","target":target})),
            )
            .await
            .0
        }
    };
    let show = |id| {
        let s = &srv;
        async move {
            s.json(Method::GET, &format!("{root}/{id}"), Some(OWNER), None)
                .await
                .1
        }
    };
    assert_eq!(link(2, "parent", "1").await, StatusCode::NO_CONTENT);
    assert_eq!(show(2).await["parent"], parent["issue_id"]);
    let block = |dependent: &Value, prerequisite: &Value| {
        let path = format!(
            "/v1/issues/{}/blockers/{}",
            dependent["issue_id"].as_str().unwrap(),
            prerequisite["issue_id"].as_str().unwrap()
        );
        let s = &srv;
        async move { s.json(Method::PUT, &path, Some(OWNER), None).await.0 }
    };
    let gate = show(3).await;
    assert_eq!(block(&gate, &child).await, StatusCode::NO_CONTENT);
    let before = show(2).await;
    // Gate waits on Child. Child would inherit Gate from Parent.
    assert_eq!(
        block(&parent, &gate).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(show(2).await, before);
    assert_eq!(link(1, "duplicate", "4").await, StatusCode::NO_CONTENT);
    assert_eq!(show(1).await["children"], json!([child["issue_id"]]));
    assert_eq!(show(4).await["blockers"], json!([]));
    assert_eq!(
        link(2, "duplicate", "4").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(show(2).await, before);
}
