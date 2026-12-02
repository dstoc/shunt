#[path = "tracer/proxy.rs"]
mod proxy;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_shunt");
const USER: &str = "synthetic-direct-user-key";
const RUNNER: &str = "synthetic-tracer-runner-key";
const SEED: &str = "457d1b7507e44021b5f033beb0e628903f4dae2e9135231ea09784a5b94a0d71";
const WAIT: Duration = Duration::from_secs(15);

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command() -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env_clear().env("PATH", "/usr/bin:/bin");
    cmd
}

struct Fixture {
    root: TempDir,
    repo: PathBuf,
    db: PathBuf,
    revision: String,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let db = root.path().join("store.db");
        fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&repo)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        fs::write(repo.join("fixture"), "committed fixture\n").unwrap();
        git(&["add", "fixture"]);
        git(&["commit", "-m", "fixture"]);
        let revision = git(&["rev-parse", "HEAD"]);
        fs::write(repo.join("fixture"), "uncommitted edit\n").unwrap();
        Self {
            root,
            repo,
            db,
            revision,
        }
    }

    fn server(&self, guidance: &str) -> (Process, String) {
        let mut child = Process(
            command()
                .env("SHUNT_USER_KEY", USER)
                .env("SHUNT_RUNNER_KEY", RUNNER)
                .env("SHUNT_SERVER_SEED", SEED)
                .args(["serve", "--listen", "127.0.0.1:0", "--database"])
                .arg(&self.db)
                .arg("--repository")
                .arg(&self.repo)
                .args(["--revision", "main", "--guidance", guidance])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout = child.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let line = BufReader::new(stdout).lines().next().unwrap().unwrap();
            let _ = tx.send(line);
        });
        (child, rx.recv_timeout(WAIT).expect("server readiness"))
    }
}

fn cli(url: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", url, "issue"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn wait_until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for tracer");
        thread::sleep(Duration::from_millis(20));
    }
}

fn http() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Some(WAIT))
        .build()
        .unwrap()
}

fn run_runner(url: &str, shell: &str, args: &[&Path], usage: Option<&Path>) -> Process {
    let mut cmd = command();
    // Deliberately give the daemon both credentials to test the child environment allowlist.
    cmd.env("SHUNT_USER_KEY", USER)
        .env("SHUNT_RUNNER_KEY", RUNNER)
        .args(["--server", url, "runner"]);
    if let Some(f) = usage {
        cmd.arg("--usage-file").arg(f);
    }
    Process(
        cmd.args(["--", "/bin/sh", "-ec", shell, "fixture"])
            .args(args)
            .spawn()
            .unwrap(),
    )
}

fn assignment(url: &str) -> Value {
    let response = http()
        .get(format!(
            "{url}/v1/assignments?model=local-command&effort=fixed&slots=1"
        ))
        .bearer_auth(RUNNER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    for line in BufReader::new(response).lines() {
        if let Some(data) = line.unwrap().strip_prefix("data:") {
            return serde_json::from_str(data).unwrap();
        }
    }
    panic!("missing assignment")
}

#[test]
fn real_cli_runner_executor_survive_lost_delivery_and_acknowledgements() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("verify the fixture");
    let proxy = proxy::Proxy::start(url.clone());
    let fixture_usage = json!({"input_tokens":13, "cache_write_tokens":-3, "model":"synthetic",
        "effort":"unsupported", "effort_applied":false, "scope":"cumulative_provider_total", "provider":"fixture"});
    let usage_file = fixture.root.path().join("usage.json");
    fs::write(&usage_file, fixture_usage.to_string()).unwrap();
    let invocations = fixture.root.path().join("invocations");
    let runner = run_runner(
        &proxy.url,
        r#"
        test "$(cat fixture)" = "committed fixture"
        test -z "${SHUNT_USER_KEY-}${SHUNT_RUNNER_KEY-}${SHUNT_SERVER_SEED-}${SHUNT_RUN_KEY-}"
        if test -r "/proc/$PPID/environ"; then
            ! tr '\000' '\n' < "/proc/$PPID/environ" | grep -qE '^SHUNT_(USER_KEY|RUNNER_KEY|SERVER_SEED|RUN_KEY)=' || exit 90
            ! tr '\000' '\n' < "/proc/$PPID/cmdline" | grep -qxE '[0-9a-f]{64}' || exit 91
        fi
        input=$(cat)
        case "$input" in *run_key*) exit 92;; esac
        case "$input" in *"task from CLI"*"verify the fixture"*) :;; *) exit 93;; esac
        echo "$PWD" >> "$1"
        echo tracer-log-marker
        exit 7
    "#,
        &[&invocations],
        Some(&usage_file),
    );
    proxy
        .connected
        .recv_timeout(WAIT)
        .expect("runner connected before create");
    let request_id = Uuid::new_v4().to_string();
    let args = [
        "create",
        "--task",
        "task from CLI",
        "--request-id",
        &request_id,
    ];
    let created = cli(&url, &args);
    let issue = created["issue_id"].as_str().unwrap();
    assert_eq!(cli(&url, &args), created);
    wait_until(|| {
        proxy
            .traffic
            .lock()
            .unwrap()
            .writes
            .get("finish")
            .is_some_and(|w| w.len() == 2)
    });
    let view = cli(&url, &["show", issue]);
    let (run_id, key, report) = {
        let t = proxy.traffic.lock().unwrap();
        assert_eq!(t.assignments.len(), 2);
        assert!(
            t.assignments[0] == t.assignments[1],
            "reconnect changed the assignment"
        );
        let a = &t.assignments[0];
        assert_eq!(
            a.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["effort", "model", "run_id", "run_key"]
        );
        assert_eq!(a["model"], "local-command");
        assert_eq!(a["effort"], "fixed");
        assert_eq!(t.launches, 1);
        for operation in ["start", "logs", "finish"] {
            assert_eq!(t.writes[operation].len(), 2);
            assert_eq!(t.writes[operation][0], t.writes[operation][1]);
        }
        (
            a["run_id"].as_str().unwrap().to_owned(),
            a["run_key"].as_str().unwrap().to_owned(),
            t.writes["finish"][0].clone(),
        )
    };
    let run = &view["run"];
    assert_eq!(run["id"], run_id);
    assert_eq!(run["phase"], "settled");
    assert_eq!(run["logs"].as_array().unwrap().len(), 1);
    assert_eq!(run["logs"][0]["text"], "tracer-log-marker\n");
    assert_eq!(
        run["result"]["process"],
        json!({"status":"exited","code":7,"revision":fixture.revision})
    );
    assert_eq!(run["result"]["outcome"], "stalled");
    assert_eq!(view["workflow_state"], "implement");
    let usage = &run["result"]["usage"];
    assert_eq!(usage["raw"], fixture_usage);
    assert_eq!(usage["input_tokens"], 13);
    assert!(
        usage["output_tokens"].is_null()
            && usage["cache_read_tokens"].is_null()
            && usage["cache_write_tokens"].is_null()
    );
    assert_eq!(usage["scope"], "cumulative_provider_total");
    assert_eq!(usage["requested_model"], "local-command");
    assert_eq!(usage["requested_effort"], "fixed");
    assert_eq!(usage["effort_applied"], false);
    assert_eq!(usage["reporter"], "executor");
    assert_eq!(fs::read_to_string(&invocations).unwrap().lines().count(), 1);
    assert!(!view.to_string().contains(&key));
    drop(runner);
    drop(proxy);
    drop(server);

    let db = Connection::open(&fixture.db).unwrap();
    for (query, count) in [
        ("SELECT count(*) FROM issues", 1),
        ("SELECT count(*) FROM runs WHERE receipt IS NOT NULL", 1),
        ("SELECT count(*) FROM run_logs", 1),
        ("SELECT count(*) FROM activity WHERE kind='run_assigned'", 1),
        ("SELECT count(*) FROM activity WHERE kind='run_started'", 1),
        ("SELECT count(*) FROM activity WHERE kind='run_finished'", 1),
    ] {
        assert_eq!(
            db.query_row(query, [], |r| r.get::<_, i32>(0)).unwrap(),
            count
        );
    }
    drop(db);
    let bytes = fs::read(&fixture.db).unwrap();
    for secret in [&key, USER, RUNNER, SEED] {
        assert!(
            !bytes.windows(secret.len()).any(|b| b == secret.as_bytes()),
            "database contains credential material"
        );
    }
    let (_restarted, url) = fixture.server("different guidance");
    assert_eq!(cli(&url, &["show", issue]), view);
    let api = http();
    let route = format!("{url}/v1/runs/{run_id}");
    let replay: Value = api
        .post(format!("{route}/finish"))
        .bearer_auth(&key)
        .json(&report)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(replay, run["result"]);
    let mut changed = report;
    changed["process"]["code"] = json!(0);
    assert_eq!(
        api.post(format!("{route}/finish"))
            .bearer_auth(&key)
            .json(&changed)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        api.get(format!("{route}/launch"))
            .bearer_auth(&key)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        api.post(format!("{route}/logs"))
            .bearer_auth(&key)
            .json(&run["logs"][0])
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(cli(&url, &["show", issue]), view);
}

#[test]
fn unacknowledged_claim_survives_restart_and_only_one_start_owner_wins() {
    let fixture = Fixture::new();
    let (first, url) = fixture.server("original guidance");
    let created = cli(&url, &["create", "--task", "inspect snapshot"]);
    let issue = created["issue_id"].as_str().unwrap();
    let assigned = assignment(&url);
    let id = assigned["run_id"].as_str().unwrap();
    assert_eq!(cli(&url, &["show", issue])["run"]["phase"], "assigned");
    drop(first);

    let (_restarted, url) = fixture.server("new guidance");
    assert!(assignment(&url) == assigned);
    let api = http();
    let key = assigned["run_key"].as_str().unwrap();
    let route = format!("{url}/v1/runs/{id}");
    let start = json!({"execution_id": Uuid::new_v4()});
    for wrong in [USER, RUNNER] {
        assert_eq!(
            api.post(format!("{route}/start"))
                .bearer_auth(wrong)
                .json(&start)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        api.get(format!("{url}/v1/issues/{issue}"))
            .bearer_auth(key)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        api.post(format!("{url}/v1/runs/{}/start", Uuid::new_v4()))
            .bearer_auth(key)
            .json(&start)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        api.get(format!("{route}/launch"))
            .bearer_auth(key)
            .send()
            .unwrap()
            .status(),
        409
    );
    for _ in 0..2 {
        assert_eq!(
            api.post(format!("{route}/start"))
                .bearer_auth(key)
                .json(&start)
                .send()
                .unwrap()
                .status(),
            204
        );
    }
    assert_eq!(
        api.post(format!("{route}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id": Uuid::new_v4()}))
            .send()
            .unwrap()
            .status(),
        409
    );
    let snapshot: Value = api
        .get(format!("{route}/launch"))
        .bearer_auth(key)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(snapshot["guidance"], "original guidance");
    let chunk = json!({"sequence":1,"stream":"stdout","text":"first","truncated":false});
    let append = |body: &Value| {
        api.post(format!("{route}/logs"))
            .bearer_auth(key)
            .json(body)
            .send()
            .unwrap()
            .status()
    };
    let mut gap = chunk.clone();
    gap["sequence"] = json!(2);
    assert_eq!(append(&gap), 409);
    assert_eq!(append(&chunk), 204);
    let mut conflict = chunk;
    conflict["text"] = json!("different");
    assert_eq!(append(&conflict), 409);
}

#[test]
fn successful_fixture_needs_no_usage_and_repeated_runs_get_fresh_workspaces() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let dirs = fixture.root.path().join("checkouts");
    let _runner = run_runner(
        &url,
        r#"
        test "$(cat fixture)" = "committed fixture"
        test ! -e previous-run
        touch previous-run
        echo "$PWD" >> "$1"
        echo success-marker
    "#,
        &[&dirs],
        None,
    );
    for _ in 0..2 {
        let created = cli(&url, &["create", "--task", "verify checkout"]);
        let issue = created["issue_id"].as_str().unwrap();
        wait_until(|| cli(&url, &["show", issue])["run"]["phase"] == "settled");
        let run = &cli(&url, &["show", issue])["run"];
        assert_eq!(run["result"]["process"]["code"], 0);
        assert_eq!(run["result"]["process"]["revision"], fixture.revision);
        assert!(run["result"]["usage"].is_null());
        assert_eq!(run["logs"][0]["text"], "success-marker\n");
    }
    let paths = fs::read_to_string(dirs).unwrap();
    let paths: Vec<_> = paths.lines().collect();
    assert_eq!(paths.len(), 2);
    assert_ne!(paths[0], paths[1]);
}
