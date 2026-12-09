//! Real qualified HTTP source, durable store, and signed deliveries to an in-memory receiver.
use super::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    response::IntoResponse,
};
use std::sync::atomic::AtomicUsize;

struct Source {
    openings: AtomicUsize,
    reads: SyncMutex<Vec<String>>,
    current: AtomicBool,
    revoked: AtomicBool,
    unavailable: AtomicBool,
    emit_issue_snapshot: AtomicBool,
}
const ID: &str = "6ab5eeed-9fc5-4010-af38-c6d05a56e965";
fn response(state: &Source, req: Request<Body>) -> axum::response::Response {
    assert_eq!(req.method(), "GET");
    assert_eq!(
        req.headers()["authorization"],
        "Bearer sk-she-for-event-test"
    );
    assert!(req.uri().query().is_none());
    if req.uri().path()
        == format!("/instances/work/v1/integration/projects/ops/issues/{ID}/workflow")
    {
        return (
            StatusCode::CONFLICT,
            "pull request evidence exceeds preflight limit",
        )
            .into_response();
    }
    if req.uri().path() == format!("/instances/work/v1/projects/ops/issues/{ID}/activity") {
        assert_eq!(req.headers()["accept"], "text/event-stream");
        assert!(req.headers().get("last-event-id").is_none());
        if !state.current.load(SeqCst) || state.revoked.load(SeqCst) {
            return StatusCode::FORBIDDEN.into_response();
        }
        if !state.emit_issue_snapshot.load(SeqCst) {
            return ([("content-type", "text/event-stream")], "").into_response();
        }
        let issue = json!({"issue_id":ID,"workflow_revision":1,"workflow_state":ID,"state_entry_version":1,"version":10});
        let frame = json!({"type":"snapshot","issue":issue});
        return (
            [("content-type", "text/event-stream")],
            format!("id: issue_cursor\ndata: {frame}\n\n"),
        )
            .into_response();
    }
    assert_eq!(
        req.uri().path(),
        "/instances/work/v1/projects/ops/activity",
        "no issue-list/read-issues preflight"
    );
    if state.revoked.load(SeqCst) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if state.unavailable.load(SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let prior = req
        .headers()
        .get("last-event-id")
        .map(|h| h.to_str().unwrap());
    state
        .reads
        .lock()
        .unwrap()
        .push(prior.unwrap_or("-").to_owned());
    let (token, data) = match prior {
        None => {
            let name = if state.openings.fetch_add(1, SeqCst) < 2 {
                "c0"
            } else {
                "fresh"
            };
            (
                name,
                json!({"type":"snapshot","issues":[{"issue_id":ID,"workflow_revision":1,"workflow_state":ID,"state_entry_version":1,"version":10}]}),
            )
        }
        Some("c0" | "fresh") => (
            "c1",
            json!({"type":"page","more":true,"events":[
                {"membership":"updated","issue_id":ID},{"membership":"entered","issue_id":ID},{"membership":"exited","issue_id":ID}
            ]}),
        ),
        Some("c1") => (
            "c2",
            json!({"type":"page","more":false,"events":[{"membership":"entered","issue_id":ID}]}),
        ),
        Some("c2") => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
        _ => panic!("unexpected checkpoint {prior:?}"),
    };
    (
        [("content-type", "text/event-stream")],
        format!("id: {token}\r\ndata: {data}\r\n\r\n"),
    )
        .into_response()
}

#[tokio::test]
async fn durable_routed_subscription_resumes_rechecks_and_resets_quietly() {
    let s = Arc::new(Source {
        openings: 0.into(),
        reads: Default::default(),
        current: true.into(),
        revoked: false.into(),
        unavailable: false.into(),
        emit_issue_snapshot: false.into(),
    });
    let state = s.clone();
    let app = Router::new().fallback(move |req: Request<Body>| {
        let state = state.clone();
        async move { response(&state, req) }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", l.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let api = Api::new(&origin, "work", "sk-she-for-event-test".into()).unwrap();
    assert!(
        api.still_routed("ops", Uuid::parse_str(ID).unwrap())
            .await
            .is_err(),
        "an HTTP 200 without an initial issue snapshot cannot authorize delivery"
    );
    s.emit_issue_snapshot.store(true, SeqCst);
    let f = Fixture::new();
    let open = || {
        let now = f.mock.now.clone();
        Engine::open(
            &f.root.path().join("events.db"),
            ORIGIN,
            Api::new(&origin, "work", "sk-she-for-event-test".into()).unwrap(),
            f.mock.clone(),
            Arc::new(move || Ok(now.load(SeqCst))),
        )
        .unwrap()
    };
    let args = |key| {
        let mut p = params(0, key);
        p["name"] = json!(ROUTED);
        p
    };
    let e = open();
    assert!(
        e.rpc(SUB, {
            let mut p = args(Some(1));
            p["arguments"] = json!({});
            p
        })
        .await
        .is_err()
    );
    let sub = e.rpc(SUB, args(Some(1))).await.unwrap();
    assert_eq!(sub["cursor"], Value::Null);
    e.pump().await.unwrap();
    assert_eq!(f.count(), 1, "opening snapshot is quiet");
    e.ingest().await.unwrap();
    f.mock.delivery_status.store(503, SeqCst);
    e.pump().await.unwrap();
    assert_eq!(
        f.count(),
        2,
        "a current routed issue delivers despite conflicting workflow evidence"
    );
    drop(e);
    let e = open();
    // Refresh challenges may reauthorize, but cannot reset replay state or duplicate an occurrence.
    assert_eq!(e.rpc(SUB, args(Some(1))).await.unwrap()["id"], sub["id"]);
    e.ingest().await.unwrap();
    assert_eq!(
        *s.reads.lock().unwrap(),
        ["-", "c0", "-"],
        "pending page applies backpressure"
    );
    f.advance(1000);
    f.mock.delivery_status.store(200, SeqCst);
    e.pump().await.unwrap();
    {
        let calls = f.mock.sent.lock().unwrap();
        assert_eq!(calls.len(), 3);
        let (first, retry) = (&calls[1], &calls[2]);
        assert_eq!(first.id, retry.id);
        assert_eq!(first.body, retry.body);
        assert_eq!(retry.signature, signature(retry, 1));
        let envelope: Value = serde_json::from_slice(&first.body).unwrap();
        assert_eq!(envelope["name"], ROUTED);
        assert_eq!(envelope["cursor"], Value::Null);
        assert_eq!(envelope["data"], json!({"project":"ops","issue":ID}));
    }
    s.unavailable.store(true, SeqCst);
    e.ingest().await.unwrap();
    s.unavailable.store(false, SeqCst);
    e.ingest().await.unwrap(); // c1 -> c2
    s.current.store(false, SeqCst); // issue left before delayed delivery
    e.pump().await.unwrap();
    s.current.store(true, SeqCst);
    e.ingest().await.unwrap(); // c2 invalid -> quiet existing snapshot
    e.pump().await.unwrap();
    assert_eq!(
        f.count(),
        3,
        "no changes, exits, stale deliveries, or catch-up flood"
    );
    assert_eq!(*s.reads.lock().unwrap(), ["-", "c0", "-", "c1", "c2", "-"]);
    e.ingest().await.unwrap();
    s.revoked.store(true, SeqCst);
    e.pump().await.unwrap();
    e.ingest().await.unwrap();
    s.revoked.store(false, SeqCst);
    e.ingest().await.unwrap();
    assert_eq!(f.count(), 3, "revoked subscription stays removed");
    server.abort();
}

#[test]
fn stale_in_flight_page_cannot_recreate_an_unsubscribed_or_replaced_subscription() {
    let f = Fixture::new();
    let mut store = Store::open(&f.root.path().join("events.db"), "principal", ORIGIN).unwrap();
    let now = f.mock.now.load(SeqCst);
    fn activate(store: &mut Store, now: i64, cursor: &str) {
        store
            .activate(
                Activation {
                    id: "sub",
                    project: "ops",
                    url: ORIGIN,
                    key: &[1; 32],
                    verified_at: now,
                    expiration: now + 5000,
                    opening_cursor: Some(cursor),
                    issue: None,
                },
                now,
            )
            .unwrap();
    }
    activate(&mut store, now, "first");
    let pending = store.next_feed(now).unwrap().unwrap();
    store.remove("sub", false).unwrap();
    activate(&mut store, now, "second");
    store
        .accept(
            &pending,
            "stale",
            &[Occurrence::Routed(Uuid::new_v4())],
            now,
        )
        .unwrap();
    store.forget_feed(&pending).unwrap();
    assert_eq!(store.next_feed(now).unwrap().unwrap().cursor, "second");
    assert!(store.next(now).unwrap().is_none());
}

struct RefreshRace {
    opening: AtomicUsize,
    resumed: AtomicUsize,
    withdrawal_observed: tokio::sync::Notify,
    return_denial: tokio::sync::Notify,
}

impl Authority for RefreshRace {
    fn binding(&self) -> &str {
        "routed-refresh-race"
    }
    async fn allows(&self, _: &str) -> Result<bool> {
        panic!("routed refresh does not require read-issues")
    }
    async fn feed(&self, project: &str, issue: Option<Uuid>, cursor: Option<&str>) -> Result<Read> {
        assert_eq!(project, "ops");
        assert!(issue.is_none());
        Ok(match cursor {
            None => Read::Frame {
                cursor: if self.opening.fetch_add(1, SeqCst) == 0 {
                    "c0"
                } else {
                    "refreshed_snapshot"
                }
                .into(),
                events: vec![],
            },
            Some("c0") if self.resumed.fetch_add(1, SeqCst) == 0 => {
                self.withdrawal_observed.notify_one();
                self.return_denial.notified().await;
                Read::Denied
            }
            Some("c0") => Read::Frame {
                cursor: "c1".into(),
                events: vec![Occurrence::Routed(Uuid::parse_str(ID).unwrap())],
            },
            other => panic!("unexpected checkpoint {other:?}"),
        })
    }
    async fn current(&self, project: &str, issue: Uuid) -> Result<bool> {
        assert_eq!((project, issue.to_string().as_str()), ("ops", ID));
        Ok(true)
    }
}

#[tokio::test]
async fn stale_feed_denial_does_not_retire_a_verified_refresh_at_the_same_checkpoint() {
    let f = Fixture::new();
    let now = f.mock.now.clone();
    let e = Engine::open(
        &f.root.path().join("events.db"),
        ORIGIN,
        RefreshRace {
            opening: 0.into(),
            resumed: 0.into(),
            withdrawal_observed: Default::default(),
            return_denial: Default::default(),
        },
        f.mock.clone(),
        Arc::new(move || Ok(now.load(SeqCst))),
    )
    .unwrap();
    let mut p = params(0, Some(1));
    p["name"] = json!(ROUTED);
    let first = e.rpc(SUB, p.clone()).await.unwrap();
    // Simulate Shunt rejecting an old in-flight read while the grant was
    // withdrawn. Regrant and renew before the adapter handles that denial.
    let (read, refresh) = tokio::join!(e.ingest(), async {
        e.api.withdrawal_observed.notified().await;
        let renewed = e.rpc(SUB, p).await;
        e.api.return_denial.notify_one();
        renewed
    });
    read.unwrap();
    assert_eq!(refresh.unwrap()["id"], first["id"]);
    assert_eq!(e.api.opening.load(SeqCst), 2);
    e.ingest().await.unwrap();
    e.pump().await.unwrap();
    let calls = f.mock.sent.lock().unwrap();
    assert_eq!(calls.len(), 2, "renewed subscription resumes and delivers");
    assert!(!calls[1].verify);
}
