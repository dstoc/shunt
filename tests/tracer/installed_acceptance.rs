//! Opt-in operator rehearsal using the installed binary and shared tracer fixtures.
use super::activity::{queue_frame, stop_activity_server, watch_frames};
use super::blockers::{assert_no_offer, issue_activity_as, run_executor};
use super::declarations::{connect_work, register};
use super::deployment::{maintenance, serve};
use super::quarantine::stop;
use super::*;

const STARTER: &str = "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d";
const WORK: &str = "00000000-0000-0000-0000-000000000064";
const CHECK: &str = "00000000-0000-0000-0000-000000000065";
pub(super) const ACCEPTED: &str = "00000000-0000-0000-0000-000000000066";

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

fn write_workflow(root: &Path) -> PathBuf {
    let definition = root.join("workflow.json");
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

    definition
}

pub(super) struct NamedAcceptance {
    server: Process,
    deployment: PathBuf,
    pub(super) origin: String,
    pub(super) instance: String,
    pub(super) owner: String,
    pub(super) actor: String,
}

impl NamedAcceptance {
    pub(super) fn start(root: &Path) -> Self {
        let deployment = root.join("deployment");
        let owner = super::deployment::initialize_one(&deployment, "work")
            .trim()
            .to_owned();
        let (server, origin) = super::deployment::serve(&deployment);
        let instance = format!("{origin}/instances/work");
        let mut definition: Value =
            serde_json::from_slice(&fs::read(write_workflow(root)).unwrap()).unwrap();
        definition.as_object_mut().unwrap().remove("revision");
        let published: Value = http()
            .post(format!("{instance}/v1/workflows"))
            .bearer_auth(&owner)
            .json(&definition)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(published["id"], definition["id"]);
        let project = format!("{instance}/v1/projects/default");
        let pickup: Value = http()
            .get(format!("{project}/pickup"))
            .bearer_auth(&owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        http().put(format!("{project}/default-workflow")).bearer_auth(&owner)
            .json(&json!({"base_revision":pickup["default_workflow_revision"],"workflow_id":published["id"]}))
            .send().unwrap().error_for_status().unwrap();
        http()
            .put(format!("{project}/states/{WORK}/agent-pairs"))
            .bearer_auth(&owner)
            .json(&json!({"base_revision":0,"pairs":[shunt::protocol::FIXED_CHOICE]}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        http().put(format!("{instance}/v1/policy")).bearer_auth(&owner)
            .json(&json!({"base_revision":1,"source":format!(
                r#"package shunt.routing
                destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.state.id != "{CHECK}"
                destination := {{"kind":"external_actor","actor":"tracer"}} if input.state.id == "{CHECK}""#
            )}))
            .send().unwrap().error_for_status().unwrap();
        http()
            .post(format!("{origin}/v1/runners"))
            .bearer_auth(&owner)
            .json(&json!({"name":"acceptance","bearer":RUNNER}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();

        let credential: Value = http()
            .put(format!("{instance}/v1/integrations/tracer/key"))
            .bearer_auth(&owner)
            .json(&json!({"operation":"register","expected":null}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let grant_url = format!("{instance}/v1/integrations/tracer/grant");
        let grant: Value = http()
            .get(&grant_url)
            .bearer_auth(&owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        http().put(&grant_url).bearer_auth(&owner)
            .json(&json!({"expected":grant["version"],"grant":{"scope":"selected","project_ids":["default"]}}))
            .send().unwrap().error_for_status().unwrap();
        let actor = credential["bearer"].as_str().unwrap().to_owned();
        Self {
            server,
            deployment,
            origin,
            instance,
            owner,
            actor,
        }
    }

    fn raw(&self, key: &str, args: &[&str]) -> std::process::Output {
        let mut cli = command();
        cli.env("SHUNT_SERVER", &self.origin)
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_PROJECT", "work/default");
        if matches!(args[0], "agent" | "restore" | "workflow") {
            cli.arg("--instance").arg("work");
        } else if key == self.actor && args[0] == "issue" {
            cli.args(["--project", "work/default"]);
        }
        cli.args(args).output().unwrap()
    }

    pub(super) fn call(&self, command_group: &str, args: &[&str]) -> Value {
        let all = [&[command_group], args].concat();
        let output = self.raw(&self.owner, &all);
        if output.status.success() && output.stdout.is_empty() {
            Value::Null
        } else {
            read_json(output)
        }
    }

    fn issue(&self, args: &[&str]) -> Value {
        self.call("issue", args)
    }

    fn history(&self, run: &str) -> Value {
        self.call("agent", &["history", run])
    }

    fn version(&self, issue: &str) -> String {
        self.issue(&["show", issue])["version"].to_string()
    }

    fn export(&self, since: &str, until: &str) -> Value {
        self.call("usage", &["export", "--since", since, "--until", until])
    }

    fn queue(&self) -> (Process, mpsc::Receiver<Value>) {
        let mut cli = command();
        cli.env("SHUNT_SERVER", &self.origin)
            .env("SHUNT_API_KEY", &self.actor)
            .args([
                "--instance",
                "work",
                "workflow",
                "watch",
                "--queue",
                "--snapshot",
                "--state",
                CHECK,
            ]);
        watch_frames(cli)
    }

    fn availability(&self, deadline: Duration) -> BufReader<reqwest::blocking::Response> {
        use shunt::runner_declaration::{Declaration, EnabledAgent};
        let scopes = [
            ("00000000-0000-0000-0000-000000000061", WORK),
            (STARTER, WorkflowStateId::IMPLEMENT.as_str()),
        ]
        .map(|(workflow, state)| EnabledAgent {
            instance_id: Some("work".into()),
            project_id: "default".into(),
            workflow: workflow.into(),
            state: state.into(),
        });
        let declaration = serde_json::to_value(
            Declaration::local_command().with_enabled_agents(Some(scopes.to_vec())),
        )
        .unwrap();
        BufReader::new(
            connect_work(&self.origin, RUNNER, &declaration, deadline)
                .error_for_status()
                .unwrap(),
        )
    }

    fn launch(&self) -> (BufReader<reqwest::blocking::Response>, Value) {
        let mut stream = self.availability(WAIT);
        let offer = frame(&mut stream);
        let run = register(&self.origin, Uuid::new_v4(), &offer)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        (stream, run)
    }

    fn change_default_workflow(&self, workflow: &str) {
        let path = format!("{}/v1/projects/default", self.instance);
        let pickup: Value = http()
            .get(format!("{path}/pickup"))
            .bearer_auth(&self.owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        http().put(format!("{path}/default-workflow")).bearer_auth(&self.owner)
            .json(&json!({"base_revision":pickup["default_workflow_revision"],"workflow_id":workflow}))
            .send().unwrap().error_for_status().unwrap();
    }

    fn restart(self, restore_to: Option<&Path>) -> Self {
        let Self {
            server,
            deployment,
            owner,
            actor,
            ..
        } = self;
        stop_activity_server(server);
        let deployment = match restore_to {
            Some(destination) => {
                let bundle = destination.with_extension("backup");
                for mut cmd in [
                    {
                        let mut cmd = maintenance("backup");
                        cmd.arg("--deployment").arg(&deployment).arg(&bundle);
                        cmd
                    },
                    {
                        let mut cmd = maintenance("verify");
                        cmd.arg(&bundle);
                        cmd
                    },
                    {
                        let mut cmd = maintenance("restore");
                        cmd.arg(&bundle).arg(destination);
                        cmd
                    },
                ] {
                    read_json(cmd.output().unwrap());
                }
                destination.to_owned()
            }
            None => deployment,
        };
        let (server, origin) = serve(&deployment);
        let instance = format!("{origin}/instances/work");
        Self {
            server,
            deployment,
            origin,
            instance,
            owner,
            actor,
        }
    }

    pub(super) fn runner(&self, script: &str, args: &[&Path]) -> Process {
        Process(
            runner_command(&self.origin)
                .args([
                    "--enable-agent",
                    "work/default",
                    "--",
                    "/bin/sh",
                    "-ec",
                    script,
                    "fixture",
                ])
                .args(args)
                .spawn()
                .unwrap(),
        )
    }
}

// Exercise the Starter project without adding a workflow, repository or state-pair setting.
#[test]
fn first_issue_requires_an_explicit_route_pair_and_completes_on_the_local_runner() {
    use super::deployment::{NamedInstance, success};

    let root = TempDir::new().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let runner_file = root.path().join("runner.key");
    success(
        instance
            .cli()
            .args(["runner", "register", "local", "--key-file"])
            .arg(&runner_file),
    );
    let key = fs::read_to_string(runner_file).unwrap();

    instance.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"agent"}"#,
    );
    let issue = instance.issue(&["create", "--title", "Try a local runner"]);
    let id = issue["issue_id"].as_str().unwrap();
    wait_until_named("bare agent route to be held", || {
        instance.issue(&["show", id])["route"] == json!({"kind":"held","reason":"invalid"})
    });
    assert_no_offer(instance.availability(key.trim(), Duration::from_millis(250)));

    instance.set_policy(
        2,
        r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]}"#,
    );
    let command = r#"
        cat >/dev/null
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --arg id "$1" '.[] | select(.issue == $id)')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        actions=$("$SHUNT_AGENT_CLI" issue actions "$1")
        "$SHUNT_AGENT_CLI" issue transition "$1" complete \
          --base-version "$(printf '%s' "$actions" | jq -er .version)" \
          --workflow-revision "$(printf '%s' "$actions" | jq -er .workflow_revision)"
        "#;
    let _runner = Process(
        instance
            .runner(&instance.origin)
            .env("SHUNT_API_KEY", key.trim())
            .args(["--", "/bin/sh", "-ec", command, "sh", id])
            .spawn()
            .unwrap(),
    );
    wait_until_named("first issue claim, settlement and verified stop", || {
        let issue = instance.issue(&["show", id]);
        let Some(run) = issue["recent_claims"][0]["run_id"].as_str() else {
            return false;
        };
        let history = success(instance.instance_cli().args(["agent", "history", run]));
        if history["phase"] != "settled" || history["stop_pending"] != false {
            return false;
        }
        let settled_issue = instance.issue(&["show", id]);
        assert_eq!(
            settled_issue["workflow_state"],
            WorkflowStateId::DONE.as_str()
        );
        assert_eq!(history["model"], "local-command");
        assert_eq!(history["effort"], "fixed");
        assert_eq!(history["claims"][0]["issue_id"], id);
        assert_eq!(history["claims"][0]["outcome"], "transitioned");
        assert_eq!(history["settlement"]["outcome"], "progress");
        assert_eq!(history["settlement"]["process"]["code"], 0);
        true
    });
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

    let root = TempDir::new().unwrap();
    let repo = root.path().join("repo");
    let repo_revision = fixture_repository(&repo);
    let service = NamedAcceptance::start(root.path());
    let url = &service.origin;
    http().put(format!("{}/v1/projects/default/context/items/{}", service.instance, Uuid::new_v4()))
        .bearer_auth(&service.owner)
        .json(&json!({"base_revision":0,"item":{"name":"fixture-repository","position":0,
            "scope":{"scope":"project","project_id":"default"},
            "payload":{"kind":"repository","source":repo,"reference":repo_revision,"checkout_dir":"source"}}}))
        .send().unwrap().error_for_status().unwrap();
    let issue = service.issue(&["create", "--title", "Verify installed workflow"]);
    let id = issue["issue_id"].as_str().unwrap();
    let dependent = service.issue(&[
        "create",
        "--title",
        "Wait for verified stop",
        "--blocked-by",
        id,
    ]);
    let dependent = dependent["issue_id"].as_str().unwrap();
    let (queue, events) = service.queue();
    assert_eq!(queue_frame(&events)["issues"], json!([]));
    let (stream, offer) = service.launch();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();

    let ready = root.path().join("ready");
    let release = root.path().join("release");
    let usage = root.path().join("usage.json");
    fs::write(
        &usage,
        r#"{"input_tokens":11,"output_tokens":0,"scope":"fixture"}"#,
    )
    .unwrap();
    let expected = std::env::var_os("SHUNT_ACCEPTANCE_EXPECTED_FIXTURE")
        .unwrap_or_else(|| "committed fixture".into());
    let process = run_executor(
        url,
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
                .env("SHUNT_SERVER", url)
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
    let comment_base = service.version(id);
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
    let receipt = service.issue(&note);
    let file = root.path().join("evidence.txt");
    fs::write(&file, "verified fixture bytes\n").unwrap();
    let publish = || {
        read_json(service.raw(
            &service.owner,
            &[
                "artifact",
                "attach",
                id,
                "verification",
                "--file",
                file.to_str().unwrap(),
                "--base-version",
                &service.version(id),
            ],
        ))
    };
    let uploaded = publish();
    let uploaded_version = uploaded["issue_version"].as_i64().unwrap();
    let proof = uploaded["version_id"].as_str().unwrap();
    assert_eq!(service.issue(&note), receipt);
    let mut changed = note;
    changed[7] = "Different note";
    conflict(service.raw(&service.owner, &[&["issue"], changed.as_slice()].concat()));
    let comments = service.issue(&["comments", id]);
    assert_eq!(comments["items"].as_array().unwrap().len(), 1);

    // Upload withdraws the earlier route. Wait for the actor to enter the queue at the
    // version returned by upload, then open a new watch beyond those buffered events.
    let republished = queue_event(&events, |event| {
        event["issue_id"] == id
            && event["membership"] == "entered"
            && event["issue_version"] == uploaded_version
    });
    drop(queue);
    let observed = read_json(service.raw(&service.actor, &["issue", "actions", id]));
    assert_eq!(observed["version"], uploaded_version);
    let revision = observed["workflow_revision"].to_string();
    assert!(observed["route_decision"].is_string());

    let (accept_watch, accept_events) = service.queue();
    let snapshot = queue_frame(&accept_events);
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["issues"][0]["issue_id"], id);
    assert_eq!(snapshot["issues"][0]["version"], uploaded_version);
    let through = snapshot["high_water"].as_i64().unwrap();
    assert!(through >= republished["sequence"].as_i64().unwrap());

    let accepted = read_json(service.raw(
        &service.actor,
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
    let activity = issue_activity_as(&service.instance, id, through, &service.actor);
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
    let pin = service.issue(&["show", id])["transition_evidence"].clone();
    assert_eq!(pin["artifacts"][0]["version_id"], proof);
    fs::write(&file, "replacement\n").unwrap();
    assert_ne!(publish()["version_id"], proof);
    fs::write(&gate.release, "").unwrap();
    assert!(gate.process.wait_for_exit().success());
    let parent = service.history(run);
    assert_eq!(parent["claims"][0]["id"], claim);
    assert_eq!(parent["settlement"]["outcome"], "progress");
    assert_eq!(parent["settlement"]["process"]["code"], 0);
    assert_eq!(
        parent["settlement"]["process"]["checkouts"][0]["commit"],
        repo_revision
    );
    assert_eq!(parent["logs"][0]["text"], "installed-checkout-ok\n");
    stop(url, run, &Uuid::new_v4().to_string());
    assert_eq!(service.history(run)["stop_pending"], true);
    assert!(service.issue(&["show", dependent])["claim"].is_null());
    drop(stream);
    let deadline = service.availability(Duration::from_millis(450));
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
    let mut stream = service.availability(WAIT);

    stop(url, run, &execution);

    let available = frame(&mut stream);
    let canceled: Value = register(url, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let canceled_key = canceled["run_key"].as_str().unwrap().to_owned();
    let canceled = canceled["run_id"].as_str().unwrap();
    let pre_cancel = service.issue(&["show", dependent]);
    let cancel = ["agent", "cancel", canceled];
    // Integrations reach the instance route and are forbidden. The origin
    // does not route a runner key to an instance for agent cancellation.
    for (key, expected) in [(service.actor.as_str(), "HTTP 403"), (RUNNER, "HTTP 404")] {
        let denied = service.raw(key, &cancel);
        assert!(!denied.status.success());
        let error = String::from_utf8_lossy(&denied.stderr);
        assert!(error.contains(expected), "{error}");
    }
    for _ in 0..2 {
        let stopped = service.raw(&service.owner, &cancel);
        assert!(
            stopped.status.success(),
            "{}",
            String::from_utf8_lossy(&stopped.stderr)
        );
        assert!(stopped.stdout.is_empty());
    }
    let canceled_history = service.history(canceled);
    assert_eq!(canceled_history["recovery"], "cancelled");
    assert_eq!(canceled_history["claims"], json!([]));
    assert_eq!(canceled_history["stop_pending"], false);
    assert_eq!(
        service.issue(&["show", dependent])["strikes"],
        pre_cancel["strikes"]
    );
    let stale = http()
        .post(format!("{url}/v1/runs/{canceled}/start"))
        .bearer_auth(&canceled_key)
        .json(&json!({"execution_id":Uuid::new_v4()}))
        .send()
        .unwrap();
    assert_eq!(stale.status(), 403);
    let rows = service.export("0", "9999999999");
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
    let window = service.export(&since, &until);
    assert!(window["items"].as_array().unwrap().contains(row));
    assert!(
        !service.export(&(t - 1).to_string(), &since)["items"]
            .as_array()
            .unwrap()
            .contains(row)
    );
    drop(stream);
    let service = service.restart(None);
    let url = &service.origin;
    assert_eq!(service.history(canceled), canceled_history);
    assert!(service.issue(&["show", dependent])["claim"].is_null());
    let mut stream = service.availability(WAIT);
    let available = frame(&mut stream);
    let resumed: Value = register(url, Uuid::new_v4(), &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let resumed_id = resumed["run_id"].as_str().unwrap();
    assert_ne!(resumed_id, canceled);
    let mut executor = run_executor(
        url,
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
    let resumed = service.history(resumed_id);
    assert_eq!(
        resumed["settlement"]["process"]["code"], 0,
        "dependent command failed: {}",
        resumed["logs"]
    );
    assert_eq!(resumed["claims"].as_array().unwrap().len(), 1);
    assert_eq!(resumed["claims"][0]["issue_id"], dependent);
    assert_eq!(resumed["settlement"]["outcome"], "progress");
    assert_eq!(service.issue(&["show", dependent])["workflow_state"], CHECK);
    assert_eq!(
        resumed["settlement"]["process"]["checkouts"][0]["commit"],
        repo_revision
    );
    assert_eq!(resumed["logs"][0]["text"], "resumed-fixture\n");
    assert_eq!(resumed["stop_pending"], true);
    drop(stream);

    // The witness uses Starter's complete action. The accepted
    // issue and its dependent keep their installed rehearsal workflow.
    service.change_default_workflow(STARTER);
    let witness = service.issue(&["create", "--title", "Complete after held restore"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        service.issue(&["show", &witness])["workflow_state"],
        WorkflowStateId::IMPLEMENT.as_str()
    );
    let stop_hold = format!("awaiting verified local stop for run {resumed_id}");
    wait_until(|| {
        let issue = service.issue(&["show", &witness]);
        issue["status"] == "waiting" && issue["hold_reason"] == stop_hold
    });
    let restored = root.path().join("restored");
    let service = service.restart(Some(&restored));
    let url = &service.origin;
    let restore = service.raw(&service.owner, &["restore", "status"]);
    let status = read_json(restore);
    let hold = status["restore_id"].as_str().unwrap();
    let activate = ["restore", "activate", hold, "--original-fenced"];
    conflict(service.raw(&service.owner, &activate));
    assert_eq!(service.issue(&["show", id])["transition_evidence"], pin);
    assert_eq!(service.issue(&["comments", id]), comments);
    assert_eq!(service.issue(&note), receipt);
    let restored_usage = service.export(&since, &until);
    let history = restored_usage["items"].as_array().unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|attempt| attempt["run_id"] == run)
            .collect::<Vec<_>>(),
        vec![row]
    );
    let dest = root.path().join("restored-evidence.txt");
    assert!(
        service
            .raw(
                &service.owner,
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
    stop(url, resumed_id, &resumed_owner);
    assert_eq!(service.history(resumed_id)["stop_pending"], false);
    assert_eq!(service.issue(&["show", &witness])["claim"], Value::Null);
    assert_no_offer(service.availability(Duration::from_millis(250)));
    assert_eq!(
        read_json(service.raw(&service.owner, &activate))["restore_id"],
        Value::Null
    );

    let (_stream, restored_offer) = service.launch();
    let restored_run = restored_offer["run_id"].as_str().unwrap();
    assert!(![run, canceled, resumed_id].contains(&restored_run));
    let mut executor = run_executor(
        url,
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
    let completed = service.history(restored_run);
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
        repo_revision
    );
    assert_eq!(completed["logs"][0]["text"], "restored-checkout-ok\n");
    assert_eq!(
        service.issue(&["show", &witness])["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
    stop(url, restored_run, &restored_owner);
    assert_eq!(service.history(restored_run)["stop_pending"], false);
    println!(
        "Installed command executor: queue/evidence, comment replay, cancel/fresh claim, usage window, verified stop, and held restore with fresh completion passed"
    );
}
