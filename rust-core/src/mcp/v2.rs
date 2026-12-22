//! Intent-oriented wire surface. One mutation worker per connection.
use super::{inspect, tool, validate_arguments, Server};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STALE_PREVIEW: &str = "call app_uninstall(action='preview', paths=[...]) once, verify items/sizes/mode match what the user previously approved before executing; if anything changed, disclose changes and ask for confirmation again.";

pub(super) fn instructions(cleanup: bool) -> String {
    let intro = if cleanup {
        "This profile supports scoped cache reclamation only."
    } else {
        r#"For explicit triage plus cleanup call disk_reclaim(scope=..., mode="execute", includeTriage=true) ONCE. No separate disk_inspect, preview, post-verification or shell check. For read-only triage or growth call disk_inspect(path=..., mode="triage"|"growth") ONCE. For disk_inspect(mode="triage"), omit refresh to reuse recent large indexes in ~1s. Pass refresh=true only when a fresh live scan is needed. Never run shell du/find/stat to re-verify triage. For growth queries, disk_inspect(mode='growth') already includes exact baselineIso/currentIso timestamps and topGrew deltas—do not run shell stat/find to re-verify. Review unreadable paths and sparse files. L2 requires review. Never manually remove L3 stores. On macOS app_uninstall has a STRICT TWO-TURN RULE. Turn 1 ONLY search + preview, NEVER execute. List cleanup mode and the exact path, bytes and warning for EVERY item in uncheckedSharedData (shared Application Support data), then ask for confirmation. Turn 2 only after confirmation execute with confirmed=true."#
    };
    let recovery = if cleanup {
        String::new()
    } else {
        format!(" For an expired uninstall preview, {STALE_PREVIEW}")
    };
    format!(
        r#"{intro}{recovery} For explicit cache cleanup only call disk_reclaim(scope=..., mode="execute") directly ONCE. Skip preview and do not re-inspect or verify by shell. Execute only with explicit authorization for permanent deletion. If Move to Trash blocks cleanup, explain that Trash does not free space and let the user change Cublet Settings. Never bypass the guard. Batch providers and set a byte goal when appropriate. Resolve relative p fields against root. If still running use job_status with jobId instead of restarting. Report retained targets and errors. Use observedDeltaBytes for actual space changes. Deleted allocation can differ due to snapshots, clones and concurrent writes."#
    )
}

fn reclaim_error(mut error: String) -> String {
    if error.starts_with("Cleanup is set to Move to Trash.") {
        error.push_str(" Do NOT bypass this guard with shell rm -rf or --set-disposition; explain why Move to Trash does not free APFS space and let the user switch Cublet Settings to Permanent deletion.");
    }
    error
}

fn hints(read: bool, destructive: bool) -> Value {
    json!({"readOnlyHint":read,"destructiveHint":destructive,"idempotentHint":read,"openWorldHint":false})
}

impl Server {
    pub(super) fn tools(&self) -> Vec<Value> {
        definitions(self.cleanup_profile, self.cleanup_enabled)
    }

    pub(super) fn call(&mut self, name: &str, mut args: Value) -> Result<Value, String> {
        let defs = self.tools();
        let def = defs
            .iter()
            .find(|d| d["name"] == name)
            .ok_or("Unknown or disabled tool")?;
        validate_arguments(def, &args)?;
        if name == "disk_reclaim"
            && args["includeTriage"] == true
            && (self.cleanup_profile || args["scope"].as_str().is_none())
        {
            return Err("includeTriage: true requires a scope and the default profile with disk_inspect enabled".into());
        }
        // Only a read-only Home preview accepts the exact shorthand. Mutation
        // requests still require an explicit absolute scope.
        if name == "disk_reclaim" && args["mode"] != "execute" && args["scope"] == "~" {
            let home = dirs::home_dir().ok_or("Home unavailable")?;
            args["scope"] = json!(home.to_str().ok_or("Invalid Home path")?);
        }
        for path in args.get("scope").into_iter().chain(args.get("path")) {
            if !Path::new(path.as_str().unwrap()).is_absolute() {
                return Err("Expected absolute paths".into());
            }
        }
        // Resolve before settling scans so the scan and cleanup guards see identical paths.
        let scope = args["scope"].as_str().map(Path::new).map(Path::to_owned);
        for item in args
            .get_mut("paths")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let path = Path::new(item.as_str().unwrap());
            if name == "disk_reclaim"
                && path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err("Path outside scope".into());
            }
            if !path.is_absolute() {
                let base = scope.as_ref().ok_or("Expected absolute paths")?;
                *item = json!(base.join(path));
            }
        }
        match name {
            "job_status" if args["jobId"].as_str().unwrap().starts_with("reclaim-") => {
                self.jobs.status(&args)
            }
            "job_status" if !self.cleanup_profile => inspect::status(&args, self.cleanup_enabled),
            "job_status" => Err("Unknown jobId".into()),
            "disk_inspect" if self.jobs.executing() => {
                Err("Wait for disk_reclaim to finish".into())
            }
            "disk_inspect" => inspect::inspect(&args, self.cleanup_enabled),
            "disk_reclaim" => {
                let execute = args["mode"] == "execute";
                if execute {
                    if !self.cleanup_enabled {
                        return Err("Cleanup disabled".into());
                    }
                    crate::cleanup_disposition::require_space_reclaim_mode()
                        .map_err(reclaim_error)?;
                }
                if args.get("scope").is_none() && args.get("paths").is_none() {
                    return Err("Provide scope or paths".into());
                }
                let triage = (args["includeTriage"] == true).then_some(self.cleanup_enabled);
                self.jobs.start(self.cleanup.clone(), args, execute, triage)
            }
            "app_uninstall" => self.app(args),
            _ => Err("Unknown tool".into()),
        }
    }

    fn app(&mut self, mut args: Value) -> Result<Value, String> {
        let method = match args["action"].as_str() {
            Some("search") => {
                if args.get("limit").is_none() {
                    args["limit"] = json!(15)
                }
                "search_applications"
            }
            Some("preview") => "preview_app_uninstall",
            Some("execute") if self.cleanup_enabled && args["confirmed"] == true => {
                "execute_app_uninstall"
            }
            _ => return Err("Confirm the exact items and cleanup disposition".into()),
        };
        if self.applications.is_none() {
            self.applications = Some(crate::application_mcp::ApplicationSession::launch()?);
        }
        let mut barrier = None;
        let mut result = self
            .applications
            .as_mut()
            .unwrap()
            .call(method, args, |paths| {
                barrier = Some(MutationBarrier::acquire(paths)?);
                Ok(())
            })
            .map_err(|mut error| {
                if method == "execute_app_uninstall" && error == "卸载预览已失效，请重新预览"
                {
                    error.push_str(&format!(" ({STALE_PREVIEW})"));
                }
                error
            })?;
        if method == "search_applications" {
            result["cleanupDisposition"] = json!(crate::cleanup_disposition::get()?.mode);
            for row in result["applications"].as_array_mut().into_iter().flatten() {
                row.as_object_mut().unwrap().retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "path"
                            | "name"
                            | "bundleId"
                            | "version"
                            | "bundleBytes"
                            | "bundleBytesKnown"
                    )
                });
            }
        } else if method == "preview_app_uninstall" {
            compact_preview(&mut result);
        } else if barrier.is_some() {
            publish_mutations(&Value::Null, &mut result);
        }
        Ok(result)
    }
}

// Keep both guards alive through receipt publication. A cached inspection
// decoded concurrently must recheck freshness after it obtains admission.
struct MutationBarrier {
    _lease: Option<Arc<std::fs::File>>,
    _admission: std::sync::MutexGuard<'static, ()>,
}

impl MutationBarrier {
    fn acquire<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Result<Self, String> {
        let admission = inspect::ADMISSION
            .lock()
            .map_err(|_| "Scan admission unavailable")?;
        for path in paths {
            inspect::scans().settle_before_cleanup(path.to_str().ok_or("Invalid cleanup path")?)?;
        }
        Ok(Self {
            _lease: crate::macdisk::agent_cleanup_audit_lease()?,
            _admission: admission,
        })
    }
}

pub(super) fn publish_mutations(args: &Value, receipt: &mut Value) {
    if let Err(error) = inspect::record_cleanup(args, receipt) {
        // Preserve the mutation receipt even if publication failed.
        receipt["freshnessWarning"] = json!(format!("Could not persist cleanup boundary ({error}). Use refresh=true after restarting Cublet."));
    }
}

fn compact_preview(result: &mut Value) {
    let mut shared = vec![];
    for item in result["items"].as_array_mut().into_iter().flatten() {
        if item["defaultChecked"] == false
            && item["evidence"] == "application-name-only"
            && item["path"]
                .as_str()
                .is_some_and(|p| p.contains("/Application Support/"))
        {
            shared.push(json!({"path":item["path"],"bytes":item["bytes"],"warning":"Name match only. May contain shared user data. Leave unchecked unless verified."}));
        }
        item.as_object_mut()
            .unwrap()
            .retain(|k, _| !matches!(k.as_str(), "ownerId" | "name" | "evidenceStrength"));
    }
    result.as_object_mut().unwrap().remove("coverage");
    result["uncheckedSharedData"] = json!(shared);
}

pub(super) fn definitions(cleanup: bool, enabled: bool) -> Vec<Value> {
    let string = json!({"type":"string","minLength":1});
    let boolean = json!({"type":"boolean"});
    let wait = json!({"type":"integer","minimum":0,"maximum":60000,"default":15000});
    let limit = json!({"type":"integer","minimum":1,"maximum":200,"default":15});
    let offset = json!({"type":"integer","minimum":0,"maximum":1000000,"default":0});
    let list = |n| json!({"type":"array","items":{"type":"string"},"minItems":1,"maxItems":n});
    let bytes = json!({"type":"integer","minimum":1});
    let mut tools = vec![];
    if !cleanup {
        tools.push(tool("disk_inspect","Triage a path, browse scan children or compare growth.",json!({
            "path":string,"mode":{"type":"string","enum":["triage","browse","growth"],"default":"triage"},
            "jobId":string,"baselineId":string,"refresh":{"type":"boolean","description":"Triage defaults to recent large indexes. True forces a live scan."},"allowProtected":{"type":"boolean","description":"Home defaults to actual Full Disk Access."},
            "limit":limit,"offset":offset,"waitMs":wait
        }),&[],hints(true,false)));
    }
    let mut modes = vec!["preview"];
    if enabled {
        modes.push("execute")
    }
    tools.push(tool("disk_reclaim","Preview or permanently clean guarded caches. Use absolute paths or paths relative to scope.",json!({
        "mode":{"type":"string","enum":modes,"default":"preview"},"scope":string,"paths":list(32),"includeTriage":{"type":"boolean","default":false},
        "providers":{"type":"array","minItems":1,"maxItems":13,"items":{"type":"string","enum":["rust_target","go_build_cache","xcode_derived_data","homebrew_cache","cargo_cache","npm_cache","pnpm_cache","yarn_cache","bun_cache","pip_cache","uv_cache","cocoapods_cache","gradle_cache"]}},
        "reclaimBytes":bytes,"targetAvailableBytes":bytes,"waitMs":wait
    }),&[],hints(false,enabled)));
    if !cleanup && cfg!(target_os = "macos") {
        modes.insert(0, "search");
        tools.push(tool(
            "app_uninstall",
            "Two-turn required: preview first, ALWAYS disclose exact paths/bytes in uncheckedSharedData and mode, wait for user confirmation, then execute with confirmed=true.",
            json!({
                "action":{"type":"string","enum":modes},"query":{"type":"string"},"refresh":boolean,
                "limit":limit,"offset":offset,
                "paths":list(20),"retryPlanId":string,"planId":string,"selectedIds":list(2048),
                "mode":{"type":"string","enum":["permanent","trash"]},"confirmed":boolean
            }),
            &["action"],
            hints(false, enabled),
        ));
    }
    tools.push(tool("job_status","Wait for or cancel a running job.",json!({"jobId":string,"waitMs":wait,"cancel":{"type":"boolean","default":false},"limit":limit}),&["jobId"],hints(false,false)));
    tools
}

type Receipt = Result<Value, String>;

// The outer job owns the wait budget. Poll the scan in short intervals so
// cancellation reaches it, and never start deletion on a partial snapshot.
fn pre_clean_triage(scope: &Value, enabled: bool, cancel: &AtomicBool) -> Receipt {
    let mut snapshot = inspect::start_inspection(
        &json!({"path":scope,"mode":"triage","limit":12,"waitMs":100}),
        enabled,
        false,
    )?;
    while snapshot["state"] == "running" {
        snapshot = inspect::poll_inspection(
            &json!({"jobId":snapshot["jobId"],"waitMs":100,"cancel":cancel.load(Ordering::Acquire)}),
            enabled,
            false,
        )?;
    }
    if snapshot["state"] != "complete" && !cancel.load(Ordering::Acquire) {
        return Err(format!("Pre-clean triage did not complete: {snapshot}"));
    }
    snapshot
        .as_object_mut()
        .unwrap()
        .retain(|key, _| !matches!(key.as_str(), "root" | "volume" | "cleanupDisposition"));
    Ok(snapshot)
}

struct Job {
    id: String,
    execute: bool,
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<Receipt>>,
    result: Option<Receipt>,
}
#[derive(Default)]
pub(super) struct Jobs {
    next: u64,
    recent: VecDeque<Job>,
}
impl Jobs {
    pub(super) fn busy(&self) -> bool {
        self.recent
            .iter()
            .any(|j| j.worker.as_ref().is_some_and(|w| !w.is_finished()))
    }
    fn executing(&self) -> bool {
        self.recent.back().is_some_and(|j| j.execute) && self.busy()
    }
    fn start(
        &mut self,
        cleanup: crate::agent_cleanup::AgentCleanup,
        args: Value,
        execute: bool,
        triage_enabled: Option<bool>,
    ) -> Receipt {
        if self.busy() {
            return Err(format!("Wait for {}", self.recent.back().unwrap().id));
        }
        self.next += 1;
        let id = format!("reclaim-{}-{}", std::process::id(), self.next);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let status = json!({"jobId":id,"waitMs":args["waitMs"]});
        let worker = thread::Builder::new()
            .name("disk-reclaim".into())
            .spawn(move || {
                let triage = triage_enabled
                    .map(|enabled| pre_clean_triage(&args["scope"], enabled, &flag))
                    .transpose()?;
                if triage.is_some() && flag.load(Ordering::Acquire) {
                    return Ok(
                        json!({"state":"cancelled","mode":if execute {"execute"} else {"preview"}}),
                    );
                }
                let _barrier = execute
                    .then(|| {
                        MutationBarrier::acquire(
                            args.get("scope")
                                .into_iter()
                                .chain(args["paths"].as_array().into_iter().flatten())
                                .map(|path| Path::new(path.as_str().unwrap())),
                        )
                    })
                    .transpose()?;
                let mut receipt = cleanup.reclaim(&args, &flag).map_err(reclaim_error)?;
                if execute {
                    publish_mutations(&args, &mut receipt);
                }
                if let Some(snapshot) = triage {
                    receipt["triage"] = snapshot;
                }
                Ok(receipt)
            })
            .map_err(|e| e.to_string())?;
        if self.recent.len() == 16 {
            self.recent.pop_front();
        }
        self.recent.push_back(Job {
            id,
            execute,
            cancel,
            worker: Some(worker),
            result: None,
        });
        self.status(&status)
    }
    fn status(&mut self, args: &Value) -> Receipt {
        let job = self
            .recent
            .iter_mut()
            .find(|j| args["jobId"] == j.id)
            .ok_or("Unknown jobId")?;
        if args["cancel"] == true {
            job.cancel.store(true, Ordering::Release)
        }
        let deadline =
            Instant::now() + Duration::from_millis(args["waitMs"].as_u64().unwrap_or(15000));
        if let Some(worker) = &job.worker {
            while !worker.is_finished() {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(
                        json!({"operationId":job.id,"jobId":job.id,"state":"running","mode":if job.execute{"execute"}else{"preview"}}),
                    );
                }
                thread::sleep(left.min(Duration::from_millis(15)));
            }
            let result = job
                .worker
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err("Cleanup worker failed".into()));
            job.result = Some(result.map(|mut r| {
                r["operationId"] = json!(job.id);
                r
            }));
        }
        job.result.clone().unwrap()
    }
}
impl Drop for Jobs {
    fn drop(&mut self) {
        for job in &mut self.recent {
            if let Some(worker) = job.worker.take() {
                job.cancel.store(true, Ordering::Release);
                let _ = worker.join();
            }
        }
    }
}

#[test]
fn shared_items_are_visible_before_selection() {
    let mut preview = json!({"items":[{"path":"/home/Library/Application Support/Example","bytes":42,"defaultChecked":false,"evidence":"application-name-only"},{"path":"/home/Library/Caches/Example","defaultChecked":false,"evidence":"application-name-only"}]});
    compact_preview(&mut preview);
    let shared = &preview["uncheckedSharedData"];
    assert_eq!(shared.as_array().unwrap().len(), 1);
    assert_eq!(shared[0]["bytes"], 42);
    assert_eq!(shared[0]["path"], preview["items"][0]["path"]);
    assert!(shared[0]["warning"].is_string());
}

#[test]
fn trash_guard_explains_safe_recovery_only_for_disposition_errors() {
    let error = reclaim_error("Cleanup is set to Move to Trash. No files were changed.".into());
    assert!(error.contains("Do NOT bypass this guard with shell rm -rf or --set-disposition"));
    assert!(error.ends_with("let the user switch Cublet Settings to Permanent deletion."));
    assert_eq!(
        reclaim_error("Settings unavailable".into()),
        "Settings unavailable"
    );
    assert!(instructions(false).contains("baselineIso/currentIso"));
}

#[test]
fn expired_preview_requires_renewed_confirmation_on_drift() {
    assert!(instructions(false).contains(STALE_PREVIEW));
    assert!(STALE_PREVIEW.contains("verify items/sizes/mode match"));
    assert!(STALE_PREVIEW.contains("disclose changes and ask for confirmation again"));
    assert!(!instructions(true).contains(STALE_PREVIEW));
}
