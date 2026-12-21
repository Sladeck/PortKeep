//! MCP server over stdio: five tools, plain-text results, no state of its own.
//!
//! Speaks both protocol eras:
//! - 2026-07-28: every request carries its version in `params._meta`; `server/discover`
//!   replaces the handshake.
//! - 2025-11-25 and earlier: an `initialize` handshake, then plain requests.

use crate::client::Client;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const MODERN: &str = "2026-07-28";
/// Handshake-era versions we answer `initialize` with. The tools used here are the same in all of them.
const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPS_KEY: &str = "io.modelcontextprotocol/clientCapabilities";

const INSTRUCTIONS: &str = "Controls the user's local dev servers. Use these tools instead of starting or killing dev servers in a shell.";

/// Default and maximum log lines per call, and characters per line.
const LOG_LINES: usize = 20;
const LOG_LINES_MAX: usize = 200;
const LOG_LINE_CHARS: usize = 300;

fn tools() -> Value {
    let name = json!({ "type": "string" });
    let named = |desc: &str| {
        json!({
            "description": desc,
            "inputSchema": { "type": "object", "properties": { "name": name }, "required": ["name"] }
        })
    };
    let mut start = named("Start a service or group and what it needs; returns once ready.");
    start["name"] = "start".into();
    let mut stop = named("Stop a service or group.");
    stop["name"] = "stop".into();
    let mut restart = named("Restart a service or group; returns once ready.");
    restart["name"] = "restart".into();
    json!([
        {
            "name": "status",
            "description": "State of all dev services, or of one service or group.",
            "inputSchema": { "type": "object", "properties": { "name": name } }
        },
        start,
        stop,
        restart,
        {
            "name": "logs",
            "description": "Recent log lines of a service, optionally filtered by regex.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": name, "lines": { "type": "integer" }, "grep": { "type": "string" } },
                "required": ["name"]
            }
        }
    ])
}

fn server_info() -> Value {
    json!({ "name": "portkeep", "version": env!("CARGO_PKG_VERSION") })
}

fn ok(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn err(id: &Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut e = json!({ "code": code, "message": message });
    if let Some(d) = data {
        e["data"] = d;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": e })
}

/// Add the fields 2026-07-28 requires on results.
fn modern_result(mut v: Value, ttl_ms: u64) -> Value {
    v["resultType"] = "complete".into();
    v["ttlMs"] = ttl_ms.into();
    v["cacheScope"] = "public".into();
    v
}

async fn call_tool(client: &Client, name: &str, args: &Value) -> Option<Result<String, String>> {
    let arg = |k: &str| args.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let need_name = || arg("name").ok_or_else(|| "missing argument: name".to_string());
    Some(match name {
        "status" => client.status(arg("name")).await,
        "start" | "stop" | "restart" => match need_name() {
            Ok(n) => client.action(name, n, LOG_LINE_CHARS).await,
            Err(e) => Err(e),
        },
        "logs" => match need_name() {
            Ok(n) => {
                let lines = args
                    .get("lines")
                    .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                    .map_or(LOG_LINES, |l| (l as usize).clamp(1, LOG_LINES_MAX));
                client.logs(n, lines, arg("grep"), LOG_LINE_CHARS).await
            }
            Err(e) => Err(e),
        },
        _ => return None,
    })
}

/// Handle one message. Returns the response, or `None` for a notification or a
/// response from the client (neither is ever answered).
pub async fn handle(client: &Client, msg: &Value) -> Option<Value> {
    if !msg.is_object() {
        return Some(err(&Value::Null, -32600, "Invalid Request", None));
    }
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        if msg.get("result").is_some() || msg.get("error").is_some() {
            return None;
        }
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        return Some(err(&id, -32600, "Invalid Request", None));
    };
    let id = match msg.get("id") {
        None => return None,
        Some(Value::Null) => return Some(err(&Value::Null, -32600, "Invalid Request: id must not be null", None)),
        Some(id) => id.clone(),
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let meta = params.get("_meta");
    let version = meta.and_then(|m| m.get(VERSION_KEY)).and_then(Value::as_str);
    let modern = version.is_some();
    if let Some(v) = version {
        if v != MODERN {
            return Some(err(
                &id,
                -32022,
                "Unsupported protocol version",
                Some(json!({ "supported": [MODERN], "requested": v })),
            ));
        }
        if meta.and_then(|m| m.get(CAPS_KEY)).is_none() {
            return Some(err(&id, -32602, &format!("Invalid params: _meta needs {CAPS_KEY}"), None));
        }
    }

    let response = match method {
        "server/discover" => ok(
            &id,
            json!({
                "resultType": "complete",
                "supportedVersions": [MODERN],
                "capabilities": { "tools": {} },
                "_meta": { "io.modelcontextprotocol/serverInfo": server_info() },
                "instructions": INSTRUCTIONS,
                "ttlMs": 3_600_000,
                "cacheScope": "public",
            }),
        ),
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let chosen = if LEGACY.contains(&asked) { asked } else { LEGACY[0] };
            ok(
                &id,
                json!({
                    "protocolVersion": chosen,
                    "capabilities": { "tools": {} },
                    "serverInfo": server_info(),
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => ok(&id, if modern { json!({ "resultType": "complete" }) } else { json!({}) }),
        "tools/list" => {
            let result = json!({ "tools": tools() });
            ok(&id, if modern { modern_result(result, 3_600_000) } else { result })
        }
        "tools/call" => {
            let tool = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call_tool(client, tool, &args).await {
                None => err(&id, -32602, &format!("Unknown tool: {tool}"), None),
                Some(outcome) => {
                    let (text, is_error) = match outcome {
                        Ok(t) => (t, false),
                        Err(t) => (t, true),
                    };
                    let mut result = json!({ "content": [{ "type": "text", "text": text }], "isError": is_error });
                    if modern {
                        result["resultType"] = "complete".into();
                    }
                    ok(&id, result)
                }
            }
        }
        _ => err(&id, -32601, &format!("Method not found: {method}"), None),
    };
    Some(response)
}

/// Run until stdin closes. Requests are handled concurrently, so a slow `start`
/// does not hold up a `status` sent meanwhile.
pub async fn serve(client: Client) {
    let client = Arc::new(client);
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            // serde_json never emits raw newlines, so one message is one line.
            let mut line = v.to_string();
            line.push('\n');
            if out.write_all(line.as_bytes()).await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tasks = tokio::task::JoinSet::new();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                let _ = tx.send(err(&Value::Null, -32700, "Parse error", None));
                continue;
            }
        };
        let (client, tx) = (client.clone(), tx.clone());
        tasks.spawn(async move {
            let reply = match msg {
                // A batch (2025-03-26 allows them): answer with an array of the responses.
                Value::Array(items) if !items.is_empty() => {
                    let mut out = Vec::new();
                    for m in &items {
                        out.extend(handle(&client, m).await);
                    }
                    (!out.is_empty()).then_some(Value::Array(out))
                }
                Value::Array(_) => Some(err(&Value::Null, -32600, "Invalid Request", None)),
                other => handle(&client, &other).await,
            };
            if let Some(resp) = reply {
                let _ = tx.send(resp);
            }
        });
    }
    // stdin closed: finish what is in flight, then flush.
    while tasks.join_next().await.is_some() {}
    drop(tx);
    let _ = writer.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Client {
        // Port 1 is never PortKeep: tool calls fail with the not-running message.
        Client { port: 1, agent: true }
    }

    fn meta() -> Value {
        json!({ VERSION_KEY: MODERN, "io.modelcontextprotocol/clientCapabilities": {} })
    }

    #[tokio::test]
    async fn legacy_handshake_echoes_supported_version() {
        let r = handle(&client(), &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})).await.unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        let r = handle(&client(), &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}})).await.unwrap();
        assert_eq!(r["result"]["protocolVersion"], LEGACY[0]);
    }

    #[tokio::test]
    async fn notifications_get_no_reply() {
        assert!(handle(&client(), &json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await.is_none());
    }

    #[tokio::test]
    async fn malformed_messages() {
        let c = client();
        assert_eq!(handle(&c, &json!(42)).await.unwrap()["error"]["code"], -32600);
        assert_eq!(handle(&c, &json!({"jsonrpc":"2.0","id":null,"method":"ping"})).await.unwrap()["error"]["code"], -32600);
        // A response from the client is never answered.
        assert!(handle(&c, &json!({"jsonrpc":"2.0","id":5,"result":{}})).await.is_none());
        // Modern requests must carry client capabilities.
        let r = handle(&c, &json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{VERSION_KEY:MODERN}}})).await.unwrap();
        assert_eq!(r["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn modern_discover_and_list() {
        let r = handle(&client(), &json!({"jsonrpc":"2.0","id":"d","method":"server/discover","params":{"_meta":meta()}})).await.unwrap();
        assert_eq!(r["result"]["supportedVersions"], json!([MODERN]));
        assert_eq!(r["result"]["resultType"], "complete");
        let r = handle(&client(), &json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":meta()}})).await.unwrap();
        let names: Vec<&str> = r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["status", "start", "stop", "restart", "logs"]);
        assert!(r["result"]["ttlMs"].is_number() && r["result"]["cacheScope"].is_string());
    }

    #[tokio::test]
    async fn unsupported_modern_version_is_rejected() {
        let r = handle(&client(), &json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":{VERSION_KEY:"2030-01-01"}}})).await.unwrap();
        assert_eq!(r["error"]["code"], -32022);
        assert_eq!(r["error"]["data"]["supported"], json!([MODERN]));
    }

    #[tokio::test]
    async fn tool_errors_are_results_and_unknown_tools_are_protocol_errors() {
        let r = handle(&client(), &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"status","arguments":{}}})).await.unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("not running"));
        let r = handle(&client(), &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"start","arguments":{}}})).await.unwrap();
        assert_eq!(r["result"]["content"][0]["text"], "missing argument: name");
        let r = handle(&client(), &json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"exec","arguments":{}}})).await.unwrap();
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn tool_descriptions_stay_short() {
        for t in tools().as_array().unwrap() {
            let d = t["description"].as_str().unwrap();
            assert!(d.len() <= 70 && d.ends_with('.'), "{d}");
        }
    }
}
