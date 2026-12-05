use super::declarations::{agent_history, install_agent_policy};
use super::*;

const PICK: &str = r#"
    if test -e "$1"; then index=-1; else index=0; fi
    candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --argjson index "$index" '.[$index]')
    "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
    issue=$(printf '%s' "$candidate" | jq -er .issue)
    version=$(printf '%s' "$candidate" | jq -er .version)
    complete() {
        "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
    }
    if ! test -e "$1.$index"; then
        printf '%s\n' "$SHUNT_AGENT_RUN" > "$1.$index.tmp"
        mv "$1.$index.tmp" "$1.$index"
    fi
"#;

fn history_after_stop(url: &str, marker: &Path, index: &str) -> Value {
    let path = marker.with_extension(index);
    wait_until(|| path.exists());
    let run = fs::read_to_string(path).unwrap();
    let run = run.trim();
    wait_until(|| {
        let history = agent_history(url, run);
        history["settlement"].is_object() && history["stop_pending"] == false
    });
    agent_history(url, run)
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct AdmittedLaunch {
    repository: shunt::protocol::Repository,
    model: String,
    effort: String,
    guidance: String,
    workflow_revision: u32,
    admitted_at: Option<i64>,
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
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    install_agent_policy(&url);
    let marker = fixture.root.path().join("background-child");
    let first = cli(&url, &["create", "--task", "leave both pipes open"]);
    let next = cli(&url, &["create", "--task", "check cleanup"]);
    let mut sibling = Process(Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let runner = run_runner(
        &url,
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
    let next_run = history_after_stop(&url, &marker, "-1");
    let first_run = history_after_stop(&url, &marker, "0");
    assert_eq!(first_run["claims"][0]["issue_id"], first["issue_id"]);
    assert_eq!(next_run["claims"][0]["issue_id"], next["issue_id"]);
    assert_eq!(first_run["stop_pending"], false);
    assert_eq!(first_run["settlement"]["process"]["code"], 7);
    let logs = &first_run["logs"];
    assert_eq!(logs[0]["stream"], "stdout");
    assert_eq!(logs[0]["text"], "captured-stdout\n");
    assert_eq!(logs[1]["stream"], "stderr");
    let stderr = logs[1]["text"].as_str().unwrap();
    assert_eq!(stderr.len(), shunt::protocol::LOG_LIMIT);
    assert!(
        stderr
            .strip_prefix("captured-stderr\n")
            .unwrap()
            .bytes()
            .all(|b| b == b'x')
    );
    assert_eq!(logs[0]["truncated"], false);
    assert_eq!(logs[1]["truncated"], true);
    assert_eq!(next_run["settlement"]["process"]["code"], 0);
    assert_eq!(next_run["logs"][0]["text"], "reaped\n");
    assert!(sibling.0.try_wait().unwrap().is_none());

    drop(runner);
    drop(server);
    let db = Connection::open(&fixture.db).unwrap();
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
    let mut fixture = Fixture::new();
    // JSON escapes these bytes. A deep, valid repository path and bounded
    // guidance make the state-agent launch exceed a 64 KiB pipe.
    let segment = "\u{1b}".repeat(200);
    let mut repository = fixture.root.path().to_path_buf();
    for _ in 0..15 {
        repository.push(&segment);
    }
    fs::create_dir_all(repository.parent().unwrap()).unwrap();
    fs::rename(&fixture.repo, &repository).unwrap();
    fixture.repo = repository;
    let text = "prompt".to_owned() + &"\u{1b}".repeat(8192 - 6);
    let (server, url) = fixture.server(&text);
    install_agent_policy(&url);
    let first = cli(&url, &["create", "--task", "hold stdin"]);
    let next = cli(&url, &["create", "--task", "read the complete launch"]);
    let marker = fixture.root.path().join("stdin-holder");
    let runner = run_runner(
        &url,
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
    let run = history_after_stop(&url, &marker, "-1");
    let former = history_after_stop(&url, &marker, "0");
    assert_eq!(former["claims"][0]["issue_id"], first["issue_id"]);
    assert_eq!(run["claims"][0]["issue_id"], next["issue_id"]);
    assert_eq!(former["settlement"]["process"]["code"], 7);
    assert_eq!(former["stop_pending"], false);
    drop(runner);
    drop(server);
    let db = Connection::open(&fixture.db).unwrap();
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
    assert_eq!(
        serde_json::to_value(&inputs.launch).unwrap(),
        serde_json::from_str::<Value>(&launch).unwrap()
    );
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
