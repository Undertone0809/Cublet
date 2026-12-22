//! MCP batch compilation. Explicit paths narrow authority and are never
//! recursively interpreted as containers.
use super::*;
use ecosystem::Counts;
use std::collections::{BTreeSet, VecDeque};

pub(crate) fn kind(path: &Path) -> Option<&'static str> {
    ecosystem::provider(path).or_else(|| match path.file_name()?.to_str()? {
        "target" => Some("rust_target"),
        "go-build" => Some("go_build_cache"),
        _ => None,
    })
}

const GO_CACHE_ROOTS: [&str; 2] = ["Library/Caches/go-build", ".cache/go-build"];

pub(crate) fn fixed_cache_paths(scope: &Path) -> Vec<PathBuf> {
    ecosystem::ROOTS
        .iter()
        .map(|(_, suffix, _)| *suffix)
        .chain(GO_CACHE_ROOTS)
        .map(|suffix| scope.join(suffix))
        .collect()
}

#[derive(Default)]
struct Discovery {
    paths: BTreeSet<PathBuf>,
    warnings: BTreeSet<&'static str>,
}

impl Discovery {
    // An absent optional cache is normal. Inspect each component relative to
    // the authorized directory to distinguish ENOENT without following links.
    fn fixed(&mut self, scope: &Path, root: &File, path: PathBuf) {
        let mut parent = None;
        for name in path.strip_prefix(scope).unwrap().iter() {
            let dir = parent.as_ref().unwrap_or(root);
            match stat_child_io(dir, name) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Ok(st) if !stat_is_placeholder(&st) && !cloud_path(&path) => {
                    if let Ok(child) = open_child(dir, name) {
                        if child.metadata().is_ok_and(|m| !placeholder(&m)) {
                            parent = Some(child);
                            continue;
                        }
                    }
                }
                _ => {}
            }
            self.warnings.insert("cacheInspectionFailed");
            return;
        }
        self.paths.insert(path);
    }
}

fn report_discovery(mut receipt: Value, warnings: BTreeSet<&str>) -> Value {
    if !warnings.is_empty() {
        receipt["discoveryTruncated"] = json!(true);
        receipt["discoveryWarnings"] = json!(warnings);
    }
    receipt
}

fn discover(
    scope: &Path,
    protected: bool,
    cancel: &AtomicBool,
    providers: Option<&Vec<Value>>,
) -> Discovery {
    let allowed = |path: &Path| protected || !crate::macdisk::protected_path(path);
    let enabled = |k: &str| providers.is_none_or(|list| list.iter().any(|v| v == k));
    let mut result = Discovery::default();
    if !allowed(scope) {
        return result;
    }
    let Ok((_, root)) = safe_root(scope) else {
        result.warnings.insert("scopeInspectionFailed");
        return result;
    };
    if let Some(k) = kind(scope) {
        if enabled(k) {
            result.paths.insert(scope.to_owned());
        }
        return result;
    }
    for &(k, suffix, _) in ecosystem::ROOTS {
        if !enabled(k) {
            continue;
        }
        let mut path = scope.join(suffix);
        for ancestor in Path::new(suffix).ancestors().skip(1) {
            if scope.ends_with(ancestor) {
                path = scope.join(Path::new(suffix).strip_prefix(ancestor).unwrap());
                break;
            }
        }
        if allowed(&path) {
            result.fixed(scope, &root, path);
        }
    }
    if !enabled("go_build_cache") && !enabled("rust_target") {
        return result;
    }
    for suffix in GO_CACHE_ROOTS {
        let p = scope.join(suffix);
        if enabled("go_build_cache") && allowed(&p) {
            result.fixed(scope, &root, p);
        }
    }
    let mut queue = VecDeque::from([(scope.to_owned(), 0)]);
    let mut remaining = 50_000;
    let mut directories = 0;
    while let Some((dir, depth)) = queue.pop_front() {
        directories += 1;
        if directories > 4096 {
            result.warnings.insert("directoryLimit");
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            result.warnings.insert("cancelled");
            break;
        }
        if safe_root(&dir).is_err() {
            result.warnings.insert("directoryInspectionFailed");
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            result.warnings.insert("directoryReadFailed");
            continue;
        };
        for entry in entries {
            if remaining == 0 {
                result.warnings.insert("entryLimit");
                return result;
            }
            remaining -= 1;
            let Ok(entry) = entry else {
                result.warnings.insert("entryReadFailed");
                continue;
            };
            let name = entry.file_name();
            if goal::pruned_discovery_name(&name)
                || name.as_bytes().starts_with(b".")
                || name == "Library"
            {
                continue;
            }
            let path = entry.path();
            let Ok(ty) = entry.file_type() else {
                result.warnings.insert("entryInspectionFailed");
                continue;
            };
            if !ty.is_dir() || !allowed(&path) {
                continue;
            }
            if name.to_str().is_none() {
                result.warnings.insert("nonUtf8Directory");
                continue;
            }
            if let Some(k) = kind(&path) {
                if enabled(k) {
                    result.paths.insert(path);
                    if result.paths.len() >= 64 {
                        result.warnings.insert("candidateLimit");
                        return result;
                    }
                }
            } else if !cloud_path(&path) {
                if depth >= 11 {
                    result.warnings.insert("depthLimit");
                } else if queue.len() >= 4096 {
                    result.warnings.insert("directoryLimit");
                } else {
                    queue.push_back((path, depth + 1));
                }
            }
        }
    }
    result
}

fn cargo_lock(dir: &File) -> Result<Option<File>, GuardFailure> {
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c".cargo-lock".as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(e.to_string().into());
    }
    let lock = unsafe { File::from_raw_fd(fd) };
    if !lock.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Invalid Cargo lock".into());
    }
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
            return Err(GuardFailure {
                disposition: GuardDisposition::ObservedActive,
                message: "active .cargo-lock".into(),
            });
        }
        return Err(os_error().into());
    }
    Ok(Some(lock))
}

pub(crate) fn native_candidates(
    scope: &Path,
    allow_protected: bool,
    allocation: impl Fn(&Path) -> Option<u64>,
) -> (Value, BTreeSet<&'static str>) {
    let cancel = AtomicBool::new(false);
    let mut guard = ecosystem::Guard::default();
    let mut rows = vec![];
    let Discovery {
        paths,
        mut warnings,
    } = discover(scope, allow_protected, &cancel, None);
    for path in paths {
        let Some(provider) = kind(&path) else {
            continue;
        };
        let Ok((_, dir)) = safe_root(&path) else {
            warnings.insert("cacheInspectionFailed");
            continue;
        };
        let eco = ecosystem::provider(&path).is_some();
        if !eco && validate_kind(provider, &path, &dir).is_err() {
            continue;
        }
        let check = match provider {
            "rust_target" => cargo_lock(&dir).map(drop),
            "go_build_cache" => Ok(()),
            _ => guard.check(provider),
        };
        let alloc = allocation(&path).unwrap_or_else(|| {
            if eco {
                return ecosystem::inventory(&path, &cancel).map_or(0, |i| i.counts.alloc);
            }
            walkdir::WalkDir::new(&path)
                .same_file_system(true)
                .into_iter()
                .flatten()
                .take(MAX_ENTRIES)
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.blocks() * 512)
                .sum()
        });
        let mut row = json!({"provider":provider,"p":path,"alloc":alloc});
        // Triage can observe activity, but only cleanup runs the full guards.
        if matches!(&check, Err(e) if e.disposition == GuardDisposition::ObservedActive) {
            row["active"] = json!(true);
        } else {
            row["activityChecked"] = json!(false);
        }
        if let Err(e) = check {
            row["reason"] = json!(e.message)
        }
        rows.push(row);
    }
    (Value::Array(rows), warnings)
}

// Child receipts include a bounded sample of issues, not necessarily a
// top-level error. Keep the exact count and one reason per target.
fn partial_summary(receipt: &Value) -> Option<(u64, String)> {
    let count = receipt["retainedEntries"].as_u64().unwrap_or_default();
    let issues = receipt["issues"].as_array().map_or(&[][..], Vec::as_slice);
    if receipt["state"] != "partial" && count == 0 && issues.is_empty() {
        return None;
    }
    let reason = issues
        .iter()
        .find_map(|issue| issue["reason"].as_str())
        .unwrap_or("Cleanup only partially completed; some entries were retained");
    Some((count, reason.to_owned()))
}

impl AgentCleanup {
    fn explicit_roots(
        &self,
        list: &[Value],
        scope: Option<&Path>,
        providers: Option<&Vec<Value>>,
    ) -> Result<Vec<PathBuf>, String> {
        let mut paths = Vec::with_capacity(list.len());
        for item in list {
            let path = Path::new(item.as_str().ok_or("Invalid path")?);
            if scope.is_some_and(|s| !path.starts_with(s))
                || !path.is_absolute()
                || path.components().any(|c| matches!(c, Component::ParentDir))
            {
                return Err("Path outside scope".into());
            }
            // Normalize separators without resolving symlinks into new authority.
            paths.push(path.components().collect::<PathBuf>());
        }
        paths.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then_with(|| a.cmp(b))
        });
        paths.dedup();
        let mut roots: Vec<PathBuf> = Vec::new();
        for path in paths {
            let covered = roots.iter().any(|root| {
                if !path.starts_with(root)
                    || root.starts_with(&self.inner.journal)
                    || self.inner.journal.starts_with(root)
                {
                    return false;
                }
                let Some(provider) = kind(root) else {
                    return false;
                };
                if providers.is_some_and(|p| !p.iter().any(|k| k == provider)) {
                    return false;
                }
                safe_root(root).is_ok_and(|(_, dir)| {
                    ecosystem::provider(root).is_some()
                        || validate_kind(provider, root, &dir).is_ok()
                })
            });
            if !covered {
                roots.push(path);
            }
        }
        Ok(roots)
    }

    pub(crate) fn reclaim(&self, args: &Value, cancel: &AtomicBool) -> Result<Value, String> {
        let execute = args["mode"] == "execute";
        if execute {
            if !self.inner.allow_cleanup {
                return Err("Cleanup disabled".into());
            }
            crate::cleanup_disposition::require_space_reclaim_mode()?;
        }
        let start = Instant::now();
        let _lock = execute
            .then(|| self.execution_lock(cancel, start))
            .transpose()?;
        let providers = args["providers"].as_array();
        let scope = args["scope"].as_str().map(Path::new);
        let selected = args["paths"]
            .as_array()
            .map(|list| self.explicit_roots(list, scope, providers))
            .transpose()?;
        let base = scope
            .or_else(|| selected.as_ref()?.first().map(PathBuf::as_path))
            .ok_or("Expected scope or paths")?;
        let (base_dir, volume) = safe_root(base)?;
        let base = base_dir.as_path();
        let identity = Identity::metadata(&volume.metadata().map_err(|e| e.to_string())?);
        let (initial, total) = volume_available(&volume)?;
        let target = args["targetAvailableBytes"].as_u64().or_else(|| {
            args["reclaimBytes"]
                .as_u64()
                .map(|n| initial.saturating_add(n))
        });
        if execute && target.is_some_and(|n| n > total) {
            return Err("Requested goal exceeds volume capacity".into());
        }
        let goal = target.map(|target| GoalLimit {
            scope: base.to_owned(),
            identity: identity.clone(),
            target,
        });
        let (paths, warnings) = if let Some(paths) = selected {
            (paths, BTreeSet::new())
        } else {
            let Discovery { paths, warnings } = discover(base, true, cancel, providers);
            (paths.into_iter().collect(), warnings)
        };
        let mut targets = vec![];
        let mut retained = vec![];
        let mut retained_entries = 0u64;
        let mut partial = false;
        let mut cleaned = vec![];
        let mut totals = Counts::default();
        let mut guard = ecosystem::Guard::default();
        let mut errors = vec![];
        for path in paths {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if execute {
                if let Some(goal) = &goal {
                    match goal.available() {
                        Ok(n) if n >= goal.target => break,
                        Ok(_) => (),
                        Err(e) => {
                            errors.push(e);
                            break;
                        }
                    }
                }
            }
            let provider = kind(&path).unwrap_or("unknown");
            if providers.is_some_and(|p| !p.iter().any(|k| k == provider)) {
                continue;
            }
            let mut counts = Counts::default();
            let mut stop = false;
            let mut summary = None;
            let outcome = (|| -> Result<(), GuardFailure> {
                check_budget(cancel, start, EXECUTE_SECONDS)?;
                if provider == "unknown"
                    || path.starts_with(&self.inner.journal)
                    || self.inner.journal.starts_with(&path)
                {
                    return Err("Not an authorized cache".into());
                }
                let (_, current) = safe_root(base)?;
                if !identity.same_object(&Identity::metadata(
                    &current.metadata().map_err(|e| e.to_string())?,
                )) {
                    stop = true;
                    return Err("Authorized scope changed".into());
                }
                let (_, dir) = safe_root(&path)?;
                if dir.metadata().map_err(|e| e.to_string())?.dev() != identity.dev {
                    return Err("Different volume".into());
                }
                if ecosystem::provider(&path).is_some() {
                    let inventory = ecosystem::inventory(&path, cancel)?;
                    if !inventory.matches(&dir)? {
                        return Err("Selected cache directory changed".into());
                    }
                    if !execute {
                        counts = inventory.counts;
                        return guard.check_root(provider, &path);
                    }
                    let mut execution = ecosystem::Execution {
                        guard: Default::default(),
                        counts: Default::default(),
                        cancel,
                        goal: goal.as_ref(),
                        start,
                    };
                    let result = execution.execute(inventory);
                    counts = execution.counts;
                    return result;
                }
                let plan = self.build_plan(&id()?, provider, &path, cancel)?;
                if !plan.root_identity.same_object(&Identity::metadata(
                    &dir.metadata().map_err(|e| e.to_string())?,
                )) {
                    return Err("Selected cache directory changed".into());
                }
                if !execute {
                    counts.files = plan.entries.len() as u64;
                    counts.alloc = plan.allocated;
                    counts.logical = plan.logical
                }
                // The exact-plan engine holds profile locks (debug/.cargo-lock,
                // etc.). Hold the distinct target/.cargo-lock if it already exists.
                let _target_lock = if provider == "rust_target" {
                    cargo_lock(&dir)?
                } else {
                    None
                };
                if !execute {
                    self.process_check_detail(provider, &path)?;
                    return Ok(());
                }
                if plan.entries.is_empty() {
                    return Err("No eligible artifacts".into());
                }
                let authorization_scope = if let Some(scope) = scope {
                    goal::project_scope(scope, &volume)?
                } else {
                    None
                };
                let child = id()?;
                self.insert(&child,json!({"jobId":child,"planId":plan.id,"operation":"execute","state":"running","path":path,"startedAtMs":now_ms()}),Arc::new(AtomicBool::new(false)))?;
                self.run_execution_context(
                    &child,
                    &plan,
                    cancel,
                    || crate::cleanup_disposition::require_space_reclaim_mode(),
                    ExecutionContext {
                        started: Some(start),
                        locks_held: true,
                        authorization_scope,
                        goal: goal.clone(),
                        parent_goal: None,
                    },
                );
                let receipt = self.status(&child)?;
                summary = partial_summary(&receipt);
                counts.files = receipt["deletedFiles"].as_u64().unwrap_or_default();
                counts.alloc = receipt["deletedAllocatedBytes"]
                    .as_u64()
                    .unwrap_or_default();
                counts.logical = receipt["deletedLogicalBytes"].as_u64().unwrap_or_default();
                if receipt["recoveryFiles"].as_u64().unwrap_or_default() > 0
                    || receipt["journalError"].is_string()
                {
                    stop = true;
                    return Err(format!("Review recovery journal for {child}").into());
                }
                if let Some(error) = receipt["error"].as_str() {
                    return Err(GuardFailure {
                        disposition: if receipt["failureDisposition"] == "observed_active" {
                            GuardDisposition::ObservedActive
                        } else {
                            GuardDisposition::InspectionUnavailable
                        },
                        message: error.to_owned(),
                    });
                }
                Ok(())
            })();
            if execute || outcome.is_ok() {
                totals.files += counts.files;
                totals.dirs += counts.dirs;
                totals.alloc += counts.alloc;
                totals.logical += counts.logical;
            }
            let display_path = scope
                .and_then(|root| path.strip_prefix(root).ok())
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(&path);
            let mut row = json!({"provider":provider,"p":display_path,"files":counts.files,"alloc":counts.alloc});
            if counts.dirs > 0 {
                row["dirs"] = json!(counts.dirs);
            }
            if execute {
                if counts.files > 0 || counts.dirs > 0 {
                    cleaned.push(row)
                }
                if outcome.is_err() || summary.is_some() {
                    let mut detail = json!({"provider":provider,"p":display_path});
                    if let Some((count, reason)) = summary {
                        partial = true;
                        retained_entries += count;
                        detail["retainedEntries"] = json!(count);
                        detail["disposition"] = json!("partial");
                        detail["reason"] = json!(reason);
                    }
                    if let Err(e) = outcome {
                        if stop {
                            errors.push(e.message.clone())
                        }
                        detail["disposition"] = json!(e.disposition.name());
                        detail["reason"] = json!(e.message);
                    }
                    retained.push(detail);
                }
            } else {
                row["status"] = json!("ready");
                if let Err(e) = outcome {
                    row["status"] = json!(e.disposition.name());
                    row["reason"] = json!(e.message)
                }
                targets.push(row);
            }
            if stop {
                break;
            }
        }
        let cancelled = cancel.load(Ordering::Relaxed);
        if !execute {
            return Ok(report_discovery(
                json!({"root":base,"mode":"preview","state":if cancelled{"cancelled"}else{"ready"},"cleanupDisposition":crate::cleanup_disposition::get()?.mode,"targets":targets,"totalReclaimableBytes":totals.alloc}),
                warnings,
            ));
        }
        let mut sample = json!({"path":base,"initialAvailableBytes":initial});
        match volume_available(&volume) {
            Ok((n, _)) => {
                sample["availableBytes"] = json!(n);
                sample["observedDeltaBytes"] = json!(n as i128 - initial as i128);
                if let Some(t) = target {
                    sample["goalTargetBytes"] = json!(t);
                    sample["goalReached"] = json!(n >= t)
                }
            }
            Err(e) => errors.push(e),
        }
        let state = if cancelled {
            "cancelled"
        } else if !errors.is_empty() {
            "failed"
        } else if partial {
            "partial"
        } else {
            "complete"
        };
        let mut result = json!({"root":base,"mode":"execute","cleanupDisposition":"permanent","state":state,"volume":sample,"cleaned":cleaned,"retained":retained,"deletedFiles":totals.files,"deletedDirs":totals.dirs,"deletedAllocatedBytes":totals.alloc,"deletedLogicalBytes":totals.logical,"note":"Observed free space includes concurrent writes, snapshots and delayed reclamation."});
        if partial {
            result["retainedEntries"] = json!(retained_entries);
        }
        if !errors.is_empty() {
            result["errors"] = json!(errors)
        }
        Ok(report_discovery(result, warnings))
    }
}

#[test]
fn receipts_distinguish_discovery_caps_and_failed_probes_from_absent_caches() {
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(id().unwrap());
    fs::create_dir(&root).unwrap();
    let service = AgentCleanup::new(root.join("journal"), true).unwrap();
    let cancel = AtomicBool::new(false);
    let reclaim = |mode, provider| {
        service
            .reclaim(
                &json!({"mode":mode,"scope":root,"providers":[provider]}),
                &cancel,
            )
            .unwrap()
    };
    assert!(reclaim("preview", "npm_cache")
        .get("discoveryTruncated")
        .is_none());
    std::os::unix::fs::symlink(&root, root.join(".npm")).unwrap();
    let failed = reclaim("preview", "npm_cache");
    assert_eq!(failed["discoveryTruncated"], true);
    assert_eq!(
        failed["discoveryWarnings"],
        json!(["cacheInspectionFailed"])
    );
    for n in 0..65 {
        fs::create_dir_all(root.join(format!("project-{n}/target"))).unwrap();
    }
    for mode in ["preview", "execute"] {
        let receipt = reclaim(mode, "rust_target");
        assert_eq!(receipt["discoveryTruncated"], true);
        assert_eq!(receipt["discoveryWarnings"], json!(["candidateLimit"]));
        let rows = if mode == "preview" {
            "targets"
        } else {
            "retained"
        };
        assert_eq!(receipt[rows].as_array().unwrap().len(), 64);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn partial_child_signals_do_not_require_an_error() {
    for receipt in [
        json!({"state":"partial"}),
        json!({"state":"completed","retainedEntries":1}),
        json!({"state":"completed","issues":[{"reason":"retained"}]}),
    ] {
        assert!(partial_summary(&receipt).is_some());
    }
    assert!(
        partial_summary(&json!({"state":"completed","retainedEntries":0,"issues":[]})).is_none()
    );
}
