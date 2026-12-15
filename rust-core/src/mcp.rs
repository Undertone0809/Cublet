//! Local, newline-delimited MCP. Expensive work belongs to bounded job workers.
use crate::{agent_cleanup::AgentCleanup, agent_scan::AgentScanSession};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    shared_cache: bool,
    cleanup_enabled: bool,
    scans: Arc<AgentScanSession>,
    cleanup: AgentCleanup,
    refreshed: HashMap<String, Value>,
    executing: Vec<String>,
    goal_verifications: HashMap<String, Arc<Mutex<Value>>>,
    applications: Option<crate::application_mcp::ApplicationSession>,
    cleanup_executions: HashMap<String, String>,
    cleanup_goals: HashMap<String, String>,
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
fn tools(cleanup: bool) -> Vec<Value> {
    let job = json!({"type":"string","minLength":1,"maxLength":4096});
    let path = json!({"type":"string","minLength":1,"maxLength":4096});
    let offset = json!({"type":"integer","minimum":0,"maximum":1000000,"default":0});
    let limit = json!({"type":"integer","minimum":1,"maximum":200,"default":50});
    let source = json!({"type":"string","enum":["baseline","current"]});
    let mut result = vec![
        tool("storage_status", "Read filesystem free space and session capacity. Directory allocation is an estimate, not reclaimable physical bytes.", json!({}), &[], json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
        tool("scan", "Return a job immediately. Restore retained same-policy baseline in background, then audit the requested scope. Repeated calls reuse an active job. Start with the smallest useful scope; refresh=false also reuses a completed job. Fresh audits still walk all scoped metadata. Poll every 0.5–2 seconds, then back off.", json!({"path":path,"allowProtected":{"type":"boolean","default":false},"refresh":{"type":"boolean","default":true},"mode":{"type":"string","enum":["auto","full"],"default":"auto"}}), &[], json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false})),
        tool("scan_poll", "Read bounded job progress and largest measured rows without waiting for the scan. The baseline is historical; current partial rows are observations. Never infer absence from incomplete coverage.", json!({"jobId":job,"offset":offset,"limit":limit}), &["jobId"], json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
        tool("scan_view", "Browse a measured directory from this job's baseline or current generation. Does not initiate a recursive scan. Cached layer restoration may read its compact index.", json!({"jobId":job,"path":path,"source":source,"offset":offset,"limit":limit}), &["jobId","path"], json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
        tool("scan_list", "Page live immediate children for candidate discovery without a recursive walk. File allocation can be hard-linked. Directory summaries carry source freshness. Names and sizes never authorize cleanup.", json!({"jobId":job,"path":path,"source":source,"afterPath":path,"limit":limit}), &["jobId","path"], json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
        tool("scan_growth", "Compare retained complete same-policy measurements. Growth is endpoint allocation, not disk free-space recovery. Historical queries do not start live scans.", json!({"jobId":job,"path":path,"baselineId":job,"offset":offset,"limit":limit}), &["jobId"], json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
        tool("scan_history", "List this scope's retained complete measurement identities and real times. Partial scans never become completed history.", json!({"jobId":job,"offset":offset,"limit":limit}), &["jobId"], json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
        tool("scan_cancel", "Request cancellation of this session's audit while preserving its usable historical baseline.", json!({"jobId":job}), &["jobId"], json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
        tool("cleanup_preview", "Plan explicit rebuildable Rust target or Go build-cache contents asynchronously. This is a read-only preview. Explain rebuilding cost and obtain user authorization for the exact scope before execute. Poll cleanup_status. Huge/inaccessible/in-use trees return a specific limitation. Sources, module downloads and application data are outside these providers.", json!({"kind":{"type":"string","enum":["rust_target","go_build_cache"]},"path":path}), &["kind","path"], json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false})),
        tool("cleanup_status", "Read cleanup preview or durable execution receipt. Reports allocated estimates separately from signed observed volume delta. Concurrent writes can outweigh deletion. Successful/partial execution schedules a fresh scoped scan while retaining history.", json!({"jobId":job}), &["jobId"], json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false})),
        tool("cleanup_cancel", "Request cooperative cancellation and preserve any partial execution receipt. Read cleanup_status for the final result.", json!({"jobId":job}), &["jobId"], json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
    ];
    if cleanup {
        result.push(tool("cleanup_execute", "Permanently delete only the server-held short-lived plan after user authorization for that cache scope. --allow-cleanup enables this capability; it does not supply user intent. Returns immediately, then poll cleanup_status. Retrying the same plan returns its existing operation instead of deleting again. Cancellation/deadline can leave a partial receipt.", json!({"planId":job}), &["planId"], json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false})));
    }
    if cfg!(target_os = "macos") {
        result.extend([
            tool("search_applications", "Find independently installed application bundles and their copies. This is read-only. Use exact paths to tell copies apart.", json!({"query":{"type":"string","maxLength":256},"refresh":{"type":"boolean"},"offset": offset,"limit":limit}), &[], json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
            tool("get_cleanup_disposition", "Read the effective Cublet cleanup mode shared with desktop Settings.", json!({}), &[], json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})),
            tool("preview_app_uninstall", "Review these exact standalone bundles and related files. Read-only. After a partial operation, pass its retryPlanId to review previously selected failed items again.", json!({"paths":{"type":"array","minItems":1,"maxItems":20,"items":{"type":"string","maxLength":4096}},"retryPlanId":{"type":"string","minLength":1,"maxLength":64}}), &["paths"], json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false})),
        ]);
        if cleanup {
            result.push(tool("execute_app_uninstall", "Apply the selected item IDs from a current preview only after user authorization for those bundles and any selected related data. Confirm the action mode from that plan. Cublet keeps shared or blocked items. Report per-item failures and actual effects.", json!({
                "planId":job,
                "selectedIds":{"type":"array","minItems":1,"maxItems":2048,"items":{"type":"string","maxLength":64}},
                "mode":{"type":"string","enum":["permanent","trash"]},
                "confirmed":{"type":"boolean"}
            }), &["planId","selectedIds","mode","confirmed"], json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false})));
        }
    }
    result
}

const CLEANUP_CLIENT_FLOW: &str = "For an authorized space task, scope may contain multiple/nested repositories and need not itself be Git/Cargo. Call reclaim_space directly with the desired total available bytes, including requested working margin. Native code owns exact checks and verification for its deletion footprint. Poll only for poll_cleanup_status. At report_result relay observed space, actual effects and retained notices; routine parent-Git preflight, group audits or child-plan reconstruction are not prerequisites. Broader independent audit remains valid when explicitly requested by the user or a critical review action requires it. protectionEvidence reports actual phase-specific Git provenance and link/source exclusion events; metadata rechecks are not fresh full-index reads. executionEvidence is guard enforcement, not whole-tree hashing or concurrent source immutability. effects samples at most4 actual children; its durable locator covers all children. Deleted allocation differs from observed signed volume change. verification is optional history refresh. Space is a point-in-time observation; future writes can consume it.";

fn cleanup_tools(enabled: bool) -> Vec<Value> {
    let operation = json!({"type":"string","minLength":1,"maxLength":128});
    let wait = json!({"type":"integer","minimum":0,"maximum":2000,"default":2000});
    let mut result=vec![tool("cleanup_status","Poll native work; at report_result relay actual space/effects/retentions. Native verification covers its deletion footprint. Broader independent audit is valid when explicitly requested by the user or critical review requires it. cancel retains partial effects/recovery; optional history is separate.",json!({"operationId":operation,"waitMs":wait,"cancel":{"type":"boolean","default":false}}),&["operationId"], json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false}))];
    if enabled {
        result.insert(0,tool("reclaim_space","Run native guarded space recovery directly in the authorized scope. Native code discovers providers, checks/executes exact artifacts and verifies actual space; active/unknown inputs are retained. Rebuilds regenerate outputs. Poll for poll_cleanup_status; relay report_result with effects/retentions. Broader independent audit is valid when explicitly requested by the user or critical review requires it.",json!({"scope":{"type":"string","minLength":1,"maxLength":4096,"description":"Authorized directory, possibly a container of multiple/nested repositories; it need not be Git/Cargo. Native discovery needs no parent-Git preflight."},"targetAvailableBytes":{"type":"integer","minimum":1,"description":"Desired total available bytes on the scope volume, including requested working margin for known ongoing writes. Stops at the observed target; this point-in-time readback does not guarantee future headroom."},"providers":{"type":"array","items":{"type":"string","enum":["rust_target","go_build_cache"]},"minItems":1,"maxItems":2,"default":["rust_target"]},"waitMs":wait}),&["scope","targetAvailableBytes"], json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false})));
    }
    result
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
fn string(args: &Value, key: &str) -> Option<String> {
    args[key].as_str().map(str::to_owned)
}
fn page(args: &Value) -> (usize, usize) {
    (
        args["offset"].as_u64().unwrap_or(0) as usize,
        args["limit"].as_u64().unwrap_or(50) as usize,
    )
}

fn active_cleanup(value: &Value) -> bool {
    !matches!(
        value["state"].as_str(),
        Some("ready" | "completed" | "partial" | "cancelled" | "failed" | "interrupted")
    )
}

fn goal_replay_key(args: &Value) -> String {
    let mut providers: Vec<&str> = args["providers"]
        .as_array()
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .unwrap_or_else(|| vec!["rust_target"]);
    providers.sort_unstable();
    providers.dedup();
    json!([args["scope"], args["targetAvailableBytes"], providers]).to_string()
}
impl Server {
    fn call(&mut self, name: &str, args: Value) -> Result<Value, String> {
        let definitions = if self.cleanup_profile {
            cleanup_tools(self.cleanup_enabled)
        } else {
            tools(self.cleanup_enabled)
        };
        let definition = definitions
            .iter()
            .find(|tool| tool["name"] == name)
            .ok_or("Unknown or disabled tool")?;
        validate_arguments(definition, &args)?;
        if self.cleanup_profile {
            let value = match name {
                "reclaim_space" => {
                    let key = goal_replay_key(&args);
                    self.cleanup_goals.retain(|_, id| {
                        self.cleanup
                            .status(id)
                            .is_ok_and(|value| active_cleanup(&value))
                    });
                    if let Some(id) = self.cleanup_goals.get(&key) {
                        // This only observes already-started work. Its confirmed
                        // disposition remains fixed even after Settings changes.
                        self.cleanup
                            .goal_status(id, args["waitMs"].as_u64().unwrap_or(2000), false)
                    } else {
                        crate::cleanup_disposition::require_space_reclaim_mode()?;
                        let scans = self.scans.clone();
                        let scope = args["scope"].as_str().unwrap().to_owned();
                        let value = self.cleanup.reclaim_with_before(&args, move || {
                            scans.settle_before_cleanup(&scope)?;
                            crate::macdisk::agent_cleanup_audit_lease()
                        })?;
                        if let Some(id) = value["operationId"].as_str() {
                            self.cleanup_goals.insert(key, id.to_owned());
                        }
                        Ok(value)
                    }
                }
                "cleanup_status" => self.cleanup.goal_status(
                    args["operationId"].as_str().unwrap(),
                    args["waitMs"].as_u64().unwrap_or(2000),
                    args["cancel"].as_bool().unwrap_or(false),
                ),
                _ => Err("Unknown compact tool".into()),
            }?;
            return self
                .goal_verification(value, args["cancel"].as_bool().unwrap_or(false))
                .map(history_purpose);
        }
        let job = args["jobId"].as_str().unwrap_or_default();
        let (offset, limit) = page(&args);
        match name {
            "storage_status" => {
                let mut status = self.scans.storage_status()?;
                status["cacheMode"] = json!(if self.shared_cache {
                    "shared"
                } else {
                    "isolated"
                });
                status["cleanupEnabled"] = json!(self.cleanup_enabled);
                Ok(status)
            }
            "get_cleanup_disposition" => serde_json::to_value(crate::cleanup_disposition::get()?)
                .map_err(|error| error.to_string()),
            "search_applications" | "preview_app_uninstall" | "execute_app_uninstall" => {
                if name == "execute_app_uninstall" && args["confirmed"] != true {
                    return Err("Confirm the exact items and cleanup disposition".into());
                }
                if self.applications.is_none() {
                    self.applications = Some(crate::application_mcp::ApplicationSession::launch()?);
                }
                self.applications
                    .as_mut()
                    .expect("session exists")
                    .call(name, args)
            }
            "scan" => {
                self.executing.retain(|id| {
                    self.cleanup
                        .status(id)
                        .is_ok_and(|v| matches!(v["state"].as_str(), Some("running" | "measuring")))
                });
                if !self.executing.is_empty() {
                    return Err(
                        "Cleanup is active; poll cleanup_status before starting another audit"
                            .into(),
                    );
                }
                self.scans.scan(
                    string(&args, "path"),
                    args["allowProtected"].as_bool().unwrap_or(false),
                    args["refresh"].as_bool().unwrap_or(true),
                    string(&args, "mode"),
                )
            }
            "scan_poll" => self.scans.poll(job, offset, limit),
            "scan_view" => self.scans.view(
                job,
                string(&args, "path").unwrap(),
                string(&args, "source"),
                offset,
                limit,
            ),
            "scan_list" => self.scans.list(
                job,
                string(&args, "path").unwrap(),
                string(&args, "source"),
                string(&args, "afterPath"),
                limit,
            ),
            "scan_growth" => self.scans.growth(
                job,
                string(&args, "path"),
                string(&args, "baselineId"),
                offset,
                limit,
            ),
            "scan_history" => self.scans.history(job, offset, limit),
            "scan_cancel" => self.scans.cancel(job),
            "cleanup_preview" => self.cleanup.preview(&args),
            "cleanup_status" => {
                let mut result = self.cleanup.status(job)?;
                self.refresh_cleanup(&mut result, job);
                Ok(result)
            }
            "cleanup_execute" => {
                let id = args["planId"].as_str().unwrap();
                if let Some(existing) = self.cleanup_executions.get(id) {
                    // A repeated plan ID can only read this execution receipt;
                    // it cannot create new work under a different disposition.
                    return self.cleanup.status(existing);
                }
                crate::cleanup_disposition::require_space_reclaim_mode()?;
                let preview = self.cleanup.status(id)?;
                let scans = self.scans.clone();
                let path = preview["path"]
                    .as_str()
                    .ok_or("Cleanup scope unavailable")?
                    .to_owned();
                let value = self.cleanup.execute_with_before(id, move || {
                    scans.settle_before_cleanup(&path)?;
                    crate::macdisk::agent_cleanup_audit_lease()
                })?;
                if let Some(id) = value["jobId"].as_str() {
                    self.cleanup_executions
                        .retain(|_, job| self.cleanup.status(job).is_ok());
                    self.cleanup_executions
                        .insert(args["planId"].as_str().unwrap().to_owned(), id.to_owned());
                    if !self.executing.iter().any(|existing| existing == id) {
                        self.executing.push(id.to_owned());
                    }
                }
                Ok(value)
            }
            "cleanup_cancel" => self.cleanup.cancel(job),
            _ => Err("Unknown tool".into()),
        }
    }
    fn goal_verification(&mut self, mut value: Value, cancel: bool) -> Result<Value, String> {
        let Some(operation) = value["operationId"].as_str().map(str::to_owned) else {
            return Ok(value);
        };
        if !matches!(
            value["state"].as_str(),
            Some("completed" | "partial" | "failed" | "cancelled" | "interrupted")
        ) || value["deletedFiles"].as_u64().unwrap_or(0) == 0
        {
            return Ok(value);
        }
        if cancel || value["state"] == "cancelled" {
            if let Some(state) = self.goal_verifications.get(&operation) {
                if let Ok(mut tracker) = state.lock() {
                    tracker["cancelRequested"] = json!(true);
                    if let Some(id) = tracker["scanJobId"].as_str() {
                        let _ = self.scans.cancel(id);
                    }
                    tracker["state"] = json!("cancelled");
                    tracker["fresh"] = json!(false);
                    value["verification"] = tracker.clone();
                }
            } else {
                value["verification"] = json!({"verificationId":format!("verify-{operation}"),"state":"cancelled","fresh":false,"reason":"Cancellation preserved historical baseline; no background audit scheduled"});
            }
            return Ok(value);
        }
        let retry = self
            .goal_verifications
            .get(&operation)
            .and_then(|s| s.lock().ok())
            .is_some_and(|s| {
                s["state"] == "deferred"
                    && s["retryWhenHeadroomAvailable"] == true
                    && verification_headroom_safe(&value)
            });
        if retry {
            self.goal_verifications.remove(&operation);
        }
        if !self.goal_verifications.contains_key(&operation) {
            if self.goal_verifications.len() >= 32 {
                let expired = self
                    .goal_verifications
                    .keys()
                    .find(|id| self.cleanup.status(id).is_err())
                    .cloned();
                let deferred = || {
                    self.goal_verifications
                        .iter()
                        .find(|(_, state)| state.lock().is_ok_and(|s| s["state"] == "deferred"))
                        .map(|(id, _)| id.clone())
                };
                if let Some(key) = expired.or_else(deferred) {
                    self.goal_verifications.remove(&key);
                } else {
                    value["verification"] = json!({"verificationId":format!("verify-{operation}"),"state":"deferred","fresh":false,"reason":"Verification capacity in use; historical baseline retained"});
                    return Ok(value);
                }
            }
            let state = Arc::new(Mutex::new(
                json!({"verificationId":format!("verify-{operation}"),"state":"pending","fresh":false}),
            ));
            self.goal_verifications
                .insert(operation.clone(), state.clone());
            let scans = self.scans.clone();
            let cleanup = self.cleanup.clone();
            let operation = operation.clone();
            let scope = value["scope"].as_str().map(str::to_owned).or_else(|| {
                self.cleanup
                    .status(&operation)
                    .ok()
                    .and_then(|v| v["scope"].as_str().map(str::to_owned))
            });
            let Some(scope) = scope else {
                value["verification"] = json!({"verificationId":format!("verify-{operation}"),"state":"deferred","fresh":false,"reason":"Goal scope evidence unavailable for audit; returned space observation retained"});
                return Ok(value);
            };
            std::thread::spawn(move || {
                run_goal_verification(scans, cleanup, operation, scope, state)
            });
        }
        if let Some(state) = self.goal_verifications.get(&operation) {
            value["verification"] = state
                .lock()
                .map_err(|_| "Verification state unavailable")?
                .clone();
        }
        Ok(value)
    }
    fn refresh_cleanup(&mut self, result: &mut Value, job: &str) {
        if let Some(verification) = self.refreshed.get(job) {
            result["verificationScan"] = verification.clone();
            return;
        }
        if result["operation"] == "execute"
            && (result["deletedFiles"].as_u64().unwrap_or(0) > 0
                || result["recoveryFiles"].as_u64().unwrap_or(0) > 0)
            && matches!(
                result["state"].as_str(),
                Some("completed" | "partial" | "cancelled" | "failed" | "interrupted")
            )
        {
            if let Some(path) = result["path"].as_str() {
                match self.scans.refresh_after_cleanup(path) {
                    Ok(mut verification) if verification.get("jobId").is_none() => {
                        verification["retryOnNextStatus"] = json!(true);
                        result["verificationScan"] = verification;
                    }
                    Ok(verification) => {
                        if self.refreshed.len() >= 32 {
                            if let Some(key) = self.refreshed.keys().next().cloned() {
                                self.refreshed.remove(&key);
                            }
                        }
                        self.refreshed.insert(job.to_owned(), verification.clone());
                        result["verificationScan"] = verification;
                    }
                    Err(e) => {
                        result["verificationScan"] = json!({"error":e,"retryOnNextStatus":true})
                    }
                }
            }
        }
    }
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
                    "instructions":if self.cleanup_profile {CLEANUP_CLIENT_FLOW} else {"Start with storage_status and a scoped scan. scan returns immediately; poll with backoff, browse cached baseline while auditing. Cache is historical until verified. A fresh audit traverses scoped metadata. Cancel work when enough evidence exists. Select large rebuildable scopes, plan once and execute once with user authorization, then read signed df receipts. Do not repeatedly rescan unchanged scopes or claim directory allocation as recovered space."}}),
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
                Ok(
                    json!({"tools":if self.cleanup_profile {cleanup_tools(self.cleanup_enabled)} else {tools(self.cleanup_enabled)},
                           "_meta":{"cc.cublet/serverVersion":server_version()}}),
                )
            }
            "tools/call" => {
                let Some(name) = params["name"].as_str() else {
                    return Some(error(id, -32602, "Missing tool name"));
                };
                let called = self.call(name, params.get("arguments").cloned().unwrap_or(json!({})));
                Ok(match called {
                    Ok(value) if self.cleanup_profile => compact_goal_result(value),
                    Ok(value) => {
                        json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":false})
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

// Reserve the largest supported cache publication envelope plus metadata room.
fn history_purpose(mut value: Value) -> Value {
    if value["verification"].is_object() {
        value["verification"]["purpose"] = json!("optional_history_refresh");
        value["verification"]["requiredForCleanupCompletion"] = json!(false);
        value["verification"]["freshAppliesTo"] = json!("history_generation");
    }
    value
}
fn compact_goal_result(value: Value) -> Value {
    let wrap = |value: &Value| json!({"content":[{"type":"text","text":value.to_string()}],"isError":false});
    let result = wrap(&value);
    if result.to_string().len() <= 8192 {
        return result;
    }
    // Share the native receipt budget so both paths preserve all critical fields.
    let mut small = AgentCleanup::budget_goal_receipt(&value);
    if value["verification"].is_object() {
        let v = &value["verification"];
        small["verification"] = json!({"verificationId":v["verificationId"].as_str().unwrap_or("").chars().take(64).collect::<String>(),"state":v["state"].as_str().unwrap_or("unknown").chars().take(32).collect::<String>(),"fresh":v["fresh"].as_bool(),"purpose":"optional_history_refresh","requiredForCleanupCompletion":false,"freshAppliesTo":"history_generation"});
    }
    wrap(&small)
}

// A tight goal is explicitly deferred rather than spent on a new broad audit.
const VERIFICATION_RESERVE: u64 = (512 + 16) * 1024 * 1024;
fn verification_headroom_safe(value: &Value) -> bool {
    value["durabilityIncomplete"] != true
        && value["recovery"]["files"].as_u64().unwrap_or(0) == 0
        && value["availableBytes"]
            .as_u64()
            .zip(value["targetAvailableBytes"].as_u64())
            .is_some_and(|(available, target)| {
                available.saturating_sub(target) >= VERIFICATION_RESERVE
            })
}
fn run_goal_verification(
    scans: Arc<AgentScanSession>,
    cleanup: AgentCleanup,
    operation: String,
    scope: String,
    state: Arc<Mutex<Value>>,
) {
    let update = |change: Value| {
        if let Ok(mut v) = state.lock() {
            if let Some(fields) = change.as_object() {
                for (key, value) in fields {
                    v[key] = value.clone();
                }
            }
        }
    };
    let result = (|| -> Result<(), String> {
        cleanup.verification_publication_barrier()?;
        if state.lock().is_ok_and(|v| v["cancelRequested"] == true) {
            return Ok(());
        }
        let before = cleanup.goal_status(&operation, 0, false)?;
        if !verification_headroom_safe(&before) {
            update(
                json!({"state":"deferred","fresh":false,"reason":"Preserving requested headroom; historical baseline retained. Background audit needs publication reserve.","requiredSurplusBytes":VERIFICATION_RESERVE,"retryWhenHeadroomAvailable":true}),
            );
            return Ok(());
        }
        let job = scans.refresh_after_cleanup(&scope)?;
        let Some(id) = job["jobId"].as_str().map(str::to_owned) else {
            update(
                json!({"state":"deferred","fresh":false,"reason":"Another scope is auditing; historical baseline retained","retryWhenHeadroomAvailable":true}),
            );
            return Ok(());
        };
        update(json!({"state":"running","scanJobId":id,"fresh":false}));
        if state.lock().is_ok_and(|v| v["cancelRequested"] == true) {
            let _ = scans.cancel(&id);
            update(json!({"state":"cancelled","fresh":false}));
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(600);
        loop {
            let progress = scans.poll(&id, 0, 1)?;
            match progress["status"].as_str() {
                Some("complete") => {
                    update(
                        json!({"state":"complete","fresh":progress["current"]["freshness"]=="verified","baselineScanId":progress["baseline"]["scanId"],"currentScanId":progress["current"]["scanId"]}),
                    );
                    return Ok(());
                }
                Some("failed" | "cancelled") => {
                    update(
                        json!({"state":progress["status"],"fresh":false,"reason":"Verification did not complete; historical baseline retained"}),
                    );
                    return Ok(());
                }
                _ => {}
            }
            let current = cleanup.goal_status(&operation, 0, false)?;
            if current["availableBytes"]
                .as_u64()
                .zip(current["targetAvailableBytes"].as_u64())
                .is_some_and(|(available, target)| {
                    available < target.saturating_add(16 * 1024 * 1024)
                })
                || Instant::now() >= deadline
            {
                let _ = scans.cancel(&id);
                update(
                    json!({"state":"deferred","fresh":false,"reason":"Verification stopped to preserve headroom/deadline; historical baseline retained","retryWhenHeadroomAvailable":true}),
                );
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })();
    if let Err(error) = result {
        update(
            json!({"state":"failed","fresh":false,"error":error.chars().take(180).collect::<String>()}),
        );
    }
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
        shared_cache,
        cleanup_enabled,
        scans: Arc::new(AgentScanSession::new()),
        cleanup,
        refreshed: HashMap::new(),
        executing: Vec::new(),
        goal_verifications: HashMap::new(),
        applications: None,
        cleanup_executions: HashMap::new(),
        cleanup_goals: HashMap::new(),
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
                    || server.scans.has_background_work()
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
    let root = if cfg!(any(debug_assertions, feature = "benchmark")) {
        std::env::var_os("MSM_DISK_CACHE_ROOT").map(std::path::PathBuf::from)
    } else {
        None
    }
    .or_else(dirs::cache_dir)
    .ok_or("Cannot locate cache directory")?;
    let cache = root.join("com.zeeland.codex-storage-manager/agent-disk-scans");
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
    use std::fs;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::thread::{self, JoinHandle};

    #[test]
    fn annotations_match_each_profile_and_capability() {
        let standard = [
            ("storage_status", [true, false, true, false]),
            ("scan", [false, false, false, false]),
            ("scan_poll", [true, false, true, false]),
            ("scan_view", [true, false, true, false]),
            ("scan_list", [true, false, true, false]),
            ("scan_growth", [true, false, true, false]),
            ("scan_history", [true, false, true, false]),
            ("scan_cancel", [false, false, true, false]),
            ("cleanup_preview", [false, false, false, false]),
            ("cleanup_status", [false, false, false, false]),
            ("cleanup_cancel", [false, false, true, false]),
        ];
        let applications = [
            ("search_applications", [true, false, true, false]),
            ("get_cleanup_disposition", [true, false, true, false]),
            ("preview_app_uninstall", [false, false, false, false]),
        ];
        let compact_status = ("cleanup_status", [false, false, false, false]);
        let mut distinct = std::collections::HashSet::new();
        for enabled in [false, true] {
            let mut expected = Vec::from(standard);
            if enabled {
                expected.push(("cleanup_execute", [false, true, true, false]));
            }
            if cfg!(target_os = "macos") {
                expected.extend(applications);
                if enabled {
                    expected.push(("execute_app_uninstall", [false, true, true, false]));
                }
            }
            let mut compact = vec![compact_status];
            if enabled {
                compact.push(("reclaim_space", [false, true, false, false]));
            }
            for (definitions, expected) in [
                (tools(enabled), expected),
                (cleanup_tools(enabled), compact),
            ] {
                let mut expected: HashMap<_, _> = expected.into_iter().collect();
                for tool in definitions {
                    let name = tool["name"].as_str().unwrap();
                    distinct.insert(name.to_owned());
                    let hints = expected
                        .remove(name)
                        .unwrap_or_else(|| panic!("unexpected or duplicate tool {name}"));
                    let annotations = tool["annotations"].as_object().unwrap();
                    assert_eq!(annotations.len(), 4, "{name}: {annotations:?}");
                    for (key, hint) in [
                        "readOnlyHint",
                        "destructiveHint",
                        "idempotentHint",
                        "openWorldHint",
                    ]
                    .into_iter()
                    .zip(hints)
                    {
                        assert!(annotations[key].is_boolean(), "{name}.{key}");
                        assert_eq!(annotations[key], hint, "{name}.{key}");
                    }
                }
                assert!(
                    expected.is_empty(),
                    "missing tool definitions: {expected:?}"
                );
            }
        }
        assert_eq!(
            distinct.len(),
            if cfg!(target_os = "macos") { 17 } else { 13 }
        );
    }

    #[test]
    fn execution_and_application_schemas_validate_without_running_actions() {
        let standard = tools(true);
        let compact = cleanup_tools(true);
        let mut cases = vec![
            (
                &standard,
                "cleanup_execute",
                json!({"planId":"fixture"}),
                json!({"planId":""}),
                "planId",
            ),
            (
                &compact,
                "reclaim_space",
                json!({"scope":"/fixture","targetAvailableBytes":1}),
                json!({"scope":"/fixture","targetAvailableBytes":0}),
                "targetAvailableBytes (expected integer >= 1)",
            ),
            (
                &compact,
                "cleanup_status",
                json!({"operationId":"fixture","waitMs":0,"cancel":true}),
                json!({"operationId":"fixture","cancel":1}),
                "cancel",
            ),
        ];
        if cfg!(target_os = "macos") {
            cases.extend([
                (&standard, "search_applications", json!({"query":"fixture","refresh":true,"limit":1}), json!({"refresh":"true"}), "refresh"),
                (&standard, "preview_app_uninstall", json!({"paths":["/fixture/Test.app"]}), json!({"paths":[]}), "paths"),
                (&standard, "execute_app_uninstall", json!({"planId":"fixture","selectedIds":["app"],"mode":"trash","confirmed":true}), json!({"planId":"fixture","selectedIds":["app"],"mode":"archive","confirmed":true}), "mode"),
            ]);
        }
        for (definitions, name, valid, invalid, key) in cases {
            let definition = definitions
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap();
            assert_eq!(validate_arguments(definition, &valid), Ok(()), "{name}");
            assert_eq!(
                validate_arguments(definition, &invalid),
                Err(format!("Invalid argument {key}")),
                "{name}"
            );
        }
    }

    struct ToolFixture(PathBuf);

    impl ToolFixture {
        fn new() -> Self {
            let unique = crate::cleanup_disposition::nonce().unwrap();
            let root = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("cublet-mcp-unit-{unique}"));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for ToolFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read_child_pipe(mut pipe: impl Read + Send + 'static) -> JoinHandle<io::Result<Vec<u8>>> {
        thread::spawn(move || {
            let mut output = Vec::new();
            pipe.read_to_end(&mut output)?;
            Ok(output)
        })
    }

    fn wait_for_tool(mut read: impl FnMut() -> Value, state_key: &str, active: &[&str]) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let value = read();
            if !active.contains(&value[state_key].as_str().unwrap()) {
                return value;
            }
            assert!(Instant::now() < deadline, "tool still active: {value}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn scoped_tool_handlers_use_only_fixture_data() {
        const FIXTURE: &str = "CUBLET_MCP_UNIT_FIXTURE";
        const FIXTURE_NONCE: &str = "CUBLET_MCP_UNIT_FIXTURE_NONCE";
        const MARKER: &str = ".cublet-mcp-unit-fixture";
        let child_root = std::env::var_os(FIXTURE)
            .map(PathBuf::from)
            .zip(std::env::var(FIXTURE_NONCE).ok())
            .and_then(|(root, nonce)| {
                let marker = root.join(MARKER);
                let matches = !nonce.is_empty()
                    && fs::symlink_metadata(&marker)
                        .is_ok_and(|meta| meta.is_file() && meta.len() == nonce.len() as u64)
                    && fs::read_to_string(marker).is_ok_and(|contents| contents == nonce);
                matches.then_some(root)
            });
        let Some(root) = child_root else {
            // The native scanner and settings resolve home/cache through process-wide
            // state. Isolate that state even when the test harness runs in parallel.
            let fixture = ToolFixture::new();
            let nonce = crate::cleanup_disposition::nonce().unwrap();
            fs::write(fixture.0.join(MARKER), &nonce).unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "mcp::tests::scoped_tool_handlers_use_only_fixture_data",
                    "--test-threads=1",
                ])
                .env(FIXTURE, &fixture.0)
                .env(FIXTURE_NONCE, &nonce)
                .env("HOME", &fixture.0)
                .env("TMPDIR", &fixture.0)
                .env("MSM_DISK_CACHE_ROOT", fixture.0.join("cache"))
                .env("XDG_DATA_HOME", fixture.0.join("data"))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let stdout = read_child_pipe(child.stdout.take().unwrap());
            let stderr = read_child_pipe(child.stderr.take().unwrap());
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    result => {
                        let _ = child.kill();
                        child.wait().unwrap();
                        if let Err(error) = result {
                            panic!("could not wait for MCP fixture child: {error}");
                        }
                        panic!("MCP fixture child timed out after 20 seconds");
                    }
                }
            };
            let stdout = stdout.join().unwrap().unwrap();
            let stderr = stderr.join().unwrap().unwrap();
            assert!(
                status.success() && String::from_utf8_lossy(&stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
            return;
        };
        let project = root.join("project");
        let target = project.join("target");
        let artifact = target.join("debug/deps/fixture.rlib");
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='0.0.0'\n",
        )
        .unwrap();
        fs::write(&artifact, b"fixture").unwrap();
        let mut server = Server {
            cleanup_profile: false,
            initialized: false,
            ready: false,
            shared_cache: false,
            cleanup_enabled: false,
            scans: Arc::new(AgentScanSession::new()),
            cleanup: AgentCleanup::new(root.join("journal"), false).unwrap(),
            refreshed: HashMap::new(),
            executing: Vec::new(),
            goal_verifications: HashMap::new(),
            applications: None,
            cleanup_executions: HashMap::new(),
            cleanup_goals: HashMap::new(),
        };
        let status = server.call("storage_status", json!({})).unwrap();
        assert_eq!(status["overview"]["capacity"]["path"], json!(root));
        assert_eq!(status["retainedJobs"], 0);
        assert_eq!(status["cleanupEnabled"], false);
        let scan_args = json!({"path":target,"allowProtected":true});
        let scan = server.call("scan", scan_args.clone()).unwrap();
        let job_args = json!({"jobId":scan["jobId"],"limit":1});
        let complete = wait_for_tool(
            || server.call("scan_poll", job_args.clone()).unwrap(),
            "status",
            &["loadingCache", "starting", "running", "cancelling"],
        );
        assert_eq!(complete["status"], "complete", "{complete}");
        assert_eq!(complete["current"]["roots"], json!([target]));
        assert_eq!(complete["current"]["entries"].as_array().unwrap().len(), 1);
        let view_args = json!({"jobId":scan["jobId"],"path":target,"source":"current","limit":1});
        let view = server.call("scan_view", view_args.clone()).unwrap();
        assert_eq!(view["scanId"], complete["current"]["scanId"]);
        assert_eq!(view["viewPath"], json!(target));
        let list = server.call("scan_list", view_args).unwrap();
        assert_eq!(list["entries"][0]["name"], "debug");
        let history = server.call("scan_history", job_args.clone()).unwrap();
        assert!(history["current"]["id"].is_string(), "{history}");
        let growth = server.call("scan_growth", job_args).unwrap();
        assert_eq!(growth["status"], "no-baseline", "{growth}");
        assert_eq!(growth["currentId"], history["current"]["id"]);
        let mut reuse_args = scan_args;
        reuse_args["refresh"] = json!(false);
        let same = server.call("scan", reuse_args).unwrap();
        assert_eq!(same["jobId"], scan["jobId"]);
        let cancel_args = json!({"jobId":scan["jobId"]});
        for _ in 0..2 {
            let cancel = server.call("scan_cancel", cancel_args.clone()).unwrap();
            assert_eq!(cancel["status"], "complete");
            assert_eq!(cancel["cancelRequested"], false);
        }
        let preview_args = json!({"kind":"rust_target","path":target});
        let preview = server
            .call("cleanup_preview", preview_args.clone())
            .unwrap();
        assert_eq!(preview["state"], "planning");
        let cleanup_args = json!({"jobId":preview["jobId"]});
        let ready = wait_for_tool(
            || server.call("cleanup_status", cleanup_args.clone()).unwrap(),
            "state",
            &["planning"],
        );
        assert_eq!(ready["state"], "ready", "{ready}");
        assert_eq!(ready["planId"], preview["jobId"]);
        assert_eq!(ready["plannedFiles"], 1);
        let second = server.call("cleanup_preview", preview_args).unwrap();
        assert_ne!(second["jobId"], preview["jobId"]);
        let second_args = json!({"jobId":second["jobId"]});
        let cancel = server.call("cleanup_cancel", second_args.clone()).unwrap();
        if cancel["state"] == "planning" {
            assert_eq!(cancel["cancellationRequested"], true);
        }
        let finished = wait_for_tool(
            || server.call("cleanup_status", second_args.clone()).unwrap(),
            "state",
            &["planning"],
        );
        assert!(
            matches!(finished["state"].as_str(), Some("ready" | "cancelled")),
            "{finished}"
        );
        assert_eq!(
            server.call("cleanup_cancel", second_args).unwrap(),
            finished
        );
        assert_eq!(fs::read(artifact).unwrap(), b"fixture");

        assert_eq!(
            server
                .call("cleanup_execute", json!({"planId":ready["planId"]}))
                .unwrap_err(),
            "Unknown or disabled tool"
        );
        if cfg!(target_os = "macos") {
            assert_eq!(
                server.call("get_cleanup_disposition", json!({})).unwrap(),
                json!({"mode":"permanent","revision":"default"})
            );
            let saved =
                crate::cleanup_disposition::set(crate::cleanup_disposition::Mode::Trash).unwrap();
            assert_eq!(
                server.call("get_cleanup_disposition", json!({})).unwrap(),
                json!({"mode":"trash","revision":saved.revision})
            );
            server.cleanup_enabled = true;
            assert_eq!(server.call("execute_app_uninstall", json!({"planId":"unused","selectedIds":["app"],"mode":"trash","confirmed":false})).unwrap_err(), "Confirm the exact items and cleanup disposition");
        }
        server.cleanup_profile = true;
        assert_eq!(
            server
                .call(
                    "cleanup_status",
                    json!({"operationId":ready["planId"],"waitMs":0})
                )
                .unwrap_err(),
            "operationId does not identify a goal operation"
        );
    }

    #[test]
    fn goal_replay_identity_ignores_poll_wait_but_preserves_scope_target_and_providers() {
        let first = json!({"scope":"/fixture","targetAvailableBytes":1,"waitMs":0});
        assert_eq!(
            goal_replay_key(&first),
            goal_replay_key(
                &json!({"scope":"/fixture","targetAvailableBytes":1,"providers":["rust_target"],"waitMs":2000})
            )
        );
        for changed in [
            json!({"scope":"/other","targetAvailableBytes":1}),
            json!({"scope":"/fixture","targetAvailableBytes":2}),
            json!({"scope":"/fixture","targetAvailableBytes":1,"providers":["go_build_cache"]}),
        ] {
            assert_ne!(goal_replay_key(&first), goal_replay_key(&changed));
        }
        assert!(active_cleanup(&json!({"state":"running"})));
        for state in ["completed", "partial", "cancelled", "failed", "interrupted"] {
            assert!(!active_cleanup(&json!({"state":state})));
        }
    }

    #[test]
    fn application_tools_are_advanced_and_execution_is_capability_gated() {
        assert!(cleanup_tools(true)
            .iter()
            .all(|tool| tool["name"] != "search_applications"
                && tool["name"] != "execute_app_uninstall"));
        if cfg!(target_os = "macos") {
            assert!(tools(false)
                .iter()
                .any(|tool| tool["name"] == "search_applications"));
            assert!(tools(false)
                .iter()
                .all(|tool| tool["name"] != "execute_app_uninstall"));
            assert!(tools(true)
                .iter()
                .any(|tool| tool["name"] == "execute_app_uninstall"));
        }
    }
    #[test]
    fn schemas_reject_unknown_arguments_and_unbounded_pages() {
        let definitions = tools(false);
        let poll = definitions
            .iter()
            .find(|t| t["name"] == "scan_poll")
            .unwrap();
        assert!(validate_arguments(poll, &json!({"jobId":"one","limit":200})).is_ok());
        for args in [
            json!({"jobId":"one","limit":201}),
            json!({"jobId":"one","limit":0}),
            json!({"jobId":"one","offset":-1}),
            json!({"jobId":"one","command":"rm"}),
            json!({"jobId":null}),
        ] {
            assert!(validate_arguments(poll, &args).is_err());
        }
        assert!(definitions.iter().all(|t| t["name"] != "cleanup_execute"));
        assert!(tools(true).iter().any(|t| t["name"] == "cleanup_execute"));
    }
    #[test]
    fn compact_definitions_expose_only_goal_and_status_and_remain_bounded() {
        let definitions = cleanup_tools(true);
        assert_eq!(definitions.len(), 2);
        assert!(definitions.iter().any(|t| t["name"] == "reclaim_space"));
        assert!(definitions.iter().any(|t| t["name"] == "cleanup_status"));
        assert!(serde_json::to_vec(&definitions).unwrap().len() < 12 * 1024);
        let reclaim = &definitions[0];
        assert!(validate_arguments(reclaim,&json!({"scope":"/fixture","targetAvailableBytes":1,"providers":["rust_target"],"waitMs":2000})).is_ok());
        assert!(validate_arguments(
            reclaim,
            &json!({"scope":"/fixture","targetAvailableBytes":1,"providers":["unknown"]})
        )
        .is_err());
        assert!(validate_arguments(
            reclaim,
            &json!({"scope":"/fixture","targetAvailableBytes":1,"waitMs":2001})
        )
        .is_err());
        assert_eq!(cleanup_tools(false).len(), 1);
    }
    #[test]
    fn optional_history_freshness_never_relabels_completed_space_execution() {
        let completion =
            json!({"spaceGoalVerified":true,"cleanupSettled":true,"nextAction":"report_result"});
        for state in ["pending", "deferred", "running", "failed", "complete"] {
            let value = history_purpose(
                json!({"completion":completion,"verification":{"verificationId":"verify-owned","state":state,"fresh":false}}),
            );
            assert_eq!(value["completion"], completion);
            assert_eq!(value["verification"]["purpose"], "optional_history_refresh");
            assert_eq!(value["verification"]["requiredForCleanupCompletion"], false);
            assert_eq!(
                value["verification"]["freshAppliesTo"],
                "history_generation"
            );
        }
    }
    #[test]
    fn escaped_final_envelope_keeps_completion_and_critical_diagnostics() {
        let completion =
            json!({"spaceGoalVerified":true,"cleanupSettled":false,"nextAction":"review_recovery"});
        let error = "\"\\\n😀".repeat(45);
        let mut value = history_purpose(
            json!({"operationId":"0123456789abcdef0123456789abcdef","state":"partial","phase":"done","goalReached":true,"availableBytes":10,"targetAvailableBytes":1,"completion":completion,"recovery":{"files":2,"operationCount":1,"journalDirectory":"x".repeat(9000)},"durabilityIncomplete":true,"operationInterrupted":true,"cancelRequested":true,"deadlineExceeded":true,"actualSpaceError":"same scope unavailable","journalError":"x".repeat(9000),"errors":vec![error;8],"errorsCount":11,"errorsTruncated":true,"diagnostics":{"candidateRetentionEvents":4,"operationIssueEvents":7,"samples":[{"kind":"operation_issue","code":"execution_interrupted","errorIndex":0}],"detailOperationId":"0123456789abcdef0123456789abcdef"},"verification":{"verificationId":"verify-owned","state":"deferred","fresh":false,"reason":"x".repeat(9000)}}),
        );
        value["effects"] = json!({"available":true,"childCount":36,"settledChildCount":36,"actionCount":36,"deletedFiles":36,"deletedAllocatedBytes":36*4096,"coordinationFilesCreated":36,"recoveryFiles":2,"totalsComplete":false,"detailsDurable":false,"samples":[{"childOperationId":"a".repeat(32),"provider":"rust_target","artifactScopeDisplay":"😀\"\\\n".repeat(3000),"deletedFiles":1}],"truncated":true,"detail":{"operationId":"0123456789abcdef0123456789abcdef","receiptFile":"0123456789abcdef0123456789abcdef.json","field":"childDetails","allChildren":false}});
        let phase = json!({"gitInspected":35,"noMarker":0,"unavailable":1,"notReached":0,"retained":{"hardLinks":2,"symlinks":3,"sourceBoundaries":1,"otherRetentions":2,"gitTrackedEntries":0}});
        value["protectionEvidence"] = json!({"scope":"settled_dispatched_children","state":"incomplete","available":true,"incomplete":true,"detailsDurable":false,"childCount":36,"settledChildCount":36,"missingChildEvidence":0,"plan":phase,"execution":phase,"revalidation":{"attempts":3,"metadataBindingChecks":3,"successfulReloads":0,"failures":1},"samples":[{"childOperationId":"a".repeat(32),"executionGit":{"state":"repository_inspected","display":"😀\"\\\n".repeat(3000)}}],"sampleLimit":2,"truncated":true,"detail":{"operationId":"0123456789abcdef0123456789abcdef","field":"childDetails.protectionEvidence"}});
        let result = compact_goal_result(value);
        assert!(
            result.to_string().len() <= 8192,
            "{}",
            result.to_string().len()
        );
        let receipt: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["effects"]["actionCount"], 36);
        assert_eq!(receipt["effects"]["coordinationFilesCreated"], 36);
        assert_eq!(receipt["effects"]["detailsDurable"], false);
        assert_eq!(receipt["effects"]["truncated"], true);
        assert_eq!(receipt["effects"]["detail"]["field"], "childDetails");
        assert_eq!(
            receipt["protectionEvidence"]["execution"]["gitInspected"],
            35
        );
        assert_eq!(
            receipt["protectionEvidence"]["execution"]["retained"]["otherRetentions"],
            2
        );
        assert_eq!(receipt["protectionEvidence"]["incomplete"], true);
        assert_eq!(receipt["protectionEvidence"]["detailsDurable"], false);
        assert_eq!(receipt["protectionEvidence"]["truncated"], true);
        assert_eq!(
            receipt["protectionEvidence"]["detail"]["field"],
            "childDetails.protectionEvidence"
        );
        assert_eq!(receipt["completion"], completion);
        assert_eq!(receipt["recovery"]["files"], 2);
        assert_eq!(receipt["errorsCount"], 11);
        assert_eq!(receipt["diagnostics"]["operationIssueEvents"], 7);
        for key in [
            "durabilityIncomplete",
            "operationInterrupted",
            "cancelRequested",
            "deadlineExceeded",
        ] {
            assert_eq!(receipt[key], true, "{key}");
        }
        assert!(receipt.get("actualSpaceError").is_some());
        assert!(receipt.get("journalError").is_some());
        assert_eq!(
            receipt["verification"]["purpose"],
            "optional_history_refresh"
        );
        assert_eq!(
            receipt["verification"]["requiredForCleanupCompletion"],
            false
        );
    }

    #[test]
    fn background_verification_preserves_goal_and_requires_a_safe_publication_reserve() {
        let goal = 320 * 1024 * 1024u64;
        assert!(!verification_headroom_safe(
            &json!({"availableBytes":goal+16*1024*1024,"targetAvailableBytes":goal})
        ));
        assert!(verification_headroom_safe(
            &json!({"availableBytes":goal+VERIFICATION_RESERVE,"targetAvailableBytes":goal})
        ));
        assert!(!verification_headroom_safe(
            &json!({"availableBytes":goal+VERIFICATION_RESERVE,"targetAvailableBytes":goal,"durabilityIncomplete":true})
        ));
    }
}
