use super::declarations::{agent_history, launch_fixture};
use super::quarantine::stop;
use super::usage_export::route_agent;
use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn usage_capture_belongs_to_one_real_agent_run() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let unrelated = blockers::new_issue(&url, "unrelated issue");
    let harness = f.root.path().join("harness");
    let stale = f.root.path().join("prior-usage.json");
    let paths = f.root.path().join("paths");
    let expanding_report = f.root.path().join("expanding-usage.json");
    let scenario = f.root.path().join("scenario");
    let run_record = f.root.path().join("run");
    let raw = format!(
        r#"{{"input_tokens":99,"numbers":[1e1{}]}}"#,
        ",1e1".repeat(3500)
    );
    assert!(raw.len() <= shunt::protocol::USAGE_LIMIT);
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert!(parsed.to_string().len() > shunt::protocol::USAGE_LIMIT);
    fs::write(&expanding_report, raw).unwrap();
    fs::write(
        &harness,
        r#"#!/bin/sh
set -eu
test "$(cat fixture)" = "committed fixture"
test ! -e previous-run
touch previous-run
test ! -e "$SHUNT_USAGE_FILE"
printf '%s\n%s\n' "$PWD" "$SHUNT_USAGE_FILE" >> "$2"
cat >/dev/null
candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
"$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
issue=$(printf '%s' "$candidate" | jq -er .issue)
version=$(printf '%s' "$candidate" | jq -er .version)
"$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
printf '%s' "$SHUNT_AGENT_RUN" > "$5.tmp"
mv "$5.tmp" "$5"
case "$(cat "$4")" in
    *"failed with usage"*)
        printf '%s' '{"input_tokens":11,"output_tokens":0,"reporter_data":{"examples":[null,0,"value"]}}' > "$SHUNT_USAGE_FILE"
        printf '%s' '{"input_tokens":81}' > "$1"
        echo failed-command
        exit 7
        ;;
    *"no report"*)
        test -s "$1"
        ;;
    *"malformed report"*)
        printf '%s' '{"incomplete":' > "$SHUNT_USAGE_FILE"
        ;;
    *"oversized report"*)
        printf '{"input_tokens":99,"large":"' > "$SHUNT_USAGE_FILE"
        head -c 16384 /dev/zero | tr '\000' a >> "$SHUNT_USAGE_FILE"
        printf '"}' >> "$SHUNT_USAGE_FILE"
        ;;
    *"report grows when serialized"*)
        cp "$3" "$SHUNT_USAGE_FILE"
        ;;
esac
echo success-marker
"#,
    )
    .unwrap();
    fs::set_permissions(&harness, fs::Permissions::from_mode(0o700)).unwrap();
    let runner = Process(
        runner_command(&url)
            .env("SHUNT_USAGE_FILE", &stale)
            .arg("--")
            .args([
                &harness,
                &stale,
                &paths,
                &expanding_report,
                &scenario,
                &run_record,
            ])
            .spawn()
            .unwrap(),
    );
    let settle = |task: &str| {
        if run_record.exists() {
            fs::remove_file(&run_record).unwrap();
        }
        fs::write(&scenario, task).unwrap();
        let issue = blockers::new_issue(&url, task);
        route_agent(&url, &format!(r#"input.issue.id == "{issue}""#));
        wait_until(|| run_record.exists());
        let id = fs::read_to_string(&run_record).unwrap();
        wait_until(|| {
            let run = agent_history(&url, &id);
            run["phase"] == "settled" && run["stop_pending"] == false
        });
        let view = agent_history(&url, &id);
        assert_eq!(cli(&url, &["show", &issue, "--run", &id])["run"], view);
        let usage = cli(&url, &["usage", &issue, "--run", &id]);
        let endpoint = |issue: &str, key: &str| {
            http()
                .get(format!("{url}/v1/issues/{issue}/runs/{id}/usage"))
                .bearer_auth(key)
                .send()
                .unwrap()
        };
        assert_eq!(
            usage,
            json!({
                "issue_id": issue,
                "run_id": id,
                "phase": "settled",
                "usage_scope": "agent_run",
                "usage": view["settlement"]["usage"],
            })
        );
        assert_eq!(
            endpoint(&issue, USER)
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .unwrap(),
            usage
        );
        assert_eq!(endpoint(&unrelated, USER).status(), 404);
        for key in [RUNNER, EXTERNAL] {
            assert_eq!(endpoint(&issue, key).status(), 403);
        }
        view
    };

    let failed = settle("failed with usage");
    assert_eq!(failed["settlement"]["process"]["code"], 7);
    assert_eq!(failed["settlement"]["process"]["revision"], f.revision);
    assert_eq!(failed["settlement"]["usage"]["input_tokens"], 11);
    assert_eq!(failed["settlement"]["usage"]["output_tokens"], 0);
    assert_eq!(
        failed["settlement"]["usage"]["raw"]["reporter_data"],
        json!({"examples":[null,0,"value"]})
    );
    assert_eq!(failed["logs"][0]["text"], "failed-command\n");

    for task in [
        "no report",
        "malformed report",
        "oversized report",
        "report grows when serialized",
    ] {
        let ran = settle(task);
        assert_ne!(ran["run_id"], failed["run_id"]);
        assert_eq!(ran["settlement"]["process"]["code"], 0);
        assert_eq!(ran["settlement"]["process"]["revision"], f.revision);
        assert!(ran["settlement"]["usage"].is_null());
        assert_eq!(ran["logs"][0]["text"], "success-marker\n");
    }

    drop(runner);
    let failed_launch = |task, prepare: &dyn Fn()| {
        let issue = blockers::new_issue(&url, task);
        route_agent(&url, &format!(r#"input.issue.id == "{issue}""#));
        let (_stream, registration) = launch_fixture(&url);
        let run = registration["run_id"].as_str().unwrap();
        prepare();
        let mut executor = Process(
            command()
                .env("SHUNT_SERVER", &url)
                .args(["execute", "--"])
                .arg(&harness)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        serde_json::to_writer(executor.0.stdin.take().unwrap(), &registration).unwrap();
        let execution = executor.execution_id();
        assert!(executor.wait_for_exit().success());
        let before_stop = agent_history(&url, run);
        assert_eq!(before_stop["stop_pending"], true);
        assert_eq!(before_stop["claims"], json!([]));
        stop(&url, run, &execution);
        assert_eq!(agent_history(&url, run)["stop_pending"], false);
        let history = agent_history(&url, run);
        assert_eq!(history["settlement"]["process"]["status"], "launch_failed");
        assert!(history["settlement"]["usage"].is_null());
        history
    };
    let repo = f.root.path().join("moved-source");
    let checkout_failed = failed_launch("checkout unavailable", &|| {
        fs::rename(&f.repo, &repo).unwrap()
    });
    assert!(checkout_failed["settlement"]["process"]["revision"].is_null());
    fs::rename(repo, &f.repo).unwrap();

    let spawn_failed = failed_launch("command unavailable", &|| {
        fs::remove_file(&harness).unwrap()
    });
    assert_eq!(
        spawn_failed["settlement"]["process"]["revision"],
        f.revision
    );

    let paths = fs::read_to_string(paths).unwrap();
    let paths: Vec<_> = paths.lines().collect();
    assert_eq!(paths.len(), 10, "only five commands started");
    assert_eq!(
        paths.iter().collect::<std::collections::HashSet<_>>().len(),
        paths.len()
    );
    assert!(paths.iter().all(|path| !Path::new(path).exists()));
    assert_eq!(fs::read_to_string(stale).unwrap(), r#"{"input_tokens":81}"#);
}
