//! The plugs as an MCP server (JSON-RPC over HTTP POST, stateless, one
//! request per connection, answered with JSON).
//!
//! `/mcp` offers every plug: `list_plugs`, and `power_on`, `power_off`,
//! `power_cycle` and `power_status` with the argument `plug`.
//! `/mcp/NAME` offers the plug NAME alone, with the same four tools and no
//! argument: the address to give to something that may switch one device.

use crate::Plugs;
use serde_json::{json, Value};
use std::io;
use std::time::Duration;

/// A connection, whatever carries it. `read` returns 0 at the end; an error
/// (a timeout included) ends the request.
pub trait Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_all(&mut self, data: &[u8]) -> io::Result<()>;
}

const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const HEAD_MAX: usize = 4096;
const BODY_MAX: usize = 16 * 1024;
const OFF_DEFAULT_MS: u64 = 2_000;
const OFF_MAX_MS: u64 = 30_000;

/// Serves the one HTTP request of `conn`.
pub fn serve(conn: &mut dyn Conn, plugs: &Plugs) {
    let (status, body) = match read_request(conn) {
        Ok((method, path, body)) => respond(&method, &path, &body, plugs),
        Err(status) => (status, String::new()),
    };
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Payload Too Large",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn
        .write_all(head.as_bytes())
        .and_then(|()| conn.write_all(body.as_bytes()));
}

fn read_request(conn: &mut dyn Conn) -> Result<(String, String, Vec<u8>), u16> {
    let mut data = Vec::new();
    let mut buf = [0u8; 512];
    let head_end = loop {
        if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if data.len() > HEAD_MAX {
            return Err(413);
        }
        match conn.read(&mut buf) {
            Ok(n) if n > 0 => data.extend_from_slice(&buf[..n]),
            _ => return Err(400),
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or("").split(' ');
    let method = request.next().unwrap_or("").to_string();
    let path = request.next().unwrap_or("").to_string();
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(Ok(0), |(_, v)| v.trim().parse::<usize>())
        .map_err(|_| 400u16)?;
    if length > BODY_MAX {
        return Err(413);
    }
    let mut body = data.split_off(head_end);
    while body.len() < length {
        match conn.read(&mut buf) {
            Ok(n) if n > 0 => body.extend_from_slice(&buf[..n]),
            _ => return Err(400),
        }
    }
    body.truncate(length);
    Ok((method, path, body))
}

/// The answer to one request: the HTTP status and the body.
pub fn respond(method: &str, path: &str, body: &[u8], plugs: &Plugs) -> (u16, String) {
    let path = path.split('?').next().unwrap_or("");
    let scope = match path.strip_prefix("/mcp") {
        Some("" | "/") => None,
        Some(rest) if rest.starts_with('/') => Some(rest[1..].trim_end_matches('/')),
        _ => return (404, String::new()),
    };
    if method != "POST" {
        return (405, String::new());
    }
    let Ok(message) = serde_json::from_slice::<Value>(body) else {
        return (200, error(&Value::Null, -32700, "not JSON").to_string());
    };
    let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() else {
        return (202, String::new()); // a notification
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let reply = match message.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = PROTOCOL_VERSIONS
                .iter()
                .find(|v| Some(**v) == asked)
                .unwrap_or(&PROTOCOL_VERSIONS[0]);
            result(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "eplug", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": "Mains plugs (HomeLink ePlug BT) switched over Bluetooth. \
                        power_off and power_cycle cut the supply of whatever is plugged in, at once \
                        and without a shutdown. A plug confirms a change about four seconds after \
                        it switched; power_status asks the plug.",
                }),
            )
        }
        Some("ping") => result(&id, json!({})),
        Some("tools/list") => result(&id, json!({"tools": tools(scope)})),
        Some("tools/call") => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(Value::Null);
            let (text, failed) = match call(scope, name, &args, plugs) {
                Ok(text) => (text, false),
                Err(text) => (text, true),
            };
            result(
                &id,
                json!({"content": [{"type": "text", "text": text}], "isError": failed}),
            )
        }
        _ => error(&id, -32601, "method not found"),
    };
    (200, reply.to_string())
}

fn result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tools(scope: Option<&str>) -> Value {
    let what = scope.map_or("the plug".to_string(), |s| format!("the plug {s:?}"));
    let schema = |off: bool| {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        if scope.is_none() {
            properties.insert(
                "plug".into(),
                json!({"type": "string", "description": "A plug's name (see list_plugs)."}),
            );
            required.push("plug");
        }
        if off {
            properties.insert(
                "off_ms".into(),
                json!({"type": "integer", "minimum": 0, "maximum": OFF_MAX_MS,
                       "description": "How long the supply stays off after the plug confirmed it, in milliseconds (default 2000)."}),
            );
        }
        json!({"type": "object", "properties": properties, "required": required})
    };
    let tool = |name: &str, text: String, off: bool, read_only: bool| {
        json!({"name": name, "description": text, "inputSchema": schema(off),
               "annotations": {"readOnlyHint": read_only}})
    };
    let mut list = Vec::new();
    if scope.is_none() {
        list.push(json!({
            "name": "list_plugs",
            "description": "The plugs and the state each reported last (on, off or unknown).",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true},
        }));
    }
    list.push(tool(
        "power_status",
        format!(
            "Asks {what} for its state (on or off); takes about four seconds and switches nothing."
        ),
        false,
        true,
    ));
    list.push(tool(
        "power_on",
        format!("Switches {what} on and answers with the state it then reports."),
        false,
        false,
    ));
    list.push(tool(
        "power_off",
        format!("Switches {what} off, cutting the supply at once, and answers with the state it then reports."),
        false,
        false,
    ));
    list.push(tool(
        "power_cycle",
        format!("Switches {what} off, waits, and switches it on again."),
        true,
        false,
    ));
    Value::Array(list)
}

fn call(scope: Option<&str>, name: &str, args: &Value, plugs: &Plugs) -> Result<String, String> {
    let state = |on: Option<bool>| match on {
        Some(true) => "on",
        Some(false) => "off",
        None => "unknown",
    };
    if name == "list_plugs" && scope.is_none() {
        let list = plugs.list();
        if list.is_empty() {
            return Ok("no plugs".into());
        }
        return Ok(list
            .iter()
            .map(|(p, on)| format!("{} {}", p.name, state(*on)))
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let who = match scope {
        Some(s) => s,
        None => args
            .get("plug")
            .and_then(Value::as_str)
            .ok_or("the argument plug (a plug's name) is missing")?,
    };
    let switch = |on: bool| -> Result<(), String> {
        let (plug, now) = plugs.set(who, on)?;
        if now == on {
            Ok(())
        } else {
            Err(format!("{} reports {}", plug.name, state(Some(now))))
        }
    };
    match name {
        "power_status" => plugs.query(who).map(|(_, on)| state(Some(on)).to_string()),
        "power_on" => switch(true).map(|()| "on".into()),
        "power_off" => switch(false).map(|()| "off".into()),
        "power_cycle" => {
            let off = match args.get("off_ms") {
                None | Some(Value::Null) => OFF_DEFAULT_MS,
                Some(v) => v
                    .as_u64()
                    .filter(|ms| *ms <= OFF_MAX_MS)
                    .ok_or_else(|| format!("off_ms is 0 to {OFF_MAX_MS}"))?,
            };
            switch(false)?;
            std::thread::sleep(Duration::from_millis(off));
            switch(true)
                .map(|()| "on, after being off".into())
                .map_err(|e| format!("the plug is OFF and did not come back on: {e}"))
        }
        _ => Err(format!("no tool named {name:?}")),
    }
}
