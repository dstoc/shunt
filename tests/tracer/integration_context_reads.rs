use super::deployment::{NamedInstance, success};
use super::integration_key::register_actor_with;
use super::*;

use reqwest::{Method, blocking::Response};

const PROJECT_CONTEXT: &str = "/v1/projects/default/context/items";
const SHARED_CONTEXT: &str = "/v1/context/shared/items";

fn request(
    instance: &NamedInstance,
    actor: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Response {
    let request = http()
        .request(method, format!("{}{path}", instance.url))
        .bearer_auth(actor);
    match body {
        Some(body) => request.json(&body),
        None => request,
    }
    .send()
    .unwrap()
}

fn read(instance: &NamedInstance, actor: &str, path: &str) -> Response {
    request(instance, actor, Method::GET, path, None)
}

fn view(response: Response) -> Value {
    if !response.status().is_success() {
        panic!("HTTP {}: {}", response.status(), response.text().unwrap());
    }
    response.json().unwrap()
}

fn grant(instance: &NamedInstance, choice: Value) {
    let owner = &instance.owner;
    let path = "/v1/integrations/reader/grant";
    let baseline = view(read(instance, owner, path));
    view(request(
        instance,
        owner,
        Method::PUT,
        path,
        Some(json!({"expected":baseline["version"],"grant":choice})),
    ));
}

fn selected(project: &str, capabilities: &[&str]) -> Value {
    json!({"scope":"selected","project_ids":[project],"capabilities":capabilities})
}

fn item(path: &str, number: u128) -> String {
    format!("{path}/{}", Uuid::from_u128(number))
}

fn prompt(scope: Value, base: i64, body: &str) -> Value {
    json!({"base_revision":base,"item":{"scope":scope,"position":0,
           "name":"guide","payload":{"kind":"prompt","body":body}}})
}

fn append(entry: &str) -> Value {
    json!({"request_id":Uuid::new_v4(),"entry":entry})
}

#[test]
fn integration_context_and_journals_read_only_the_granted_scope() {
    let root = tempfile::tempdir().unwrap();
    let (_server, work) = NamedInstance::start(root.path(), "work");
    let owner = &work.owner;
    let project = view(read(&work, owner, "/v1/projects/default/pickup"));
    request(
        &work,
        owner,
        Method::POST,
        "/v1/projects",
        Some(json!({
            "id":"sibling","name":"Sibling","workflow_id":project["default_workflow_id"],
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION,
        })),
    )
    .error_for_status()
    .unwrap();
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let local = json!({"scope":"project_state","project_id":"default","state_id":state});
    let global = json!({"scope":"global_state","state_id":state});
    let sibling = json!({"scope":"project","project_id":"sibling"});
    let owner_put = |n, base, scope, body| {
        view(request(
            &work,
            owner,
            Method::PUT,
            &item(PROJECT_CONTEXT, n),
            Some(prompt(scope, base, body)),
        ));
    };
    for n in 1..=33 {
        owner_put(n, 0, local.clone(), "project prompt");
    }
    for n in 100..=132 {
        let scope = if n == 100 {
            json!({"scope":"global"})
        } else {
            global.clone()
        };
        owner_put(n, 0, scope, "shared prompt");
    }
    let sibling_items = "/v1/projects/sibling/context/items";
    view(request(
        &work,
        owner,
        Method::PUT,
        &item(sibling_items, 200),
        Some(prompt(sibling, 0, "sibling prompt")),
    ));
    let journal = format!("/v1/projects/default/states/{state}/journal");
    let sibling_journal = format!("/v1/projects/sibling/states/{state}/journal");
    for _ in 0..33 {
        view(request(
            &work,
            owner,
            Method::POST,
            &journal,
            Some(append("project note")),
        ));
    }
    let foreign = view(request(
        &work,
        owner,
        Method::POST,
        &sibling_journal,
        Some(append("sibling note")),
    ));
    let other_state = WorkflowStateId::DONE.as_str();
    let other_journal = format!("/v1/projects/default/states/{other_state}/journal");
    let other = view(request(
        &work,
        owner,
        Method::POST,
        &other_journal,
        Some(append("other state note")),
    ));
    let (_, key) = register_actor_with(
        work.instance_cli(),
        &work.url,
        owner,
        "reader",
        &root.path().join("reader.key"),
    );
    let own = |path: &str| read(&work, &key, path);
    assert_eq!(own(PROJECT_CONTEXT).status(), 403);
    assert_eq!(own(SHARED_CONTEXT).status(), 403);
    assert_eq!(own(&journal).status(), 403);

    grant(&work, selected("default", &["read-context"]));
    let contexts = view(own(PROJECT_CONTEXT));
    assert_eq!(contexts["items"].as_array().unwrap().len(), 32);
    assert!(
        contexts["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["scope"]["project_id"] == "default")
    );
    let context_cursor = contexts["next_cursor"].as_str().unwrap();
    assert_eq!(own(sibling_items).status(), 403);
    assert_eq!(own(&item(PROJECT_CONTEXT, 100)).status(), 404);
    assert_eq!(own(&item(PROJECT_CONTEXT, 200)).status(), 404);
    assert_eq!(own(SHARED_CONTEXT).status(), 403);
    assert_eq!(own(&journal).status(), 403);
    assert_eq!(
        request(
            &work,
            &key,
            Method::PUT,
            &item(PROJECT_CONTEXT, 1),
            Some(prompt(local.clone(), 1, "denied edit"))
        )
        .status(),
        403
    );
    assert_eq!(
        request(
            &work,
            &key,
            Method::DELETE,
            &format!("{}?base_revision=1", item(PROJECT_CONTEXT, 1)),
            None
        )
        .status(),
        403
    );

    // The selected historical revision determines visibility, not the head.
    owner_put(33, 1, global.clone(), "now shared");
    owner_put(101, 1, local.clone(), "now local");
    let tail = view(own(&format!("{PROJECT_CONTEXT}?cursor={context_cursor}")));
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["item_id"], Uuid::from_u128(33).to_string());
    assert_eq!(tail["items"][0]["revision"], 1);
    for path in [
        item(PROJECT_CONTEXT, 33),
        format!("{}?revision=1", item(PROJECT_CONTEXT, 101)),
    ] {
        assert_eq!(own(&path).status(), 404);
    }
    assert_eq!(
        view(own(&format!("{}?revision=1", item(PROJECT_CONTEXT, 33))))["payload"]["body"],
        "project prompt"
    );
    assert_eq!(
        view(own(&item(PROJECT_CONTEXT, 101)))["payload"]["body"],
        "now local"
    );

    grant(
        &work,
        json!({"scope":"all","capabilities":["manage-context"]}),
    );
    assert_eq!(view(own(&item(PROJECT_CONTEXT, 101)))["revision"], 2);
    assert_eq!(own(SHARED_CONTEXT).status(), 403);
    assert_eq!(own(&journal).status(), 403);
    grant(&work, selected("sibling", &["read-context"]));
    assert_eq!(
        own(&format!("{PROJECT_CONTEXT}?cursor={context_cursor}")).status(),
        403
    );
    assert_eq!(
        view(own(&item(sibling_items, 200)))["payload"]["body"],
        "sibling prompt"
    );

    grant(
        &work,
        json!({"scope":"no_projects","capabilities":["read-workflows"]}),
    );
    assert_eq!(own(PROJECT_CONTEXT).status(), 403);
    assert_eq!(own(SHARED_CONTEXT).status(), 403);
    grant(
        &work,
        json!({"scope":"no_projects","capabilities":["read-context","read-journals"]}),
    );
    assert_eq!(own(PROJECT_CONTEXT).status(), 403);
    assert_eq!(own(sibling_items).status(), 403);
    assert_eq!(own(&journal).status(), 403);
    grant(
        &work,
        json!({"scope":"no_projects","capabilities":["read-shared-context"]}),
    );
    let shared = success(
        work.cli()
            .env("SHUNT_API_KEY", &key)
            .env("SHUNT_PROJECT", "work/default")
            .args(["--instance", "work", "context", "list", "--shared"]),
    );
    assert_eq!(shared["items"].as_array().unwrap().len(), 32);
    assert!(
        shared["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| matches!(
                item["scope"]["scope"].as_str(),
                Some("global" | "global_state")
            ))
    );
    assert!(
        shared["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["scope"]["scope"] == "global")
    );
    let shared_cursor = shared["next_cursor"].as_str().unwrap();
    let shared_tail = view(own(&format!("{SHARED_CONTEXT}?cursor={shared_cursor}")));
    assert_eq!(shared_tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        shared_tail["items"][0]["item_id"],
        Uuid::from_u128(132).to_string()
    );
    assert_eq!(
        own(&format!("{SHARED_CONTEXT}?cursor={context_cursor}")).status(),
        422
    );
    assert_eq!(
        own(&format!(
            "{SHARED_CONTEXT}?cursor={}",
            context_cursor.replacen("default:", "@shared:", 1)
        ))
        .status(),
        422
    );
    assert_eq!(own(PROJECT_CONTEXT).status(), 403);
    assert_eq!(own(&journal).status(), 403);
    assert_eq!(
        own(&format!("{}?revision=1", item(SHARED_CONTEXT, 33))).status(),
        404
    );
    assert_eq!(own(&item(SHARED_CONTEXT, 101)).status(), 404);
    assert_eq!(own(&item(SHARED_CONTEXT, 200)).status(), 404);
    let retained = success(work.cli().env("SHUNT_API_KEY", &key).args([
        "--instance",
        "work",
        "context",
        "show",
        &Uuid::from_u128(101).to_string(),
        "--shared",
        "--revision",
        "1",
    ]));
    assert_eq!(retained["payload"]["body"], "shared prompt");
    assert_eq!(
        view(own(&item(SHARED_CONTEXT, 33)))["payload"]["body"],
        "now shared"
    );
    assert_eq!(
        request(
            &work,
            &key,
            Method::PUT,
            &item(SHARED_CONTEXT, 33),
            Some(prompt(global, 2, "denied shared edit"))
        )
        .status(),
        405
    );

    grant(
        &work,
        selected("default", &["read-context", "read-journals"]),
    );
    assert_eq!(
        own(&format!("{PROJECT_CONTEXT}?cursor={shared_cursor}")).status(),
        422
    );
    assert_eq!(
        own(&format!(
            "{PROJECT_CONTEXT}?cursor={}",
            shared_cursor.replacen("@shared:", "default:", 1)
        ))
        .status(),
        422
    );
    assert_eq!(own(SHARED_CONTEXT).status(), 403);
    let history = view(own(&format!("{journal}/versions")));
    assert_eq!(history["versions"].as_array().unwrap().len(), 32);
    let history_cursor = history["next_cursor"].as_str().unwrap();
    for entry in [foreign, other] {
        let foreign_cursor = format!("default:{state}:33:{}", entry["activity_sequence"]);
        assert_eq!(
            own(&format!("{journal}/versions?cursor={foreign_cursor}")).status(),
            422
        );
    }
    assert_eq!(own(&sibling_journal).status(), 403);
    let current = view(own(&journal));
    assert_eq!(current["version"], 33);
    assert!(current["body"].as_str().unwrap().contains("project note"));
    assert!(!current["body"].as_str().unwrap().contains("sibling note"));
    assert_eq!(
        request(&work, &key, Method::POST, &journal, Some(append("denied"))).status(),
        403
    );
    assert_eq!(
        request(
            &work,
            &key,
            Method::PUT,
            &journal,
            Some(json!({
                "request_id":Uuid::new_v4(),"base_version":33,"body":"denied"
            }))
        )
        .status(),
        403
    );
    view(request(
        &work,
        owner,
        Method::POST,
        &journal,
        Some(append("next note")),
    ));
    for (resource, body) in [
        ("pickup", json!({"base_revision":1,"paused":true})),
        ("archive", json!({"base_revision":1,"archived":true})),
    ] {
        request(
            &work,
            owner,
            Method::PUT,
            &format!("/v1/projects/default/{resource}"),
            Some(body),
        )
        .error_for_status()
        .unwrap();
    }
    let tail = view(own(&format!("{journal}/versions?cursor={history_cursor}")));
    assert_eq!(tail["through_version"], 33);
    assert_eq!(tail["versions"].as_array().unwrap().len(), 1);
    assert_eq!(tail["versions"][0]["version"], 33);
    assert_eq!(
        view(own(&format!("{journal}?version=1")))["body"],
        "project note"
    );
    assert_eq!(view(own(&journal))["version"], 34);
    assert_eq!(
        view(own(&format!("{}?revision=1", item(PROJECT_CONTEXT, 33))))["revision"],
        1
    );

    grant(&work, selected("default", &["manage-journals"]));
    assert_eq!(view(own(&format!("{journal}?version=1")))["version"], 1);
    assert_eq!(own(PROJECT_CONTEXT).status(), 403);
    assert_eq!(own(SHARED_CONTEXT).status(), 403);
    grant(&work, json!({"scope":"revoked"}));
    assert_eq!(
        own(&format!("{journal}/versions?cursor={history_cursor}")).status(),
        403
    );
    assert_eq!(own(&journal).status(), 403);
}

#[test]
fn empty_integration_journal_does_not_reveal_sibling_workflow_states() {
    let root = tempfile::tempdir().unwrap();
    let (_server, work) = NamedInstance::start(root.path(), "work");
    let owner = &work.owner;
    let mut definition: Value = serde_json::from_str(super::activation::DEFINITION).unwrap();
    definition.as_object_mut().unwrap().remove("revision");
    let workflow = view(request(
        &work,
        owner,
        Method::POST,
        "/v1/workflows",
        Some(definition),
    ));
    view(request(
        &work,
        owner,
        Method::POST,
        "/v1/projects",
        Some(json!({
            "id":"sibling","name":"Sibling","workflow_id":workflow["id"],
            "workflow_revision":workflow["revision"],
        })),
    ));

    let known = workflow["initial_state_id"].as_str().unwrap().to_owned();
    let unknown = Uuid::new_v4().to_string();
    let journal = |project, state: &str| format!("/v1/projects/{project}/states/{state}/journal");
    let sibling = journal("sibling", &known);
    view(request(
        &work,
        owner,
        Method::POST,
        &sibling,
        Some(append("sibling note")),
    ));
    let known_in_default = journal("default", &known);
    let unknown_in_default = journal("default", &unknown);
    // Preserve the member view: a recognized state without a local journal
    // has version 0, while an unknown state remains missing.
    assert_eq!(view(read(&work, owner, &known_in_default))["version"], 0);
    assert_eq!(
        view(read(&work, owner, &format!("{known_in_default}/versions")))["through_version"],
        0
    );
    assert_eq!(read(&work, owner, &unknown_in_default).status(), 404);
    assert_eq!(
        read(&work, owner, &format!("{unknown_in_default}/versions")).status(),
        404
    );

    let (_, key) = register_actor_with(
        work.instance_cli(),
        &work.url,
        owner,
        "reader",
        &root.path().join("reader.key"),
    );
    for capability in ["read-journals", "manage-journals"] {
        grant(&work, selected("default", &[capability]));
        for (path, state) in [(&known_in_default, &known), (&unknown_in_default, &unknown)] {
            assert_eq!(
                view(read(&work, &key, path)),
                json!({
                    "project_id":"default","state_id":state,"version":0,
                    "activity_sequence":null,"body":"",
                })
            );
            assert_eq!(
                view(read(&work, &key, &format!("{path}/versions"))),
                json!({
                    "project_id":"default","state_id":state,
                    "through_version":0,"versions":[],"next_cursor":null,
                })
            );
            assert_eq!(
                read(&work, &key, &format!("{path}?version=1")).status(),
                404
            );
        }
        assert_eq!(read(&work, &key, &sibling).status(), 403);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_and_journal_reads_each_make_one_scoped_request() {
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
    };
    use std::net::Ipv4Addr;

    const ID: &str = "10000000-0000-4000-8000-000000000001";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let tx = tx.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer sk-she-reader-fixture");
                tx.send((
                    method,
                    uri.path().to_owned(),
                    uri.query().map(str::to_owned),
                ))
                .unwrap();
                Json(json!({"version":2,"body":"fixture","items":[],"versions":[]}))
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let cli = || {
        let mut cmd = command();
        cmd.env("SHUNT_SERVER", &origin)
            .env_remove("SHUNT_INSTANCE")
            .env("SHUNT_PROJECT", "work/ops")
            .env("SHUNT_API_KEY", "sk-she-reader-fixture");
        cmd
    };
    for (args, path, query) in [
        (
            &["context", "list"][..],
            "/instances/work/v1/projects/ops/context/items".to_owned(),
            None,
        ),
        (
            &["context", "show", ID, "--revision", "2"],
            format!("/instances/work/v1/projects/ops/context/items/{ID}"),
            Some("revision=2"),
        ),
        (
            &["--instance", "work", "context", "list", "--shared"],
            "/instances/work/v1/context/shared/items".to_owned(),
            None,
        ),
        (
            &[
                "--instance",
                "work",
                "context",
                "show",
                ID,
                "--shared",
                "--revision",
                "2",
            ],
            format!("/instances/work/v1/context/shared/items/{ID}"),
            Some("revision=2"),
        ),
        (
            &["journal", "show", "--state", ID, "--version", "2"],
            format!("/instances/work/v1/projects/ops/states/{ID}/journal"),
            Some("version=2"),
        ),
        (
            &["journal", "history", "--state", ID],
            format!("/instances/work/v1/projects/ops/states/{ID}/journal/versions"),
            None,
        ),
    ] {
        let mut cmd = cli();
        cmd.args(args);
        let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(
            seen.try_recv().unwrap(),
            (Method::GET, path, query.map(str::to_owned))
        );
        assert!(
            seen.try_recv().is_err(),
            "{args:?} made more than one request"
        );
    }
    for args in [
        &["context", "list", "--shared"][..],
        &[
            "--instance",
            "work",
            "--project",
            "work/ops",
            "context",
            "list",
            "--shared",
        ],
    ] {
        let mut cmd = cli();
        cmd.args(args);
        let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(
            seen.try_recv().is_err(),
            "{args:?} should fail before requesting"
        );
    }
    server.abort();
}
