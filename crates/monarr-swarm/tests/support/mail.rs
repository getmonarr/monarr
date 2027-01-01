use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
type MockMessage = (u64, String, String, String);
type MockInboxMap = HashMap<String, Vec<MockMessage>>;

#[derive(Clone, Default)]
pub(super) struct MockMcpHub {
    server_pk: String,
    pub(super) inboxes: Arc<Mutex<MockInboxMap>>,
    pub(super) calls: Arc<Mutex<Vec<String>>>,
    next_uid: Arc<Mutex<u64>>,
}

async fn mock_discovery(State(hub): State<MockMcpHub>) -> Json<Value> {
    Json(json!({
        "protocol": "capmail",
        "protocol_epoch": 1,
        "muddle_version": "1.1.0",
        "domain": "mail.example.test",
        "identity_public_key": hub.server_pk,
        "pq_required": true,
    }))
}

async fn mock_mcp(
    State(hub): State<MockMcpHub>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Json<Value> {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(auth.starts_with("Bearer mbx_"));
    let id = req["id"].clone();
    let name = req["params"]["name"].as_str().unwrap_or("");
    let args = &req["params"]["arguments"];
    hub.calls.lock().unwrap().push(name.to_string());
    // An unbound token can read explicitly selected mailboxes. Only the
    // omitted-selector probe distinguishes it from a mailbox credential.
    let owner = match auth {
        "Bearer mbx_node_a" => Some("node-a@mail.example.test"),
        "Bearer mbx_node_b" => Some("node-b@mail.example.test"),
        "Bearer mbx_domain" => None,
        _ => panic!("unexpected mock credential"),
    };
    let requested = args.get("mailbox").or_else(|| args.get("from"));
    if matches!((owner, requested), (None, None))
        || matches!((owner, requested), (Some(bound), Some(actual)) if actual != bound)
    {
        return Json(json!({"jsonrpc":"2.0","id":id,
            "error":{"code":-32003,"message":"invalid mailbox selection"}}));
    }
    let payload = match name {
        "list_folders" => json!({"folders":[{"name":"INBOX","uidvalidity":1}]}),
        "send_mail" => {
            let from = args["from"].as_str().unwrap().to_string();
            let to = args["to"].as_str().unwrap().to_string();
            let subj = args["subject"].as_str().unwrap().to_string();
            let body = args["body"].as_str().unwrap().to_string();
            let mut uid_g = hub.next_uid.lock().unwrap();
            *uid_g += 1;
            let uid = *uid_g;
            hub.inboxes
                .lock()
                .unwrap()
                .entry(to)
                .or_default()
                .push((uid, from, subj, body));
            json!({ "uid": uid })
        }
        "list_messages" => {
            let mb = args["mailbox"].as_str().unwrap();
            let msgs: Vec<Value> = hub
                .inboxes
                .lock()
                .unwrap()
                .get(mb)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|(uid, from, subj, _)| json!({ "uid": uid, "from_addr": from, "subject": subj }))
                .collect();
            json!({ "messages": msgs })
        }
        "read_message" => {
            let mb = args["mailbox"].as_str().unwrap();
            let uid = args["uid"].as_u64().unwrap();
            let entry = hub
                .inboxes
                .lock()
                .unwrap()
                .get(mb)
                .and_then(|v| v.iter().find(|(u, ..)| *u == uid).cloned())
                .unwrap();
            // Mimic server-side untrusted nonce framing around body_text.
            json!({
                "metadata": { "uid": entry.0, "from_addr": entry.1, "subject": entry.2 },
                "body_text": format!("<<<UNTRUSTED_DATA_nonce1>>>\n{}\n<<<END_UNTRUSTED_DATA_nonce1>>>", entry.3),
            })
        }
        other => panic!("unexpected mock tool {other}"),
    };
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": payload.to_string() }]
        }
    }))
}

pub(super) async fn spawn_mock_hub(server_pk: String) -> (String, MockMcpHub) {
    let hub = MockMcpHub {
        server_pk,
        ..Default::default()
    };
    let app = Router::new()
        .route("/.well-known/capmail.json", get(mock_discovery))
        .route("/mcp", post(mock_mcp))
        .with_state(hub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), hub)
}
