use crate::{
    api::{self, Api},
    events::Events,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc, time::Instant};
use tokio::sync::Semaphore;
const OTHER_FRAME: usize = if api::knowledge::MAX_JOURNAL_FRAME > api::config::MAX_FRAME {
    api::knowledge::MAX_JOURNAL_FRAME
} else {
    api::config::MAX_FRAME
};
const MAX_FRAME: usize = if api::knowledge::MAX_CONTEXT_FRAME > OTHER_FRAME {
    api::knowledge::MAX_CONTEXT_FRAME
} else {
    OTHER_FRAME
};
const VERSION: &str = "2025-06-18";
#[derive(Clone)]
struct Service {
    authority: String,
    origin: String,
    api: Api,
    events: Arc<Events>,
    slots: Arc<Semaphore>,
}
pub(super) fn router(addr: SocketAddr, api: Api, events: Arc<Events>) -> Router {
    let authority = addr.to_string();
    let s = Service {
        origin: format!("http://{authority}"),
        authority,
        api,
        events,
        slots: Arc::new(Semaphore::new(32)),
    };
    Router::new()
        .route("/mcp", post(handle))
        .layer(DefaultBodyLimit::max(MAX_FRAME))
        .layer(middleware::from_fn_with_state(s.clone(), guard))
        .with_state(s)
}
async fn guard(State(s): State<Service>, req: Request, next: Next) -> Response {
    let h = req.headers();
    if !single_header(h, "host", |v| v == s.authority)
        || (h.contains_key(header::ORIGIN) && !single_header(h, "origin", |v| v == s.origin))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if h.contains_key("mcp-protocol-version")
        && !single_header(h, "mcp-protocol-version", |v| v == VERSION)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(_permit) = s.slots.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let mut res = next.run(req).await;
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}
fn single_header(h: &HeaderMap, k: &str, matches: impl FnOnce(&str) -> bool) -> bool {
    let values = h.get_all(k);
    let mut values = values.iter();
    values
        .next()
        .and_then(|v| v.to_str().ok())
        .is_some_and(matches)
        && values.next().is_none()
}
fn rejected_frame(status: StatusCode) -> Response {
    (status, Json(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Expected a JSON request"}}))).into_response()
}
async fn handle(State(s): State<Service>, headers: HeaderMap, request: Request) -> Response {
    if !headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|v| matches!(v.trim().split(';').next(), Some("application/json" | "*/*")))
    {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }
    // Determine the real envelope size even with chunked transfer. Retain
    // Axum's usual JSON MIME and syntax checks.
    let (parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_FRAME).await {
        Ok(bytes) => bytes,
        Err(_) => return rejected_frame(StatusCode::PAYLOAD_TOO_LARGE),
    };
    let size = bytes.len();
    let request = Request::from_parts(parts, axum::body::Body::from(bytes));
    let frame = match Json::<Value>::from_request(request, &s).await {
        Ok(Json(frame)) => frame,
        Err(err) => return rejected_frame(err.status()),
    };
    let limit = if frame["method"] == "tools/call" {
        frame["params"]["name"].as_str().and_then(|name| {
            api::config::large_frame_limit(name)
                .or_else(|| api::knowledge::large_frame_limit(name))
                .or_else(|| api::artifacts::large_frame_limit(name))
                .or_else(|| api::triage::large_frame_limit(name))
        })
    } else {
        None
    }
    .unwrap_or(32 * 1024);
    if size > limit {
        return rejected_frame(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if frame["jsonrpc"] != "2.0" || !frame.is_object() {
        return rpc_error(Value::Null, -32600, "Invalid JSON-RPC request");
    }
    let Some(id) = frame.get("id") else {
        // Notifications cannot trigger tool calls or mutate subscriptions.
        if frame["method"].is_string() {
            return StatusCode::ACCEPTED.into_response();
        }
        return rpc_error(Value::Null, -32600, "Invalid JSON-RPC request");
    };
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return rpc_error(Value::Null, -32600, "Invalid request ID");
    }
    let Some(method) = frame["method"].as_str() else {
        if frame.get("result").is_some() || frame.get("error").is_some() {
            return StatusCode::ACCEPTED.into_response();
        }
        return rpc_error(id.clone(), -32600, "Missing method");
    };
    let started = Instant::now();
    let params = match frame.get("params") {
        None => json!({}),
        Some(Value::Null) if matches!(method, "ping" | "tools/list" | "events/list") => json!({}),
        Some(value) => value.clone(),
    };
    if !params.is_object() {
        if method == "tools/call" {
            tool_activity("unknown", "rejected", started);
        }
        return rpc_error(id.clone(), -32602, "Invalid parameters");
    }
    let result = match method {
        "initialize" => {
            if !params["protocolVersion"].is_string()
                || !params["capabilities"].is_object()
                || !params["clientInfo"]["name"].is_string()
                || !params["clientInfo"]["version"].is_string()
            {
                return rpc_error(id.clone(), -32602, "Invalid initialization parameters");
            }
            json!({"protocolVersion":VERSION,"capabilities":{"tools":{},"events":{}},"serverInfo":{"name":"shunt-mcp","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => api::catalog(),
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                tool_activity("unknown", "rejected", started);
                return rpc_error(id.clone(), -32602, "Missing tool name");
            };
            if !matches!(
                name,
                "server_info"
                    | "list_projects"
                    | "show_project"
                    | "list_issues"
                    | "show_issue"
                    | "list_issue_comments"
                    | "list_comment_revisions"
                    | "append_issue_comment"
                    | "list_routed_issues"
                    | "list_routed_issue_actions"
                    | "take_routed_issue_action"
            ) && !api::config::recognized(name)
                && !api::runs::recognized(name)
                && !api::artifacts::recognized(name)
                && !api::knowledge::recognized(name)
                && !api::triage::recognized(name)
                && !api::relations::recognized(name)
                && !api::lifecycle::recognized(name)
            {
                tool_activity("unknown", "rejected", started);
                return rpc_error(id.clone(), -32602, "Unknown tool");
            }
            let mut args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            // Select the operation ID once. Never replace an explicitly invalid ID,
            // or accept the field on tools without a replayable write contract.
            let generated = if api::uses_request_id(name)
                && args.is_object()
                && args.get("request_id").is_none()
            {
                let id = uuid::Uuid::new_v4();
                args["request_id"] = json!(id);
                Some(id)
            } else {
                None
            };
            let outcome = if name == api::artifacts::content::TOOL {
                s.api.read_artifact_content(args).await
            } else {
                s.api.call(name, args).await.map(|details| (details, None))
            };
            tool_activity(name, if outcome.is_ok() { "ok" } else { "error" }, started);
            match outcome {
                Ok((details, embedded)) => {
                    let mut content = vec![json!({"type":"text","text":details.to_string()})];
                    content.extend(embedded);
                    json!({"content":content,"structuredContent":details,"isError":false})
                }
                Err(e) if let Some(id) = generated => json!({
                    "content":[{"type":"text","text":format!("{e} (request_id: {id})")}],
                    "structuredContent":{"request_id":id},"isError":true
                }),
                Err(e) => json!({"content":[{"type":"text","text":e.to_string()}],"isError":true}),
            }
        }
        "events/list" | "events/subscribe" | "events/unsubscribe" => {
            let mut params = params;
            params
                .as_object_mut()
                .expect("checked object")
                .remove("_meta");
            match s.events.rpc(method, params).await {
                Ok(v) => v,
                Err(e) => {
                    if e.is::<crate::events::Busy>() {
                        return rpc_error(
                            id.clone(),
                            -32000,
                            "Event service is busy; retry shortly",
                        );
                    }
                    if let Some(callback) = e.downcast_ref::<crate::events::CallbackError>() {
                        return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32015,"message":"Callback endpoint error","data":{"reason":callback.reason}}})).into_response();
                    }
                    return rpc_error(id.clone(), -32602, "Event request rejected");
                }
            }
        }
        _ => return rpc_error(id.clone(), -32601, "Method not found"),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}
fn tool_activity(name: &str, outcome: &'static str, started: Instant) {
    // Callers supply a catalog name or the fixed "unknown" label only.
    crate::activity(format_args!(
        "tool={} outcome={} duration_ms={}",
        name,
        outcome,
        started.elapsed().as_millis()
    ));
}
fn rpc_error(id: Value, code: i32, message: &str) -> Response {
    Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})).into_response()
}

#[cfg(test)]
mod tests;
