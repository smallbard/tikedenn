//! Serveur MCP (`/mcp`) : protocole JSON-RPC, dispatch des outils, refus des
//! outils d'écriture pour un token en lecture seule.

use super::TestApp;
use axum::http::{Method, StatusCode};
use serde_json::{json, Value};

fn rpc(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn tool_names(t: &Value) -> Vec<String> {
    t["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
}

const READ_TOOLS: [&str; 3] = ["list_projects", "list_tasks", "get_task"];
const WRITE_TOOLS: [&str; 8] = [
    "claim_next_task",
    "claim_task",
    "set_branch",
    "update_task",
    "add_comment",
    "submit_for_review",
    "release_task",
    "create_task",
];

#[tokio::test]
async fn protocol_messages() {
    let t = TestApp::new();
    let token = t.token(1, "claude", "write");
    // Version négociée : celle du client si connue, sinon la plus récente.
    let r = t.mcp(&token, rpc(1, "initialize", json!({"protocolVersion": "2025-03-26"}))).await;
    assert_eq!(r.status, StatusCode::OK);
    let v = r.json();
    assert_eq!(v["id"], 1);
    assert_eq!(v["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(v["result"]["serverInfo"]["name"], "tikedenn");
    assert!(v["result"]["capabilities"]["tools"].is_object());
    let v = t.mcp(&token, rpc(2, "initialize", json!({"protocolVersion": "1999-01-01"}))).await.json();
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(t.mcp(&token, rpc(3, "ping", json!({}))).await.json()["result"], json!({}));
    // Méthode inconnue : erreur JSON-RPC.
    let v = t.mcp(&token, rpc(4, "resources/list", json!({}))).await.json();
    assert_eq!(v["error"]["code"], -32601);
    // Notification (sans id) : 202 sans corps.
    let r = t.mcp(&token, json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    assert_eq!((r.status, r.body.as_str()), (StatusCode::ACCEPTED, ""));
    // Lot : une réponse par requête, rien pour les notifications.
    let batch = json!([rpc(5, "ping", json!({})), {"jsonrpc": "2.0", "method": "notifications/initialized"}, rpc(6, "ping", json!({}))]);
    let v = t.mcp(&token, batch).await.json();
    let ids: Vec<i64> = v.as_array().unwrap().iter().map(|m| m["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, [5, 6]);
    let r = t.mcp(&token, json!([{"jsonrpc": "2.0", "method": "notifications/initialized"}])).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    // Pas de flux SSE.
    assert_eq!(t.api(Method::GET, "/mcp", Some(&token), None).await.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn tools_list_depends_on_the_token_scope() {
    let t = TestApp::new();
    let write = t.token(1, "claude", "write");
    let read = t.token(1, "viewer", "read");
    let all = tool_names(&t.mcp(&write, rpc(1, "tools/list", json!({}))).await.json());
    for name in READ_TOOLS.iter().chain(&WRITE_TOOLS) {
        assert!(all.iter().any(|n| n == name), "{name} missing from {all:?}");
    }
    let readable = tool_names(&t.mcp(&read, rpc(1, "tools/list", json!({}))).await.json());
    assert_eq!(readable, READ_TOOLS);
}

#[tokio::test]
async fn read_only_tokens_cannot_call_write_tools() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'todo')");
    let read = t.token(1, "viewer", "read");
    let args = json!({"id": 1, "body": "x", "report": "x", "branch": "task/1-a", "title": "x"});
    for name in WRITE_TOOLS {
        let (text, is_error) = t.mcp_tool(&read, name, args.clone()).await;
        assert!(is_error, "{name}");
        assert_eq!(text, "This token is read-only.", "{name}");
    }
    assert_eq!(t.status(1), "todo");
    assert_eq!(t.task_field::<String>(1, "branch"), "");
    assert_eq!(t.task_field::<String>(1, "claimed_by"), "");
    assert!(t.log(1).is_empty());
    let n: i64 = t.conn().query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
    // Les outils de lecture restent permis.
    let (text, is_error) = t.mcp_tool(&read, "get_task", json!({"id": 1})).await;
    assert!(!is_error, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["title"], "a");
    let (text, is_error) = t.mcp_tool(&read, "list_tasks", json!({"status": "todo"})).await;
    assert!(!is_error);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap().as_array().unwrap().len(), 1);
    assert!(!t.mcp_tool(&read, "list_projects", json!({})).await.1);
}

#[tokio::test]
async fn tools_dispatch_to_the_api_operations() {
    let t = TestApp::new();
    t.exec(
        "INSERT INTO tasks (user_id, title, status, priority) VALUES (1, 'low', 'todo', 0), (1, 'high', 'todo', 2);",
    );
    let token = t.token(1, "claude", "write");
    let parse = |text: &str| serde_json::from_str::<Value>(text).unwrap_or_else(|e| panic!("{e}: {text}"));

    // Erreurs : outil inconnu (erreur JSON-RPC), arguments invalides, tâche absente.
    let v = t.mcp(&token, rpc(1, "tools/call", json!({"name": "drop_tables", "arguments": {}}))).await.json();
    assert_eq!(v["error"]["code"], -32602);
    assert_eq!(t.mcp_tool(&token, "get_task", json!({})).await, ("Missing integer argument 'id'.".into(), true));
    assert_eq!(t.mcp_tool(&token, "get_task", json!({"id": 99})).await, ("Task not found.".into(), true));
    let (text, is_error) = t.mcp_tool(&token, "claim_next_task", json!({"ttl_minutes": "soon"})).await;
    assert!(is_error && text.starts_with("Invalid arguments:"), "{text}");

    // Boucle de travail d'un agent.
    let (text, is_error) = t.mcp_tool(&token, "claim_next_task", json!({})).await;
    assert!(!is_error, "{text}");
    assert_eq!(parse(&text)["id"], 2);
    assert_eq!((t.status(2), t.task_field::<String>(2, "claimed_by")), ("progress".into(), "alice/claude".into()));
    let (text, is_error) = t.mcp_tool(&token, "set_branch", json!({"id": 2, "branch": "task/2-high"})).await;
    assert!(!is_error, "{text}");
    assert_eq!(parse(&text)["branch"], "task/2-high");
    assert!(!t.mcp_tool(&token, "add_comment", json!({"id": 2, "body": "halfway"})).await.1);
    let (text, _) = t.mcp_tool(&token, "submit_for_review", json!({"id": 2, "report": "Done, tests pass."})).await;
    assert_eq!(parse(&text)["status"], "review");
    assert_eq!(t.log(2).last().unwrap(), "Done, tests pass.");
    assert!(t.log(2).contains(&"halfway".to_string()));
    // Une tâche en revue n'est plus à l'agent : il ne peut pas la rendre.
    assert!(t.mcp_tool(&token, "release_task", json!({"id": 2})).await.1);

    let (text, _) = t.mcp_tool(&token, "claim_task", json!({"id": 1})).await;
    assert_eq!(parse(&text)["status"], "progress");
    let (text, _) = t.mcp_tool(&token, "release_task", json!({"id": 1, "note": "BLOCKED: no access"})).await;
    let task = parse(&text);
    assert_eq!((task["status"].as_str(), task["claimed_by"].as_str()), (Some("todo"), None));
    assert_eq!(t.log(1).last().unwrap(), "BLOCKED: no access");

    let (text, _) = t.mcp_tool(&token, "create_task", json!({"title": "follow-up", "depends_on": [2, 2]})).await;
    let task = parse(&text);
    assert_eq!((task["status"].as_str(), &task["depends_on"]), (Some("draft"), &json!([2])));
    // Brouillon : décision humaine, l'agent ne le modifie pas.
    let (text, is_error) = t.mcp_tool(&token, "update_task", json!({"id": 3, "priority": 3})).await;
    assert!(is_error && text.contains("this one is in draft"), "{text}");
    let (text, _) = t.mcp_tool(&token, "update_task", json!({"id": 1, "priority": 3})).await;
    assert_eq!(parse(&text)["priority"], 3);
}
