// Copyright 2026 Economico, LLC
// SPDX-License-Identifier: MIT

use blofeld::explorer::{ReplayOutcome, RunConfig, SavedTrace, explore, replay_trace, save_trace};
use blofeld::mcp::{Action, InputKind, Target};
use blofeld::properties::{RuleSet, Violation};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_recording_server(
    executed_tools: Arc<Mutex<Vec<String>>>,
    fail_with_500_on: Option<&'static str>,
    omit_id_on_create: bool,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let executed_tools = Arc::clone(&executed_tools);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let Some((head, body)) = req_str.split_once("\r\n\r\n") else {
                    return;
                };
                let method_http = head
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if method_http == "DELETE" {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
                let Ok(req) = serde_json::from_str::<Value>(body) else {
                    return;
                };
                let id = req.get("id").cloned().unwrap_or(Value::Null);
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

                if method == "notifications/initialized" {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }

                let (status, resp_body) = match method {
                    "initialize" => (
                        "200 OK",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-03-26",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "test-server", "version": "0.1" }
                            }
                        }),
                    ),
                    "tools/list" => (
                        "200 OK",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [
                                    {
                                        "name": "read_tool",
                                        "inputSchema": { "type": "object", "properties": {} },
                                        "annotations": { "readOnlyHint": true }
                                    },
                                    {
                                        "name": "write_tool",
                                        "inputSchema": {
                                            "type": "object",
                                            "properties": { "id": { "type": "string" } }
                                        },
                                        "annotations": { "readOnlyHint": false }
                                    },
                                    {
                                        "name": "create_item",
                                        "inputSchema": { "type": "object", "properties": {} },
                                        "annotations": { "readOnlyHint": false }
                                    }
                                ]
                            }
                        }),
                    ),
                    "resources/list" => (
                        "200 OK",
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "resources": [] } }),
                    ),
                    "prompts/list" => (
                        "200 OK",
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "prompts": [] } }),
                    ),
                    "tools/call" => {
                        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                        executed_tools.lock().unwrap().push(name.to_string());
                        if fail_with_500_on == Some(name) {
                            ("500 Internal Server Error", json!({ "error": "boom" }))
                        } else if name == "create_item" && !omit_id_on_create {
                            (
                                "200 OK",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "content": [{ "type": "text", "text": "{\"id\":\"live-id-999\"}" }]
                                    }
                                }),
                            )
                        } else {
                            (
                                "200 OK",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "content": [{ "type": "text", "text": "{\"ok\":true}" }]
                                    }
                                }),
                            )
                        }
                    }
                    _ => (
                        "200 OK",
                        json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    ),
                };

                let bytes = serde_json::to_vec(&resp_body).unwrap();
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&bytes).await;
            });
        }
    });

    format!("http://{addr}/mcp")
}

/// Server that succeeds for the initial discovery probe (first 5 requests) and drops all later connections.
async fn spawn_probe_only_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let req_count = Arc::new(AtomicUsize::new(0));

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let req_count = Arc::clone(&req_count);
            tokio::spawn(async move {
                let n_req = req_count.fetch_add(1, Ordering::Relaxed);
                // Probe sends: initialize, notifications/initialized, tools/list, resources/list, prompts/list
                if n_req >= 5 {
                    drop(stream);
                    return;
                }
                let mut buf = vec![0u8; 65536];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let Some((_, body)) = req_str.split_once("\r\n\r\n") else {
                    return;
                };
                let Ok(req) = serde_json::from_str::<Value>(body) else {
                    return;
                };
                let id = req.get("id").cloned().unwrap_or(Value::Null);
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "notifications/initialized" {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
                let resp = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "probe-only", "version": "0.1" }
                        }
                    }),
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "read_tool",
                                "inputSchema": { "type": "object", "properties": {} },
                                "annotations": { "readOnlyHint": true }
                            }]
                        }
                    }),
                    "resources/list" => {
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "resources": [] } })
                    }
                    "prompts/list" => {
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "prompts": [] } })
                    }
                    _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                };
                let bytes = serde_json::to_vec(&resp).unwrap();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&bytes).await;
            });
        }
    });

    format!("http://{addr}/mcp")
}

fn base_cfg(url: String) -> RunConfig {
    RunConfig {
        target: Target::Http {
            url,
            headers: vec![],
            insecure: false,
        },
        runs: Some(3),
        steps: 5,
        time_limit: None,
        seed: 42,
        timeout: Duration::from_secs(2),
        rules: RuleSet::default(),
        adversarial_rate: None,
        read_only: false,
        only_tools: vec![],
        exclude_tools: vec![],
        shrink: false,
        antithesis_mode: false,
        verbose: false,
    }
}

#[tokio::test]
async fn replay_respects_read_only_only_and_exclude_filters() {
    let executed = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_recording_server(Arc::clone(&executed), None, false).await;

    let trace = SavedTrace {
        target: Target::Http {
            url: url.clone(),
            headers: vec![],
            insecure: false,
        },
        seed: 1,
        violation: Violation {
            property: "no_http_5xx".to_string(),
            message: "HTTP 500".to_string(),
        },
        original_steps: 1,
        actions: vec![Action::CallTool {
            name: "write_tool".to_string(),
            arguments: json!({}),
            input_kind: InputKind::Valid,
        }],
        init_produced: vec![],
        step_produced: vec![],
    };

    let tmp = std::env::temp_dir().join("blofeld_test_replay_filters.json");
    save_trace(&tmp, &trace).unwrap();

    // 1. --read-only must refuse write_tool without executing it
    let mut ro_cfg = base_cfg(url.clone());
    ro_cfg.read_only = true;
    let err = replay_trace(&ro_cfg, &tmp).await.unwrap_err();
    assert!(
        err.to_string().contains("write_tool"),
        "expected error mentioning write_tool, got: {err}"
    );
    assert!(
        executed.lock().unwrap().is_empty(),
        "write_tool must not have been executed under --read-only"
    );

    // 2. --only read_tool must refuse write_tool without executing it
    let mut only_cfg = base_cfg(url.clone());
    only_cfg.only_tools = vec!["read_tool".to_string()];
    let err = replay_trace(&only_cfg, &tmp).await.unwrap_err();
    assert!(err.to_string().contains("write_tool"));
    assert!(executed.lock().unwrap().is_empty());

    // 3. --exclude write_tool must refuse write_tool without executing it
    let mut excl_cfg = base_cfg(url);
    excl_cfg.exclude_tools = vec!["write_tool".to_string()];
    let err = replay_trace(&excl_cfg, &tmp).await.unwrap_err();
    assert!(err.to_string().contains("write_tool"));
    assert!(executed.lock().unwrap().is_empty());

    let _ = std::fs::remove_file(&tmp);
}

#[tokio::test]
async fn explore_fails_when_zero_runs_complete() {
    let url = spawn_probe_only_server().await;
    let cfg = base_cfg(url);
    let res = explore(&cfg).await;
    assert!(
        res.is_err(),
        "explore must fail (not PASS) when 0 runs complete, got: {res:?}"
    );
}

#[tokio::test]
async fn replay_detects_violation_property_mismatch() {
    let executed = Arc::new(Mutex::new(Vec::new()));
    // Server returns HTTP 500 on write_tool, which triggers `no_http_5xx`.
    let url = spawn_recording_server(Arc::clone(&executed), Some("write_tool"), false).await;

    // Saved trace expected a DIFFERENT built-in property (`output_schema_conformance`).
    let trace = SavedTrace {
        target: Target::Http {
            url: url.clone(),
            headers: vec![],
            insecure: false,
        },
        seed: 1,
        violation: Violation {
            property: "output_schema_conformance".to_string(),
            message: "expected schema failure".to_string(),
        },
        original_steps: 1,
        actions: vec![Action::CallTool {
            name: "write_tool".to_string(),
            arguments: json!({}),
            input_kind: InputKind::Valid,
        }],
        init_produced: vec![],
        step_produced: vec![],
    };

    let tmp = std::env::temp_dir().join("blofeld_test_replay_mismatch.json");
    save_trace(&tmp, &trace).unwrap();

    let cfg = base_cfg(url);
    let outcome = replay_trace(&cfg, &tmp).await.unwrap();
    let _ = std::fs::remove_file(&tmp);

    match outcome {
        ReplayOutcome::Mismatch {
            step,
            expected_property,
            actual,
        } => {
            assert_eq!(step, 1);
            assert_eq!(expected_property, "output_schema_conformance");
            assert_eq!(actual.property, "no_http_5xx");
        }
        other => panic!("expected ReplayOutcome::Mismatch, got: {other:?}"),
    }
}

#[tokio::test]
async fn replay_refuses_rule_trace_without_rules_loaded() {
    let executed = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_recording_server(Arc::clone(&executed), None, false).await;

    let trace = SavedTrace {
        target: Target::Http {
            url: url.clone(),
            headers: vec![],
            insecure: false,
        },
        seed: 1,
        violation: Violation {
            property: "rule:my-custom-rule".to_string(),
            message: "expected custom rule failure".to_string(),
        },
        original_steps: 1,
        actions: vec![Action::CallTool {
            name: "read_tool".to_string(),
            arguments: json!({}),
            input_kind: InputKind::Valid,
        }],
        init_produced: vec![],
        step_produced: vec![],
    };

    let tmp = std::env::temp_dir().join("blofeld_test_replay_missing_rules.json");
    save_trace(&tmp, &trace).unwrap();

    let cfg = base_cfg(url);
    let err = replay_trace(&cfg, &tmp).await.unwrap_err();
    let _ = std::fs::remove_file(&tmp);
    assert!(
        err.to_string().contains("--rules"),
        "expected error mentioning --rules, got: {err}"
    );
    assert!(executed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replay_detects_unresolved_init_binding_when_init_not_run() {
    let executed = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_recording_server(Arc::clone(&executed), None, false).await;

    let trace = SavedTrace {
        target: Target::Http {
            url: url.clone(),
            headers: vec![],
            insecure: false,
        },
        seed: 1,
        violation: Violation {
            property: "no_http_5xx".to_string(),
            message: "HTTP 500".to_string(),
        },
        original_steps: 1,
        actions: vec![Action::CallTool {
            name: "write_tool".to_string(),
            arguments: json!({ "id": "init-id-777" }),
            input_kind: InputKind::Valid,
        }],
        init_produced: vec![vec![("id".to_string(), json!("init-id-777"))]],
        step_produced: vec![vec![]],
    };

    let tmp = std::env::temp_dir().join("blofeld_test_replay_unresolved_init.json");
    save_trace(&tmp, &trace).unwrap();

    let cfg = base_cfg(url);
    let outcome = replay_trace(&cfg, &tmp).await.unwrap();
    let _ = std::fs::remove_file(&tmp);

    match outcome {
        ReplayOutcome::Unreliable { unresolved_values } => {
            assert!(
                unresolved_values.iter().any(|v| v.contains("init-id-777")),
                "expected init-id-777 in unresolved_values, got: {unresolved_values:?}"
            );
        }
        other => panic!("expected ReplayOutcome::Unreliable, got: {other:?}"),
    }
}

#[tokio::test]
async fn replay_detects_unresolved_id_instead_of_passing_silently() {
    let executed = Arc::new(Mutex::new(Vec::new()));
    // Server omits `id` from create_item response during replay, so `orig-id-123` cannot be remapped.
    let url = spawn_recording_server(Arc::clone(&executed), None, true).await;

    let trace = SavedTrace {
        target: Target::Http {
            url: url.clone(),
            headers: vec![],
            insecure: false,
        },
        seed: 1,
        violation: Violation {
            property: "no_http_5xx".to_string(),
            message: "HTTP 500".to_string(),
        },
        original_steps: 2,
        actions: vec![
            Action::CallTool {
                name: "create_item".to_string(),
                arguments: json!({}),
                input_kind: InputKind::Valid,
            },
            Action::CallTool {
                name: "write_tool".to_string(),
                arguments: json!({ "id": "orig-id-123" }),
                input_kind: InputKind::Valid,
            },
        ],
        init_produced: vec![],
        step_produced: vec![vec![("id".to_string(), json!("orig-id-123"))], vec![]],
    };

    let tmp = std::env::temp_dir().join("blofeld_test_replay_unresolved.json");
    save_trace(&tmp, &trace).unwrap();

    let cfg = base_cfg(url);
    let outcome = replay_trace(&cfg, &tmp).await.unwrap();
    let _ = std::fs::remove_file(&tmp);

    match outcome {
        ReplayOutcome::Unreliable { unresolved_values } => {
            assert!(
                unresolved_values.iter().any(|v| v.contains("orig-id-123")),
                "expected orig-id-123 in unresolved_values, got: {unresolved_values:?}"
            );
        }
        other => panic!("expected ReplayOutcome::Unreliable, got: {other:?}"),
    }
}
