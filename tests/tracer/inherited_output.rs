use super::*;

#[test]
fn inherited_writers_do_not_hold_the_executor_after_command_exit() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let marker = fixture.root.path().join("background-child");
    let first = cli(&url, &["create", "--task", "leave both pipes open"]);
    let next = cli(&url, &["create", "--task", "check cleanup"]);
    let mut sibling = Process(Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let runner = run_runner(
        &url,
        r#"
        if test -f "$1"; then
            test ! -e "/proc/$(cat "$1")"
            echo reaped
        else
            sleep 30 &
            echo "$!" > "$1"
            echo captured-stdout
            echo captured-stderr >&2
            # Write past the log cap before exiting, with both pipes still inherited.
            head -c 262144 /dev/zero | tr '\000' x >&2
            exit 7
        fi
        "#,
        &[&marker],
        None,
    );
    let next_id = next["issue_id"].as_str().unwrap();
    wait_until(|| cli(&url, &["show", next_id])["run"]["phase"] == "settled");
    let view = cli(&url, &["show", first["issue_id"].as_str().unwrap()]);
    assert_eq!(view["run"]["stop_pending"], false);
    assert_eq!(view["run"]["result"]["process"]["code"], 7);
    let logs = &view["run"]["logs"];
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
    let run = &cli(&url, &["show", next_id])["run"];
    assert_eq!(run["result"]["process"]["code"], 0);
    assert_eq!(run["logs"][0]["text"], "reaped\n");
    assert!(sibling.0.try_wait().unwrap().is_none());

    drop(runner);
    drop(server);
    let db = Connection::open(&fixture.db).unwrap();
    let sequence = |issue_id: &str, kind: &str| {
        db.query_row(
            "SELECT sequence FROM activity WHERE issue_id=? AND kind=?",
            [issue_id, kind],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert!(
        sequence(first["issue_id"].as_str().unwrap(), "local_stop_verified")
            < sequence(next_id, "run_assigned")
    );
}
