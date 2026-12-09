//! Single-issue coarse feed over loopback; webhook delivery stays in memory.
use super::*;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use std::sync::atomic::AtomicU8;

const ISSUE: &str = "ae598b95-ac87-418a-8750-7efca1b136d9";
const SIBLING: &str = "1a141447-2c4e-4796-93b5-3b128bb335a8";
const BEARER: &str = "sk-she-for-coarse-event-test";

#[derive(Default)]
struct Source {
    grant: AtomicU8,
    wrong_issue: AtomicBool,
    requests: SyncMutex<Vec<String>>,
}

fn respond(state: &Source, req: Request<Body>) -> Response {
    assert_eq!(req.method(), "GET");
    assert_eq!(
        req.uri().path(),
        format!("/instances/work/v1/projects/ops/issues/{ISSUE}/changes"),
        "no project-wide feed, read-issues, or routed-issue preflight"
    );
    assert!(req.uri().query().is_none());
    assert_eq!(req.headers()["authorization"], format!("Bearer {BEARER}"));
    assert_eq!(req.headers()["accept"], "text/event-stream");
    let prior = req
        .headers()
        .get("last-event-id")
        .map(|h| h.to_str().unwrap());
    state
        .requests
        .lock()
        .unwrap()
        .push(prior.unwrap_or("-").into());

    let (cursor, data) = match (state.grant.load(SeqCst), prior) {
        (0, _) => return StatusCode::FORBIDDEN.into_response(),
        (1, None) => ("first", json!({"type":"opened"})),
        (1, Some("first" | "last")) => {
            let issue = if state.wrong_issue.load(SeqCst) {
                SIBLING
            } else {
                ISSUE
            };
            (
                if prior == Some("first") {
                    "last"
                } else {
                    "next"
                },
                json!({"type":"change","event":{"issue_id":issue,"kind":"updated","title":"must not be forwarded"}}),
            )
        }
        (2, Some("last" | "next")) => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
        (2, None) => ("fresh", json!({"type":"opened"})),
        other => panic!("unexpected grant/checkpoint: {other:?}"),
    };
    (
        [("content-type", "text/event-stream")],
        format!("id: {cursor}\ndata: {data}\n\n"),
    )
        .into_response()
}

#[tokio::test]
async fn changed_event_is_single_issue_durable_and_bound_to_current_grant() {
    let source = Arc::new(Source::default());
    let app = Router::new().fallback({
        let state = source.clone();
        move |req: Request<Body>| {
            let state = state.clone();
            async move { respond(&state, req) }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", l.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let f = Fixture::new();
    let open = || {
        let now = f.mock.now.clone();
        Engine::open(
            &f.root.path().join("events.db"),
            ORIGIN,
            Api::new(&endpoint, "work", BEARER.to_owned()).unwrap(),
            f.mock.clone(),
            Arc::new(move || Ok(now.load(SeqCst))),
        )
        .unwrap()
    };
    let mut p = params(0, Some(1));
    p["name"] = json!(CHANGED);
    let e = open();
    for args in [
        json!({"project":"ops"}),
        json!({"project":"ops","issue":"1"}),
        json!({"project":"work/ops","issue":ISSUE}),
        json!({"project":"ops","issue":ISSUE,"all":true}),
    ] {
        let mut invalid = p.clone();
        invalid["arguments"] = args;
        assert!(e.rpc(SUB, invalid).await.is_err());
    }
    assert!(source.requests.lock().unwrap().is_empty());
    p["arguments"]["issue"] = json!(ISSUE);
    assert!(e.rpc(SUB, p.clone()).await.is_err());
    assert_eq!(f.count(), 0, "denied before callback verification");

    source.grant.store(1, SeqCst);
    let subscribed = e.rpc(SUB, p.clone()).await.unwrap();
    let mut alias = p.clone();
    alias["arguments"]["issue"] = json!(ISSUE.to_ascii_uppercase());
    assert_eq!(e.rpc(SUB, alias).await.unwrap()["id"], subscribed["id"]);
    e.pump().await.unwrap();
    assert_eq!(f.count(), 1, "opening and refresh are quiet");

    source.wrong_issue.store(true, SeqCst);
    e.ingest().await.unwrap();
    e.pump().await.unwrap();
    assert_eq!(f.count(), 1, "a different issue cannot enter the outbox");
    source.wrong_issue.store(false, SeqCst);
    e.ingest().await.unwrap();
    f.mock.delivery_status.store(503, SeqCst);
    e.pump().await.unwrap();
    assert_eq!(f.count(), 2);
    drop(e);

    let e = open();
    f.advance(1000);
    f.mock.delivery_status.store(200, SeqCst);
    e.pump().await.unwrap();
    {
        let calls = f.mock.sent.lock().unwrap();
        let (first, retry) = (&calls[1], &calls[2]);
        assert_eq!(first.id, retry.id);
        assert_eq!(first.body, retry.body);
        assert_eq!(retry.signature, signature(retry, 1));
        let event: Value = serde_json::from_slice(&retry.body).unwrap();
        assert_eq!(event["name"], CHANGED);
        assert_eq!(event["cursor"], Value::Null);
        assert_eq!(
            event["data"],
            json!({"project":"ops","issue":ISSUE,"kind":"updated"})
        );
    }
    e.ingest().await.unwrap(); // last -> next, with pending delivery
    source.grant.store(2, SeqCst); // a fresh grant makes the pending proof invalid
    e.pump().await.unwrap();
    e.ingest().await.unwrap(); // reject next and get a new quiet opening
    e.pump().await.unwrap();
    assert_eq!(f.count(), 3, "no stale delivery or reset notification");
    assert_eq!(
        *source.requests.lock().unwrap(),
        [
            "-", "-", "-", "first", "first", "first", "first", "last", "last", "next", "-"
        ]
    );

    let mut un = p;
    un["delivery"].as_object_mut().unwrap().remove("secret");
    e.rpc(UNSUB, un).await.unwrap();
    e.ingest().await.unwrap();
    e.pump().await.unwrap();
    assert_eq!(source.requests.lock().unwrap().len(), 11);
    assert_eq!(f.count(), 3);
    server.abort();
}
