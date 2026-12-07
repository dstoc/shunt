use super::declarations::claim_fixture;
use super::deployment::NamedInstance;
use super::*;
use rustix::process::{Pid, Signal, kill_process};
use std::io::{Read, Write};
use std::net::TcpStream;

fn signal(server: &Process, signal: Signal) {
    kill_process(Pid::from_child(&server.0), signal).unwrap();
}

fn assert_clean(db: &Path) {
    assert!(db.is_file());
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut path = db.as_os_str().to_owned();
        path.push(suffix);
        assert!(!Path::new(&path).exists(), "database retains {suffix}");
    }
}

#[test]
fn sigterm_after_cli_create_closes_sqlite_before_restart() {
    let root = tempfile::tempdir().unwrap();
    let (mut server, instance) = NamedInstance::start(root.path(), "work");
    let created = instance.issue(&["create", "--title", "offline backup"]);
    signal(&server, Signal::TERM);
    assert!(server.wait_for_exit().success());
    assert_clean(&instance.database());

    let (mut server, instance) = instance.reopen();
    let id = created["issue_id"].as_str().unwrap();
    assert_eq!(instance.issue(&["show", id])["title"], "offline backup");
    signal(&server, Signal::INT);
    assert!(server.wait_for_exit().success());
    assert_clean(&instance.database());
}

#[test]
fn shutdown_ends_both_streams_and_preserves_the_admitted_owner() {
    let root = tempfile::tempdir().unwrap();
    let (mut server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let created = instance.issue(&["create", "--title", "retain ownership"]);
    let id = created["issue_id"].as_str().unwrap();
    let (mut runner, registered) = instance.launch_default_agent();
    let run = registered["run_id"].as_str().unwrap();
    let key = registered["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let start = |url: &str, execution_id| {
        http()
            .post(format!("{url}/v1/runs/{run}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id":execution_id}))
            .send()
            .unwrap()
            .status()
    };
    assert_eq!(start(&instance.origin, execution), 204);
    let claim = claim_fixture(&instance.origin, run, key, execution);
    let before = instance.issue(&["show", id]);
    let history = instance.history(run);
    assert_eq!(before["status"], "claimed");
    assert_eq!(before["claim"]["id"], claim);
    assert_eq!(history["claims"][0]["issue_id"], id);
    assert!(history["settlement"].is_null());
    assert_eq!(history["stop_pending"], true);
    let mut activity = BufReader::new(
        http()
            .get(format!("{}/v1/issues/{id}/activity", instance.url))
            .bearer_auth(&instance.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap(),
    );
    assert_eq!(frame(&mut activity)["type"], "opened");
    let task = "create during drain";
    let body = json!({"title": task, "request_id": Uuid::new_v4()}).to_string();
    let mut pending = incomplete_create(&instance, body.len());
    signal(&server, Signal::TERM);
    // HTTP chunked EOF distinguishes a closed SSE response from a killed process.
    std::io::copy(&mut runner, &mut std::io::sink()).unwrap();
    std::io::copy(&mut activity, &mut std::io::sink()).unwrap();
    // Both streams observed shutdown. New probes must no longer report ready
    // while the admitted request below keeps the server alive.
    if let Ok(response) = http()
        .get(format!("{}/readyz", instance.origin))
        .timeout(Duration::from_secs(1))
        .send()
    {
        assert_eq!(response.status(), 503);
    }
    // This request was already admitted. Finish it after both streams have closed.
    pending.get_mut().write_all(body.as_bytes()).unwrap();
    let mut reply = String::new();
    pending.read_to_string(&mut reply).unwrap();
    let (headers, response) = reply.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 OK"));
    let created: Value = serde_json::from_str(response).unwrap();
    let queued = created["issue_id"].as_str().unwrap();
    assert!(server.wait_for_exit().success());
    assert_clean(&instance.database());

    let (_restarted, instance) = instance.reopen();
    let work = instance.issue(&["show", queued]);
    assert_eq!(work["title"], task);
    assert!(work["claim"].is_null());
    assert_eq!(instance.issue(&["show", id]), before);
    assert_eq!(instance.history(run), history);
    assert_eq!(start(&instance.origin, execution), 204);
    assert_eq!(start(&instance.origin, Uuid::new_v4()), 403);
}

// An interim 100 proves the request reached the body extractor before the signal.
fn incomplete_create(instance: &NamedInstance, length: usize) -> BufReader<TcpStream> {
    let host = instance.origin.strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(host).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let owner = &instance.owner;
    write!(socket, "POST /instances/work/v1/projects/default/issues HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {owner}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n").unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).unwrap();
    assert_eq!(line, "HTTP/1.1 100 Continue\r\n");
    line.clear();
    socket.read_line(&mut line).unwrap();
    assert_eq!(line, "\r\n");
    socket
}

#[test]
fn incomplete_body_cannot_hold_shutdown_open() {
    let root = tempfile::tempdir().unwrap();
    let (mut server, instance) = NamedInstance::start(root.path(), "work");
    let mut pending = incomplete_create(&instance, 128);
    signal(&server, Signal::INT);
    assert_eq!(server.wait_for_exit().code(), Some(1));
    assert_clean(&instance.database());
    assert_eq!(pending.read(&mut [0; 1]).unwrap(), 0);
    let db = Connection::open(instance.database()).unwrap();
    let count: usize = db
        .query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}
