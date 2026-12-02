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

#[test]
fn inherited_reader_cannot_block_a_large_launch_after_command_exit() {
    let fixture = Fixture::new();
    // Control characters take six bytes each in JSON. Both fields fit the
    // server limits while their wire representation exceeds a 64 KiB pipe.
    let text = "prompt".to_owned() + &"\u{1b}".repeat(8192 - 6);
    let (_server, url) = fixture.server(&text);
    let first = cli(&url, &["create", "--task", &text]);
    let next = cli(&url, &["create", "--task", &text]);
    let marker = fixture.root.path().join("stdin-holder");
    let _runner = run_runner(
        &url,
        r#"
        if test -f "$1"; then
            test ! -e "/proc/$(cat "$1")"
            sha256sum
        else
            exec 3<&0
            sleep 30 <&3 >/dev/null 2>&1 &
            echo "$!" > "$1"
            exit 7
        fi
        "#,
        &[&marker],
        None,
    );
    let next_id = next["issue_id"].as_str().unwrap();
    wait_until(|| cli(&url, &["show", next_id])["run"]["phase"] == "settled");
    let former = cli(&url, &["show", first["issue_id"].as_str().unwrap()]);
    assert_eq!(former["run"]["result"]["process"]["code"], 7);
    assert_eq!(former["run"]["stop_pending"], false);
    let run = &cli(&url, &["show", next_id])["run"];
    let launch: shunt::protocol::Launch = serde_json::from_value(run["launch"].clone()).unwrap();
    let payload = serde_json::to_vec(&launch).unwrap();
    assert!(payload.len() > 65536);
    let digest = ring::digest::digest(&ring::digest::SHA256, &payload);
    assert_eq!(run["result"]["process"]["code"], 0);
    assert_eq!(
        run["logs"][0]["text"],
        format!("{}  -\n", hex::encode(digest))
    );
}
