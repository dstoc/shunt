use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn usage_capture_belongs_to_one_real_attempt() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let harness = f.root.path().join("harness");
    let stale = f.root.path().join("prior-usage.json");
    let paths = f.root.path().join("paths");
    let expanding_report = f.root.path().join("expanding-usage.json");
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
case "$(cat)" in
    *"failed with usage"*)
        printf '%s' '{"input_tokens":11,"output_tokens":0}' > "$SHUNT_USAGE_FILE"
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
    let _runner = Process(
        runner_command(&url)
            .env("SHUNT_USAGE_FILE", &stale)
            .arg("--")
            .args([&harness, &stale, &paths, &expanding_report])
            .spawn()
            .unwrap(),
    );
    let settle = |task: &str| {
        let issue = blockers::new_issue(&url, task);
        wait_until(|| {
            let view = cli(&url, &["show", &issue]);
            view["run"]["phase"] == "settled" && view["run"]["stop_pending"] == false
        });
        let view = cli(&url, &["show", &issue]);
        let id = view["run"]["id"].as_str().unwrap();
        assert_eq!(
            cli(&url, &["show", &issue, "--run", id])["run"],
            view["run"]
        );
        let usage = cli(&url, &["usage", &issue, "--run", id]);
        assert_eq!(usage["run_id"], id);
        assert_eq!(usage["phase"], "settled");
        assert_eq!(usage["usage"], view["run"]["result"]["usage"]);
        view["run"].clone()
    };

    let failed = settle("failed with usage");
    assert_eq!(failed["result"]["process"]["code"], 7);
    assert_eq!(failed["result"]["process"]["revision"], f.revision);
    assert_eq!(failed["result"]["usage"]["input_tokens"], 11);
    assert_eq!(failed["result"]["usage"]["output_tokens"], 0);
    assert_eq!(failed["logs"][0]["text"], "failed-command\n");

    for task in [
        "no report",
        "malformed report",
        "oversized report",
        "report grows when serialized",
    ] {
        let ran = settle(task);
        assert_ne!(ran["id"], failed["id"]);
        assert_eq!(ran["result"]["process"]["code"], 0);
        assert_eq!(ran["result"]["process"]["revision"], f.revision);
        assert!(ran["result"]["usage"].is_null());
        assert_eq!(ran["logs"][0]["text"], "success-marker\n");
    }

    let repo = f.root.path().join("moved-source");
    fs::rename(&f.repo, &repo).unwrap();
    let checkout_failed = settle("checkout unavailable");
    assert_eq!(
        checkout_failed["result"]["process"]["status"],
        "launch_failed"
    );
    assert!(checkout_failed["result"]["process"]["revision"].is_null());
    assert!(checkout_failed["result"]["usage"].is_null());
    fs::rename(repo, &f.repo).unwrap();

    fs::remove_file(harness).unwrap();
    let spawn_failed = settle("command unavailable");
    assert_eq!(spawn_failed["result"]["process"]["status"], "launch_failed");
    assert_eq!(spawn_failed["result"]["process"]["revision"], f.revision);
    assert!(spawn_failed["result"]["usage"].is_null());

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
