use super::deployment::NamedInstance;
use super::*;

const PICK: &str = r#"
    if test -e "$1"; then index=-1; else index=0; fi
    candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --argjson index "$index" '.[$index]')
    "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
    issue=$(printf '%s' "$candidate" | jq -er .issue)
    complete() {
        actions=$("$SHUNT_AGENT_CLI" issue actions "$issue")
        version=$(printf '%s' "$actions" | jq -er .version)
        revision=$(printf '%s' "$actions" | jq -er .workflow_revision)
        "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision "$revision" >/dev/null
    }
    if ! test -e "$1.$index"; then
        printf '%s\n' "$SHUNT_AGENT_RUN" > "$1.$index.tmp"
        mv "$1.$index.tmp" "$1.$index"
    fi
"#;

fn history_after_stop(instance: &NamedInstance, marker: &Path, index: &str) -> Value {
    let path = marker.with_extension(index);
    wait_until(|| path.exists());
    let run = fs::read_to_string(path).unwrap();
    let run = run.trim();
    wait_until(|| {
        let history = instance.history(run);
        history["settlement"].is_object() && history["stop_pending"] == false
    });
    instance.history(run)
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct AdmittedLaunch {
    repositories: Vec<Value>,
    harness: String,
    runner_name: String,
    model: String,
    effort: String,
    workflow_revision: u32,
    admitted_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    briefing_revision: Option<u32>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct LaunchInputs {
    launch: AdmittedLaunch,
    activity_cutoff: i64,
    context: shunt::context::ResolvedLaunchContext,
}

#[test]
fn inherited_writers_do_not_hold_the_executor_after_command_exit() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let marker = root.path().join("background-child");
    let first = instance.issue(&["create", "--title", "leave both pipes open"]);
    let next = instance.issue(&["create", "--title", "check cleanup"]);
    let mut sibling = Process(Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let runner = instance.run_command(
        &instance.origin,
        &format!(
            r#"{PICK}
        if test -f "$1"; then
            test ! -e "/proc/$(cat "$1")"
            echo reaped
            complete
        else
            sleep 30 &
            echo "$!" > "$1"
            echo captured-stdout
            echo captured-stderr >&2
            # Write past the log cap before exiting, with both pipes still inherited.
            head -c 262144 /dev/zero | tr '\000' x >&2
            exit 7
        fi
        "#
        ),
        &[&marker],
    );
    let next_run = history_after_stop(&instance, &marker, "-1");
    let first_run = history_after_stop(&instance, &marker, "0");
    assert_eq!(first_run["claims"][0]["issue_id"], first["issue_id"]);
    assert_eq!(next_run["claims"][0]["issue_id"], next["issue_id"]);
    assert_eq!(first_run["stop_pending"], false);
    assert_eq!(first_run["settlement"]["process"]["code"], 7);
    let logs = first_run["logs"].as_array().unwrap();
    let text = |stream: &str| {
        logs.iter()
            .filter(|chunk| chunk["stream"] == stream)
            .map(|chunk| chunk["text"].as_str().unwrap())
            .collect::<String>()
    };
    assert_eq!(text("stdout"), "captured-stdout\n");
    let stderr = text("stderr");
    assert_eq!(stderr.len(), shunt::protocol::LOG_LIMIT);
    assert!(
        stderr
            .strip_prefix("captured-stderr\n")
            .unwrap()
            .bytes()
            .all(|b| b == b'x')
    );
    assert!(
        !logs
            .iter()
            .any(|chunk| chunk["stream"] == "stdout" && chunk["truncated"] == true)
    );
    assert!(
        logs.iter()
            .any(|chunk| chunk["stream"] == "stderr" && chunk["truncated"] == true)
    );
    assert_eq!(next_run["settlement"]["process"]["code"], 0);
    assert_eq!(next_run["logs"][0]["text"], "reaped\n");
    assert!(sibling.0.try_wait().unwrap().is_none());

    drop(runner);
    drop(server);
    let db = Connection::open(instance.database()).unwrap();
    let sequence = |run: &Value, kind: &str| {
        db.query_row(
            "SELECT sequence FROM activity WHERE run_id=? AND kind=?",
            [run["run_id"].as_str().unwrap(), kind],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert!(sequence(&first_run, "local_stop_verified") < sequence(&next_run, "agent_registered"));
}

#[test]
fn inherited_reader_cannot_block_a_large_launch_after_command_exit() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    // Real skill data fills a 64 KiB pipe without a repository checkout.
    let text = "read the skill";
    instance.write_prompt(Uuid::new_v4(), 0, text);
    let skill = "x".repeat(shunt::context::SKILL_MAX_FILE_BYTES);
    http()
        .put(format!(
            "{}/v1/projects/default/context/items/{}",
            instance.url,
            Uuid::new_v4()
        ))
        .bearer_auth(&instance.owner)
        .json(&json!({"base_revision":0,"item":{
            "scope":{"scope":"project","project_id":"default"},"position":0,"name":"fixture",
            "payload":{"kind":"skill","files":[{"path":"SKILL.md","content":skill}]}
        }}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let first = instance.issue(&["create", "--title", "hold stdin"]);
    let next = instance.issue(&["create", "--title", "read the complete launch"]);
    let marker = root.path().join("stdin-holder");
    let runner = instance.run_command(
        &instance.origin,
        &format!(
            r#"{PICK}
        if test -f "$1"; then
            test ! -e "/proc/$(cat "$1")"
            /usr/bin/python3 -c '
import os, pathlib, sys, urllib.request
server = os.environ["SHUNT_SERVER"]
run = os.environ["SHUNT_AGENT_RUN"]
execution = os.environ["SHUNT_AGENT_EXECUTION"]
request = urllib.request.Request(server + "/v1/runs/" + run + "/launch?execution_id=" + execution,
    headers={{"Authorization": "Bearer " + os.environ["SHUNT_API_KEY"]}})
with urllib.request.urlopen(request, timeout=5) as response:
    pathlib.Path(sys.argv[1] + ".launch").write_bytes(response.read())
' "$1"
            sha256sum
            complete
        else
            exec 3<&0
            sleep 30 <&3 >/dev/null 2>&1 &
            echo "$!" > "$1"
            exit 7
        fi
        "#
        ),
        &[&marker],
    );
    let run = history_after_stop(&instance, &marker, "-1");
    let former = history_after_stop(&instance, &marker, "0");
    assert_eq!(former["claims"][0]["issue_id"], first["issue_id"]);
    assert_eq!(run["claims"][0]["issue_id"], next["issue_id"]);
    assert_eq!(former["settlement"]["process"]["code"], 7);
    assert_eq!(former["stop_pending"], false);
    drop(runner);
    drop(server);
    let db = Connection::open(instance.database()).unwrap();
    let launch: String = db
        .query_row(
            "SELECT launch FROM runs WHERE id=?",
            [run["run_id"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    let response = fs::read(marker.with_extension("launch")).unwrap();
    // The response passes through a JSON object map. The executor writes
    // the same fields in struct order, which matters to the byte checksum.
    let inputs: LaunchInputs = serde_json::from_slice(&response).unwrap();
    let payload = serde_json::to_vec(&inputs).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&payload).unwrap(),
        serde_json::from_slice::<Value>(&response).unwrap()
    );
    let stored_launch: Value = serde_json::from_str(&launch).unwrap();
    assert!(stored_launch.get("guidance").is_none());
    let expected_briefing = shunt::context::briefing::RunBriefing::render(
        shunt::context::briefing::CURRENT_REVISION,
        "default",
        "66978f1f-b3c7-4f83-8af8-a5a69c2b8b0d",
        "Starter",
        "b27b9e16-41d0-486a-90cf-b0681f9a0056",
        "Implement",
    )
    .unwrap();
    assert_eq!(
        inputs.launch.briefing_revision,
        Some(shunt::context::briefing::CURRENT_REVISION)
    );
    assert_eq!(
        inputs.context.instructions,
        format!("{}\n\n{text}", expected_briefing.body())
    );
    assert_eq!(inputs.context.skills[0].files[0].content, skill);
    assert!(inputs.launch.repositories.is_empty());
    assert_eq!(serde_json::to_value(&inputs.launch).unwrap(), stored_launch);
    assert_eq!(json!(inputs.activity_cutoff), run["activity_cutoff"]);
    assert_eq!(
        serde_json::to_value(&inputs.context).unwrap(),
        run["launch_context"]
    );
    assert!(payload.len() > 65536);
    let digest = ring::digest::digest(&ring::digest::SHA256, &payload);
    assert_eq!(run["settlement"]["process"]["code"], 0);
    assert_eq!(
        run["logs"][0]["text"],
        format!("{}  -\n", hex::encode(digest))
    );
}

#[test]
fn sparse_log_upload_does_not_wait_for_harness_exit_or_split_unicode() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    instance.issue(&["create", "--title", "check capture while still running"]);
    let (availability, assignment) = instance.launch_default_agent();
    let run = assignment["run_id"].as_str().unwrap();
    let gate = root.path().join("release");
    let mut executor = super::blockers::run_executor(
        &instance.origin,
        &assignment,
        r#"printf 'first\n\360\237'
           while ! test -f "$1"; do sleep 0.01; done
           printf '\230\200\n'
           printf 'final\n' >&2"#,
        &[&gate],
    );
    wait_until_named("a short log batch before harness exit", || {
        let history = instance.history(run);
        assert!(history["settlement"].is_null());
        history["logs"][0]["text"] == "first\n"
    });
    assert!(executor.0.try_wait().unwrap().is_none());
    fs::write(&gate, "").unwrap();
    wait_until_named("executor acknowledgement", || {
        executor
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
    let history = instance.history(run);
    let logs = history["logs"].as_array().unwrap();
    let log_text = |stream: &str| {
        logs.iter()
            .filter(|chunk| chunk["stream"] == stream)
            .map(|chunk| chunk["text"].as_str().unwrap())
            .collect::<String>()
    };
    assert_eq!(log_text("stdout"), "first\n😀\n");
    assert_eq!(log_text("stderr"), "final\n");
    assert_eq!(history["settlement"]["process"]["code"], 0);
    drop(availability);
    drop(server);
    let db = Connection::open(instance.database()).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT json_extract(finish, '$.log_status') FROM runs WHERE id=?",
            [run],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "complete"
    );
}

#[test]
fn executor_uses_legacy_format_without_stream_support_header() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    instance.issue(&["create", "--title", "check mixed-version settlement"]);
    let (availability, assignment) = instance.launch_default_agent();
    let run = assignment["run_id"].as_str().unwrap();
    // This HTTP fixture strips upstream response headers, simulating a
    // server that does not advertise the new log format.
    let proxy = super::proxy::Proxy::passthrough(instance.origin.clone());
    let ready = root.path().join("ready");
    let gate = root.path().join("release");
    let mut executor = super::blockers::run_executor(
        &proxy.url,
        &assignment,
        r#"printf 'one\n'
           printf 'two\n' >&2
           : > "$1"
           while ! test -f "$2"; do sleep 0.01; done
           printf 'three\n'"#,
        &[&ready, &gate],
    );
    wait_until_named("legacy harness output ready", || ready.exists());
    thread::sleep(Duration::from_millis(500));
    assert_eq!(instance.history(run)["logs"], json!([]));
    fs::write(&gate, "").unwrap();
    wait_until_named("legacy executor acknowledgement", || {
        executor
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
    let history = instance.history(run);
    let logs = history["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0]["text"], "one\nthree\n");
    assert_eq!(logs[1]["text"], "two\n");
    assert_eq!(history["settlement"]["process"]["code"], 0);
    drop(availability);
    drop(server);
    let db = Connection::open(instance.database()).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT json_type(finish, '$.log_status') FROM runs WHERE id=?",
            [run],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap(),
        None,
        "a legacy server rejects the new field, including when null"
    );
}
