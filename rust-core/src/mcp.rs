//! Local, newline-delimited MCP. Expensive work belongs to bounded job workers.
use crate::agent_cleanup::AgentCleanup;
mod inspect;
mod v2;
use serde_json::{json, Value};

use std::io::{self, BufRead, Read, Write};

#[cfg(target_os = "macos")]
mod reload;

const VERSION: &str = "2025-11-25";
const WORKER_STATUS: &str = "cublet/worker-status";
// Packaging sets this from package.json. Standalone developer builds keep their crate version.
const APP_VERSION: Option<&str> = option_env!("CUBLET_PACKAGED_VERSION");
pub fn server_version() -> &'static str {
    APP_VERSION.unwrap_or(env!("CARGO_PKG_VERSION"))
}

const MAX_REQUEST: usize = 256 * 1024;
const MAX_RESPONSE: usize = 1024 * 1024;

struct Server {
    cleanup_profile: bool,
    initialized: bool,
    ready: bool,
    cleanup_enabled: bool,
    cleanup: AgentCleanup,
    jobs: v2::Jobs,
    applications: Option<crate::application_mcp::ApplicationSession>,
}
fn tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    annotations: Value,
) -> Value {
    json!({"name":name,"description":description,
        "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
        "annotations":annotations})
}
fn validate_arguments(definition: &Value, args: &Value) -> Result<(), String> {
    let object = args.as_object().ok_or("Tool arguments must be an object")?;
    let schema = &definition["inputSchema"];
    for key in schema["required"].as_array().into_iter().flatten() {
        if !object.contains_key(key.as_str().unwrap_or_default()) {
            return Err(format!("Missing argument {key}"));
        }
    }
    for (key, value) in object {
        let rule = schema["properties"]
            .get(key)
            .ok_or_else(|| format!("Unknown argument {key}"))?;
        let valid = match rule["type"].as_str() {
            Some("string") => value.as_str().is_some_and(|s| {
                s.len() >= rule["minLength"].as_u64().unwrap_or(0) as usize
                    && s.len() <= rule["maxLength"].as_u64().unwrap_or(4096) as usize
            }),
            Some("boolean") => value.is_boolean(),
            Some("array") => value.as_array().is_some_and(|items| {
                items.len() >= rule["minItems"].as_u64().unwrap_or(0) as usize
                    && items.len() <= rule["maxItems"].as_u64().unwrap_or(16) as usize
                    && items.iter().all(|v| {
                        let item = &rule["items"];
                        if let Some(choices) = item["enum"].as_array() {
                            choices.contains(v)
                        } else {
                            item["type"] == "string"
                                && v.as_str().is_some_and(|s| {
                                    !s.is_empty()
                                        && s.len()
                                            <= item["maxLength"].as_u64().unwrap_or(4096) as usize
                                })
                        }
                    })
            }),
            Some("integer") => {
                let min = rule["minimum"].as_u64();
                let max = rule["maximum"].as_u64();
                let valid = value
                    .as_u64()
                    .is_some_and(|n| n >= min.unwrap_or(0) && n <= max.unwrap_or(u64::MAX));
                if !valid && (value.is_i64() || value.is_u64()) {
                    let range = match (min, max) {
                        (Some(min), Some(max)) => format!("{min}..={max}"),
                        (None, Some(max)) => format!("0..={max}"),
                        (min, None) => format!(">= {}", min.unwrap_or(0)),
                    };
                    return Err(format!("Invalid argument {key} (expected integer {range})"));
                }
                valid
            }
            _ => false,
        };
        if !valid
            || rule["enum"]
                .as_array()
                .is_some_and(|choices| !choices.contains(value))
        {
            return Err(format!("Invalid argument {key}"));
        }
    }
    Ok(())
}
impl Server {
    fn handle(&mut self, request: Value) -> Option<Value> {
        let id = request.get("id").cloned();
        let method = request["method"].as_str();
        if !valid_envelope(&request) {
            return Some(error(
                id.unwrap_or(Value::Null),
                -32600,
                "Invalid JSON-RPC request",
            ));
        }
        let method = method.unwrap();
        if id.is_none() {
            if method == "notifications/initialized" && self.initialized {
                self.ready = true;
            }
            return None;
        }
        let id = id.unwrap();
        let params = &request["params"];
        let result: Result<Value, String> = match method {
            "initialize" if !self.initialized => {
                if !params["protocolVersion"].is_string()
                    || !params["capabilities"].is_object()
                    || !params["clientInfo"]["name"].is_string()
                {
                    return Some(error(id, -32602, "Invalid initialize parameters"));
                }
                self.initialized = true;
                Ok(
                    json!({"protocolVersion":VERSION,"capabilities":{"tools":{"listChanged":true}},
                    "serverInfo":{"name":"cublet-cleaner","title":"Cublet Cleaner","version":server_version()},
                    "instructions":v2::instructions(self.cleanup_profile)}),
                )
            }
            "ping" => Ok(json!({})),
            _ if !self.ready => {
                return Some(error(
                    id,
                    -32002,
                    "Initialize and send notifications/initialized first",
                ))
            }
            "tools/list" => {
                if params.get("cursor").is_some() {
                    return Some(error(id, -32602, "Unknown tools cursor"));
                }
                Ok(json!({"tools":self.tools(),
                           "_meta":{"cc.cublet/serverVersion":server_version()}}))
            }
            "tools/call" => {
                let Some(name) = params["name"].as_str() else {
                    return Some(error(id, -32602, "Missing tool name"));
                };
                let called = self.call(name, params.get("arguments").cloned().unwrap_or(json!({})));
                Ok(match called {
                    Ok(value) => {
                        json!({"content":[{"type":"text","text":value.to_string()}],"isError":false})
                    }
                    Err(message) => {
                        json!({"content":[{"type":"text","text":message}],"isError":true})
                    }
                })
            }
            _ => return Some(error(id, -32601, "Method not found")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result.unwrap_or(Value::Null)}))
    }
}
fn valid_envelope(request: &Value) -> bool {
    request["jsonrpc"] == "2.0"
        && request["method"].is_string()
        && request
            .get("id")
            .is_none_or(|id| id.is_string() || id.is_i64() || id.is_u64())
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn cleanup_profile(args: &[String]) -> Result<bool, String> {
    let mut enabled = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--allow-cleanup" | "--shared-cache" => {}
            "--profile" if args.get(index + 1).map(String::as_str) == Some("cleanup") => {
                enabled = true;
                index += 1;
            }
            _ => return Err(
                "Usage: codex-core --mcp [--profile cleanup] [--allow-cleanup] [--shared-cache]"
                    .into(),
            ),
        }
        index += 1;
    }
    Ok(enabled)
}

pub fn run(args: &[String]) -> Result<(), String> {
    let profile = cleanup_profile(args)?;
    #[cfg(target_os = "macos")]
    if let Some(executable) = reload::bundled_executable() {
        return reload::run(executable, args);
    }
    serve(args, profile, false)
}

pub fn run_worker(args: &[String]) -> Result<(), String> {
    serve(args, cleanup_profile(args)?, true)
}

fn serve(args: &[String], cleanup_profile: bool, worker: bool) -> Result<(), String> {
    let shared_cache = args.iter().any(|arg| arg == "--shared-cache");
    let cleanup_enabled = args.iter().any(|arg| arg == "--allow-cleanup");
    crate::macdisk::configure_agent_cache(shared_cache)?;
    let cleanup = AgentCleanup::new(AgentCleanup::default_journal_dir()?, cleanup_enabled)?;
    let mut server = Server {
        cleanup_profile,
        initialized: false,
        ready: false,
        cleanup_enabled,
        cleanup,
        jobs: Default::default(),
        applications: None,
    };
    let result = serve_stream(
        &mut server,
        worker,
        io::stdin().lock(),
        io::BufWriter::new(io::stdout().lock()),
    );
    // Broken client pipes must take the same publication path as clean EOF.
    crate::macdisk::join_disk_persistence();
    result
}

fn serve_stream(
    server: &mut Server,
    worker: bool,
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<(), String> {
    while let Some(frame) = read_request(&mut input).map_err(|e| e.to_string())? {
        let response = match frame {
            Ok(request) if worker && request["method"] == WORKER_STATUS => Some(json!({
                "jsonrpc":"2.0", "id":request["id"],
                "result":{"busy":server.cleanup.has_background_work()
                    || server.jobs.busy() || inspect::busy() || inspect::scans().has_background_work()
                    || crate::macdisk::disk_persistence_busy()}
            })),
            Ok(request) => server.handle(request),
            Err(response) => Some(response),
        };
        if let Some(response) = response {
            send_response(&mut output, &response).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn read_request(input: &mut impl BufRead) -> io::Result<Option<Result<Value, Value>>> {
    let mut bytes = Vec::new();
    let count = input
        .by_ref()
        .take((MAX_REQUEST + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if count == 0 {
        return Ok(None);
    }
    if bytes.len() > MAX_REQUEST {
        if bytes.last() != Some(&b'\n') {
            input.skip_until(b'\n')?;
        }
        return Ok(Some(Err(error(
            Value::Null,
            -32600,
            "Request exceeds 256 KiB",
        ))));
    }
    Ok(Some(
        serde_json::from_slice(&bytes).map_err(|_| error(Value::Null, -32700, "Invalid JSON")),
    ))
}

fn send_response(output: &mut impl Write, response: &Value) -> io::Result<()> {
    let encoded = serde_json::to_vec(response)?;
    let encoded = if encoded.len() > MAX_RESPONSE {
        serde_json::to_vec(&error(
            response["id"].clone(),
            -32603,
            "Response exceeds 1 MiB; request a smaller page",
        ))?
    } else {
        encoded
    };
    output.write_all(&encoded)?;
    output.write_all(b"\n")?;
    output.flush()
}

// These local CLI operations deliberately live outside Server::call and tools().
pub fn set_local_disposition(value: &str) -> Result<(), String> {
    use crate::cleanup_disposition::{self, Mode};
    let mode = match value {
        "trash" => Mode::Trash,
        "permanent" => Mode::Permanent,
        _ => return Err("Expected --set-disposition permanent|trash".into()),
    };
    cleanup_disposition::set(mode)?;
    println!("Cleanup disposition set to {value}.");
    Ok(())
}

pub fn doctor() -> Result<(), String> {
    use std::fs;
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| e.to_string())?;
    let mode = if crate::skill::bundled_resources(&exe).is_some() {
        "bundled"
    } else {
        "standalone"
    };
    let cache = crate::macdisk::agent_scan_directory().ok_or("Cannot locate cache directory")?;
    println!(
        "Cublet Cleaner {} ({mode})\nExecutable: {}\nCache directory: {}",
        server_version(),
        exe.display(),
        cache.display()
    );
    let disposition = crate::cleanup_disposition::get();
    match &disposition {
        Ok(d) => println!(
            "Cleanup disposition: {}",
            if d.mode == crate::cleanup_disposition::Mode::Trash {
                "trash"
            } else {
                "permanent"
            }
        ),
        Err(e) => println!("Cleanup disposition: unavailable ({e})"),
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Match the desktop's permissions.cjs sentinel. No contents, folder
        // enumeration, system-owned database or folder consent prompts.
        let sentinel = dirs::home_dir()
            .ok_or("Cannot locate home directory")?
            .join("Library/Application Support/com.apple.TCC/TCC.db");
        let probe = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
            .open(sentinel);
        match probe {
            Ok(f) if f.metadata().is_ok_and(|m| m.is_file()) => {
                println!("Full Disk Access: appears available (protected file probe)")
            }
            other => {
                let status = if other.is_err_and(|e| e.raw_os_error() == Some(libc::EPERM)) {
                    "access denied"
                } else {
                    "unknown (probe unavailable)"
                };
                println!("Full Disk Access: {status}");
                println!("Next step: In System Settings → Privacy & Security → Full Disk Access, enable the app launching Cublet (your terminal or MCP client) and reopen it.");
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    println!("Full Disk Access: macOS only");
    disposition.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schemas_and_permissions() {
        for compact in [false, true] {
            for enabled in [false, true] {
                let defs = v2::definitions(compact, enabled);
                let bytes =
                    json!({"tools":defs,"_meta":{"cc.cublet/serverVersion":server_version()}})
                        .to_string()
                        .len();
                println!("cleanup profile {compact}, enabled {enabled}: {bytes} bytes");
                assert!(bytes <= 5000);
                for d in defs {
                    let name = d["name"].as_str().unwrap();
                    let hints = &d["annotations"];
                    assert_eq!(hints["readOnlyHint"], name == "disk_inspect");
                    assert_eq!(hints["idempotentHint"], name == "disk_inspect");
                    assert_eq!(hints["openWorldHint"], false);
                    assert_eq!(
                        hints["destructiveHint"],
                        enabled && matches!(name, "app_uninstall" | "disk_reclaim")
                    );
                    assert!(validate_arguments(&d, &json!({"unexpected":true})).is_err());
                    let invalid = match name {
                        "job_status" => json!({"jobId":"x","waitMs":60001}),
                        "disk_inspect" => json!({"limit":201}),
                        "app_uninstall" => json!({"action":"preview","paths":[]}),
                        _ => json!({"providers":["any"]}),
                    };
                    assert!(validate_arguments(&d, &invalid).is_err());
                    if name != "disk_reclaim" {
                        let mut args = match name {
                            "app_uninstall" => json!({"action":"search"}),
                            "job_status" => json!({"jobId":"x"}),
                            _ => json!({}),
                        };
                        for limit in [0, 1, 100, 200, 201] {
                            args["limit"] = json!(limit);
                            assert_eq!(
                                validate_arguments(&d, &args).is_ok(),
                                (1..=200).contains(&limit)
                            );
                        }
                    }
                    if name == "disk_reclaim" {
                        assert!(validate_arguments(
                            &d,
                            &json!({"scope":"/tmp","includeTriage":true})
                        )
                        .is_ok());
                        assert!(validate_arguments(&d, &json!({"includeTriage":1})).is_err());
                        assert_eq!(
                            validate_arguments(&d, &json!({"scope":"/tmp","mode":"execute"}))
                                .is_ok(),
                            enabled
                        );
                        assert_eq!(
                            d["inputSchema"]["properties"]["providers"]["items"]["enum"]
                                .as_array()
                                .unwrap()
                                .len(),
                            13
                        );
                    }
                }
            }
        }
    }
}
