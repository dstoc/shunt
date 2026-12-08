use super::deployment::NamedInstance;
use super::quarantine::stop;
use super::*;
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;

#[test]
fn usage_capture_belongs_to_one_real_agent_run() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let repo = root.path().join("repo");
    let revision = fixture_repository(&repo);
    instance.declare_repo(&repo, "main", "source");
    register_fixture_runner_as(&instance.origin, &instance.owner, RUNNER).unwrap();
    let create = |title: &str| {
        instance.issue(&["create", "--title", title])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let policy = Cell::new(1);
    let route = |issue: &str| {
        instance.set_policy(
            policy.get(),
            &format!(
                r#"package shunt.routing
destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.issue.id == "{issue}""#
            ),
        );
        policy.set(policy.get() + 1);
    };
    let (_, integration) = super::integration_key::register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let unrelated = create("unrelated issue");
    let harness = root.path().join("harness");
    let stale = root.path().join("prior-usage.json");
    let paths = root.path().join("paths");
    let expanding_report = root.path().join("expanding-usage.json");
    let scenario = root.path().join("scenario");
    let run_record = root.path().join("run");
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
test "$(cat source/fixture)" = "committed fixture"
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
        instance
            .runner(&instance.origin)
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
        let issue = create(task);
        route(&issue);
        wait_until(|| run_record.exists());
        let id = fs::read_to_string(&run_record).unwrap();
        wait_until(|| {
            let run = instance.history(&id);
            run["phase"] == "settled" && run["stop_pending"] == false
        });
        let view = instance.history(&id);
        assert_eq!(instance.issue(&["show", &issue, "--run", &id])["run"], view);
        let usage = instance.issue(&["usage", &issue, "--run", &id]);
        let endpoint = |issue: &str, key: &str| {
            http()
                .get(format!(
                    "{}/v1/projects/default/issues/{issue}/runs/{id}/usage",
                    instance.url
                ))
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
            endpoint(&issue, &instance.owner)
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .unwrap(),
            usage
        );
        assert_eq!(endpoint(&unrelated, &instance.owner).status(), 404);
        for key in [RUNNER, integration.as_str()] {
            assert_eq!(endpoint(&issue, key).status(), 403);
        }
        view
    };

    let failed = settle("failed with usage");
    assert_eq!(failed["settlement"]["process"]["code"], 7);
    assert_eq!(
        failed["settlement"]["process"]["checkouts"][0]["commit"],
        revision
    );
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
        assert_eq!(
            ran["settlement"]["process"]["checkouts"][0]["commit"],
            revision
        );
        assert!(ran["settlement"]["usage"].is_null());
        assert_eq!(ran["logs"][0]["text"], "success-marker\n");
    }

    drop(runner);
    let failed_launch = |task, prepare: &dyn Fn()| {
        let issue = create(task);
        route(&issue);
        let (_stream, registration) = instance.launch_default_agent();
        let run = registration["run_id"].as_str().unwrap();
        prepare();
        let mut executor = Process(
            command()
                .env("SHUNT_SERVER", &instance.origin)
                .env("SHUNT_API_KEY", registration["run_key"].as_str().unwrap())
                .args(["execute", "--"])
                .arg(&harness)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        serde_json::to_writer(
            executor.0.stdin.take().unwrap(),
            &super::blockers::executor_input(&registration),
        )
        .unwrap();
        let execution = executor.execution_id();
        assert!(executor.wait_for_exit().success());
        let before_stop = instance.history(run);
        assert_eq!(before_stop["stop_pending"], true);
        assert_eq!(before_stop["claims"], json!([]));
        stop(&instance.origin, run, &execution);
        assert_eq!(instance.history(run)["stop_pending"], false);
        let history = instance.history(run);
        assert_eq!(history["settlement"]["process"]["status"], "launch_failed");
        assert!(history["settlement"]["usage"].is_null());
        history
    };
    let spawn_failed = failed_launch("command unavailable", &|| {
        fs::remove_file(&harness).unwrap()
    });
    assert_eq!(
        spawn_failed["settlement"]["process"]["checkouts"][0]["commit"],
        revision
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
