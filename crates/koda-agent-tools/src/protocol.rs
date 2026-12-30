//! MCP stdio 2025-11-25. Uma sessão curta a cada aprovação, sem credenciais ou
//! permissões de leitura do cliente (roots/sampling/elicitation).
use std::io::{BufRead, Read, Write};

use super::{ToolCall, files};
use serde_json::{Value, json};

const VERSION: &str = "2025-11-25";
const MAX_MESSAGE: u64 = 256 * 1024;

pub(super) fn parameters(call: &ToolCall) -> Result<Value, String> {
    call.keys(&["tool", "arguments"])?;
    let name = call.field("tool")?;
    let args = &call.arguments["arguments"];
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        || !args.is_object()
        || (name == "list" && args != &json!({}))
    {
        return Err("Invalid MCP parameters".into());
    }
    let params = json!({"name":name,"arguments":args});
    let preview = params.to_string();
    if preview.len() > 960 || !preview.is_ascii() || files::sensitive(&preview) {
        return Err("MCP arguments must fit the review and contain no credentials".into());
    }
    Ok(params)
}

fn send(w: &mut impl Write, payload: Value) -> Result<(), String> {
    writeln!(w, "{payload}")
        .and_then(|_| w.flush())
        .map_err(|_| "Cannot send MCP request".into())
}

fn receive(r: &mut impl BufRead, id: u32) -> Result<Value, String> {
    let mut line = String::new();
    for _ in 0..32 {
        line.clear();
        r.by_ref()
            .take(MAX_MESSAGE + 1)
            .read_line(&mut line)
            .map_err(|_| "MCP transport error")?;
        if line.len() as u64 > MAX_MESSAGE || !line.ends_with('\n') {
            return Err("Missing or oversized MCP response".into());
        }
        let mut reply = serde_json::from_str::<Value>(&line).map_err(|_| "Invalid MCP JSON")?;
        if reply["jsonrpc"] != "2.0" {
            return Err("Invalid JSON-RPC version".into());
        }
        if reply.get("id").is_none() && reply["method"].is_string() {
            continue;
        }
        if reply["id"] != id || reply.get("error").is_some() || !reply["result"].is_object() {
            return Err("MCP request failed or response ID mismatched".into());
        }
        return Ok(reply["result"].take());
    }
    Err("Too many MCP messages".into())
}

pub(super) fn exchange(
    mut r: impl BufRead,
    mut w: impl Write,
    params: Value,
) -> Result<String, String> {
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize",
          "params":{"protocolVersion":VERSION,"capabilities":{},"clientInfo":{"name":"koda-edit","version":env!("CARGO_PKG_VERSION")}}
        }),
    )?;
    let ready = receive(&mut r, 1)?;
    if ready["protocolVersion"] != VERSION || !ready["capabilities"]["tools"].is_object() {
        return Err("MCP protocol version or tools capability unsupported".into());
    }
    send(
        &mut w,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )?;
    let discovery = params["name"] == "list";
    let (method, args) = if discovery {
        ("tools/list", json!({}))
    } else {
        ("tools/call", params)
    };
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":2,"method":method,"params":args}),
    )?;
    let response = receive(&mut r, 2)?;
    if discovery {
        if !response["tools"].is_array() {
            return Err("Missing MCP tools list".into());
        }
        return Ok(files::limit(&response["tools"].to_string()));
    }
    if response["isError"] == true {
        return Err("MCP tool reported an error".into());
    }
    let mut result = String::new();
    for block in response["content"]
        .as_array()
        .ok_or("Missing MCP content")?
    {
        if block["type"] == "text"
            && let Some(text) = block["text"].as_str()
        {
            if !result.is_empty() {
                result.push('\n');
            }
            result.push_str(text);
            if result.len() >= files::RESULT_BYTES {
                break;
            }
        }
    }
    if result.is_empty()
        && let Some(structured) = response.get("structuredContent")
    {
        result = structured.to_string();
    }
    if result.is_empty() {
        return Err("No supported MCP text content".into());
    }
    Ok(files::limit(&result))
}
