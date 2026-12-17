use crate::gcode::{inspect_gcode, prepare_resume, ResumeOptions};
use crate::printer::{
    get_status_on_port, list_sd_on_port, load_state, open_and_probe, resolve_port, send_command,
    stop_print, Transport,
};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::Duration;

struct ActiveConn {
    port_name: String,
    baud: u32,
    port: Transport,
}

/// Persistent serial connection inside an MCP session so rapid commands don't reopen the port
/// (eliminating the 1.2s delay per command and preventing DTR-reset reboots on Ender 3 boards).
struct McpSession {
    conn: Option<ActiveConn>,
}

impl McpSession {
    fn new() -> Self {
        Self { conn: None }
    }

    fn ensure_conn(
        &mut self,
        port_opt: Option<&str>,
        requested_baud: u32,
    ) -> Result<&mut ActiveConn, String> {
        let target_port = resolve_port(port_opt)?;
        let needs_open = match &self.conn {
            Some(c) => c.port_name != target_port || (requested_baud != 115200 && c.baud != requested_baud),
            None => true,
        };
        if needs_open {
            self.conn = None;
            let (active_baud, port) =
                open_and_probe(&target_port, requested_baud, Duration::from_secs(8), None)?;
            self.conn = Some(ActiveConn {
                port_name: target_port,
                baud: active_baud,
                port,
            });
        }
        Ok(self.conn.as_mut().unwrap())
    }

    fn drop_conn(&mut self) {
        self.conn = None;
    }
}

fn write_response(out: &mut impl Write, val: &Value) {
    if let Ok(s) = serde_json::to_string(val) {
        let _ = writeln!(out, "{s}");
        let _ = out.flush();
    }
}

fn tool_result_ok(data: Value) -> Value {
    let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_result_err(err: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": err }],
        "isError": true
    })
}

fn handle_tool_call(session: &mut McpSession, name: &str, args: &Value) -> Value {
    let baud = args.get("baud").and_then(|v| v.as_u64()).unwrap_or(115200) as u32;
    let port = args.get("port").and_then(|v| v.as_str());

    match name {
        "printer_status" => {
            let res = session.ensure_conn(port, baud).and_then(|c| {
                let pname = c.port_name.clone();
                let b = c.baud;
                get_status_on_port(&mut c.port, &pname, b)
            });
            match res {
                Ok(status) => tool_result_ok(json!({
                    "status": status,
                    "saved_state": load_state()
                })),
                Err(e) => {
                    session.drop_conn();
                    tool_result_err(&e)
                }
            }
        }
        "printer_command" => {
            let Some(cmd) = args.get("gcode").and_then(|v| v.as_str()) else {
                return tool_result_err("Missing required parameter: gcode");
            };
            let res = session
                .ensure_conn(port, baud)
                .and_then(|c| send_command(&mut c.port, cmd, Duration::from_secs(60)));
            match res {
                Ok(lines) => tool_result_ok(json!({ "gcode": cmd, "response": lines })),
                Err(e) => {
                    session.drop_conn();
                    tool_result_err(&e)
                }
            }
        }
        "printer_stop" => {
            let direct = args.get("direct").and_then(|v| v.as_bool()).unwrap_or(false);
            session.drop_conn();
            match stop_print(port, baud, direct) {
                Ok(msg) => tool_result_ok(json!({ "ok": true, "message": msg })),
                Err(e) => tool_result_err(&e),
            }
        }
        "sd_list" => {
            let res = session
                .ensure_conn(port, baud)
                .and_then(|c| list_sd_on_port(&mut c.port));
            match res {
                Ok(files) => tool_result_ok(json!({ "files": files })),
                Err(e) => {
                    session.drop_conn();
                    tool_result_err(&e)
                }
            }
        }
        "gcode_inspect" => {
            let Some(path) = args.get("path").and_then(|v| v.as_str()) else {
                return tool_result_err("Missing required parameter: path");
            };
            let probe_z = args.get("probe_z").and_then(|v| v.as_f64());
            match inspect_gcode(Path::new(path), probe_z) {
                Ok(summary) => tool_result_ok(json!(summary)),
                Err(e) => tool_result_err(&e),
            }
        }
        "gcode_prepare_resume" => {
            let Some(src) = args.get("path").and_then(|v| v.as_str()) else {
                return tool_result_err("Missing required parameter: path");
            };
            let Some(out) = args.get("output_path").and_then(|v| v.as_str()) else {
                return tool_result_err("Missing required parameter: output_path");
            };
            let opts = ResumeOptions {
                target_z: args.get("target_z").and_then(|v| v.as_f64()),
                from_line: args.get("from_line").and_then(|v| v.as_u64()).map(|n| n as usize),
                nozzle_temp: args.get("nozzle_temp").and_then(|v| v.as_f64()),
                bed_temp: args.get("bed_temp").and_then(|v| v.as_f64()),
                ..Default::default()
            };
            match prepare_resume(Path::new(src), Path::new(out), &opts) {
                Ok(res) => tool_result_ok(json!(res)),
                Err(e) => tool_result_err(&e),
            }
        }
        _ => tool_result_err(&format!("Unknown tool: {name}")),
    }
}

pub fn run_mcp_server() -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut session = McpSession::new();

    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("MCP stdin error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

        let Some(req_id) = id else {
            continue;
        };

        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "marlin-resume",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
            "tools/list" => json!({
                "tools": [
                    {
                        "name": "printer_status",
                        "description": "Query connected Marlin printer temperatures (M105), position (M114), firmware (M115), and last saved print state.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "port": { "type": "string" },
                                "baud": { "type": "integer", "default": 115200 }
                            }
                        }
                    },
                    {
                        "name": "printer_command",
                        "description": "Send a single G-code command (e.g. 'M140 S75' or 'G28 X Y') over the persistent MCP serial connection.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "gcode": { "type": "string" },
                                "port": { "type": "string" },
                                "baud": { "type": "integer", "default": 115200 }
                            },
                            "required": ["gcode"]
                        }
                    },
                    {
                        "name": "printer_stop",
                        "description": "Safely stop an active print (signals running USB stream via stop.flag or sends cooldown + Z+10mm + M84 directly).",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "direct": { "type": "boolean", "default": false },
                                "port": { "type": "string" },
                                "baud": { "type": "integer", "default": 115200 }
                            }
                        }
                    },
                    {
                        "name": "sd_list",
                        "description": "List G-code files and byte sizes on the printer's SD card (M20).",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "port": { "type": "string" },
                                "baud": { "type": "integer", "default": 115200 }
                            }
                        }
                    },
                    {
                        "name": "gcode_inspect",
                        "description": "Inspect a G-code file: bounding box, layer count, max Z, active temps, and a solid XY probe point near probe_z.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" },
                                "probe_z": { "type": "number" }
                            },
                            "required": ["path"]
                        }
                    },
                    {
                        "name": "gcode_prepare_resume",
                        "description": "Generate a safe resumed G-code file starting from target_z or from_line, with preheat and prime preamble.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" },
                                "output_path": { "type": "string" },
                                "target_z": { "type": "number" },
                                "from_line": { "type": "integer" },
                                "nozzle_temp": { "type": "number" },
                                "bed_temp": { "type": "number" }
                            },
                            "required": ["path", "output_path"]
                        }
                    }
                ]
            }),
            "tools/call" => {
                let params = req.get("params").cloned().unwrap_or(json!({}));
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                handle_tool_call(&mut session, name, &args)
            }
            _ => {
                write_response(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32601, "message": format!("Method not found: {method}") }
                    }),
                );
                continue;
            }
        };

        write_response(
            &mut stdout,
            &json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": result
            }),
        );
    }

    Ok(())
}
