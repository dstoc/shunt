use super::*;
use reqwest::blocking::Response;

pub(super) fn declaration(sequence: u64, group: &str, pairs: &[(&str, &str)]) -> Value {
    let pairs: Vec<_> = pairs
        .iter()
        .map(|(model, effort)| json!({"model":model,"effort":effort}))
        .collect();
    json!({"version":1,"sequence":sequence,"total_slots":1,"groups":[{"id":group,"slots":1,"pairs":pairs}]})
}
fn connect(url: &str, key: &str, d: &Value) -> Response {
    http()
        .post(format!("{url}/v1/assignments"))
        .bearer_auth(key)
        .json(d)
        .send()
        .unwrap()
}
pub(super) fn generation(r: &Response) -> Uuid {
    r.headers()["shunt-runner-generation"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}
pub(super) fn replace(url: &str, key: &str, g: Uuid, d: &Value) -> u16 {
    http()
        .put(format!("{url}/v1/runner/declarations/{g}"))
        .bearer_auth(key)
        .json(d)
        .send()
        .unwrap()
        .status()
        .as_u16()
}

#[test]
fn replacement_stream_fences_old_close_and_replays_only_the_frozen_capability() {
    let f = Fixture::new();
    let (server, url) = f.server("");
    let pairs = [("fixture", "high"), ("fixture", "low")];
    let full = declaration(1, "shared", &pairs);
    for key in [USER, EXTERNAL] {
        assert_eq!(connect(&url, key, &full).status(), 403);
    }
    let mut oversized = full.clone();
    oversized["groups"][0]["id"] = json!("x".repeat(4096));
    assert_eq!(connect(&url, RUNNER, &oversized).status(), 413);
    let mut parallel = full.clone();
    parallel["total_slots"] = json!(2);
    assert_eq!(connect(&url, RUNNER, &parallel).status(), 422);
    let policy = json!({"base_revision":1,"source":"package route\nchoices := [{\"model\":\"fixture\",\"effort\":\"high\"}]"});
    http()
        .put(format!("{url}/v1/policy"))
        .bearer_auth(USER)
        .json(&policy)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let created = cli(&url, &["create", "--task", "frozen group"]);
    let id = created["issue_id"].as_str().unwrap();
    let mut first = BufReader::new(connect(&url, RUNNER, &full).error_for_status().unwrap());
    let g1 = generation(first.get_ref());
    let original = frame(&mut first);
    assert_eq!(original["model"], "fixture");
    assert_eq!(original["effort"], "high");
    assert_eq!(original.as_object().unwrap().len(), 4);
    let view = cli(&url, &["show", id]);
    let key = original["run_key"].as_str().unwrap();
    let run = original["run_id"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let start = |url: &str, e| {
        http()
            .post(format!("{url}/v1/runs/{run}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id":e}))
            .send()
            .unwrap()
            .status()
            .as_u16()
    };
    let withdrawn = declaration(1, "shared", &pairs[1..]);
    let mut second = BufReader::new(
        connect(&url, RUNNER, &withdrawn)
            .error_for_status()
            .unwrap(),
    );
    let g2 = generation(second.get_ref());
    let old_end = first.lines().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(old_end.iter().any(|s| s.contains("superseded")));
    assert_eq!(
        replace(&url, RUNNER, g1, &declaration(99, "shared", &pairs)),
        409
    );
    assert_eq!(
        replace(&url, USER, g2, &declaration(2, "shared", &pairs)),
        403
    );
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(2, "renamed", &pairs)),
        409
    );
    assert_eq!(start(&url, owner), 503);
    assert_eq!(cli(&url, &["show", id]), view);
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(2, "shared", &pairs)),
        204
    );
    assert_eq!(replace(&url, RUNNER, g2, &withdrawn), 409);
    assert!(frame(&mut second) == original);
    drop(server);
    let (_server, url) = f.server("changed guidance");
    assert_eq!(start(&url, owner), 503);
    assert_eq!(
        replace(&url, RUNNER, g2, &declaration(3, "shared", &pairs)),
        409
    );
    let mut restored = BufReader::new(connect(&url, RUNNER, &full).error_for_status().unwrap());
    let g3 = generation(restored.get_ref());
    assert!(frame(&mut restored) == original);
    assert_eq!(cli(&url, &["show", id]), view);
    assert_eq!(start(&url, owner), 204);
    assert_eq!(
        replace(&url, RUNNER, g3, &declaration(2, "shared", &[])),
        204
    );
    assert_eq!(start(&url, owner), 204);
    assert_eq!(start(&url, Uuid::new_v4()), 409);
    assert_eq!(cli(&url, &["show", id])["run"]["stop_pending"], true);
}
