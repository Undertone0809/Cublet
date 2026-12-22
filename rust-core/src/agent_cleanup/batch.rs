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

const MAX_CANDIDATES: usize = 64;
const MAX_DEPTH: usize = 12;

fn skip_directory(name: &OsStr) -> bool {
    goal::pruned_discovery_name(name)
        || name.as_bytes().starts_with(b".")
        || name == "Library"
        || Path::new(name).extension().is_some_and(|ext| {
            [
                "app",
                "photoslibrary",
                "framework",
                "xcassets",
                "bundle",
                "xcodeproj",
                "xcworkspace",
            ]
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(OsStr::new(suffix)))
        })
}

fn validated_hint(
    scope: &Path,
    path: &Path,
    protected: bool,
    enabled: &impl Fn(&str) -> bool,
) -> bool {
    let Ok(relative) = path.strip_prefix(scope) else {
        return false;
    };
    // Apply the live walk's traversal policy even to untrusted historical paths.
    if path.to_str().is_none()
        || relative.iter().count() > MAX_DEPTH
        || relative.iter().any(skip_directory)
        || relative.ancestors().skip(1).any(|p| kind(p).is_some())
        || (!protected && crate::macdisk::protected_path(path))
        || cloud_path(path)
    {
        return false;
    }
    let Some(provider @ ("rust_target" | "go_build_cache")) = kind(path) else {
        return false;
    };
    enabled(provider)
        && safe_root(path).is_ok_and(|(_, dir)| validate_kind(provider, path, &dir).is_ok())
}

fn hint_index<T>(
    scope: &Path,
    home: &Path,
    protected: bool,
    has_fda: impl FnOnce() -> bool,
    mut lookup: impl FnMut(Option<String>, bool) -> Option<T>,
) -> Option<T> {
    let path = Some(scope.to_str()?);
    // Prefer the same cache key as default triage. A protected cleanup request
    // may also have a historical full index, but cannot expand live authority.
    let allow = protected && (scope != home || has_fda());
    crate::agent_scan::lookup_index(path, home, allow, &mut lookup).or_else(|| {
        if allow != protected {
            crate::agent_scan::lookup_index(path, home, protected, lookup)
        } else {
            None
        }
    })
}

fn cached_hints(scope: &Path, protected: bool) -> Vec<(u64, PathBuf)> {
    let Some(home) = dirs::home_dir() else {
        return vec![];
    };
    let Some(scan) = hint_index(
        scope,
        &home,
        protected,
        || crate::agent_scan::full_disk_access(&home) == "available",
        |path, allow| {
            crate::macdisk::get_cached_disk_scan(path, allow, None)
                .ok()
                .flatten()
                .filter(crate::agent_scan::reusable)
        },
    ) else {
        return vec![];
    };
    let mut hints = crate::macdisk::resident_directory_hints(
        &scan,
        scope,
        &["target", "go-build"],
        MAX_DEPTH,
        MAX_CANDIDATES * 4,
    );
    hints.extend(
        scan.entries
            .iter()
            .chain(&scan.treemap_entries)
            .filter(|row| {
                row.kind == "directory"
                    && (row.path.ends_with("/target") || row.path.ends_with("/go-build"))
            })
            .map(|row| (row.allocated_bytes, PathBuf::from(&row.path))),
    );
    // Other roots of a Mac-wide index must not consume the Home hint budget.
    hints.retain(|(_, p)| p.starts_with(scope) && p.to_str().is_some());
    hints.sort_unstable_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    hints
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
    for (_, path) in cached_hints(scope, protected)
        .into_iter()
        .take(MAX_CANDIDATES * 4)
    {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !result.paths.contains(&path) && validated_hint(scope, &path, protected, &enabled) {
            result.paths.insert(path);
            if result.paths.len() >= MAX_CANDIDATES {
                result.warnings.insert("candidateLimit");
                return result;
            }
        }
    }

    // Preserve BFS within each priority class. Moving only the first level
    // forward would still let Documents exhaust the queue before worktrees.
    let mut queues = [
        VecDeque::new(),
        VecDeque::from([(scope.to_owned(), 0)]),
        VecDeque::new(),
    ];
    let mut remaining = 50_000;
    let mut directories = 0;
    while let Some((priority, (dir, depth))) = queues
        .iter_mut()
        .enumerate()
        .find_map(|(priority, q)| q.pop_front().map(|item| (priority, item)))
    {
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
            if skip_directory(&name) {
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
                    if result.paths.len() >= MAX_CANDIDATES {
                        result.warnings.insert("candidateLimit");
                        return result;
                    }
                }
            } else if !cloud_path(&path) {
                if depth + 1 >= MAX_DEPTH {
                    result.warnings.insert("depthLimit");
                } else if queues.iter().map(VecDeque::len).sum::<usize>() >= 4096 {
                    result.warnings.insert("directoryLimit");
                } else {
                    let class = match (depth, name.to_str()) {
                        (
                            0,
                            Some(
                                "projects" | "Projects" | "code" | "Code" | "dev" | "Dev" | "src"
                                | "repos" | "workspace" | "workspaces" | "worktrees" | "github"
                                | "GitHub" | "Developer",
                            ),
                        ) => 0,
                        (
                            0,
                            Some(
                                "Pictures" | "Movies" | "Music" | "Applications" | "Public"
                                | "Sites",
                            ),
                        ) => 2,
                        _ => priority,
                    };
                    if depth == 0 && class == 0 {
                        queues[class].push_front((path, depth + 1));
                    } else {
                        queues[class].push_back((path, depth + 1));
                    }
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
    rows.sort_by(|a, b| {
        b["alloc"]
            .as_u64()
            .cmp(&a["alloc"].as_u64())
            .then_with(|| a["p"].as_str().cmp(&b["p"].as_str()))
    });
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

// Preview retains only counters and identities. Drop each potentially large
// plan on its worker, and never pass a preview plan to the mutation engine.
struct PreviewInventory {
    identity: Identity,
    counts: Counts,
    skipped: ecosystem::SkippedProjects,
}

fn preview_inventories(
    paths: &[PathBuf],
    inspect: impl Fn(&Path) -> Result<PreviewInventory, GuardFailure> + Sync,
) -> HashMap<PathBuf, Result<PreviewInventory, GuardFailure>> {
    let pending = Mutex::new(paths.iter());
    let results = Mutex::new(HashMap::new());
    let worker = || loop {
        let next = pending.lock().unwrap().next();
        let Some(path) = next else { break };
        let result = inspect(path);
        results.lock().unwrap().insert(path.clone(), result);
    };
    std::thread::scope(|scope| {
        // The calling thread drains the same queue even if spawning fails.
        for _ in 1..paths.len().min(4) {
            let _ = std::thread::Builder::new()
                .name("cache-preview".into())
                .spawn_scoped(scope, worker);
        }
        worker();
    });
    results.into_inner().unwrap()
}

// Preview rows are provisional until one final open-path pass over all
// inventoried roots. Execution never consumes or retains this observation.
#[derive(Default)]
struct PreviewPaths {
    #[cfg(target_os = "macos")]
    pending: Vec<(usize, PathBuf, Identity)>,
}

impl PreviewPaths {
    #[cfg(target_os = "macos")]
    fn check(&mut self, row: usize, path: &Path, identity: &Identity) -> Result<(), GuardFailure> {
        self.pending.push((row, path.to_owned(), identity.clone()));
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    fn check(&mut self, _: usize, path: &Path, _: &Identity) -> Result<(), GuardFailure> {
        check_open_paths(path)
    }

    #[cfg(target_os = "macos")]
    fn finish(self, rows: &mut [Value], dev: u64) {
        let reject = |row: &mut Value, error: GuardFailure| {
            row["status"] = json!(error.disposition.name());
            row["reason"] = json!(error.message);
        };
        for batch in self.pending.chunks(64) {
            let mut roots = Vec::new();
            let mut indices = Vec::new();
            for (index, path, expected) in batch {
                let resolve = || -> Result<CString, GuardFailure> {
                    let (_, dir) = safe_root(path)?;
                    let actual = Identity::metadata(&dir.metadata().map_err(|e| e.to_string())?);
                    if actual.dev != dev || !expected.same_object(&actual) {
                        return Err("Selected cache directory changed".into());
                    }
                    let root = path
                        .canonicalize()
                        .map_err(|e| format!("Open-path root unavailable; retained: {e}"))?;
                    CString::new(root.as_os_str().as_bytes())
                        .map_err(|_| "Invalid cache path".into())
                };
                match resolve() {
                    Ok(root) => {
                        roots.push(root);
                        indices.push(*index);
                    }
                    Err(error) => reject(&mut rows[*index], error),
                }
            }
            if roots.is_empty() {
                continue;
            }
            let (found, result) = scan_open_paths(&roots, dev);
            for (bit, index) in indices.into_iter().enumerate() {
                if let Err(error) = open_path_result(found & (1u64 << bit) != 0, result) {
                    reject(&mut rows[index], error);
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn finish(self, _: &mut [Value], _: u64) {}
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
        let (mut paths, warnings) = if let Some(paths) = selected {
            (paths, BTreeSet::new())
        } else {
            let Discovery { paths, warnings } = discover(base, true, cancel, providers);
            (paths.into_iter().collect(), warnings)
        };
        if let Some(providers) = providers {
            paths.retain(|path| {
                providers
                    .iter()
                    .any(|k| k == kind(path).unwrap_or("unknown"))
            });
        }
        let open_target =
            |path: &Path, stop: &mut bool| -> Result<(File, Identity), GuardFailure> {
                check_budget(cancel, start, EXECUTE_SECONDS)?;
                if kind(path).is_none()
                    || path.starts_with(&self.inner.journal)
                    || self.inner.journal.starts_with(path)
                {
                    return Err("Not an authorized cache".into());
                }
                let (_, current) = safe_root(base)?;
                if !identity.same_object(&Identity::metadata(
                    &current.metadata().map_err(|e| e.to_string())?,
                )) {
                    *stop = true;
                    return Err("Authorized scope changed".into());
                }
                let (_, dir) = safe_root(path)?;
                let root_identity = Identity::metadata(&dir.metadata().map_err(|e| e.to_string())?);
                if root_identity.dev != identity.dev {
                    return Err("Different volume".into());
                }
                Ok((dir, root_identity))
            };
        let mut previews = if execute {
            HashMap::new()
        } else {
            preview_inventories(&paths, |path| {
                // A preview failure is isolated to its row. The serial pass
                // independently stops the batch if the scope changed.
                let mut stop = false;
                let (dir, identity) = open_target(path, &mut stop)?;
                if ecosystem::provider(path).is_some() {
                    let inventory = ecosystem::inventory(path, cancel)?;
                    if !inventory.matches(&dir)? {
                        return Err("Selected cache directory changed".into());
                    }
                    Ok(PreviewInventory {
                        identity,
                        counts: inventory.counts,
                        skipped: inventory.skipped,
                    })
                } else {
                    let plan = self.build_plan(
                        &id()?,
                        kind(path).ok_or("Unknown provider")?,
                        path,
                        cancel,
                    )?;
                    if !plan.root_identity.same_object(&identity) {
                        return Err("Selected cache directory changed".into());
                    }
                    Ok(PreviewInventory {
                        identity,
                        counts: Counts {
                            files: plan.entries.len() as u64,
                            alloc: plan.allocated,
                            logical: plan.logical,
                            dirs: 0,
                        },
                        skipped: Default::default(),
                    })
                }
            })
        };
        let mut targets = vec![];
        let mut preview_paths = PreviewPaths::default();
        let mut retained = vec![];
        let mut retained_entries = 0u64;
        let mut project_samples_left = MAX_ISSUES;
        let mut omitted_projects = 0u64;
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
            let mut counts = Counts::default();
            let mut stop = false;
            let mut summary = None;
            let mut skipped = ecosystem::SkippedProjects::default();
            let outcome = (|| -> Result<(), GuardFailure> {
                let (dir, root_identity) = open_target(&path, &mut stop)?;
                if !execute {
                    let preview = previews
                        .remove(&path)
                        .ok_or("Missing preview inventory")??;
                    if !preview.identity.same_object(&root_identity) {
                        return Err("Selected cache directory changed".into());
                    }
                    counts = preview.counts;
                    skipped = preview.skipped;
                    if ecosystem::provider(&path).is_some() {
                        #[cfg(test)]
                        if ecosystem::MOCK_OPEN_PATHS.get() {
                            return guard.check(provider);
                        }
                        preview_paths.check(targets.len(), &path, &root_identity)?;
                        return guard.check(provider);
                    }
                    let _target_lock = if provider == "rust_target" {
                        cargo_lock(&dir)?
                    } else {
                        None
                    };
                    self.process_check_with(provider, &path, || {
                        preview_paths.check(targets.len(), &path, &root_identity)
                    })?;
                    return Ok(());
                }
                if ecosystem::provider(&path).is_some() {
                    let mut inventory = ecosystem::inventory(&path, cancel)?;
                    if !inventory.matches(&dir)? {
                        return Err("Selected cache directory changed".into());
                    }
                    skipped = std::mem::take(&mut inventory.skipped);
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
                // The exact-plan engine holds profile locks (debug/.cargo-lock,
                // etc.). Hold the distinct target/.cargo-lock if it already exists.
                let _target_lock = if provider == "rust_target" {
                    cargo_lock(&dir)?
                } else {
                    None
                };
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
            if execute {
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
            if skipped.count > 0 {
                let projects: Vec<_> = skipped.samples.into_iter().take(project_samples_left)
                    .map(|(name, reason)| {
                        let p = display_path.join(name);
                        json!({"provider":provider,"p":p.to_string_lossy(),"disposition":"retained","reason":reason})
                    }).collect();
                project_samples_left -= projects.len();
                let omitted = skipped.count - projects.len() as u64;
                if execute {
                    partial = true;
                    retained_entries += skipped.count;
                    omitted_projects += omitted;
                    retained.extend(projects);
                } else {
                    row["retainedCount"] = json!(skipped.count);
                    row["retainedProjects"] = Value::Array(projects);
                    if omitted > 0 {
                        row["omittedProjects"] = json!(omitted);
                    }
                }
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
                row["status"] = if skipped.count > 0 && counts.files == 0 && counts.dirs == 0 {
                    json!("retained")
                } else {
                    json!("ready")
                };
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
        if !execute {
            preview_paths.finish(&mut targets, identity.dev);
            let reclaimable: u64 = targets
                .iter()
                .filter(|row| row["status"] == "ready")
                .map(|row| row["alloc"].as_u64().unwrap_or_default())
                .sum();
            // A cancellation may arrive while the final PID scan is running.
            let cancelled = cancel.load(Ordering::Acquire);
            return Ok(report_discovery(
                json!({"root":base,"mode":"preview","state":if cancelled{"cancelled"}else{"ready"},"cleanupDisposition":crate::cleanup_disposition::get()?.mode,"targets":targets,"totalReclaimableBytes":reclaimable}),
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
        let state = if cancel.load(Ordering::Acquire) {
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
        if omitted_projects > 0 {
            result["omittedProjects"] = json!(omitted_projects);
        }
        if !errors.is_empty() {
            result["errors"] = json!(errors)
        }
        Ok(report_discovery(result, warnings))
    }
}

#[test]
fn developer_worktrees_precede_large_personal_trees_on_cold_discovery() {
    let scope = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(id().unwrap());
    let documents = scope.join("Documents");
    fs::create_dir_all(&documents).unwrap();
    for n in 0..5_001 {
        fs::create_dir(documents.join(n.to_string())).unwrap();
    }
    let target = scope.join("projects/worktrees/foo/target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.parent().unwrap().join("Cargo.toml"), b"").unwrap();
    for suffix in [
        "app",
        "photoslibrary",
        "framework",
        "xcassets",
        "bundle",
        "xcodeproj",
        "xcworkspace",
    ] {
        fs::create_dir_all(scope.join(format!("projects/test.{suffix}/target"))).unwrap();
    }
    let result = discover(
        &scope,
        true,
        &AtomicBool::new(false),
        Some(&vec![json!("rust_target")]),
    );
    assert_eq!(result.paths, BTreeSet::from([target]));
    assert!(result.warnings.contains("directoryLimit"));
    fs::remove_dir_all(scope).unwrap();
}

#[test]
fn home_hint_lookup_matches_triage_and_respects_scope_and_protection() {
    let home = Path::new("/Users/fixture");
    let exact = Some(home.to_str().unwrap().to_owned());
    for fda in [true, false] {
        let mut calls = Vec::new();
        let hit = hint_index(
            home,
            home,
            true,
            || fda,
            |p, allow| {
                calls.push((p.clone(), allow));
                (p.is_none() && allow == fda).then_some("mac-wide")
            },
        );
        assert_eq!(hit, Some("mac-wide"));
        assert_eq!(calls, [(exact.clone(), fda), (None, fda)]);
    }
    let hit = hint_index(
        home,
        home,
        true,
        || false,
        |p, allow| (p == exact && allow).then_some("previous full scan"),
    );
    assert_eq!(hit, Some("previous full scan"));
    for scope in [home.to_owned(), home.join("projects")] {
        let mut calls = vec![];
        let _ = hint_index(
            &scope,
            home,
            false,
            || panic!("unexpected FDA probe"),
            |p, allow| {
                calls.push((p, allow));
                None::<()>
            },
        );
        assert_eq!(calls.len(), if scope == home { 2 } else { 1 });
        assert!(calls.iter().all(|(_, allow)| !allow));
        assert_eq!(calls[0].0.as_deref(), scope.to_str());
    }
}

#[test]
fn resident_hint_rejects_non_utf8_ancestor_before_provider_or_filesystem_checks() {
    // A resident tree stores raw bytes, including paths that cannot be
    // created on the test host's filesystem or encoded as JSON strings.
    let scope = Path::new("/Users/fixture");
    let target = scope.join(OsStr::from_bytes(b"repo-\xff")).join("target");
    assert_eq!(kind(&target), Some("rust_target"));
    assert!(!validated_hint(scope, &target, true, &|_| panic!(
        "invalid hint admitted"
    )));
}

#[test]
fn cached_hints_require_live_in_scope_cache_evidence() {
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(id().unwrap());
    let scope = root.join("projects");
    let target = scope.join("foo/target");
    fs::create_dir_all(&target).unwrap();
    let valid = |path: &Path| validated_hint(&scope, path, true, &|k| k == "rust_target");
    assert!(!valid(&target));
    fs::write(scope.join("foo/Cargo.toml"), b"").unwrap();
    assert!(valid(&target));
    assert!(!validated_hint(&scope, &target, true, &|_| false));
    for parent in [
        root.join("outside"),
        scope.join("Tool.app"),
        scope.join("node_modules"),
    ] {
        fs::create_dir_all(parent.join("target")).unwrap();
        fs::write(parent.join("Cargo.toml"), b"").unwrap();
        assert!(!valid(&parent.join("target")));
    }
    std::os::unix::fs::symlink(scope.join("foo"), scope.join("alias")).unwrap();
    assert!(!valid(&scope.join("alias/target")));
    fs::create_dir(target.join(".git")).unwrap();
    assert!(!valid(&target));
    fs::remove_dir_all(root).unwrap();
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

#[cfg(target_os = "macos")]
#[test]
fn preview_batches_open_paths_but_execution_rechecks_each_root() {
    use std::process::Stdio;
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(id().unwrap());
    let cwd = root.join("Library/Caches/pip");
    let fd = root.join(".npm/_cacache");
    for path in [&cwd, &fd] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("artifact"), b"keep").unwrap();
    }
    let mut child = Command::new("/bin/sleep")
        .arg("20")
        .current_dir(&cwd)
        .stdin(Stdio::from(File::open(fd.join("artifact")).unwrap()))
        .spawn()
        .unwrap();
    let service = AgentCleanup::new(root.join("journal"), true).unwrap();
    let cancel = AtomicBool::new(false);
    let reclaim = |mode| {
        OPEN_PATH_SCANS.set(0);
        let result = service.reclaim(&json!({"mode":mode,"paths":[cwd,fd]}), &cancel);
        (result, OPEN_PATH_SCANS.get())
    };
    let (preview, preview_scans) = reclaim("preview");
    let (execution, execution_scans) = reclaim("execute");
    let _ = child.kill();
    child.wait().unwrap();
    let preview = preview.unwrap();
    let execution = execution.unwrap();
    assert_eq!(preview_scans, 1, "{preview}");
    assert_eq!(execution_scans, 2, "{execution}");
    assert_eq!(preview["totalReclaimableBytes"], 0);
    assert_eq!(execution["deletedFiles"], 0);
    for path in [&cwd, &fd] {
        for (rows, status) in [
            (&preview["targets"], "status"),
            (&execution["retained"], "disposition"),
        ] {
            assert!(
                rows.as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["p"] == json!(path) && row[status] == "observed_active"),
                "{rows}"
            );
        }
        assert_eq!(fs::read(path.join("artifact")).unwrap(), b"keep");
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn batched_open_paths_keep_idle_neighbors_and_reject_incomplete_evidence() {
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(id().unwrap());
    let active = root.join("cache-extra");
    fs::create_dir_all(&active).unwrap();
    let mut child = Command::new("/bin/sleep")
        .arg("10")
        .current_dir(&active)
        .spawn()
        .unwrap();
    let mut roots = vec![CString::new(root.join("cache").as_os_str().as_bytes()).unwrap(); 64];
    roots[63] = CString::new(active.as_os_str().as_bytes()).unwrap();
    let (found, code) = scan_open_paths(&roots, fs::metadata(&root).unwrap().dev());
    let _ = child.kill();
    child.wait().unwrap();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(found, 1 << 63);
    assert_eq!(code, 0);
    assert_eq!(
        open_path_result(false, -libc::EIO).unwrap_err().disposition,
        GuardDisposition::InspectionUnavailable
    );
    assert_eq!(
        open_path_result(true, -libc::EIO).unwrap_err().disposition,
        GuardDisposition::ObservedActive
    );
}

#[cfg(target_os = "macos")]
#[test]
fn preview_rejects_a_replaced_root_before_the_batched_probe() {
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(id().unwrap());
    let path = root.join("target");
    fs::create_dir_all(&path).unwrap();
    let identity = Identity::metadata(&fs::metadata(&path).unwrap());
    let mut preview = PreviewPaths::default();
    preview.check(0, &path, &identity).unwrap();
    fs::rename(&path, root.join("original")).unwrap();
    fs::create_dir(&path).unwrap();
    let mut rows = [json!({"status":"ready"})];
    preview.finish(&mut rows, identity.dev);
    assert_eq!(rows[0]["status"], "inspection_unavailable");
    assert_eq!(rows[0]["reason"], "Selected cache directory changed");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn preview_honors_cancellation_during_final_pid_scan() {
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(id().unwrap());
    let cache = root.join("Library/Caches/pip");
    fs::create_dir_all(&cache).unwrap();
    let service = AgentCleanup::new(root.join("journal"), false).unwrap();
    let flag = Arc::new(AtomicBool::new(false));
    CANCEL_ON_SCAN.set(Some(flag.clone()));
    let preview = service
        .reclaim(&json!({"mode":"preview","paths":[cache]}), &flag)
        .unwrap();
    assert!(flag.load(Ordering::Acquire));
    assert_eq!(preview["state"], "cancelled", "{preview}");
    fs::remove_dir_all(root).unwrap();
}
