use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};
use std::io::{self, BufRead, Write};

#[derive(Debug, Deserialize)]
struct RpcRequest {
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

fn parameter<T: serde::de::DeserializeOwned>(params: &Value, name: &str) -> Result<T, String> {
    params
        .get(name)
        .cloned()
        .ok_or_else(|| format!("Missing RPC parameter: {name}"))
        .and_then(|value| {
            serde_json::from_value(value)
                .map_err(|error| format!("Invalid RPC parameter {name}: {error}"))
        })
}

fn optional_parameter<T: serde::de::DeserializeOwned>(
    params: &Value,
    name: &str,
) -> Result<Option<T>, String> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| format!("Invalid RPC parameter {name}: {error}")),
    }
}

trait Payload: Sized {
    fn encode(value: impl Serialize) -> Result<Self, String>;
}

impl Payload for Value {
    fn encode(value: impl Serialize) -> Result<Self, String> {
        serde_json::to_value(value).map_err(|error| format!("Failed to encode RPC result: {error}"))
    }
}

impl Payload for Box<RawValue> {
    fn encode(value: impl Serialize) -> Result<Self, String> {
        serde_json::value::to_raw_value(&value)
            .map_err(|error| format!("Failed to encode RPC result: {error}"))
    }
}

pub fn dispatch(method: &str, params: Value) -> Result<Value, String> {
    dispatch_as(method, params)
}

fn dispatch_raw(method: &str, params: Value) -> Result<Box<RawValue>, String> {
    dispatch_as(method, params)
}

fn dispatch_as<R: Payload>(method: &str, params: Value) -> Result<R, String> {
    match method {
        "get_agent_activity" => R::encode(crate::agent_activity::get_agent_activity()?),
        "get_agent_scan_history" => R::encode(crate::macdisk::history::agent_history(
            optional_parameter::<String>(&params, "scopeId")?.as_deref(),
        )?),
        "get_cleanup_disposition" => R::encode(crate::cleanup_disposition::get()?),
        "set_cleanup_disposition" => R::encode(crate::cleanup_disposition::set(parameter(
            &params, "mode",
        )?)?),
        "seal_application_item" => R::encode(crate::application_disposal::seal(parameter(
            &params, "stamps",
        )?)?),
        "dispose_application_item" => {
            crate::application_disposal::dispose(
                parameter(&params, "mode")?,
                parameter(&params, "stamps")?,
                optional_parameter(&params, "seal")?,
            )?;
            R::encode(())
        }
        "get_disk_watch_status" => R::encode(crate::macdisk::get_disk_watch_status()),
        "disk_overview" => R::encode(crate::macdisk::disk_overview()?),
        "get_disk_cache_settings" => R::encode(crate::macdisk::get_disk_cache_settings()?),
        "set_disk_cache_limit" => R::encode(crate::macdisk::set_disk_cache_limit(parameter(
            &params, "limitMiB",
        )?)?),
        "start_disk_scan" => {
            let path = optional_parameter(&params, "path")?;
            let refresh = optional_parameter(&params, "refresh")?.unwrap_or(false);
            let allow_protected = optional_parameter(&params, "allowProtected")?.unwrap_or(false);
            R::encode(crate::macdisk::start_disk_scan_with_mode(
                path,
                refresh,
                allow_protected,
                optional_parameter(&params, "mode")?,
            )?)
        }
        "get_cached_disk_scan" => R::encode(crate::macdisk::get_cached_disk_scan(
            optional_parameter(&params, "path")?,
            optional_parameter(&params, "allowProtected")?.unwrap_or(false),
            optional_parameter(&params, "retainScanId")?,
        )?),
        "get_disk_scan" => R::encode(crate::macdisk::get_disk_scan(parameter(
            &params, "scanId",
        )?)?),
        "list_disk_scan_history" => R::encode(crate::macdisk::list_disk_scan_history(parameter(
            &params, "scanId",
        )?)?),
        "get_disk_scan_comparison" => {
            R::encode(crate::macdisk::get_disk_scan_comparison_with_baseline(
                parameter(&params, "scanId")?,
                optional_parameter(&params, "path")?,
                optional_parameter(&params, "baselineId")?,
            )?)
        }
        "get_disk_scan_view" => R::encode(crate::macdisk::get_disk_scan_view(
            parameter(&params, "scanId")?,
            parameter(&params, "path")?,
        )?),
        "inspect_disk_directory" => R::encode(crate::macdisk::inspect_disk_directory(
            parameter(&params, "scanId")?,
            parameter(&params, "path")?,
        )?),
        "list_disk_directory" => R::encode(crate::macdisk::list_disk_directory(
            parameter(&params, "scanId")?,
            parameter(&params, "path")?,
            optional_parameter(&params, "afterPath")?,
            optional_parameter(&params, "limit")?,
        )?),
        "cancel_disk_scan" => R::encode(crate::macdisk::cancel_disk_scan(parameter(
            &params, "scanId",
        )?)?),
        "scan_storage_fast" => R::encode(crate::scanner::scan_storage_fast()?),
        "restore_live_cleanup_operation" => R::encode(
            crate::scanner::restore_live_cleanup_operation(parameter(&params, "operationId")?)?,
        ),
        "list_live_cleanup_operations" => {
            R::encode(crate::scanner::list_live_cleanup_operations()?)
        }
        "purge_live_cleanup_operation" => R::encode(crate::scanner::purge_live_cleanup_operation(
            parameter(&params, "operationId")?,
            parameter(&params, "confirmation")?,
        )?),
        "scan_storage" => R::encode(crate::scanner::scan_storage()?),
        "list_worktrees" => R::encode(crate::worktrees::list_worktrees()?),
        "remove_worktree" => {
            let worktree = parameter(&params, "worktree")?;
            let confirmed = parameter(&params, "confirmed")?;
            crate::worktrees::remove_worktree(worktree, confirmed)?;
            R::encode(())
        }
        "remove_worktrees" => {
            let worktrees = parameter(&params, "worktrees")?;
            let confirmed = parameter(&params, "confirmed")?;
            R::encode(crate::worktrees::remove_worktrees(worktrees, confirmed)?)
        }
        "get_codex_status" => R::encode(crate::scanner::get_codex_status()?),
        "quit_codex" => R::encode(crate::scanner::quit_codex()?),
        "create_cleanup_plan" => {
            let thread_ids = parameter(&params, "threadIds")?;
            R::encode(crate::scanner::create_cleanup_plan(thread_ids)?)
        }
        "execute_cleanup_plan" => {
            let plan = parameter(&params, "plan")?;
            R::encode(crate::scanner::execute_cleanup_plan(plan)?)
        }
        "restore_cleanup_operation" => {
            let operation_id = parameter(&params, "operationId")?;
            R::encode(crate::scanner::restore_cleanup_operation(operation_id)?)
        }
        "create_compaction_plan" => R::encode(crate::scanner::create_compaction_plan()?),
        "execute_compaction_plan" => {
            let plan = parameter(&params, "plan")?;
            R::encode(crate::scanner::execute_compaction_plan(plan)?)
        }
        "restore_compaction_operation" => {
            let operation_id = parameter(&params, "operationId")?;
            R::encode(crate::scanner::restore_compaction_operation(operation_id)?)
        }
        "list_cleanup_operations" => R::encode(crate::scanner::list_cleanup_operations()?),
        "purge_recovery" => {
            let operation_id = parameter(&params, "operationId")?;
            let confirmation = parameter(&params, "confirmation")?;
            R::encode(crate::scanner::purge_recovery(operation_id, confirmation)?)
        }
        "create_managed_cleanup_plan" => {
            let category_id = parameter(&params, "categoryId")?;
            let item_ids = optional_parameter(&params, "itemIds")?;
            R::encode(crate::scanner::create_managed_cleanup_plan(
                category_id,
                item_ids,
            )?)
        }
        "execute_managed_cleanup_plan" => {
            let plan = parameter(&params, "plan")?;
            R::encode(crate::scanner::execute_managed_cleanup_plan(plan)?)
        }
        "restore_managed_cleanup_operation" => {
            let operation_id = parameter(&params, "operationId")?;
            R::encode(crate::scanner::restore_managed_cleanup_operation(
                operation_id,
            )?)
        }
        _ => Err(format!("Unknown RPC method: {method}")),
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Response {
    Success {
        id: Value,
        ok: bool,
        result: Box<RawValue>,
    },
    Error {
        id: Value,
        ok: bool,
        error: String,
    },
}

pub fn run() -> Result<(), String> {
    crate::macdisk::enable_background_watcher();
    let stdin = io::stdin();
    let stdout = io::BufWriter::new(io::stdout().lock());
    let result = run_stream(stdin.lock(), stdout);
    crate::macdisk::join_disk_persistence();
    result
}

fn run_stream(input: impl BufRead, mut output: impl Write) -> Result<(), String> {
    for line in input.lines() {
        let line = line.map_err(|error| format!("Failed to read RPC request: {error}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let parsed = serde_json::from_str::<RpcRequest>(&line);
        let (id, result) = match parsed {
            Ok(request) => (request.id, dispatch_raw(&request.method, request.params)),
            Err(error) => (Value::Null, Err(format!("Invalid RPC request: {error}"))),
        };
        let response = match result {
            Ok(result) => Response::Success {
                id,
                ok: true,
                result,
            },
            Err(error) => Response::Error {
                id,
                ok: false,
                error,
            },
        };
        // RawValue writes the encoded payload without reparsing it or building
        // an intermediate JSON object tree. Encoding failures occur before the
        // envelope is written so a bad reply cannot desynchronize the stream.
        serde_json::to_writer(&mut output, &response)
            .map_err(|error| format!("Failed to write RPC response: {error}"))?;
        output
            .write_all(b"\n")
            .map_err(|error| format!("Failed to flush RPC response: {error}"))?;
        output
            .flush()
            .map_err(|error| format!("Failed to flush RPC response: {error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{dispatch, dispatch_raw, run_stream, Payload, RawValue, Response};
    use serde_json::json;

    #[test]
    fn unknown_method_returns_a_structured_error() {
        let error =
            dispatch("does_not_exist", json!({})).expect_err("unknown methods must fail closed");
        assert!(error.contains("Unknown RPC method"));
    }

    #[test]
    fn missing_parameters_are_rejected_before_core_execution() {
        let error =
            dispatch("create_cleanup_plan", json!({})).expect_err("thread IDs are required");
        assert!(error.contains("Missing RPC parameter: threadIds"));
    }

    #[test]
    fn raw_result_serializes_once_and_is_not_encoded_as_a_string() {
        use serde::{Serialize, Serializer};
        use std::cell::Cell;
        struct Counted<'a>(&'a Cell<usize>);
        impl Serialize for Counted<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.0.set(self.0.get() + 1);
                ["line\nbreak", "a\"quote"]
                    .repeat(2048)
                    .serialize(serializer)
            }
        }
        let count = Cell::new(0);
        let raw = Box::<RawValue>::encode(Counted(&count)).unwrap();
        let mut wire = Vec::new();
        serde_json::to_writer(
            &mut wire,
            &Response::Success {
                id: json!(17),
                ok: true,
                result: raw,
            },
        )
        .unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(wire["id"], 17);
        assert_eq!(wire["result"][0], "line\nbreak");
        assert_eq!(wire["result"].as_array().unwrap().len(), 4096);
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn stream_envelopes_keep_ids_and_dispatch_value_compatibility() {
        let mut wire = Vec::new();
        let input = b"{\"id\":\"x\",\"method\":\"does_not_exist\"}\n{\n{\"id\":3,\"method\":\"get_disk_cache_settings\"}\n";
        run_stream(&input[..], &mut wire).unwrap();
        let rows: Vec<serde_json::Value> = std::str::from_utf8(&wire)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows[0],
            json!({"id":"x", "ok":false, "error":"Unknown RPC method: does_not_exist"})
        );
        assert_eq!(rows[1]["id"], serde_json::Value::Null);
        assert_eq!(rows[1]["ok"], false);
        assert_eq!(rows[2]["id"], 3);
        assert_eq!(rows[2]["ok"], true);
        assert!(rows[2]["result"]["usedBytes"].is_u64());
        // Other tests write the cache concurrently. Compare a stable dispatch
        // error rather than treating live cache byte counts as a fixed fixture.
        assert_eq!(
            dispatch_raw("does_not_exist", json!({})).unwrap_err(),
            dispatch("does_not_exist", json!({})).unwrap_err(),
        );
    }
}
