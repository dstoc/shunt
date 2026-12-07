use super::deployment::{NamedInstance, maintenance};
use super::integration_key::register_actor_with;
use super::restore::stop_server;
use super::*;
use reqwest::{Method, blocking::Response};

fn request(url: &str, key: &str, method: Method, path: &str, body: Option<Value>) -> Response {
    let request = http()
        .request(method, format!("{url}{path}"))
        .bearer_auth(key);
    match body {
        Some(body) => request.json(&body),
        None => request,
    }
    .send()
    .unwrap()
}
fn ok(response: Response) -> Value {
    if !response.status().is_success() {
        panic!("HTTP {}: {}", response.status(), response.text().unwrap());
    }
    response.json().unwrap()
}

#[test]
fn integration_maintenance_is_capability_and_project_scoped_through_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT.as_str();
    let context = "/v1/projects/default/context/items";
    let sibling_context = "/v1/projects/sibling/context/items";
    let journal = format!("/v1/projects/default/states/{state}/journal");
    let sibling_journal = format!("/v1/projects/sibling/states/{state}/journal");
    let grant_path = "/v1/integrations/guide/grant";
    let key_path = "/v1/integrations/guide/key";
    let (key_ref, actor) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "guide",
        &root.path().join("guide.key"),
    );
    let get = |key: &str, path: &str| request(url, key, Method::GET, path, None);
    let send = |key: &str, method, path: &str, body| request(url, key, method, path, Some(body));
    let grant = |desired: Value| {
        let current = ok(get(owner, grant_path));
        ok(send(
            owner,
            Method::PUT,
            grant_path,
            json!({"expected":current["version"],"grant":desired}),
        ))
    };
    let project = ok(get(owner, "/v1/projects/default/pickup"));
    let create_project = |id: &str| {
        ok(send(
            owner,
            Method::POST,
            "/v1/projects",
            json!({
                "id":id,"name":id,"workflow_id":project["default_workflow_id"],
                "workflow_revision":shunt::workflow::WORKFLOW_REVISION,
            }),
        ))
    };
    create_project("sibling");
    let item_id = |id| Uuid::from_u128(id);
    let item_path = |id| format!("{context}/{}", item_id(id));
    let shared_scope = json!({"scope":"global"});
    let local_scope = json!({"scope":"project","project_id":"default"});
    let state_scope = json!({"scope":"project_state","project_id":"default","state_id":state});
    let sibling_scope = json!({"scope":"project","project_id":"sibling"});
    let put = |key: &str, path: &str, base, scope: &Value, text: &str| {
        send(
            key,
            Method::PUT,
            path,
            json!({"base_revision":base,"item":{
                "scope":scope,"position":0,"name":"guide","payload":{"kind":"prompt","body":text}
            }}),
        )
    };
    let remove = |key: &str, id, rev| {
        request(
            url,
            key,
            Method::DELETE,
            &format!("{}?base_revision={rev}", item_path(id)),
            None,
        )
    };

    let shared = ok(put(owner, &item_path(1), 0, &shared_scope, "shared"));
    ok(put(
        owner,
        &item_path(2),
        0,
        &shared_scope,
        "old shared revision",
    ));
    ok(put(
        owner,
        &item_path(2),
        1,
        &local_scope,
        "now project-only",
    ));
    ok(put(
        owner,
        &format!("{sibling_context}/{}", item_id(3)),
        0,
        &sibling_scope,
        "sibling",
    ));
    let append = json!({"request_id":Uuid::new_v4(),"entry":"local note"});
    let rewrite = json!({"request_id":Uuid::new_v4(),"base_version":1,"body":"replacement"});
    ok(send(
        owner,
        Method::POST,
        &sibling_journal,
        json!({"request_id":Uuid::new_v4(),"entry":"sibling note"}),
    ));
    for path in [context, &journal] {
        assert_eq!(get(&actor, path).status(), 403);
    }
    let selected = |context, journal| {
        let capabilities: Vec<_> = [(context, "manage-context"), (journal, "manage-journals")]
            .into_iter()
            .filter_map(|(include, capability): (bool, _)| include.then_some(capability))
            .collect();
        json!({"scope":"selected","project_ids":["default"],"capabilities":capabilities})
    };
    let context_only = grant(selected(true, false));
    assert_eq!(context_only["capabilities"], json!(["manage-context"]));
    assert_eq!(get(&actor, &journal).status(), 403);
    assert_eq!(
        send(&actor, Method::POST, &journal, append.clone()).status(),
        403
    );

    for path in ["/v1/context/items", sibling_context] {
        assert_eq!(get(&actor, path).status(), 403);
    }
    for path in [
        item_path(1),
        format!("{}?revision=1", item_path(2)),
        item_path(3),
    ] {
        assert_eq!(get(&actor, &path).status(), 404);
    }
    let old_global_cursor = format!("default:{}:{}:1", shared["activity_sequence"], item_id(1));
    assert_eq!(
        get(&actor, &format!("{context}?cursor={old_global_cursor}")).status(),
        422
    );
    assert_eq!(ok(get(&actor, &item_path(2)))["revision"], 2);
    for scope in [&shared_scope, &sibling_scope] {
        assert_eq!(put(&actor, &item_path(2), 2, scope, "denied").status(), 422);
    }
    assert_eq!(
        put(&actor, &item_path(1), 1, &local_scope, "denied").status(),
        404
    );
    assert_eq!(
        put(&actor, &item_path(3), 1, &local_scope, "denied").status(),
        404
    );
    assert_eq!(remove(&actor, 1, 1).status(), 404);
    // Global and sibling rows do not consume places in a bounded page.
    for id in 4..38 {
        assert_eq!(
            ok(put(&actor, &item_path(id), 0, &state_scope, "fixture"))["revision"],
            1
        );
    }
    let page = ok(get(&actor, context));
    let first_page = page["items"].as_array().unwrap();
    assert_eq!(first_page.len(), 32);
    assert_eq!(first_page[0]["item_id"], item_id(2).to_string());
    assert_eq!(first_page[31]["item_id"], item_id(34).to_string());
    let tail = ok(get(
        &actor,
        &format!("{context}?cursor={}", page["next_cursor"].as_str().unwrap()),
    ));
    assert_eq!(tail["items"].as_array().unwrap().len(), 3);
    assert!(tail["next_cursor"].is_null());
    assert_eq!(
        put(&actor, &item_path(4), 0, &state_scope, "stale").status(),
        409
    );
    assert_eq!(
        ok(put(&actor, &item_path(4), 1, &state_scope, "edited"))["revision"],
        2
    );
    assert_eq!(ok(remove(&actor, 4, 2))["deleted"], true);
    assert_eq!(ok(get(owner, &item_path(1)))["payload"]["body"], "shared");

    grant(selected(false, true));
    assert_eq!(get(&actor, context).status(), 403);
    assert_eq!(
        put(&actor, &item_path(2), 2, &local_scope, "denied").status(),
        403
    );
    for path in [
        sibling_journal.clone(),
        format!("{sibling_journal}?version=1"),
        format!("{sibling_journal}/versions"),
    ] {
        assert_eq!(get(&actor, &path).status(), 403);
    }
    assert_eq!(ok(get(&actor, &journal))["version"], 0);
    let first = ok(send(&actor, Method::POST, &journal, append.clone()));
    let second = ok(send(&actor, Method::PUT, &journal, rewrite.clone()));
    assert_eq!(first["version"], 1);
    assert_eq!(second["version"], 2);
    assert_eq!(
        send(owner, Method::POST, &journal, append.clone()).status(),
        409
    );
    let history = ok(get(&actor, &format!("{journal}/versions")));
    assert_eq!(history["versions"][0]["actor"], "external:guide");
    assert_eq!(history["versions"][1]["actor"], "external:guide");
    assert_eq!(
        ok(get(&actor, &format!("{journal}?version=1")))["body"],
        "local note"
    );
    assert_eq!(
        send(
            &actor,
            Method::PUT,
            &journal,
            json!({"request_id":Uuid::new_v4(),"base_version":1,"body":"stale"})
        )
        .status(),
        409
    );

    let rotated = ok(send(
        owner,
        Method::PUT,
        key_path,
        json!({
            "expected":key_ref["version"],"operation":"rotate",
        }),
    ));
    let current = rotated["bearer"].as_str().unwrap();
    assert_eq!(
        send(&actor, Method::POST, &journal, append.clone()).status(),
        403
    );
    assert_eq!(
        ok(send(current, Method::POST, &journal, append.clone())),
        first
    );
    assert_eq!(
        ok(send(current, Method::PUT, &journal, rewrite.clone())),
        second
    );
    grant(selected(true, true));
    assert_eq!(
        send(current, Method::POST, &journal, append.clone()).status(),
        409
    );
    assert_eq!(
        send(current, Method::PUT, &journal, rewrite.clone()).status(),
        409
    );
    let renew = json!({"request_id":Uuid::new_v4(),"entry":"new grant"});
    assert_eq!(
        ok(send(current, Method::POST, &journal, renew.clone()))["version"],
        3
    );

    ok(send(
        owner,
        Method::PUT,
        "/v1/projects/default/pickup",
        json!({"base_revision":1,"paused":true}),
    ));
    ok(send(
        owner,
        Method::PUT,
        "/v1/projects/default/archive",
        json!({"base_revision":1,"archived":true}),
    ));
    assert_eq!(get(current, &journal).status(), 200);
    assert_eq!(get(current, context).status(), 200);
    assert_eq!(
        put(current, &item_path(2), 2, &local_scope, "archived").status(),
        409
    );
    assert_eq!(remove(current, 2, 2).status(), 409);
    assert_eq!(
        send(
            current,
            Method::POST,
            &journal,
            json!({"request_id":Uuid::new_v4(),"entry":"archived"})
        )
        .status(),
        409
    );
    assert_eq!(
        ok(send(current, Method::POST, &journal, renew.clone()))["version"],
        3
    );

    grant(json!({"scope":"all","capabilities":["manage-journals"]}));
    create_project("later");
    let later = format!("/v1/projects/later/states/{state}/journal");
    assert_eq!(
        ok(send(
            current,
            Method::POST,
            &later,
            json!({"request_id":Uuid::new_v4(),"entry":"future project"})
        ))["version"],
        1
    );
    assert_eq!(get(current, context).status(), 403);

    stop_server(server);
    let bundle = root.path().join("backup");
    let restored = root.path().join("restored");
    let successful = |cmd: &mut Command| {
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    successful(&mut instance.backup(&bundle));
    successful(maintenance("verify").arg(&bundle));
    successful(maintenance("restore").arg(&bundle).arg(&restored));
    let db = instance.database();
    let pristine = root.path().join("pristine.sqlite");
    fs::copy(&db, &pristine).unwrap();
    for (case, change) in [
        (
            "missing",
            "DELETE FROM external_maintenance_audit WHERE sequence=?",
        ),
        (
            "later-grant",
            "UPDATE external_maintenance_audit SET grant_id=(
            SELECT grant_id FROM external_project_grants ORDER BY generation DESC LIMIT 1
        ) WHERE sequence=?",
        ),
    ] {
        fs::copy(&pristine, &db).unwrap();
        let copied = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(
            copied
                .execute(change, [first["activity_sequence"].as_i64().unwrap()])
                .unwrap(),
            1
        );
        copied
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(copied);
        let rejected_bundle = root.path().join(format!("rejected-{case}-backup"));
        let result = instance.backup(&rejected_bundle).output().unwrap();
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("invalid integration context or journal write audit"),
            "{case}: {result:?}",
        );
        assert!(!rejected_bundle.exists());
    }

    let (_server, restored) = NamedInstance::open(restored, "work", owner.to_owned());
    let get = |key: &str, path: &str| request(&restored.url, key, Method::GET, path, None);
    assert_eq!(get(current, &journal).status(), 403);
    assert_eq!(get(current, context).status(), 403);
    assert_eq!(
        ok(get(owner, &format!("{journal}/versions")))["versions"][0]["actor"],
        "external:guide"
    );
    assert_eq!(
        ok(get(owner, &format!("{journal}?version=2")))["body"],
        "replacement"
    );
    assert_eq!(
        ok(get(owner, &format!("{}?revision=2", item_path(4))))["payload"]["body"],
        "edited"
    );
}
