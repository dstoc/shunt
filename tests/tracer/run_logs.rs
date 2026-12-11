use super::deployment::{NamedInstance, success};
use super::*;

#[test]
fn owner_follows_unclaimed_run_logs_and_resumes_by_sequence() {
    legacy_log_resume(false, "unknown");
}

#[test]
fn resumed_legacy_log_preserves_truncation_before_the_checkpoint() {
    legacy_log_resume(true, "truncated");
}

fn legacy_log_resume(truncated: bool, expected_status: &str) {
    let root = TempDir::new().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    instance.issue(&["create", "--title", "log fixture"]);
    let (_availability, assignment) = instance.launch_default_agent();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let cli = |args: &[&str]| {
        let mut cmd = instance.instance_cli();
        cmd.args(["run", "logs", run]).args(args);
        cmd
    };
    let upload = |operation: &str, report: Value| {
        http()
            .post(format!("{}/v1/runs/{run}/{operation}", instance.origin))
            .bearer_auth(key)
            .json(&report)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let read = |bearer: &str| {
        http()
            .get(format!("{}/v1/agents/{run}/logs", instance.url))
            .bearer_auth(bearer)
            .send()
            .unwrap()
    };
    assert_eq!(read(key).status(), reqwest::StatusCode::FORBIDDEN);
    let other_file = root.path().join("other.key");
    let proof = success(
        command()
            .args(["member", "key", "--key-file"])
            .arg(&other_file),
    );
    success(instance.instance_cli().args([
        "member",
        "grant",
        "other",
        "--fingerprint",
        proof["fingerprint"].as_str().unwrap(),
    ]));
    let other_key = fs::read_to_string(other_file).unwrap();
    assert_eq!(
        read(other_key.trim()).status(),
        reqwest::StatusCode::NOT_FOUND
    );
    let initial = cli(&["--json"]).output().unwrap();
    assert!(initial.status.success(), "{:?}", initial);
    assert_eq!(
        serde_json::from_slice::<Value>(&initial.stdout).unwrap(),
        json!({"type":"end","sequence":0,"status":"active"})
    );

    upload("start", json!({"execution_id": execution}));
    let mut follower = Process(
        cli(&["--follow", "--json"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = follower.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(BufReader::new(stdout).lines().next().unwrap().unwrap());
    });
    upload(
        "logs",
        json!({"execution_id":execution,"report":{
            "sequence":1,"stream":"stdout","text":"first line\n","truncated":truncated
        }}),
    );
    let live: Value = serde_json::from_str(&rx.recv_timeout(WAIT).unwrap()).unwrap();
    assert_eq!(live["chunk"]["text"], "first line\n");
    assert_eq!(live["chunk"]["sequence"], 1);
    assert!(follower.0.try_wait().unwrap().is_none());
    drop(follower);
    assert_eq!(
        success(&mut cli(&["--after", "1", "--json"])),
        json!({"type":"end","sequence":1,"status":"active"})
    );
    upload(
        "logs",
        json!({"execution_id":execution,"report":{
            "sequence":2,"stream":"stderr","text":"second line\n","truncated":false
        }}),
    );
    upload(
        "finish",
        json!({"execution_id":execution,"report":{
            "process":{"status":"exited","code":0,"checkouts":[]},"usage":null
        }}),
    );

    let resumed = cli(&["--follow", "--after", "1", "--json"])
        .output()
        .unwrap();
    assert!(resumed.status.success(), "{:?}", resumed);
    let frames = String::from_utf8(resumed.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["chunk"]["text"], "second line\n");
    assert_eq!(frames[0]["chunk"]["stream"], "stderr");
    assert_eq!(
        frames[1],
        json!({"type":"end","sequence":2,"status":expected_status})
    );

    let raw = cli(&[]).output().unwrap();
    assert!(raw.status.success(), "{:?}", raw);
    assert_eq!(raw.stdout, b"first line\n");
    assert!(raw.stderr.starts_with(b"second line\n"));
    assert!(String::from_utf8_lossy(&raw.stderr).contains(expected_status));
    assert!(!cli(&["--after", "3"]).output().unwrap().status.success());
}

#[test]
fn follow_reconnects_after_truncated_response_and_transient_unavailability() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let run = Uuid::new_v4();
    let chunk = |sequence, text| {
        json!({"type":"chunk","chunk":{
            "sequence": sequence, "stream": "stdout", "text": text, "truncated": false
        }})
    };
    let first = chunk(1, "first\n");
    let second = chunk(2, "second\n");
    let end = json!({"type":"end","sequence":2,"status":"complete"});
    let incomplete = format!("{first}\n{{\"type\":\"ch");
    let resumed = format!("{second}\n{end}\n");
    let server = thread::spawn(move || {
        for (after, status, body, extra) in [
            (0, "200 OK", incomplete.as_str(), 40),
            (1, "503 Service Unavailable", "", 0),
            (1, "200 OK", resumed.as_str(), 0),
        ] {
            let deadline = Instant::now() + WAIT;
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("expected follow request after sequence {after}: {err}"),
                }
            };
            socket.set_read_timeout(Some(WAIT)).unwrap();
            let mut request = BufReader::new(&mut socket);
            let mut line = String::new();
            request.read_line(&mut line).unwrap();
            assert_eq!(
                line.trim_end(),
                format!(
                    "GET /instances/work/v1/agents/{run}/logs?follow=true&after={after} HTTP/1.1"
                )
            );
            loop {
                line.clear();
                assert!(request.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len() + extra
            ).unwrap();
            socket.flush().unwrap();
        }
    });
    let mut cli = Process(
        command()
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", USER)
            .args([
                "--instance",
                "work",
                "run",
                "logs",
                &run.to_string(),
                "--follow",
                "--json",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    assert!(cli.wait_for_exit().success());
    server.join().unwrap();
    let lines = BufReader::new(cli.0.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines, [first, second, end]);
}
