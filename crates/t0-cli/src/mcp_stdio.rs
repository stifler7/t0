use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::sync::Arc;
use t0_core::AccessMode;
use t0_server::{DaemonBridge, handle_mcp_jsonrpc};

/// Runs an MCP JSON-RPC 2.0 stdio transport loop reading newline-delimited requests
/// from stdin and writing single-line JSON responses to stdout.
/// Diagnostics are sent strictly to stderr so stdout remains clean JSON-RPC.
pub fn run_mcp_stdio(bridge: Arc<dyn DaemonBridge>, access_mode: AccessMode) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let line = line_res.context("reading MCP request from stdin")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("t0 mcp parse error: {err}");
                let parse_err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32700,
                        "message": format!("parse error: {err}")
                    }
                });
                writeln!(out, "{parse_err}")?;
                out.flush()?;
                continue;
            }
        };

        if let Some(resp) = handle_mcp_jsonrpc(&*bridge, access_mode, req) {
            writeln!(out, "{}", serde_json::to_string(&resp)?)?;
            out.flush()?;
        }
    }

    Ok(())
}
