use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::hmac;
use std::os::unix::fs::PermissionsExt;
use std::sync::{
    Mutex as SyncMutex,
    atomic::{AtomicBool, AtomicI64, AtomicU16, Ordering::SeqCst},
};

const ORIGIN: &str = "https://receiver.example";
const SUB: &str = "events/subscribe";
const UNSUB: &str = "events/unsubscribe";
struct Auth(
    Arc<AtomicBool>,
    Arc<std::sync::Mutex<std::collections::VecDeque<Read>>>,
);
impl Authority for Auth {
    async fn feed(&self, p: &str, c: Option<&str>) -> Result<Read> {
        if !self.allows(p).await? {
            return Ok(Read::Denied);
        }
        if c.is_none() {
            return Ok(Read::Frame {
                cursor: format!("s{}", Uuid::new_v4().simple()),
                entered: Vec::new(),
            });
        }
        Ok(self.1.lock().unwrap().pop_front().unwrap_or(Read::Idle))
    }
    async fn current(&self, p: &str, _: Uuid) -> Result<bool> {
        self.allows(p).await
    }
    fn binding(&self) -> &str {
        "test-principal"
    }
    async fn allows(&self, p: &str) -> Result<bool> {
        Ok(p == "ops" && self.0.load(SeqCst))
    }
}
struct Mock {
    allowed: Arc<AtomicBool>,
    now: Arc<AtomicI64>,
    delivery_status: AtomicU16,
    latency: AtomicI64,
    echo: AtomicBool,
    sent: SyncMutex<Vec<Post>>,
}
impl Receiver for Arc<Mock> {
    async fn post(
        &self,
        _: &reqwest::Url,
        post: Post,
    ) -> std::result::Result<callback::Response, CallbackError> {
        let status = if post.verify {
            200
        } else {
            self.delivery_status.load(SeqCst)
        };
        let body = if post.verify && self.echo.load(SeqCst) {
            post.body.clone()
        } else {
            b"{}".to_vec()
        };
        self.sent.lock().unwrap().push(post);
        self.now.fetch_add(self.latency.load(SeqCst), SeqCst);
        Ok(callback::Response { status, body })
    }
}
struct Fixture {
    root: tempfile::TempDir,
    mock: Arc<Mock>,
    frames: Arc<std::sync::Mutex<std::collections::VecDeque<Read>>>,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            frames: Default::default(),
            mock: Arc::new(Mock {
                allowed: Arc::new(AtomicBool::new(true)),
                now: Arc::new(AtomicI64::new(1_800_000_000_000)),
                delivery_status: AtomicU16::new(200),
                latency: AtomicI64::new(0),
                echo: AtomicBool::new(true),
                sent: SyncMutex::new(Vec::new()),
            }),
        }
    }
    fn open(&self) -> Engine<Auth, Arc<Mock>> {
        let now = Arc::clone(&self.mock.now);
        Engine::open(
            &self.root.path().join("events.db"),
            ORIGIN,
            Auth(Arc::clone(&self.mock.allowed), self.frames.clone()),
            Arc::clone(&self.mock),
            Arc::new(move || Ok(now.load(SeqCst))),
        )
        .unwrap()
    }
    fn count(&self) -> usize {
        self.mock.sent.lock().unwrap().len()
    }
    fn advance(&self, ms: i64) {
        self.mock.now.fetch_add(ms, SeqCst);
    }
}
fn params(n: usize, k: Option<u8>) -> Value {
    let mut p = json!({"name":EVENT,"arguments":{"project":"ops"},"delivery":{"mode":"webhook","url":format!("{ORIGIN}/receive/{n}")}});
    if let Some(k) = k {
        p["delivery"]["secret"] = json!(format!("whsec_{}", STANDARD.encode([k; 32])));
    }
    p
}
fn signature(p: &Post, k: u8) -> String {
    let bytes = [
        format!("{}.{}.", p.id, p.timestamp).as_bytes(),
        p.body.as_slice(),
    ]
    .concat();
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &[k; 32]), &bytes);
    format!("v1,{}", STANDARD.encode(tag.as_ref()))
}

#[tokio::test]
async fn retry_survives_restart_keeps_occurrence_and_uses_rotated_signatures() {
    let f = Fixture::new();
    let e = f.open();
    let first = e.rpc(SUB, params(0, Some(1))).await.unwrap();
    let id = first["id"].as_str().unwrap();
    assert_eq!(first["cursor"], Value::Null);
    assert_eq!(first["truncated"], false);
    assert_eq!(e.rpc(SUB, params(0, Some(1))).await.unwrap(), first);
    {
        let calls = f.mock.sent.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].verify);
        assert_eq!(calls[0].subscription, id);
        assert_eq!(calls[0].signature, signature(&calls[0], 1));
    }
    f.mock.latency.store(5_000, SeqCst);
    f.mock.delivery_status.store(503, SeqCst);
    e.pump().await.unwrap();
    drop(e);
    let e = f.open();
    // Five seconds were spent in the failing receiver; the one-second retry delay
    // does not run down while that attempt is still in flight.
    f.mock.latency.store(0, SeqCst);
    e.pump().await.unwrap();
    assert_eq!(f.count(), 2);
    f.advance(999);
    e.pump().await.unwrap();
    assert_eq!(f.count(), 2);
    let rotated = e.rpc(SUB, params(0, Some(2))).await.unwrap();
    assert_eq!(rotated["id"], id);
    assert_ne!(rotated["refreshBefore"], first["refreshBefore"]);
    f.advance(1);
    f.mock.delivery_status.store(200, SeqCst);
    e.pump().await.unwrap();
    e.pump().await.unwrap();
    let calls = f.mock.sent.lock().unwrap();
    assert_eq!(calls.len(), 4);
    let (a, b) = (&calls[1], &calls[3]);
    assert!(!a.verify && !b.verify && calls[2].verify);
    assert_ne!(calls[0].id, calls[2].id);
    assert_eq!(a.subscription, id);
    assert_eq!(b.subscription, id);
    assert_eq!(a.id, b.id);
    assert_eq!(a.body, b.body);
    assert_ne!(a.timestamp, b.timestamp);
    let envelope: Value = serde_json::from_slice(&a.body).unwrap();
    assert_eq!(envelope["eventId"], a.id);
    assert_eq!(envelope["name"], EVENT);
    assert_eq!(envelope["cursor"], Value::Null);
    assert_eq!(envelope["data"], json!({"project":"ops"}));
    assert_eq!(envelope["timestamp"], iso8601(1_800_000_000_000).unwrap());
    assert_eq!(a.signature, signature(a, 1));
    assert_eq!(
        b.signature,
        format!("{} {}", signature(b, 2), signature(b, 1))
    );
}

#[tokio::test]
async fn deletion_expiry_revocation_and_failed_proof_suppress_delivery() {
    let f = Fixture::new();
    let e = f.open();
    assert_eq!(
        e.rpc("events/list", json!({})).await.unwrap()["events"][0]["name"],
        EVENT
    );
    let mut wrong = params(0, Some(1));
    wrong["arguments"]["project"] = json!("other");
    assert!(e.rpc(SUB, wrong).await.is_err());
    assert_eq!(f.count(), 0);
    let mut outside = params(0, Some(1));
    outside["delivery"]["url"] = json!("https://elsewhere.example/events");
    assert_eq!(
        e.rpc(SUB, outside)
            .await
            .unwrap_err()
            .downcast::<CallbackError>()
            .unwrap()
            .reason,
        "invalid_destination"
    );
    assert_eq!(f.count(), 0);
    f.mock.echo.store(false, SeqCst);
    assert_eq!(
        e.rpc(SUB, params(0, Some(1)))
            .await
            .unwrap_err()
            .downcast::<CallbackError>()
            .unwrap()
            .reason,
        "challenge_failed"
    );
    e.pump().await.unwrap();
    assert_eq!(f.count(), 1);
    f.mock.echo.store(true, SeqCst);
    let mut short = params(1, Some(1));
    short["ttlMs"] = json!(50);
    e.rpc(SUB, short).await.unwrap();
    f.advance(51);
    e.pump().await.unwrap();
    assert_eq!(f.count(), 2);
    e.rpc(SUB, params(2, Some(1))).await.unwrap();
    assert_eq!(e.rpc(UNSUB, params(2, None)).await.unwrap(), json!({}));
    assert_eq!(e.rpc(UNSUB, params(2, None)).await.unwrap(), json!({}));
    e.pump().await.unwrap();
    assert_eq!(f.count(), 3);
    e.rpc(SUB, params(3, Some(1))).await.unwrap();
    f.mock.allowed.store(false, SeqCst);
    e.pump().await.unwrap();
    f.mock.allowed.store(true, SeqCst);
    e.pump().await.unwrap();
    assert_eq!(f.count(), 4);
}

#[tokio::test]
async fn retries_are_finite_and_terminal_responses_are_not_retried() {
    for (status, count) in [(410, 1), (413, 1), (503, MAX_ATTEMPTS)] {
        let f = Fixture::new();
        let e = f.open();
        let result = e.rpc(SUB, params(0, Some(0))).await.unwrap();
        let id = result["id"].as_str().unwrap();
        f.mock.delivery_status.store(status, SeqCst);
        for _ in 0..MAX_ATTEMPTS + 2 {
            e.pump().await.unwrap();
            f.advance(150_000);
        }
        assert_eq!(f.count(), 1 + count as usize);
        if status != 410 {
            assert_eq!(
                e.store.lock().await.outcome(id),
                (
                    if status == 413 {
                        "payload_rejected"
                    } else {
                        "attempts_exhausted"
                    }
                    .into(),
                    count
                )
            );
        }
    }
}

#[tokio::test]
async fn subscription_capacity_and_mutex_wait_are_bounded() {
    let f = Fixture::new();
    let e = f.open();
    let guard = e.store.lock().await;
    assert!(
        e.rpc(SUB, params(0, Some(0)))
            .await
            .unwrap_err()
            .is::<Busy>()
    );
    drop(guard);
    for i in 0..MAX_SUBSCRIPTIONS as usize {
        e.rpc(SUB, params(i, Some(0))).await.unwrap();
    }
    let full = f.count();
    assert!(e.rpc(SUB, params(90, Some(0))).await.is_err());
    assert_eq!(f.count(), full);
    e.rpc(UNSUB, params(0, None)).await.unwrap();
    assert!(e.rpc(SUB, params(90, Some(0))).await.is_ok());
}
