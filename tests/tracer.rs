#[path = "tracer/activation.rs"]
mod activation;
#[path = "tracer/activity.rs"]
mod activity;
#[path = "tracer/agent_cutover.rs"]
mod agent_cutover;
#[path = "tracer/agent_daemon_cancel.rs"]
mod agent_daemon_cancel;
#[path = "tracer/blockers.rs"]
mod blockers;
#[path = "tracer/comments.rs"]
mod comments;
#[path = "tracer/declarations.rs"]
mod declarations;
#[path = "tracer/deployment.rs"]
mod deployment;
#[path = "tracer/discovery.rs"]
mod discovery;
#[path = "tracer/duplicates.rs"]
mod duplicates;
#[path = "tracer/execution_identity.rs"]
mod execution_identity;
#[path = "tracer/guidance.rs"]
mod guidance;
#[path = "tracer/health.rs"]
mod health;
#[path = "tracer/installed_acceptance.rs"]
mod installed_acceptance;
#[path = "tracer/integration_grant.rs"]
mod integration_grant;
#[path = "tracer/integration_issue_create.rs"]
mod integration_issue_create;
#[path = "tracer/integration_key.rs"]
mod integration_key;
#[path = "tracer/integration_proposal_review.rs"]
mod integration_proposal_review;
#[path = "tracer/integration_recovery_gate.rs"]
mod integration_recovery_gate;
#[path = "tracer/issue_create.rs"]
mod issue_create;
#[path = "tracer/issue_edit.rs"]
mod issue_edit;
#[path = "tracer/issue_labels.rs"]
mod issue_labels;
#[path = "tracer/issue_parking.rs"]
mod issue_parking;
#[path = "tracer/lifecycle_actions.rs"]
mod lifecycle_actions;
#[path = "tracer/member_access.rs"]
mod member_access;
#[path = "tracer/outstanding_claims.rs"]
mod outstanding_claims;
#[path = "tracer/owner_context.rs"]
mod owner_context;
#[path = "tracer/owner_journal.rs"]
mod owner_journal;
#[path = "tracer/owner_project_context.rs"]
mod owner_project_context;
#[path = "tracer/owner_resume.rs"]
mod owner_resume;
#[path = "tracer/parallel_delegated_gate.rs"]
mod parallel_delegated_gate;
#[path = "tracer/pending_cancel.rs"]
mod pending_cancel;
#[path = "tracer/policy.rs"]
mod policy;
#[path = "tracer/project_pause.rs"]
mod project_pause;
#[path = "tracer/proxy.rs"]
mod proxy;
#[path = "tracer/quarantine.rs"]
mod quarantine;
#[path = "tracer/reentry.rs"]
mod reentry;
#[path = "tracer/restore.rs"]
mod restore;
#[path = "tracer/routed_pr_evidence.rs"]
mod routed_pr_evidence;
#[path = "tracer/run_issue_watch.rs"]
mod run_issue_watch;
#[path = "tracer/runner_activity.rs"]
mod runner_activity;
#[path = "tracer/runner_multiple.rs"]
mod runner_multiple;
#[path = "tracer/runner_pickup.rs"]
mod runner_pickup;
#[path = "tracer/runner_registry.rs"]
mod runner_registry;
#[path = "tracer/self_development.rs"]
mod self_development;
#[path = "tracer/shutdown.rs"]
mod shutdown;
#[path = "tracer/state_agent_configuration.rs"]
mod state_agent_configuration;
#[path = "tracer/transitions.rs"]
mod transitions;
#[path = "tracer/two_project_pickup.rs"]
mod two_project_pickup;
#[path = "tracer/usage.rs"]
mod usage;
#[path = "tracer/usage_export.rs"]
mod usage_export;
#[path = "tracer/workflow_edit.rs"]
mod workflow_edit;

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
use shunt::workflow::WorkflowStateId;
use tempfile::TempDir;
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_shunt");
const USER: &str = "sk-shu-synthetic-direct-user-key";
const RUNNER: &str = "sk-shn-6767676767676767676767676767676767676767676767676767676767676767";
const EXTERNAL: &str = "sk-she-8c02db949e84cfac2bae0e4932beaeb6e65c2ff387127d9372efc03be9fd03b3";
const SEED: &str = "457d1b7507e44021b5f033beb0e628903f4dae2e9135231ea09784a5b94a0d71";
const WAIT: Duration = Duration::from_secs(15);

struct Process(Child);
impl Process {
    fn execution_id(&mut self) -> String {
        let stdout = self.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(BufReader::new(stdout).lines().next());
        });
        let nonce = rx
            .recv_timeout(WAIT)
            .expect("executor ID deadline")
            .expect("executor closed stdout before announcing its ID")
            .unwrap();
        Uuid::parse_str(&nonce).expect("executor announced an invalid ID");
        nonce
    }

    fn wait_for_exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "tracer process failed to exit");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

thread_local! {
    // Only the ignored operator rehearsal chooses an installed executable.
    static INSTALLED_BINARY: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn command() -> Command {
    let mut cmd = INSTALLED_BINARY.with(|path| {
        path.borrow()
            .as_ref()
            .map_or_else(|| Command::new(BIN), Command::new)
    });
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("SHUNT_PROJECT", "default");
    cmd
}

struct Fixture {
    root: TempDir,
    repo: PathBuf,
    db: PathBuf,
    revision: String,
}

fn select_fixture_workflow(url: &str, project: &str, workflow: &str) {
    let path = format!("{url}/v1/projects/{project}");
    let current: Value = http()
        .get(format!("{path}/pickup"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    if current["default_workflow_id"] != workflow {
        let response = http()
            .put(format!("{path}/default-workflow"))
            .bearer_auth(USER)
            .json(&json!({
                "base_revision":current["default_workflow_revision"],"workflow_id":workflow
            }))
            .send()
            .unwrap();
        assert!(
            response.status().is_success(),
            "select {workflow} for {project}: {} {}",
            response.status(),
            response.text().unwrap()
        );
    }
}

fn select_fixture_definition(url: &str, definition: &Path) {
    let graph: Value = serde_json::from_slice(&fs::read(definition).unwrap()).unwrap();
    select_fixture_workflow(url, "default", graph["id"].as_str().unwrap());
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
                .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+0000")
                .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+0000")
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
        self.server_at(guidance, "127.0.0.1:0")
    }

    fn server_at(&self, guidance: &str, listen: &str) -> (Process, String) {
        self.server_with_workflow(guidance, listen, None)
    }

    fn server_with_workflow(
        &self,
        guidance: &str,
        listen: &str,
        definition: Option<&Path>,
    ) -> (Process, String) {
        self.server_with_command(command(), guidance, listen, definition)
    }

    fn server_with_command(
        &self,
        cmd: Command,
        guidance: &str,
        listen: &str,
        definition: Option<&Path>,
    ) -> (Process, String) {
        if !self.db.exists() {
            self.provision_synthetic_credentials();
        }
        self.server_unprovisioned_with_command(cmd, guidance, listen, definition)
    }

    fn server_unprovisioned_with_command(
        &self,
        mut cmd: Command,
        guidance: &str,
        listen: &str,
        definition: Option<&Path>,
    ) -> (Process, String) {
        cmd.arg("serve");
        if let Some(path) = definition {
            cmd.arg("--workflow-definition").arg(path);
        }
        let mut child = Process(
            cmd.env("SHUNT_USER_KEY", USER)
                .env("SHUNT_SERVER_SEED", SEED)
                .args(["--listen", listen, "--database"])
                .arg(&self.db)
                .args(["--guidance", guidance])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout = child.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            if let Some(Ok(line)) = BufReader::new(stdout).lines().next() {
                let _ = tx.send(line);
            }
        });
        (child, rx.recv_timeout(WAIT).expect("server readiness"))
    }

    // Most tracers share one synthetic runner bearer. Provision it through the
    // owner API. The integration fixture installs the locator and verifier for
    // its synthetic bearer only after the server has stopped.
    fn provision_synthetic_credentials(&self) {
        let (mut server, url) =
            self.server_unprovisioned_with_command(command(), "", "127.0.0.1:0", None);
        register_fixture_runner(&url, RUNNER).unwrap();
        let provisioned: Value = http()
            .put(format!("{url}/v1/integrations/tracer/key"))
            .bearer_auth(USER)
            .json(&json!({"operation":"register","expected":null}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let grant_path = format!("{url}/v1/integrations/tracer/grant");
        let grant: Value = http()
            .get(&grant_path)
            .bearer_auth(USER)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        http().put(&grant_path).bearer_auth(USER)
           .json(&json!({"expected":grant["version"],"grant":{"scope":"selected","project_ids":["default"]}}))
           .send().unwrap().error_for_status().unwrap();
        rustix::process::kill_process(
            rustix::process::Pid::from_child(&server.0),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        assert!(server.wait_for_exit().success());
        let integration = Uuid::parse_str(provisioned["integration_id"].as_str().unwrap()).unwrap();
        let credential = Uuid::parse_str(provisioned["credential_id"].as_str().unwrap()).unwrap();
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &hex::decode(SEED).unwrap());
        let mut digest = ring::hmac::Context::with_key(&key);
        digest.update(b"shunt/integration-verifier/v1\0");
        digest.update(integration.as_bytes());
        digest.update(credential.as_bytes());
        digest.update(EXTERNAL.as_bytes());
        assert_eq!(
            Connection::open(&self.db)
                .unwrap()
                .execute(
                    "UPDATE integration_key SET verifier=?1,locator=?3 WHERE actor='tracer' AND credential_id=?2",
                    rusqlite::params![digest.sign().as_ref(), credential.to_string(),
                        ring::hmac::sign(&key,&[b"shunt/integration-locator/v1\0".as_slice(),EXTERNAL.as_bytes()].concat()).as_ref()],
                )
                .unwrap(),
            1
        );
    }
}

fn register_fixture_runner(url: &str, key: &str) -> reqwest::Result<Value> {
    http()
        .post(format!("{url}/v1/runners"))
        .bearer_auth(USER)
        .json(&json!({"name":"fixture runner","bearer":key}))
        .send()?
        .error_for_status()?
        .json()
}

fn cli(url: &str, args: &[&str]) -> Value {
    issue_cli(url, None, args)
}

fn default_issue_cli(url: &str, args: &[&str]) -> Value {
    issue_cli(url, Some("default"), args)
}

fn issue_cli(url: &str, project: Option<&str>, args: &[&str]) -> Value {
    let mut cmd = command();
    if let Some(project) = project {
        cmd.env("SHUNT_PROJECT", project);
    }
    let output = cmd
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(["issue"])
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

fn wait_until(condition: impl FnMut() -> bool) {
    wait_until_named("tracer", condition);
}

fn wait_until_named(phase: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {phase}");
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

fn allow_fixed_pair(url: &str, project: &str, state: &str) {
    let path = format!("{url}/v1/projects/{project}/states/{state}/agent-pairs");
    let response = http()
        .put(&path)
        .bearer_auth(USER)
        .json(&json!({"base_revision":0,"pairs":[shunt::protocol::FIXED_CHOICE]}))
        .send()
        .unwrap();
    assert!(
        response.status().is_success(),
        "configure pair for {project}/{state}: {}",
        response.text().unwrap()
    );
}

fn runner_command(url: &str) -> Command {
    let mut cmd = command();
    // Deliberately give the daemon unused server credentials to test the child environment allowlist.
    cmd.env("SHUNT_EXTERNAL_KEY", EXTERNAL)
        .env("SHUNT_USER_KEY", USER)
        .env("SHUNT_API_KEY", RUNNER)
        .env("SHUNT_SERVER", url)
        .args(["runner"]);
    cmd
}

fn run_runner(url: &str, shell: &str, args: &[&Path]) -> Process {
    Process(
        runner_command(url)
            .args(["--", "/bin/sh", "-ec", shell, "fixture"])
            .args(args)
            .spawn()
            .unwrap(),
    )
}

fn sse_stream(
    route: &str,
    key: &str,
    deadline: Duration,
) -> BufReader<reqwest::blocking::Response> {
    // A request timeout covers the entire response body, including gaps between SSE data frames.
    BufReader::new(
        http()
            .get(route)
            .bearer_auth(key)
            .timeout(deadline)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap(),
    )
}

fn declare_fixture_repository(url: &str, repo: &Path, reference: &str, checkout_dir: &str) {
    http()
        .put(format!("{url}/v1/projects/default/context/items/{}", Uuid::new_v4()))
        .bearer_auth(USER)
        .json(&json!({
            "base_revision":0,
            "item":{"name":"fixture-repository","position":0,"scope":{"scope":"project","project_id":"default"},
                "payload":{"kind":"repository","source":repo,"reference":reference,"checkout_dir":checkout_dir}}
        }))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn frame(input: &mut impl BufRead) -> Value {
    for line in input.lines() {
        if let Some(data) = line.unwrap().strip_prefix("data:") {
            return serde_json::from_str(data).unwrap();
        }
    }
    panic!("stream ended before expected data")
}

#[test]
fn real_cli_runner_executor_survive_lost_delivery_and_acknowledgements() {
    use declarations::{agent_history, install_agent_policy};

    let fixture = Fixture::new();
    let (server, url) = fixture.server("verify the fixture");
    declare_fixture_repository(&url, &fixture.repo, "main", "source");
    install_agent_policy(&url);
    let proxy = proxy::Proxy::start(url.clone());
    let fixture_usage = json!({"input_tokens":13, "cache_write_tokens":-3, "model":"synthetic",
        "effort":"unsupported", "effort_applied":false, "scope":"cumulative_provider_total", "provider":"fixture"});
    let usage_input = fixture.root.path().join("usage-input.json");
    fs::write(&usage_input, fixture_usage.to_string()).unwrap();
    let invocations = fixture.root.path().join("invocations");
    let runner = run_runner(
        &proxy.url,
        r#"
        test "$(cat source/fixture)" = "committed fixture"
        test -z "${SHUNT_EXTERNAL_KEY-}${SHUNT_USER_KEY-}${SHUNT_RUNNER_KEY-}${SHUNT_SERVER_SEED-}"
        if test -r "/proc/$PPID/environ"; then
            ! tr '\000' '\n' < "/proc/$PPID/environ" | grep -qE '^SHUNT_(USER_KEY|RUNNER_KEY|EXTERNAL_KEY|SERVER_SEED|API_KEY)=' || exit 90
            ! tr '\000' '\n' < "/proc/$PPID/cmdline" | grep -qxE 'sk-shr-[0-9a-f]{64}' || exit 91
        fi
        input=$(cat)
        case "$input" in *run_key*) exit 92;; esac
        case "$input" in *"verify the fixture"*) :;; *) exit 93;; esac
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        echo "$PWD" >> "$1"
        cp "$2" "$SHUNT_USAGE_FILE"
        echo tracer-log-marker
        exit 7
    "#,
        &[&invocations, &usage_input],
    );
    proxy
        .connected
        .recv_timeout(WAIT)
        .expect("runner connected before create");
    let request_id = Uuid::new_v4().to_string();
    let args = [
        "create",
        "--title",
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
    let (run_id, key, report) = {
        let t = proxy.traffic.lock().unwrap();
        assert_eq!(t.streams, 3);
        assert_eq!(t.availability.len(), 2);
        assert_ne!(
            t.availability[0]["generation"],
            t.availability[1]["generation"]
        );
        for field in ["workflow", "state"] {
            assert_eq!(t.availability[0][field], t.availability[1][field]);
        }
        assert_eq!(t.registrations.len(), 2);
        assert_eq!(t.registrations[0], t.registrations[1]);
        let a = &t.registrations[0];
        assert_eq!(
            a.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["effort", "model", "run_id", "run_key"]
        );
        assert_eq!(a["model"], "local-command");
        assert_eq!(a["effort"], "fixed");
        assert_eq!(t.launches, 1);
        for operation in ["agent-launches", "start", "claims", "logs", "finish"] {
            assert_eq!(t.writes[operation].len(), 2);
            assert_eq!(t.writes[operation][0], t.writes[operation][1]);
        }
        (
            a["run_id"].as_str().unwrap().to_owned(),
            a["run_key"].as_str().unwrap().to_owned(),
            t.writes["finish"][0].clone(),
        )
    };
    wait_until(|| agent_history(&url, &run_id)["stop_pending"] == false);
    let view = cli(&url, &["show", issue]);
    let run = agent_history(&url, &run_id);
    assert_eq!(run["run_id"], run_id);
    assert_eq!(run["claims"].as_array().unwrap().len(), 1);
    assert_eq!(run["claims"][0]["issue_id"], issue);
    assert_eq!(run["claims"][0]["outcome"], "stalled");
    assert!(view["claim"].is_null());
    assert_eq!(view["strikes"], 1);
    assert_eq!(view["title"], "task from CLI");
    assert_eq!(run["logs"].as_array().unwrap().len(), 1);
    assert_eq!(run["logs"][0]["text"], "tracer-log-marker\n");
    assert_eq!(
        run["settlement"]["process"],
        json!({"status":"exited","code":7,"checkouts":[{"checkout_dir":"source","commit":fixture.revision}]})
    );
    assert_eq!(run["settlement"]["outcome"], "stalled");
    assert_eq!(view["workflow_state"], WorkflowStateId::IMPLEMENT.as_str());
    assert_eq!(run["state"], WorkflowStateId::IMPLEMENT.as_str());
    let usage = &run["settlement"]["usage"];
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
    assert!(!run.to_string().contains(&key));
    drop(runner);
    drop(proxy);
    drop(server);

    let db = Connection::open(&fixture.db).unwrap();
    for (query, count) in [
        ("SELECT count(*) FROM issues", 1),
        ("SELECT count(*) FROM runs WHERE receipt IS NOT NULL", 1),
        ("SELECT count(*) FROM run_logs", 1),
        ("SELECT count(*) FROM claims", 1),
        (
            "SELECT count(*) FROM activity WHERE kind='agent_registered'",
            1,
        ),
        (
            "SELECT count(*) FROM activity WHERE kind='agent_started'",
            1,
        ),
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
    assert_eq!(replay, run["settlement"]);
    let execution = report["execution_id"].clone();
    let mut wrong_owner = report.clone();
    wrong_owner["execution_id"] = json!(Uuid::new_v4());
    assert_eq!(
        api.post(format!("{route}/finish"))
            .bearer_auth(&key)
            .json(&wrong_owner)
            .send()
            .unwrap()
            .status(),
        403
    );
    let mut changed = report;
    changed["report"]["process"]["code"] = json!(0);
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
            .query(&[("execution_id", execution.as_str().unwrap())])
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        api.post(format!("{route}/logs"))
            .bearer_auth(&key)
            .json(&json!({"execution_id":execution,"report":run["logs"][0]}))
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(cli(&url, &["show", issue]), view);
    assert_eq!(agent_history(&url, &run_id), run);
    let projection = cli(&url, &["usage", issue, "--run", &run_id]);
    assert_eq!(
        projection,
        json!({"issue_id":issue,"run_id":run_id,"phase":"settled","usage_scope":"agent_run","usage":usage})
    );
    let read_usage = |issue: &str, credential: &str| {
        api.get(format!("{url}/v1/issues/{issue}/runs/{run_id}/usage"))
            .bearer_auth(credential)
            .send()
            .unwrap()
    };
    for credential in [&key[..], RUNNER, EXTERNAL] {
        let denied = read_usage(issue, credential);
        assert_eq!(denied.status(), 403);
        assert!(!denied.text().unwrap().contains("cumulative_provider_total"));
    }
    assert_eq!(read_usage(&Uuid::new_v4().to_string(), USER).status(), 404);
}

#[test]
fn unacknowledged_claim_survives_restart_and_only_one_start_owner_wins() {
    use declarations::{
        agent_history, availability_stream, claim_fixture, install_agent_policy, register,
    };

    let fixture = Fixture::new();
    let (first, url) = fixture.server("original guidance");
    install_agent_policy(&url);
    let created = cli(&url, &["create", "--title", "inspect snapshot"]);
    let issue = created["issue_id"].as_str().unwrap();
    let request = Uuid::new_v4();
    let mut stream = availability_stream(&url, WAIT);
    let available = frame(&mut stream);
    let assigned: Value = register(&url, request, &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let id = assigned["run_id"].as_str().unwrap();
    let before_restart = cli(&url, &["show", issue]);
    assert_eq!(
        before_restart["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert!(before_restart["claim"].is_null());
    let registration = agent_history(&url, id);
    assert_eq!(registration["claims"], json!([]));
    assert!(registration["activity_cutoff"].is_null());
    drop(stream);
    drop(first);

    let (_restarted, url) = fixture.server("new guidance");
    let stream = availability_stream(&url, WAIT);
    let mut resumed = available;
    resumed["generation"] = json!(declarations::generation(stream.get_ref()));
    let replay: Value = register(&url, request, &resumed)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(replay, assigned);
    assert_eq!(agent_history(&url, id), registration);
    assert_eq!(cli(&url, &["show", issue]), before_restart);
    let api = http();
    let key = assigned["run_key"].as_str().unwrap();
    let route = format!("{url}/v1/runs/{id}");
    let execution = Uuid::new_v4();
    let start = json!({"execution_id": execution});
    let wrong_encoding = key.to_uppercase();
    for wrong in [USER, RUNNER, wrong_encoding.as_str()] {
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
            .query(&[("execution_id", execution)])
            .bearer_auth(key)
            .send()
            .unwrap()
            .status(),
        403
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
    let losing_execution = Uuid::new_v4();
    assert_eq!(
        api.post(format!("{route}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id": losing_execution}))
            .send()
            .unwrap()
            .status(),
        403
    );
    let snapshot: Value = api
        .get(format!("{route}/launch"))
        .query(&[("execution_id", execution)])
        .bearer_auth(key)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(snapshot["launch"]["guidance"], "original guidance");
    let chunk = json!({"sequence":1,"stream":"stdout","text":"first","truncated":false});
    let claim = claim_fixture(&url, id, key, execution);
    let before = cli(&url, &["show", issue]);
    for (path, body) in [
        ("logs", chunk.clone()),
        (
            "finish",
            json!({"process":{"status":"exited","code":0,"checkouts":[]},"usage":null}),
        ),
    ] {
        let post = |value: &Value| {
            api.post(format!("{route}/{path}"))
                .bearer_auth(key)
                .json(value)
                .send()
                .unwrap()
                .status()
        };
        assert_eq!(
            post(&json!({"execution_id":losing_execution,"report":body})),
            403
        );
        assert_eq!(post(&body), 422);
        assert_eq!(post(&json!({"report":body})), 422);
    }
    let action = |body: Value| {
        api.post(format!("{url}/v1/agents/{id}/claims/{claim}/action"))
            .bearer_auth(key)
            .json(&body)
            .send()
            .unwrap()
            .status()
    };
    let body = json!({"action":"complete","body":{"base_version":before["version"],"workflow_revision":before["workflow_revision"]}});
    assert_eq!(action(body.clone()), 422);
    assert_eq!(
        action(json!({"execution_id":execution,"action":"complete",
            "body":{"base_version":before["version"]}})),
        422
    );
    let mut wrong = body;
    wrong["execution_id"] = json!(losing_execution);
    assert_eq!(action(wrong), 403);
    assert_eq!(cli(&url, &["show", issue]), before);
    let append = |body: &Value| {
        api.post(format!("{route}/logs"))
            .bearer_auth(key)
            .json(&json!({"execution_id":start["execution_id"],"report":body}))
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

fn fail_activity(db: &Path, kind: &str) {
    // The final event insert takes place after the other changes in the same transaction.
    Connection::open(db)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER injected_failure AFTER INSERT ON activity WHEN NEW.kind='{kind}' BEGIN
            SELECT RAISE(ABORT, 'synthetic write failure');
         END;"
        ))
        .unwrap();
}

#[test]
fn failed_claim_commits_no_claim_or_activity() {
    use declarations::{agent_history, connect_work, install_agent_policy, launch_fixture};

    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let created = cli(&url, &["create", "--title", "transactional claim"]);
    let issue = created["issue_id"].as_str().unwrap();
    install_agent_policy(&url);
    let (stream, offer) = launch_fixture(&url);
    let id = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    quarantine::post(
        &format!("{url}/v1/runs/{id}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let queue: Value = http()
        .get(format!("{url}/v1/agents/{id}/queue"))
        .bearer_auth(key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue[0]["issue"], issue);
    let body = json!({"execution_id":execution,"request":Uuid::new_v4(),"candidate":queue[0]});
    let claim =
        |url: &str| quarantine::post(&format!("{url}/v1/agents/{id}/claims"), key, body.clone());
    let declaration =
        serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap();
    let before = cli(&url, &["show", issue]);
    drop(stream);
    drop(server);
    fail_activity(&fixture.db, "issue_claimed");

    let (server, url) = fixture.server("");
    let stream = connect_work(&url, RUNNER, &declaration, WAIT)
        .error_for_status()
        .unwrap();
    quarantine::post(
        &format!("{url}/v1/runs/{id}/ownership"),
        RUNNER,
        json!({"execution_id":execution,"observation":"live"}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(claim(&url).status(), 500);
    assert_eq!(cli(&url, &["show", issue]), before);
    assert_eq!(agent_history(&url, id)["claims"], json!([]));
    drop(stream);
    drop(server);
    let db = Connection::open(&fixture.db).unwrap();
    for check in [
        "SELECT count(*) FROM claims",
        "SELECT count(*) FROM activity WHERE kind='issue_claimed'",
    ] {
        assert_eq!(db.query_row(check, [], |r| r.get::<_, i32>(0)).unwrap(), 0);
    }
    db.execute_batch("DROP TRIGGER injected_failure").unwrap();
    drop(db);

    let (_server, url) = fixture.server("");
    let _stream = connect_work(&url, RUNNER, &declaration, WAIT)
        .error_for_status()
        .unwrap();
    let committed: String = claim(&url).error_for_status().unwrap().json().unwrap();
    assert_eq!(claim(&url).json::<String>().unwrap(), committed);
    assert_eq!(cli(&url, &["show", issue])["claim"]["id"], committed);
    assert_eq!(
        agent_history(&url, id)["claims"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn failed_settlement_rolls_back_usage_receipt_and_issue_accounting() {
    use declarations::{agent_history, claim_fixture, install_agent_policy, launch_fixture};

    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let created = cli(&url, &["create", "--title", "transactional finish"]);
    let issue = created["issue_id"].as_str().unwrap();
    install_agent_policy(&url);
    let (stream, a) = launch_fixture(&url);
    let key = a["run_key"].as_str().unwrap();
    let id = a["run_id"].as_str().unwrap();
    let api = http();
    let execution = Uuid::new_v4();
    let route = format!("/v1/runs/{id}");
    assert_eq!(
        api.post(format!("{url}{route}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id":execution}))
            .send()
            .unwrap()
            .status(),
        204
    );
    let claim = claim_fixture(&url, id, key, execution);
    let before = cli(&url, &["show", issue]);
    drop(stream);
    drop(server);
    fail_activity(&fixture.db, "run_finished");
    let (server, url) = fixture.server("");
    let report = json!({"process":{"status":"exited","code":7,"checkouts":[]},
        "usage":{"input_tokens":11,"output_tokens":0,"scope":"per_attempt"}});
    let finish = |url: &str, key: &str, body: &Value| {
        api.post(format!("{url}{route}/finish"))
            .bearer_auth(key)
            .json(&json!({"execution_id":execution,"report":body}))
            .send()
            .unwrap()
    };
    let mut oversized = report.clone();
    oversized["usage"] = json!({"raw":"x".repeat(shunt::protocol::USAGE_LIMIT)});
    assert_eq!(finish(&url, key, &oversized).status(), 422);
    assert!(agent_history(&url, id)["settlement"].is_null());
    assert_eq!(finish(&url, key, &report).status(), 500);
    assert_eq!(cli(&url, &["show", issue]), before);
    assert!(agent_history(&url, id)["settlement"].is_null());
    assert!(agent_history(&url, id)["claims"][0]["outcome"].is_null());
    drop(server);

    let db = Connection::open(&fixture.db).unwrap();
    assert_eq!(db.query_row("SELECT count(*) FROM runs WHERE execution_id IS NOT NULL AND receipt IS NULL AND finish IS NULL",[], |r| r.get::<_, i32>(0)).unwrap(),1);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM activity WHERE kind='run_finished'",
            [],
            |r| r.get::<_, i32>(0)
        )
        .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER injected_failure").unwrap();
    drop(db);

    let (_server, url) = fixture.server("");
    let receipt: Value = finish(&url, key, &report)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(receipt["usage"]["input_tokens"], 11);
    assert_eq!(receipt["usage"]["output_tokens"], 0);
    assert!(
        receipt["usage"]["cache_read_tokens"].is_null()
            && receipt["usage"]["cache_write_tokens"].is_null()
    );
    assert_eq!(receipt["usage"]["scope"], "per_attempt");
    assert_eq!(receipt, finish(&url, key, &report).json::<Value>().unwrap());
    let after = cli(&url, &["show", issue]);
    assert_eq!(
        after["strikes"].as_i64(),
        Some(before["strikes"].as_i64().unwrap() + 1)
    );
    let history = agent_history(&url, id);
    assert_eq!(history["claims"][0]["id"], claim);
    assert_eq!(history["claims"][0]["outcome"], "stalled");
    assert_eq!(history["settlement"], receipt);
    let mut changed_usage = report.clone();
    changed_usage["usage"]["input_tokens"] = json!(12);
    assert_eq!(finish(&url, key, &changed_usage).status(), 403);
    assert_eq!(finish(&url, USER, &report).status(), 403);
    assert_eq!(cli(&url, &["show", issue]), after);
}

#[test]
fn checkout_failure_is_observable_without_executing_a_new_branch_tip() {
    use declarations::{agent_history, install_agent_policy, launch_fixture};

    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    declare_fixture_repository(&url, &fixture.repo, &fixture.revision, "source");
    install_agent_policy(&url);
    let created = cli(&url, &["create", "--title", "keep the frozen commit"]);
    let issue = created["issue_id"].as_str().unwrap();
    let (_stream, registered) = launch_fixture(&url);
    let run = registered["run_id"].as_str().unwrap();
    // Rewrite the only branch to an unrelated root. A normal clone cannot fetch the old pin.
    for args in [
        &["checkout", "--orphan", "replacement"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "replacement",
        ],
        &["branch", "-M", "main"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&fixture.repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let marker = fixture.root.path().join("should-never-exist");
    let mut executor = blockers::run_executor(&url, &registered, "touch \"$1\"", &[&marker]);
    let execution = executor.execution_id();
    assert!(executor.wait_for_exit().success());
    let view = agent_history(&url, run);
    assert_eq!(view["claims"], json!([]));
    assert_eq!(view["stop_pending"], true);
    let result = &view["settlement"];
    assert_eq!(result["outcome"], "launch_failed");
    assert_eq!(result["process"]["status"], "launch_failed");
    assert!(cli(&url, &["show", issue])["claim"].is_null());
    quarantine::stop(&url, run, &execution);
    assert_eq!(agent_history(&url, run)["stop_pending"], false);
    let error = result["process"]["error"].as_str().unwrap();
    assert!(error.contains(&fixture.revision) && error.contains("unavailable"));
    assert!(!marker.exists());
}

#[test]
fn in_flight_append_and_cross_run_credentials_cannot_change_settled_work() {
    use std::io::Write;
    use std::net::TcpStream;

    use declarations::{agent_history, install_agent_policy, launch_fixture};

    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    install_agent_policy(&url);
    let create = |task| {
        cli(&url, &["create", "--title", task])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first_issue = create("first run");
    let second_issue = create("second run");
    let api = http();
    let start = |route: &str, key: &str| {
        let execution = Uuid::new_v4();
        api.post(format!("{route}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id":execution}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        execution
    };
    let log_chunk = |route: &str, key: &str, execution: Uuid, seq, marker| {
        api.post(format!("{route}/logs"))
            .bearer_auth(key)
            .json(&json!({"execution_id":execution,"report":{"sequence":seq, "stream":"stdout", "text":marker,"truncated":false}}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let claim_issue =
        |run: &str, key: &str, execution: Uuid, issue: &str| {
            let queue: Vec<Value> = api
                .get(format!("{url}/v1/agents/{run}/queue"))
                .query(&[("execution_id", execution)])
                .bearer_auth(key)
                .send()
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            let candidate = queue
                .iter()
                .find(|candidate| candidate["issue"] == issue)
                .unwrap();
            api.post(format!("{url}/v1/agents/{run}/claims")).bearer_auth(key)
            .json(&json!({"execution_id":execution,"request":Uuid::new_v4(),"candidate":candidate}))
            .send().unwrap().error_for_status().unwrap();
        };
    let (stream, first) = launch_fixture(&url);
    let run = first["run_id"].as_str().unwrap();
    let key = first["run_key"].as_str().unwrap();
    let route = format!("{url}/v1/runs/{run}");
    let execution = start(&route, key);
    claim_issue(run, key, execution, &first_issue);
    for seq in [1, 1, 2] {
        log_chunk(&route, key, execution, seq, format!("first-{seq}"));
    }
    let late_body =
        json!({"execution_id":execution,"report":{"sequence":3, "stream":"stderr", "text":"late write", "truncated":false}})
            .to_string();
    let mut pending = TcpStream::connect(url.strip_prefix("http://").unwrap()).unwrap();
    pending.set_read_timeout(Some(WAIT)).unwrap();
    write!(pending, "POST /v1/runs/{run}/logs HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",late_body.len()).unwrap();
    let mut ack = BufReader::new(pending.try_clone().unwrap());
    let mut line = String::new();
    ack.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 100"));
    line.clear();
    ack.read_line(&mut line).unwrap();
    assert_eq!(line, "\r\n");
    let report = json!({"process":{"status":"exited","code":0,"checkouts":[]},"usage":null});
    api.post(format!("{route}/finish"))
        .bearer_auth(key)
        .json(&json!({"execution_id":execution,"report":report}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    api.post(format!("{route}/ownership"))
        .bearer_auth(RUNNER)
        .json(&json!({"execution_id":execution,"observation":"stopped"}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let before = agent_history(&url, run);
    assert_eq!(before["claims"][0]["issue_id"], first_issue);
    pending.write_all(late_body.as_bytes()).unwrap();
    line.clear();
    ack.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 403"));

    drop(stream);
    let (_stream, second) = launch_fixture(&url);
    let second_run = second["run_id"].as_str().unwrap();
    let second_key = second["run_key"].as_str().unwrap();
    let next = format!("{url}/v1/runs/{}", second["run_id"].as_str().unwrap());
    let second_execution = start(&next, second_key);
    claim_issue(second_run, second_key, second_execution, &second_issue);
    assert_eq!(api.post(format!("{next}/logs")).bearer_auth(second_key)
        .json(&json!({"execution_id":execution,"report":{"sequence":1,"stream":"stdout","text":"stale","truncated":false}}))
        .send().unwrap().status(),403);
    for (route, key, execution) in [
        (&route, second_key, execution),
        (&next, key, second_execution),
    ] {
        assert_eq!(
            api.get(format!("{route}/launch"))
                .query(&[("execution_id", execution)])
                .bearer_auth(key)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        api.get(format!("{next}/launch"))
            .query(&[("execution_id", second_execution)])
            .bearer_auth(second_key)
            .send()
            .unwrap()
            .status(),
        200
    );
    for seq in [1, 1, 2] {
        log_chunk(
            &next,
            second_key,
            second_execution,
            seq,
            format!("second-{seq}"),
        );
    }
    assert_eq!(agent_history(&url, run), before);
    let second_view = agent_history(&url, second_run);
    assert_eq!(second_view["claims"][0]["issue_id"], second_issue);
    for (view, prefix) in [(&before, "first"), (&second_view, "second")] {
        let logs = view["logs"].as_array().unwrap();
        assert_eq!(logs.len(), 2);
        for (index, chunk) in logs.iter().enumerate() {
            let seq = index + 1;
            assert_eq!(chunk["sequence"], seq);
            assert_eq!(chunk["text"], format!("{prefix}-{seq}"));
        }
    }
}

#[test]
fn live_executor_reports_after_server_outage_and_releases_slot() {
    use declarations::{agent_history, install_agent_policy};

    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let gate = f.root.path().join("release");
    let invocations = f.root.path().join("invocations");
    let done = f.root.path().join("command-exited");
    let next_gate = f.root.path().join("release-next");
    let usage = f.root.path().join("usage.json");
    fs::write(&usage, r#"{"input_tokens":11}"#).unwrap();
    let _runner = run_runner(
        &url,
        r#"
        cat >/dev/null
        if test -e "$1"; then
            index=-1
            gate="$5"
        else
            index=0
            gate="$2"
        fi
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --argjson index "$index" '.[$index]')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        echo "$PWD" >> "$1"
        printf '%s\n' "$SHUNT_AGENT_RUN" > "$1.$index.tmp"
        mv "$1.$index.tmp" "$1.$index"
        while test ! -e "$gate"; do sleep 0.02; done
        cp "$4" "$SHUNT_USAGE_FILE"
        echo outage-marker
        echo error-marker >&2
        touch "$3"
    "#,
        &[&invocations, &gate, &done, &usage, &next_gate],
    );
    let first = cli(&url, &["create", "--title", "survive outage"]);
    let first_id = first["issue_id"].as_str().unwrap();
    let recorded = |index: &str, phase: &str| {
        let path = invocations.with_extension(index);
        wait_until_named(phase, || path.exists());
        fs::read_to_string(path).unwrap().trim().to_owned()
    };
    let first_run = recorded("0", "the first claim marker before the outage");
    let running = cli(&url, &["show", first_id]);
    assert_eq!(
        running["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    assert_eq!(running["status"], "claimed");
    assert_eq!(running["claim"]["run_id"], first_run);
    let running_agent = agent_history(&url, &first_run);
    assert!(running_agent["settlement"].is_null());
    assert_eq!(running_agent["stop_pending"], true);
    let second = cli(&url, &["create", "--title", "use released slot"]);
    let second_id = second["issue_id"].as_str().unwrap();
    assert!(cli(&url, &["show", second_id])["claim"].is_null());
    drop(server);
    fs::write(&gate, "").unwrap();
    wait_until_named(
        "the first command exit marker while the server is down",
        || done.exists(),
    );
    // With loopback disconnected the original four sends exhausted their
    // 100/200/400 ms backoffs in under one second.
    thread::sleep(Duration::from_secs(2));
    fs::write(&usage, r#"{"input_tokens":19}"#).unwrap();
    let (_server, restarted) = f.server_at("", url.strip_prefix("http://").unwrap());
    assert_eq!(restarted, url);
    let second_run = recorded("-1", "the second claim marker after server restart");
    assert_ne!(first_run, second_run);
    // Existing claims can finish with routing disabled. Prevent a third
    // launch that would otherwise be eligible after the second stall.
    http().put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&json!({"base_revision":2,"source":"package shunt.routing\ndestination := {\"kind\":\"external_actor\",\"actor\":\"tracer\"}"}))
        .send().unwrap().error_for_status().unwrap();
    fs::write(&next_gate, "").unwrap();
    let settled = |run: &str, phase: &str| {
        wait_until_named(phase, || {
            let history = agent_history(&url, run);
            history["settlement"].is_object() && history["stop_pending"] == false
        });
        agent_history(&url, run)
    };
    let first = settled(&first_run, "settlement and verified stop of the first run");
    let second = settled(
        &second_run,
        "settlement and verified stop of the second run",
    );
    assert_eq!(first["claims"][0]["issue_id"], first_id);
    assert_eq!(second["claims"][0]["issue_id"], second_id);
    assert_eq!(first["settlement"]["usage"]["input_tokens"], 11);
    assert_eq!(second["settlement"]["usage"]["input_tokens"], 19);
    for (view, issue) in [(&first, first_id), (&second, second_id)] {
        assert_eq!(view["state"], WorkflowStateId::IMPLEMENT.as_str());
        assert!(cli(&url, &["show", issue])["claim"].is_null());
        assert_eq!(view["claims"][0]["outcome"], "stalled");
        assert_eq!(view["settlement"]["outcome"], "stalled");
        assert_eq!(view["settlement"]["process"]["code"], 0);
        let logs = view["logs"].as_array().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0]["text"], "outage-marker\n");
        assert_eq!(logs[1]["text"], "error-marker\n");
    }
    let dirs = fs::read_to_string(invocations).unwrap();
    let dirs: Vec<_> = dirs.lines().collect();
    assert_eq!(dirs.len(), 2);
    assert_ne!(dirs[0], dirs[1]);
}

#[test]
fn settled_history_reopens_when_declared_branch_repository_disappears() {
    use declarations::{agent_history, install_agent_policy, launch_fixture};

    let f = Fixture::new();
    let (server, url) = f.server("");
    declare_fixture_repository(&url, &f.repo, "main", "source");
    install_agent_policy(&url);
    let created = cli(&url, &["create", "--title", "retain history"]);
    let id = created["issue_id"].as_str().unwrap();
    let (stream, registered) = launch_fixture(&url);
    let run = registered["run_id"].as_str().unwrap();
    let mut executor = blockers::run_executor(
        &url,
        &registered,
        r#"cat >/dev/null
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        issue=$(printf '%s' "$candidate" | jq -er .issue)
        version=$(printf '%s' "$candidate" | jq -er .version)
        "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
        echo history-marker
        "#,
        &[],
    );
    let execution = executor.execution_id();
    assert!(executor.wait_for_exit().success());
    quarantine::stop(&url, run, &execution);
    let history = agent_history(&url, run);
    assert_eq!(history["claims"][0]["issue_id"], id);
    assert_eq!(history["settlement"]["outcome"], "progress");
    assert_eq!(history["logs"][0]["text"], "history-marker\n");
    assert_eq!(history["stop_pending"], false);
    let before = cli(&url, &["show", id]);
    drop(stream);
    drop(server);
    fs::rename(&f.repo, f.root.path().join("offline-repository")).unwrap();
    let (_restarted, url) = f.server("");
    assert_eq!(cli(&url, &["show", id]), before);
    assert_eq!(agent_history(&url, run), history);
    let waiting = cli(&url, &["create", "--title", "hold unresolved repository"]);
    let waiting_id = waiting["issue_id"].as_str().unwrap();
    let (_stream, pending) = launch_fixture(&url);
    let pending_run = pending["run_id"].as_str().unwrap();
    let start = http()
        .post(format!("{url}/v1/runs/{pending_run}/start"))
        .bearer_auth(pending["run_key"].as_str().unwrap())
        .json(&json!({"execution_id":Uuid::new_v4()}))
        .send()
        .unwrap();
    assert_eq!(start.status(), 409);
    let held = cli(&url, &["show", waiting_id]);
    assert_eq!(held["status"], "repository_unavailable");
    assert!(held["claim"].is_null());
    assert!(agent_history(&url, pending_run)["admitted_at"].is_null());
}

#[cfg(target_os = "linux")]
#[path = "tracer/runner_restart_recovery.rs"]
mod runner_restart_recovery;

#[cfg(target_os = "linux")]
#[path = "tracer/supervision.rs"]
mod supervision;

#[cfg(target_os = "linux")]
#[path = "tracer/inherited_output.rs"]
mod inherited_output;

#[test]
fn server_checks_typed_bearers_against_the_requested_role() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let issue = cli(&url, &["create", "--title", "typed bearer fixture"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let actions = |key: &str| {
        let mut cmd = command();
        cmd.env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &url)
            .args(["issue", "actions", &issue]);
        cmd
    };
    let verify_actions = |output: std::process::Output, path: &str, key: &str| {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let view: Value = serde_json::from_slice(&output.stdout).unwrap();
        let http_view = http()
            .get(format!("{url}{path}"))
            .bearer_auth(key)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap();
        assert_eq!(view, http_view);
        assert_eq!(view["issue_id"], issue);
        view
    };
    let owner_view = verify_actions(
        actions(USER).output().unwrap(),
        &format!("/v1/issues/{issue}/workflow"),
        USER,
    );
    assert!(owner_view["route_decision"].is_null());
    let actor_view = verify_actions(
        actions(EXTERNAL).output().unwrap(),
        &format!("/v1/issues/{issue}/workflow"),
        EXTERNAL,
    );
    for view in [owner_view, actor_view] {
        assert!(view.get("task").is_none());
        assert!(view.get("has_effective_blocker").is_none());
    }

    declarations::install_agent_policy(&url);
    let agent = blockers::Agent::start(&url);
    assert!(agent.key().starts_with("sk-shr-"));
    let execution = agent.execution.to_string();
    let scoped = format!(
        "{url}/v1/issues/{issue}?run_id={}&execution_id={execution}",
        agent.id()
    );

    let agent_actions = || {
        let mut cmd = actions(agent.key());
        cmd.env("SHUNT_AGENT_RUN", agent.id())
            .env("SHUNT_AGENT_EXECUTION", &execution);
        cmd
    };
    let unclaimed = agent_actions().output().unwrap();
    assert!(!unclaimed.status.success());
    assert!(String::from_utf8_lossy(&unclaimed.stderr).contains("HTTP 403"));
    agent.claim(&url, &issue);
    let agent_view = verify_actions(
        agent_actions().output().unwrap(),
        &format!(
            "/v1/agents/{}/issues/{issue}/workflow?execution_id={execution}",
            agent.id()
        ),
        agent.key(),
    );
    assert_eq!(agent_view["task"], "typed bearer fixture");
    assert_eq!(agent_view["has_effective_blocker"], false);
    assert!(agent_view.get("route_decision").is_none());
    for (path, valid, invalid) in [
        (
            format!("{url}/v1/issues/{issue}"),
            USER,
            "sk-shu-placeholder",
        ),
        (
            format!("{url}/v1/issues/{issue}/workflow"),
            EXTERNAL,
            "sk-she-placeholder",
        ),
        (
            format!("{url}/v1/runner/holds"),
            RUNNER,
            "sk-shn-placeholder",
        ),
        (scoped, agent.key(), "sk-shr-placeholder"),
    ] {
        for (key, expected) in [(valid, 200), (invalid, 403)] {
            assert_eq!(
                http().get(&path).bearer_auth(key).send().unwrap().status(),
                expected
            );
        }
    }
    assert_eq!(
        http()
            .get(format!("{url}/v1/issues/{issue}"))
            .bearer_auth(EXTERNAL)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        http()
            .get(format!("{url}/v1/runner/holds"))
            .bearer_auth(USER)
            .send()
            .unwrap()
            .status(),
        403
    );
}

#[test]
fn server_rejects_untyped_or_wrong_kind_provisioning_without_echoing_keys() {
    let fixture = Fixture::new();
    const NAME: &str = "SHUNT_USER_KEY";
    const PREFIX: &str = "sk-shu-";
    for value in [
        "synthetic-no-prefix",
        "sk-shn-synthetic-wrong-kind",
        PREFIX,
        &format!("{PREFIX}synthetic-unsafe\nvalue"),
    ] {
        let mut server = Process(
            command()
                .env("SHUNT_SERVER_SEED", SEED)
                .env("SHUNT_USER_KEY", USER)
                .env(NAME, value)
                .args(["serve", "--listen", "127.0.0.1:0", "--database"])
                .arg(&fixture.db)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        assert!(!server.wait_for_exit().success());
        let output = BufReader::new(server.0.stdout.take().unwrap())
            .lines()
            .next();
        assert!(output.is_none());
        let diagnostic = std::io::read_to_string(server.0.stderr.take().unwrap()).unwrap();
        assert!(diagnostic.contains(&format!(
            "{NAME} must be a typed bearer with prefix {PREFIX}"
        )));
        assert!(!diagnostic.contains("synthetic-"));
        assert!(!fixture.db.exists());
    }
}

#[path = "tracer/integration_maintenance.rs"]
mod integration_maintenance;
