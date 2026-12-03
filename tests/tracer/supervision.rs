use super::*;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

#[test]
fn runner_reaps_the_executor_tree_after_executor_death() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let markers = f.root.path().join("pids");
    let mut unrelated = Process(Command::new("/bin/sleep").arg("60").spawn().unwrap());
    let runner = run_runner(
        &url,
        r#"
        sleep 60 &
        printf '%s %s %s\n' "$PPID" "$$" "$!" > "$1"
        wait
    "#,
        &[&markers],
    );
    cli(&url, &["create", "--task", "observe local stop"]);
    wait_until(|| fs::read_to_string(&markers).is_ok_and(|s| s.split_whitespace().count() == 3));
    let ids: Vec<i32> = fs::read_to_string(&markers)
        .unwrap()
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    let executor = Pid::from_raw(ids[0]).unwrap();
    let handle = pidfd_open(executor, PidfdFlags::empty()).unwrap();
    let status = fs::read_to_string(format!("/proc/{executor}/status")).unwrap();
    assert!(
        status
            .lines()
            .any(|line| line == format!("PPid:\t{}", runner.0.id()))
    );
    pidfd_send_signal(handle, Signal::KILL).unwrap();

    wait_until(|| {
        ids.iter()
            .all(|pid| !PathBuf::from(format!("/proc/{pid}")).exists())
    });
    assert!(unrelated.0.try_wait().unwrap().is_none());
}

#[test]
fn next_command_starts_after_orphan_from_successful_command_is_reaped() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let marker = f.root.path().join("orphan");
    let _runner = run_runner(
        &url,
        r#"
        if test -e "$1"; then
            test ! -e "/proc/$(cat "$1")" && echo workspace-clear
        else
            sleep 60 </dev/null >/dev/null 2>&1 &
            echo "$!" > "$1"
        fi
    "#,
        &[&marker],
    );
    let first = cli(&url, &["create", "--task", "background child"]);
    let second = cli(&url, &["create", "--task", "next command"]);
    let second_id = second["issue_id"].as_str().unwrap();
    wait_until(|| cli(&url, &["show", second_id])["run"]["phase"] == "settled");
    assert_eq!(
        cli(&url, &["show", first["issue_id"].as_str().unwrap()])["run"]["result"]["process"]["code"],
        0
    );
    let run = &cli(&url, &["show", second_id])["run"];
    assert_eq!(run["result"]["process"]["code"], 0);
    assert_eq!(run["logs"][0]["text"], "workspace-clear\n");
}

#[test]
fn verified_stop_releases_capacity_after_interruption() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let markers = f.root.path().join("first-execution");
    let first_capture = f.root.path().join("first-capture");
    let untouched = f.root.path().join("other-usage.json");
    fs::write(&untouched, r#"{"input_tokens":123}"#).unwrap();
    let issue = cli(&url, &["create", "--task", "interrupt this command"]);
    let first_id = issue["issue_id"].as_str().unwrap();
    let (_stream, assigned) = assignment(&url);
    let next = cli(&url, &["create", "--task", "take released capacity"]);
    let next_id = next["issue_id"].as_str().unwrap();
    let runner = run_runner(
        &url,
        r#"
        if test ! -e "$1"; then
            printf '%s' '{"input_tokens":81}' > "$SHUNT_USAGE_FILE"
            printf '%s
' "$SHUNT_USAGE_FILE" > "$2"
            sleep 60 &
            printf '%s %s %s\n' "$PPID" "$$" "$!" > "$1"
            wait
        else
            while read executor harness child; do
                test ! -e "/proc/$harness"
                test ! -e "/proc/$child"
            done < "$1"
            prior=$(cat "$2")
            prior_dir=$(dirname -- "$prior")
            test ! -e "$prior_dir"
            test ! -e "$(dirname -- "$prior_dir")"
            test "$SHUNT_USAGE_FILE" != "$prior"
            test ! -e "$SHUNT_USAGE_FILE"
            test -s "$3"
            echo recovered-slot
        fi
    "#,
        &[&markers, &first_capture, &untouched],
    );
    wait_until(|| fs::read_to_string(&markers).is_ok_and(|s| s.split_whitespace().count() == 3));
    let ids: Vec<i32> = fs::read_to_string(&markers)
        .unwrap()
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    let capture_path = PathBuf::from(fs::read_to_string(&first_capture).unwrap().trim());
    assert_eq!(
        fs::read_to_string(&capture_path).unwrap(),
        r#"{"input_tokens":81}"#
    );
    let executor = Pid::from_raw(ids[0]).unwrap();
    let handle = pidfd_open(executor, PidfdFlags::empty()).unwrap();
    assert!(
        fs::read_to_string(format!("/proc/{executor}/status"))
            .unwrap()
            .lines()
            .any(|line| line == format!("PPid:\t{}", runner.0.id()))
    );
    pidfd_send_signal(handle, Signal::KILL).unwrap();

    wait_until(|| {
        let view = cli(&url, &["show", next_id]);
        view["run"]["phase"] == "settled" && view["run"]["stop_pending"] == false
    });
    let first = cli(&url, &["show", first_id]);
    assert_eq!(first["run"]["id"], assigned["run_id"]);
    assert_eq!(first["run"]["phase"], "settled");
    assert_eq!(first["run"]["recovery"], "interrupted");
    assert_eq!(first["run"]["stop_pending"], false);
    assert!(first["run"]["result"].is_null());
    assert!(
        !capture_path.parent().unwrap().exists(),
        "retained capture at {capture_path:?}"
    );
    let runner_capture = capture_path.parent().unwrap().parent().unwrap();
    assert!(
        runner_capture
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(&format!(
                "shunt-usage-{}-",
                assigned["run_id"].as_str().unwrap()
            ))
    );
    assert!(!runner_capture.exists());
    assert_eq!(
        fs::read_to_string(untouched).unwrap(),
        r#"{"input_tokens":123}"#
    );
    let second = cli(&url, &["show", next_id]);
    assert_eq!(second["run"]["logs"][0]["text"], "recovered-slot\n");
    assert_eq!(second["run"]["result"]["process"]["code"], 0);
    assert!(second["run"]["result"]["usage"].is_null());
    let route = format!(
        "{url}/v1/runs/{}/launch",
        assigned["run_id"].as_str().unwrap()
    );
    assert_eq!(
        http()
            .get(route)
            .bearer_auth(assigned["run_key"].as_str().unwrap())
            .send()
            .unwrap()
            .status(),
        403
    );
    drop(runner);
    drop(server);
    let db = Connection::open(f.db).unwrap();
    let count: usize = db
        .query_row(
            "SELECT count(*) FROM activity WHERE issue_id=? AND kind='run_finished'",
            [first_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn finished_executor_keeps_server_slot_until_daemon_proves_stop() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let marker = f.root.path().join("orphan");
    let gate = f.root.path().join("release");
    let runner = run_runner(
        &url,
        r#"
        if test ! -e "$1"; then
            sleep 60 </dev/null >/dev/null 2>&1 &
            echo "$!" > "$1"
            while test ! -e "$2"; do sleep 0.02; done
        else
            test ! -e "/proc/$(cat "$1")" && echo next-issue
        fi
    "#,
        &[&marker, &gate],
    );
    let first = cli(&url, &["create", "--task", "pause supervisor"]);
    let first_id = first["issue_id"].as_str().unwrap();
    wait_until(|| fs::read_to_string(&marker).is_ok_and(|s| s.trim().parse::<u32>().is_ok()));
    let handle = pidfd_open(Pid::from_child(&runner.0), PidfdFlags::empty()).unwrap();
    pidfd_send_signal(&handle, Signal::STOP).unwrap();
    wait_until(|| {
        fs::read_to_string(format!("/proc/{}/status", runner.0.id()))
            .unwrap()
            .lines()
            .any(|l| l.starts_with("State:\tT"))
    });
    fs::write(&gate, "").unwrap();
    wait_until(|| cli(&url, &["show", first_id])["run"]["phase"] == "settled");
    let queued = cli(&url, &["create", "--task", "hold reservation"]);
    let queued_id = queued["issue_id"].as_str().unwrap();
    let pending = cli(&url, &["show", first_id]);
    assert_eq!(pending["run"]["stop_pending"], true);
    let orphan = fs::read_to_string(&marker).unwrap();
    assert!(PathBuf::from(format!("/proc/{}", orphan.trim())).exists());
    let v = cli(&url, &["show", queued_id]);
    assert!(v["run"].is_null());
    assert!(
        v["hold_reason"]
            .as_str()
            .unwrap()
            .contains("verified local stop")
    );
    pidfd_send_signal(handle, Signal::CONT).unwrap();
    wait_until(|| cli(&url, &["show", queued_id])["run"]["phase"] == "settled");
    assert_eq!(
        cli(&url, &["show", queued_id])["run"]["logs"][0]["text"],
        "next-issue\n"
    );
}

#[test]
fn replacement_daemon_cannot_clear_old_local_stop_hold() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let active = f.root.path().join("active");
    let release = f.root.path().join("release");
    let runner = run_runner(
        &url,
        r#"
        touch "$1"
        while test ! -e "$2"; do sleep 0.02; done
        echo retained-finish
    "#,
        &[&active, &release],
    );
    let first = cli(&url, &["create", "--task", "lose daemon"]);
    let id = first["issue_id"].as_str().unwrap();
    wait_until(|| active.exists());
    drop(runner);
    fs::write(&release, "").unwrap();
    wait_until(|| cli(&url, &["show", id])["run"]["phase"] == "settled");
    let original = cli(&url, &["show", id]);
    assert_eq!(original["run"]["stop_pending"], true);
    drop(server);
    let (_server, url) = f.server("");
    let queued = cli(&url, &["create", "--task", "require old proof"]);
    let queued_id = queued["issue_id"].as_str().unwrap();
    let mut daemon = Process(
        command()
            .env("SHUNT_RUNNER_KEY", RUNNER)
            .args(["--server", &url, "runner", "--", "/bin/true"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pipe = daemon.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(BufReader::new(pipe).lines().next());
    });
    let notice = rx.recv_timeout(WAIT).unwrap().unwrap().unwrap();
    assert!(notice.contains("local stop evidence unavailable"));
    assert!(notice.contains(original["run"]["id"].as_str().unwrap()));
    let queued = cli(&url, &["show", queued_id]);
    assert!(queued["run"].is_null());
    assert!(
        queued["hold_reason"]
            .as_str()
            .unwrap()
            .contains("local stop")
    );
    assert_eq!(cli(&url, &["show", id]), original);
}
