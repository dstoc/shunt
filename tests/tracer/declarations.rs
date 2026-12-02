use super::*;
use reqwest::blocking::Response;

pub(super) fn declaration(sequence: u64, group: &str, pairs: &[(&str, &str)]) -> Value {
    let pairs: Vec<_> = pairs
        .iter()
        .map(|(model, effort)| json!({"model":model,"effort":effort}))
        .collect();
    json!({"version":1,"sequence":sequence,"total_slots":1,"groups":[{"id":group,"slots":1,"pairs":pairs}]})
}
fn connect(url: &str, key: &str, d: &Value) -> Response {
    connect_with_deadline(url, key, d, WAIT)
}

pub(super) fn connect_with_deadline(
    url: &str,
    key: &str,
    d: &Value,
    deadline: Duration,
) -> Response {
    http()
        .post(format!("{url}/v1/assignments"))
        .bearer_auth(key)
        .json(d)
        .timeout(deadline)
        .send()
        .unwrap()
}
pub(super) fn generation(r: &Response) -> Uuid {
    r.headers()["shunt-runner-generation"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}
pub(super) fn replace(url: &str, key: &str, g: Uuid, d: &Value) -> u16 {
    http()
        .put(format!("{url}/v1/runner/declarations/{g}"))
        .bearer_auth(key)
        .json(d)
        .send()
        .unwrap()
        .status()
        .as_u16()
}

#[test]
fn replacement_stream_fences_old_close_and_replays_only_the_frozen_capability() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let pairs = [("fixture", "high"), ("fixture", "low")];
    let full = declaration(1, "shared", &pairs);
    for key in [USER, EXTERNAL] {
        assert_eq!(connect(&url, key, &full).status(), 403);
    }
    let mut oversized = full.clone();
    oversized["groups"][0]["id"] = json!("x".repeat(4096));
    assert_eq!(connect(&url, RUNNER, &oversized).status(), 413);
    let mut parallel = full.clone();
    parallel["total_slots"] = json!(2);
    assert_eq!(connect(&url, RUNNER, &parallel).status(), 422);
    let policy = json!({"base_revision":1,"source":"package route\nchoices := [{\"model\":\"fixture\",\"effort\":\"high\"}]"});
    http()
        .put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&policy)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let created = cli(&url, &["create", "--task", "frozen group"]);
    let id = created["issue_id"].as_str().unwrap();
    let mut first = BufReader::new(connect(&url, RUNNER, &full).error_for_status().unwrap());
    let g1 = generation(first.get_ref());
    let original = frame(&mut first);
    assert_eq!(original["model"], "fixture");
    assert_eq!(original["effort"], "high");
    assert_eq!(original.as_object().unwrap().len(), 4);
    let view = cli(&url, &["show", id]);
    let key = original["run_key"].as_str().unwrap();
    let run = original["run_id"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let start = |url: &str, e| {
        http()
            .post(format!("{url}/v1/runs/{run}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id":e}))
            .send()
            .unwrap()
            .status()
            .as_u16()
    };
    let withdrawn = declaration(1, "shared", &pairs[1..]);
    // Leave this generation withdrawn for a full reoffer interval. Both the
    // stream and first-start admission must honor the missing frozen pair.
    let quiet = connect_with_deadline(&url, RUNNER, &withdrawn, Duration::from_secs(4))
        .error_for_status()
        .unwrap();
    assert_eq!(start(&url, owner), 503);
    let end = BufReader::new(quiet)
        .lines()
        .find_map(|line| match line {
            Ok(line) => {
                assert!(
                    !line.starts_with("data:"),
                    "withdrawn assignment was replayed"
                );
                None
            }
            Err(error) => Some(error),
        })
        .expect("withdrawn stream closed before its deadline");
    assert!(
        end.get_ref()
            .and_then(|e| e.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
    );
    let mut second = BufReader::new(
        connect(&url, RUNNER, &withdrawn)
            .error_for_status()
            .unwrap(),
    );
    let g2 = generation(second.get_ref());
    let old_end = first.lines().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(old_end.iter().any(|s| s.contains("superseded")));
    assert_eq!(
        replace(&url, RUNNER, g1, &declaration(99, "shared", &pairs)),
        409
    );
    assert_eq!(
        replace(&url, USER, g2, &declaration(2, "shared", &pairs)),
        403
    );
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(2, "renamed", &pairs)),
        409
    );
    assert_eq!(start(&url, owner), 503);
    assert_eq!(cli(&url, &["show", id]), view);
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(2, "shared", &pairs)),
        204
    );
    assert_eq!(replace(&url, RUNNER, g2, &withdrawn), 409);
    assert!(frame(&mut second) == original);
    drop(server);
    let (_server, url) = f.server("changed guidance");
    assert_eq!(start(&url, owner), 503);
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(3, "shared", &pairs)),
        409
    );
    let mut restored = BufReader::new(connect(&url, RUNNER, &full).error_for_status().unwrap());
    let g3 = generation(restored.get_ref());
    assert!(frame(&mut restored) == original);
    assert_eq!(cli(&url, &["show", id]), view);
    assert_eq!(start(&url, owner), 204);
    assert_eq!(
        replace(&url, RUNNER, g3, &declaration(2, "shared", &[])),
        204
    );
    assert_eq!(start(&url, owner), 204);
    assert_eq!(start(&url, Uuid::new_v4()), 409);
    assert_eq!(cli(&url, &["show", id])["run"]["stop_pending"], true);
}

#[test]
fn restored_executor_permission_runs_the_original_assignment_once() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let (_server, url) = f.server("");
    let binary = f.root.path().join("runner");
    let calls = f.root.path().join("calls");
    fs::copy(BIN, &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let mut runner = Process(
        Command::new(&binary)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SHUNT_RUNNER_KEY", RUNNER)
            .args([
                "--server",
                &url,
                "runner",
                "--",
                "/bin/sh",
                "-ec",
                r#"cat >/dev/null; echo ran >> "$1""#,
                "fixture",
            ])
            .arg(&calls)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = runner.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("start executor process") && tx.send(line).is_err() {
                break;
            }
        }
    });
    // The runner is already executing this private copy. Only a new exec fails.
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o600)).unwrap();
    let created = cli(&url, &["create", "--task", "retry executor spawn"]);
    let issue = created["issue_id"].as_str().unwrap();
    let failure = rx.recv_timeout(WAIT).expect("executor spawn did not fail");
    assert!(failure.contains("Permission denied"), "{failure}");
    let assigned = cli(&url, &["show", issue]);
    assert_eq!(assigned["run"]["phase"], "assigned");
    assert!(!calls.exists());
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    wait_until(|| {
        let view = cli(&url, &["show", issue]);
        view["run"]["phase"] == "settled" && view["run"]["stop_pending"] == false
    });
    let view = cli(&url, &["show", issue]);
    assert_eq!(view["run"]["id"], assigned["run"]["id"]);
    assert_eq!(view["run"]["result"]["process"]["code"], 0);
    assert!(view["previous_attempts"].as_array().unwrap().is_empty());
    assert_eq!(fs::read_to_string(calls).unwrap(), "ran\n");
    assert!(runner.0.try_wait().unwrap().is_none());
}
