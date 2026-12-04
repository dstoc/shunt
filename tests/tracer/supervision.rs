use super::*;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

use super::declarations::{agent_history, install_agent_policy};

const CLAIM: &str = r#"
    cat >/dev/null
    if test -e "$1"; then index=-1; else index=0; fi
    candidate=$("$SHUNT_AGENT_CLI" agent queue | jq -ce --argjson index "$index" '.[$index]')
    claim=$("$SHUNT_AGENT_CLI" agent claim --candidate "$candidate" | jq -er '.')
    version=$(printf '%s' "$candidate" | jq -er .version)
    complete() {
        "$SHUNT_AGENT_CLI" agent take "$claim" complete --base-version "$version" --workflow-revision 2 >/dev/null
    }
    printf '%s\n' "$SHUNT_AGENT_RUN" > "$1.$index.tmp"
    mv "$1.$index.tmp" "$1.$index"
"#;

fn agent_runner(url: &str, shell: &str, paths: &[&Path]) -> Process {
    run_runner(url, &format!("{CLAIM}\n{shell}"), paths)
}

fn run_id(marker: &Path, index: i32) -> String {
    let path = marker.with_extension(index.to_string());
    wait_until(|| path.exists());
    fs::read_to_string(path).unwrap().trim().to_owned()
}

fn holds(url: &str) -> Value {
    http()
        .get(format!("{url}/v1/runner/holds"))
        .bearer_auth(RUNNER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn settled(url: &str, run: &str) -> bool {
    let view = agent_history(url, run);
    view["settlement"].is_object() && view["stop_pending"] == false
}

#[test]
fn runner_reaps_the_executor_tree_after_executor_death() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_agent_policy(&url);
    let markers = f.root.path().join("pids");
    let mut unrelated = Process(Command::new("/bin/sleep").arg("60").spawn().unwrap());
    let runner = agent_runner(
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
    install_agent_policy(&url);
    let marker = f.root.path().join("orphan");
    let _runner = agent_runner(
        &url,
        r#"
        if test -e "$1"; then
            test ! -e "/proc/$(cat "$1")" && echo workspace-clear
        else
            sleep 60 </dev/null >/dev/null 2>&1 &
            echo "$!" > "$1"
        fi
        complete
    "#,
        &[&marker],
    );
    cli(&url, &["create", "--task", "background child"]);
    let first_run = run_id(&marker, 0);
    cli(&url, &["create", "--task", "next command"]);
    let second_run = run_id(&marker, -1);
    wait_until(|| settled(&url, &second_run));
    assert_eq!(
        agent_history(&url, &first_run)["settlement"]["process"]["code"],
        0
    );
    let run = agent_history(&url, &second_run);
    assert_eq!(run["settlement"]["process"]["code"], 0);
    assert_eq!(run["logs"][0]["text"], "workspace-clear\n");
}

#[test]
fn verified_stop_releases_capacity_after_interruption() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let markers = f.root.path().join("first-execution");
    let first_capture = f.root.path().join("first-capture");
    let untouched = f.root.path().join("other-usage.json");
    let execution_record = f.root.path().join("execution");
    fs::write(&untouched, r#"{"input_tokens":123}"#).unwrap();
    let issue = cli(&url, &["create", "--task", "interrupt this command"]);
    let first_id = issue["issue_id"].as_str().unwrap();
    let next = cli(&url, &["create", "--task", "take released capacity"]);
    let next_id = next["issue_id"].as_str().unwrap();
    let runner = agent_runner(
        &url,
        r#"
        if test ! -e "$1"; then
            printf '%s' '{"input_tokens":81}' > "$SHUNT_USAGE_FILE"
            printf '%s
' "$SHUNT_USAGE_FILE" > "$2"
            printf '%s\n' "$SHUNT_AGENT_EXECUTION" "$SHUNT_RUN_KEY" > "$4"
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
            complete
        fi
    "#,
        &[&markers, &first_capture, &untouched, &execution_record],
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

    let first_run = run_id(&markers, 0);
    let second_run = run_id(&markers, -1);
    wait_until(|| settled(&url, &second_run));
    let first = agent_history(&url, &first_run);
    assert_eq!(first["claims"][0]["issue_id"], first_id);
    assert_eq!(first["recovery"], "interrupted");
    assert_eq!(first["stop_pending"], false);
    assert!(first["settlement"]["process"].is_null());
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
            .starts_with(&format!("shunt-usage-{first_run}-"))
    );
    assert!(!runner_capture.exists());
    assert_eq!(
        fs::read_to_string(untouched).unwrap(),
        r#"{"input_tokens":123}"#
    );
    let second = agent_history(&url, &second_run);
    assert_eq!(second["claims"][0]["issue_id"], next_id);
    assert_eq!(second["logs"][0]["text"], "recovered-slot\n");
    assert_eq!(second["settlement"]["process"]["code"], 0);
    assert!(second["settlement"]["usage"].is_null());
    assert!(first["settlement"]["usage"].is_null());
    assert_eq!(first["claims"].as_array().unwrap().len(), 1);
    let execution_record = fs::read_to_string(execution_record).unwrap();
    let [execution, key] = execution_record.lines().collect::<Vec<_>>()[..] else {
        panic!("missing execution credential fixture");
    };
    assert_eq!(
        http()
            .get(format!("{url}/v1/runs/{first_run}/launch"))
            .query(&[("execution_id", execution)])
            .bearer_auth(key)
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
            "SELECT count(*) FROM activity WHERE run_id=? AND kind='run_finished'",
            [&first_run],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn finished_executor_keeps_server_slot_until_daemon_proves_stop() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    install_agent_policy(&url);
    let marker = f.root.path().join("orphan");
    let gate = f.root.path().join("release");
    let runner = agent_runner(
        &url,
        r#"
        if test ! -e "$1"; then
            sleep 60 </dev/null >/dev/null 2>&1 &
            echo "$!" > "$1"
            while test ! -e "$2"; do sleep 0.02; done
        else
            test ! -e "/proc/$(cat "$1")" && echo next-issue
        fi
        complete
    "#,
        &[&marker, &gate],
    );
    cli(&url, &["create", "--task", "pause supervisor"]);
    let first_run = run_id(&marker, 0);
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
    wait_until(|| agent_history(&url, &first_run)["settlement"].is_object());
    let queued = cli(&url, &["create", "--task", "hold reservation"]);
    let queued_id = queued["issue_id"].as_str().unwrap();
    assert_eq!(agent_history(&url, &first_run)["stop_pending"], true);
    assert_eq!(holds(&url), json!([first_run]));
    let orphan = fs::read_to_string(&marker).unwrap();
    assert!(PathBuf::from(format!("/proc/{}", orphan.trim())).exists());
    let v = cli(&url, &["show", queued_id]);
    assert!(v["claim"].is_null());
    assert!(!marker.with_extension("-1").exists());
    pidfd_send_signal(handle, Signal::CONT).unwrap();
    let next_run = run_id(&marker, -1);
    wait_until(|| settled(&url, &next_run));
    assert_eq!(agent_history(&url, &first_run)["stop_pending"], false);
    assert_eq!(holds(&url), json!([]));
    assert_eq!(
        agent_history(&url, &next_run)["logs"][0]["text"],
        "next-issue\n"
    );
}

#[test]
fn replacement_daemon_cannot_clear_old_local_stop_hold() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    install_agent_policy(&url);
    let active = f.root.path().join("active");
    let release = f.root.path().join("release");
    let runner = agent_runner(
        &url,
        r#"
        touch "$1"
        while test ! -e "$2"; do sleep 0.02; done
        echo retained-finish
        complete
    "#,
        &[&active, &release],
    );
    cli(&url, &["create", "--task", "lose daemon"]);
    let run = run_id(&active, 0);
    wait_until(|| active.exists());
    drop(runner);
    fs::write(&release, "").unwrap();
    wait_until(|| agent_history(&url, &run)["settlement"].is_object());
    let original = agent_history(&url, &run);
    assert_eq!(original["stop_pending"], true);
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
    assert!(notice.contains(&run));
    let queued = cli(&url, &["show", queued_id]);
    assert!(queued["claim"].is_null());
    assert_eq!(holds(&url), json!([run]));
    assert_eq!(agent_history(&url, &run), original);
}
