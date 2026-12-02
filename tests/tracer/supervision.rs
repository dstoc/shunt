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
        None,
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
        None,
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
