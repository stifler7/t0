use crate::bridge::DaemonBridge;
use crate::security::validate_safe_id;
use serde_json::{Map, Value, json};
use t0_core::AccessMode;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_CAPABILITY_DENIED: i64 = -32001;

const CAPABILITY_DENIED_MSG: &str =
    "capability_denied: read_only MCP session cannot invoke mutating tool";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolKind {
    ReadOnly,
    Mutating,
}

fn classify_tool(name: &str) -> Option<ToolKind> {
    match name {
        "t0_list_panes" | "t0_orch_status" | "t0_orch_diff" | "t0_worker_read" => {
            Some(ToolKind::ReadOnly)
        }
        "t0_orch_task_create"
        | "t0_orch_spawn"
        | "t0_orch_ask"
        | "t0_orch_reply"
        | "t0_orch_done"
        | "t0_gate_resolve"
        | "t0_bot_run" => Some(ToolKind::Mutating),
        _ => None,
    }
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn tool_text_result(val: &Value) -> Value {
    let text = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{
            "type": "text",
            "text": text,
        }]
    })
}

fn tool_error_result(err: impl Into<String>) -> Value {
    json!({
        "isError": true,
        "content": [{
            "type": "text",
            "text": err.into(),
        }]
    })
}

fn tools_catalog() -> Value {
    json!({
        "tools": [
            {
                "name": "t0_list_panes",
                "description": "List terminal panes and live agent states managed by t0.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_orch_status",
                "description": "Read full SQLite WAL orchestration snapshot (runs, tasks, dispatches, messages, gates).",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_orch_diff",
                "description": "Inspect git status, bounded worktree diff, and review comments for a worker dispatch.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "dispatch_id": { "type": "string", "description": "Dispatch identifier" }
                    },
                    "required": ["dispatch_id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_worker_read",
                "description": "Read recent terminal output lines from an active worker dispatch pane.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "dispatch_id": { "type": "string", "description": "Dispatch identifier" },
                        "lines": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Trailing line count" }
                    },
                    "required": ["dispatch_id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_orch_task_create",
                "description": "Create a DAG task inside an orchestration run.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "run_id": { "type": "string" },
                        "name": { "type": "string" },
                        "spec": { "type": "string" },
                        "deps": { "type": "array", "items": { "type": "string" } },
                        "parent_task_id": { "type": "string" }
                    },
                    "required": ["id", "run_id", "name", "spec"],
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_orch_spawn",
                "description": "Lease a task and spawn an agent worker into a pane (optionally in a git worktree).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "profile": { "type": "string" },
                        "repo": { "type": "string" },
                        "worktree": { "type": "boolean" }
                    },
                    "required": ["task_id", "profile"],
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_orch_ask",
                "description": "Post an A2A ask message to an orchestration run.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "run_id": { "type": "string" },
                        "task_id": { "type": "string" },
                        "question": { "type": "string" },
                        "options": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["run_id", "question"],
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_orch_reply",
                "description": "Atomically consume and reply to an A2A ask message.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "run_id": { "type": "string" },
                        "task_id": { "type": "string" },
                        "reply_to": { "type": "integer", "minimum": 1 },
                        "body": { "type": "string" }
                    },
                    "required": ["run_id", "reply_to", "body"],
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_orch_done",
                "description": "Atomically settle a task dispatch as completed or failed and promote unblocked dependents.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "dispatch_id": { "type": "string" },
                        "ok": { "type": "boolean" },
                        "summary": { "type": "string" }
                    },
                    "required": ["task_id", "dispatch_id", "summary"],
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_gate_resolve",
                "description": "Resolve an orchestration decision gate (first-resolution-wins).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "gate_id": { "type": "string" },
                        "resolution": { "type": "string" }
                    },
                    "required": ["gate_id", "resolution"],
                    "additionalProperties": false
                }
            },
            {
                "name": "t0_bot_run",
                "description": "Trigger a configured SOUL.md/MEMORY.md bot persona.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" }
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }
            }
        ]
    })
}

fn required_str(args: &Map<String, Value>, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("missing or empty string argument '{key}'"))
}

fn required_safe_id(args: &Map<String, Value>, key: &str) -> Result<String, String> {
    let val = required_str(args, key)?;
    validate_safe_id(&val).map_err(|e| format!("invalid '{key}': {e}"))?;
    Ok(val)
}

fn optional_safe_id(args: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("argument '{key}' must be a non-empty string"))?;
            validate_safe_id(s).map_err(|e| format!("invalid '{key}': {e}"))?;
            Ok(Some(s.to_string()))
        }
    }
}

fn optional_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("argument '{key}' must be a non-empty string"))?;
            Ok(Some(s.to_string()))
        }
    }
}

fn optional_string_vec(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("all elements of '{key}' must be non-empty strings"))?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("argument '{key}' must be an array of strings")),
    }
}

fn dispatch_tool(
    bridge: &dyn DaemonBridge,
    scope: AccessMode,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, (i64, String)> {
    let invalid = |msg: String| (ERR_INVALID_PARAMS, msg);

    let outcome = match name {
        "t0_list_panes" => bridge.list_panes().map(|panes| json!({ "panes": panes })),
        "t0_orch_status" => bridge.get_orch(),
        "t0_orch_diff" => {
            let dispatch_id = required_safe_id(args, "dispatch_id").map_err(invalid)?;
            bridge.get_orch_diff(&dispatch_id)
        }
        "t0_worker_read" => {
            let dispatch_id = required_safe_id(args, "dispatch_id").map_err(invalid)?;
            let lines = match args.get("lines") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let n = v
                        .as_i64()
                        .ok_or_else(|| invalid("'lines' must be an integer".into()))?;
                    Some(n.clamp(1, 5000) as i32)
                }
            };
            bridge
                .worker_read(&dispatch_id, lines)
                .map(|text| json!({ "dispatch_id": dispatch_id, "text": text }))
        }
        "t0_orch_task_create" => {
            let id = required_safe_id(args, "id").map_err(invalid)?;
            let run_id = required_safe_id(args, "run_id").map_err(invalid)?;
            let task_name = required_str(args, "name").map_err(invalid)?;
            let spec = required_str(args, "spec").map_err(invalid)?;
            let deps = optional_string_vec(args, "deps")
                .map_err(invalid)?
                .unwrap_or_default();
            for dep in &deps {
                validate_safe_id(dep).map_err(|e| invalid(format!("invalid dep '{dep}': {e}")))?;
            }
            let parent_task_id = optional_safe_id(args, "parent_task_id").map_err(invalid)?;
            bridge.create_orch_task(
                &id,
                &run_id,
                &task_name,
                &spec,
                &deps,
                parent_task_id.as_deref(),
            )
        }
        "t0_orch_spawn" => {
            let task_id = required_safe_id(args, "task_id").map_err(invalid)?;
            let profile = required_safe_id(args, "profile").map_err(invalid)?;
            let repo = optional_str(args, "repo").map_err(invalid)?;
            let worktree = match args.get("worktree") {
                None | Some(Value::Null) => false,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| invalid("'worktree' must be a boolean".into()))?,
            };
            bridge.spawn_orch_worker_capped(
                &task_id,
                &profile,
                repo.as_deref(),
                worktree,
                None,
                None,
                None,
                scope,
            )
        }
        "t0_orch_ask" => {
            let run_id = required_safe_id(args, "run_id").map_err(invalid)?;
            let task_id = optional_safe_id(args, "task_id").map_err(invalid)?;
            let question = required_str(args, "question").map_err(invalid)?;
            let options = optional_string_vec(args, "options").map_err(invalid)?;
            bridge.post_orch_ask(&run_id, task_id.as_deref(), &question, options.as_deref())
        }
        "t0_orch_reply" => {
            let run_id = required_safe_id(args, "run_id").map_err(invalid)?;
            let task_id = optional_safe_id(args, "task_id").map_err(invalid)?;
            let reply_to = args
                .get("reply_to")
                .and_then(Value::as_i64)
                .filter(|n| *n > 0)
                .ok_or_else(|| invalid("'reply_to' must be a positive integer".into()))?;
            let body = required_str(args, "body").map_err(invalid)?;
            bridge.reply_orch(&run_id, task_id.as_deref(), reply_to, &body)
        }
        "t0_orch_done" => {
            let task_id = required_safe_id(args, "task_id").map_err(invalid)?;
            let dispatch_id = required_safe_id(args, "dispatch_id").map_err(invalid)?;
            let ok = match args.get("ok") {
                None | Some(Value::Null) => true,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| invalid("'ok' must be a boolean".into()))?,
            };
            let summary = required_str(args, "summary").map_err(invalid)?;
            bridge.settle_orch_done(&task_id, &dispatch_id, ok, &summary)
        }
        "t0_gate_resolve" => {
            let gate_id = required_safe_id(args, "gate_id").map_err(invalid)?;
            let resolution = required_str(args, "resolution").map_err(invalid)?;
            bridge.resolve_gate(&gate_id, &resolution)
        }
        "t0_bot_run" => {
            let bot_name = required_safe_id(args, "name").map_err(invalid)?;
            if bot_name.contains('.') || bot_name.contains(':') || bot_name.starts_with('%') {
                return Err(invalid(format!("invalid bot name '{bot_name}'")));
            }
            bridge.trigger_bot_capped(&bot_name, scope)
        }
        _ => return Err((ERR_INVALID_PARAMS, format!("unknown tool '{name}'"))),
    };

    match outcome {
        Ok(val) => Ok(tool_text_result(&val)),
        Err(err) => Ok(tool_error_result(err.to_string())),
    }
}

/// Processes a single MCP JSON-RPC 2.0 request against `bridge` under `scope`.
/// Returns `None` for JSON-RPC notifications (requests without `id`, or `notifications/*`).
pub fn handle_mcp_jsonrpc(
    bridge: &dyn DaemonBridge,
    scope: AccessMode,
    req: Value,
) -> Option<Value> {
    let obj = match req.as_object() {
        Some(o) => o,
        None => {
            return Some(rpc_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "JSON-RPC request must be an object",
            ));
        }
    };

    let id = match obj.get("id") {
        None => None,
        Some(v @ (Value::String(_) | Value::Number(_) | Value::Null)) => Some(v.clone()),
        Some(_) => {
            return Some(rpc_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "JSON-RPC 'id' must be a string, number, or null",
            ));
        }
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            ERR_INVALID_REQUEST,
            "JSON-RPC request must specify \"jsonrpc\": \"2.0\"",
        ));
    }

    let method = match obj.get("method").and_then(Value::as_str) {
        Some(m) if !m.is_empty() => m,
        _ => {
            return Some(rpc_error(
                id.unwrap_or(Value::Null),
                ERR_INVALID_REQUEST,
                "JSON-RPC request missing string 'method'",
            ));
        }
    };

    if method == "notifications/initialized" || id.is_none() {
        return None;
    }
    let req_id = id.expect("checked Some above");

    match method {
        "initialize" => Some(rpc_result(
            req_id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "t0-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )),
        "tools/list" => Some(rpc_result(req_id, tools_catalog())),
        "tools/call" => {
            let Some(params) = obj.get("params").and_then(Value::as_object) else {
                return Some(rpc_error(
                    req_id,
                    ERR_INVALID_PARAMS,
                    "tools/call requires an object 'params'",
                ));
            };
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_error(
                    req_id,
                    ERR_INVALID_PARAMS,
                    "tools/call requires string 'params.name'",
                ));
            };
            let Some(kind) = classify_tool(tool_name) else {
                return Some(rpc_error(
                    req_id,
                    ERR_INVALID_PARAMS,
                    format!("unknown tool '{tool_name}'"),
                ));
            };

            // Enforce ReadOnly capability boundary BEFORE invoking bridge.
            if scope == AccessMode::ReadOnly && kind == ToolKind::Mutating {
                return Some(rpc_error(
                    req_id,
                    ERR_CAPABILITY_DENIED,
                    CAPABILITY_DENIED_MSG,
                ));
            }

            let empty_args = Map::new();
            let args = match params.get("arguments") {
                None | Some(Value::Null) => &empty_args,
                Some(Value::Object(m)) => m,
                Some(_) => {
                    return Some(rpc_error(
                        req_id,
                        ERR_INVALID_PARAMS,
                        "'params.arguments' must be an object",
                    ));
                }
            };

            match dispatch_tool(bridge, scope, tool_name, args) {
                Ok(res) => Some(rpc_result(req_id, res)),
                Err((code, msg)) => Some(rpc_error(req_id, code, msg)),
            }
        }
        other => Some(rpc_error(
            req_id,
            ERR_METHOD_NOT_FOUND,
            format!("method not found: {other}"),
        )),
    }
}
