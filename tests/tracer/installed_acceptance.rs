//! Opt-in operator rehearsal using the installed binary and shared tracer fixtures.
use super::activity::{actor_queue, queue_frame, stop_activity_server};
use super::blockers::{assert_no_available_work, issue_activity, new_issue, run_executor};
use super::declarations::{
    agent_history, availability_stream, install_routing_policy, launch_fixture, register,
};
use super::quarantine::stop;
use super::restore::restore_copy;
use super::usage_export::export;
use super::*;

const STARTER: &str = "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d";
const WORK: &str = "00000000-0000-0000-0000-000000000064";
const CHECK: &str = "00000000-0000-0000-0000-000000000065";
pub(super) const ACCEPTED: &str = "00000000-0000-0000-0000-000000000066";

fn call(url: &str, key: &str, args: &[&str]) -> std::process::Output {
    command()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_SERVER", url)
        .args(args)
        .output()
        .unwrap()
}

fn read_json(output: std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "installed CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn conflict(output: std::process::Output) {
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 409"));
}

fn version(url: &str, issue: &str) -> String {
    cli(url, &["show", issue])["version"].to_string()
}

// On failure, release the fixture gate and give the executor time to reap its command.
struct Gate {
    process: Process,
    release: PathBuf,
}

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = fs::write(&self.release, "");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && matches!(self.process.0.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn queue_event(events: &mpsc::Receiver<Value>, matches: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + WAIT;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("matching actor activity event deadline");
        let frame = events
            .recv_timeout(remaining)
            .expect("matching actor activity event");
        if let Some(event) = frame.get("event").filter(|event| matches(event)) {
            return event.clone();
        }
    }
}

struct InstalledBinary;

impl Drop for InstalledBinary {
    fn drop(&mut self) {
        INSTALLED_BINARY.with(|binary| *binary.borrow_mut() = None);
    }
}

pub(super) fn check_workflow(fixture: &Fixture) -> (Process, String) {
    let definition = fixture.root.path().join("workflow.json");
    fs::write(
        &definition,
        r#"{
        "id":"00000000-0000-0000-0000-000000000061",
        "name":"Installed rehearsal",
        "revision":13,
        "initial_state_id":"00000000-0000-0000-0000-000000000064",
        "states":[
            {"id":"00000000-0000-0000-0000-000000000064","name":"Work","position":0,"category":"active"},
            {"id":"00000000-0000-0000-0000-000000000065","name":"Check","position":1,"category":"active"},
            {"id":"00000000-0000-0000-0000-000000000066","name":"Accepted","position":2,"category":"terminal"}
        ],
        "transitions":[
            {"id":"00000000-0000-0000-0000-00000000006e","action":"submit",
             "source_state_id":"00000000-0000-0000-0000-000000000064",
             "destination_state_id":"00000000-0000-0000-0000-000000000065",
             "actors":[{"kind":"agent"}],"requirements":[]},
            {"id":"00000000-0000-0000-0000-00000000006f","action":"accept",
             "source_state_id":"00000000-0000-0000-0000-000000000065",
             "destination_state_id":"00000000-0000-0000-0000-000000000066",
             "actors":[{"kind":"external","name":"tracer"}],
             "requirements":[{"kind":"file","name":"verification"}]}
        ]
    }"#,
    )
    .unwrap();

    let (server, url) = fixture.server_with_workflow("", "127.0.0.1:0", Some(&definition));
    allow_fixed_pair(&url, "default", WORK);
    install_routing_policy(
        &url,
        &format!(
            r#"package shunt.routing
            destination := {{"kind":"agent"}} if input.state.id != "{CHECK}"
            destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{CHECK}"
        "#,
        ),
    );
    select_fixture_definition(&url, &definition);
    (server, url)
}

#[test]
#[ignore = "operator release check using SHUNT_ACCEPTANCE_BIN"]
fn installed_command_acceptance() {
    let path =
        PathBuf::from(std::env::var_os("SHUNT_ACCEPTANCE_BIN").expect("set SHUNT_ACCEPTANCE_BIN"));
    assert!(
        path.is_absolute() && path.is_file(),
        "supply the installed binary's absolute path"
    );
    INSTALLED_BINARY.with(|binary| *binary.borrow_mut() = Some(path));
    let _installed = InstalledBinary;

    let mut fixture = Fixture::new();
    let (server, url) = check_workflow(&fixture);
    declare_fixture_repository(&url, &fixture.repo, &fixture.revision, "source");
    let issue = cli(&url, &["create", "--title", "Verify installed workflow"]);
    let id = issue["issue_id"].as_str().unwrap();
    let dependent = cli(
        &url,
        &[
            "create",
            "--title",
            "Wait for verified stop",
            "--blocked-by",
            id,
        ],
    );
    let dependent = dependent["issue_id"].as_str().unwrap();
    let (queue, events) = actor_queue(&url, &["--snapshot", "--state", CHECK]);
    assert_eq!(queue_frame(&events)["issues"], json!([]));
    let (stream, offer) = launch_fixture(&url);
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();

    let ready = fixture.root.path().join("ready");
    let release = fixture.root.path().join("release");
    let usage = fixture.root.path().join("usage.json");
    fs::write(
        &usage,
        r#"{"input_tokens":11,"output_tokens":0,"scope":"fixture"}"#,
    )
    .unwrap();
    let expected = std::env::var_os("SHUNT_ACCEPTANCE_EXPECTED_FIXTURE")
        .unwrap_or_else(|| "committed fixture".into());
    let process = run_executor(
        &url,
        &offer,
        r#"
        cat >/dev/null
        test "$(cat source/fixture)" = "$4"
        printf ready > "$1"
        for i in $(seq 1 300); do
            if test -e "$2"; then
                cp "$3" "$SHUNT_USAGE_FILE"
                echo installed-checkout-ok
                exit 0
            fi
            sleep 0.05
        done
        exit 9
    "#,
        &[&ready, &release, &usage, Path::new(&expected)],
    );
    let mut gate = Gate { process, release };
    let execution = gate.process.execution_id();
    let deadline = Instant::now() + WAIT;
    while !ready.is_file() {
        assert!(
            gate.process.0.try_wait().unwrap().is_none(),
            "installed checkout fixture failed before it reached the ready gate"
        );
        assert!(
            Instant::now() < deadline,
            "installed checkout fixture did not become ready"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let agent = |args: &[&str]| {
        read_json(
            command()
                .env("SHUNT_API_KEY", key)
                .env("SHUNT_AGENT_RUN", run)
                .env("SHUNT_AGENT_EXECUTION", &execution)
                .env("SHUNT_SERVER", &url)
                .args(["issue"])
                .args(args)
                .output()
                .unwrap(),
        )
    };
    let candidates = agent(&["queue"]);
    let candidate = &candidates[0];
    assert_eq!(candidate["issue"], id);
    let claim = agent(&["claim", "--candidate", &candidate.to_string()]);
    let claim = claim.as_str().unwrap();
    let observation = agent(&["actions", id]);
    assert_eq!(observation["issue_id"], id);
    agent(&[
        "transition",
        id,
        "submit",
        "--base-version",
        &observation["version"].to_string(),
        "--workflow-revision",
        &observation["workflow_revision"].to_string(),
    ]);
    let entered = queue_event(&events, |_| true);
    assert_eq!(entered["issue_id"], id);
    assert_eq!(entered["membership"], "entered");

    let comment_request = Uuid::new_v4().to_string();
    let comment_base = version(&url, id);
    let note = [
        "comment",
        id,
        "--request-id",
        &comment_request,
        "--base-version",
        &comment_base,
        "--body",
        "Verified local checkout",
    ];
    let receipt = cli(&url, &note);
    let file = fixture.root.path().join("evidence.txt");
    fs::write(&file, "verified fixture bytes\n").unwrap();
    let publish = || {
        read_json(call(
            &url,
            USER,
            &[
                "artifact",
                "attach",
                id,
                "verification",
                "--file",
                file.to_str().unwrap(),
                "--base-version",
                &version(&url, id),
            ],
        ))
    };
    let uploaded = publish();
    let uploaded_version = uploaded["issue_version"].as_i64().unwrap();
    let proof = uploaded["version_id"].as_str().unwrap();
    assert_eq!(cli(&url, &note), receipt);
    let mut changed = note;
    changed[7] = "Different note";
    conflict(call(&url, USER, &[&["issue"], changed.as_slice()].concat()));
    let comments = cli(&url, &["comments", id]);
    assert_eq!(comments["items"].as_array().unwrap().len(), 1);

    // Upload withdraws the earlier route. Wait for the actor to enter the queue at the
    // version returned by upload, then open a new watch beyond those buffered events.
    let republished = queue_event(&events, |event| {
        event["issue_id"] == id
            && event["membership"] == "entered"
            && event["issue_version"] == uploaded_version
    });
    drop(queue);
    let observed = read_json(call(&url, EXTERNAL, &["issue", "actions", id]));
    assert_eq!(observed["version"], uploaded_version);
    let revision = observed["workflow_revision"].to_string();
    assert!(observed["route_decision"].is_string());

    let (accept_watch, accept_events) = actor_queue(&url, &["--snapshot", "--state", CHECK]);
    let snapshot = queue_frame(&accept_events);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issues"][0]["issue_id"], id);
    assert_eq!(snapshot["issues"][0]["version"], uploaded_version);
    let through = snapshot["high_water"].as_i64().unwrap();
    assert!(through >= republished["sequence"].as_i64().unwrap());

    let accepted = read_json(call(
        &url,
        EXTERNAL,
        &[
            "issue",
            "transition",
            id,
            "accept",
            "--base-version",
            &uploaded_version.to_string(),
            "--workflow-revision",
            &revision,
            "--evidence-version",
            proof,
        ],
    ));
    let terminal_version = uploaded_version + 1;
    assert_eq!(accepted["version"], terminal_version);
    assert_eq!(accepted["workflow_state"], ACCEPTED);

    let exit = queue_event(&accept_events, |event| event["membership"] == "exited");
    assert_eq!(exit["issue_id"], id);
    let exit_sequence = exit["sequence"].as_i64().unwrap();
    assert!(exit_sequence > through);
    // Queue exits expose only membership and sequence. Match the sequence
    // to the durable exit for the same version as the acceptance transition.
    let activity = issue_activity(&url, id, through);
    assert!(activity.iter().any(|event| {
        event["sequence"] == exit_sequence
            && event["kind"] == "route_exited"
            && event["issue_version"] == terminal_version
    }));
    assert!(activity.iter().any(|event| {
        event["kind"] == "issue_transitioned"
            && event["action"] == "accept"
            && event["issue_version"] == terminal_version
            && event["workflow_state"] == ACCEPTED
            && event["sequence"].as_i64().unwrap() > exit_sequence
    }));
    drop(accept_watch);
    let pin = cli(&url, &["show", id])["transition_evidence"].clone();
    assert_eq!(pin["artifacts"][0]["version_id"], proof);
    fs::write(&file, "replacement\n").unwrap();
    assert_ne!(publish()["version_id"], proof);
    fs::write(&gate.release, "").unwrap();
    assert!(gate.process.wait_for_exit().success());
    let parent = agent_history(&url, run);
    assert_eq!(parent["claims"][0]["id"], claim);
    assert_eq!(parent["settlement"]["outcome"], "progress");
    assert_eq!(parent["settlement"]["process"]["code"], 0);
    assert_eq!(
        parent["settlement"]["process"]["checkouts"][0]["commit"],
        fixture.revision
    );
    assert_eq!(parent["logs"][0]["text"], "installed-checkout-ok\n");
    stop(&url, run, &Uuid::new_v4().to_string());
    assert_eq!(agent_history(&url, run)["stop_pending"], true);
    assert!(cli(&url, &["show", dependent])["claim"].is_null());
    drop(stream);
    let deadline = availability_stream(&url, Duration::from_millis(450));
    let failure = BufReader::new(deadline)
        .lines()
        .find_map(|line| match line {
            Ok(line) => {
                assert!(
                    !line.starts_with("data:"),
                    "work offered before verified stop"
                );
                None
            }
            Err(error) => Some(error),
        })
        .expect("availability closed before the deadline");
    assert!(
        failure
            .get_ref()
            .and_then(|error| error.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
    );
    let mut stream = availability_stream(&url, WAIT);

    stop(&url, run, &execution);

    let available = frame(&mut stream);
    let canceled: Value = register(&url, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let canceled_key = canceled["run_key"].as_str().unwrap().to_owned();
    let canceled = canceled["run_id"].as_str().unwrap();
    let pre_cancel = cli(&url, &["show", dependent]);
    let cancel = ["agent", "cancel", canceled];
    for key in [EXTERNAL, RUNNER] {
        let denied = call(&url, key, &cancel);
        assert!(!denied.status.success());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("HTTP 403"));
    }
    for _ in 0..2 {
        let stopped = call(&url, USER, &cancel);
        assert!(
            stopped.status.success(),
            "{}",
            String::from_utf8_lossy(&stopped.stderr)
        );
        assert!(stopped.stdout.is_empty());
    }
    let canceled_history = agent_history(&url, canceled);
    assert_eq!(canceled_history["recovery"], "cancelled");
    assert_eq!(canceled_history["claims"], json!([]));
    assert_eq!(canceled_history["stop_pending"], false);
    assert_eq!(
        cli(&url, &["show", dependent])["strikes"],
        pre_cancel["strikes"]
    );
    let stale = http()
        .post(format!("{url}/v1/runs/{canceled}/start"))
        .bearer_auth(&canceled_key)
        .json(&json!({"execution_id":Uuid::new_v4()}))
        .send()
        .unwrap();
    assert_eq!(stale.status(), 403);
    let rows = export(&url, "0", "9999999999", None);
    let row = rows["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == run)
        .unwrap();
    let t = row["settled_at"].as_i64().unwrap();
    assert_eq!(row["usage"]["input_tokens"], 11);
    assert_eq!(row["usage"]["output_tokens"], 0);
    let since = t.to_string();
    let until = (t + 1).to_string();
    let window = export(&url, &since, &until, None);
    assert!(window["items"].as_array().unwrap().contains(row));
    assert!(
        !export(&url, &(t - 1).to_string(), &since, None)["items"]
            .as_array()
            .unwrap()
            .contains(row)
    );
    drop(stream);
    stop_activity_server(server);

    let (server, url) = fixture.server("");
    assert_eq!(agent_history(&url, canceled), canceled_history);
    assert!(cli(&url, &["show", dependent])["claim"].is_null());
    let mut stream = availability_stream(&url, WAIT);
    let available = frame(&mut stream);
    let resumed: Value = register(&url, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let resumed_id = resumed["run_id"].as_str().unwrap();
    assert_ne!(resumed_id, canceled);
    let mut executor = run_executor(
        &url,
        &resumed,
        r#"
        cat >/dev/null
        test "$(cat source/fixture)" = "$2"
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --arg id "$1" '.[] | select(.issue == $id)')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        observation=$("$SHUNT_AGENT_CLI" issue actions "$1")
        version=$(printf '%s' "$observation" | jq -er .version)
        revision=$(printf '%s' "$observation" | jq -er .workflow_revision)
        "$SHUNT_AGENT_CLI" issue transition "$1" submit --base-version "$version" --workflow-revision "$revision" >/dev/null
        echo resumed-fixture
        "#,
        &[Path::new(dependent), Path::new(&expected)],
    );
    let resumed_owner = executor.execution_id();
    assert!(executor.wait_for_exit().success());
    let resumed = agent_history(&url, resumed_id);
    assert_eq!(
        resumed["settlement"]["process"]["code"], 0,
        "dependent command failed: {}",
        resumed["logs"]
    );
    assert_eq!(resumed["claims"].as_array().unwrap().len(), 1);
    assert_eq!(resumed["claims"][0]["issue_id"], dependent);
    assert_eq!(resumed["settlement"]["outcome"], "progress");
    assert_eq!(cli(&url, &["show", dependent])["workflow_state"], CHECK);
    assert_eq!(
        resumed["settlement"]["process"]["checkouts"][0]["commit"],
        fixture.revision
    );
    assert_eq!(resumed["logs"][0]["text"], "resumed-fixture\n");
    assert_eq!(resumed["stop_pending"], true);
    drop(stream);

    // The witness uses Starter's complete action. The accepted
    // issue and its dependent keep their installed rehearsal workflow.
    select_fixture_workflow(&url, "default", STARTER);
    let witness = new_issue(&url, "Complete after held restore");
    assert_eq!(
        cli(&url, &["show", &witness])["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    let stop_hold = format!("awaiting verified local stop for run {resumed_id}");
    wait_until(|| {
        let issue = cli(&url, &["show", &witness]);
        issue["status"] == "waiting" && issue["hold_reason"] == stop_hold
    });
    fixture.db = restore_copy(&fixture, server).join("shunt.sqlite");
    let (_server, url) = fixture.server("");
    let restore = call(&url, USER, &["restore", "status"]);
    let status = read_json(restore);
    let hold = status["restore_id"].as_str().unwrap();
    let activate = ["restore", "activate", hold, "--original-fenced"];
    conflict(call(&url, USER, &activate));
    assert_eq!(cli(&url, &["show", id])["transition_evidence"], pin);
    assert_eq!(cli(&url, &["comments", id]), comments);
    assert_eq!(cli(&url, &note), receipt);
    let restored_usage = export(&url, &since, &until, None);
    let history = restored_usage["items"].as_array().unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|attempt| attempt["run_id"] == run)
            .collect::<Vec<_>>(),
        vec![row]
    );
    let dest = fixture.root.path().join("restored-evidence.txt");
    assert!(
        call(
            &url,
            USER,
            &[
                "artifact",
                "get",
                id,
                "verification",
                "--version",
                &uploaded["version"].to_string(),
                "--out",
                dest.to_str().unwrap()
            ]
        )
        .status
        .success()
    );
    assert_eq!(fs::read(dest).unwrap(), b"verified fixture bytes\n");
    stop(&url, resumed_id, &resumed_owner);
    assert_eq!(agent_history(&url, resumed_id)["stop_pending"], false);
    assert_eq!(cli(&url, &["show", &witness])["claim"], Value::Null);
    assert_no_available_work(&url);
    assert_eq!(
        read_json(call(&url, USER, &activate))["restore_id"],
        Value::Null
    );

    let (_stream, restored_offer) = launch_fixture(&url);
    let restored_run = restored_offer["run_id"].as_str().unwrap();
    assert!(![run, canceled, resumed_id].contains(&restored_run));
    let mut executor = run_executor(
        &url,
        &restored_offer,
        r#"
        cat >/dev/null
        test "$(cat source/fixture)" = "$2"
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --arg id "$1" '.[] | select(.issue == $id)')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        observation=$("$SHUNT_AGENT_CLI" issue actions "$1")
        version=$(printf '%s' "$observation" | jq -er .version)
        revision=$(printf '%s' "$observation" | jq -er .workflow_revision)
        "$SHUNT_AGENT_CLI" issue transition "$1" complete --base-version "$version" --workflow-revision "$revision" >/dev/null
        echo restored-checkout-ok
        "#,
        &[Path::new(&witness), Path::new(&expected)],
    );
    let restored_owner = executor.execution_id();
    assert!(executor.wait_for_exit().success());
    let completed = agent_history(&url, restored_run);
    assert_eq!(
        completed["settlement"]["process"]["code"], 0,
        "restored witness command failed: {}",
        completed["logs"]
    );
    assert_eq!(completed["claims"].as_array().unwrap().len(), 1);
    assert_eq!(completed["claims"][0]["issue_id"], witness);
    assert_eq!(completed["settlement"]["outcome"], "progress");
    assert_eq!(
        completed["settlement"]["process"]["checkouts"][0]["commit"],
        fixture.revision
    );
    assert_eq!(completed["logs"][0]["text"], "restored-checkout-ok\n");
    assert_eq!(
        cli(&url, &["show", &witness])["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
    stop(&url, restored_run, &restored_owner);
    assert_eq!(agent_history(&url, restored_run)["stop_pending"], false);
    println!(
        "Installed command executor: queue/evidence, comment replay, cancel/fresh claim, usage window, verified stop, and held restore with fresh completion passed"
    );
}
