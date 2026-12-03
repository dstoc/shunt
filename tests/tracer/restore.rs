use super::*;
use std::io::Read;

#[test]
fn connected_runner_waits_through_two_restored_boots_until_fenced_owner_activation() {
    let mut f = Fixture::new();
    let (mut server, url) = f.server("");
    let issue = blockers::new_issue(&url, "record one fixture invocation");
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&server.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(server.wait_for_exit().success());
    let bundle = f.root.path().join("bundle");
    let restored = f.root.path().join("restored");
    for (action, paths) in [
        ("create", vec![&f.db, &bundle]),
        ("restore", vec![&bundle, &restored]),
    ] {
        assert!(
            command()
                .args(["backup", action])
                .args(paths)
                .status()
                .unwrap()
                .success()
        );
    }
    let receipt: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    let id = receipt["restore"]["restore_id"].as_str().unwrap();
    f.db = f.root.path().join("moved.db");
    fs::rename(restored.join("shunt.sqlite"), &f.db).unwrap();
    let calls = f.root.path().join("calls");
    for activate in [false, true] {
        let (_server, url) = f.server("");
        let mut observer = assignments(&url);
        let _runner = run_runner(&url, "echo invoked >> \"$1\"", &[&calls], None);
        // The daemon's declaration closes our previous generation. Receiving its
        // final frame proves the real runner reached the server on each boot.
        let mut frames = String::new();
        observer.read_to_string(&mut frames).unwrap();
        assert!(frames.contains("superseded") && !frames.contains("data:"));
        assert!(cli(&url, &["show", &issue])["run"].is_null());
        assert!(!calls.exists());
        if activate {
            let activate = |key: &str, observed: &str, fenced: bool| {
                http()
                    .post(format!("{url}/v1/restore"))
                    .bearer_auth(key)
                    .json(&json!({"restore_id":observed,"original_fenced":fenced}))
                    .send()
                    .unwrap()
                    .status()
            };
            assert_eq!(activate(EXTERNAL, id, true), 403);
            assert_eq!(activate(RUNNER, id, true), 403);
            assert_eq!(activate(USER, &Uuid::new_v4().to_string(), true), 409);
            assert_eq!(activate(USER, id, false), 422);
            assert!(
                command()
                    .env("SHUNT_USER_KEY", USER)
                    .args([
                        "--server",
                        &url,
                        "restore",
                        "activate",
                        id,
                        "--original-fenced"
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
            wait_until(|| {
                let run = &cli(&url, &["show", &issue])["run"];
                run["phase"] == "settled" && run["stop_pending"] == false
            });
            assert_eq!(fs::read_to_string(&calls).unwrap(), "invoked\n");
        }
    }
}
