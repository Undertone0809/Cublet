//! Compile scan snapshots into bounded agent responses. Retain the requested
//! presentation while a native scan (or its final triage) is outstanding.
mod boundaries;
use crate::{
    agent_scan::{full_disk_access, overlap_key, paths_overlap, AgentScanSession},
    macdisk,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

pub(super) fn scans() -> &'static AgentScanSession {
    static SESSION: OnceLock<AgentScanSession> = OnceLock::new();
    SESSION.get_or_init(AgentScanSession::new)
}
type ResultValue = Result<Value, String>;
// A presentation owns the request's mode, page and result. Only the native
// audit is shared. Finished presentations remain replayable until eviction.
struct Presentation {
    id: String,
    binding: Arc<Binding>,
    roots: OnceLock<Vec<String>>,
    cancelled: AtomicBool,
    quick: OnceLock<QuickInventory>,
    progress: Mutex<Value>,
    result: OnceLock<ResultValue>,
}
#[derive(Default)]
struct Binding {
    // Explicit jobId children share the parent's binding, even before admission.
    native: OnceLock<String>,
    target: OnceLock<(Option<PathBuf>, bool)>,
}

struct Pending {
    tasks: VecDeque<Arc<Presentation>>,
    // Outlive eviction of a cancelled presentation while a same-scope lookup
    // might still attach to its native audit.
    deferred: BTreeMap<String, Arc<Binding>>,
}

impl Pending {
    fn take_orphans(&mut self, request: Option<(&str, &Arc<Binding>)>) -> Vec<String> {
        if let Some((id, binding)) = request {
            self.deferred.insert(id.to_owned(), binding.clone());
        }
        let mut orphaned = Vec::new();
        self.deferred.retain(|id, binding| {
            let shared = self.tasks.iter().any(|p| {
                if p.result.get().is_some() || p.cancelled.load(Ordering::Acquire) {
                    return false;
                }
                match p.binding.native.get() {
                    Some(native) => native == id,
                    None => binding
                        .target
                        .get()
                        .is_some_and(|key| p.binding.target.get() == Some(key)),
                }
            });
            if !shared {
                orphaned.push(id.clone());
            }
            shared
        });
        orphaned
    }
}

static PENDING: Mutex<Pending> = Mutex::new(Pending {
    tasks: VecDeque::new(),
    deferred: BTreeMap::new(),
});

// Admission serializes the scan() -> native binding handoff with cancellation.
// Release the presentation queue before entering the native registry.
fn cancel_orphans(
    _admission: &std::sync::MutexGuard<'_, ()>,
    request: Option<(&str, &Arc<Binding>)>,
) -> Result<(), String> {
    let ids = PENDING
        .lock()
        .map_err(|_| "Scan queue unavailable")?
        .take_orphans(request);
    let mut result = Ok(());
    for id in ids {
        // A deferred job may already have completed and been evicted. Its
        // absence cannot fail a different request that just bound to a scan.
        if let Err(error) = scans().cancel(&id) {
            if request.is_some_and(|(requested, _)| requested == id) {
                result = Err(error);
            }
        }
    }
    result
}

fn complete(task: &Presentation, result: ResultValue) {
    let _ = task.result.set(result);
    // A lookup can also fail or be cancelled before binding to any scan.
    if PENDING.lock().is_ok_and(|queue| !queue.deferred.is_empty()) {
        if let Ok(admission) = ADMISSION.lock() {
            let _ = cancel_orphans(&admission, None);
        }
    }
}
static NEXT: AtomicU64 = AtomicU64::new(0);
const INTERVAL: Duration = Duration::from_millis(15);

// Serialize scan admission with the entire settle/mutate/record interval.
// Cache decoding precedes admission, so a slow Desktop lock cannot block cleanup.
pub(super) static ADMISSION: Mutex<()> = Mutex::new(());
static BOUNDARIES: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

fn record_boundary(map: &mut BTreeMap<PathBuf, u64>, path: PathBuf, at: u64) {
    if map.len() >= 64 && !map.contains_key(&path) {
        // Preserve the oldest scopes conservatively instead of forgetting them.
        let latest = map.values().copied().max().unwrap();
        map.clear();
        map.insert(PathBuf::from("/"), latest);
    }
    let stamp = map.entry(path).or_default();
    *stamp = (*stamp).max(at);
}

pub(super) fn record_cleanup(args: &Value, receipt: &Value) -> std::io::Result<()> {
    let now = crate::agent_scan::now_ms();
    let mut map = BTreeMap::new();
    // A partial uninstall may move a bundle while retaining related data.
    // Only invalidate paths the application service actually removed.
    for key in ["movedPaths", "removedPaths"] {
        for path in receipt[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            record_boundary(&mut map, PathBuf::from(path), now);
        }
    }
    if ["deletedFiles", "deletedDirs"]
        .iter()
        .any(|key| receipt[*key].as_u64().unwrap_or(0) > 0)
    {
        if let Some(scope) = args["scope"].as_str() {
            record_boundary(&mut map, PathBuf::from(scope), now);
        } else {
            for path in receipt["cleaned"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r["p"].as_str())
            {
                record_boundary(&mut map, PathBuf::from(path), now);
            }
        }
    }
    if map.is_empty() {
        return Ok(());
    }
    let changes = {
        let mut memory = BOUNDARIES.lock().unwrap_or_else(|e| e.into_inner());
        for (path, at) in map {
            record_boundary(&mut memory, path, at);
        }
        memory.clone()
    };
    boundaries::publish(&boundaries::directory()?, &changes)
}

fn fresh_for(roots: &[String], updated: u64) -> bool {
    check_boundaries(roots, updated, false)
}

fn check_boundaries(roots: &[String], updated: u64, live: bool) -> bool {
    // Resolve only newer boundaries, outside the in-memory registry lock.
    // Normalize persisted paths on read so older sessions' keys work too.
    let root_keys = OnceLock::new();
    let accepts = |map: &boundaries::Map| {
        map.iter()
            .filter(|(_, at)| updated < **at)
            .all(|(path, _)| {
                let key = overlap_key(path);
                let roots = root_keys.get_or_init(|| {
                    roots
                        .iter()
                        .map(|root| overlap_key(Path::new(root)))
                        .collect::<Vec<_>>()
                });
                !roots.iter().any(|root| paths_overlap(root, &key))
            })
    };
    let memory = BOUNDARIES.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !accepts(&memory) {
        return false;
    }
    // Corrupt or unreadable records force live measurement. The live result
    // itself remains usable even while the metadata needs repair.
    boundaries::directory()
        .and_then(|dir| boundaries::read(&dir))
        .map_or(live, |map| accepts(&map))
}

fn fresh(scan: &macdisk::DiskScan) -> bool {
    fresh_for(&scan.roots, scan.updated_at_ms)
}

pub(super) fn busy() -> bool {
    PENDING.lock().map_or(true, |pending| {
        pending.tasks.iter().any(|p| p.result.get().is_none())
    })
}

fn presentation(id: &str) -> Option<Arc<Presentation>> {
    PENDING
        .lock()
        .ok()?
        .tasks
        .iter()
        .find(|p| p.id == id)
        .cloned()
}

fn scope(value: &str) -> PathBuf {
    let path = Path::new(value);
    // Only expand the two system aliases. The scanner rejects other symlinks.
    if cfg!(target_os = "macos") && (path.starts_with("/tmp") || path.starts_with("/var/folders")) {
        return Path::new("/private").join(path.strip_prefix("/").unwrap());
    }
    path.into()
}
// The scanner also recognizes physical Data-volume aliases of Home. An
// explicit MCP system path must still opt in before even a metadata probe.
fn require_system_opt_in(path: &Path, allow: bool) -> Result<(), String> {
    if !allow
        && path.components().nth(1).is_some_and(|part| {
            ["system", "library", "usr"]
                .iter()
                .any(|name| part.as_os_str().eq_ignore_ascii_case(name))
        })
    {
        return Err("Protected system path requires allowProtected: true".into());
    }
    Ok(())
}
fn wait(args: &Value) -> Instant {
    Instant::now() + Duration::from_millis(args["waitMs"].as_u64().unwrap_or(15000).min(60000))
}
fn cached(path: Option<&str>, allow: bool, home: &Path) -> Option<macdisk::DiskScan> {
    crate::agent_scan::lookup_index(path, home, allow, |p, protected| {
        macdisk::get_cached_disk_scan(p, protected, None)
            .ok()
            .flatten()
            .filter(crate::agent_scan::reusable)
            .filter(fresh)
    })
}

const RECENT_MS: u64 = 24 * 60 * 60 * 1000;

fn inspection_cache(
    args: &Value,
    lookup: impl FnOnce() -> Option<macdisk::DiskScan>,
) -> Option<macdisk::DiskScan> {
    if args.get("jobId").is_some() || args["mode"] == "growth" || args["refresh"] == true {
        return None;
    }
    let explicit = args["refresh"] == false;
    if !explicit && args["mode"].as_str().unwrap_or("triage") != "triage" {
        return None;
    }
    lookup().filter(|scan| {
        crate::agent_scan::reusable(scan)
            && (explicit || (scan.scanned_files >= 50_000 && scan.cache_age_ms < RECENT_MS))
    })
}

fn iso(ms: u64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ms.try_into().ok()?)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn updated(result: &mut Value, scan: &macdisk::DiskScan) {
    result["updatedAtMs"] = json!(scan.updated_at_ms);
    result["updatedIso"] = json!(iso(scan.updated_at_ms));
}

pub(super) fn inspect(args: &Value, enabled: bool) -> ResultValue {
    start_inspection(args, enabled, true)
}

pub(super) fn start_inspection(args: &Value, enabled: bool, report_progress: bool) -> ResultValue {
    let deadline = wait(args);
    let parent = args["jobId"].as_str().and_then(presentation);
    let id = format!(
        "inspect-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let binding = parent
        .as_ref()
        .map(|p| p.binding.clone())
        .unwrap_or_default();
    if parent.is_none() {
        if let Some(id) = args["jobId"].as_str() {
            let _ = binding.native.set(id.to_owned());
        }
    }
    let task = Arc::new(Presentation {
        progress: Mutex::new(json!({"state":"running","jobId":id})),
        id,
        binding,
        roots: OnceLock::new(),
        cancelled: AtomicBool::new(args["cancel"] == true),
        quick: OnceLock::new(),
        result: OnceLock::new(),
    });
    {
        let mut queue = PENDING.lock().map_err(|_| "Scan queue unavailable")?;
        let pending = &mut queue.tasks;
        if pending.len() >= 32 {
            let index = pending
                .iter()
                .position(|p| p.result.get().is_some())
                .ok_or("Too many pending inspections")?;
            pending.remove(index);
        }
        pending.push_back(task.clone());
    }
    let worker = task.clone();
    let request = args.clone();
    thread::Builder::new()
        .name("mcp-inspect".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_inspection(&worker, parent, &request, enabled, report_progress)
            }))
            .unwrap_or_else(|_| Err("Inspection interrupted".into()));
            complete(&worker, result);
        })
        .map_err(|error| {
            complete(&task, Err(error.to_string()));
            error.to_string()
        })?;
    if args["waitMs"] == 0 {
        return Ok(json!({"state":"running","jobId":task.id}));
    }
    receive(&task, deadline, args)
}

fn run_inspection(
    task: &Presentation,
    parent: Option<Arc<Presentation>>,
    args: &Value,
    enabled: bool,
    report_progress: bool,
) -> ResultValue {
    let mut options = args.clone();
    if let Some(p) = args["path"].as_str() {
        let path = scope(p);
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("Expected an absolute path without parent traversal".into());
        }
        let temp = [
            "/private/tmp",
            "/private/var/folders",
            "/tmp",
            "/var/folders",
        ]
        .iter()
        .any(|root| path.starts_with(root));
        options["allowProtected"] = json!(args["allowProtected"].as_bool().unwrap_or(temp));
        options["path"] = json!(path);
    }
    let id = if let Some(id) = args["jobId"].as_str() {
        if let Some(parent) = parent {
            loop {
                if let Some(native) = parent.binding.native.get() {
                    break native.clone();
                }
                if task.cancelled.load(Ordering::Acquire) {
                    return Ok(json!({"state":"cancelled"}));
                }
                if let Some(result) = parent.result.get() {
                    return result.clone();
                }
                thread::sleep(INTERVAL);
            }
        } else {
            let job = scans().poll(id, 0, 1)?;
            let _ = task.binding.target.set((
                job["path"].as_str().map(PathBuf::from),
                job["allowProtected"] == true,
            ));
            id.to_owned()
        }
    } else {
        let home = dirs::home_dir().ok_or("Home unavailable")?;
        if args.get("allowProtected").is_none()
            && options["path"]
                .as_str()
                .is_none_or(|p| Path::new(p) == home)
        {
            options["allowProtected"] = json!(full_disk_access(&home) == "available");
        }
        if let Some(p) = options["path"].as_str() {
            require_system_opt_in(Path::new(p), options["allowProtected"] == true)?;
        }
        let allow = options["allowProtected"] == true;
        let path = options["path"].as_str();
        let _ = task.binding.target.set((path.map(PathBuf::from), allow));
        let candidate = inspection_cache(args, || cached(path, allow, &home));
        let admission = ADMISSION.lock().map_err(|_| "Scan admission unavailable")?;
        if task.cancelled.load(Ordering::Acquire) {
            return Ok(json!({"state":"cancelled"}));
        }
        let cached_id = if let Some(mut scan) = candidate.filter(fresh) {
            scan.freshness = "cached".into();
            scan.cache_hit = true;
            scans().attach_cached(path.map(str::to_owned), allow, scan)?
        } else {
            None
        };
        let id = match cached_id {
            Some(id) => id,
            None => {
                // A rejected cache must not be resurrected by same-session reuse.
                let job = scans().scan(path.map(str::to_owned), allow, true, None)?;
                job["jobId"].as_str().ok_or("Missing scan job")?.to_owned()
            }
        };
        let _ = task.binding.native.set(id.clone());
        cancel_orphans(&admission, None)?;
        id
    };
    finish(&id, &options, enabled, task, report_progress)
}

pub(super) fn status(args: &Value, enabled: bool) -> ResultValue {
    poll_inspection(args, enabled, true)
}

pub(super) fn poll_inspection(args: &Value, enabled: bool, report_progress: bool) -> ResultValue {
    let id = args["jobId"].as_str().ok_or("Missing jobId")?;
    let Some(task) = presentation(id) else {
        return start_inspection(args, enabled, report_progress);
    };
    if args["cancel"] == true && task.result.get().is_none() {
        task.cancelled.store(true, Ordering::Release);
    }
    receive(&task, wait(args), args)
}

fn receive(task: &Presentation, deadline: Instant, args: &Value) -> ResultValue {
    // Never wait for storage locks, helper processes or the native registry here.
    let mut value = loop {
        if let Some(result) = task.result.get() {
            break result.clone()?;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break task
                .progress
                .lock()
                .map_err(|_| "Progress unavailable")?
                .clone();
        }
        thread::sleep(INTERVAL.min(left));
    };
    value["jobId"] = json!(task.id);
    if let (Some(root), Some(updated)) = (value["root"].as_str(), value["updatedAtMs"].as_u64()) {
        let fallback = [root.to_owned()];
        if !check_boundaries(
            task.roots.get().map(Vec::as_slice).unwrap_or(&fallback),
            updated,
            value["state"] == "complete" && value["freshness"] != "cached",
        ) {
            return Ok(json!({"state":"invalidated","jobId":task.id}));
        }
    }
    if let Some(limit) = args["limit"].as_u64() {
        if let Some(rows) = value.get_mut("top").and_then(Value::as_array_mut) {
            if rows.len() > limit as usize {
                rows.truncate(limit as usize);
                value["nextOffset"] = json!(value["offset"].as_u64().unwrap_or(0) + limit)
            }
        }
    }
    Ok(value)
}

fn running(id: &str, args: &Value, task: &Presentation) -> ResultValue {
    let limit = args["limit"].as_u64().unwrap_or(15).min(50) as usize;
    let job = scans().poll(id, 0, limit)?;
    if job["invalidated"] == true {
        return Ok(json!({"jobId":id,"state":"invalidated"}));
    }
    let home = dirs::home_dir().ok_or("Home unavailable")?;
    let scope = job["path"].as_str();
    let root = scope.map(Path::new).unwrap_or(&home);
    let allow = job["allowProtected"] == true;
    // Use the authorized job scope, never a caller-supplied browse path.
    require_system_opt_in(root, allow)?;
    macdisk::lexical_roots(scope.map(str::to_owned), allow)?;
    if macdisk::excluded(root) {
        return Err("cloud-excluded: cloud storage is excluded".into());
    }
    macdisk::readable_directory(root)?;
    let mut result = json!({"jobId":id,"state":"running","root":root,"cleanupDisposition":crate::cleanup_disposition::get()?.mode});
    let current = scans().display_snapshot(id)?;
    let snapshot = if current.as_deref().is_some_and(crate::agent_scan::reusable) {
        current
    } else {
        // An audit may publish its baseline between the first poll and lookup.
        // Once started, an exact lookup would only return its running generation.
        let fallback = if current.is_none() {
            cached(scope, allow, &home)
        } else if scope.map(Path::new) == Some(home.as_path()) {
            cached(None, allow, &home)
        } else {
            None
        };
        match fallback {
            Some(scan) => Some(std::sync::Arc::new(scan)),
            None => scans().display_snapshot(id)?,
        }
    };
    progress_fields(
        &mut result,
        snapshot.as_deref().filter(|scan| fresh(scan)),
        root,
        &home,
        scope.is_some(),
        args,
        allow,
        &task.quick,
    )?;
    Ok(result)
}

fn progress_fields(
    result: &mut Value,
    snapshot: Option<&macdisk::DiskScan>,
    root: &Path,
    home: &Path,
    scoped: bool,
    args: &Value,
    allow: bool,
    quick: &OnceLock<QuickInventory>,
) -> Result<(), String> {
    let cold = !snapshot.is_some_and(crate::agent_scan::reusable);
    let inventory = cold.then(|| quick.get_or_init(|| QuickInventory::collect(root, allow)));
    if cold {
        result["coldStart"] = json!(true);
        result["coldStartNote"] = json!("No warm Cublet index yet; full scan continues in background. Fixed L1/L2/L3 candidates below are available immediately.");
    }
    if let Some(scan) = snapshot {
        let freshness = if cold { "partial" } else { "historical" };
        snapshot_fields(
            result, scan, root, scoped, args, freshness, allow, inventory,
        );
    } else if let Some(inventory) = inventory {
        inventory.write(result, root, Hints::default(), Vec::new());
    }
    compact_paths(result, root);
    system_info(result, root, home)
}

fn finish(
    id: &str,
    args: &Value,
    enabled: bool,
    task: &Presentation,
    report_progress: bool,
) -> ResultValue {
    let mut next_progress = Instant::now() + Duration::from_millis(80);
    let job = loop {
        if task.cancelled.load(Ordering::Acquire) {
            let admission = ADMISSION.lock().map_err(|_| "Scan admission unavailable")?;
            cancel_orphans(&admission, Some((id, &task.binding)))?;
            return Ok(json!({"state":"cancelled"}));
        }
        let job = scans().poll(id, 0, 1)?;
        if job["invalidated"] == true {
            return Ok(json!({"jobId":id,"state":"invalidated"}));
        }
        match job["status"].as_str() {
            Some("complete") => break job,
            Some("cancelled" | "failed") => {
                return Ok(json!({"jobId":id,"state":job["status"],"error":job["error"]}))
            }
            _ => {
                if report_progress && Instant::now() >= next_progress {
                    if let Ok(progress) = running(id, args, task) {
                        *task.progress.lock().map_err(|_| "Progress unavailable")? = progress;
                    }
                    next_progress = Instant::now() + Duration::from_secs(1);
                }
                thread::sleep(INTERVAL);
            }
        }
    };
    let home = dirs::home_dir().ok_or("Home unavailable")?;
    let root = job["path"].as_str().map(Path::new).unwrap_or(&home);
    let path = args["path"].as_str().map(Path::new).unwrap_or(root);
    let browse = args["mode"] == "browse";
    if (!browse && path != root) || (job["path"].is_string() && !path.starts_with(root)) {
        return Err("Path differs from scan scope".into());
    }
    if args["path"].is_string() {
        require_system_opt_in(path, job["allowProtected"] == true)?;
    }
    let current = scans()
        .display_snapshot(id)?
        .ok_or("Missing scan snapshot")?;
    let _ = task.roots.set(current.roots.clone());
    if !check_boundaries(&current.roots, current.updated_at_ms, !current.cache_hit) {
        return Ok(json!({"state":"invalidated"}));
    }
    let scan_id = current.scan_id.clone();
    if current.cache_hit && !browse {
        macdisk::readable_directory(path)?;
        let mut result = json!({"jobId":id,"state":"complete","root":path,"cleanupDisposition":crate::cleanup_disposition::get()?.mode,"cleanupEnabled":enabled});
        snapshot_fields(
            &mut result,
            &current,
            path,
            job["path"].is_string(),
            args,
            "cached",
            job["allowProtected"] == true,
            None,
        );
        system_info(&mut result, path, &home)?;
        if args["mode"] == "growth" || args.get("baselineId").is_some() {
            growth(
                &mut result,
                id,
                args,
                args["limit"].as_u64().unwrap_or(15).min(50) as usize,
            )?;
        }
        compact_paths(&mut result, path);
        return Ok(result);
    }
    let scan = if browse {
        macdisk::get_disk_scan_view(scan_id, path.to_string_lossy().into_owned())?
    } else {
        macdisk::get_disk_scan(scan_id)?
    };
    // The native view validates job scope before live filesystem probes.
    macdisk::readable_directory(path)?;
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let limit = args["limit"].as_u64().unwrap_or(15).min(50) as usize;
    let (top, has_more) = if browse {
        let page = macdisk::agent_directory_page(
            &scan.scan_id,
            path.to_str().ok_or("Invalid path")?,
            offset,
            limit,
        )?;
        let counts: BTreeMap<_, _> = scan
            .entries
            .iter()
            .map(|e| (&e.path, e.file_count))
            .collect();
        let rows:Vec<_> = page.entries.into_iter().map(|entry|{
            let files = if entry.kind=="file" {Some(1)} else {counts.get(&entry.path).copied()};
            let mut value=json!({"p":entry.path,"alloc":entry.allocated_bytes,"log":entry.logical_bytes,"files":files,"kind":entry.kind});
            if entry.kind=="file" && entry.allocated_bytes.zip(entry.logical_bytes).is_some_and(|(a,l)|sparse(a,l)){
                value["sparse"]=json!(true);
            }
            value
        }).collect();
        (rows, page.has_more)
    } else {
        top_rows(&scan, path, false, args, offset, limit)
    };
    let mut result = json!({"jobId":id,"state":"complete","root":path,"allocatedBytes":scan.allocated_bytes,"logicalBytes":scan.logical_bytes,"scanMethod":scan.scan_method,"freshness":scan.freshness,"coverageComplete":scan.coverage_complete,"cleanupDisposition":crate::cleanup_disposition::get()?.mode,"cleanupEnabled":enabled,"offset":offset,"top":top});
    updated(&mut result, &scan);
    if has_more {
        result["nextOffset"] = json!(offset + limit)
    }
    system_info(&mut result, path, &home)?;
    if !browse {
        let allow = job["allowProtected"] == true;
        let mut hints = Hints::default();
        for issue in &scan.issues {
            if matches!(issue.kind.as_str(), "unreadable" | "permission-excluded") {
                hints
                    .errors
                    .insert(issue.path.clone().into(), issue.message.clone());
            }
        }
        for e in &scan.entries {
            let p = Path::new(&e.path);
            if p.starts_with(path) {
                hints.observe(p, e.allocated_bytes, e.logical_bytes, e.kind == "file");
            }
        }
        hints.shallow(
            path,
            allow,
            fs::metadata(path).map_err(|e| e.to_string())?.dev(),
            2,
        );
        hints.render(&mut result, path, &home, &scan, allow);
    }
    growth(&mut result, id, args, limit)?;
    compact_paths(&mut result, path);
    Ok(result)
}
fn top_rows(
    scan: &macdisk::DiskScan,
    path: &Path,
    scoped: bool,
    args: &Value,
    offset: usize,
    limit: usize,
) -> (Vec<Value>, bool) {
    let mut entries: Vec<_> = scan
        .entries
        .iter()
        .filter(|e| {
            !scan.roots.contains(&e.path) && (!scoped || Path::new(&e.path).starts_with(path))
        })
        .filter(|e| {
            if args["mode"] == "growth" {
                return true;
            }
            let Ok(relative) = Path::new(&e.path).strip_prefix(path) else {
                return true;
            };
            !relative
                .parent()
                .is_some_and(|parent| parent.iter().any(|c| c == "node_modules"))
        })
        .collect();
    entries.sort_unstable_by_key(|e| (std::cmp::Reverse(e.allocated_bytes), &e.path));
    let rows = entries
        .iter()
        .skip(offset)
        .take(limit)
        .map(|e| {
            row(
                Path::new(&e.path),
                e.allocated_bytes,
                e.logical_bytes,
                e.file_count,
                &e.kind,
            )
        })
        .collect();
    (rows, offset + limit < entries.len())
}

// Historical evidence must not trigger live discovery, inventory or process
// checks. A cache-shaped directory is a hint, never deletion authority.
fn snapshot_fields(
    result: &mut Value,
    scan: &macdisk::DiskScan,
    path: &Path,
    scoped: bool,
    args: &Value,
    freshness: &str,
    allow: bool,
    quick: Option<&QuickInventory>,
) {
    let limit = args["limit"].as_u64().unwrap_or(15).min(50) as usize;
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let (rows, more) = top_rows(scan, path, scoped, args, offset, limit);
    result["top"] = Value::Array(rows);
    result["offset"] = json!(offset);
    if more {
        result["nextOffset"] = json!(offset + limit);
    }
    updated(result, scan);
    result["freshness"] = json!(freshness);
    result["scanMethod"] = json!(scan.scan_method);
    result["coverageComplete"] = json!(scan.coverage_complete);
    result["cacheAgeMs"] = json!(crate::agent_scan::now_ms().saturating_sub(scan.updated_at_ms));
    if scoped && scan.roots.len() > 1 {
        if let Some(row) = scan.entries.iter().find(|e| Path::new(&e.path) == path) {
            result["allocatedBytes"] = json!(row.allocated_bytes);
            result["logicalBytes"] = json!(row.logical_bytes);
        }
    } else {
        result["allocatedBytes"] = json!(scan.allocated_bytes);
        result["logicalBytes"] = json!(scan.logical_bytes);
    }
    let mut hints = Hints::default();
    let mut native = Vec::new();
    if freshness == "cached" {
        if result["cacheAgeMs"]
            .as_u64()
            .is_some_and(|age| age < RECENT_MS)
        {
            result["cacheNote"] =
                json!("Served from recent local Cublet index; pass refresh=true for a live rescan");
        }
        let paths = crate::agent_cleanup::fixed_cache_paths(path);
        let sizes = macdisk::cached_allocations(scan, &paths);
        for (p, bytes) in paths.into_iter().zip(sizes) {
            if let (Some(provider), Some(alloc)) = (
                crate::agent_cleanup::cache_kind(&p),
                bytes.filter(|&n| n > 0),
            ) {
                native
                    .push(json!({"provider":provider,"p":p,"alloc":alloc,"activityChecked":false}));
            }
        }
    }
    let max_native = native.len() + 16;
    for e in &scan.entries {
        let p = Path::new(&e.path);
        if !p.starts_with(path) {
            continue;
        }
        hints.observe(p, e.allocated_bytes, e.logical_bytes, e.kind == "file");
        if e.kind != "file" && e.allocated_bytes > 0 {
            if let Some(provider) = crate::agent_cleanup::cache_kind(p) {
                if !native.iter().any(|row| row["p"] == e.path) {
                    native.push(json!({"provider":provider,"p":p,"alloc":e.allocated_bytes,"activity":"unchecked","activityChecked":false}));
                }
            }
        }
    }
    for issue in &scan.issues {
        if Path::new(&issue.path).starts_with(path)
            && matches!(issue.kind.as_str(), "unreadable" | "permission-excluded")
        {
            hints
                .errors
                .insert(issue.path.clone().into(), issue.message.clone());
        }
    }
    rank_native(&mut native);
    native.truncate(max_native);
    if let Some(quick) = quick {
        for (p, size) in quick
            .dirs
            .iter()
            .zip(macdisk::cached_allocations(scan, &quick.dirs))
        {
            if let Some(n) = size {
                hints.observe(p, n, n, false);
            }
        }
        quick.write(result, path, hints, native);
    } else {
        let mut dirs = Vec::new();
        for (p, meta) in probes(path, allow) {
            if meta.is_dir() {
                dirs.push(p);
            } else {
                hints.observe(&p, meta.blocks().saturating_mul(512), meta.len(), true);
            }
        }
        let sizes = macdisk::cached_allocations(scan, &dirs);
        for (p, alloc) in dirs.into_iter().zip(sizes) {
            if alloc.is_none() {
                hints.pending.push(p.clone());
            }
            let size = alloc.unwrap_or_default();
            hints.observe(&p, size, size, false);
        }
        hints.installers(path, allow, Instant::now() + WARM_INSTALLER_BUDGET);
        hints.write(result, path, |_| None, Value::Array(native));
    }
}

// Only compact wire-format row paths. Volume metadata and diagnostic text
// keep their original meaning even when inspecting a different volume.
fn compact_paths(value: &mut Value, root: &Path) {
    match value {
        Value::Array(rows) => rows.iter_mut().for_each(|row| compact_paths(row, root)),
        Value::Object(fields) => {
            for (key, child) in fields {
                if key == "p" {
                    if let Some(relative) = child
                        .as_str()
                        .and_then(|p| Path::new(p).strip_prefix(root).ok())
                        .filter(|p| !p.as_os_str().is_empty())
                    {
                        *child = json!(relative);
                    }
                } else {
                    compact_paths(child, root);
                }
            }
        }
        _ => {}
    }
}
fn growth(result: &mut Value, id: &str, args: &Value, limit: usize) -> Result<(), String> {
    // Browse lists one directory. The job comparison can include siblings
    // outside that view, even when an explicit baseline was supplied.
    if args["mode"] == "browse" {
        return Ok(());
    }
    let requested = args["mode"] == "growth";
    let baseline = args["baselineId"].as_str().map(str::to_owned);
    let job = scans().poll(id, 0, 1)?;
    let scope = job["path"]
        .as_str()
        .filter(|_| {
            job["current"]["roots"]
                .as_array()
                .is_some_and(|roots| roots.len() > 1)
        })
        .map(str::to_owned);
    let g = scans().comparison(id, scope, baseline)?;
    if requested {
        let history = scans().history(id, 0, 50)?;
        result["history"] = Value::Array(
            history
                .get("current")
                .filter(|s| s.is_object())
                .into_iter()
                .chain(history["snapshots"].as_array().into_iter().flatten())
                .map(|s| json!({"id":s["id"],"at":s["updatedAtMs"]}))
                .collect(),
        );
    }
    growth_fields(
        result,
        &g,
        requested || args["baselineId"].is_string(),
        limit,
    );
    Ok(())
}

fn growth_fields(
    result: &mut Value,
    g: &macdisk::DiskScanComparison,
    requested: bool,
    limit: usize,
) {
    if g.status == "ready" {
        let top: Vec<_> = g
            .growth_leaders
            .iter()
            .take(limit.min(10))
            .map(|e| json!({"p":e.path,"delta":e.growth_bytes,"alloc":e.after_bytes}))
            .collect();
        result["growth"] = json!({"status":"ready","baselineAt":g.baseline_updated_at_ms,"currentAt":g.current_updated_at_ms,"netBytes":g.net_bytes,"addedBytes":g.growth_bytes,"reducedBytes":g.reduction_bytes,"topGrew":top})
    } else if requested {
        result["growth"] = if g.status == "no-baseline" {
            json!({"status":"no_baseline","currentAt":g.current_updated_at_ms,"note":"First retained baseline for this scope."})
        } else {
            json!({"status":g.status,"currentAt":g.current_updated_at_ms})
        }
    }
    if let Some(growth) = result.get_mut("growth") {
        if let Some(ms) = growth["baselineAt"].as_u64() {
            growth["baselineIso"] = json!(iso(ms));
        }
        if let Some(ms) = growth["currentAt"].as_u64() {
            growth["currentIso"] = json!(iso(ms));
        }
    }
}
fn volume(p: &Path) -> ResultValue {
    let (total, available) = macdisk::filesystem_capacity(p)?;
    Ok(
        json!({"path":p,"totalBytes":total,"availableBytes":available,"usedBytes":total.saturating_sub(available)}),
    )
}
fn system_info(result: &mut Value, path: &Path, home: &Path) -> Result<(), String> {
    result["volume"] = volume(path)?;
    result["fullDiskAccess"] = json!(if path == home || path == Path::new("/") {
        full_disk_access(home)
    } else {
        "unknown"
    });
    result["apfsLocalSnapshots"] = json!({"status":"unknown"});
    let device = |p: &Path| fs::metadata(p).ok().map(|m| m.dev());
    let home_device = device(home);
    let selected = device(path);
    if home_device.is_some() && selected != home_device {
        result["homeVolume"] = volume(home)?
    }
    #[cfg(target_os = "macos")]
    {
        if selected.is_some() && (selected == home_device || selected == device(Path::new("/"))) {
            if let Ok(output) = crate::processes::bounded_output(
                std::process::Command::new("/usr/bin/tmutil").args(["listlocalsnapshots", "/"]),
                Duration::from_millis(800),
            ) {
                if output.status.success() {
                    let text = String::from_utf8_lossy(&output.stdout);
                    let names: Vec<_> = text
                        .lines()
                        .map(str::trim)
                        .filter(|l| l.starts_with("com.apple."))
                        .collect();
                    result["apfsLocalSnapshots"] = json!({"count":names.len(),"samples":names.into_iter().take(3).collect::<Vec<_>>()});
                }
            }
        }
    }
    Ok(())
}
fn sparse(alloc: u64, log: u64) -> bool {
    log >= 16 * 1024 * 1024 && log / 4 >= alloc
}
fn row(p: &Path, alloc: u64, log: u64, files: u64, kind: &str) -> Value {
    let mut entry = json!({"p":p,"alloc":alloc,"log":log,"files":files,"kind":kind});
    if kind == "file" && sparse(alloc, log) {
        entry["sparse"] = json!(true)
    }
    entry
}
const KNOWN_PROBES: [&str; 9] = [
    "Library/Developer/Xcode/Archives",
    "Library/Developer/CoreSimulator",
    "Library/Containers",
    "Library/Containers/com.tencent.xinWeChat",
    "Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw",
    "Library/Application Support/Cursor/User/globalStorage/state.vscdb",
    "Pictures/Photos Library.photoslibrary",
    ".ollama/models/blobs",
    ".cache/huggingface/hub",
];

fn permitted(p: &Path, allow: bool, dev: u64) -> Option<fs::Metadata> {
    if (!allow && macdisk::protected_path(p)) || macdisk::excluded(p) {
        return None;
    }
    fs::symlink_metadata(p)
        .ok()
        .filter(|m| !m.is_symlink() && !macdisk::placeholder(m) && m.dev() == dev)
}

// Check each ancestor before descending into a fixed path.
fn probe(root: &Path, path: &Path, allow: bool, dev: u64) -> Option<fs::Metadata> {
    let mut p = root.to_owned();
    let mut meta = None;
    for part in path.strip_prefix(root).ok()? {
        p.push(part);
        meta = Some(permitted(&p, allow, dev)?);
    }
    meta.filter(|m| m.is_file() || m.is_dir())
}

fn probes(root: &Path, allow: bool) -> impl Iterator<Item = (PathBuf, fs::Metadata)> + '_ {
    let dev = fs::metadata(root).ok().map(|m| m.dev());
    KNOWN_PROBES.into_iter().filter_map(move |rel| {
        let p = root.join(rel);
        let m = probe(root, &p, allow, dev?)?;
        Some((p, m))
    })
}

fn rank_native(rows: &mut [Value]) {
    rows.sort_by(|a, b| {
        b["alloc"]
            .as_u64()
            .cmp(&a["alloc"].as_u64())
            .then_with(|| a["p"].as_str().cmp(&b["p"].as_str()))
    });
}

fn quick_size(path: &Path, allow: bool, dev: u64, deadline: Instant) -> (u64, bool) {
    let end = deadline.min(Instant::now() + Duration::from_millis(45));
    let mut size = 0u64;
    let mut stack = vec![path.to_owned()];
    let mut remaining = 10000;
    let mut incomplete = false;
    while let Some(dir) = stack.pop() {
        if Instant::now() >= end {
            return (size, true);
        }
        let Ok(children) = fs::read_dir(dir) else {
            incomplete = true;
            continue;
        };
        for entry in children {
            if remaining == 0 || Instant::now() >= end {
                return (size, true);
            }
            remaining -= 1;
            let Ok(entry) = entry else {
                incomplete = true;
                continue;
            };
            let p = entry.path();
            let Some(m) = permitted(&p, allow, dev) else {
                incomplete = true;
                continue;
            };
            if m.is_dir() {
                stack.push(p);
            } else if m.is_file() {
                size = size.saturating_add(m.blocks().saturating_mul(512));
            }
        }
    }
    (size, incomplete)
}

#[derive(Default)]
struct QuickInventory {
    hints: Hints,
    native: Vec<Value>,
    dirs: Vec<PathBuf>,
}
impl QuickInventory {
    fn collect(root: &Path, allow: bool) -> Self {
        let mut out = Self::default();
        let deadline = Instant::now() + Duration::from_millis(1100);
        let Ok(meta) = fs::metadata(root) else {
            return out;
        };
        let dev = meta.dev();
        out.hints
            .installers(root, allow, Instant::now() + Duration::from_millis(100));
        for p in crate::agent_cleanup::fixed_cache_paths(root) {
            let Some(provider) = crate::agent_cleanup::cache_kind(&p) else {
                continue;
            };
            if !probe(root, &p, allow, dev).is_some_and(|m| m.is_dir()) {
                continue;
            }
            let (alloc, estimated) = quick_size(&p, allow, dev, deadline);
            out.native.push(json!({"provider":provider,"p":p,"alloc":alloc,"estimated":estimated,"activityChecked":false}));
        }
        for (p, m) in probes(root, allow) {
            if m.is_file() {
                out.hints
                    .observe(&p, m.blocks().saturating_mul(512), m.len(), true);
            } else {
                out.dirs.push(p.clone());
                let (size, pending) = quick_size(&p, allow, dev, deadline);
                out.hints.observe(&p, size, size, false);
                if pending {
                    out.hints.pending.push(p);
                }
            }
        }
        out
    }

    fn write(&self, result: &mut Value, root: &Path, mut hints: Hints, mut native: Vec<Value>) {
        for row in &self.native {
            if let Some(old) = native.iter_mut().find(|v| v["p"] == row["p"]) {
                if old["alloc"].as_u64() < row["alloc"].as_u64() {
                    *old = row.clone();
                }
            } else {
                native.push(row.clone());
            }
        }
        rank_native(&mut native);
        for (dest, src) in [
            (&mut hints.protected, &self.hints.protected),
            (&mut hints.review, &self.hints.review),
            (&mut hints.manual, &self.hints.manual),
        ] {
            for (p, &n) in src {
                let value = dest.entry(p.clone()).or_default();
                *value = (*value).max(n);
            }
        }
        hints.sparse.extend(self.hints.sparse.clone());
        hints.pending = self.hints.pending.clone();
        hints.installers_truncated |= self.hints.installers_truncated;
        hints.write(result, root, |_| None, Value::Array(native));
    }
}

fn installer(p: &Path) -> bool {
    p.extension().is_some_and(|s| {
        matches!(
            s.to_string_lossy().to_ascii_lowercase().as_str(),
            "dmg" | "pkg" | "xip"
        )
    })
}

const INSTALLER_ENTRY_LIMIT: usize = 2_048;
const WARM_INSTALLER_BUDGET: Duration = Duration::from_millis(120);

#[derive(Default)]
struct Hints {
    installers_truncated: bool,
    pending: Vec<PathBuf>,
    errors: BTreeMap<PathBuf, String>,
    sparse: BTreeMap<PathBuf, (u64, u64)>,
    manual: BTreeMap<PathBuf, u64>,
    review: BTreeMap<PathBuf, u64>,
    protected: BTreeMap<PathBuf, u64>,
}
impl Hints {
    fn observe(&mut self, p: &Path, alloc: u64, log: u64, file: bool) {
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        if file {
            if sparse(alloc, log) {
                self.sparse.insert(p.into(), (alloc, log));
            } else {
                self.sparse.remove(p);
            }
        }
        if matches!(name, "node_modules" | ".venv" | "CoreSimulator")
            || (name.starts_with("claude-") && p.parent() == Some(Path::new("/private/tmp")))
        {
            self.manual.entry(p.into()).or_insert(alloc);
        }
        if file && installer(p) {
            self.review.insert(p.into(), alloc);
        }
        if p.ends_with("Xcode/Archives")
            || p.ends_with(".ollama/models/blobs")
            || p.ends_with(".cache/huggingface/hub")
            || name == "Docker.raw"
            || name == "Containers"
            || name.contains("WeChat")
            || name.contains("xinWeChat")
            || name.ends_with(".photoslibrary")
            || (name == "state.vscdb" && p.iter().any(|s| s == "Cursor"))
        {
            if file {
                self.protected.insert(p.into(), alloc);
            } else {
                self.protected.entry(p.into()).or_insert(alloc);
            }
        }
    }
    fn installers(&mut self, root: &Path, allow: bool, deadline: Instant) {
        let Ok(meta) = fs::metadata(root) else { return };
        // Share one budget across both directories. Count every entry, including
        // non-installers and errors, before performing any per-file probes.
        let mut remaining = INSTALLER_ENTRY_LIMIT;
        for dir in [root.to_owned(), root.join("Downloads")] {
            if Instant::now() >= deadline {
                self.installers_truncated = true;
                return;
            }
            if dir != root && !permitted(&dir, allow, meta.dev()).is_some_and(|m| m.is_dir()) {
                continue;
            }
            let Ok(mut entries) = fs::read_dir(dir) else {
                self.installers_truncated = true;
                continue;
            };
            loop {
                if remaining == 0 || Instant::now() >= deadline {
                    self.installers_truncated = true;
                    return;
                }
                let Some(entry) = entries.next() else { break };
                remaining -= 1;
                let Ok(entry) = entry else {
                    self.installers_truncated = true;
                    continue;
                };
                let p = entry.path();
                if p.to_str().is_some() && installer(&p) {
                    if let Some(m) = permitted(&p, allow, meta.dev()).filter(|m| m.is_file()) {
                        self.observe(&p, m.blocks().saturating_mul(512), m.len(), true);
                    }
                }
            }
        }
    }

    fn shallow(&mut self, path: &Path, allow: bool, dev: u64, depth: u8) {
        let children = match fs::read_dir(path) {
            Ok(children) => children,
            Err(err) => {
                self.errors.insert(path.into(), err.to_string());
                return;
            }
        };
        for child in children.flatten() {
            let p = child.path();
            if p.to_str().is_none()
                || (!allow && macdisk::protected_path(&p))
                || macdisk::excluded(&p)
            {
                continue;
            }
            let meta = match fs::symlink_metadata(&p) {
                Ok(m) if !m.is_symlink() && !macdisk::placeholder(&m) && m.dev() == dev => m,
                Err(e) => {
                    self.errors.insert(p, e.to_string());
                    continue;
                }
                _ => continue,
            };
            self.observe(
                &p,
                meta.blocks().saturating_mul(512),
                meta.len(),
                meta.is_file(),
            );
            if meta.is_dir() {
                if meta.mode() & 0o444 == 0 || meta.mode() & 0o111 == 0 {
                    self.errors.insert(p, "Permission denied".into());
                } else if depth > 1
                    && !["node_modules", ".git", ".venv"]
                        .iter()
                        .any(|name| p.ends_with(name))
                {
                    // Avoid another walk through dependency trees already indexed by the scan.
                    self.shallow(&p, allow, dev, depth - 1)
                }
            }
        }
    }
    fn render(
        mut self,
        result: &mut Value,
        path: &Path,
        home: &Path,
        scan: &macdisk::DiskScan,
        allow: bool,
    ) {
        let sizes: BTreeMap<_, _> = scan
            .entries
            .iter()
            .map(|e| (Path::new(&e.path), e.allocated_bytes))
            .collect();
        let allocation = |p: &Path| {
            sizes.get(p).copied().or_else(|| {
                let view =
                    macdisk::get_disk_scan_view(scan.scan_id.clone(), p.to_str()?.to_owned())
                        .ok()?;
                view.entries
                    .iter()
                    .find(|e| Path::new(&e.path) == p)
                    .map(|e| e.allocated_bytes)
                    .or(Some(view.allocated_bytes))
            })
        };
        // Probe only recognized locations. The scan's top rows are intentionally
        // bounded and can omit smaller stores, including nested databases.
        for (p, m) in probes(path, allow) {
            self.observe(&p, m.blocks().saturating_mul(512), m.len(), m.is_file());
        }
        if path == home {
            if let Ok(entries) = fs::read_dir("/private/tmp") {
                for child in entries
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("claude-"))
                {
                    if let Ok(m) = fs::symlink_metadata(child.path()) {
                        if child.path().to_str().is_some()
                            && !m.is_symlink()
                            && !macdisk::placeholder(&m)
                        {
                            self.observe(
                                &child.path(),
                                m.blocks().saturating_mul(512),
                                m.len(),
                                m.is_file(),
                            )
                        }
                    }
                }
            }
        }
        let (native, warnings) = crate::agent_cleanup::native_candidates(path, allow, allocation);
        if !warnings.is_empty() {
            result["l1Warnings"] = json!(warnings);
        }
        self.write(result, path, allocation, native);
    }

    fn write(
        self,
        result: &mut Value,
        path: &Path,
        allocation: impl Fn(&Path) -> Option<u64>,
        native: Value,
    ) {
        let mut sparse: Vec<_> = self.sparse.into_iter().collect();
        sparse.sort_by_key(|(_, (_, log))| std::cmp::Reverse(*log));
        result["sparseFiles"] = Value::Array(
            sparse
                .into_iter()
                .take(5)
                .map(|(p, (a, l))| row(&p, a, l, 1, "file"))
                .collect(),
        );
        result["unreadable"] = json!({"count":self.errors.len(),"samples":self.errors.into_iter().take(10).map(|(p,err)|json!({"p":p,"err":err})).collect::<Vec<_>>()});
        let mut manual = Vec::new();
        for name in ["node_modules", ".venv"] {
            let mut count = 0;
            let mut total = 0u64;
            for (p, a) in &self.manual {
                if p.ends_with(name) {
                    count += 1;
                    total = total.saturating_add(allocation(p).unwrap_or(*a))
                }
            }
            if count > 0 {
                manual.push(json!({"kind":name,"count":count,"alloc":total}))
            }
        }
        for (p, a) in self
            .manual
            .into_iter()
            .filter(|(p, _)| !p.ends_with("node_modules") && !p.ends_with(".venv"))
            .take(10)
        {
            manual.push(json!({"p":p,"alloc":allocation(&p).unwrap_or(a),"action":if p.ends_with("CoreSimulator"){"xcrun simctl delete unavailable"}else{"Verify inactive session first"}}))
        }
        if self.installers_truncated {
            result["l2ReviewTruncated"] = json!(true);
        }
        let mut review: Vec<_> = self
            .review
            .into_iter()
            .filter(|(p, _)| {
                p.parent() == Some(path) || p.parent() == Some(path.join("Downloads").as_path())
            })
            .collect();
        review.sort_by_key(|(_, a)| std::cmp::Reverse(*a));
        let review: Vec<_> = review
            .into_iter()
            .take(10)
            .map(|(p, a)| json!({"p":p,"alloc":a,"rule":"Verify redundancy before deleting"}))
            .collect();
        let mut protected: Vec<_> = self
            .protected
            .into_iter()
            .filter_map(|(p, a)| {
                let size = allocation(&p).unwrap_or(a);
                let known = p
                    .strip_prefix(path)
                    .is_ok_and(|rel| KNOWN_PROBES.iter().any(|known| rel == Path::new(known)));
                if !known && size < 10 * 1024 * 1024 {
                    let text = p.to_string_lossy();
                    if size == 0
                        || [".app/", "/PlugIns/", "/Extensions/"]
                            .iter()
                            .any(|part| text.contains(part))
                    {
                        return None;
                    }
                }
                Some((known, size, p))
            })
            .collect();
        // Reserve space for recognized roots even while their sizes are pending.
        // Stable sorting keeps BTreeMap path order for ties within each group.
        protected.sort_by_key(|(known, size, _)| std::cmp::Reverse((*known, *size)));
        let mut protected: Vec<_> = protected
            .into_iter()
            .take(16)
            .map(|(_, size, p)| {
                json!({
                    "p": p,
                    "alloc": size,
                    "rule": "DO NOT raw rm -rf; manage in the owning app."
                })
            })
            .collect();
        for row in protected.iter_mut().chain(&mut manual) {
            if row["p"]
                .as_str()
                .is_some_and(|p| self.pending.iter().any(|q| q == Path::new(p)))
            {
                row["sizePending"] = json!(true);
            }
        }
        result["candidates"] =
            json!({"l1Native":native,"l1Manual":manual,"l2Review":review,"l3Protected":protected});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(files: u64, age: u64) -> macdisk::DiskScan {
        serde_json::from_value(json!({
            "scanId":"large-cache-fixture","status":"complete","roots":["/fixture"],
            "startedAtMs":1,"updatedAtMs":crate::agent_scan::now_ms()-age,"elapsedMs":1,
            "scannedFiles":files,"scannedDirectories":2,"allocatedBytes":1000,
            "logicalBytes":1000,"currentPath":"/fixture","entries":[],
            "applications":[],"issues":[],"issueCount":0,"cacheHit":true,"cacheAgeMs":age,
            "coverageComplete":true,"scopeNote":"fixture"
        }))
        .unwrap()
    }

    // Tests simulating a restart clear the shared process-local map.
    static RESTART: Mutex<()> = Mutex::new(());

    #[cfg(target_os = "macos")]
    #[test]
    fn confirmed_uninstall_invalidates_previous_scan_across_restart() {
        let _restart = RESTART.lock().unwrap();
        let (_fixture, session, app) =
            crate::application_service::tests::fixture(crate::cleanup_disposition::Mode::Permanent);
        let parent = app.parent().unwrap();
        let mut scan = snapshot(50_000, 5000);
        scan.roots = vec![parent.to_str().unwrap().into()];
        let mut server = super::super::Server {
            cleanup_profile: false,
            initialized: true,
            ready: true,
            cleanup_enabled: true,
            cleanup: crate::agent_cleanup::AgentCleanup::new(
                parent.parent().unwrap().join("journal"),
                true,
            )
            .unwrap(),
            jobs: Default::default(),
            applications: Some(session),
        };
        let preview = server
            .call("app_uninstall", json!({"action":"preview","paths":[app]}))
            .unwrap();
        assert!(fresh(&scan));
        scan.scan_id = format!("uninstall-before-{}", parent.display());
        let attach = |scan: &macdisk::DiskScan| {
            scans()
                .attach_cached(Some(scan.roots[0].clone()), false, scan.clone())
                .unwrap()
                .unwrap()
        };
        let prior = attach(&scan);
        let execute = json!({
            "action":"execute","confirmed":true,"mode":preview["mode"],
            "planId":preview["planId"],"selectedIds":[preview["items"][0]["id"]]
        });
        assert_eq!(scans().poll(&prior, 0, 1).unwrap()["invalidated"], false);
        let receipt = server.call("app_uninstall", execute.clone()).unwrap();
        assert_eq!(scans().poll(&prior, 0, 1).unwrap()["invalidated"], true);
        // Replaying a completed receipt must not cancel a later inspection.
        let mut after = scan.clone();
        after.scan_id.push_str("-after");
        after.updated_at_ms = crate::agent_scan::now_ms();
        let later = attach(&after);
        assert_eq!(server.call("app_uninstall", execute).unwrap(), receipt);
        assert_eq!(scans().poll(&later, 0, 1).unwrap()["invalidated"], false);
        assert_eq!(receipt["movedPaths"], json!([app]), "{receipt}");
        assert!(!app.exists());
        assert!(!fresh(&scan));
        BOUNDARIES.lock().unwrap().clear();
        assert!(!fresh(&scan));
    }

    #[test]
    fn partial_uninstall_invalidates_only_moved_paths_across_restart() {
        let _restart = RESTART.lock().unwrap();
        let mut scan = snapshot(50_000, 5000);
        scan.roots = vec!["/uninstall-fixture/Applications".into()];
        assert!(fresh(&scan));
        let mut receipt = json!({"movedPaths":["/uninstall-fixture/Applications/A.app"],
            "failures":[{"path":"/uninstall-fixture/Library/retained"}]});
        super::super::v2::publish_mutations(&Value::Null, &mut receipt);
        assert!(receipt.get("freshnessWarning").is_none());
        assert!(!fresh(&scan));
        BOUNDARIES.lock().unwrap().clear();
        assert!(!fresh(&scan));
        assert!(fresh_for(&["/uninstall-fixture/Library".into()], 1));
    }

    #[test]
    fn directory_removal_invalidates_cached_ancestors_across_restart() {
        let _restart = RESTART.lock().unwrap();
        let roots = ["/only-dirs".to_string()];
        assert!(fresh_for(&roots, 1));
        record_cleanup(
            &json!({}),
            &json!({"deletedFiles":0, "deletedDirs":2,
            "cleaned":[{"p":"/only-dirs/.npm/_cacache"}]}),
        )
        .unwrap();
        assert!(!fresh_for(&roots, 1));
        BOUNDARIES.lock().unwrap().clear();
        assert!(!fresh_for(&roots, 1));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn persisted_cleanup_boundaries_match_case_and_tmp_aliases_after_removal() {
        let _restart = RESTART.lock().unwrap();
        let root = format!("/tmp/Cublet-Freshness-{}", std::process::id());
        let cleaned = Path::new(&root).join("Projects/target");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(&cleaned).unwrap();
        fs::remove_dir_all(&root).unwrap();
        record_cleanup(&json!({"scope":cleaned}), &json!({"deletedFiles":1})).unwrap();
        let physical = format!("/private{}/projects", root.to_ascii_lowercase());
        assert!(!fresh_for(std::slice::from_ref(&physical), 1));
        BOUNDARIES.lock().unwrap().clear();
        assert!(!fresh_for(std::slice::from_ref(&physical), 1));
        assert!(!fresh_for(&[format!("{physical}/TARGET/debug")], 1));
        assert!(fresh_for(&[format!("{physical}2")], 1));
    }

    #[test]
    fn cleanup_boundaries_reject_persisted_parents_and_children_without_a_job() {
        let _restart = RESTART.lock().unwrap();
        let root = "/rsi-boundary-fixture/project";
        record_cleanup(&json!({"scope":root}), &json!({"deletedFiles":0})).unwrap();
        assert!(fresh_for(&[root.into()], 1));
        record_cleanup(&json!({"scope":root}), &json!({"deletedFiles":1})).unwrap();
        let at = BOUNDARIES.lock().unwrap()[Path::new(root)];
        BOUNDARIES.lock().unwrap().clear();
        assert!(fresh_for(&[root.into()], at + 1));
        for p in [
            root,
            "/rsi-boundary-fixture",
            "/rsi-boundary-fixture/project/target",
        ] {
            assert!(!fresh_for(&[p.into()], at - 1));
            assert!(fresh_for(&[p.into()], at));
        }
        assert!(fresh_for(&["/rsi-boundary-fixture/project2".into()], 1));
        record_cleanup(
            &json!({}),
            &json!({"deletedFiles":2,"state":"cancelled",
            "cleaned":[{"p":"/rsi-first/target"},{"p":"/rsi-second/target"}]}),
        )
        .unwrap();
        BOUNDARIES.lock().unwrap().clear();
        assert!(!fresh_for(&[root.into()], at - 1));
        assert!(!fresh_for(&["/rsi-first".into()], 1));
        assert!(!fresh_for(&["/rsi-second".into()], 1));
    }

    #[test]
    fn nested_browse_skips_sibling_growth_even_with_explicit_baseline() {
        let args = json!({"mode":"browse", "path":"/workspace/nested", "baselineId":"before"});
        let mut result = json!({"root":"/workspace/nested", "top":[{"p":"child"}]});
        // An unknown job would fail if browse tried to compare the workspace.
        growth(&mut result, "workspace-with-growing-sibling", &args, 15).unwrap();
        assert!(result.get("growth").is_none());
        assert!(result.get("history").is_none());
    }

    fn pending_task(path: &str, allow: bool) -> Arc<Presentation> {
        let binding = Arc::new(Binding::default());
        binding.target.set((Some(path.into()), allow)).unwrap();
        Arc::new(Presentation {
            id: path.into(),
            binding,
            roots: OnceLock::new(),
            cancelled: AtomicBool::new(false),
            progress: Mutex::new(json!({})),
            quick: OnceLock::new(),
            result: OnceLock::new(),
        })
    }

    #[test]
    fn unrelated_pending_inspection_does_not_block_native_cancel() {
        let a = pending_task("/a", false);
        a.binding.native.set("scan-a".into()).unwrap();
        a.cancelled.store(true, Ordering::Release);
        let mut pending = Pending {
            tasks: VecDeque::from([
                a.clone(),
                pending_task("/b", false),
                pending_task("/a", true),
            ]),
            deferred: BTreeMap::new(),
        };
        assert_eq!(
            pending.take_orphans(Some(("scan-a", &a.binding))),
            ["scan-a"]
        );
        assert!(pending.take_orphans(None).is_empty());
    }

    #[test]
    fn deferred_cancel_rechecks_cache_attachment_and_consumer_exit() {
        for native in [Some("cached-b"), Some("scan-a"), None] {
            let a = pending_task("/same", false);
            a.binding.native.set("scan-a".into()).unwrap();
            a.cancelled.store(true, Ordering::Release);
            let b = pending_task("/same", false);
            let mut pending = Pending {
                tasks: VecDeque::from([a.clone(), b.clone()]),
                deferred: BTreeMap::new(),
            };
            assert!(pending
                .take_orphans(Some(("scan-a", &a.binding)))
                .is_empty());
            pending.tasks.pop_front(); // A can be evicted before B resolves.
            if let Some(id) = native {
                b.binding.native.set(id.into()).unwrap();
            }
            if native != Some("cached-b") {
                assert!(pending.take_orphans(None).is_empty());
                b.result.set(Err("consumer exited".into())).unwrap();
            }
            assert_eq!(pending.take_orphans(None), ["scan-a"]);
        }
    }

    #[test]
    fn zero_wait_presentations_are_independent_even_before_scan_admission() {
        let held = ADMISSION.lock().unwrap();
        let args = json!({"path":"/rsi-pending-fixture","waitMs":0,"refresh":false});
        let start = Instant::now();
        let first = inspect(&args, false).unwrap();
        let second = start_inspection(&args, false, false).unwrap();
        assert_ne!(first["jobId"], second["jobId"]);
        for p in [&first, &second] {
            let state =
                status(&json!({"jobId":p["jobId"],"waitMs":0,"cancel":true}), false).unwrap();
            assert_eq!(state["state"], "running");
        }
        drop(held);
        assert!(start.elapsed() < Duration::from_secs(1));
        for p in [&second, &first, &second] {
            let state = status(&json!({"jobId":p["jobId"]}), false).unwrap();
            assert_eq!(state["state"], "cancelled");
            assert_eq!(state["jobId"], p["jobId"]);
        }
    }

    #[test]
    fn default_triage_reuses_only_large_recent_completed_snapshots() {
        for args in [json!({}), json!({"mode":"triage"})] {
            let hit = inspection_cache(&args, || Some(snapshot(50_000, RECENT_MS - 1))).unwrap();
            assert!(inspection_cache(&args, || Some(snapshot(49_999, 0))).is_none());
            assert!(inspection_cache(&args, || Some(snapshot(8_700_000, RECENT_MS))).is_none());
            let mut partial = hit;
            partial.freshness = "partial".into();
            assert!(inspection_cache(&args, || Some(partial)).is_none());
        }
        for args in [
            json!({"refresh":true}),
            json!({"mode":"growth"}),
            json!({"mode":"growth","refresh":false}),
            json!({"mode":"browse"}),
            json!({"jobId":"existing"}),
        ] {
            assert!(
                inspection_cache(&args, || panic!("unexpected cache lookup for {args}")).is_none()
            );
        }
        assert!(
            inspection_cache(&json!({"refresh":false}), || Some(snapshot(1, RECENT_MS))).is_some()
        );
    }

    #[test]
    fn live_triage_surfaces_incomplete_cache_discovery() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("cublet-l1-warnings-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&root, root.join(".npm")).unwrap();
        for n in 0..65 {
            fs::create_dir_all(root.join(format!("project-{n}/target"))).unwrap();
        }
        let mut result = json!({});
        Hints::default().render(&mut result, &root, Path::new("/"), &snapshot(1, 0), true);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(
            result["l1Warnings"],
            json!(["cacheInspectionFailed", "candidateLimit"])
        );
        assert!(result["candidates"]["l1Native"].is_array());
    }

    #[test]
    fn warm_probes_rank_indexed_directories_live_files_and_installers() {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("cublet-warm-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut scan = snapshot(50_000, 1);
        let wechat = root.join(KNOWN_PROBES[3]);
        let hub = root.join(".cache/huggingface/hub");
        for (p, n) in [(&wechat, 100_000_000), (&hub, 500_000)] {
            fs::create_dir_all(p).unwrap();
            scan.treemap_entries.push(macdisk::DiskEntry {
                path: p.to_str().unwrap().into(),
                name: "fixture".into(),
                parent_path: p.parent().unwrap().to_str().unwrap().into(),
                kind: "directory".into(),
                allocated_bytes: n,
                logical_bytes: n,
                file_count: 1,
                directory_count: 0,
                complete: true,
            });
        }
        for (rel, n) in [
            (KNOWN_PROBES[4], 42),
            ("WeChatZero", 0),
            ("Tool.app/Contents/WeChatPayCLI.app", 5 * 1024 * 1024),
            ("PlugIns/WeChat", 90),
        ] {
            let mut item = scan.treemap_entries[0].clone();
            item.path = root.join(rel).to_str().unwrap().into();
            item.allocated_bytes = n;
            scan.entries.push(item);
        }
        let docker = root.join(KNOWN_PROBES[4]);
        for (p, n) in [
            (&docker, 1_048_576),
            (&root.join("Downloads/z.dmg"), 131072),
            (&root.join("a.xip"), 4096),
        ] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, vec![1; n]).unwrap();
        }
        let bytes = fs::metadata(&docker).unwrap().blocks() * 512;
        for freshness in ["cached", "historical"] {
            let mut result = json!({});
            snapshot_fields(
                &mut result,
                &scan,
                &root,
                true,
                &json!({}),
                freshness,
                true,
                None,
            );
            let c = &result["candidates"];
            assert_eq!(c["l3Protected"].as_array().unwrap().len(), 4, "{c}");
            assert_eq!(
                c["l3Protected"][3]["p"],
                json!(root.join("Library/Containers"))
            );
            assert_eq!(c["l3Protected"][3]["sizePending"], true);
            assert_eq!(c["l3Protected"][0]["p"], json!(wechat));
            assert_eq!(c["l3Protected"][1]["alloc"], bytes);
            assert_eq!(c["l3Protected"][2]["p"], json!(hub));
            assert_eq!(c["l2Review"][0]["p"], json!(root.join("Downloads/z.dmg")));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn live_docker_probe_clears_cached_sparsity_and_refreshes_allocation() {
        use std::io::Write;

        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("cublet-sparse-docker-{}", std::process::id()));
        let docker = root.join(KNOWN_PROBES[4]);
        fs::create_dir_all(docker.parent().unwrap()).unwrap();
        let mut file = fs::File::create(&docker).unwrap();
        file.set_len(16 * 1024 * 1024).unwrap();
        let cached = file.metadata().unwrap();
        let old_alloc = cached.blocks() * 512;
        assert!(sparse(old_alloc, cached.len()));
        let mut scan = snapshot(50_000, 1);
        scan.entries.push(macdisk::DiskEntry {
            path: docker.to_str().unwrap().into(),
            name: "Docker.raw".into(),
            parent_path: docker.parent().unwrap().to_str().unwrap().into(),
            kind: "file".into(),
            allocated_bytes: old_alloc,
            logical_bytes: cached.len(),
            file_count: 1,
            directory_count: 0,
            complete: true,
        });

        file.write_all(&vec![1; 5 * 1024 * 1024]).unwrap();
        let live = file.metadata().unwrap();
        let alloc = live.blocks() * 512;
        assert_eq!(live.len(), cached.len());
        assert!(!sparse(alloc, live.len()));
        let mut result = json!({});
        snapshot_fields(
            &mut result,
            &scan,
            &root,
            true,
            &json!({}),
            "cached",
            true,
            None,
        );
        fs::remove_dir_all(root).unwrap();
        assert_eq!(result["sparseFiles"], json!([]));
        let protected = &result["candidates"]["l3Protected"][0];
        assert_eq!(protected["p"], json!(docker));
        assert_eq!(protected["alloc"], alloc);
    }

    #[test]
    fn pending_archives_survive_a_full_page_of_incidental_matches() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("cublet-protected-page-{}", std::process::id()));
        let archives = root.join("Library/Developer/Xcode/Archives");
        fs::create_dir_all(&archives).unwrap();
        let mut scan = snapshot(50_000, 1);
        for n in 1..=20 {
            scan.entries.push(macdisk::DiskEntry {
                path: root.join(format!("WeChat-{n}")).to_str().unwrap().into(),
                name: format!("WeChat-{n}"),
                parent_path: root.to_str().unwrap().into(),
                kind: "directory".into(),
                allocated_bytes: n,
                logical_bytes: n,
                file_count: 1,
                directory_count: 0,
                complete: true,
            });
        }
        let mut result = json!({});
        snapshot_fields(
            &mut result,
            &scan,
            &root,
            true,
            &json!({}),
            "cached",
            true,
            None,
        );
        let rows = result["candidates"]["l3Protected"].as_array().unwrap();
        assert_eq!(rows.len(), 16);
        assert_eq!(rows[0]["p"], json!(archives));
        assert_eq!(rows[0]["sizePending"], true);
        assert_eq!(rows[1]["alloc"], 20);
        assert_eq!(rows[15]["alloc"], 6);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn warm_installers_reach_downloads_after_more_than_512_home_entries() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("cublet-downloads-{}", std::process::id()));
        let downloads = root.join("Downloads");
        fs::create_dir_all(&downloads).unwrap();
        for n in 0..600 {
            fs::write(root.join(n.to_string()), b"").unwrap();
        }
        for name in ["first.dmg", "second.dmg", "third.pkg", "fourth.xip"] {
            fs::write(downloads.join(name), b"installer").unwrap();
        }
        let mut result = json!({});
        snapshot_fields(
            &mut result,
            &snapshot(50_000, 1),
            &root,
            true,
            &json!({}),
            "cached",
            true,
            None,
        );
        assert!(result.get("l2ReviewTruncated").is_none());
        assert_eq!(
            result["candidates"]["l2Review"].as_array().unwrap().len(),
            4
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn warm_installer_budget_counts_both_directories_and_reports_truncation() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("cublet-installers-{}", std::process::id()));
        let downloads = root.join("Downloads");
        fs::create_dir_all(&downloads).unwrap();
        fs::write(root.join("other"), b"").unwrap();
        for i in 0..=INSTALLER_ENTRY_LIMIT {
            fs::write(downloads.join(format!("{i}.dmg")), b"").unwrap();
        }
        let mut hints = Hints::default();
        hints.installers(&root, true, Instant::now() + Duration::from_secs(10));
        assert_eq!(hints.review.len(), INSTALLER_ENTRY_LIMIT - 2);
        assert!(hints.installers_truncated);
        let mut expired = Hints::default();
        expired.installers(&root, true, Instant::now());
        assert!(expired.installers_truncated && expired.review.is_empty());
        for freshness in ["cached", "historical"] {
            let mut result = json!({});
            snapshot_fields(
                &mut result,
                &snapshot(50_000, 1),
                &root,
                true,
                &json!({}),
                freshness,
                true,
                None,
            );
            assert_eq!(result["l2ReviewTruncated"], true);
            assert!(result["candidates"]["l2Review"].as_array().unwrap().len() <= 10);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unindexed_known_directories_are_pending_only_when_confirmed() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("cublet-pending-{}", std::process::id()));
        for rel in [
            "Library/Developer/Xcode/Archives",
            "Library/Developer/CoreSimulator",
        ] {
            fs::create_dir_all(root.join(rel)).unwrap();
        }
        std::os::unix::fs::symlink(root.join("Library"), root.join(".cache")).unwrap();
        fs::create_dir_all(root.join("Library/huggingface/hub")).unwrap();
        for freshness in ["cached", "historical"] {
            let mut result = json!({});
            snapshot_fields(
                &mut result,
                &snapshot(50_000, 1),
                &root,
                true,
                &json!({}),
                freshness,
                true,
                None,
            );
            for (key, rel) in [
                ("l3Protected", "Library/Developer/Xcode/Archives"),
                ("l1Manual", "Library/Developer/CoreSimulator"),
            ] {
                let rows = result["candidates"][key].as_array().unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["p"], json!(root.join(rel)));
                assert_eq!(rows[0]["alloc"], 0);
                assert_eq!(rows[0]["sizePending"], true);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cold_progress_reuses_inventory_and_keeps_larger_partial_rows() {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("cublet-cold-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let cache = root.join("Library/Caches/pip");
        for p in [
            cache.join("data"),
            root.join("Downloads/one.dmg"),
            root.join(KNOWN_PROBES[4]),
            root.join(".cache/huggingface/hub/model"),
        ] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, vec![1; 8192]).unwrap();
        }
        std::os::unix::fs::symlink(&cache, root.join(".ollama")).unwrap();
        let quick = OnceLock::new();
        let mut scan = snapshot(1, 0);
        scan.status = "running".into();
        scan.entries.push(macdisk::DiskEntry {
            path: cache.to_str().unwrap().into(),
            name: "pip".into(),
            parent_path: cache.parent().unwrap().to_str().unwrap().into(),
            kind: "directory".into(),
            allocated_bytes: 100_000_000,
            logical_bytes: 100_000_000,
            file_count: 1,
            directory_count: 0,
            complete: true,
        });
        for partial in [None, Some(&scan)] {
            let mut result = json!({"state":"running"});
            progress_fields(
                &mut result,
                partial,
                &root,
                Path::new("/"),
                true,
                &json!({}),
                true,
                &quick,
            )
            .unwrap();
            assert_eq!(result["coldStart"], true);
            let c = &result["candidates"];
            assert_eq!(c["l1Native"][0]["provider"], "pip_cache");
            assert_eq!(c["l2Review"][0]["p"], "Downloads/one.dmg");
            let protected = c["l3Protected"].as_array().unwrap();
            for rel in [
                "Library/Containers",
                KNOWN_PROBES[4],
                ".cache/huggingface/hub",
            ] {
                assert!(protected.iter().any(|row| row["p"] == rel), "{c}");
            }
            if partial.is_some() {
                assert_eq!(c["l1Native"][0]["alloc"], 100_000_000);
            } else {
                fs::remove_file(root.join("Downloads/one.dmg")).unwrap();
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cached_triage_marks_indexed_roots_unchecked_and_skips_empty_duplicates() {
        let mut scan = snapshot(8_700_000, 1000);
        let root = Path::new("/fixture");
        let paths = crate::agent_cleanup::fixed_cache_paths(root);
        assert_eq!(paths.len(), 15);
        assert!(paths.contains(&root.join(".cargo/registry/cache")));
        assert!(!paths.contains(&root.join(".cargo/registry/src")));
        assert!(!paths.contains(&root.join(".cargo/git/checkouts")));
        for (index, path) in paths.iter().enumerate() {
            scan.entries.push(macdisk::DiskEntry {
                path: path.to_string_lossy().into_owned(),
                name: "fixture".into(),
                parent_path: path.parent().unwrap().to_string_lossy().into_owned(),
                kind: "directory".into(),
                allocated_bytes: index as u64,
                logical_bytes: 90,
                file_count: 1,
                directory_count: 1,
                complete: true,
            });
        }
        let mut result = json!({});
        snapshot_fields(
            &mut result,
            &scan,
            root,
            true,
            &json!({"limit":1}),
            "cached",
            true,
            None,
        );
        compact_paths(&mut result, root);
        assert_eq!(result["top"].as_array().unwrap().len(), 1);
        let rows = result["candidates"]["l1Native"].as_array().unwrap();
        assert_eq!(rows.len(), paths.len() - 1);
        for (index, p) in paths.iter().enumerate().skip(1) {
            let row = rows
                .iter()
                .find(|r| r["p"] == json!(p.strip_prefix(root).unwrap()))
                .unwrap();
            assert_eq!(row["alloc"], index);
            assert_eq!(row["activityChecked"], false);
            assert!(row.get("active").is_none());
        }
        assert!(result["cacheNote"]
            .as_str()
            .unwrap()
            .contains("refresh=true"));
        assert_eq!(result["updatedAtMs"], scan.updated_at_ms);
    }

    fn growth_entry(n: i64) -> macdisk::DiskScanComparisonEntry {
        macdisk::DiskScanComparisonEntry {
            path: format!("/{n}"),
            name: n.to_string(),
            parent_path: "/".into(),
            kind: "directory".into(),
            before_bytes: (-n).max(0) as u64,
            after_bytes: n.max(0) as u64,
            growth_bytes: n.max(0) as u64,
            reduction_bytes: (-n).max(0) as u64,
            net_bytes: n,
            detail_limited: false,
        }
    }

    #[test]
    fn growth_leaders_survive_reductions_beyond_both_page_caps() {
        let mut g = macdisk::DiskScanComparison {
            status: "ready".into(),
            entries: (-1500..-100).chain([1, 2]).map(growth_entry).collect(),
            ..Default::default()
        };
        g.rank_changes();
        assert!(g.entries.len() > 200);
        assert!(g.entries.iter().all(|e| e.net_bytes < 0));
        let mut result = json!({});
        growth_fields(&mut result, &g, true, 10);
        assert_eq!(
            result["growth"]["topGrew"],
            json!([
                {"p":"/2","delta":2,"alloc":2},
                {"p":"/1","delta":1,"alloc":1}
            ])
        );
    }

    #[test]
    fn growth_uses_utc_milliseconds_and_ten_largest_positive_deltas() {
        let mut g = macdisk::DiskScanComparison {
            status: "ready".into(),
            baseline_updated_at_ms: Some(1797917861006),
            current_updated_at_ms: 1797917862017,
            entries: (0..15).map(growth_entry).collect(),
            ..Default::default()
        };
        g.rank_changes();
        let mut result = json!({});
        growth_fields(&mut result, &g, true, 100);
        let growth = &result["growth"];
        assert_eq!(growth["baselineIso"], "2026-12-22T05:37:41.006Z");
        assert_eq!(growth["currentIso"], "2026-12-22T05:37:42.017Z");
        assert_eq!(growth["topGrew"].as_array().unwrap().len(), 10);
        assert_eq!(growth["topGrew"][0]["delta"], 14);
        growth_fields(&mut result, &g, true, 2);
        assert_eq!(result["growth"]["topGrew"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn home_progress_scopes_merged_history_and_partial_rows_without_discovery() {
        let home = fs::canonicalize(std::env::temp_dir()).unwrap();
        let entry = |p: &Path, bytes| {
            json!({
                "path":p,"name":"fixture","parentPath":p.parent(),"kind":"directory",
                "allocatedBytes":bytes,"logicalBytes":bytes,"fileCount":1,"directoryCount":1,"complete":true
            })
        };
        let mut scan: macdisk::DiskScan = serde_json::from_value(json!({
            "scanId":"test","status":"complete","roots":[home,"/Applications"],"startedAtMs":1,
            "updatedAtMs":2,"elapsedMs":1,"scannedFiles":2,"scannedDirectories":2,
            "allocatedBytes":1000,"logicalBytes":1000,"currentPath":home,
            "entries":[entry(&home,100),entry(&home.join("project/target"),90),
                       entry(Path::new("/Applications/large.app"),900)],
            "applications":[],"issues":[],"issueCount":0,"cacheHit":false,"cacheAgeMs":0,
            "coverageComplete":true,"scopeNote":"fixture"
        }))
        .unwrap();
        for (status, freshness) in [("complete", "historical"), ("running", "partial")] {
            scan.status = status.into();
            scan.coverage_complete = status == "complete";
            let mut result = json!({"state":"running"});
            progress_fields(
                &mut result,
                Some(&scan),
                &home,
                &home,
                true,
                &json!({"limit":1}),
                true,
                &OnceLock::new(),
            )
            .unwrap();
            assert_eq!(result["freshness"], freshness);
            assert_eq!(result["volume"]["path"], json!(home));
            assert!(result["apfsLocalSnapshots"].is_object());
            assert!(result["cacheAgeMs"].is_u64());
            assert_eq!(result["allocatedBytes"], 100);
            assert_eq!(result["top"][0]["p"], "project/target");
            assert!(result.get("nextOffset").is_none());
            assert_eq!(result["candidates"]["l1Native"][0]["activity"], "unchecked");
            assert!(!result.to_string().contains("/Applications"));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fda_requires_a_readable_regular_sentinel() {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("cublet-fda-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let db = root.join("Library/Application Support/com.apple.TCC/TCC.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        assert_eq!(full_disk_access(&root), "unknown");
        fs::write(&db, b"fixture").unwrap();
        assert_eq!(full_disk_access(&root), "available");
        fs::remove_file(&db).unwrap();
        std::os::unix::fs::symlink("/dev/null", &db).unwrap();
        assert_ne!(full_disk_access(&root), "available");
        fs::remove_dir_all(root).unwrap();
    }
}
